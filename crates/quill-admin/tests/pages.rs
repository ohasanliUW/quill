//! The admin pages against a real Postgres and an in-memory ledger.
//! Needs `DATABASE_URL` (`make up`); each test gets its own database.
#![allow(clippy::unwrap_used)] // tests

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{World, claim, fbo, internal, world};
use quill_sdk::{AccountId, AccountType, TransferId};
use quill_server::ledger::{CODE_FREEZE, LedgerTransfer, TransferFlags};
use sqlx::PgPool;

/// A program with a deposit, two claims, a reserve, and a few transfers.
struct Seed {
    world: World,
    deposit: AccountId,
    claim: AccountId,
    transfer: TransferId,
}

async fn seeded(pool: &PgPool) -> Seed {
    let world = world(pool);
    let acme = world.program("acme").await;
    let deposit = world.open(&acme, fbo("fbo:main")).await;
    let ada = world
        .open(&acme, claim("AC-1", "cust_ada", deposit.id))
        .await;
    world
        .open(&acme, claim("AC-2", "cust_bob", deposit.id))
        .await;
    world
        .open(&acme, internal(AccountType::Reserve, "reserve:main"))
        .await;

    // $1,000.00 in the deposit, $250.50 of it owed to Ada, $20.00 of that on hold.
    world.ledger.set_balances(deposit.id, (100_000, 0, 0, 0));
    world.ledger.set_balances(ada.id, (0, 25_050, 2_000, 0));

    let ledger = world.ledger_of(pool, &acme, quill_sdk::Currency::Usd).await;
    let transfer = TransferId::new(0x0191_0000_0000_0000_0000_0000_0000_0001);
    world.ledger.add_transfer(LedgerTransfer {
        id: transfer,
        debit_account_id: deposit.id,
        credit_account_id: ada.id,
        amount: 25_050,
        ledger,
        code: 100,
        user_data_128: 7,
        ..LedgerTransfer::default()
    });
    world.ledger.add_transfer(LedgerTransfer {
        id: TransferId::new(0x0191_0000_0000_0000_0000_0000_0000_0002),
        debit_account_id: ada.id,
        credit_account_id: deposit.id,
        amount: 2_000,
        ledger,
        code: 100,
        user_data_128: 8,
        flags: TransferFlags::PENDING,
        timeout: 4_000_000_000, // the fake ledger's clock is in 2023
        ..LedgerTransfer::default()
    });
    world.ledger.add_transfer(LedgerTransfer {
        id: TransferId::new(0x0191_0000_0000_0000_0000_0000_0000_0003),
        debit_account_id: ada.id,
        credit_account_id: deposit.id,
        amount: 0,
        ledger,
        code: CODE_FREEZE,
        flags: TransferFlags::PENDING,
        ..LedgerTransfer::default()
    });
    Seed {
        deposit: deposit.id,
        claim: ada.id,
        transfer,
        world,
    }
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn every_page_renders_as_a_whole_document(pool: PgPool) {
    let s = seeded(&pool).await;
    let pages = [
        "/p/acme".to_owned(),
        "/p/acme/accounts/balances".to_owned(),
        "/p/acme/accounts/internal".to_owned(),
        "/p/acme/accounts/claims".to_owned(),
        "/p/acme/accounts/changes".to_owned(),
        format!("/p/acme/accounts/{}", s.claim),
        format!("/p/acme/accounts/{}", s.deposit),
        "/p/acme/transfers/all".to_owned(),
        "/p/acme/transfers/pending".to_owned(),
        "/p/acme/transfers/system".to_owned(),
        "/p/acme/transfers/find".to_owned(),
        format!("/p/acme/transfers/find?id={}", s.transfer),
        format!("/p/acme/transfers/{}", s.transfer),
        "/p/acme/reconciliation".to_owned(),
    ];
    for page in pages {
        let r = s.world.get(&page, &[]).await;
        assert_eq!(r.status, StatusCode::OK, "{page}: {}", r.body);
        assert!(r.body.starts_with("<!DOCTYPE html>"), "{page}");
        assert!(r.body.contains("/assets/htmx.min.js"), "{page}");
        assert!(r.body.contains("Account Balances"), "the sidebar on {page}");
        assert!(r.body.contains("User Claims"), "the sidebar on {page}");
        assert!(r.body.contains("Pending Holds"), "the sidebar on {page}");
        assert!(r.body.contains("Reconciliation"), "the sidebar on {page}");
        assert!(r.body.contains("Soon"), "the sidebar on {page}");
    }
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn htmx_gets_the_content_and_the_sidebar_but_no_document(pool: PgPool) {
    let s = seeded(&pool).await;
    let r = s.world.get_content("/p/acme/accounts/claims").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!r.body.contains("<html"), "{}", r.body);
    assert!(r.body.contains("<title>User Claims · Quill Admin</title>"));
    assert!(
        r.body
            .contains("<hx-partial hx-target=\"#nav\" hx-swap=\"outerHTML\">")
    );
    // The active item moves with the page.
    assert!(r.body.contains("aria-current=\"page\""));
    assert!(r.body.contains("cust_ada"));
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn a_filter_gets_only_its_results(pool: PgPool) {
    let s = seeded(&pool).await;
    let r = s
        .world
        .get_results("/p/acme/accounts/claims?external_ref=cust_ada")
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!r.body.contains("<hx-partial") && !r.body.contains("<title>"));
    assert!(
        r.body.contains("AC-1") && !r.body.contains("AC-2"),
        "{}",
        r.body
    );
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn balances_come_from_the_ledger_in_the_currencys_own_units(pool: PgPool) {
    let s = seeded(&pool).await;
    let r = s.world.get("/p/acme/accounts/claims", &[]).await;
    assert!(r.body.contains("250.50"), "balance: {}", r.body);
    assert!(r.body.contains("230.50"), "available after the hold");
    let r = s.world.get("/p/acme/accounts/balances", &[]).await;
    assert!(r.body.contains("1,000.00"), "the deposit");
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn a_ledger_outage_still_shows_the_accounts(pool: PgPool) {
    let s = seeded(&pool).await;
    s.world.ledger.set_down(true);
    let r = s.world.get("/p/acme/accounts/claims", &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("AC-1"));
    assert!(r.body.contains("could not be reached"));
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn a_long_list_pages_through_a_row_that_loads_the_next(pool: PgPool) {
    let s = seeded(&pool).await;
    let acme = s
        .world
        .state
        .programs
        .get(&"acme".parse().unwrap())
        .await
        .unwrap();
    for n in 0..55 {
        s.world
            .open(
                &acme,
                internal(AccountType::Expense, &format!("expense:{n:02}")),
            )
            .await;
    }
    let first = s.world.get("/p/acme/accounts/internal", &[]).await;
    assert!(
        first.body.contains("hx-trigger=\"revealed\""),
        "a sentinel row"
    );
    let start = first.body.find("tr class=\"more\" hx-get=\"").unwrap() + 24;
    let url = first.body[start..]
        .split('"')
        .next()
        .unwrap()
        .replace("&amp;", "&");

    let next = s
        .world
        .get(&url, &[("hx-request", "true"), ("hx-target", "tr")])
        .await;
    assert_eq!(next.status, StatusCode::OK);
    assert!(!next.body.contains("<table") && !next.body.contains("<html"));
    assert!(next.body.contains("<tr>"));
    assert!(
        !next.body.contains("hx-trigger=\"revealed\""),
        "the last page has no sentinel"
    );
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn transfers_list_without_the_servers_own_and_those_show_apart(pool: PgPool) {
    let s = seeded(&pool).await;
    let all = s.world.get("/p/acme/transfers/all?currency=USD", &[]).await;
    assert!(all.body.contains("250.50"));
    assert!(
        !all.body.contains("freeze"),
        "the freeze hold is hidden here"
    );

    let system = s
        .world
        .get("/p/acme/transfers/system?currency=USD", &[])
        .await;
    assert!(system.body.contains("1001 · freeze"), "{}", system.body);
    assert!(!system.body.contains("250.50"));

    let by_reference = s
        .world
        .get(
            "/p/acme/transfers/all?currency=USD&ref=00000000-0000-0000-0000-000000000007",
            &[],
        )
        .await;
    assert_eq!(by_reference.status, StatusCode::OK);
    assert!(by_reference.body.contains("250.50") && !by_reference.body.contains("20.00"));
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn an_open_hold_is_listed_with_its_expiry(pool: PgPool) {
    let s = seeded(&pool).await;
    let r = s
        .world
        .get("/p/acme/transfers/pending?currency=USD", &[])
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("20.00"), "{}", r.body);
    assert!(
        r.body.contains("Looked through all"),
        "the window is stated"
    );
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn a_transfer_is_shown_in_full_and_a_missing_one_is_not_found(pool: PgPool) {
    let s = seeded(&pool).await;
    let r = s
        .world
        .get(&format!("/p/acme/transfers/{}", s.transfer), &[])
        .await;
    assert!(r.body.contains("250.50 USD"));
    assert!(r.body.contains("Debit account"));

    let missing = s
        .world
        .get(
            "/p/acme/transfers/00000000-0000-0000-0000-0000000000aa",
            &[],
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let nonsense = s.world.get("/p/acme/transfers/not-an-id", &[]).await;
    assert_eq!(nonsense.status, StatusCode::NOT_FOUND);
    let found = s
        .world
        .get("/p/acme/transfers/find?id=not-an-id", &[])
        .await;
    assert_eq!(found.status, StatusCode::BAD_REQUEST);
    assert!(found.body.contains("is not a transfer id"));
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn a_program_cannot_see_another_programs_accounts_or_transfers(pool: PgPool) {
    let s = seeded(&pool).await;
    s.world.program("globex").await;
    for path in [
        format!("/p/globex/accounts/{}", s.claim),
        format!("/p/globex/transfers/{}", s.transfer),
    ] {
        let r = s.world.get(&path, &[]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
    let r = s.world.get("/p/globex/accounts/claims", &[]).await;
    assert!(!r.body.contains("AC-1"));
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn bad_input_is_answered_in_place(pool: PgPool) {
    let s = seeded(&pool).await;
    let r = s.world.get("/p/nope/accounts/balances", &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(r.body.contains("There is no program nope"));
    let r = s
        .world
        .get("/p/acme/accounts/balances?status=asleep", &[])
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("is not a valid status"));
    // Into a content area, an error is a fragment too.
    let r = s
        .world
        .get_content("/p/acme/accounts/balances?currency=zzz")
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(!r.body.contains("<html") && r.body.contains("is not a valid currency"));
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn what_the_data_contains_is_escaped(pool: PgPool) {
    let s = seeded(&pool).await;
    let acme = s
        .world
        .state
        .programs
        .get(&"acme".parse().unwrap())
        .await
        .unwrap();
    s.world
        .open(
            &acme,
            internal(AccountType::Expense, "<script>alert(1)</script>"),
        )
        .await;
    let r = s.world.get("/p/acme/accounts/internal", &[]).await;
    assert!(!r.body.contains("<script>alert(1)"), "{}", r.body);
    assert!(r.body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn responses_carry_a_strict_policy_and_are_not_cached(pool: PgPool) {
    let s = seeded(&pool).await;
    let r = s.world.get("/p/acme", &[]).await;
    let csp = r.headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("script-src 'self'") && !csp.contains("unsafe"));
    assert_eq!(r.headers["cache-control"], "no-store");
    assert_eq!(r.headers["x-frame-options"], "DENY");
    // No inline script or style could run under it, and the page has none.
    assert!(!r.body.contains("<script>") && !r.body.contains("<style"));
    assert!(!r.body.contains(" style=") && !r.body.contains("hx-on"));

    let js = s.world.get("/assets/htmx.min.js", &[]).await;
    assert_eq!(js.status, StatusCode::OK);
    assert!(
        js.headers["cache-control"]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    assert!(js.headers.contains_key("content-security-policy"));
    let css = s.world.get("/assets/app.css", &[]).await;
    assert!(
        css.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/css")
    );
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn the_profile_shows_who_the_proxy_says_is_asking(pool: PgPool) {
    let s = seeded(&pool).await;
    let r = s
        .world
        .get(
            "/p/acme",
            &[("x-forwarded-email", "ada.lovelace@example.com")],
        )
        .await;
    assert!(r.body.contains("ada.lovelace@example.com"));
    assert!(r.body.contains(">AL<"), "initials");
    let anon = s.world.get("/p/acme", &[]).await;
    assert!(anon.body.contains("Local operator") && anon.body.contains("Not signed in"));
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn the_root_goes_to_the_first_program_and_says_so_when_there_is_none(pool: PgPool) {
    let w = world(&pool);
    let r = w.get("/", &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("No programs yet"));
    w.program("acme").await;
    let r = w.get("/", &[]).await;
    assert!(r.status.is_redirection());
    assert_eq!(r.headers["location"], "/p/acme");
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn reconciliation_says_it_is_coming(pool: PgPool) {
    let s = seeded(&pool).await;
    let r = s.world.get("/p/acme/reconciliation", &[]).await;
    assert!(r.body.contains("Coming soon"));
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn health_and_readiness(pool: PgPool) {
    let s = seeded(&pool).await;
    assert_eq!(s.world.get("/healthz", &[]).await.status, StatusCode::OK);
    assert_eq!(s.world.get("/readyz", &[]).await.status, StatusCode::OK);
    s.world.ledger.set_down(true);
    assert_eq!(
        s.world.get("/readyz", &[]).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn the_admin_pool_cannot_write() {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL is not set; skipping");
        return;
    };
    let pool = quill_admin::db::read_only_pool(&url, 1, Duration::from_secs(3))
        .await
        .unwrap();
    let read_only: String = sqlx::query_scalar("SELECT current_setting('transaction_read_only')")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(read_only, "on");
    let timeout: String = sqlx::query_scalar("SELECT current_setting('statement_timeout')")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(timeout, "3s");
}

#[sqlx::test(migrations = "../quill-server/migrations")]
async fn a_named_ledger_is_shown_beside_core(pool: PgPool) {
    use quill_sdk::Currency;
    use quill_server::accounts::NewAccount;

    let world = world(&pool);
    let acme = world.program("acme").await;
    world
        .state
        .accounts
        .provision_named_ledger(&acme, Currency::Usd, "bank")
        .await
        .unwrap();
    let on = |name: &str, ledger: &str| NewAccount::Internal {
        account_type: AccountType::Settlement,
        currency: Currency::Usd,
        name: name.into(),
        description: String::new(),
        is_program_account: true,
        ledger: ledger.into(),
        offset: None,
    };
    let core = world.open(&acme, on("assets:settlement:usd", "core")).await;
    let bank = world.open(&acme, on("bank:settlement:usd", "bank")).await;
    world.ledger.set_balances(core.id, (10_000, 0, 0, 0));
    world.ledger.set_balances(bank.id, (9_000, 0, 0, 0));

    // The overview names both ledgers.
    let overview = world.get_content("/p/acme").await;
    assert_eq!(overview.status, StatusCode::OK);
    assert!(overview.body.contains("bank · USD"), "{}", overview.body);

    // The list tags what is off the core ledger, and the detail names the ledger.
    let list = world.get_content("/p/acme/accounts/internal").await;
    assert!(list.body.contains("bank ledger"), "{}", list.body);
    let detail = world
        .get_content(&format!("/p/acme/accounts/{}", bank.id))
        .await;
    assert!(detail.body.contains("<dd>bank · "), "{}", detail.body);

    // Transfers can be read on the bank ledger too.
    for uri in [
        "/p/acme/transfers/all?ledger=bank",
        "/p/acme/transfers/pending?ledger=bank&currency=USD",
    ] {
        assert_eq!(world.get_content(uri).await.status, StatusCode::OK, "{uri}");
    }
    let nope = world.get_content("/p/acme/transfers/all?ledger=nope").await;
    assert_eq!(nope.status, StatusCode::BAD_REQUEST);
}
