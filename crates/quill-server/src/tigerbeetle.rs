//! TigerBeetle adapter for [`LedgerBackend`].
//!
//! TigerBeetle is the source of truth for accounts, transfers and balances.
//! Everything that knows what a TigerBeetle transfer looks like lives here;
//! the rest of the server speaks in the vocabulary of `ledger.rs`.

use std::{future::Future, time::Duration};

use async_trait::async_trait;
use quill_sdk::{AccountId, TransferId};
use tigerbeetle as tb;
use tokio::time::timeout;

use crate::ledger::{
    AccountFlags, BackendError, CODE_CLOSE, CODE_FREEZE, CODE_SWEEP, LedgerAccount,
    LedgerAccountFilter, LedgerAccountState, LedgerBackend, LedgerBalance, LedgerQueryFilter,
    LedgerTransfer, LedgerTransferState, NormalSide, Side, StatusChange, TransferCreated,
    TransferFlags, TransferRejection, TransferResult,
};

/// A fresh account id. TigerBeetle time-based ids are monotonic, which keeps
/// writes append-mostly in its LSM tree, and the same property carries over to
/// the Postgres `uuid` primary key.
pub fn new_account_id() -> AccountId {
    AccountId::new(tb::id())
}

pub fn new_transfer_id() -> TransferId {
    TransferId::new(tb::id())
}

pub struct TigerBeetleLedger {
    client: tb::Client,
    /// The client retries a dead replica forever, so every call is bounded.
    timeout: Duration,
}

impl TigerBeetleLedger {
    pub fn connect(
        cluster_id: u128,
        addresses: &[String],
        timeout: Duration,
    ) -> Result<Self, BackendError> {
        let client = tb::Client::new(cluster_id, &addresses.join(","))
            .map_err(|e| BackendError::Unavailable(format!("connecting: {e}")))?;
        Ok(Self { client, timeout })
    }

    async fn bounded<T>(
        &self,
        request: Result<impl Future<Output = Result<T, tb::PacketStatus>>, tb::ClientClosed>,
    ) -> Result<T, BackendError> {
        let request = request.map_err(|e| BackendError::Unavailable(e.to_string()))?;
        match timeout(self.timeout, request).await {
            Err(_) => Err(BackendError::Unavailable(format!(
                "no reply within {:?}",
                self.timeout
            ))),
            Ok(Err(tb::PacketStatus::TooMuchData | tb::PacketStatus::InvalidDataSize)) => Err(
                BackendError::Rejected("request exceeds the maximum batch size".into()),
            ),
            Ok(Err(e)) => Err(BackendError::Unavailable(e.to_string())),
            Ok(Ok(reply)) => Ok(reply),
        }
    }

    async fn submit(&self, transfers: &[tb::Transfer]) -> Result<(), BackendError> {
        let results = self
            .bounded(self.client.create_transfers(transfers))
            .await?;
        transfer_outcome(transfers.len(), results.iter().map(|r| r.status))
    }

    async fn read_transfers(
        &self,
        request: Result<
            impl Future<Output = Result<Vec<tb::Transfer>, tb::PacketStatus>>,
            tb::ClientClosed,
        >,
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        let found = self.bounded(request).await?;
        Ok(found.into_iter().map(from_tb_transfer).collect())
    }
}

#[async_trait]
impl LedgerBackend for TigerBeetleLedger {
    async fn ping(&self) -> Result<(), BackendError> {
        // A real round trip to the cluster; the account need not exist.
        self.lookup_accounts(&[AccountId::new(1)]).await.map(drop)
    }

    async fn create_accounts(&self, accounts: &[LedgerAccount]) -> Result<(), BackendError> {
        let events: Vec<tb::Account> = accounts.iter().map(to_tb_account).collect();
        let results = self.bounded(self.client.create_accounts(&events)).await?;
        if results.len() != events.len() {
            return Err(BackendError::Rejected(format!(
                "expected {} results, got {}",
                events.len(),
                results.len()
            )));
        }
        for result in results {
            use tb::CreateAccountStatus as S;
            match result.status {
                S::Created | S::Exists => {}
                status if is_conflict(&status) => {
                    return Err(BackendError::Conflict(status.to_string()));
                }
                status => return Err(BackendError::Rejected(status.to_string())),
            }
        }
        Ok(())
    }

