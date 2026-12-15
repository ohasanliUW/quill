//! The port between the domain and the ledger store of record.
//!
//! Domain code depends on [`LedgerBackend`], never on a concrete TigerBeetle
//! client, so tests can substitute an in-memory fake. Ledger operations are
//! added here as they are built.
//!
//! Every operation is idempotent: the caller generates the ids, and repeating
//! a call with the same ids succeeds without effect. That is what makes the
//! write-last sequence safe to retry after a crash.

use async_trait::async_trait;
use quill_sdk::{AccountId, TransferId};

use crate::util::OneOrNone;

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    /// The store could not be reached, or did not answer in time. The outcome
    /// of the request is unknown; repeating it is safe.
    #[error("ledger unavailable: {0}")]
    Unavailable(String),
    /// An id already exists with different fields: reuse of a key, not a retry.
    #[error("ledger conflict: {0}")]
    Conflict(String),
    /// The store understood the request and refused it.
    #[error("ledger rejected the request: {0}")]
    Rejected(String),
}

/// Account flags, with the bit values of the TigerBeetle protocol. The
/// adapter checks they match its client's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AccountFlags(pub u16);

impl AccountFlags {
    pub const NONE: Self = Self(0);
    pub const DEBITS_MUST_NOT_EXCEED_CREDITS: Self = Self(1 << 1);
    pub const CREDITS_MUST_NOT_EXCEED_DEBITS: Self = Self(1 << 2);
    pub const HISTORY: Self = Self(1 << 3);
    /// Set by the ledger when a closing transfer succeeds. Never set at creation.
    pub const CLOSED: Self = Self(1 << 5);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// An account as it must exist in the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerAccount {
    pub id: AccountId,
    pub ledger: u32,
    pub code: u16,
    pub flags: AccountFlags,
}

/// An account as the ledger reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerAccountState {
    pub account: LedgerAccount,
    pub debits_pending: u128,
    pub debits_posted: u128,
    pub credits_pending: u128,
    pub credits_posted: u128,
}

impl LedgerAccountState {
    pub fn is_closed(&self) -> bool {
        self.account.flags.contains(AccountFlags::CLOSED)
    }
}

/// One side of a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Debit,
    Credit,
}

/// Which side of a transfer increases an account's balance.
pub type NormalSide = Side;

/// Transfer codes for transfers the server makes on its own. TigerBeetle gives
/// codes no meaning; they categorise transfers for a reader of a report.
/// Callers may not use them.
pub const CODE_FREEZE: u16 = 1001;
pub const CODE_SWEEP: u16 = 1002;
pub const CODE_CLOSE: u16 = 1003;

/// Transfer flags, with the bit values of the TigerBeetle protocol. The
/// adapter checks they match its client's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransferFlags(pub u16);

impl TransferFlags {
    pub const NONE: Self = Self(0);
    pub const LINKED: Self = Self(1 << 0);
    pub const PENDING: Self = Self(1 << 1);
    pub const POST_PENDING_TRANSFER: Self = Self(1 << 2);
    pub const VOID_PENDING_TRANSFER: Self = Self(1 << 3);
    pub const BALANCING_DEBIT: Self = Self(1 << 4);
    pub const BALANCING_CREDIT: Self = Self(1 << 5);
    pub const CLOSING_DEBIT: Self = Self(1 << 6);
    pub const CLOSING_CREDIT: Self = Self(1 << 7);
    pub const IMPORTED: Self = Self(1 << 8);
    /// Every bit the protocol defines; any other is reserved.
    const KNOWN: u16 = (1 << 9) - 1;

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any flag of `other` is set.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

/// A transfer as it is submitted to the ledger. Mirrors TigerBeetle's
/// `Transfer`, except that the timestamp is the ledger's to assign.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerTransfer {
    pub id: TransferId,
    /// Unset (zero) when posting or voiding a pending transfer: it then
    /// defaults to the pending transfer's.
    pub debit_account_id: AccountId,
    pub credit_account_id: AccountId,
    /// For a post, `u128::MAX` means the pending transfer's whole amount.
    pub amount: u128,
    /// Names the pending transfer to post or void.
    pub pending_id: Option<TransferId>,
    pub user_data_128: u128,
    pub user_data_64: u64,
    pub user_data_32: u32,
    /// Seconds after arrival until a pending transfer expires; 0 is never.
    pub timeout: u32,
    pub ledger: u32,
    pub code: u16,
    pub flags: TransferFlags,
}

