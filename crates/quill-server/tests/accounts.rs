//! Account flows against a real Postgres and an in-memory ledger.
//! Needs `DATABASE_URL` (`make up`); each test gets its own database.
#![allow(clippy::unwrap_used)] // test helpers

mod common;

use std::{sync::Arc, time::Duration};

use common::{FakeLedger, acme_spec, register};
use quill_sdk::{AccountId, AccountStatus, AccountType, Currency};
use quill_server::{
    accounts::{AccountError, AccountService, NewAccount},
    ledger::{AccountFlags, BackendError, StatusChange},
    programs::Program,
};
use sqlx::PgPool;

fn service(pool: &PgPool) -> (AccountService, Arc<FakeLedger>) {
    let ledger = Arc::new(FakeLedger::up());
    (AccountService::new(pool.clone(), ledger.clone()), ledger)
}

async fn bootstrapped(pool: &PgPool) -> (AccountService, Arc<FakeLedger>, Program) {
    let (svc, ledger) = service(pool);
    let program = register(pool, &acme_spec()).await;
    common::provision_all(&svc, &program).await;
    (svc, ledger, program)
}

fn fbo(currency: Currency) -> NewAccount {
    fbo_at(currency, &format!("000123-{currency}"))
}

fn fbo_at(currency: Currency, bank_account_number: &str) -> NewAccount {
    NewAccount::Fbo {
        currency,
        name: format!("assets:fbo:acme-bank:{}", currency.code().to_lowercase()),
        sponsor_bank: "Acme Bank".into(),
        bank_account_number: bank_account_number.into(),
        account_holder_name: "Example Fintech Inc".into(),
        ledger: "core".into(),
    }
}

fn claim(number: &str, custodial: AccountId, currency: Currency) -> NewAccount {
    NewAccount::CustomerClaim {
        currency,
        account_number: number.into(),
        external_ref: "cust_42".into(),
        custodial_account_id: custodial,
    }
}

fn internal(account_type: AccountType, name: &str) -> NewAccount {
    NewAccount::Internal {
        account_type,
        currency: Currency::Usd,
        name: name.into(),
        description: String::new(),
        is_program_account: false,
        ledger: "core".into(),
        offset: None,
    }
}

/// The SQLSTATE of a failed raw statement.
fn sqlstate(err: sqlx::Error) -> String {
    err.as_database_error()
        .unwrap()
        .code()
        .unwrap()
        .into_owned()
}

#[sqlx::test]
async fn opens_an_fbo_and_a_claim_end_to_end(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();

    assert_eq!(deposit.status, AccountStatus::Active);
    assert_eq!(claim.status, AccountStatus::Active);
    assert!(claim.activated_at.is_some());

    // The Postgres id is the ledger id, and the ledger holds what Postgres expects.
    let in_ledger = ledger.account(claim.id).unwrap();
    assert_eq!(in_ledger.id, claim.id);
    // On the ledger allocated to the program's USD, which both accounts share.
    assert_eq!(
        in_ledger.ledger,
        ledger_of(&pool, "acme-debit", "USD").await
    );
    assert_eq!(ledger.account(deposit.id).unwrap().ledger, in_ledger.ledger);
    assert_eq!(in_ledger.code, 2);
    assert!(
        in_ledger
            .flags
            .contains(AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS)
    );
    assert!(
        ledger
            .account(deposit.id)
            .unwrap()
            .flags
            .contains(AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS)
    );
}

/// The ledger the server allocated to a program's currency.
async fn ledger_of(pool: &PgPool, program: &str, currency: &str) -> u32 {
    let id: i32 = sqlx::query_scalar(
        "SELECT ledger_id FROM program_ledgers WHERE program_id = $1 AND currency = $2",
    )
    .bind(program)
    .bind(currency)
    .fetch_one(pool)
    .await
    .unwrap();
    id.unsigned_abs()
}

async fn control_count(pool: &PgPool) -> usize {
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM accounts WHERE type = 'control'")
        .fetch_one(pool)
        .await
        .unwrap();
    usize::try_from(n).unwrap()
}