    async fn lookup_accounts(
        &self,
        ids: &[AccountId],
    ) -> Result<Vec<LedgerAccountState>, BackendError> {
        let ids: Vec<u128> = ids.iter().map(|id| id.get()).collect();
        let accounts = self.bounded(self.client.lookup_accounts(&ids)).await?;
        Ok(accounts.into_iter().map(from_tb_account).collect())
    }

    async fn apply_status_change(&self, change: &StatusChange) -> Result<(), BackendError> {
        self.submit(&status_change_transfers(change)).await
    }

    async fn create_transfers(
        &self,
        transfers: &[LedgerTransfer],
    ) -> Result<Vec<TransferResult>, BackendError> {
        let events: Vec<tb::Transfer> = transfers.iter().map(to_tb_transfer).collect();
        let results = self.bounded(self.client.create_transfers(&events)).await?;
        if results.len() != events.len() {
            return Err(BackendError::Rejected(format!(
                "expected {} results, got {}",
                events.len(),
                results.len()
            )));
        }
        Ok(results
            .into_iter()
            .map(|r| transfer_result(r.status, r.timestamp))
            .collect())
    }

    async fn lookup_transfers(
        &self,
        ids: &[TransferId],
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        let ids: Vec<u128> = ids.iter().map(|id| id.get()).collect();
        self.read_transfers(self.client.lookup_transfers(&ids))
            .await
    }

    async fn get_account_transfers(
        &self,
        filter: &LedgerAccountFilter,
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        self.read_transfers(
            self.client
                .get_account_transfers(to_tb_account_filter(filter)),
        )
        .await
    }

    async fn get_account_balances(
        &self,
        filter: &LedgerAccountFilter,
    ) -> Result<Vec<LedgerBalance>, BackendError> {
        let balances = self
            .bounded(
                self.client
                    .get_account_balances(to_tb_account_filter(filter)),
            )
            .await?;
        Ok(balances
            .into_iter()
            .map(|b| LedgerBalance {
                debits_pending: b.debits_pending,
                debits_posted: b.debits_posted,
                credits_pending: b.credits_pending,
                credits_posted: b.credits_posted,
                timestamp: b.timestamp,
            })
            .collect())
    }

    async fn query_transfers(
        &self,
        filter: &LedgerQueryFilter,
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        let filter = tb::QueryFilter {
            user_data_128: filter.user_data_128,
            user_data_64: filter.user_data_64,
            user_data_32: filter.user_data_32,
            ledger: filter.ledger,
            code: filter.code,
            timestamp_min: filter.timestamp_min,
            timestamp_max: filter.timestamp_max,
            limit: filter.limit,
            flags: if filter.reversed {
                tb::QueryFilterFlags::Reversed
            } else {
                tb::QueryFilterFlags::empty()
            },
            ..Default::default()
        };
        self.read_transfers(self.client.query_transfers(filter))
            .await
    }
}

fn to_tb_transfer(t: &LedgerTransfer) -> tb::Transfer {
    tb::Transfer {
        id: t.id.get(),
        debit_account_id: t.debit_account_id.get(),
        credit_account_id: t.credit_account_id.get(),
        amount: t.amount,
        pending_id: t.pending_id.map_or(0, TransferId::get),
        user_data_128: t.user_data_128,
        user_data_64: t.user_data_64,
        user_data_32: t.user_data_32,
        timeout: t.timeout,
        ledger: t.ledger,
        code: t.code,
        flags: tb::TransferFlags(t.flags.0),
        timestamp: 0,
    }
}

