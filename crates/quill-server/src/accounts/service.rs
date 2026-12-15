//! The flows that keep Postgres metadata and the ledger in step.
//!
//! Opening an account is write-last, read-first (book App. B): the row is
//! staged `pending` here, the account is created in the ledger, and only then
//! does the row turn `active`. A crash between the steps leaves an inert
//! pending row, never money in an account nothing can trace.
//!
//! Freezing works the same way. Postgres records the intent, the ledger
//! enforces it, and the hot path never reads Postgres: a frozen account is a
//! closed account in the ledger, so a transfer simply fails there. Postgres is
//! read only afterwards, to explain a rejection ([`AccountService::classify_rejection`]).

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, PoisonError, RwLock},
    time::Duration,
};

use chrono::Utc;
use quill_sdk::{
    AccountDetails, AccountId, AccountKind, AccountStatus, AccountType, Amount, Balance, Currency,
    DEFAULT_LEDGER, Offset, ProgramId, SignedAmount,
};
use sqlx::PgPool;

use super::{
    model::{
        self, Account, AccountFilter, AccountRecord, NewAccount, Role, StatusChangeRecord,
        ValidationError,
    },
    repo,
};
use crate::{
    ledger::{BackendError, LedgerBackend, StatusChange},
    programs::{
        Program,
        ledgers::{self, LedgerCache},
    },
    tigerbeetle::{new_account_id, new_transfer_id},
};

#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error("invalid account: {0}")]
    Invalid(String),
    #[error("account {0} not found")]
    NotFound(AccountId),
    #[error("{0}")]
    InvalidState(String),
    /// A uniqueness rule was hit: a repeated name, account number or bank account.
    #[error("already exists: {0}")]
    Conflict(String),
    /// An earlier status change is not yet confirmed by the ledger. Changing
    /// status again before then could reorder them.
    #[error("account {0} has a status change the ledger has not confirmed yet")]
    ChangeInFlight(AccountId),
    /// The two stores disagree about an account; reconciliation's business.
    #[error("{0}")]
    Inconsistent(String),
    #[error("no control account for {1} in program {0}")]
    MissingControl(ProgramId, Currency),
    #[error(transparent)]
    Ledger(#[from] BackendError),
    #[error("database error")]
    Database(#[source] sqlx::Error),
}

impl From<ValidationError> for AccountError {
    fn from(e: ValidationError) -> Self {
        Self::Invalid(e.0)
    }
}

impl From<sqlx::Error> for AccountError {
    fn from(e: sqlx::Error) -> Self {
        match e.as_database_error() {
            Some(db) if db.is_unique_violation() => {
                Self::Conflict(db.constraint().unwrap_or("unique constraint").to_owned())
            }
            _ => Self::Database(e),
        }
    }
}

/// The outcome of a repeatable open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opened {
    Created(Account),
    /// The request repeated an earlier one; this is that account.
    Existing(Account),
}

/// The default and largest page size of [`AccountService::list`].
pub const DEFAULT_PAGE: u32 = 50;
pub const MAX_PAGE: u32 = 200;

/// The result of a status change. `enforced` is false while the ledger has not
/// confirmed it: the change is recorded and will be retried, but until then
/// the ledger still lets the account transact (freeze) or still blocks it
/// (unfreeze).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusOutcome {
    pub account: Account,
    pub enforced: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncReport {
    pub activated: usize,
    pub changes_confirmed: usize,
    pub failed: usize,
}

#[derive(Clone)]
pub struct AccountService {
    db: PgPool,
    ledger: Arc<dyn LedgerBackend>,
    /// The ledger of each program and currency. Ids never change, so it only
    /// fills.
    ledgers: LedgerCache,
    /// The role of each account of a paired ledger. An account's offset never
    /// changes, so like the ledgers this only fills.
    roles: Arc<RwLock<HashMap<AccountId, Role>>>,
}

impl AccountService {
    pub fn new(db: PgPool, ledger: Arc<dyn LedgerBackend>) -> Self {
        Self {
            db,
            ledger,
            ledgers: LedgerCache::default(),
            roles: Arc::default(),
        }
    }