#[sqlx::test]
async fn onboarding_gives_each_programs_currency_its_own_ledger_and_one_control_account(
    pool: PgPool,
) {
    let (svc, ledger) = service(&pool);
    let acme = register(&pool, &acme_spec()).await;
    let other = register(&pool, &common::program_spec("other-credit")).await;
    // Nothing exists until a program is given a ledger.
    assert_eq!(control_count(&pool).await, 0);
    assert_eq!(ledger.account_count(), 0);

    let acme_usd = svc.provision_ledger(&acme, Currency::Usd).await.unwrap();
    let acme_eur = svc.provision_ledger(&acme, Currency::Eur).await.unwrap();
    let other_usd = svc.provision_ledger(&other, Currency::Usd).await.unwrap();
    // Three ledgers, three control accounts: one per ledger, and no two alike.
    assert_eq!(control_count(&pool).await, 3);
    assert_eq!(ledger.account_count(), 3);
    let ledgers: std::collections::HashSet<_> = [acme_usd, acme_eur, other_usd].into();
    assert_eq!(ledgers.len(), 3);

    // Each control account is on the ledger it serves, and active there.
    let controls: Vec<(String, String, i32, String)> = sqlx::query_as(
        "SELECT program_id, currency, tb_ledger, status::text FROM accounts WHERE type = 'control'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for (program, currency, tb_ledger, status) in controls {
        assert_eq!(
            tb_ledger.unsigned_abs(),
            ledger_of(&pool, &program, &currency).await
        );
        assert_eq!(status, "active");
    }

    // Provisioning again, or opening accounts, adds neither ledger nor control account.
    svc.provision_ledger(&acme, Currency::Usd).await.unwrap();
    let usd = svc.open_account(&acme, fbo(Currency::Usd)).await.unwrap();
    let theirs = svc
        .open_account(&other, fbo_at(Currency::Usd, "other-bank-account"))
        .await
        .unwrap();
    assert_eq!(control_count(&pool).await, 3);
    assert_eq!(usd.tb_ledger, acme_usd);
    assert_eq!(theirs.tb_ledger, other_usd);
    assert_ne!(usd.tb_ledger, theirs.tb_ledger);
}