fn from_tb_transfer(t: tb::Transfer) -> LedgerTransferState {
    LedgerTransferState {
        transfer: LedgerTransfer {
            id: TransferId::new(t.id),
            debit_account_id: AccountId::new(t.debit_account_id),
            credit_account_id: AccountId::new(t.credit_account_id),
            amount: t.amount,
            pending_id: (t.pending_id != 0).then(|| TransferId::new(t.pending_id)),
            user_data_128: t.user_data_128,
            user_data_64: t.user_data_64,
            user_data_32: t.user_data_32,
            timeout: t.timeout,
            ledger: t.ledger,
            code: t.code,
            flags: TransferFlags(t.flags.0),
        },
        timestamp: t.timestamp,
    }
}

fn to_tb_account_filter(f: &LedgerAccountFilter) -> tb::AccountFilter {
    let mut flags = tb::AccountFilterFlags::empty();
    for (set, flag) in [
        (f.debits, tb::AccountFilterFlags::Debits),
        (f.credits, tb::AccountFilterFlags::Credits),
        (f.reversed, tb::AccountFilterFlags::Reversed),
    ] {
        if set {
            flags = flags | flag;
        }
    }
    tb::AccountFilter {
        account_id: f.account_id.get(),
        user_data_128: f.user_data_128,
        user_data_64: f.user_data_64,
        user_data_32: f.user_data_32,
        code: f.code,
        timestamp_min: f.timestamp_min,
        timestamp_max: f.timestamp_max,
        limit: f.limit,
        flags,
        ..Default::default()
    }
}

/// One transfer's answer from the ledger.
fn transfer_result(status: tb::CreateTransferStatus, timestamp: u64) -> TransferResult {
    use tb::CreateTransferStatus as S;
    match status {
        S::Created => Ok(TransferCreated {
            timestamp,
            existed: false,
        }),
        S::Exists => Ok(TransferCreated {
            timestamp,
            existed: true,
        }),
        status => Err(rejection(status)),
    }
}

/// Groups the ledger's statuses (there are some seventy) by what a caller can
/// do about them.
fn rejection(status: tb::CreateTransferStatus) -> TransferRejection {
    use TransferRejection as R;
    use tb::CreateTransferStatus as S;
    match status {
        _ if is_conflict(&status) || status == S::IdAlreadyFailed => {
            R::Conflict(status.to_string())
        }
        S::LinkedEventFailed => R::LinkedEventFailed,
        S::LinkedEventChainOpen => R::LinkedEventChainOpen,
        S::ExceedsCredits => R::ExceedsCredits,
        S::ExceedsDebits => R::ExceedsDebits,
        S::DebitAccountNotFound => R::AccountNotFound(Side::Debit),
        S::CreditAccountNotFound => R::AccountNotFound(Side::Credit),
        S::DebitAccountAlreadyClosed => R::AccountClosed(Side::Debit),
        S::CreditAccountAlreadyClosed => R::AccountClosed(Side::Credit),
        S::AccountsMustHaveTheSameLedger | S::TransferMustHaveTheSameLedgerAsAccounts => {
            R::LedgerMismatch
        }
        S::PendingTransferNotFound => R::PendingNotFound,
        S::PendingTransferNotPending => R::PendingNotPending,
        S::PendingTransferAlreadyPosted => R::PendingAlreadyPosted,
        S::PendingTransferAlreadyVoided => R::PendingAlreadyVoided,
        S::PendingTransferExpired => R::PendingExpired,
        S::PendingTransferHasDifferentDebitAccountId
        | S::PendingTransferHasDifferentCreditAccountId
        | S::PendingTransferHasDifferentLedger
        | S::PendingTransferHasDifferentCode
        | S::PendingTransferHasDifferentAmount
        | S::ExceedsPendingTransferAmount => R::PendingMismatch(status.to_string()),
        S::OverflowsDebitsPending
        | S::OverflowsCreditsPending
        | S::OverflowsDebitsPosted
        | S::OverflowsCreditsPosted
        | S::OverflowsDebits
        | S::OverflowsCredits
        | S::OverflowsTimeout => R::Overflow(status.to_string()),
        status => R::Invalid(status.to_string()),
    }
}

fn to_tb_account(a: &LedgerAccount) -> tb::Account {
    tb::Account {
        id: a.id.get(),
        ledger: a.ledger,
        code: a.code,
        flags: tb::AccountFlags(a.flags.0),
        ..Default::default()
    }
}

