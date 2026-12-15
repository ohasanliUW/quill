//! An in-memory ledger for tests, with switches to simulate outages and
//! conflicts. It models just enough of TigerBeetle to check the flows: accounts
//! are immutable once created, a freeze closes an account, and a void must name
//! a freeze that exists. Transfers follow TigerBeetle's rules for ids, ledgers,
//! balance limits, two-phase resolution and linked chains; timeouts do not
//! expire.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Mutex,
};

use async_trait::async_trait;
use quill_sdk::{AccountId, TransferId};
use quill_sdk::{Currency, Processor};
use quill_server::{
    accounts::AccountService,
    ledger::{
        self, AccountFlags, BackendError, LedgerAccount, LedgerAccountFilter, LedgerAccountState,
        LedgerBackend, LedgerBalance, LedgerQueryFilter, LedgerTransfer, LedgerTransferState, Side,
        StatusChange, TransferCreated, TransferFlags, TransferRejection, TransferResult,
    },
    programs::{Program, ProgramService, ProgramSpec},
};
use sqlx::PgPool;

/// A program for tests.
pub fn acme_spec() -> ProgramSpec {
    program_spec("acme-debit")
}

pub fn program_spec(id: &str) -> ProgramSpec {
    ProgramSpec {
        id: id.parse().unwrap(),
        processor: Processor::Marqeta,
    }
}

/// Gives the program a ledger, and a control account on it, for every currency.
/// Onboarding does this for the currencies a program declares; ledgers are
/// never allocated by a request.
pub async fn provision_all(svc: &AccountService, program: &Program) {
    for currency in Currency::ALL {
        svc.provision_ledger(program, currency).await.unwrap();
    }
}