#[sqlx::test]
async fn a_request_never_allocates_a_ledger(pool: PgPool) {
    let (svc, ledger) = service(&pool);
    let acme = register(&pool, &acme_spec()).await;
    svc.provision_ledger(&acme, Currency::Usd).await.unwrap();
    let before = ledger.account_count();

    // EUR was never declared for the program: the request fails, and no ledger,
    // control account or account is created.
    let err = svc
        .open_account(&acme, fbo(Currency::Eur))
        .await
        .unwrap_err();
    assert!(matches!(err, AccountError::Invalid(_)), "{err:?}");
    assert!(err.to_string().contains("EUR"), "{err}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM program_ledgers")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    assert_eq!(control_count(&pool).await, 1);
    assert_eq!(ledger.account_count(), before);

    // A program that was never registered cannot get one either.
    let ghost = quill_server::programs::Program {
        id: "ghost".parse().unwrap(),
        processor: quill_sdk::Processor::Direct,
        created_at: chrono::Utc::now(),
    };
    assert!(svc.provision_ledger(&ghost, Currency::Usd).await.is_err());
    assert!(svc.open_account(&ghost, fbo(Currency::Usd)).await.is_err());
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM program_ledgers")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

#[sqlx::test]
async fn a_new_service_reuses_the_ledgers_that_are_already_allocated(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    let first = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();

    // A restart: an empty cache over the same database finds the same ledger
    // and does not open a second control account.
    let again = AccountService::new(pool.clone(), ledger.clone());
    let second = again
        .open_account(&program, internal(AccountType::Revenue, "revenue:fees:usd"))
        .await
        .unwrap();
    assert_eq!(second.tb_ledger, first.tb_ledger);
    assert_eq!(ledger.account(second.id).unwrap().ledger, first.tb_ledger);
    assert_eq!(control_count(&pool).await, Currency::ALL.len());
}

#[sqlx::test]
async fn a_cold_start_loads_every_allocated_ledger(pool: PgPool) {
    let (svc, ledger) = service(&pool);
    let acme = register(&pool, &acme_spec()).await;
    let other = register(&pool, &common::program_spec("other-credit")).await;
    svc.provision_ledger(&acme, Currency::Usd).await.unwrap();
    svc.provision_ledger(&other, Currency::Usd).await.unwrap();
    svc.provision_ledger(&acme, Currency::Eur).await.unwrap();

    let cold = AccountService::new(pool.clone(), ledger.clone());
    assert_eq!(cold.cached_ledgers(), 0);
    assert_eq!(cold.load_ledgers().await.unwrap(), 3);
    assert_eq!(cold.cached_ledgers(), 3);
    // Loading again changes nothing.
    assert_eq!(cold.load_ledgers().await.unwrap(), 3);
    assert_eq!(cold.cached_ledgers(), 3);
}

#[sqlx::test]
async fn a_miss_reloads_every_ledger_so_a_program_added_later_needs_no_restart(pool: PgPool) {
    let (first, ledger) = service(&pool);
    let acme = register(&pool, &acme_spec()).await;
    // A second instance starts before any program has a ledger.
    let second = AccountService::new(pool.clone(), ledger.clone());
    assert_eq!(second.load_ledgers().await.unwrap(), 0);

    // Meanwhile another instance onboards two programs.
    let other = register(&pool, &common::program_spec("other-credit")).await;
    let usd = first.provision_ledger(&acme, Currency::Usd).await.unwrap();
    first.provision_ledger(&other, Currency::Usd).await.unwrap();
    assert_eq!(second.cached_ledgers(), 0);

    // The second instance misses on one program, and learns both.
    let more = second
        .open_account(&acme, internal(AccountType::Revenue, "revenue:fees:usd"))
        .await
        .unwrap();
    assert_eq!(second.cached_ledgers(), 2);
    // It used the ledger the first instance allocated, and added no control account.
    assert_eq!(more.tb_ledger, usd);
    assert_eq!(control_count(&pool).await, 2);

    // A balance read on a ledger it has not seen does the same.
    let third = AccountService::new(pool.clone(), ledger.clone());
    assert_eq!(third.load_ledgers().await.unwrap(), 2);
    let late = register(&pool, &common::program_spec("late-comer")).await;
    first.provision_ledger(&late, Currency::Usd).await.unwrap();
    let late_fbo = first
        .open_account(&late, fbo_at(Currency::Usd, "late-bank-account"))
        .await
        .unwrap();
    assert_eq!(third.cached_ledgers(), 2);
    third.balance(&late, late_fbo.id).await.unwrap();
    assert_eq!(third.cached_ledgers(), 3);
    // Still the right program's ledger: another program's account is not found.
    assert!(matches!(
        third.balance(&other, late_fbo.id).await.unwrap_err(),
        AccountError::NotFound(_)
    ));
}

#[sqlx::test]
async fn a_freeze_opens_the_control_account_a_crash_left_behind(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();
    // The ledger was allocated but its control account never opened.
    sqlx::query("DELETE FROM internal_accounts WHERE type = 'control' AND currency = 'USD'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM accounts WHERE type = 'control' AND currency = 'USD'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(control_count(&pool).await, Currency::ALL.len() - 1);

    // A restarted instance has the ledger cached and never checks for it.
    let restarted = AccountService::new(pool.clone(), ledger.clone());
    restarted.load_ledgers().await.unwrap();
    assert!(
        restarted
            .freeze(&program, claim.id, "x")
            .await
            .unwrap()
            .enforced
    );
    assert!(ledger.is_closed(claim.id));
    assert_eq!(control_count(&pool).await, Currency::ALL.len());
}

#[sqlx::test]
async fn a_freeze_works_when_the_ledger_was_down_as_the_control_account_was_opened(pool: PgPool) {
    let (svc, ledger) = service(&pool);
    let program = register(&pool, &acme_spec()).await;
    // The ledger is given while TigerBeetle is down: its control account is left pending.
    ledger.set_down(true);
    svc.provision_ledger(&program, Currency::Usd).await.unwrap();
    ledger.set_down(false);
    let pending_controls: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM accounts WHERE type = 'control' AND status = 'pending'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending_controls, 1);

    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();
    // The first freeze finishes the control account on the way.
    assert!(svc.freeze(&program, claim.id, "x").await.unwrap().enforced);
    assert!(ledger.is_closed(claim.id));
}

#[sqlx::test]
async fn an_account_stays_pending_while_the_ledger_is_down_and_the_sweep_finishes_it(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    ledger.set_down(true);
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    assert_eq!(deposit.status, AccountStatus::Pending);
    assert!(deposit.activated_at.is_none());
    assert!(ledger.account(deposit.id).is_none());

    ledger.set_down(false);
    let report = svc.sync_unconfirmed(Duration::ZERO).await.unwrap();
    assert_eq!(report.activated, 1);
    assert_eq!(
        svc.get(deposit.id).await.unwrap().status,
        AccountStatus::Active
    );
    assert!(ledger.account(deposit.id).is_some());
}

#[sqlx::test]
async fn activating_twice_is_harmless(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let before = ledger.create_calls();
    svc.activate(deposit.id).await.unwrap();
    // Already active: no second ledger call at all.
    assert_eq!(ledger.create_calls(), before);
}

#[sqlx::test]
async fn a_ledger_conflict_is_an_error_and_the_row_stays_pending(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    ledger.set_conflict_on_create(true);
    let err = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap_err();
    assert!(
        matches!(err, AccountError::Ledger(BackendError::Conflict(_))),
        "{err:?}"
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM accounts WHERE status = 'pending' AND type = 'fbo'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 1);
}

#[sqlx::test]
async fn a_claim_needs_an_active_fbo_in_its_own_currency(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    let usd = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let err = svc
        .open_account(&program, claim("BO-1", usd.id, Currency::Eur))
        .await
        .unwrap_err();
    assert!(matches!(err, AccountError::Invalid(_)), "{err:?}");

    ledger.set_down(true);
    let staged = svc
        .open_account(&program, fbo(Currency::Eur))
        .await
        .unwrap();
    assert_eq!(staged.status, AccountStatus::Pending);
    let err = svc
        .open_account(&program, claim("BO-2", staged.id, Currency::Eur))
        .await
        .unwrap_err();
    assert!(matches!(err, AccountError::InvalidState(_)), "{err:?}");

    let err = svc
        .open_account(&program, claim("BO-3", AccountId::new(7), Currency::Usd))
        .await
        .unwrap_err();
    assert!(matches!(err, AccountError::Invalid(_)), "{err:?}");
}

#[sqlx::test]
async fn account_numbers_and_names_cannot_repeat(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    svc.open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();
    let err = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap_err();
    assert!(matches!(err, AccountError::Conflict(_)), "{err:?}");
    let err = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap_err();
    assert!(matches!(err, AccountError::Conflict(_)), "{err:?}");
}

#[sqlx::test]
async fn rejects_bad_input(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    svc.open_account(&program, internal(AccountType::Revenue, "revenue:fees"))
        .await
        .unwrap();
    let blank = internal(AccountType::Expense, "  ");
    assert!(matches!(
        svc.open_account(&program, blank).await.unwrap_err(),
        AccountError::Invalid(_)
    ));
}

#[sqlx::test]
async fn freezing_closes_the_ledger_account_and_unfreezing_voids_that_same_transfer(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();

    let frozen = svc
        .freeze(&program, claim.id, "suspected fraud")
        .await
        .unwrap();
    assert!(frozen.enforced);
    assert_eq!(frozen.account.status, AccountStatus::Frozen);
    assert!(ledger.is_closed(claim.id));
    let closing = frozen.account.tb_closing_transfer_id.unwrap();
    assert_eq!(
        svc.classify_rejection(claim.id).await.unwrap(),
        AccountStatus::Frozen
    );

    let open_again = svc.unfreeze(&program, claim.id, "cleared").await.unwrap();
    assert!(open_again.enforced);
    assert_eq!(open_again.account.status, AccountStatus::Active);
    assert!(open_again.account.tb_closing_transfer_id.is_none());
    assert!(!ledger.is_closed(claim.id));

    let applied = ledger.applied();
    let StatusChange::Unfreeze { pending, .. } = applied.last().copied().unwrap() else {
        panic!("last change was {:?}", applied.last());
    };
    assert_eq!(pending, closing);
}

#[sqlx::test]
async fn an_unreachable_ledger_leaves_the_freeze_recorded_and_the_sweep_resends_the_same_transfer(
    pool: PgPool,
) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();

    ledger.set_down(true);
    let frozen = svc.freeze(&program, claim.id, "fraud").await.unwrap();
    assert!(
        !frozen.enforced,
        "recorded, but the ledger has not confirmed it"
    );
    assert_eq!(frozen.account.status, AccountStatus::Frozen);
    assert!(!ledger.is_closed(claim.id));

    // No second status change may overtake the unconfirmed one.
    let err = svc.unfreeze(&program, claim.id, "oops").await.unwrap_err();
    assert!(matches!(err, AccountError::ChangeInFlight(_)), "{err:?}");

    ledger.set_down(false);
    let report = svc.sync_unconfirmed(Duration::ZERO).await.unwrap();
    assert_eq!(report.changes_confirmed, 1);
    assert!(ledger.is_closed(claim.id));
    let StatusChange::Freeze { closing, .. } = ledger.applied()[0] else {
        panic!("not a freeze");
    };
    assert_eq!(Some(closing), frozen.account.tb_closing_transfer_id);

    // Confirmed now, so a second sweep has nothing to do.
    assert_eq!(
        svc.sync_unconfirmed(Duration::ZERO)
            .await
            .unwrap()
            .changes_confirmed,
        0
    );
}