fn from_tb_account(a: tb::Account) -> LedgerAccountState {
    LedgerAccountState {
        account: LedgerAccount {
            id: AccountId::new(a.id),
            ledger: a.ledger,
            code: a.code,
            flags: AccountFlags(a.flags.0),
        },
        debits_pending: a.debits_pending,
        debits_posted: a.debits_posted,
        credits_pending: a.credits_pending,
        credits_posted: a.credits_posted,
    }
}

/// The transfers that realise a status change. A freeze is one pending
/// transfer that closes the account and moves nothing; permanent close first
/// sweeps the whole balance, in one atomic chain.
fn status_change_transfers(change: &StatusChange) -> Vec<tb::Transfer> {
    use tb::TransferFlags as F;
    match *change {
        StatusChange::Freeze {
            account,
            ledger,
            control,
            closing,
        } => vec![tb::Transfer {
            id: closing.get(),
            debit_account_id: account.get(),
            credit_account_id: control.get(),
            amount: 0,
            ledger,
            code: CODE_FREEZE,
            // timeout 0: a closing transfer that expired would silently
            // un-freeze the account.
            timeout: 0,
            flags: F::Pending | F::ClosingDebit,
            ..Default::default()
        }],
        StatusChange::Unfreeze { void, pending } => vec![tb::Transfer {
            id: void.get(),
            pending_id: pending.get(),
            flags: F::VoidPendingTransfer,
            ..Default::default()
        }],
        StatusChange::Close {
            account,
            ledger,
            side,
            control,
            sweep_to,
            sweep,
            closing,
        } => {
            // Sweeping empties the account on its normal side; the closing
            // flag goes on whichever side the account is.
            let (sweep, close) = match side {
                NormalSide::Credit => (
                    tb::Transfer {
                        debit_account_id: account.get(),
                        credit_account_id: sweep_to.get(),
                        flags: F::Linked | F::BalancingDebit,
                        ..sweep_transfer(sweep, ledger)
                    },
                    tb::Transfer {
                        debit_account_id: account.get(),
                        credit_account_id: control.get(),
                        flags: F::Pending | F::ClosingDebit,
                        ..close_transfer(closing, ledger)
                    },
                ),
                NormalSide::Debit => (
                    tb::Transfer {
                        debit_account_id: sweep_to.get(),
                        credit_account_id: account.get(),
                        flags: F::Linked | F::BalancingCredit,
                        ..sweep_transfer(sweep, ledger)
                    },
                    tb::Transfer {
                        debit_account_id: control.get(),
                        credit_account_id: account.get(),
                        flags: F::Pending | F::ClosingCredit,
                        ..close_transfer(closing, ledger)
                    },
                ),
            };
            vec![sweep, close]
        }
    }
}

fn sweep_transfer(id: TransferId, ledger: u32) -> tb::Transfer {
    tb::Transfer {
        id: id.get(),
        amount: u128::MAX, // balancing: moves exactly the balance
        ledger,
        code: CODE_SWEEP,
        ..Default::default()
    }
}

fn close_transfer(id: TransferId, ledger: u32) -> tb::Transfer {
    tb::Transfer {
        id: id.get(),
        amount: 0,
        ledger,
        code: CODE_CLOSE,
        timeout: 0,
        ..Default::default()
    }
}

/// An id that exists with different fields is reuse of a key, not a retry.
fn is_conflict(status: &impl std::fmt::Debug) -> bool {
    format!("{status:?}").starts_with("ExistsWithDifferent")
}

