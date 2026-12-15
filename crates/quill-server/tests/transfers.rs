//! Transfers against a real Postgres and an in-memory ledger.
//! Needs `DATABASE_URL` (`make up`); each test gets its own database.
#![allow(clippy::unwrap_used)] // test helpers

mod common;

use std::sync::Arc;

use common::{FakeLedger, program_spec, register};
use quill_sdk::{AccountId, AccountType, Amount, Currency, TransferId};
use quill_server::{
    accounts::{AccountService, NewAccount},
    ledger::{LedgerAccountFilter, LedgerBackend, LedgerQueryFilter, Side, TransferRejection},
    programs::Program,
    tigerbeetle::new_transfer_id,
    transfers::{Finalize, TransferError, TransferRequest, TransferService, UserData},
};
use sqlx::PgPool;

const USD: Currency = Currency::Usd;
const CODE: u16 = 7;

struct Env {
    accounts: AccountService,
    transfers: TransferService,
    ledger: Arc<FakeLedger>,
    program: Program,
    deposit: AccountId,
    /// A neutral account the claim's transfers are made against. The deposit is
    /// credit-normal and cannot be debited past its credits, like the claim.
    src: AccountId,
    claim: AccountId,
}

/// A program with a deposit and an empty customer claim.
async fn env_for(pool: &PgPool, program_id: &str, bank_account: &str) -> Env {
    let ledger = Arc::new(FakeLedger::up());
    let accounts = AccountService::new(pool.clone(), ledger.clone());
    let program = register(pool, &program_spec(program_id)).await;
    common::provision_all(&accounts, &program).await;
    let deposit = accounts
        .open_account(
            &program,
            NewAccount::Fbo {
                currency: USD,
                name: "assets:fbo:acme-bank:usd".into(),
                sponsor_bank: "Acme Bank".into(),
                bank_account_number: bank_account.into(),
                account_holder_name: "Example Fintech Inc".into(),
                ledger: "core".into(),
            },
        )
        .await
        .unwrap();
    let src = accounts
        .open_account(
            &program,
            NewAccount::Internal {
                account_type: AccountType::Settlement,
                currency: USD,
                name: "assets:counterpart:usd".into(),
                description: String::new(),
                is_program_account: false,
                ledger: "core".into(),
                offset: None,
            },
        )
        .await
        .unwrap();
    let claim = accounts
        .open_account(
            &program,
            NewAccount::CustomerClaim {
                currency: USD,
                account_number: "BO-1".into(),
                external_ref: "cust_42".into(),
                custodial_account_id: deposit.id,
            },
        )
        .await
        .unwrap();
    Env {
        transfers: TransferService::new(ledger.clone(), accounts.clone()),
        accounts,
        ledger,
        program,
        deposit: deposit.id,
        src: src.id,
        claim: claim.id,
    }
}

async fn env(pool: &PgPool) -> Env {
    env_for(pool, "acme-debit", "000123").await
}

fn pay(debit: AccountId, credit: AccountId, amount: u128) -> TransferRequest {
    TransferRequest::Single {
        id: new_transfer_id(),
        linked: false,
        debit,
        credit,
        amount: Amount::new(amount),
        code: CODE,
        user_data: UserData::default(),
        balancing: None,
    }
}

fn hold(debit: AccountId, credit: AccountId, amount: u128) -> TransferRequest {
    TransferRequest::Pending {
        id: new_transfer_id(),
        linked: false,
        debit,
        credit,
        amount: Amount::new(amount),
        code: CODE,
        user_data: UserData::default(),
        timeout_secs: 3600,
        balancing: None,
    }
}

impl Env {
    /// Adds `amount` to the claim, as a customer's deposit would.
    async fn fund(&self, amount: u128) {
        let done = self
            .transfers
            .create(&self.program, USD, &[pay(self.src, self.claim, amount)])
            .await
            .unwrap();
        assert!(done[0].is_ok(), "{done:?}");
    }

    async fn one(&self, request: TransferRequest) -> Result<(), TransferRejection> {
        let mut done = self
            .transfers
            .create(&self.program, USD, &[request])
            .await
            .unwrap();
        done.pop().unwrap().map(drop)
    }

    /// (balance, available) of the claim.
    async fn claim_balance(&self) -> (i128, i128) {
        let b = self
            .accounts
            .balance(&self.program, self.claim)
            .await
            .unwrap();
        (b.balance.get(), b.available.get())
    }

    async fn control(&self, pool: &PgPool) -> AccountId {
        let id: uuid::Uuid = sqlx::query_scalar(
            "SELECT id FROM accounts WHERE type = 'control' AND program_id = $1 AND currency = 'USD'",
        )
        .bind(self.program.id.as_str())
        .fetch_one(pool)
        .await
        .unwrap();
        AccountId::from_uuid(id)
    }
}