impl Default for LedgerTransfer {
    fn default() -> Self {
        Self {
            id: TransferId::new(0),
            debit_account_id: AccountId::new(0),
            credit_account_id: AccountId::new(0),
            amount: 0,
            pending_id: None,
            user_data_128: 0,
            user_data_64: 0,
            user_data_32: 0,
            timeout: 0,
            ledger: 0,
            code: 0,
            flags: TransferFlags::NONE,
        }
    }
}

/// A transfer as the ledger reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerTransferState {
    pub transfer: LedgerTransfer,
    /// Nanoseconds since the UNIX epoch, assigned by the ledger. Unique and
    /// increasing, so it orders transfers and pages through them.
    pub timestamp: u64,
}

/// An account's balances as of one transfer. Only accounts with the history
/// flag have these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerBalance {
    pub debits_pending: u128,
    pub debits_posted: u128,
    pub credits_pending: u128,
    pub credits_posted: u128,
    pub timestamp: u64,
}

/// Which of an account's transfers to list, newest or oldest first. Zero in
/// `user_data_*`, `code` and `timestamp_*` means no filter. With neither
/// `debits` nor `credits` set, nothing matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerAccountFilter {
    pub account_id: AccountId,
    pub user_data_128: u128,
    pub user_data_64: u64,
    pub user_data_32: u32,
    pub code: u16,
    /// Inclusive bounds on the transfer timestamp.
    pub timestamp_min: u64,
    pub timestamp_max: u64,
    /// At most this many results; must be above zero.
    pub limit: u32,
    pub debits: bool,
    pub credits: bool,
    pub reversed: bool,
}

impl LedgerAccountFilter {
    /// Every transfer of the account, oldest first, up to `limit`.
    pub fn all(account_id: AccountId, limit: u32) -> Self {
        Self {
            account_id,
            user_data_128: 0,
            user_data_64: 0,
            user_data_32: 0,
            code: 0,
            timestamp_min: 0,
            timestamp_max: 0,
            limit,
            debits: true,
            credits: true,
            reversed: false,
        }
    }
}

/// Which transfers to find across a ledger. Zero in a field means no filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerQueryFilter {
    pub user_data_128: u128,
    pub user_data_64: u64,
    pub user_data_32: u32,
    pub ledger: u32,
    pub code: u16,
    pub timestamp_min: u64,
    pub timestamp_max: u64,
    pub limit: u32,
    pub reversed: bool,
}

/// A transfer the ledger accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferCreated {
    pub timestamp: u64,
    /// True when the transfer was already there with the same fields: the
    /// answer to a retry of a request that had committed.
    pub existed: bool,
}

/// Why the ledger refused a transfer, in groups a caller can act on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransferRejection {
    /// The id exists with different fields: reuse of a key, not a retry.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The transfer was fine, but another in its chain failed.
    #[error("linked event failed")]
    LinkedEventFailed,
    /// The last transfer of the batch is marked linked, so its chain never ends.
    #[error("linked event chain open")]
    LinkedEventChainOpen,
    #[error("exceeds credits")]
    ExceedsCredits,
    #[error("exceeds debits")]
    ExceedsDebits,
    #[error("{0:?} account not found")]
    AccountNotFound(Side),
    #[error("{0:?} account is closed")]
    AccountClosed(Side),
    /// The accounts are on different ledgers, or not on the transfer's.
    #[error("accounts and transfer are not on the same ledger")]
    LedgerMismatch,
    #[error("pending transfer not found")]
    PendingNotFound,
    #[error("transfer is not pending")]
    PendingNotPending,
    #[error("pending transfer already posted")]
    PendingAlreadyPosted,
    #[error("pending transfer already voided")]
    PendingAlreadyVoided,
    #[error("pending transfer expired")]
    PendingExpired,
    /// A post or void disagrees with the pending transfer it names.
    #[error("does not match the pending transfer: {0}")]
    PendingMismatch(String),
    #[error("overflow: {0}")]
    Overflow(String),
    /// The transfer is malformed.
    #[error("invalid: {0}")]
    Invalid(String),
}

/// What the ledger answered for one transfer of a request.
pub type TransferResult = Result<TransferCreated, TransferRejection>;