pub async fn register(pool: &PgPool, spec: &ProgramSpec) -> Program {
    ProgramService::new(pool.clone())
        .register(spec)
        .await
        .unwrap()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolution {
    Pending,
    Posted,
    Voided,
}

#[derive(Default, Clone)]
struct State {
    down: bool,
    conflict_on_create: bool,
    accounts: HashMap<AccountId, LedgerAccount>,
    closed: HashSet<AccountId>,
    freezes: HashMap<TransferId, AccountId>,
    applied: Vec<StatusChange>,
    create_calls: usize,
    /// (debits_posted, credits_posted, debits_pending, credits_pending)
    balances: HashMap<AccountId, (u128, u128, u128, u128)>,
    /// Transfers in the order they were made, which is timestamp order.
    transfers: Vec<LedgerTransferState>,
    resolutions: HashMap<TransferId, Resolution>,
    /// Balances after each transfer, by account and transfer timestamp, for
    /// accounts with the history flag.
    history: HashMap<AccountId, BTreeMap<u64, LedgerBalance>>,
    clock: u64,
}

impl State {
    fn transfer(&self, id: TransferId) -> Option<&LedgerTransferState> {
        self.transfers.iter().find(|t| t.transfer.id == id)
    }

    fn balance(&self, id: AccountId) -> (u128, u128, u128, u128) {
        self.balances.get(&id).copied().unwrap_or_default()
    }

    fn add(&mut self, id: AccountId, change: impl FnOnce(&mut (u128, u128, u128, u128))) {
        change(self.balances.entry(id).or_default());
    }

    /// Applies one transfer as TigerBeetle would, or says why not.
    fn apply(&mut self, t: &LedgerTransfer) -> TransferResult {
        if let Some(existing) = self.transfer(t.id) {
            return same_request(&existing.transfer, t).map(|()| TransferCreated {
                timestamp: existing.timestamp,
                existed: true,
            });
        }
        let stored = if t.flags.intersects(
            TransferFlags::POST_PENDING_TRANSFER.union(TransferFlags::VOID_PENDING_TRANSFER),
        ) {
            self.resolve(t)?
        } else {
            self.single_or_pending(t)?
        };
        self.clock += 1;
        let timestamp = self.clock;
        for id in [stored.debit_account_id, stored.credit_account_id] {
            let has_history = self
                .accounts
                .get(&id)
                .is_some_and(|a| a.flags.contains(AccountFlags::HISTORY));
            if has_history {
                let (dposted, cposted, dpending, cpending) = self.balance(id);
                self.history.entry(id).or_default().insert(
                    timestamp,
                    LedgerBalance {
                        debits_pending: dpending,
                        debits_posted: dposted,
                        credits_pending: cpending,
                        credits_posted: cposted,
                        timestamp,
                    },
                );
            }
        }
        self.transfers.push(LedgerTransferState {
            transfer: stored,
            timestamp,
        });
        Ok(TransferCreated {
            timestamp,
            existed: false,
        })
    }

    fn single_or_pending(
        &mut self,
        t: &LedgerTransfer,
    ) -> Result<LedgerTransfer, TransferRejection> {
        use TransferRejection as R;
        let (debit, credit) = (t.debit_account_id, t.credit_account_id);
        let d = self
            .accounts
            .get(&debit)
            .ok_or(R::AccountNotFound(Side::Debit))?;
        let c = self
            .accounts
            .get(&credit)
            .ok_or(R::AccountNotFound(Side::Credit))?;
        if d.ledger != c.ledger || d.ledger != t.ledger {
            return Err(R::LedgerMismatch);
        }
        let (d_flags, c_flags) = (d.flags, c.flags);
        if self.closed.contains(&debit) {
            return Err(R::AccountClosed(Side::Debit));
        }
        if self.closed.contains(&credit) {
            return Err(R::AccountClosed(Side::Credit));
        }
        let (d_posted, d_credits, d_pending, _) = self.balance(debit);
        let (c_debits, c_posted, _, c_pending) = self.balance(credit);

        let mut amount = t.amount;
        if t.flags.contains(TransferFlags::BALANCING_DEBIT)
            && d_flags.contains(AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS)
        {
            amount = amount.min(d_credits.saturating_sub(d_posted + d_pending));
        }
        if t.flags.contains(TransferFlags::BALANCING_CREDIT)
            && c_flags.contains(AccountFlags::CREDITS_MUST_NOT_EXCEED_DEBITS)
        {
            amount = amount.min(c_debits.saturating_sub(c_posted + c_pending));
        }
        if d_flags.contains(AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS)
            && d_pending + d_posted + amount > d_credits
        {
            return Err(R::ExceedsCredits);
        }
        if c_flags.contains(AccountFlags::CREDITS_MUST_NOT_EXCEED_DEBITS)
            && c_pending + c_posted + amount > c_debits
        {
            return Err(R::ExceedsDebits);
        }
        let pending = t.flags.contains(TransferFlags::PENDING);
        self.add(debit, |b| {
            if pending {
                b.2 += amount
            } else {
                b.0 += amount
            }
        });
        self.add(credit, |b| {
            if pending {
                b.3 += amount
            } else {
                b.1 += amount
            }
        });
        Ok(LedgerTransfer { amount, ..*t })
    }

    fn resolve(&mut self, t: &LedgerTransfer) -> Result<LedgerTransfer, TransferRejection> {
        use TransferRejection as R;
        let post = t.flags.contains(TransferFlags::POST_PENDING_TRANSFER);
        let pending_id = t.pending_id.ok_or(R::PendingNotFound)?;
        let pending = self
            .transfer(pending_id)
            .ok_or(R::PendingNotFound)?
            .transfer;
        if !pending.flags.contains(TransferFlags::PENDING) {
            return Err(R::PendingNotPending);
        }
        match self.resolutions.get(&pending_id) {
            Some(Resolution::Posted) => return Err(R::PendingAlreadyPosted),
            Some(Resolution::Voided) => return Err(R::PendingAlreadyVoided),
            _ => {}
        }
        let zero = AccountId::new(0);
        let mismatch = |what: &str| Err(R::PendingMismatch(what.into()));
        if t.ledger != 0 && t.ledger != pending.ledger {
            return mismatch("ledger");
        }
        if t.code != 0 && t.code != pending.code {
            return mismatch("code");
        }
        if (t.debit_account_id != zero && t.debit_account_id != pending.debit_account_id)
            || (t.credit_account_id != zero && t.credit_account_id != pending.credit_account_id)
        {
            return mismatch("accounts");
        }
        let amount = match (post, t.amount) {
            (true, u128::MAX) => pending.amount,
            (true, a) if a > pending.amount => {
                return mismatch("amount exceeds the pending amount");
            }
            (true, a) => a,
            (false, 0) => pending.amount,
            (false, a) if a == pending.amount => a,
            (false, _) => return mismatch("amount"),
        };
        let (debit, credit) = (pending.debit_account_id, pending.credit_account_id);
        let settled = if post { amount } else { 0 };
        self.add(debit, |b| {
            b.2 -= pending.amount;
            b.0 += settled;
        });
        self.add(credit, |b| {
            b.3 -= pending.amount;
            b.1 += settled;
        });
        self.resolutions.insert(
            pending_id,
            if post {
                Resolution::Posted
            } else {
                Resolution::Voided
            },
        );
        fn inherit<T: Default + PartialEq>(own: T, theirs: T) -> T {
            if own == T::default() { theirs } else { own }
        }
        Ok(LedgerTransfer {
            debit_account_id: debit,
            credit_account_id: credit,
            amount,
            ledger: pending.ledger,
            code: pending.code,
            user_data_128: inherit(t.user_data_128, pending.user_data_128),
            user_data_64: inherit(t.user_data_64, pending.user_data_64),
            user_data_32: inherit(t.user_data_32, pending.user_data_32),
            ..*t
        })
    }

    /// Transfers of the account that the filter selects, in the order asked.
    fn matching(&self, f: &LedgerAccountFilter) -> Vec<LedgerTransferState> {
        let mut found: Vec<_> = self
            .transfers
            .iter()
            .filter(|s| {
                let t = &s.transfer;
                ((f.debits && t.debit_account_id == f.account_id)
                    || (f.credits && t.credit_account_id == f.account_id))
                    && (f.user_data_128 == 0 || t.user_data_128 == f.user_data_128)
                    && (f.user_data_64 == 0 || t.user_data_64 == f.user_data_64)
                    && (f.user_data_32 == 0 || t.user_data_32 == f.user_data_32)
                    && (f.code == 0 || t.code == f.code)
                    && within(s.timestamp, f.timestamp_min, f.timestamp_max)
            })
            .copied()
            .collect();
        ordered(&mut found, f.reversed, f.limit);
        found
    }
}

fn within(timestamp: u64, min: u64, max: u64) -> bool {
    timestamp >= min && (max == 0 || timestamp <= max)
}

fn ordered(found: &mut Vec<LedgerTransferState>, reversed: bool, limit: u32) {
    if reversed {
        found.reverse();
    }
    found.truncate(limit as usize);
}

/// A repeated id is a retry if the request is the same, a conflict if not.
/// A post or void is compared by what it asks, not by what it inherited.
fn same_request(existing: &LedgerTransfer, t: &LedgerTransfer) -> Result<(), TransferRejection> {
    let resolves = t.flags.intersects(
        TransferFlags::POST_PENDING_TRANSFER.union(TransferFlags::VOID_PENDING_TRANSFER),
    );
    let balancing = t
        .flags
        .intersects(TransferFlags::BALANCING_DEBIT.union(TransferFlags::BALANCING_CREDIT));
    let same = if resolves {
        existing.pending_id == t.pending_id && existing.flags == t.flags
    } else if balancing {
        LedgerTransfer {
            amount: 0,
            ..*existing
        } == LedgerTransfer { amount: 0, ..*t }
    } else {
        existing == t
    };
    if same {
        Ok(())
    } else {
        Err(TransferRejection::Conflict(
            "exists with different fields".into(),
        ))
    }
}

#[derive(Default)]
pub struct FakeLedger(Mutex<State>);

impl FakeLedger {
    pub fn up() -> Self {
        Self::default()
    }

    pub fn set_down(&self, down: bool) {
        self.0.lock().unwrap().down = down;
    }

    pub fn set_conflict_on_create(&self, conflict: bool) {
        self.0.lock().unwrap().conflict_on_create = conflict;
    }

    /// Sets what the ledger reports for the account's balances.
    pub fn set_balances(
        &self,
        id: AccountId,
        debits_posted: u128,
        credits_posted: u128,
        debits_pending: u128,
        credits_pending: u128,
    ) {
        self.0.lock().unwrap().balances.insert(
            id,
            (
                debits_posted,
                credits_posted,
                debits_pending,
                credits_pending,
            ),
        );
    }

    pub fn account(&self, id: AccountId) -> Option<LedgerAccount> {
        self.0.lock().unwrap().accounts.get(&id).copied()
    }

    pub fn is_closed(&self, id: AccountId) -> bool {
        self.0.lock().unwrap().closed.contains(&id)
    }

    pub fn applied(&self) -> Vec<StatusChange> {
        self.0.lock().unwrap().applied.clone()
    }

    pub fn account_count(&self) -> usize {
        self.0.lock().unwrap().accounts.len()
    }

    pub fn create_calls(&self) -> usize {
        self.0.lock().unwrap().create_calls
    }
}

fn outage() -> BackendError {
    BackendError::Unavailable("fake ledger is down".into())
}

#[async_trait]
impl LedgerBackend for FakeLedger {
    async fn ping(&self) -> Result<(), BackendError> {
        if self.0.lock().unwrap().down {
            Err(outage())
        } else {
            Ok(())
        }
    }

    async fn create_accounts(&self, accounts: &[LedgerAccount]) -> Result<(), BackendError> {
        let mut s = self.0.lock().unwrap();
        s.create_calls += 1;
        if s.down {
            return Err(outage());
        }
        if s.conflict_on_create {
            return Err(BackendError::Conflict(
                "exists with different ledger".into(),
            ));
        }
        for a in accounts {
            match s.accounts.get(&a.id) {
                Some(existing) if existing != a => {
                    return Err(BackendError::Conflict(
                        "exists with different fields".into(),
                    ));
                }
                _ => {
                    s.accounts.insert(a.id, *a);
                }
            }
        }
        Ok(())
    }

    async fn lookup_accounts(
        &self,
        ids: &[AccountId],
    ) -> Result<Vec<LedgerAccountState>, BackendError> {
        let s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        Ok(ids
            .iter()
            .filter_map(|id| s.accounts.get(id))
            .map(|a| {
                let closed = s.closed.contains(&a.id);
                let (debits_posted, credits_posted, debits_pending, credits_pending) =
                    s.balances.get(&a.id).copied().unwrap_or_default();
                LedgerAccountState {
                    account: LedgerAccount {
                        flags: if closed {
                            a.flags.union(AccountFlags::CLOSED)
                        } else {
                            a.flags
                        },
                        ..*a
                    },
                    debits_pending,
                    debits_posted,
                    credits_pending,
                    credits_posted,
                }
            })
            .collect())
    }

    async fn apply_status_change(&self, change: &StatusChange) -> Result<(), BackendError> {
        let mut s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        match *change {
            StatusChange::Freeze {
                account, closing, ..
            } => {
                s.freezes.insert(closing, account);
                s.closed.insert(account);
            }
            StatusChange::Unfreeze { pending, .. } => {
                let Some(account) = s.freezes.get(&pending).copied() else {
                    return Err(BackendError::Rejected("pending transfer not found".into()));
                };
                s.closed.remove(&account);
            }
            StatusChange::Close { account, .. } => {
                s.closed.insert(account);
            }
        }
        s.applied.push(*change);
        Ok(())
    }

    async fn create_transfers(
        &self,
        transfers: &[LedgerTransfer],
    ) -> Result<Vec<TransferResult>, BackendError> {
        let mut s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        let statics = ledger::validate(transfers);
        let mut results = Vec::with_capacity(transfers.len());
        let mut start = 0;
        while start < transfers.len() {
            // A chain runs up to the first transfer that is not linked.
            let end = transfers[start..]
                .iter()
                .position(|t| !t.flags.contains(TransferFlags::LINKED))
                .map_or(transfers.len(), |n| start + n + 1);
            let before = (*s).clone();
            let mut chain = Vec::new();
            let mut failed = None;
            for i in start..end {
                let outcome = statics[i].clone().and_then(|()| s.apply(&transfers[i]));
                if outcome.is_err() {
                    failed = Some(i - start);
                }
                chain.push(outcome);
                if failed.is_some() {
                    break;
                }
            }
            if let Some(at) = failed {
                *s = before;
                for slot in &mut chain[..at] {
                    *slot = Err(TransferRejection::LinkedEventFailed);
                }
                chain.resize(end - start, Err(TransferRejection::LinkedEventFailed));
            }
            results.extend(chain);
            start = end;
        }
        Ok(results)
    }

    async fn lookup_transfers(
        &self,
        ids: &[TransferId],
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        let s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        Ok(ids
            .iter()
            .filter_map(|id| s.transfer(*id).copied())
            .collect())
    }

    async fn get_account_transfers(
        &self,
        filter: &LedgerAccountFilter,
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        let s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        Ok(s.matching(filter))
    }

    async fn get_account_balances(
        &self,
        filter: &LedgerAccountFilter,
    ) -> Result<Vec<LedgerBalance>, BackendError> {
        let s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        let history = s.history.get(&filter.account_id);
        Ok(s.matching(filter)
            .iter()
            .filter_map(|t| history.and_then(|h| h.get(&t.timestamp)).copied())
            .collect())
    }

    async fn query_transfers(
        &self,
        f: &LedgerQueryFilter,
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        let s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        let mut found: Vec<_> = s
            .transfers
            .iter()
            .filter(|x| {
                let t = &x.transfer;
                (f.ledger == 0 || t.ledger == f.ledger)
                    && (f.code == 0 || t.code == f.code)
                    && (f.user_data_128 == 0 || t.user_data_128 == f.user_data_128)
                    && (f.user_data_64 == 0 || t.user_data_64 == f.user_data_64)
                    && (f.user_data_32 == 0 || t.user_data_32 == f.user_data_32)
                    && within(x.timestamp, f.timestamp_min, f.timestamp_max)
            })
            .copied()
            .collect();
        ordered(&mut found, f.reversed, f.limit);
        Ok(found)
    }
}

/// What TigerBeetle's documentation says of one combination of transfer flags,
/// written out from the compatibility matrix under `flags_are_mutually_exclusive`
/// (https://docs.tigerbeetle.com/reference/requests/create_transfers/) and the
/// `closing_debit` and `closing_credit` sections of the transfer reference. It
/// does not look at Quill's code, so that a test can hold the code to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagVerdict {
    Fine,
    /// `flags_are_mutually_exclusive`.
    MutuallyExclusive,
    /// `closing_transfer_must_be_pending`.
    ClosingNeedsPending,
}

