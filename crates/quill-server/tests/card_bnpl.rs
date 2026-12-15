//! The `card-bnpl` recipe (docs/card-bnpl.md) run against the
//! shipped program file, a real Postgres and an in-memory ledger that enforces
//! the account flags. Needs `DATABASE_URL` (`make up`); each test gets its own
//! database.
//!
//! The rule under test: core FBO equals the sum of the non-negative customer
//! claim balances, after every chain. The core ledger is paired, so each chain
//! below sends only the movements between held accounts (loans, claims, the
//! network's activity): Quill books the FBO, Funding and Settlement legs.
#![allow(clippy::unwrap_used)] // tests

mod common;

use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use common::FakeLedger;
use quill_sdk::{AccountDetails, AccountId, AccountType, Amount, Currency, Offset, ProgramId};
use quill_server::{
    accounts::{AccountFilter, AccountService, NewAccount},
    ledger::TransferRejection,
    programs::{
        Program, ProgramService,
        onboarding::{apply, load_dir},
    },
    tigerbeetle::new_transfer_id,
    transfers::{Finalize, TransferError, TransferRequest, TransferService, UserData},
};
use sqlx::PgPool;

const USD: Currency = Currency::Usd;
const CODE: u16 = 7;
static DIRS: AtomicUsize = AtomicUsize::new(0);
const TOKEN: u128 = 0x198d_1132_b34e_4445_a5ca_2e0f_e4a5_5e26;

struct Env {
    accounts: AccountService,
    transfers: TransferService,
    program: Program,
    by_name: HashMap<String, AccountId>,
    fbo: AccountId,
    claim: AccountId,
}

/// Onboards only the shipped `card-bnpl.yaml`, then opens a customer
/// claim against its FBO.
async fn env(pool: &PgPool) -> Env {
    // Tests run in parallel in one process, so each gets a directory of its own.
    let n = DIRS.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("quill-card-bnpl-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let shipped = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../programs/card-bnpl.yaml");
    fs::copy(&shipped, dir.join("card-bnpl.yaml")).unwrap();

    let ledger = Arc::new(FakeLedger::up());
    let accounts = AccountService::new(pool.clone(), ledger.clone());
    let programs = ProgramService::new(pool.clone());
    let files = load_dir(&dir).unwrap();
    apply(&programs, &accounts, &files).await.unwrap();
    let _ = fs::remove_dir_all(&dir);

    let program = programs
        .get(&"card-bnpl".parse::<ProgramId>().unwrap())
        .await
        .unwrap();
    let (records, _) = accounts
        .list(&program, &AccountFilter::default(), Some(200))
        .await
        .unwrap();
    let by_name: HashMap<String, AccountId> = records
        .into_iter()
        .filter_map(|r| match r.details {
            AccountDetails::Internal(d) => Some((d.name, r.account.id)),
            AccountDetails::Customer(_) => None,
        })
        .collect();
    let fbo = by_name["liabilities:fbo:usd"];
    let claim = accounts
        .open_account(&program, customer_claim("BO-1", fbo))
        .await
        .unwrap()
        .id;
    Env {
        transfers: TransferService::new(ledger, accounts.clone()),
        accounts,
        program,
        by_name,
        fbo,
        claim,
    }
}

fn customer_claim(number: &str, custodial: AccountId) -> NewAccount {
    NewAccount::CustomerClaim {
        currency: USD,
        account_number: number.into(),
        external_ref: "cust_42".into(),
        custodial_account_id: custodial,
    }
}

fn pay(debit: AccountId, credit: AccountId, cents: u128) -> TransferRequest {
    TransferRequest::Single {
        id: new_transfer_id(),
        linked: false,
        debit,
        credit,
        amount: Amount::new(cents),
        code: CODE,
        user_data: UserData::default(),
        balancing: None,
    }
}

impl Env {
    fn id(&self, name: &str) -> AccountId {
        self.by_name[name]
    }

    async fn balance(&self, id: AccountId) -> i128 {
        self.accounts
            .balance(&self.program, id)
            .await
            .unwrap()
            .balance
            .get()
    }