#[sqlx::test]
async fn status_changes_follow_the_lifecycle(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();

    assert!(matches!(
        svc.unfreeze(&program, claim.id, "x").await.unwrap_err(),
        AccountError::InvalidState(_)
    ));
    svc.freeze(&program, claim.id, "x").await.unwrap();
    assert!(matches!(
        svc.freeze(&program, claim.id, "again").await.unwrap_err(),
        AccountError::InvalidState(_)
    ));
    assert!(matches!(
        svc.freeze(&program, claim.id, "  ").await.unwrap_err(),
        AccountError::Invalid(_)
    ));
    assert!(matches!(
        svc.freeze(&program, AccountId::new(9), "x")
            .await
            .unwrap_err(),
        AccountError::NotFound(_)
    ));
}

#[sqlx::test]
async fn control_accounts_cannot_be_frozen_or_closed(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    // The control account appears with the program's first USD account.
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let control: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM accounts WHERE type = 'control' AND currency = 'USD'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let id = AccountId::from_uuid(control);
    // A program cannot see a control account, let alone change it.
    assert!(matches!(
        svc.freeze(&program, id, "x").await.unwrap_err(),
        AccountError::NotFound(_)
    ));
    let other = svc
        .open_account(
            &program,
            internal(AccountType::Settlement, "assets:settlement:usd"),
        )
        .await
        .unwrap();
    assert!(matches!(
        svc.close(&program, id, other.id, "x").await.unwrap_err(),
        AccountError::NotFound(_)
    ));
    // Nor can it be a sweep destination.
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();
    assert!(matches!(
        svc.close(&program, claim.id, id, "x").await.unwrap_err(),
        AccountError::NotFound(_)
    ));
}