#[sqlx::test]
async fn a_transfer_moves_both_balances(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(1_000).await;
    e.one(pay(e.src, e.deposit, 1_000)).await.unwrap();
    assert_eq!(e.claim_balance().await, (1_000, 1_000));
    // The deposit grows with credits, like the claims on it, and mirrors them.
    let deposit = e.accounts.balance(&e.program, e.deposit).await.unwrap();
    assert_eq!(deposit.balance.get(), 1_000);
}

#[sqlx::test]
async fn repeating_a_transfer_is_harmless_and_reusing_its_id_is_a_conflict(pool: PgPool) {
    let e = env(&pool).await;
    let request = pay(e.src, e.claim, 500);
    let first = e
        .transfers
        .create(&e.program, USD, &[request])
        .await
        .unwrap();
    let again = e
        .transfers
        .create(&e.program, USD, &[request])
        .await
        .unwrap();
    assert!(!first[0].as_ref().unwrap().existed);
    assert!(again[0].as_ref().unwrap().existed);
    assert_eq!(
        first[0].as_ref().unwrap().timestamp,
        again[0].as_ref().unwrap().timestamp
    );
    assert_eq!(e.claim_balance().await.0, 500);

    let TransferRequest::Single { id, .. } = request else {
        unreachable!()
    };
    let reused = TransferRequest::Single {
        id,
        linked: false,
        debit: e.src,
        credit: e.claim,
        amount: Amount::new(900),
        code: CODE,
        user_data: UserData::default(),
        balancing: None,
    };
    assert!(matches!(
        e.one(reused).await,
        Err(TransferRejection::Conflict(_))
    ));
    assert_eq!(e.claim_balance().await.0, 500);
}

#[sqlx::test]
async fn a_pending_transfer_reserves_and_a_post_settles_part_of_it(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(1_000).await;

    let reserve = hold(e.claim, e.src, 300);
    let reserve_id = reserve.id();
    e.one(reserve).await.unwrap();
    // The hold lowers what can be spent and leaves the balance alone.
    assert_eq!(e.claim_balance().await, (1_000, 700));

    let post = TransferRequest::Post {
        id: new_transfer_id(),
        linked: false,
        pending_id: reserve_id,
        amount: Some(Amount::new(200)),
        user_data: UserData::default(),
        finalize: Finalize::Yes,
    };
    e.one(post).await.unwrap();
    // The 100 that was not posted is released.
    assert_eq!(e.claim_balance().await, (800, 800));

    let again = TransferRequest::Post {
        id: new_transfer_id(),
        linked: false,
        pending_id: reserve_id,
        amount: None,
        user_data: UserData::default(),
        finalize: Finalize::Yes,
    };
    assert_eq!(
        e.one(again).await,
        Err(TransferRejection::PendingAlreadyPosted)
    );
}

#[sqlx::test]
async fn a_void_releases_the_hold_and_a_full_post_settles_it_all(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(1_000).await;

    let first = hold(e.claim, e.src, 400);
    let first_id = first.id();
    e.one(first).await.unwrap();
    assert_eq!(e.claim_balance().await, (1_000, 600));
    let void = TransferRequest::Void {
        id: new_transfer_id(),
        linked: false,
        pending_id: first_id,
        user_data: UserData::default(),
    };
    e.one(void).await.unwrap();
    assert_eq!(e.claim_balance().await, (1_000, 1_000));
    let post = TransferRequest::Post {
        id: new_transfer_id(),
        linked: false,
        pending_id: first_id,
        amount: None,
        user_data: UserData::default(),
        finalize: Finalize::Yes,
    };
    assert_eq!(
        e.one(post).await,
        Err(TransferRejection::PendingAlreadyVoided)
    );

    let second = hold(e.claim, e.src, 250);
    let second_id = second.id();
    e.one(second).await.unwrap();
    let post = TransferRequest::Post {
        id: new_transfer_id(),
        linked: false,
        pending_id: second_id,
        amount: None,
        user_data: UserData::default(),
        finalize: Finalize::Yes,
    };
    e.one(post).await.unwrap();
    assert_eq!(e.claim_balance().await, (750, 750));
}

#[sqlx::test]
async fn a_claim_cannot_be_overdrawn(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(100).await;
    assert_eq!(
        e.one(pay(e.claim, e.src, 101)).await,
        Err(TransferRejection::ExceedsCredits)
    );
    assert_eq!(e.claim_balance().await.0, 100);
}

#[sqlx::test]
async fn a_balancing_transfer_moves_what_the_account_allows(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(100).await;
    let drain = TransferRequest::Single {
        id: new_transfer_id(),
        linked: false,
        debit: e.claim,
        credit: e.src,
        amount: Amount::new(u128::MAX),
        code: CODE,
        user_data: UserData::default(),
        balancing: Some(Side::Debit),
    };
    e.one(drain).await.unwrap();
    assert_eq!(e.claim_balance().await, (0, 0));
}