    /// One linked chain: all of it lands, or none of it.
    async fn chain(&self, requests: Vec<TransferRequest>) {
        let last = requests.len() - 1;
        let requests: Vec<_> = requests
            .into_iter()
            .enumerate()
            .map(|(i, r)| r.with_linked(i < last))
            .collect();
        let done = self
            .transfers
            .create(&self.program, USD, &requests)
            .await
            .unwrap();
        assert!(done.iter().all(Result::is_ok), "{done:?}");
    }

    /// A chain the ledger must refuse, and why.
    async fn refused(&self, requests: Vec<TransferRequest>) -> TransferRejection {
        let last = requests.len() - 1;
        let requests: Vec<_> = requests
            .into_iter()
            .enumerate()
            .map(|(i, r)| r.with_linked(i < last))
            .collect();
        let done = self
            .transfers
            .create(&self.program, USD, &requests)
            .await
            .unwrap();
        // The first failure is the cause. The rest of the chain fails with it.
        done.into_iter()
            .filter_map(Result::err)
            .find(|r| *r != TransferRejection::LinkedEventFailed)
            .unwrap()
    }

    /// The rule: FBO equals what the claims hold.
    async fn check_the_rule(&self, what: &str) {
        let claims = self.balance(self.claim).await.max(0);
        assert_eq!(self.balance(self.fbo).await, claims, "{what}");
    }

    /// Opens a loan account (a claim on Funding) and authorizes `principal`
    /// from the partner's loan control.
    async fn authorize_loan(&self, number: &str, principal: u128) -> AccountId {
        let funding = self.id("liabilities:funding:usd");
        let loan = self
            .accounts
            .open_account(&self.program, customer_claim(number, funding))
            .await
            .unwrap()
            .id;
        let control = self.id("liabilities:loan-control:partner-a:usd");
        self.chain(vec![pay(control, loan, principal)]).await;
        loan
    }

    /// Card authorization of `cents`: the draw is posted, with Funding -> FBO
    /// added by Quill, and the claim's spend is held. Returns the hold's id.
    async fn authorize_card(&self, loan: AccountId, cents: u128) -> quill_sdk::TransferId {
        let hold = new_transfer_id();
        self.chain(vec![
            pay(loan, self.claim, cents),
            TransferRequest::Pending {
                id: hold,
                linked: false,
                debit: self.claim,
                credit: self.id("liabilities:network-activity:usd"),
                amount: Amount::new(cents),
                code: CODE,
                user_data: UserData {
                    u128: TOKEN,
                    ..UserData::default()
                },
                timeout_secs: 0,
                balancing: None,
            },
        ])
        .await;
        hold
    }

    fn post(&self, hold: quill_sdk::TransferId, cents: u128) -> TransferRequest {
        TransferRequest::Post {
            id: new_transfer_id(),
            linked: false,
            pending_id: hold,
            amount: Some(Amount::new(cents)),
            user_data: UserData::default(),
            finalize: Finalize::Yes,
        }
    }
}

#[sqlx::test]
async fn a_loan_backed_purchase_keeps_the_fbo_equal_to_the_claims(pool: PgPool) {
    let e = env(&pool).await;
    let funding = e.id("liabilities:funding:usd");
    let settlement = e.id("liabilities:settlement:usd");
    let card_network = e.id("liabilities:card-network:usd");
    let activity = e.id("liabilities:network-activity:usd");
    let control = e.id("liabilities:loan-control:partner-a:usd");
    let originator = e.id("liabilities:originator:partner-a:usd");
    let origination = e.id("liabilities:loan-origination:usd");

    // Seed Funding with the bank's opening balance of $10.00.
    e.chain(vec![pay(
        e.id("equity:opening-balance:usd"),
        funding,
        1_000,
    )])
    .await;
    assert_eq!(e.balance(funding).await, 1_000);

    // A $1.00 loan: Loan Control goes negative, the loan holds the principal.
    let loan = e.authorize_loan("L-1", 100).await;
    assert_eq!(e.balance(control).await, -100);
    assert_eq!(e.balance(loan).await, 100);

    // Authorization: claim and FBO both rise by the amount, and the hold
    // reserves the claim without moving its balance.
    let hold = e.authorize_card(loan, 100).await;
    e.check_the_rule("after the authorization").await;
    assert_eq!(e.balance(e.claim).await, 100);
    assert_eq!(e.balance(funding).await, 900);
    assert_eq!(e.balance(loan).await, 0);

    // Clearing: posting the hold also pays the cash toward the network.
    e.chain(vec![e.post(hold, 100)]).await;
    e.check_the_rule("after the clearing").await;
    assert_eq!(e.balance(e.claim).await, 0);
    assert_eq!(e.balance(settlement).await, 100);
    assert_eq!(e.balance(activity).await, 100);

    // The network files: one sale of $1.00 and $0.02 of interchange.
    e.chain(vec![pay(settlement, card_network, 100)]).await;
    e.chain(vec![pay(card_network, settlement, 2)]).await;
    assert_eq!(e.balance(settlement).await, 2);
    assert_eq!(e.balance(card_network).await, 98);

    // Treasury disburses: the loan is funded, and Funding is refilled.
    e.chain(vec![
        pay(originator, control, 100),
        pay(origination, funding, 100),
    ])
    .await;
    assert_eq!(e.balance(control).await, 0);
    assert_eq!(e.balance(funding).await, 1_000);
    assert_eq!(e.balance(origination).await, -100);
    e.check_the_rule("after the disbursement").await;
}

