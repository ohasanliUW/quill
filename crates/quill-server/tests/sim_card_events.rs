//! The `card-bnpl` simulator (`quill-sim`) played against the real HTTP
//! API, a real Postgres and an in-memory ledger that enforces the account
//! flags. Needs `DATABASE_URL` (`make up`); each test gets its own database.
//!
//! What it checks is what the dashboard shows: that every event of the
//! simulator lands as transfers, and that the books reconcile afterwards.
#![allow(clippy::unwrap_used)] // tests

mod common;

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use common::FakeLedger;
use quill_server::{
    http::router,
    programs::onboarding::{apply, load_dir},
    state::AppState,
};
use quill_sim::{
    card::{Books, CardSim, Snapshot},
    client::Quill,
};
use sqlx::PgPool;

static DIRS: AtomicUsize = AtomicUsize::new(0);

/// Onboards the shipped program, serves the API on a free port and starts the
/// simulator against it.
async fn sim(pool: &PgPool) -> CardSim {
    let n = DIRS.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("quill-sim-card-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let shipped = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../programs/card-bnpl.yaml");
    fs::copy(&shipped, dir.join("card-bnpl.yaml")).unwrap();

    let state = AppState::new(pool.clone(), Arc::new(FakeLedger::up()));
    let files = load_dir(&dir).unwrap();
    apply(&state.programs, &state.accounts, &files)
        .await
        .unwrap();
    let _ = fs::remove_dir_all(&dir);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state, Duration::from_secs(5));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    CardSim::start(Quill::new(&format!("http://{addr}"), "card-bnpl"))
        .await
        .unwrap()
}

fn invariant(s: &Snapshot) -> (i128, i128) {
    let claims = s.users.iter().map(|u| s.balance(u.claim).max(0)).sum();
    (s.balance(s.books.fbo), claims)
}

/// Every posting that was meant to land did.
fn all_posted(s: &Snapshot) {
    for e in &s.journal {
        assert!(e.ok, "#{} {}: {:?}", e.n, e.title, e.message);
    }
}

fn reconciled(s: &Snapshot, b: &Books) {
    assert_eq!(s.balance(b.fbo), s.balance(b.bank_fbo), "FBO");
    assert_eq!(s.balance(b.funding), s.balance(b.bank_funding), "Funding");
    assert_eq!(
        s.balance(b.settlement),
        s.balance(b.bank_settlement),
        "Settlement"
    );
    assert_eq!(s.balance(b.network), s.balance(b.bank_network), "network");
}

#[sqlx::test]
async fn a_day_of_card_events_books_and_reconciles(pool: PgPool) {
    let sim = sim(&pool).await;
    // Alice: $100 and $60 from partner A. Bob: $80 from partner B.
    sim.loan_authorized(0, 0, 10_000).await;
    sim.loan_authorized(0, 0, 6_000).await;
    sim.loan_authorized(1, 1, 8_000).await;
    let s = sim.snapshot().await;
    let b = s.books;
    // Nothing disbursed yet: each control is minus what its partner's loans owe.
    assert_eq!(s.balance(b.control[0]), -16_000);
    assert_eq!(s.balance(b.control[1]), -8_000);
    assert_eq!(s.balance(b.funding), 100_000);

    // Authorize, clear in full, then a smaller clearing, then a reversal.
    sim.authorization(0, "Cafe".into(), 4_000).await;
    sim.authorization(1, "Books".into(), 3_000).await;
    sim.authorization(2, "Shoes".into(), 5_000).await;
    let s = sim.snapshot().await;
    assert_eq!(invariant(&s).0, invariant(&s).1, "after authorizations");
    assert_eq!(s.balance(b.funding), 100_000 - 12_000);
    assert_eq!(s.balance(b.activity), 0, "the hold is pending, not posted");

    sim.clearing(1, 4_000, false).await;
    sim.clearing(2, 2_500, true).await; // $5 of the draw goes back
    sim.reversal(3).await;
    let s = sim.snapshot().await;
    assert_eq!(invariant(&s).0, invariant(&s).1, "after clearings");
    // Purchase 2 drew $30 and spent $25; purchase 3 drew and returned $50.
    assert_eq!(s.balance(b.funding), 100_000 - 4_000 - 2_500);
    assert_eq!(s.balance(b.settlement), 6_500);
    assert_eq!(s.balance(s.loans[0].claim), 6_000);

    // A refund of part of purchase 1 returns to its loan, not to the claim.
    sim.refund(1, 1_000).await;
    let s = sim.snapshot().await;
    assert_eq!(invariant(&s).0, invariant(&s).1, "after a refund");
    assert_eq!(s.balance(s.loans[0].claim), 7_000);

    // The network settles, Treasury disburses, the bank reports.
    sim.network_batch().await;
    sim.treasury(0).await;
    sim.treasury(1).await;
    sim.treasury(2).await;
    sim.bai2().await;
    let s = sim.snapshot().await;
    all_posted(&s);
    reconciled(&s, &b);
    assert_eq!(s.balance(b.control[0]), 0);
    assert_eq!(s.balance(b.control[1]), 0);
    // Sales $65 − refund $10 − interchange 2 x $2 = the net the bank was paid.
    assert_eq!(s.balance(b.network), 5_500 - 400);
    assert_eq!(s.balance(b.settlement), 400, "what is left is interchange");
}