#[sqlx::test]
async fn a_linked_chain_applies_whole_or_not_at_all(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(100).await;

    let ok = [
        pay(e.src, e.claim, 50).with_linked(true),
        pay(e.claim, e.src, 20),
    ];
    let created = e.transfers.create(&e.program, USD, &ok).await.unwrap();
    assert!(created.iter().all(Result::is_ok));
    assert_eq!(e.claim_balance().await.0, 130);

    let bad = [
        pay(e.src, e.claim, 10).with_linked(true),
        pay(e.claim, e.src, 1_000_000).with_linked(true),
        pay(e.src, e.claim, 10),
    ];
    let answers = e.transfers.create(&e.program, USD, &bad).await.unwrap();
    // The cause names its reason, and the rest of the chain only that it failed.
    assert_eq!(answers[0], Err(TransferRejection::LinkedEventFailed));
    assert_eq!(answers[1], Err(TransferRejection::ExceedsCredits));
    assert_eq!(answers[2], Err(TransferRejection::LinkedEventFailed));
    // Not even the first transfer of the chain went through.
    assert_eq!(e.claim_balance().await.0, 130);

    // Unlinked transfers are not a chain: the others still go through.
    let unlinked = [
        pay(e.src, e.claim, 10),
        pay(e.claim, e.src, 1_000_000),
        pay(e.src, e.claim, 10),
    ];
    let independent = e
        .transfers
        .create(&e.program, USD, &unlinked)
        .await
        .unwrap();
    assert!(independent[0].is_ok());
    assert_eq!(independent[1], Err(TransferRejection::ExceedsCredits));
    assert!(independent[2].is_ok());
    assert_eq!(e.claim_balance().await.0, 150);
}

#[sqlx::test]
async fn chains_and_single_transfers_mix_in_one_batch(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(100).await;

    // [single, A(linked), B(linked), C, single], where B is refused.
    let batch = [
        pay(e.src, e.claim, 1),
        pay(e.src, e.claim, 2).with_linked(true),
        pay(e.claim, e.src, 1_000_000).with_linked(true),
        pay(e.src, e.claim, 4),
        pay(e.src, e.claim, 8),
    ];
    let answers = e.transfers.create(&e.program, USD, &batch).await.unwrap();
    assert!(answers[0].is_ok());
    assert_eq!(answers[1], Err(TransferRejection::LinkedEventFailed));
    assert_eq!(answers[2], Err(TransferRejection::ExceedsCredits));
    assert_eq!(answers[3], Err(TransferRejection::LinkedEventFailed));
    assert!(answers[4].is_ok());
    assert_eq!(e.claim_balance().await.0, 109);
}

#[sqlx::test]
async fn a_batch_cannot_end_on_a_linked_request(pool: PgPool) {
    let e = env(&pool).await;
    let batch = [
        pay(e.src, e.claim, 5).with_linked(true),
        pay(e.src, e.claim, 5).with_linked(true),
    ];
    let answers = e.transfers.create(&e.program, USD, &batch).await.unwrap();
    assert_eq!(answers[0], Err(TransferRejection::LinkedEventFailed));
    assert_eq!(answers[1], Err(TransferRejection::LinkedEventChainOpen));
    assert_eq!(e.claim_balance().await.0, 0);
}

#[sqlx::test]
async fn a_program_cannot_reach_another_programs_accounts_or_holds(pool: PgPool) {
    let a = env(&pool).await;
    let b = env_for(&pool, "other-credit", "999").await;
    a.fund(500).await;
    b.fund(500).await;

    // Another program's account is not found, whichever side it is on.
    for request in [pay(a.src, b.claim, 10), pay(b.claim, a.claim, 10)] {
        let err = a
            .transfers
            .create(&a.program, USD, &[request])
            .await
            .unwrap_err();
        assert!(
            matches!(err, TransferError::AccountNotFound(id) if id == b.claim),
            "{err:?}"
        );
    }

    // Nor can it settle another program's hold.
    let reserve = hold(b.claim, b.src, 100);
    let reserve_id = reserve.id();
    b.one(reserve).await.unwrap();
    let post = TransferRequest::Post {
        id: new_transfer_id(),
        linked: false,
        pending_id: reserve_id,
        amount: None,
        user_data: UserData::default(),
        finalize: Finalize::Yes,
    };
    assert!(matches!(
        a.one(post).await,
        Err(TransferRejection::PendingMismatch(_) | TransferRejection::PendingNotFound)
    ));
    assert_eq!(b.claim_balance().await, (500, 400));
}

