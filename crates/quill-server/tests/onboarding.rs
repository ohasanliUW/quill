//! Onboarding programs from YAML against a real Postgres and an in-memory
//! ledger. Needs `DATABASE_URL` (`make up`); each test gets its own database.
#![allow(clippy::unwrap_used)] // tests

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use common::FakeLedger;
use quill_sdk::{AccountStatus, AccountType, ProgramId};
use quill_server::{
    accounts::{AccountFilter, AccountService, NewAccount},
    programs::{
        ProgramService,
        onboarding::{apply, load_dir},
    },
};
use sqlx::PgPool;

fn program_yaml(program_id: &str, bank_account: &str) -> String {
    format!(
        r#"
program_id: {program_id}
processor: marqeta
internal_accounts:
  - type: fbo
    currency: USD
    name: assets:fbo:usd
    sponsor_bank: Acme Bank
    bank_account_number: "{bank_account}"
    account_holder_name: Fintech FBO
  - type: revenue
    currency: USD
    name: revenue:interchange:usd
    description: Interchange income
  - type: settlement
    currency: USD
    name: assets:settlement:usd
"#
    )
}

/// A directory of files, removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str, files: &[(&str, String)]) -> Self {
        let dir = std::env::temp_dir().join(format!("quill-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (file, text) in files {
            fs::write(dir.join(file), text).unwrap();
        }
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Env {
    programs: ProgramService,
    accounts: AccountService,
    ledger: Arc<FakeLedger>,
}

async fn env(pool: &PgPool) -> Env {
    let ledger = Arc::new(FakeLedger::up());
    let accounts = AccountService::new(pool.clone(), ledger.clone());
    Env {
        programs: ProgramService::new(pool.clone()),
        accounts,
        ledger,
    }
}

async fn onboard(env: &Env, dir: &Dir) -> anyhow::Result<()> {
    let files = load_dir(dir.path())?;
    apply(&env.programs, &env.accounts, &files).await
}

async fn accounts_of(env: &Env, program: &str) -> Vec<quill_server::accounts::AccountRecord> {
    let program = env.programs.get(&program.parse().unwrap()).await.unwrap();
    let (records, next) = env
        .accounts
        .list(&program, &AccountFilter::default(), Some(200))
        .await
        .unwrap();
    assert!(next.is_none());
    records
}

#[sqlx::test]
async fn creates_the_program_and_its_accounts_on_one_ledger(pool: PgPool) {
    let env = env(&pool).await;
    let dir = Dir::new(
        "creates",
        &[("acme.yaml", program_yaml("acme-debit", "111"))],
    );
    onboard(&env, &dir).await.unwrap();

    let program = env
        .programs
        .get(&"acme-debit".parse::<ProgramId>().unwrap())
        .await
        .unwrap();
    assert_eq!(program.processor, quill_sdk::Processor::Marqeta);

    let accounts = accounts_of(&env, "acme-debit").await;
    let types: Vec<_> = accounts.iter().map(|r| r.account.account_type).collect();
    assert_eq!(
        types,
        [
            AccountType::Fbo,
            AccountType::Revenue,
            AccountType::Settlement
        ]
    );
    for record in &accounts {
        assert_eq!(record.account.status, AccountStatus::Active);
        // All on the one ledger of the program's USD.
        let in_ledger = env.ledger.account(record.account.id).unwrap();
        assert_eq!(in_ledger.ledger, record.account.tb_ledger);
    }
    let ledgers: std::collections::HashSet<_> =
        accounts.iter().map(|r| r.account.tb_ledger).collect();
    assert_eq!(ledgers.len(), 1);
    // The control account on that ledger is the server's, not the file's.
    assert_eq!(
        env.accounts.internal_names(&program).await.unwrap().len(),
        3
    );
}

#[sqlx::test]
async fn applying_the_same_files_again_changes_nothing(pool: PgPool) {
    let env = env(&pool).await;
    let dir = Dir::new("again", &[("acme.yaml", program_yaml("acme-debit", "111"))]);
    onboard(&env, &dir).await.unwrap();
    let before = accounts_of(&env, "acme-debit").await;
    let ledger_accounts = env.ledger.account_count();

    onboard(&env, &dir).await.unwrap();
    assert_eq!(accounts_of(&env, "acme-debit").await, before);
    assert_eq!(env.ledger.account_count(), ledger_accounts);
}

#[sqlx::test]
async fn a_second_run_finishes_what_an_outage_left_pending(pool: PgPool) {
    let env = env(&pool).await;
    let dir = Dir::new(
        "outage",
        &[("acme.yaml", program_yaml("acme-debit", "111"))],
    );
    env.ledger.set_down(true);
    onboard(&env, &dir).await.unwrap();
    let pending = accounts_of(&env, "acme-debit").await;
    assert!(
        pending
            .iter()
            .all(|r| r.account.status == AccountStatus::Pending)
    );

    env.ledger.set_down(false);
    onboard(&env, &dir).await.unwrap();
    let done = accounts_of(&env, "acme-debit").await;
    assert_eq!(done.len(), 3);
    assert!(
        done.iter()
            .all(|r| r.account.status == AccountStatus::Active)
    );
    assert_eq!(
        done.iter().map(|r| r.account.id).collect::<Vec<_>>(),
        pending.iter().map(|r| r.account.id).collect::<Vec<_>>(),
        "the same accounts, not new ones"
    );
}

#[sqlx::test]
async fn programs_may_declare_the_same_account_names(pool: PgPool) {
    let env = env(&pool).await;
    let dir = Dir::new(
        "two-programs",
        &[
            ("a.yaml", program_yaml("acme-debit", "111")),
            ("b.yaml", program_yaml("acme-credit", "222")),
        ],
    );
    onboard(&env, &dir).await.unwrap();
    let debit = accounts_of(&env, "acme-debit").await;
    let credit = accounts_of(&env, "acme-credit").await;
    assert_eq!((debit.len(), credit.len()), (3, 3));
    // Same names and currency, but each program has its own ledger.
    assert_ne!(debit[0].account.tb_ledger, credit[0].account.tb_ledger);
}

#[sqlx::test]
async fn a_program_cannot_change_its_processor(pool: PgPool) {
    let env = env(&pool).await;
    let first = Dir::new(
        "facts-1",
        &[("acme.yaml", program_yaml("acme-debit", "111"))],
    );
    onboard(&env, &first).await.unwrap();

    let changed = program_yaml("acme-debit", "111").replace("marqeta", "stripe");
    let dir = Dir::new("facts-2", &[("acme.yaml", changed)]);
    let err = format!("{:#}", onboard(&env, &dir).await.unwrap_err());
    assert!(
        err.contains("acme-debit") && err.contains("different processor"),
        "{err}"
    );
}

#[sqlx::test]
async fn onboarding_allocates_a_ledger_for_each_declared_currency_and_no_others(pool: PgPool) {
    let env = env(&pool).await;
    // The accounts are USD; the file adds EUR.
    let yaml = program_yaml("acme-debit", "111").replace(
        "processor: marqeta\n",
        "processor: marqeta\ncurrencies: [EUR]\n",
    );
    let dir = Dir::new("currencies-1", &[("acme.yaml", yaml.clone())]);
    onboard(&env, &dir).await.unwrap();

    let ledgers = |env: &Env| {
        let cold = AccountService::new(pool.clone(), env.ledger.clone());
        async move { cold.load_ledgers().await.unwrap() }
    };
    assert_eq!(ledgers(&env).await, 2);
    // A control account came with each ledger.
    let controls: i64 = sqlx::query_scalar("SELECT count(*) FROM accounts WHERE type = 'control'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(controls, 2);

    // A currency the program never declared has no ledger, and a request cannot make one.
    let program = env
        .programs
        .get(&"acme-debit".parse().unwrap())
        .await
        .unwrap();
    let gbp = NewAccount::Internal {
        account_type: AccountType::Revenue,
        currency: quill_sdk::Currency::Gbp,
        name: "revenue:fees:gbp".into(),
        description: String::new(),
        is_program_account: false,
        ledger: "core".into(),
        offset: None,
    };
    assert!(env.accounts.open_account(&program, gbp).await.is_err());
    assert_eq!(ledgers(&env).await, 2);

    // Declaring it later adds that ledger and leaves the others alone.
    let more = yaml.replace("currencies: [EUR]", "currencies: [EUR, GBP]");
    let dir = Dir::new("currencies-2", &[("acme.yaml", more)]);
    onboard(&env, &dir).await.unwrap();
    assert_eq!(ledgers(&env).await, 3);
}

/// The core settlement account and one of the bank's own.
fn two_ledger_yaml() -> String {
    format!(
        "{}  - type: settlement\n    currency: USD\n    name: bank:settlement:usd\n    \
         is_program_account: true\n    ledger: bank\n",
        program_yaml("acme-debit", "111")
    )
}

#[sqlx::test]
async fn an_account_lives_on_the_ledger_it_names(pool: PgPool) {
    let env = env(&pool).await;
    let dir = Dir::new("ledgers-1", &[("acme.yaml", two_ledger_yaml())]);
    onboard(&env, &dir).await.unwrap();

    let records = accounts_of(&env, "acme-debit").await;
    let ledger_of = |name: &str| {
        records
            .iter()
            .find(
                |r| matches!(&r.details, quill_sdk::AccountDetails::Internal(d) if d.name == name),
            )
            .unwrap()
            .account
            .tb_ledger
    };
    let (core, bank) = (
        ledger_of("assets:settlement:usd"),
        ledger_of("bank:settlement:usd"),
    );
    assert_ne!(core, bank);
    assert_eq!(ledger_of("assets:fbo:usd"), core);
    for r in &records {
        assert_eq!(
            env.ledger.account(r.account.id).unwrap().ledger,
            r.account.tb_ledger
        );
    }

    // Each ledger has its own control account.
    let controls: i64 = sqlx::query_scalar("SELECT count(*) FROM accounts WHERE type = 'control'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(controls, 2);

    // Applying the same file again changes nothing.
    let before = env.ledger.account_count();
    onboard(&env, &dir).await.unwrap();
    assert_eq!(env.ledger.account_count(), before);
}

#[sqlx::test]
async fn moving_an_account_to_another_ledger_is_a_clash(pool: PgPool) {
    let env = env(&pool).await;
    let first = Dir::new("ledgers-clash-1", &[("acme.yaml", two_ledger_yaml())]);
    onboard(&env, &first).await.unwrap();

    let moved = two_ledger_yaml().replace("    ledger: bank\n", "");
    let dir = Dir::new("ledgers-clash-2", &[("acme.yaml", moved)]);
    assert!(onboard(&env, &dir).await.is_err());
}

#[sqlx::test]
async fn an_account_whose_name_exists_with_other_facts_is_an_error(pool: PgPool) {
    let env = env(&pool).await;
    let first = Dir::new(
        "clash-1",
        &[("acme.yaml", program_yaml("acme-debit", "111"))],
    );
    onboard(&env, &first).await.unwrap();

    let changed = program_yaml("acme-debit", "111").replace("Interchange income", "Something else");
    let second = Dir::new("clash-2", &[("acme.yaml", changed)]);
    let err = format!("{:#}", onboard(&env, &second).await.unwrap_err());
    assert!(err.contains("internal_accounts[1]"), "{err}");
    assert!(err.contains("acme.yaml"), "{err}");
}

#[sqlx::test]
async fn accounts_missing_from_the_files_are_left_alone(pool: PgPool) {
    let env = env(&pool).await;
    let first = Dir::new(
        "extra-1",
        &[("acme.yaml", program_yaml("acme-debit", "111"))],
    );
    onboard(&env, &first).await.unwrap();

    let trimmed = program_yaml("acme-debit", "111").replace(
        "  - type: settlement\n    currency: USD\n    name: assets:settlement:usd\n",
        "",
    );
    let second = Dir::new("extra-2", &[("acme.yaml", trimmed)]);
    onboard(&env, &second).await.unwrap();
    assert_eq!(accounts_of(&env, "acme-debit").await.len(), 3);
}

#[sqlx::test]
async fn nothing_is_written_when_any_file_is_bad(pool: PgPool) {
    let env = env(&pool).await;
    let dir = Dir::new(
        "bad",
        &[
            ("a.yaml", program_yaml("acme-debit", "111")),
            ("b.yaml", "program_id: oops\nprocessor: nope\n".into()),
        ],
    );
    assert!(load_dir(dir.path()).is_err());
    assert!(env.programs.list().await.unwrap().is_empty());

    // The same program in two files is also caught before any write.
    let dir = Dir::new(
        "dup",
        &[
            ("a.yaml", program_yaml("acme-debit", "111")),
            ("b.yaml", program_yaml("acme-debit", "222")),
        ],
    );
    assert!(load_dir(dir.path()).is_err());
    assert!(env.programs.list().await.unwrap().is_empty());
}

#[test]
fn only_yaml_files_are_read_in_name_order() {
    let dir = Dir::new(
        "order",
        &[
            ("b.yml", program_yaml("bravo", "2")),
            ("a.yaml", program_yaml("alpha", "1")),
            ("notes.txt", "not yaml: [".into()),
            ("c.yaml.bak", "not yaml: [".into()),
        ],
    );
    let loaded = load_dir(dir.path()).unwrap();
    let ids: Vec<_> = loaded.iter().map(|f| f.file.program_id.as_str()).collect();
    assert_eq!(ids, ["alpha", "bravo"]);
    assert!(load_dir(&dir.path().join("missing")).is_err());
}

#[sqlx::test]
async fn the_shipped_programs_onboard(pool: PgPool) {
    let env = env(&pool).await;
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../programs");
    let files = load_dir(&shipped).unwrap();
    apply(&env.programs, &env.accounts, &files).await.unwrap();
    for id in ["bnpl-debit", "acme-debit", "test-fintech"] {
        assert!(env.programs.get(&id.parse().unwrap()).await.is_ok(), "{id}");
    }
}

#[sqlx::test]
async fn bnpl_debit_has_a_core_and_a_bank_ledger(pool: PgPool) {
    let env = env(&pool).await;
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../programs");
    let files = load_dir(&shipped).unwrap();
    apply(&env.programs, &env.accounts, &files).await.unwrap();

    let records = accounts_of(&env, "bnpl-debit").await;
    assert_eq!(records.len(), 12);
    assert!(
        records
            .iter()
            .all(|r| r.account.status == AccountStatus::Active)
    );

    // Bank accounts are on the bank ledger, our books on the core ledger.
    let ledger_of_name = |name: &str| {
        records
            .iter()
            .find(
                |r| matches!(&r.details, quill_sdk::AccountDetails::Internal(d) if d.name == name),
            )
            .unwrap_or_else(|| panic!("no account {name}"))
            .account
            .tb_ledger
    };
    let core = ledger_of_name("assets:settlement:usd");
    let bank = ledger_of_name("bank:assets:settlement:usd");
    assert_ne!(core, bank);
    for r in &records {
        let quill_sdk::AccountDetails::Internal(d) = &r.details else {
            continue;
        };
        let expect = if d.name.starts_with("bank:") {
            bank
        } else {
            core
        };
        assert_eq!(r.account.tb_ledger, expect, "{}", d.name);
        assert_eq!(
            d.is_program_account,
            d.name.starts_with("bank:"),
            "{}",
            d.name
        );
    }

    // Both FBOs sit on the bank ledger.
    for name in ["bank:assets:fbo:usd", "bank:assets:funding:usd"] {
        assert_eq!(r_type(&records, name), AccountType::Fbo);
        assert_eq!(ledger_of_name(name), bank);
    }
    // A claim is opened against either FBO, and lives on the core ledger.
    let program = env
        .programs
        .get(&"bnpl-debit".parse().unwrap())
        .await
        .unwrap();
    for (number, fbo_name) in [
        ("U-1", "bank:assets:fbo:usd"),
        ("L-1", "bank:assets:funding:usd"),
    ] {
        let fbo = records
            .iter()
            .find(|r| matches!(&r.details, quill_sdk::AccountDetails::Internal(d) if d.name == fbo_name))
            .unwrap()
            .account
            .id;
        let claim = env
            .accounts
            .open_account(
                &program,
                NewAccount::CustomerClaim {
                    currency: quill_sdk::Currency::Usd,
                    account_number: number.into(),
                    external_ref: "user_1".into(),
                    custodial_account_id: fbo,
                },
            )
            .await
            .unwrap();
        assert_eq!(claim.tb_ledger, core, "{number}");
    }
}

fn r_type(records: &[quill_server::accounts::AccountRecord], name: &str) -> AccountType {
    records
        .iter()
        .find(|r| matches!(&r.details, quill_sdk::AccountDetails::Internal(d) if d.name == name))
        .unwrap()
        .account
        .account_type
}