/// The flags with a place in the matrix, in the order of its rows. `linked` is
/// about the batch and `imported` goes with every flag, so neither is here.
pub const MATRIX_FLAGS: [TransferFlags; 7] = [
    TransferFlags::PENDING,
    TransferFlags::POST_PENDING_TRANSFER,
    TransferFlags::VOID_PENDING_TRANSFER,
    TransferFlags::BALANCING_DEBIT,
    TransferFlags::BALANCING_CREDIT,
    TransferFlags::CLOSING_DEBIT,
    TransferFlags::CLOSING_CREDIT,
];

pub fn flag_verdict(flags: TransferFlags) -> FlagVerdict {
    use TransferFlags as F;
    // The cells marked ✗ in the matrix.
    let post_or_void = [F::POST_PENDING_TRANSFER, F::VOID_PENDING_TRANSFER];
    let others = [
        F::PENDING,
        F::BALANCING_DEBIT,
        F::BALANCING_CREDIT,
        F::CLOSING_DEBIT,
        F::CLOSING_CREDIT,
    ];
    let has = |f: TransferFlags| flags.contains(f);
    // A post and a void exclude each other, and each excludes every other flag.
    let post_and_void = post_or_void.iter().all(|f| has(*f));
    let resolving_with_other =
        post_or_void.iter().any(|p| has(*p)) && others.iter().any(|o| has(*o));
    if post_and_void || resolving_with_other {
        FlagVerdict::MutuallyExclusive
    } else if (has(F::CLOSING_DEBIT) || has(F::CLOSING_CREDIT)) && !has(F::PENDING) {
        FlagVerdict::ClosingNeedsPending
    } else {
        FlagVerdict::Fine
    }
}

/// Every subset of the matrix flags.
pub fn flag_combinations() -> impl Iterator<Item = TransferFlags> {
    (0u16..1 << MATRIX_FLAGS.len()).map(|bits| {
        MATRIX_FLAGS
            .iter()
            .enumerate()
            .filter(|(i, _)| bits >> i & 1 == 1)
            .fold(TransferFlags::NONE, |acc, (_, f)| acc.union(*f))
    })
}