#[sqlx::test]
async fn control_accounts_internal_codes_and_missing_accounts_are_refused(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(100).await;
    let control = e.control(&pool).await;

    for request in [pay(e.src, control, 1), pay(control, e.claim, 1)] {
        let err = e
            .transfers
            .create(&e.program, USD, &[request])
            .await
            .unwrap_err();
        assert!(
            matches!(err, TransferError::AccountNotFound(id) if id == control),
            "{err:?}"
        );
    }
    let missing = AccountId::new(0xdead_beef);
    let err = e
        .transfers
        .create(&e.program, USD, &[pay(e.src, missing, 1)])
        .await
        .unwrap_err();
    assert!(matches!(err, TransferError::AccountNotFound(id) if id == missing));

    for code in [
        0,
        quill_server::ledger::CODE_FREEZE,
        quill_server::ledger::CODE_SWEEP,
    ] {
        let request = TransferRequest::Single {
            id: new_transfer_id(),
            linked: false,
            debit: e.src,
            credit: e.claim,
            amount: Amount::new(1),
            code,
            user_data: UserData::default(),
            balancing: None,
        };
        let err = e
            .transfers
            .create(&e.program, USD, &[request])
            .await
            .unwrap_err();
        assert!(matches!(err, TransferError::Invalid(_)), "{err:?}");
    }

    let err = e.transfers.create(&e.program, USD, &[]).await.unwrap_err();
    assert!(matches!(err, TransferError::Invalid(_)));
    assert_eq!(e.claim_balance().await.0, 100);
}

#[sqlx::test]
async fn a_frozen_claim_takes_no_transfers_until_unfrozen(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(100).await;
    e.accounts
        .freeze(&e.program, e.claim, "fraud review")
        .await
        .unwrap();

    assert_eq!(
        e.one(pay(e.src, e.claim, 10)).await,
        Err(TransferRejection::AccountClosed(Side::Credit))
    );
    assert_eq!(
        e.one(pay(e.claim, e.src, 10)).await,
        Err(TransferRejection::AccountClosed(Side::Debit))
    );

    e.accounts
        .unfreeze(&e.program, e.claim, "cleared")
        .await
        .unwrap();
    e.one(pay(e.claim, e.src, 10)).await.unwrap();
    assert_eq!(e.claim_balance().await.0, 90);
}

#[sqlx::test]
async fn an_outage_is_an_error_of_the_call_not_a_refusal(pool: PgPool) {
    let e = env(&pool).await;
    e.ledger.set_down(true);
    let err = e
        .transfers
        .create(&e.program, USD, &[pay(e.src, e.claim, 10)])
        .await
        .unwrap_err();
    assert!(matches!(err, TransferError::Ledger(_)), "{err:?}");
}

#[sqlx::test]
async fn transfers_are_read_back_within_the_program(pool: PgPool) {
    let e = env(&pool).await;
    let other = env_for(&pool, "other-credit", "999").await;
    let tagged = TransferRequest::Single {
        id: new_transfer_id(),
        linked: false,
        debit: e.src,
        credit: e.claim,
        amount: Amount::new(100),
        code: CODE,
        user_data: UserData {
            u128: 0,
            u64: 7,
            u32: 0,
        },
        balancing: None,
    };
    e.one(tagged).await.unwrap();
    e.fund(50).await;
    other.fund(10).await;

    let found = e.transfers.get(&e.program, tagged.id()).await.unwrap();
    assert_eq!(found.transfer.amount, 100);
    assert_eq!(found.transfer.user_data_64, 7);
    // Another program does not learn the transfer exists.
    assert!(matches!(
        other.transfers.get(&other.program, tagged.id()).await,
        Err(TransferError::NotFound(id)) if id == tagged.id()
    ));
    assert!(matches!(
        e.transfers.get(&e.program, TransferId::new(5)).await,
        Err(TransferError::NotFound(_))
    ));

    // An account's transfers, newest first, a page at a time.
    let mut filter = LedgerAccountFilter::all(e.claim, 1);
    filter.reversed = true;
    let page = e
        .transfers
        .account_transfers(&e.program, e.claim, filter)
        .await
        .unwrap();
    assert_eq!(page.transfers.len(), 1);
    assert_eq!(page.transfers[0].transfer.amount, 50);
    let next = page.next.unwrap();
    filter.timestamp_max = next;
    let page = e
        .transfers
        .account_transfers(&e.program, e.claim, filter)
        .await
        .unwrap();
    assert_eq!(page.transfers[0].transfer.id, tagged.id());

    // Debits only: the claim is only ever credited here.
    filter.credits = false;
    filter.limit = 10;
    filter.timestamp_max = 0;
    let none = e
        .transfers
        .account_transfers(&e.program, e.claim, filter)
        .await
        .unwrap();
    assert!(none.transfers.is_empty() && none.next.is_none());

    // Another program's account, and a control account, are not found.
    let foreign = other
        .transfers
        .account_transfers(
            &other.program,
            e.claim,
            LedgerAccountFilter::all(e.claim, 10),
        )
        .await;
    assert!(matches!(foreign, Err(TransferError::AccountNotFound(id)) if id == e.claim));
    let control = e.control(&pool).await;
    let hidden = e
        .transfers
        .account_transfers(&e.program, control, LedgerAccountFilter::all(control, 10))
        .await;
    assert!(matches!(hidden, Err(TransferError::AccountNotFound(_))));

    // A query by user data sees this program's transfers of the currency only.
    let query = LedgerQueryFilter {
        user_data_128: 0,
        user_data_64: 7,
        user_data_32: 0,
        ledger: 12345, // replaced by the program's
        code: 0,
        timestamp_min: 0,
        timestamp_max: 0,
        limit: 10,
        reversed: false,
    };
    let found = e.transfers.query(&e.program, USD, query).await.unwrap();
    assert_eq!(found.transfers.len(), 1);
    let all = e
        .transfers
        .query(
            &e.program,
            USD,
            LedgerQueryFilter {
                user_data_64: 0,
                ..query
            },
        )
        .await
        .unwrap();
    assert_eq!(all.transfers.len(), 2);
}