/// TigerBeetle's own checks that need no state, so that an in-memory ledger
/// can apply them too. One answer per transfer, in order. A real ledger runs
/// them itself and does not need this.
pub fn validate(batch: &[LedgerTransfer]) -> Vec<Result<(), TransferRejection>> {
    let mut answers: Vec<_> = batch.iter().map(validate_one).collect();
    if let (Some(last), Some(answer)) = (batch.last(), answers.last_mut())
        && last.flags.contains(TransferFlags::LINKED)
        && answer.is_ok()
    {
        *answer = Err(TransferRejection::LinkedEventChainOpen);
    }
    answers
}

fn validate_one(t: &LedgerTransfer) -> Result<(), TransferRejection> {
    use TransferFlags as F;
    let invalid = |why: &str| Err(TransferRejection::Invalid(why.into()));
    let unusable = |id: u128| id == 0 || id == u128::MAX;
    let f = t.flags;
    if f.0 & !F::KNOWN != 0 {
        return invalid("reserved flag");
    }
    if unusable(t.id.get()) {
        return invalid("id must be neither zero nor the maximum");
    }
    let resolves = f.intersects(F::POST_PENDING_TRANSFER.union(F::VOID_PENDING_TRANSFER));
    let phases = [
        F::PENDING,
        F::POST_PENDING_TRANSFER,
        F::VOID_PENDING_TRANSFER,
    ]
    .into_iter()
    .filter(|p| f.contains(*p))
    .count();
    let balancing = f.intersects(F::BALANCING_DEBIT.union(F::BALANCING_CREDIT));
    let closing = f.intersects(F::CLOSING_DEBIT.union(F::CLOSING_CREDIT));
    // Posting or voiding a pending transfer excludes every other flag (balancing
    // and closing ones included), and `pending` excludes both of them. Checked
    // before the closing rule, as TigerBeetle does.
    if phases > 1 || (resolves && (balancing || closing)) {
        return invalid("flags are mutually exclusive");
    }
    if closing && !f.contains(F::PENDING) {
        return invalid("a closing transfer must be pending");
    }
    if t.timeout != 0 && (!f.contains(F::PENDING) || f.contains(F::IMPORTED)) {
        return invalid("timeout is for pending transfers");
    }
    if resolves {
        match t.pending_id {
            Some(p) if !unusable(p.get()) && p != t.id => Ok(()),
            _ => invalid("pending id must name another transfer"),
        }
    } else {
        let (debit, credit) = (t.debit_account_id.get(), t.credit_account_id.get());
        if t.pending_id.is_some() {
            invalid("pending id must be zero")
        } else if unusable(debit) || unusable(credit) {
            invalid("account ids must be neither zero nor the maximum")
        } else if debit == credit {
            invalid("accounts must be different")
        } else if t.ledger == 0 {
            invalid("ledger must not be zero")
        } else if t.code == 0 {
            invalid("code must not be zero")
        } else {
            Ok(())
        }
    }
}

/// A change to whether an account accepts transfers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusChange {
    /// Block every transfer to or from `account`. The balance is untouched.
    Freeze {
        account: AccountId,
        ledger: u32,
        /// Zero-amount counterparty of the closing transfer.
        control: AccountId,
        closing: TransferId,
    },
    /// Lift a freeze by voiding the closing transfer that caused it.
    Unfreeze {
        void: TransferId,
        pending: TransferId,
    },
    /// Sweep the whole balance to `sweep_to`, then block the account.
    Close {
        account: AccountId,
        ledger: u32,
        side: NormalSide,
        control: AccountId,
        sweep_to: AccountId,
        sweep: TransferId,
        closing: TransferId,
    },
}