#[sqlx::test]
async fn closing_sweeps_then_blocks_and_cannot_be_reversed(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();
    let payout = svc
        .open_account(
            &program,
            internal(AccountType::Settlement, "assets:settlement:payouts:usd"),
        )
        .await
        .unwrap();

    let closed = svc
        .close(&program, claim.id, payout.id, "customer left")
        .await
        .unwrap();
    assert!(closed.enforced);
    assert_eq!(closed.account.status, AccountStatus::Closed);
    assert!(closed.account.closed_at.is_some());
    assert!(ledger.is_closed(claim.id));
    let StatusChange::Close { sweep_to, side, .. } = ledger.applied().pop().unwrap() else {
        panic!("not a close");
    };
    assert_eq!(sweep_to, payout.id);
    // A claim is a liability: it empties on the credit side.
    assert_eq!(side, quill_server::ledger::NormalSide::Credit);

    assert!(matches!(
        svc.unfreeze(&program, claim.id, "x").await.unwrap_err(),
        AccountError::InvalidState(_)
    ));
    assert!(matches!(
        svc.freeze(&program, claim.id, "x").await.unwrap_err(),
        AccountError::InvalidState(_)
    ));
}

#[sqlx::test]
async fn close_needs_a_valid_open_destination_and_an_unfrozen_account(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();
    let eur = svc
        .open_account(
            &program,
            NewAccount::Internal {
                account_type: AccountType::Settlement,
                currency: Currency::Eur,
                name: "assets:settlement:eur".into(),
                description: String::new(),
                is_program_account: false,
                ledger: "core".into(),
                offset: None,
            },
        )
        .await
        .unwrap();

    assert!(matches!(
        svc.close(&program, claim.id, claim.id, "x")
            .await
            .unwrap_err(),
        AccountError::Invalid(_)
    ));
    assert!(matches!(
        svc.close(&program, claim.id, eur.id, "x")
            .await
            .unwrap_err(),
        AccountError::Invalid(_)
    ));
    assert!(matches!(
        svc.close(&program, claim.id, AccountId::new(5), "x")
            .await
            .unwrap_err(),
        AccountError::NotFound(_)
    ));

    svc.freeze(&program, claim.id, "x").await.unwrap();
    assert!(matches!(
        svc.close(&program, claim.id, deposit.id, "x")
            .await
            .unwrap_err(),
        AccountError::InvalidState(_)
    ));
}