#[sqlx::test]
async fn balances_are_kept_after_each_transfer(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(100).await;
    e.one(pay(e.claim, e.src, 30)).await.unwrap();

    let history = e
        .transfers
        .account_balances(&e.program, e.claim, LedgerAccountFilter::all(e.claim, 10))
        .await
        .unwrap();
    let credits: Vec<_> = history
        .iter()
        .map(|b| (b.credits_posted, b.debits_posted))
        .collect();
    assert_eq!(credits, [(100, 0), (100, 30)]);
    assert!(history[0].timestamp < history[1].timestamp);
    // Only the lookups the ledger offers are used for a single id.
    let found = e.ledger.lookup_transfer(TransferId::new(5)).await.unwrap();
    assert!(found.is_none());
}

const REFERENCE: u128 = 0x0A17_0000_0000_0000_0000_0000_0000_00AA;

fn authorize(e: &Env, amount: u128) -> TransferRequest {
    authorize_under(e, amount, REFERENCE)
}

fn authorize_under(e: &Env, amount: u128, reference: u128) -> TransferRequest {
    TransferRequest::Pending {
        id: new_transfer_id(),
        linked: false,
        debit: e.claim,
        credit: e.src,
        amount: Amount::new(amount),
        code: CODE,
        user_data: UserData {
            u128: reference,
            ..UserData::default()
        },
        timeout_secs: 3600,
        balancing: None,
    }
}

/// A clearing that settles `amount` and keeps the authorization open.
fn clearing(pending_id: TransferId, amount: u128) -> TransferRequest {
    TransferRequest::Post {
        id: new_transfer_id(),
        linked: false,
        pending_id,
        amount: Some(Amount::new(amount)),
        user_data: UserData::default(),
        finalize: Finalize::No {
            next_id: new_transfer_id(),
            timeout_secs: 3600,
        },
    }
}

impl Env {
    /// The one pending transfer open under the reference. Nothing here has
    /// timed out, so the clock is 0.
    async fn open_auth(&self) -> Result<quill_server::ledger::LedgerTransferState, TransferError> {
        self.open_under(REFERENCE).await
    }

    async fn open_under(
        &self,
        reference: u128,
    ) -> Result<quill_server::ledger::LedgerTransferState, TransferError> {
        self.transfers
            .active_pending_at(&self.program, USD, reference, 0)
            .await
    }
}