#[sqlx::test]
async fn an_overcapture_is_booked_then_recovered_or_written_off(pool: PgPool) {
    let sim = sim(&pool).await;
    sim.loan_authorized(0, 0, 10_000).await;
    sim.authorization(0, "Fuel".into(), 2_000).await;
    sim.authorization(0, "Hotel".into(), 3_000).await;
    // The network clears $5 and $8 more than was drawn: not declined.
    sim.clearing(1, 2_500, false).await;
    sim.clearing(2, 3_800, false).await;
    let s = sim.snapshot().await;
    let b = s.books;
    all_posted(&s);
    assert_eq!(invariant(&s).0, invariant(&s).1);
    assert_eq!(s.purchases[0].exposure(), 500);
    assert_eq!(s.purchases[1].exposure(), 800);
    assert_eq!(s.balance(b.funding), 100_000 - 6_300);
    let over: i128 = s.over.values().map(|id| s.balance(*id)).sum();
    assert_eq!(over, 1_300);
    // The loan was drawn only for what was authorized, so it never went negative.
    assert_eq!(s.balance(s.loans[0].claim), 5_000);

    // One is recovered by ACH, the other written off.
    sim.recover(1).await;
    sim.write_off(2).await;
    sim.bai2().await;
    let s = sim.snapshot().await;
    all_posted(&s);
    assert_eq!(invariant(&s).0, invariant(&s).1);
    let over: i128 = s.over.values().map(|id| s.balance(*id)).sum();
    assert_eq!(over, 0);
    assert_eq!(s.balance(b.write_off), 800);
    assert_eq!(s.balance(b.funding), 100_000 - 6_300 + 500);
    assert_eq!(s.balance(b.fbo), s.balance(b.bank_fbo));
}

#[sqlx::test]
async fn the_ledger_refuses_what_it_must(pool: PgPool) {
    let sim = sim(&pool).await;
    sim.loan_authorized(0, 0, 5_000).await;
    // More than the undrawn principal: declined, nothing moves.
    sim.authorization(0, "Yacht".into(), 6_000).await;
    let s = sim.snapshot().await;
    assert!(!s.journal[0].ok);
    assert!(s.purchases.is_empty());
    assert_eq!(s.balance(s.books.funding), 100_000);
    assert_eq!(s.balance(s.books.fbo), 0);
    // Nothing to report to the bank, nothing to settle.
    sim.bai2().await;
    sim.network_batch().await;
    let s = sim.snapshot().await;
    assert!(!s.journal[0].ok && !s.journal[1].ok);
}