// ---- Schema invariants: rules a code path must not be able to forget. ----

async fn raw_account(
    pool: &PgPool,
    id: uuid::Uuid,
    account_type: &str,
    kind: &str,
    currency: &str,
    ledger: i32,
) -> sqlx::Result<()> {
    // The account sits on a ledger of the program `bootstrapped` registers.
    sqlx::query(
        "INSERT INTO program_ledgers (program_id, currency, ledger_id) \
         VALUES ('acme-debit', upper($1), $2) ON CONFLICT DO NOTHING",
    )
    .bind(currency)
    .bind(ledger)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO accounts (id, type, kind, currency, tb_ledger, tb_code, program_id) \
         VALUES ($1, $2::account_type, $3::account_kind, $4, $5, 1, 'acme-debit')",
    )
    .bind(id)
    .bind(account_type)
    .bind(kind)
    .bind(currency)
    .bind(ledger)
    .execute(pool)
    .await
    .map(drop)
}

#[sqlx::test]
async fn schema_rejects_a_kind_that_does_not_match_the_type(pool: PgPool) {
    register(&pool, &acme_spec()).await;
    let err = raw_account(&pool, uuid::Uuid::from_u128(1), "fbo", "asset", "USD", 840)
        .await
        .unwrap_err();
    assert_eq!(sqlstate(err), "23514");
}

#[sqlx::test]
async fn schema_rejects_a_currency_that_is_not_an_iso_code(pool: PgPool) {
    register(&pool, &acme_spec()).await;
    let err = raw_account(
        &pool,
        uuid::Uuid::from_u128(1),
        "fbo",
        "liability",
        "usd",
        840,
    )
    .await
    .unwrap_err();
    assert_eq!(sqlstate(err), "23514");
}

#[sqlx::test]
async fn schema_rejects_a_claim_in_a_different_currency_from_its_fbo(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let eur_claim = uuid::Uuid::from_u128(2);
    // On the EUR ledger the program already has.
    let eur_ledger = i32::try_from(ledger_of(&pool, "acme-debit", "EUR").await).unwrap();
    raw_account(
        &pool,
        eur_claim,
        "customer_claim",
        "liability",
        "EUR",
        eur_ledger,
    )
    .await
    .unwrap();
    let err = sqlx::query(
        "INSERT INTO customer_accounts \
         (account_id, type, currency, program_id, account_number, external_ref, custodial_account_id) \
         VALUES ($1, 'customer_claim', 'EUR', 'acme-debit', 'BO-9', 'c', $2)",
    )
    .bind(eur_claim)
    .bind(deposit.id.to_uuid())
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(sqlstate(err), "23503");
}

#[sqlx::test]
async fn schema_freezes_the_ledger_shape_and_the_account_number(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();

    for set in [
        "tb_code = 99",
        "tb_ledger = 978, currency = 'EUR'",
        "tb_flags = 0",
        "program_id = NULL",
        "id = gen_random_uuid()",
    ] {
        let err = sqlx::query(&format!("UPDATE accounts SET {set} WHERE id = $1"))
            .bind(claim.id.to_uuid())
            .execute(&pool)
            .await
            .unwrap_err();
        assert!(
            ["23000", "23503"].contains(&sqlstate(err).as_str()),
            "{set}"
        );
    }
    let err =
        sqlx::query("UPDATE customer_accounts SET account_number = 'BO-2' WHERE account_id = $1")
            .bind(claim.id.to_uuid())
            .execute(&pool)
            .await
            .unwrap_err();
    assert_eq!(sqlstate(err), "23000");
}