#[sqlx::test]
async fn several_clearings_leave_one_open_pending_transfer_under_the_reference(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(1_000).await;

    // A $100 authorization: nothing spent yet, 100 reserved.
    let auth = authorize(&e, 100);
    let t0 = auth.id();
    e.one(auth).await.unwrap();
    assert_eq!(e.claim_balance().await, (1_000, 900));
    assert_eq!(e.open_auth().await.unwrap().transfer.id, t0);

    // First clearing, 30. The authorization stays open for the other 70, under
    // a new id that the reference finds.
    let first = clearing(t0, 30);
    e.one(first).await.unwrap();
    assert_eq!(e.claim_balance().await, (970, 900));
    let t2 = e.open_auth().await.unwrap();
    assert_ne!(t2.transfer.id, t0);
    assert_eq!(t2.transfer.amount, 70);

    // Retrying the clearing that already went through changes nothing.
    let retry = e.transfers.create(&e.program, USD, &[first]).await.unwrap();
    assert!(retry[0].as_ref().unwrap().existed, "{retry:?}");
    assert_eq!(e.open_auth().await.unwrap().transfer.id, t2.transfer.id);

    // The id the authorization began with is stale: it is already posted.
    assert_eq!(
        e.one(clearing(t0, 10)).await,
        Err(TransferRejection::PendingAlreadyPosted)
    );
    // More than what is left is refused before anything is sent.
    let over = e
        .transfers
        .create(&e.program, USD, &[clearing(t2.transfer.id, 71)])
        .await;
    assert!(matches!(over, Err(TransferError::Invalid(_))), "{over:?}");

    // Second clearing, 50, against the id the reference gave.
    e.one(clearing(t2.transfer.id, 50)).await.unwrap();
    assert_eq!(e.claim_balance().await, (920, 900));
    let t4 = e.open_auth().await.unwrap();
    assert_eq!(t4.transfer.amount, 20);

    // The last 20 settles all that is left, so nothing stays open.
    e.one(clearing(t4.transfer.id, 20)).await.unwrap();
    assert_eq!(e.claim_balance().await, (900, 900));
    assert!(matches!(
        e.open_auth().await,
        Err(TransferError::NoActivePending {
            user_data_128: REFERENCE
        })
    ));

    // Every transfer of the authorization carries the reference.
    let all = e
        .transfers
        .query(
            &e.program,
            USD,
            LedgerQueryFilter {
                user_data_128: REFERENCE,
                user_data_64: 0,
                user_data_32: 0,
                ledger: 0,
                code: 0,
                timestamp_min: 0,
                timestamp_max: 0,
                limit: 100,
                reversed: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(all.transfers.len(), 6, "t0, post, t2, post, t4, post");
}

#[sqlx::test]
async fn a_voided_authorization_and_an_unknown_reference_have_nothing_open(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(100).await;
    let auth = authorize(&e, 100);
    let t0 = auth.id();
    e.one(auth).await.unwrap();
    e.one(clearing(t0, 40)).await.unwrap();
    let open = e.open_auth().await.unwrap().transfer.id;
    e.one(TransferRequest::Void {
        id: new_transfer_id(),
        linked: false,
        pending_id: open,
        user_data: UserData::default(),
    })
    .await
    .unwrap();
    assert_eq!(e.claim_balance().await, (60, 60));
    assert!(matches!(
        e.open_auth().await,
        Err(TransferError::NoActivePending { .. })
    ));
    // Zero is the ledger's word for "no filter", so it is not a reference.
    let zero = e.transfers.active_pending(&e.program, USD, 0).await;
    assert!(matches!(zero, Err(TransferError::Invalid(_))));
}

#[sqlx::test]
async fn a_second_pending_transfer_beside_an_open_one_is_reported(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(100).await;
    e.one(authorize(&e, 10)).await.unwrap();
    e.one(authorize(&e, 20)).await.unwrap();
    let err = e.open_auth().await.unwrap_err();
    assert!(
        matches!(err, TransferError::SeveralActivePending { ref ids, .. } if ids.len() == 2),
        "{err:?}"
    );
}

fn increment(pending_id: TransferId, new_total: u128) -> TransferRequest {
    TransferRequest::Replace {
        id: new_transfer_id(),
        linked: false,
        pending_id,
        next_id: new_transfer_id(),
        amount: Amount::new(new_total),
        timeout_secs: 3600,
    }
}

#[sqlx::test]
async fn purchases_each_hold_their_own_and_an_increment_replaces_only_its_own(pool: PgPool) {
    const OTHER: u128 = REFERENCE + 1;
    let e = env(&pool).await;
    e.fund(1_000).await;

    // Two swipes back to back, for different purchases: two open holds.
    let (a, b) = (authorize(&e, 100), authorize_under(&e, 40, OTHER));
    let (a_id, b_id) = (a.id(), b.id());
    e.one(a).await.unwrap();
    e.one(b).await.unwrap();
    assert_eq!(e.claim_balance().await, (1_000, 860));

    // The first purchase is incremented to 130. That replaces its hold; the
    // other purchase is untouched.
    e.one(increment(a_id, 130)).await.unwrap();
    assert_eq!(e.claim_balance().await, (1_000, 830));
    let a_now = e.open_auth().await.unwrap();
    assert_ne!(a_now.transfer.id, a_id);
    assert_eq!(a_now.transfer.amount, 130);
    assert_eq!(e.open_under(OTHER).await.unwrap().transfer.id, b_id);

    // The replaced id is spent.
    assert_eq!(
        e.one(increment(a_id, 140)).await,
        Err(TransferRejection::PendingAlreadyVoided)
    );

    // An increment the claim cannot cover fails whole: the old hold is not
    // released, and still the only one open.
    assert_eq!(
        e.one(increment(a_now.transfer.id, 5_000)).await,
        Err(TransferRejection::ExceedsCredits)
    );
    assert_eq!(e.claim_balance().await, (1_000, 830));
    assert_eq!(e.open_auth().await.unwrap().transfer.id, a_now.transfer.id);

    // The incremented hold can then be cleared in parts like any other.
    e.one(clearing(a_now.transfer.id, 100)).await.unwrap();
    assert_eq!(e.open_auth().await.unwrap().transfer.amount, 30);
}

// The recipes in docs/recipes.md, run. Marqeta tokens are TransferIds made from
// their UUIDs; amounts are cents.

const fn token(n: u128) -> TransferId {
    TransferId::new(n)
}

fn marqeta_auth(e: &Env, auth: TransferId, cents: u128) -> TransferRequest {
    TransferRequest::Pending {
        id: auth,
        linked: false,
        debit: e.claim,
        credit: e.src,
        amount: Amount::new(cents),
        code: CODE,
        // The authorization token is also the reference its later transfers share.
        user_data: UserData {
            u128: auth.get(),
            ..UserData::default()
        },
        timeout_secs: 0,
        balancing: None,
    }
}

/// A clearing that is not known to be the last: the rest stays held.
fn marqeta_clearing(
    clearing: TransferId,
    hold: TransferId,
    cents: u128,
    rest: TransferId,
) -> TransferRequest {
    TransferRequest::Post {
        id: clearing,
        linked: false,
        pending_id: hold,
        amount: Some(Amount::new(cents)),
        user_data: UserData::default(),
        finalize: Finalize::No {
            next_id: rest,
            timeout_secs: 0,
        },
    }
}

impl Env {
    /// The id of the hold a clearing for this authorization posts against.
    async fn hold_of(&self, auth: TransferId) -> TransferId {
        self.open_under(auth.get()).await.unwrap().transfer.id
    }
}

#[sqlx::test]
async fn recipe_1_an_authorization_and_one_clearing(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(10_000).await;
    let auth = token(0xA1);

    // 1. Authorization of $29.74: hold it.
    e.one(marqeta_auth(&e, auth, 2_974)).await.unwrap();
    assert_eq!(e.claim_balance().await, (10_000, 7_026));

    // 2. Clearing of $29.74: post the hold. The ids come from the event.
    let clearing = TransferRequest::Post {
        id: token(0xC1),
        linked: false,
        pending_id: auth,
        amount: Some(Amount::new(2_974)),
        user_data: UserData::default(),
        finalize: Finalize::Yes,
    };
    e.one(clearing).await.unwrap();
    assert_eq!(e.claim_balance().await, (7_026, 7_026));
    assert!(e.open_under(auth.get()).await.is_err());

    // A redelivered clearing is told it already exists.
    let again = e
        .transfers
        .create(&e.program, USD, &[clearing])
        .await
        .unwrap();
    assert!(again[0].as_ref().unwrap().existed);
}

#[sqlx::test]
async fn recipe_2_an_authorization_and_several_clearings(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(50_000).await;
    let auth = token(0xA1);

    // $100.00 authorized.
    e.one(marqeta_auth(&e, auth, 10_000)).await.unwrap();
    assert_eq!(e.claim_balance().await, (50_000, 40_000));

    // Clearings of $40, $20 and $40. Each one posts against whatever hold is
    // open under the authorization token, and leaves the rest held.
    for (clearing, rest, cents, balance, held) in [
        (0xC1, 0xB1, 4_000, 46_000, 6_000),
        (0xC2, 0xB2, 2_000, 44_000, 4_000),
        (0xC3, 0xB3, 4_000, 40_000, 0),
    ] {
        let hold = e.hold_of(auth).await;
        e.one(marqeta_clearing(token(clearing), hold, cents, token(rest)))
            .await
            .unwrap();
        // What can be spent never moves: the cleared part is spent, the held part is not.
        assert_eq!(e.claim_balance().await, (balance, 40_000));
        let open = e.open_under(auth.get()).await;
        if held == 0 {
            // The last clearing took the whole hold: nothing is left open.
            assert!(matches!(open, Err(TransferError::NoActivePending { .. })));
        } else {
            assert_eq!(open.unwrap().transfer.amount, held);
        }
    }
}

#[sqlx::test]
async fn recipe_3_two_purchases_one_cleared_in_parts(pool: PgPool) {
    let e = env(&pool).await;
    e.fund(50_000).await;
    let (a, b) = (token(0xA1), token(0xA2));

    // Purchase A: $100.00 authorized.
    e.one(marqeta_auth(&e, a, 10_000)).await.unwrap();
    // A first clearing of $40, which may not be the last: $60 stays held.
    let hold_a = e.hold_of(a).await;
    e.one(marqeta_clearing(token(0xC1), hold_a, 4_000, token(0xB1)))
        .await
        .unwrap();
    assert_eq!(e.claim_balance().await, (46_000, 40_000));

    // Purchase B, a different swipe: $25.00 authorized. Two holds are open, one
    // per purchase.
    e.one(marqeta_auth(&e, b, 2_500)).await.unwrap();
    assert_eq!(e.claim_balance().await, (46_000, 37_500));
    assert_eq!(e.open_under(a.get()).await.unwrap().transfer.amount, 6_000);
    assert_eq!(e.open_under(b.get()).await.unwrap().transfer.amount, 2_500);

    // The clearings come in, each against the hold of its own purchase. They
    // take all that is left of each, so each finalizes.
    let hold_a = e.hold_of(a).await;
    e.one(marqeta_clearing(token(0xC2), hold_a, 6_000, token(0xB2)))
        .await
        .unwrap();
    let hold_b = e.hold_of(b).await;
    e.one(marqeta_clearing(token(0xC3), hold_b, 2_500, token(0xB3)))
        .await
        .unwrap();

    assert_eq!(e.claim_balance().await, (37_500, 37_500));
    assert!(e.open_under(a.get()).await.is_err());
    assert!(e.open_under(b.get()).await.is_err());
}

/// A transfer with every field that is valid for the flags, so that only the
/// flags can make `validate` refuse it.
fn transfer_with(
    flags: quill_server::ledger::TransferFlags,
) -> quill_server::ledger::LedgerTransfer {
    use quill_server::ledger::{LedgerTransfer, TransferFlags};
    let resolves = flags.intersects(
        TransferFlags::POST_PENDING_TRANSFER.union(TransferFlags::VOID_PENDING_TRANSFER),
    );
    LedgerTransfer {
        id: TransferId::new(1),
        debit_account_id: AccountId::new(2),
        credit_account_id: AccountId::new(3),
        amount: 1,
        pending_id: resolves.then(|| TransferId::new(9)),
        timeout: 0,
        ledger: 1,
        code: 1,
        flags,
        ..LedgerTransfer::default()
    }
}

#[test]
fn the_validator_refuses_exactly_the_flag_combinations_tigerbeetle_does() {
    use common::{FlagVerdict, flag_combinations, flag_verdict};
    use quill_server::ledger::{TransferFlags, validate};

    let mut refused = 0;
    for flags in flag_combinations() {
        // `imported` is compatible with every flag, so it must change nothing.
        for imported in [TransferFlags::NONE, TransferFlags::IMPORTED] {
            let flags = flags.union(imported);
            let answer = validate(&[transfer_with(flags)]).remove(0);
            match (flag_verdict(flags), &answer) {
                (FlagVerdict::Fine, Ok(())) => {}
                (FlagVerdict::MutuallyExclusive, Err(TransferRejection::Invalid(why)))
                    if why.contains("mutually exclusive") =>
                {
                    refused += 1
                }
                (FlagVerdict::ClosingNeedsPending, Err(TransferRejection::Invalid(why)))
                    if why.contains("closing") && why.contains("pending") =>
                {
                    refused += 1
                }
                (verdict, answer) => {
                    panic!(
                        "flags {flags:?}: the documentation says {verdict:?}, validate says {answer:?}"
                    )
                }
            }
        }
    }
    // A cross-check on the table itself: of the 128 subsets, 94 are mutually
    // exclusive, 12 more have a closing flag without pending, and 22 are fine.
    assert_eq!(refused, 2 * (94 + 12));
}

/// The in-memory ledger must refuse what TigerBeetle refuses (see
/// `an_account_id_belongs_to_one_ledger_and_ledgers_do_not_mix`), or tests of
/// tenancy would pass for the wrong reason.
#[tokio::test]
async fn the_fake_ledger_keeps_an_account_id_on_one_ledger_as_tigerbeetle_does() {
    use quill_server::ledger::{AccountFlags, BackendError, LedgerAccount, LedgerTransfer};

    let ledger = FakeLedger::up();
    let account = |id: u128, ledger: u32| LedgerAccount {
        id: AccountId::new(id),
        ledger,
        code: 2,
        flags: AccountFlags::NONE,
    };
    ledger
        .create_accounts(&[
            account(1, 10),
            account(2, 10),
            account(3, 20),
            account(4, 20),
        ])
        .await
        .unwrap();
    let clash = ledger.create_accounts(&[account(1, 20)]).await;
    assert!(matches!(clash, Err(BackendError::Conflict(_))), "{clash:?}");
    // A repeat on the same ledger is the same account.
    ledger.create_accounts(&[account(1, 10)]).await.unwrap();

    let pay = |id: u128, debit: u128, credit: u128, on: u32| LedgerTransfer {
        id: TransferId::new(id),
        debit_account_id: AccountId::new(debit),
        credit_account_id: AccountId::new(credit),
        amount: 1,
        ledger: on,
        code: 1,
        ..LedgerTransfer::default()
    };
    for batch in [[pay(1, 1, 3, 10)], [pay(2, 1, 3, 20)], [pay(3, 1, 2, 20)]] {
        let answer = ledger.create_transfers(&batch).await.unwrap().remove(0);
        assert_eq!(answer, Err(TransferRejection::LedgerMismatch), "{batch:?}");
    }
    ledger.create_transfers(&[pay(4, 1, 2, 10)]).await.unwrap()[0]
        .clone()
        .unwrap();
    // Reusing the id from the other ledger is a conflict.
    let reuse = ledger.create_transfers(&[pay(4, 3, 4, 20)]).await.unwrap();
    assert!(
        matches!(reuse[0], Err(TransferRejection::Conflict(_))),
        "{reuse:?}"
    );
}