    /// Loads every allocated ledger into the cache and returns how many there
    /// are. Run once at startup, so requests start with a warm cache; it also
    /// runs on any miss.
    pub async fn load_ledgers(&self) -> Result<usize, AccountError> {
        let all = ledgers::load_all(&self.db).await?;
        for (program, currency, name, ledger, paired) in &all {
            self.ledgers.insert(program, *currency, name, *ledger);
            if *paired {
                self.ledgers.set_paired(*ledger);
            }
        }
        Ok(all.len())
    }

    /// How many ledgers the cache holds.
    pub fn cached_ledgers(&self) -> usize {
        self.ledgers.len()
    }

    /// Gives a program its `core` ledger for a currency. See
    /// [`Self::provision_named_ledger`].
    pub async fn provision_ledger(
        &self,
        program: &Program,
        currency: Currency,
    ) -> Result<u32, AccountError> {
        self.provision_named_ledger(program, currency, DEFAULT_LEDGER)
            .await
    }

    /// Gives a program a named ledger for a currency, and opens on it the
    /// control account that its freezes need. This is the only place a ledger
    /// is allocated, and it is part of onboarding the program: the rest of the
    /// server only reads ledgers. Repeating it is harmless.
    pub async fn provision_named_ledger(
        &self,
        program: &Program,
        currency: Currency,
        name: &str,
    ) -> Result<u32, AccountError> {
        self.provision_ledger_with(program, currency, name, false)
            .await
    }

    /// Like [`Self::provision_named_ledger`], and says whether the ledger is
    /// paired: every account on it declares an offset, and the transfer
    /// service books the cash leg of each transfer. Pairing is fixed when the
    /// ledger is allocated, so asking for the other later is an error.
    pub async fn provision_ledger_with(
        &self,
        program: &Program,
        currency: Currency,
        name: &str,
        paired: bool,
    ) -> Result<u32, AccountError> {
        let (ledger, was_paired) =
            ledgers::ensure(&self.db, &program.id, currency, name, paired).await?;
        if was_paired != paired {
            return Err(AccountError::Conflict(format!(
                "the {name} {currency} ledger is {}, and that cannot change",
                if was_paired { "paired" } else { "not paired" }
            )));
        }
        self.ensure_control(&program.id, currency, name, ledger)
            .await?;
        self.ledgers.insert(&program.id, currency, name, ledger);
        if paired {
            self.ledgers.set_paired(ledger);
        }
        Ok(ledger)
    }

    /// How each of `ids` moves with cash. Postgres is read only for ids the
    /// cache has not seen, and an id that is no account is left out.
    pub(crate) async fn roles(
        &self,
        ids: &[AccountId],
    ) -> Result<HashMap<AccountId, Role>, AccountError> {
        let read = |roles: &HashMap<AccountId, Role>| -> HashMap<AccountId, Role> {
            ids.iter()
                .filter_map(|id| roles.get(id).map(|r| (*id, *r)))
                .collect()
        };
        let known = read(&self.roles.read().unwrap_or_else(PoisonError::into_inner));
        if known.len() == ids.iter().collect::<HashSet<_>>().len() {
            return Ok(known);
        }
        let missing: Vec<AccountId> = ids
            .iter()
            .filter(|id| !known.contains_key(id))
            .copied()
            .collect();
        let found = repo::roles(&self.db, &missing).await?;
        let mut roles = self.roles.write().unwrap_or_else(PoisonError::into_inner);
        roles.extend(found);
        Ok(read(&roles))
    }

    /// Is the ledger paired? A ledger the cache does not know is reloaded, and
    /// one still unknown is not paired.
    pub(crate) async fn is_paired(&self, ledger: u32) -> Result<bool, AccountError> {
        if self.ledgers.owner(ledger).is_none() {
            self.load_ledgers().await?;
        }
        Ok(self.ledgers.is_paired(ledger))
    }

    /// The TigerBeetle ledger of that name holding the program's accounts of a
    /// currency.
    ///
    /// Read from the cache, or on a miss from the database, which reloads every
    /// ledger so that a program added since startup is found without a
    /// restart. A program with no ledger for the currency is an error: nothing
    /// is allocated here, so a request cannot create one.
    pub(crate) async fn ledger_of(
        &self,
        program: &Program,
        currency: Currency,
        name: &str,
    ) -> Result<u32, AccountError> {
        if let Some(ledger) = self.ledgers.get(&program.id, currency, name) {
            return Ok(ledger);
        }
        self.load_ledgers().await?;
        self.ledgers
            .get(&program.id, currency, name)
            .ok_or_else(|| {
                AccountError::Invalid(format!(
                    "program {} has no {name} ledger in {currency}; declare the currency, or an \
                     account on that ledger, in its program file",
                    program.id
                ))
            })
    }