#[sqlx::test]
async fn schema_rejects_illegal_status_transitions(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();
    let payout = svc
        .open_account(
            &program,
            internal(AccountType::Settlement, "assets:settlement:usd"),
        )
        .await
        .unwrap();
    svc.close(&program, claim.id, payout.id, "x").await.unwrap();

    // closed is terminal, even with every other column made consistent.
    let err = sqlx::query(
        "UPDATE accounts SET status = 'active', closed_at = NULL, tb_closing_transfer_id = NULL WHERE id = $1",
    )
    .bind(claim.id.to_uuid())
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(sqlstate(err), "23000");
}

#[sqlx::test]
async fn only_customer_claims_can_be_frozen(pool: PgPool) {
    let (svc, ledger, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let mut internal_accounts = vec![deposit];
    for (i, account_type) in [
        AccountType::Reserve,
        AccountType::Revenue,
        AccountType::Expense,
        AccountType::Suspense,
        AccountType::Settlement,
        AccountType::Equity,
        AccountType::Liability,
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("{account_type:?}:{i}").to_lowercase();
        internal_accounts.push(
            svc.open_account(&program, internal(account_type, &name))
                .await
                .unwrap(),
        );
    }
    let control: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM accounts WHERE type = 'control' AND currency = 'USD'")
            .fetch_one(&pool)
            .await
            .unwrap();
    // The control account is not the program's to freeze at all.
    let control = AccountId::from_uuid(control);
    assert!(matches!(
        svc.freeze(&program, control, "x").await.unwrap_err(),
        AccountError::NotFound(_)
    ));
    assert!(!ledger.is_closed(control));

    // Every internal account is refused, and nothing reaches the ledger.
    for account in &internal_accounts {
        let err = svc.freeze(&program, account.id, "x").await.unwrap_err();
        assert!(
            matches!(err, AccountError::Invalid(_)),
            "{:?}: {err:?}",
            account.account_type
        );
        assert_eq!(
            svc.get(account.id).await.unwrap().status,
            AccountStatus::Active
        );
        assert!(!ledger.is_closed(account.id));
    }
    assert!(ledger.applied().is_empty());

    // A customer's claim still can be.
    let claim = svc
        .open_account(
            &program,
            claim("BO-1", deposit_id(&internal_accounts), Currency::Usd),
        )
        .await
        .unwrap();
    assert!(
        svc.freeze(&program, claim.id, "fraud")
            .await
            .unwrap()
            .enforced
    );
    assert!(ledger.is_closed(claim.id));
}

fn deposit_id(accounts: &[quill_server::accounts::Account]) -> AccountId {
    accounts
        .iter()
        .find(|a| a.account_type == AccountType::Fbo)
        .unwrap()
        .id
}

#[sqlx::test]
async fn schema_rejects_freezing_anything_but_a_claim(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();

    // Every other column made consistent, so only the rule itself is tested.
    let err = sqlx::query(
        "UPDATE accounts SET status = 'frozen', frozen_at = now(), \
         tb_closing_transfer_id = gen_random_uuid() WHERE id = $1",
    )
    .bind(deposit.id.to_uuid())
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(sqlstate(err), "23514");
    assert_eq!(
        stored_status(&pool, deposit.id).await,
        AccountStatus::Active,
        "the refused update left the account active"
    );
}

#[sqlx::test]
async fn schema_keeps_names_and_emails_out_of_customer_references(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let claim = svc
        .open_account(&program, claim("BO-1", deposit.id, Currency::Usd))
        .await
        .unwrap();

    for value in ["jane@example.com", "Jane Doe", ""] {
        let err =
            sqlx::query("UPDATE customer_accounts SET external_ref = $1 WHERE account_id = $2")
                .bind(value)
                .bind(claim.id.to_uuid())
                .execute(&pool)
                .await
                .unwrap_err();
        assert_eq!(sqlstate(err), "23514", "{value:?}");
    }
}

async fn stored_status(pool: &PgPool, id: AccountId) -> AccountStatus {
    sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(id.to_uuid())
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn schema_says_an_fbo_is_always_a_program_account(pool: PgPool) {
    let (svc, _, program) = bootstrapped(&pool).await;
    let deposit = svc
        .open_account(&program, fbo(Currency::Usd))
        .await
        .unwrap();
    let err = sqlx::query(
        "UPDATE internal_accounts SET is_program_account = false WHERE account_id = $1",
    )
    .bind(deposit.id.to_uuid())
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(sqlstate(err), "23514");
}