#[async_trait]
pub trait LedgerBackend: Send + Sync + 'static {
    /// Succeeds if the store of record can currently be reached.
    async fn ping(&self) -> Result<(), BackendError>;

    /// Creates the accounts. An account that already exists with the same
    /// fields counts as created.
    async fn create_accounts(&self, accounts: &[LedgerAccount]) -> Result<(), BackendError>;

    /// Returns the accounts that exist, in no particular order.
    async fn lookup_accounts(
        &self,
        ids: &[AccountId],
    ) -> Result<Vec<LedgerAccountState>, BackendError>;

    async fn apply_status_change(&self, change: &StatusChange) -> Result<(), BackendError>;

    /// Submits transfers in one request and answers for each, in order. A
    /// transfer the ledger refuses is an `Err` entry, not an error of the call:
    /// the others may well have committed. Transfers flagged `LINKED` form a
    /// chain with the one after them, which commits whole or not at all.
    /// Repeating a transfer with the same id and fields is `existed`, so a
    /// retry after an outage is safe.
    async fn create_transfers(
        &self,
        transfers: &[LedgerTransfer],
    ) -> Result<Vec<TransferResult>, BackendError>;

    /// Returns the transfers that exist, in no particular order.
    async fn lookup_transfers(
        &self,
        ids: &[TransferId],
    ) -> Result<Vec<LedgerTransferState>, BackendError>;

    /// The transfers that debit or credit an account, ordered by timestamp.
    async fn get_account_transfers(
        &self,
        filter: &LedgerAccountFilter,
    ) -> Result<Vec<LedgerTransferState>, BackendError>;

    /// The account's balance after each of its transfers, ordered by
    /// timestamp. Empty unless the account has the history flag.
    async fn get_account_balances(
        &self,
        filter: &LedgerAccountFilter,
    ) -> Result<Vec<LedgerBalance>, BackendError>;

    /// The transfers that match, across accounts, ordered by timestamp.
    async fn query_transfers(
        &self,
        filter: &LedgerQueryFilter,
    ) -> Result<Vec<LedgerTransferState>, BackendError>;

    /// The transfer with this id, if the ledger holds it. Like
    /// [`Self::lookup_account`], an answer for any other id is an error.
    async fn lookup_transfer(
        &self,
        id: TransferId,
    ) -> Result<Option<LedgerTransferState>, BackendError> {
        let found = self
            .lookup_transfers(&[id])
            .await?
            .one_or_none()
            .map_err(|_| BackendError::Rejected(format!("several transfers answered for {id}")))?;
        match found {
            Some(state) if state.transfer.id != id => Err(BackendError::Rejected(format!(
                "transfer {} answered for {id}",
                state.transfer.id
            ))),
            found => Ok(found),
        }
    }

    /// The account with this id, if the ledger holds it. Asking for one id and
    /// getting back several, or a different one, means the store is not
    /// behaving as it should; that is an error, never a silent pick.
    async fn lookup_account(
        &self,
        id: AccountId,
    ) -> Result<Option<LedgerAccountState>, BackendError> {
        let found = self
            .lookup_accounts(&[id])
            .await?
            .one_or_none()
            .map_err(|_| BackendError::Rejected(format!("several accounts answered for {id}")))?;
        match found {
            Some(state) if state.account.id != id => Err(BackendError::Rejected(format!(
                "account {} answered for {id}",
                state.account.id
            ))),
            found => Ok(found),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ledger that answers every lookup with a fixed list of accounts.
    struct Answers(Vec<AccountId>);

    #[async_trait]
    impl LedgerBackend for Answers {
        async fn ping(&self) -> Result<(), BackendError> {
            Ok(())
        }

        async fn create_accounts(&self, _: &[LedgerAccount]) -> Result<(), BackendError> {
            Ok(())
        }

        async fn lookup_accounts(
            &self,
            _: &[AccountId],
        ) -> Result<Vec<LedgerAccountState>, BackendError> {
            Ok(self
                .0
                .iter()
                .map(|id| LedgerAccountState {
                    account: LedgerAccount {
                        id: *id,
                        ledger: 840,
                        code: 1,
                        flags: AccountFlags::NONE,
                    },
                    debits_pending: 0,
                    debits_posted: 0,
                    credits_pending: 0,
                    credits_posted: 0,
                })
                .collect())
        }

        async fn apply_status_change(&self, _: &StatusChange) -> Result<(), BackendError> {
            Ok(())
        }

        async fn create_transfers(
            &self,
            _: &[LedgerTransfer],
        ) -> Result<Vec<TransferResult>, BackendError> {
            Ok(vec![])
        }

        async fn lookup_transfers(
            &self,
            _: &[TransferId],
        ) -> Result<Vec<LedgerTransferState>, BackendError> {
            Ok(vec![])
        }

        async fn get_account_transfers(
            &self,
            _: &LedgerAccountFilter,
        ) -> Result<Vec<LedgerTransferState>, BackendError> {
            Ok(vec![])
        }

        async fn get_account_balances(
            &self,
            _: &LedgerAccountFilter,
        ) -> Result<Vec<LedgerBalance>, BackendError> {
            Ok(vec![])
        }

        async fn query_transfers(
            &self,
            _: &LedgerQueryFilter,
        ) -> Result<Vec<LedgerTransferState>, BackendError> {
            Ok(vec![])
        }
    }

    fn transfer() -> LedgerTransfer {
        LedgerTransfer {
            id: TransferId::new(1),
            debit_account_id: AccountId::new(2),
            credit_account_id: AccountId::new(3),
            amount: 10,
            ledger: 840,
            code: 1,
            ..LedgerTransfer::default()
        }
    }

    fn refused(t: LedgerTransfer) -> bool {
        validate(&[t])[0].is_err()
    }

    #[test]
    fn validation_accepts_the_shapes_of_a_transfer() {
        let pending = LedgerTransfer {
            flags: TransferFlags::PENDING,
            timeout: 60,
            ..transfer()
        };
        let post = LedgerTransfer {
            id: TransferId::new(9),
            pending_id: Some(TransferId::new(1)),
            amount: u128::MAX,
            flags: TransferFlags::POST_PENDING_TRANSFER,
            ..LedgerTransfer::default()
        };
        for t in [transfer(), pending, post] {
            assert_eq!(validate(&[t]), [Ok(())], "{t:?}");
        }
    }

    #[test]
    fn validation_refuses_what_tigerbeetle_would() {
        use TransferFlags as F;
        let id = |n| TransferId::new(n);
        let post = LedgerTransfer {
            pending_id: Some(id(5)),
            flags: F::POST_PENDING_TRANSFER,
            ..transfer()
        };
        for bad in [
            LedgerTransfer {
                id: id(0),
                ..transfer()
            },
            LedgerTransfer {
                id: id(u128::MAX),
                ..transfer()
            },
            LedgerTransfer {
                ledger: 0,
                ..transfer()
            },
            LedgerTransfer {
                code: 0,
                ..transfer()
            },
            LedgerTransfer {
                credit_account_id: AccountId::new(2),
                ..transfer()
            },
            LedgerTransfer {
                debit_account_id: AccountId::new(0),
                ..transfer()
            },
            LedgerTransfer {
                pending_id: Some(id(5)),
                ..transfer()
            },
            LedgerTransfer {
                timeout: 5,
                ..transfer()
            },
            LedgerTransfer {
                flags: F(1 << 9),
                ..transfer()
            },
            LedgerTransfer {
                flags: F::CLOSING_DEBIT,
                ..transfer()
            },
            LedgerTransfer {
                flags: F::PENDING.union(F::POST_PENDING_TRANSFER),
                ..transfer()
            },
            LedgerTransfer {
                pending_id: None,
                ..post
            },
            LedgerTransfer {
                pending_id: Some(id(1)),
                ..post
            },
            LedgerTransfer {
                flags: post.flags.union(F::BALANCING_DEBIT),
                ..post
            },
            LedgerTransfer { timeout: 5, ..post },
        ] {
            assert!(refused(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_chain_cannot_end_open() {
        let linked = LedgerTransfer {
            flags: TransferFlags::LINKED,
            ..transfer()
        };
        assert!(validate(&[linked, transfer()])[1].is_ok());
        let answers = validate(&[transfer(), linked]);
        assert!(answers[0].is_ok() && answers[1].is_err());
    }

    #[tokio::test]
    async fn lookup_transfer_returns_none_when_the_ledger_has_none() {
        let found = Answers(vec![]).lookup_transfer(TransferId::new(1)).await;
        assert!(found.unwrap().is_none());
    }

    #[tokio::test]
    async fn lookup_account_accepts_none_or_the_account_asked_for() {
        let id = AccountId::new(1);
        assert!(Answers(vec![]).lookup_account(id).await.unwrap().is_none());
        let found = Answers(vec![id]).lookup_account(id).await.unwrap();
        assert_eq!(found.unwrap().account.id, id);
    }

    #[tokio::test]
    async fn lookup_account_refuses_several_answers_or_another_account() {
        let id = AccountId::new(1);
        let other = AccountId::new(2);
        for answers in [vec![id, id], vec![id, other], vec![other]] {
            let err = Answers(answers).lookup_account(id).await.unwrap_err();
            assert!(matches!(err, BackendError::Rejected(_)), "{err}");
        }
    }
}