    /// The program and currency a ledger belongs to. A miss reloads every
    /// ledger from the database; a ledger still unknown after that is none of
    /// ours.
    pub(crate) async fn owner_of(
        &self,
        ledger: u32,
    ) -> Result<Option<(ProgramId, Currency)>, AccountError> {
        if let Some(owner) = self.ledgers.owner(ledger) {
            return Ok(Some(owner));
        }
        self.load_ledgers().await?;
        Ok(self.ledgers.owner(ledger))
    }

    /// Opens the control account of a ledger unless it has one: the
    /// zero-amount counterparty of that ledger's freeze transfers, which
    /// TigerBeetle needs on the same ledger as the frozen account. Safe to run
    /// from several instances at once.
    async fn ensure_control(
        &self,
        program: &ProgramId,
        currency: Currency,
        ledger_name: &str,
        ledger: u32,
    ) -> Result<(), AccountError> {
        if repo::control_of(&self.db, ledger).await?.is_some() {
            return Ok(());
        }
        let code = currency.code().to_lowercase();
        let spec = NewAccount::Internal {
            account_type: AccountType::Control,
            currency,
            // The core ledger keeps the name it has always had.
            name: if ledger_name == DEFAULT_LEDGER {
                format!("equity:control:{code}")
            } else {
                format!("equity:control:{ledger_name}:{code}")
            },
            description: "Zero-amount counterparty of freeze transfers".into(),
            is_program_account: false,
            ledger: ledger_name.into(),
            offset: None,
        };
        match self.open_on(program, ledger, spec).await {
            // Another instance got there first.
            Ok(_) | Err(AccountError::Conflict(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub async fn get(&self, id: AccountId) -> Result<Account, AccountError> {
        repo::get(&self.db, id)
            .await?
            .ok_or(AccountError::NotFound(id))
    }

    /// An account of the program. An account of another program is not found:
    /// a program cannot learn what another holds.
    pub async fn get_record(
        &self,
        program: &Program,
        id: AccountId,
    ) -> Result<AccountRecord, AccountError> {
        repo::get_record(&self.db, id)
            .await?
            .filter(|r| visible_to(&program.id, &r.account))
            .ok_or(AccountError::NotFound(id))
    }

    /// One page of accounts in creation order, and the cursor of the next page
    /// if there is one.
    pub async fn list(
        &self,
        program: &Program,
        filter: &AccountFilter,
        limit: Option<u32>,
    ) -> Result<(Vec<AccountRecord>, Option<AccountId>), AccountError> {
        let limit = limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
        // One extra row tells whether another page follows.
        let mut rows = repo::list(&self.db, &program.id, filter, i64::from(limit) + 1).await?;
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let next = more.then(|| rows.last().map(|r| r.account.id)).flatten();
        Ok((rows, next))
    }

    /// The names of the program's internal accounts.
    pub async fn internal_names(&self, program: &Program) -> Result<Vec<String>, AccountError> {
        Ok(repo::internal_names(&self.db, &program.id).await?)
    }

    pub async fn status_changes(
        &self,
        program: &Program,
        id: AccountId,
    ) -> Result<Vec<StatusChangeRecord>, AccountError> {
        match repo::get(&self.db, id).await? {
            Some(account) if visible_to(&program.id, &account) => {}
            _ => return Err(AccountError::NotFound(id)),
        }
        Ok(repo::status_changes_of(&self.db, id).await?)
    }

    /// The balance as the ledger holds it. Reads the ledger only: the account's
    /// type comes from its TigerBeetle `code`, so a balance check never costs a
    /// Postgres query once a ledger is known. An account the ledger does not
    /// hold, including one still `pending`, is not found; neither is one on
    /// another program's ledger, or a control account.
    pub async fn balance(&self, program: &Program, id: AccountId) -> Result<Balance, AccountError> {
        let state = self
            .ledger
            .lookup_account(id)
            .await?
            .ok_or(AccountError::NotFound(id))?;
        let inconsistent =
            |what: &str| AccountError::Inconsistent(format!("ledger account {id}: {what}"));
        // The ledger says whose account it is and in what currency.
        let (owner, currency) = self
            .owner_of(state.account.ledger)
            .await?
            .ok_or_else(|| inconsistent("unknown ledger number"))?;
        let account_type = model::type_for_code(state.account.code)
            .ok_or_else(|| inconsistent("unknown account code"))?;
        if owner != program.id || account_type == AccountType::Control {
            return Err(AccountError::NotFound(id));
        }

        // The normal side is the one that grows the balance. Pending on the
        // opposite side is what is reserved to leave the account.
        let (normal, other, reserved) = match account_type.kind() {
            AccountKind::Asset | AccountKind::Expense => (
                state.debits_posted,
                state.credits_posted,
                state.credits_pending,
            ),
            AccountKind::Liability | AccountKind::Equity | AccountKind::Revenue => (
                state.credits_posted,
                state.debits_posted,
                state.debits_pending,
            ),
        };
        let balance =
            signed_difference(normal, other).ok_or_else(|| inconsistent("balance overflow"))?;
        let available = i128::try_from(reserved)
            .ok()
            .and_then(|r| balance.checked_sub(r))
            .ok_or_else(|| inconsistent("balance overflow"))?;
        Ok(Balance {
            account_id: id,
            currency,
            debits_posted: Amount::new(state.debits_posted),
            credits_posted: Amount::new(state.credits_posted),
            debits_pending: Amount::new(state.debits_pending),
            credits_pending: Amount::new(state.credits_pending),
            balance: SignedAmount::new(balance),
            available: SignedAmount::new(available),
        })
    }

    /// Opens an account like [`Self::open_account`], except that repeating a
    /// request is not an error. An account number (claims) or name (everything
    /// else) names the account: asking again for the same account returns it,
    /// and finishes opening it if the ledger was down the first time. Asking
    /// for a different account under the same key is a conflict.
    pub async fn open_or_replay(
        &self,
        program: &Program,
        spec: NewAccount,
    ) -> Result<Opened, AccountError> {
        let existing = match self.open_account(program, spec.clone()).await {
            Ok(account) => return Ok(Opened::Created(account)),
            Err(AccountError::Conflict(constraint)) => {
                let found = match &spec {
                    NewAccount::CustomerClaim { account_number, .. } => {
                        repo::find_by_account_number(&self.db, &program.id, account_number).await?
                    }
                    NewAccount::Fbo { name, .. } | NewAccount::Internal { name, .. } => {
                        repo::find_by_internal_name(&self.db, &program.id, name).await?
                    }
                };
                match found {
                    Some(record)
                        if spec.matches(&record)
                            && self
                                .ledger_of(program, spec.currency(), spec.ledger_name())
                                .await?
                                == record.account.tb_ledger =>
                    {
                        record
                    }
                    _ => return Err(AccountError::Conflict(constraint)),
                }
            }
            Err(e) => return Err(e),
        };
        let id = existing.account.id;
        match self.activate(id).await {
            Ok(account) => Ok(Opened::Existing(account)),
            Err(AccountError::Ledger(BackendError::Unavailable(_))) => {
                Ok(Opened::Existing(existing.account))
            }
            Err(e) => Err(e),
        }
    }

    /// Opens an account. The id is chosen here, before anything is written, so
    /// every retry of the ledger step carries the same id.
    ///
    /// If the ledger cannot be reached the account is returned `pending`: it
    /// exists, it cannot transact yet, and [`Self::sync_unconfirmed`] will
    /// finish it. Retrying the request is not needed (and would hit the unique
    /// name or account number).
    pub async fn open_account(
        &self,
        program: &Program,
        spec: NewAccount,
    ) -> Result<Account, AccountError> {
        if spec.account_type() == AccountType::Control {
            return Err(AccountError::Invalid(
                "control accounts belong to the server, not to a program".into(),
            ));
        }
        spec.validate()?;
        let ledger = self
            .ledger_of(program, spec.currency(), spec.ledger_name())
            .await?;
        self.open_on(&program.id, ledger, spec).await
    }

    /// Stages the account on `ledger`, creates it there and activates it.
    async fn open_on(
        &self,
        program: &ProgramId,
        ledger: u32,
        spec: NewAccount,
    ) -> Result<Account, AccountError> {
        let account_type = spec.account_type();
        let currency = spec.currency();
        let id = new_account_id();

        let mut tx = self.db.begin().await?;
        if let NewAccount::CustomerClaim {
            custodial_account_id,
            ..
        } = &spec
        {
            let custodial = repo::get(&mut *tx, *custodial_account_id)
                .await?
                .filter(|c| visible_to(program, c))
                .ok_or_else(|| AccountError::Invalid("custodial account not found".into()))?;
            if custodial.account_type != AccountType::Fbo {
                return Err(AccountError::Invalid(
                    "a claim must be against an FBO account".into(),
                ));
            }
            if custodial.currency != currency {
                return Err(AccountError::Invalid(
                    "a claim must be in its FBO account's currency".into(),
                ));
            }
            if custodial.status != AccountStatus::Active {
                return Err(AccountError::InvalidState(format!(
                    "custodial account is {:?}",
                    custodial.status
                )));
            }
        }
        repo::insert_account(&mut *tx, id, account_type, currency, program, ledger).await?;
        let program_id = program;
        match &spec {
            NewAccount::Fbo {
                currency,
                name,
                sponsor_bank,
                bank_account_number,
                account_holder_name,
                ..
            } => {
                let row = repo::NewInternal {
                    id,
                    account_type,
                    currency: *currency,
                    program: program_id,
                    name,
                    description: "",
                    // The deposit at the sponsor bank is physical.
                    is_program_account: true,
                    // An FBO is always cash; it declares nothing.
                    offset_kind: None,
                    offset_account: None,
                };
                repo::insert_internal(&mut *tx, &row).await?;
                repo::insert_custodial(
                    &mut *tx,
                    id,
                    *currency,
                    program_id,
                    sponsor_bank,
                    bank_account_number,
                    account_holder_name,
                )
                .await?;
            }
            NewAccount::CustomerClaim {
                currency,
                account_number,
                external_ref,
                custodial_account_id,
            } => {
                repo::insert_customer(
                    &mut *tx,
                    id,
                    *currency,
                    program_id,
                    account_number,
                    external_ref,
                    *custodial_account_id,
                )
                .await?;
            }
            NewAccount::Internal {
                currency,
                name,
                description,
                is_program_account,
                offset,
                ..
            } => {
                let (offset_kind, offset_account) = self
                    .resolve_offset(&mut tx, program_id, ledger, account_type, *currency, offset)
                    .await?;
                let row = repo::NewInternal {
                    id,
                    account_type,
                    currency: *currency,
                    program: program_id,
                    name,
                    description,
                    is_program_account: *is_program_account,
                    offset_kind,
                    offset_account,
                };
                repo::insert_internal(&mut *tx, &row).await?;
            }
        }
        tx.commit().await?;

        match self.activate(id).await {
            Err(AccountError::Ledger(BackendError::Unavailable(reason))) => {
                tracing::warn!(%id, %reason, "ledger unavailable; account left pending");
                self.get(id).await
            }
            result => result,
        }
    }

    /// What an internal account stores for its offset. A paired ledger needs
    /// one for every account but its control, which is neutral; any other
    /// ledger takes none. A named target must be cash, on the same ledger and
    /// in the same currency: that is what makes the leg Quill adds a
    /// transfer TigerBeetle accepts.
    async fn resolve_offset(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        program: &ProgramId,
        ledger: u32,
        account_type: AccountType,
        currency: Currency,
        offset: &Option<Offset>,
    ) -> Result<(Option<&'static str>, Option<AccountId>), AccountError> {
        let paired = self.is_paired(ledger).await?;
        let control = account_type == AccountType::Control;
        let Some(offset) = offset else {
            return if !paired {
                Ok((None, None))
            } else if control {
                Ok((Some("none"), None))
            } else {
                Err(AccountError::Invalid(
                    "an account on a paired ledger must declare its offset: the cash \
                     account it moves with, `none` or `self`"
                        .into(),
                ))
            };
        };
        if !paired || control {
            return Err(AccountError::Invalid(
                "an offset belongs to the accounts of a paired ledger".into(),
            ));
        }
        match offset {
            Offset::Neutral => Ok((Some("none"), None)),
            Offset::Cash => Ok((Some("self"), None)),
            Offset::Account(name) => {
                let target = repo::find_by_internal_name(&mut **tx, program, name)
                    .await?
                    .ok_or_else(|| {
                        AccountError::Invalid(format!(
                            "offset {name:?} is not an account of this program; declare it first"
                        ))
                    })?;
                let is_cash = target.account.account_type == AccountType::Fbo
                    || matches!(&target.details, AccountDetails::Internal(d)
                        if d.offset == Some(Offset::Cash));
                if !is_cash {
                    return Err(AccountError::Invalid(format!(
                        "offset {name:?} must be cash: an FBO, or an account that declares \
                         itself `self`"
                    )));
                }
                if target.account.tb_ledger != ledger || target.account.currency != currency {
                    return Err(AccountError::Invalid(format!(
                        "offset {name:?} must be on the same ledger and in the same currency"
                    )));
                }
                Ok((Some("account"), Some(target.account.id)))
            }
        }
    }

    /// Creates a staged account in the ledger and marks it active. Safe to
    /// repeat: the ledger treats an identical account as created.
    pub async fn activate(&self, id: AccountId) -> Result<Account, AccountError> {
        let account = self.get(id).await?;
        if account.status != AccountStatus::Pending {
            return Ok(account);
        }
        self.ledger.create_accounts(&[account.to_ledger()]).await?;
        repo::mark_active(&self.db, id).await?;
        self.get(id).await
    }

    /// Blocks every transfer to and from a customer's claim, keeping its
    /// balance. Only claims can be frozen: a freeze is a per-customer control
    /// (fraud, compliance, a dispute), and freezing the fintech's own books
    /// would stall every flow that touches them. Freezing the pooled FBO deposit,
    /// for one, would halt funding and payouts for every customer at once.
    pub async fn freeze(
        &self,
        program: &Program,
        id: AccountId,
        reason: &str,
    ) -> Result<StatusOutcome, AccountError> {
        let reason = reason_text(reason)?;
        let mut tx = self.db.begin().await?;
        let account = self
            .lock_for_change(&mut tx, program, id, AccountStatus::Active, "freeze")
            .await?;
        if account.account_type != AccountType::CustomerClaim {
            return Err(AccountError::Invalid(format!(
                "only customer claims can be frozen, not {:?} accounts",
                account.account_type
            )));
        }
        let closing = new_transfer_id();
        repo::set_frozen(&mut *tx, id, closing).await?;
        let change = StatusChangeRecord {
            from_status: AccountStatus::Active,
            to_status: AccountStatus::Frozen,
            tb_transfer_id: closing,
            ..blank_change(id, reason)
        };
        repo::insert_status_change(&mut *tx, &change).await?;
        tx.commit().await?;
        self.enforce(&change).await
    }

    /// Lifts a freeze. The balance is exactly what it was.
    pub async fn unfreeze(
        &self,
        program: &Program,
        id: AccountId,
        reason: &str,
    ) -> Result<StatusOutcome, AccountError> {
        let reason = reason_text(reason)?;
        let mut tx = self.db.begin().await?;
        let account = self
            .lock_for_change(&mut tx, program, id, AccountStatus::Frozen, "unfreeze")
            .await?;
        let pending = account.tb_closing_transfer_id.ok_or_else(|| {
            AccountError::InvalidState("frozen account has no closing transfer".into())
        })?;
        let void = new_transfer_id();
        repo::set_active_again(&mut *tx, id).await?;
        let change = StatusChangeRecord {
            from_status: AccountStatus::Frozen,
            to_status: AccountStatus::Active,
            tb_transfer_id: void,
            tb_pending_id: Some(pending),
            ..blank_change(id, reason)
        };
        repo::insert_status_change(&mut *tx, &change).await?;
        tx.commit().await?;
        self.enforce(&change).await
    }

    /// Closes the account for good, first sweeping its whole balance to
    /// `sweep_to`. Unlike a freeze this moves money, and it cannot be undone.
    /// A frozen account must be unfrozen first.
    pub async fn close(
        &self,
        program: &Program,
        id: AccountId,
        sweep_to: AccountId,
        reason: &str,
    ) -> Result<StatusOutcome, AccountError> {
        let reason = reason_text(reason)?;
        let mut tx = self.db.begin().await?;
        let account = self
            .lock_for_change(&mut tx, program, id, AccountStatus::Active, "close")
            .await?;
        if account.account_type != AccountType::CustomerClaim {
            return Err(AccountError::Invalid(format!(
                "only customer claims can be closed, not {:?} accounts",
                account.account_type
            )));
        }
        let destination = repo::get(&mut *tx, sweep_to)
            .await?
            .filter(|d| visible_to(&program.id, d))
            .ok_or(AccountError::NotFound(sweep_to))?;
        if sweep_to == id || destination.currency != account.currency {
            return Err(AccountError::Invalid(
                "the sweep destination must be another account in the same currency".into(),
            ));
        }
        if destination.status != AccountStatus::Active {
            return Err(AccountError::InvalidState(format!(
                "sweep destination is {:?}",
                destination.status
            )));
        }
        let closing = new_transfer_id();
        repo::set_closed(&mut *tx, id, closing).await?;
        let change = StatusChangeRecord {
            from_status: AccountStatus::Active,
            to_status: AccountStatus::Closed,
            tb_transfer_id: closing,
            sweep_to: Some(sweep_to),
            tb_sweep_transfer_id: Some(new_transfer_id()),
            ..blank_change(id, reason)
        };
        repo::insert_status_change(&mut *tx, &change).await?;
        tx.commit().await?;
        self.enforce(&change).await
    }

    /// Why did the ledger reject a transfer on this account? The only read of
    /// Postgres tied to a transfer, and only after the ledger has refused it.
    pub async fn classify_rejection(&self, id: AccountId) -> Result<AccountStatus, AccountError> {
        repo::status_of(&self.db, id)
            .await?
            .ok_or(AccountError::NotFound(id))
    }

    /// Finishes whatever a crash or an outage left half done: accounts still
    /// pending, and status changes the ledger has not confirmed. Only work
    /// older than `older_than` is touched, so requests still in flight are left
    /// alone (they are idempotent, so touching them would be harmless).
    pub async fn sync_unconfirmed(&self, older_than: Duration) -> Result<SyncReport, AccountError> {
        let cutoff = Utc::now()
            - chrono::Duration::from_std(older_than)
                .map_err(|e| AccountError::Invalid(e.to_string()))?;
        let mut report = SyncReport::default();

        for account in repo::pending_before(&self.db, cutoff).await? {
            match self.activate(account.id).await {
                Ok(_) => report.activated += 1,
                Err(e) => {
                    tracing::warn!(id = %account.id, error = %e, "activating pending account failed");
                    report.failed += 1;
                }
            }
        }

        // Oldest first, and once an account's change fails its later changes
        // wait: a void must not reach the ledger before its freeze.
        let mut stalled = HashSet::new();
        for change in repo::unsynced_changes_before(&self.db, cutoff).await? {
            if stalled.contains(&change.account_id) {
                continue;
            }
            match self.send_change(&change).await {
                Ok(()) => report.changes_confirmed += 1,
                Err(e) => {
                    tracing::warn!(id = %change.account_id, error = %e, "confirming status change failed");
                    stalled.insert(change.account_id);
                    report.failed += 1;
                }
            }
        }
        Ok(report)
    }

    async fn lock_for_change(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        program: &Program,
        id: AccountId,
        needs: AccountStatus,
        action: &str,
    ) -> Result<Account, AccountError> {
        let account = repo::get_for_update(tx, id)
            .await?
            .filter(|a| visible_to(&program.id, a))
            .ok_or(AccountError::NotFound(id))?;
        if repo::has_unsynced_change(&mut **tx, id).await? {
            return Err(AccountError::ChangeInFlight(id));
        }
        if account.status != needs {
            return Err(AccountError::InvalidState(format!(
                "cannot {action} an account that is {:?}; it must be {needs:?}",
                account.status
            )));
        }
        Ok(account)
    }

    /// Sends a recorded change to the ledger. If the ledger cannot be reached
    /// the change stays recorded and the sweep will resend it.
    async fn enforce(&self, change: &StatusChangeRecord) -> Result<StatusOutcome, AccountError> {
        let enforced = match self.send_change(change).await {
            Ok(()) => true,
            Err(AccountError::Ledger(BackendError::Unavailable(reason))) => {
                tracing::warn!(id = %change.account_id, %reason, "status change recorded but not yet enforced");
                false
            }
            Err(e) => return Err(e),
        };
        Ok(StatusOutcome {
            account: self.get(change.account_id).await?,
            enforced,
        })
    }

    async fn send_change(&self, change: &StatusChangeRecord) -> Result<(), AccountError> {
        let account = self.get(change.account_id).await?;
        let missing = || AccountError::MissingControl(account.program_id.clone(), account.currency);
        let control = match repo::control_of(&self.db, account.tb_ledger).await? {
            Some(control) => control,
            // Its ledger was loaded from the database, so no instance has
            // checked that the control account was opened. One that crashed
            // between allocating the ledger and opening it left none. Only
            // claims are frozen, and they live on the core ledger.
            None => {
                self.ensure_control(
                    &account.program_id,
                    account.currency,
                    DEFAULT_LEDGER,
                    account.tb_ledger,
                )
                .await?;
                repo::control_of(&self.db, account.tb_ledger)
                    .await?
                    .ok_or_else(missing)?
            }
        };
        // Left pending if the ledger was down when its ledger was first used.
        let control = if control.status == AccountStatus::Pending {
            self.activate(control.id).await?
        } else {
            control
        };
        let command = match (change.from_status, change.to_status) {
            (AccountStatus::Active, AccountStatus::Frozen) => StatusChange::Freeze {
                account: account.id,
                ledger: account.tb_ledger,
                control: control.id,
                closing: change.tb_transfer_id,
            },
            (AccountStatus::Frozen, AccountStatus::Active) => StatusChange::Unfreeze {
                void: change.tb_transfer_id,
                pending: change.tb_pending_id.ok_or_else(|| {
                    AccountError::InvalidState("unfreeze without a pending transfer".into())
                })?,
            },
            (AccountStatus::Active, AccountStatus::Closed) => {
                let (Some(sweep_to), Some(sweep)) = (change.sweep_to, change.tb_sweep_transfer_id)
                else {
                    return Err(AccountError::InvalidState("close without a sweep".into()));
                };
                StatusChange::Close {
                    account: account.id,
                    ledger: account.tb_ledger,
                    side: model::normal_side(account.kind),
                    control: control.id,
                    sweep_to,
                    sweep,
                    closing: change.tb_transfer_id,
                }
            }
            (from, to) => {
                return Err(AccountError::InvalidState(format!(
                    "no ledger operation for {from:?} -> {to:?}"
                )));
            }
        };
        self.ledger.apply_status_change(&command).await?;
        repo::mark_change_synced(&self.db, change.id).await?;
        Ok(())
    }
}

/// Is the account the program's to see? Control accounts are the server's own
/// and no program ever sees one.
fn visible_to(program: &ProgramId, account: &Account) -> bool {
    account.program_id == *program && account.account_type != AccountType::Control
}

/// `a - b` as a signed number, or `None` if it does not fit.
fn signed_difference(a: u128, b: u128) -> Option<i128> {
    if a >= b {
        i128::try_from(a - b).ok()
    } else {
        i128::try_from(b - a).ok().map(|d| -d)
    }
}

fn reason_text(reason: &str) -> Result<&str, AccountError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(AccountError::Invalid("a reason is required".into()));
    }
    Ok(reason)
}

/// The fields every change shares; callers fill in the rest.
fn blank_change(account_id: AccountId, reason: &str) -> StatusChangeRecord {
    StatusChangeRecord {
        id: new_transfer_id().to_uuid(),
        account_id,
        from_status: AccountStatus::Active,
        to_status: AccountStatus::Active,
        reason: reason.to_owned(),
        tb_transfer_id: new_transfer_id(),
        tb_pending_id: None,
        sweep_to: None,
        tb_sweep_transfer_id: None,
        requested_at: Utc::now(),
        tb_synced_at: None,
    }
}