/// Folds the per-event results of a transfer request into one outcome.
/// `Exists` is success: it is how a retry of a committed request answers.
fn transfer_outcome(
    events: usize,
    statuses: impl ExactSizeIterator<Item = tb::CreateTransferStatus>,
) -> Result<(), BackendError> {
    use tb::CreateTransferStatus as S;
    if statuses.len() != events {
        return Err(BackendError::Rejected(format!(
            "expected {events} results, got {}",
            statuses.len()
        )));
    }
    // In a failed linked chain every event reports `LinkedEventFailed` except
    // the one that caused it, so report that one.
    let mut statuses = statuses;
    let failure = statuses.find(|s| !matches!(s, S::Created | S::Exists | S::LinkedEventFailed));
    match failure.map(rejection) {
        None => Ok(()),
        Some(TransferRejection::Conflict(why)) => Err(BackendError::Conflict(why)),
        Some(other) => Err(BackendError::Rejected(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_bits_match_the_client() {
        assert_eq!(
            AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS.0,
            tb::AccountFlags::DebitsMustNotExceedCredits.0
        );
        assert_eq!(
            AccountFlags::CREDITS_MUST_NOT_EXCEED_DEBITS.0,
            tb::AccountFlags::CreditsMustNotExceedDebits.0
        );
        assert_eq!(AccountFlags::HISTORY.0, tb::AccountFlags::History.0);
        assert_eq!(AccountFlags::CLOSED.0, tb::AccountFlags::Closed.0);
    }

    #[test]
    fn generated_ids_sort_the_same_everywhere() {
        let ids: Vec<AccountId> = (0..1000).map(|_| new_account_id()).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "u128 order");
        assert!(
            ids.windows(2).all(|w| w[0].to_uuid() < w[1].to_uuid()),
            "uuid order"
        );
        assert!(
            ids.windows(2).all(|w| w[0].to_string() < w[1].to_string()),
            "text order"
        );
    }

    #[test]
    fn conflicts_are_told_apart_from_other_rejections() {
        assert!(is_conflict(
            &tb::CreateAccountStatus::ExistsWithDifferentLedger
        ));
        assert!(is_conflict(
            &tb::CreateTransferStatus::ExistsWithDifferentAmount
        ));
        assert!(!is_conflict(&tb::CreateTransferStatus::Exists));
        assert!(!is_conflict(
            &tb::CreateTransferStatus::DebitAccountAlreadyClosed
        ));
    }

    #[test]
    fn chain_failure_reports_the_cause_not_the_linked_failures() {
        use tb::CreateTransferStatus as S;
        let outcome = transfer_outcome(
            3,
            [
                S::LinkedEventFailed,
                S::ExceedsCredits,
                S::LinkedEventFailed,
            ]
            .into_iter(),
        );
        match outcome {
            Err(BackendError::Rejected(msg)) => assert!(msg.contains("exceeds")),
            other => panic!("unexpected {other:?}"),
        }
        assert!(transfer_outcome(2, [S::Created, S::Exists].into_iter()).is_ok());
        assert!(transfer_outcome(2, [S::Created].into_iter()).is_err());
    }

    #[test]
    fn freeze_closes_the_debit_side_and_moves_nothing() {
        let (account, control, closing) = (new_account_id(), new_account_id(), new_transfer_id());
        let t = &status_change_transfers(&StatusChange::Freeze {
            account,
            ledger: 840,
            control,
            closing,
        })[0];
        assert_eq!(t.amount, 0);
        assert_eq!(t.timeout, 0);
        assert_eq!(t.debit_account_id, account.get());
        assert_eq!(
            t.flags,
            tb::TransferFlags::Pending | tb::TransferFlags::ClosingDebit
        );
    }

    #[test]
    fn close_chain_is_linked_and_closes_the_normal_side() {
        let ids = (new_account_id(), new_account_id(), new_account_id());
        let (sweep, closing) = (new_transfer_id(), new_transfer_id());
        for (side, balancing, closing_flag) in [
            (
                NormalSide::Credit,
                tb::TransferFlags::BalancingDebit,
                tb::TransferFlags::ClosingDebit,
            ),
            (
                NormalSide::Debit,
                tb::TransferFlags::BalancingCredit,
                tb::TransferFlags::ClosingCredit,
            ),
        ] {
            let chain = status_change_transfers(&StatusChange::Close {
                account: ids.0,
                ledger: 840,
                side,
                control: ids.1,
                sweep_to: ids.2,
                sweep,
                closing,
            });
            assert_eq!(chain.len(), 2);
            assert_eq!(chain[0].flags, tb::TransferFlags::Linked | balancing);
            assert_eq!(chain[0].amount, u128::MAX);
            assert_eq!(chain[1].flags, tb::TransferFlags::Pending | closing_flag);
            assert_eq!(chain[1].amount, 0);
        }
    }

    #[test]
    fn transfer_flag_bits_match_the_client() {
        for (ours, theirs) in [
            (TransferFlags::LINKED, tb::TransferFlags::Linked),
            (TransferFlags::PENDING, tb::TransferFlags::Pending),
            (
                TransferFlags::POST_PENDING_TRANSFER,
                tb::TransferFlags::PostPendingTransfer,
            ),
            (
                TransferFlags::VOID_PENDING_TRANSFER,
                tb::TransferFlags::VoidPendingTransfer,
            ),
            (
                TransferFlags::BALANCING_DEBIT,
                tb::TransferFlags::BalancingDebit,
            ),
            (
                TransferFlags::BALANCING_CREDIT,
                tb::TransferFlags::BalancingCredit,
            ),
            (
                TransferFlags::CLOSING_DEBIT,
                tb::TransferFlags::ClosingDebit,
            ),
            (
                TransferFlags::CLOSING_CREDIT,
                tb::TransferFlags::ClosingCredit,
            ),
            (TransferFlags::IMPORTED, tb::TransferFlags::Imported),
        ] {
            assert_eq!(ours.0, theirs.0);
        }
    }

    #[test]
    fn a_transfer_survives_the_round_trip() {
        let transfer = LedgerTransfer {
            id: new_transfer_id(),
            debit_account_id: new_account_id(),
            credit_account_id: new_account_id(),
            amount: 125,
            pending_id: Some(new_transfer_id()),
            user_data_128: 1,
            user_data_64: 2,
            user_data_32: 3,
            timeout: 60,
            ledger: 840,
            code: 7,
            flags: TransferFlags::PENDING.union(TransferFlags::LINKED),
        };
        let back = from_tb_transfer(tb::Transfer {
            timestamp: 99,
            ..to_tb_transfer(&transfer)
        });
        assert_eq!(back.transfer, transfer);
        assert_eq!(back.timestamp, 99);
        let unset = LedgerTransfer {
            pending_id: None,
            ..transfer
        };
        assert_eq!(to_tb_transfer(&unset).pending_id, 0);
    }

    #[test]
    fn statuses_are_grouped_by_what_a_caller_can_do() {
        use TransferRejection as R;
        use tb::CreateTransferStatus as S;
        assert_eq!(
            transfer_result(S::Created, 5),
            Ok(TransferCreated {
                timestamp: 5,
                existed: false
            })
        );
        assert_eq!(
            transfer_result(S::Exists, 5),
            Ok(TransferCreated {
                timestamp: 5,
                existed: true
            })
        );
        assert!(matches!(
            rejection(S::ExistsWithDifferentAmount),
            R::Conflict(_)
        ));
        assert_eq!(rejection(S::ExceedsCredits), R::ExceedsCredits);
        assert_eq!(
            rejection(S::CreditAccountAlreadyClosed),
            R::AccountClosed(Side::Credit)
        );
        assert_eq!(
            rejection(S::TransferMustHaveTheSameLedgerAsAccounts),
            R::LedgerMismatch
        );
        assert!(matches!(
            rejection(S::ExceedsPendingTransferAmount),
            R::PendingMismatch(_)
        ));
        assert_eq!(rejection(S::PendingTransferExpired), R::PendingExpired);
        assert!(matches!(rejection(S::CodeMustNotBeZero), R::Invalid(_)));
    }

    #[test]
    fn account_filter_flags_follow_the_filter() {
        let mut filter = LedgerAccountFilter::all(new_account_id(), 10);
        let flags = to_tb_account_filter(&filter).flags;
        assert_eq!(
            flags,
            tb::AccountFilterFlags::Debits | tb::AccountFilterFlags::Credits
        );
        filter.debits = false;
        filter.reversed = true;
        assert_eq!(
            to_tb_account_filter(&filter).flags,
            tb::AccountFilterFlags::Credits | tb::AccountFilterFlags::Reversed
        );
    }
}