#[sqlx::test]
async fn an_overcapture_is_booked_not_refused_and_is_recovered_by_ach(pool: PgPool) {
    let e = env(&pool).await;
    let funding = e.id("liabilities:funding:usd");
    let activity = e.id("liabilities:network-activity:usd");
    e.chain(vec![pay(
        e.id("equity:opening-balance:usd"),
        funding,
        1_000,
    )])
    .await;

    // A $0.60 loan, authorized for $0.60, but the network clears $0.80.
    let loan = e.authorize_loan("L-2", 60).await;
    let hold = e.authorize_card(loan, 60).await;
    let receivable = e
        .accounts
        .open_account(
            &e.program,
            NewAccount::Internal {
                account_type: AccountType::Suspense,
                currency: USD,
                name: "assets:overcapture:L-2:usd".into(),
                description: String::new(),
                is_program_account: false,
                ledger: "core".into(),
                offset: Some(Offset::Account("liabilities:funding:usd".into())),
            },
        )
        .await
        .unwrap()
        .id;

    // The clearing: the hold posts in full and the excess is drawn into the
    // receivable (the loan cannot go negative), then spent. Quill adds the
    // cash: Funding -> FBO for the draw, FBO -> Settlement for all $0.80.
    e.chain(vec![
        e.post(hold, 60),
        pay(receivable, e.claim, 20),
        pay(e.claim, activity, 20),
    ])
    .await;
    e.check_the_rule("after the overcapture").await;
    assert_eq!(e.balance(loan).await, 0, "the loan never goes negative");
    assert_eq!(e.balance(receivable).await, 20, "the exposure");
    assert_eq!(e.balance(funding).await, 920, "the company advanced $0.20");

    // The customer's ACH pull settles: the claim is credited, and Quill credits
    // FBO against the originations account.
    e.chain(vec![pay(e.id("assets:ach-receivables:usd"), e.claim, 20)])
        .await;
    e.check_the_rule("after the ACH credit").await;
    assert_eq!(e.balance(e.id("assets:ach-originations:usd")).await, 20);

    // Apply it to the exposure. Quill refills Funding.
    e.chain(vec![pay(e.claim, receivable, 20)]).await;
    e.check_the_rule("after the recovery").await;
    assert_eq!(e.balance(receivable).await, 0);
    assert_eq!(e.balance(funding).await, 940);
}

#[sqlx::test]
async fn the_ledger_refuses_what_would_break_the_rule(pool: PgPool) {
    let e = env(&pool).await;
    let funding = e.id("liabilities:funding:usd");
    e.chain(vec![pay(e.id("equity:opening-balance:usd"), funding, 100)])
        .await;
    let loan = e.authorize_loan("L-3", 150).await;

    // A draw beyond the undrawn principal: the loan is a claim and cannot be overdrawn.
    assert_eq!(
        e.refused(vec![pay(loan, e.claim, 151)]).await,
        TransferRejection::ExceedsCredits
    );
    // Cash the Funding buffer does not hold: Quill's leg is refused, and with
    // it the draw, so decline the swipe.
    assert_eq!(
        e.refused(vec![pay(loan, e.claim, 101)]).await,
        TransferRejection::ExceedsCredits
    );
    // Taking cash out of FBO that no claim put in.
    assert_eq!(
        e.refused(vec![pay(e.fbo, e.id("liabilities:settlement:usd"), 1)])
            .await,
        TransferRejection::ExceedsCredits
    );
    // Nothing of the refused chains was booked.
    assert_eq!(e.balance(loan).await, 150);
    assert_eq!(e.balance(funding).await, 100);
    e.check_the_rule("after the refusals").await;
}

#[sqlx::test]
async fn a_held_account_against_cash_is_refused_before_it_is_booked_twice(pool: PgPool) {
    let e = env(&pool).await;
    let funding = e.id("liabilities:funding:usd");
    e.chain(vec![pay(e.id("equity:opening-balance:usd"), funding, 100)])
        .await;
    let loan = e.authorize_loan("L-4", 50).await;

    // The classic mistake: the draw with its cash leg written by hand.
    for request in [pay(loan, e.fbo, 10), pay(funding, e.claim, 10)] {
        let err = e
            .transfers
            .create(&e.program, USD, &[request])
            .await
            .unwrap_err();
        assert!(matches!(err, TransferError::Invalid(_)), "{err:?}");
    }
    assert_eq!(e.balance(loan).await, 50);
    assert_eq!(e.balance(funding).await, 100);
}

#[sqlx::test]
async fn repeating_a_request_repeats_its_cash_leg_and_books_nothing_new(pool: PgPool) {
    let e = env(&pool).await;
    let funding = e.id("liabilities:funding:usd");
    e.chain(vec![pay(e.id("equity:opening-balance:usd"), funding, 100)])
        .await;
    let loan = e.authorize_loan("L-5", 50).await;

    let draw = [pay(loan, e.claim, 30)];
    for _ in 0..2 {
        let done = e.transfers.create(&e.program, USD, &draw).await.unwrap();
        assert!(done.iter().all(Result::is_ok), "{done:?}");
    }
    assert_eq!(e.balance(e.claim).await, 30);
    assert_eq!(e.balance(funding).await, 70);
    e.check_the_rule("after the retry").await;
}

#[sqlx::test]
async fn the_answer_says_whether_the_cash_leg_was_the_cause(pool: PgPool) {
    use quill_server::ledger::TransferRejection::{ExceedsCredits, LinkedEventFailed};
    let e = env(&pool).await;
    let funding = e.id("liabilities:funding:usd");
    e.chain(vec![pay(e.id("equity:opening-balance:usd"), funding, 100)])
        .await;
    let loan = e.authorize_loan("L-6", 150).await;
    let detailed = async |requests: &[TransferRequest]| {
        e.transfers
            .create_detailed_on(&e.program, USD, "core", requests)
            .await
            .unwrap()
    };

    // A draw Funding can cover: the leg is reported, and landed with it.
    let ok = detailed(&[pay(loan, e.claim, 60)]).await;
    let (_, leg) = ok[0].offset.clone().expect("the leg is reported");
    assert!(ok[0].result.is_ok() && leg.is_ok_and(|c| !c.existed));

    // A draw it cannot: the request is refused with the leg's cause, and the
    // leg's answer is that cause, not `linked_event_failed`.
    let refused = detailed(&[pay(loan, e.claim, 60)]).await;
    assert_eq!(refused[0].result, Err(ExceedsCredits));
    let (_, leg) = refused[0].offset.clone().unwrap();
    assert_eq!(leg, Err(ExceedsCredits));
    assert_eq!(e.balance(loan).await, 90, "only the first draw landed");

    // A request that is refused for its own reason: the leg only followed.
    let own = detailed(&[pay(loan, e.claim, 91)]).await;
    assert_eq!(own[0].result, Err(ExceedsCredits));
    let (_, leg) = own[0].offset.clone().unwrap();
    assert_eq!(leg, Err(LinkedEventFailed));

    // A movement that needs no cash has no leg to report.
    let none = detailed(&[pay(e.id("liabilities:loan-control:partner-a:usd"), loan, 5)]).await;
    assert!(none[0].result.is_ok() && none[0].offset.is_none());
    e.check_the_rule("after the answers").await;
}
