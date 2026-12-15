//! Transfers between accounts, tenancy enforced.
//!
//! Every transfer is stamped with the ledger of the caller's program and
//! currency, and TigerBeetle refuses a transfer between accounts of different
//! ledgers, so one program cannot touch another's accounts or pending
//! transfers. The service adds two checks the ledger cannot make: control
//! accounts are off limits, and an account that is not on the ledger is
//! reported as not found, as the accounts API does.

use std::{
    collections::HashSet,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use quill_sdk::{AccountId, AccountType, Currency, DEFAULT_LEDGER, TransferId};

use super::model::{
    TransferPage, TransferRequest, active_pending, offset_accounts, offset_id, with_offset,
};
use crate::{
    accounts::{
        AccountError, AccountService,
        model::type_for_code,
        service::{DEFAULT_PAGE, MAX_PAGE},
    },
    ledger::{
        BackendError, CODE_CLOSE, CODE_FREEZE, LedgerAccountFilter, LedgerAccountState,
        LedgerBackend, LedgerBalance, LedgerQueryFilter, LedgerTransfer, LedgerTransferState,
        TransferRejection, TransferResult,
    },
    programs::Program,
};

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("invalid transfer: {0}")]
    Invalid(String),
    /// The account is not the program's, or does not exist.
    #[error("account {0} not found")]
    AccountNotFound(AccountId),
    #[error("transfer {0} not found")]
    NotFound(TransferId),
    /// Nothing is pending under this `user_data_128`: no pending transfer
    /// carries it, or every one was posted, voided or has expired.
    #[error("no pending transfer with user_data_128 {user_data_128:#x}")]
    NoActivePending { user_data_128: u128 },
    /// More than one is open under one `user_data_128`. Callers who keep a
    /// single open hold per value broke that rule: something created a pending
    /// transfer beside an open one instead of continuing it.
    #[error("{} pending transfers with user_data_128 {user_data_128:#x}", ids.len())]
    SeveralActivePending {
        user_data_128: u128,
        ids: Vec<TransferId>,
    },
    #[error(transparent)]
    Ledger(#[from] BackendError),
    #[error(transparent)]
    Accounts(AccountError),
}

impl From<AccountError> for TransferError {
    fn from(e: AccountError) -> Self {
        match e {
            AccountError::NotFound(id) => Self::AccountNotFound(id),
            other => Self::Accounts(other),
        }
    }
}

#[derive(Clone)]
pub struct TransferService {
    ledger: Arc<dyn LedgerBackend>,
    accounts: AccountService,
}

impl TransferService {
    pub fn new(ledger: Arc<dyn LedgerBackend>, accounts: AccountService) -> Self {
        Self { ledger, accounts }
    }

    /// Submits transfers of one currency and answers for each request, in
    /// order. Requests marked `linked` form chains as in TigerBeetle: a chain
    /// lands whole or not at all, and the request that caused a refusal answers
    /// with its reason while the rest of its chain answers `LinkedEventFailed`.
    /// Anything outside a failed chain is unaffected. Repeating a request is
    /// safe: a transfer that already went through answers `existed`.
    ///
    /// `Err` means the batch as a whole was bad or the ledger was unreachable,
    /// in which case nothing is known to have happened and repeating it is
    /// safe.
    pub async fn create(
        &self,
        program: &Program,
        currency: Currency,
        requests: &[TransferRequest],
    ) -> Result<Vec<TransferResult>, TransferError> {
        self.create_on(program, currency, DEFAULT_LEDGER, requests)
            .await
    }

    /// Like [`Self::create`], on the program's ledger of that name.
    pub async fn create_on(
        &self,
        program: &Program,
        currency: Currency,
        ledger_name: &str,
        requests: &[TransferRequest],
    ) -> Result<Vec<TransferResult>, TransferError> {
        let answers = self
            .create_detailed_on(program, currency, ledger_name, requests)
            .await?;
        Ok(answers.into_iter().map(|a| a.result).collect())
    }

    /// Like [`Self::create_on`], and for each request also answers for the
    /// cash leg Quill added on a paired ledger, so a caller can tell a
    /// transfer the ledger refused from one refused because of its leg.
    pub async fn create_detailed_on(
        &self,
        program: &Program,
        currency: Currency,
        ledger_name: &str,
        requests: &[TransferRequest],
    ) -> Result<Vec<Answer>, TransferError> {
        if requests.is_empty() {
            return Err(TransferError::Invalid("no transfers".into()));
        }
        let ledger = self
            .accounts
            .ledger_of(program, currency, ledger_name)
            .await?;
        // A post that keeps the rest reserved, and a replacement, lower to two
        // transfers, and need the pending transfer they act on to say which.
        // Each is chained inside, and a `linked` request continues the caller's
        // chain from its last transfer.
        let paired = self.accounts.is_paired(ledger).await?;
        let mut transfers = Vec::with_capacity(requests.len());
        let mut spans = Vec::with_capacity(requests.len());
        for request in requests {
            let mut lowered = match request.reads_pending() {
                None => vec![request.lower(ledger)?],
                Some(pending_id) => {
                    let pending = self.get(program, pending_id).await?.transfer;
                    match request {
                        TransferRequest::Replace { .. } => {
                            request.lower_replacing(ledger, &pending)?
                        }
                        _ => request.lower_continuing(ledger, &pending)?,
                    }
                }
            };
            let mut leg_id = None;
            if paired && let Some(leg) = self.offset_leg(program, ledger, request).await? {
                leg_id = Some(leg.id);
                lowered = with_offset(lowered, request.linked(), leg);
            }
            spans.push(Span {
                len: lowered.len(),
                leg: leg_id,
            });
            transfers.extend(lowered);
        }
        self.check_accounts(ledger, requests).await?;

        let results = self.ledger.create_transfers(&transfers).await?;
        if results.len() != transfers.len() {
            return Err(BackendError::Rejected(format!(
                "expected {} results, got {}",
                transfers.len(),
                results.len()
            ))
            .into());
        }
        Ok(answer_per_request(results, &spans))
    }

    /// The cash leg of a request on a paired ledger, if it needs one: a
    /// transfer, or the post of a pending transfer, between accounts held for
    /// someone. Pending transfers, voids and replacements move nothing, so they
    /// have none; the post that settles a hold does.
    async fn offset_leg(
        &self,
        program: &Program,
        ledger: u32,
        request: &TransferRequest,
    ) -> Result<Option<LedgerTransfer>, TransferError> {
        let (debit, credit, amount, code, user_data) = match *request {
            TransferRequest::Single {
                debit,
                credit,
                amount,
                code,
                user_data,
                balancing,
                ..
            } => {
                let data = (user_data.u128, user_data.u64, user_data.u32);
                (debit, credit, (balancing, amount.get()), code, data)
            }
            TransferRequest::Post {
                pending_id, amount, ..
            } => {
                let pending = self.get(program, pending_id).await?.transfer;
                let data = (
                    pending.user_data_128,
                    pending.user_data_64,
                    pending.user_data_32,
                );
                let amount = amount.map_or(pending.amount, |a| a.get());
                (
                    pending.debit_account_id,
                    pending.credit_account_id,
                    (None, amount),
                    pending.code,
                    data,
                )
            }
            _ => return Ok(None),
        };
        let roles = self.accounts.roles(&[debit, credit]).await?;
        let invalid =
            |why: &str| TransferError::Invalid(format!("transfer {}: {why}", request.id()));
        let (Some(&d), Some(&c)) = (roles.get(&debit), roles.get(&credit)) else {
            // Not accounts of ours; `check_accounts` says so.
            return Ok(None);
        };
        let Some((cash_debit, cash_credit)) = offset_accounts(d, c).map_err(invalid)? else {
            return Ok(None);
        };
        let (balancing, amount) = amount;
        if balancing.is_some() {
            return Err(invalid(
                "a balancing transfer between held accounts has no amount to pair on a paired ledger",
            ));
        }
        Ok(Some(LedgerTransfer {
            id: offset_id(request.id()),
            debit_account_id: cash_debit,
            credit_account_id: cash_credit,
            amount,
            user_data_128: user_data.0,
            user_data_64: user_data.1,
            user_data_32: user_data.2,
            ledger,
            code,
            ..LedgerTransfer::default()
        }))
    }

    /// Every account the requests name is on the ledger and is not a control
    /// account. Control accounts are the zero-amount counterparty of freezes;
    /// moving money through one would break that.
    ///
    /// An account's ledger and code never change, so this cannot race.
    async fn check_accounts(
        &self,
        ledger: u32,
        requests: &[TransferRequest],
    ) -> Result<(), TransferError> {
        let ids: Vec<AccountId> = requests
            .iter()
            .filter_map(TransferRequest::accounts)
            .flatten()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let found = self.ledger.lookup_accounts(&ids).await?;
        for id in ids {
            let usable = found.iter().find(|s| s.account.id == id).is_some_and(|s| {
                s.account.ledger == ledger
                    && type_for_code(s.account.code) != Some(AccountType::Control)
            });
            if !usable {
                return Err(TransferError::AccountNotFound(id));
            }
        }
        Ok(())
    }

    /// A transfer of the program, with its current state. A transfer of
    /// another program, or one the server made to freeze or close an account,
    /// is not found.
    pub async fn get(
        &self,
        program: &Program,
        id: TransferId,
    ) -> Result<LedgerTransferState, TransferError> {
        let found = self
            .ledger
            .lookup_transfer(id)
            .await?
            .filter(is_shown)
            .ok_or(TransferError::NotFound(id))?;
        match self.accounts.owner_of(found.transfer.ledger).await? {
            Some((owner, _)) if owner == program.id => Ok(found),
            _ => Err(TransferError::NotFound(id)),
        }
    }

    /// The one pending transfer that is open with this `user_data_128`.
    ///
    /// Posting part of a pending transfer with [`super::Finalize::No`]
    /// replaces it with a new one under another id, so the id that created the
    /// hold goes stale after the first partial post. The `user_data_128` does
    /// not: look it up here to get the id to post against next. What the value
    /// means is for the caller to decide.
    ///
    /// Errors if nothing is open under it, or if several are.
    pub async fn active_pending(
        &self,
        program: &Program,
        currency: Currency,
        user_data_128: u128,
    ) -> Result<LedgerTransferState, TransferError> {
        self.active_pending_on(program, currency, DEFAULT_LEDGER, user_data_128)
            .await
    }

    /// Like [`Self::active_pending`], on the program's ledger of that name.
    pub async fn active_pending_on(
        &self,
        program: &Program,
        currency: Currency,
        ledger_name: &str,
        user_data_128: u128,
    ) -> Result<LedgerTransferState, TransferError> {
        self.active_pending_on_at(program, currency, ledger_name, user_data_128, now_nanos())
            .await
    }

    /// [`Self::active_pending`] as of `now`, in nanoseconds since the UNIX
    /// epoch. A pending transfer whose timeout has run out by then is not open.
    pub async fn active_pending_at(
        &self,
        program: &Program,
        currency: Currency,
        user_data_128: u128,
        now: u64,
    ) -> Result<LedgerTransferState, TransferError> {
        self.active_pending_on_at(program, currency, DEFAULT_LEDGER, user_data_128, now)
            .await
    }

    async fn active_pending_on_at(
        &self,
        program: &Program,
        currency: Currency,
        ledger_name: &str,
        user_data_128: u128,
        now: u64,
    ) -> Result<LedgerTransferState, TransferError> {
        if user_data_128 == 0 {
            // Zero means "no filter" to the ledger, and would match everything.
            return Err(TransferError::Invalid(
                "a user_data_128 of zero would match every transfer".into(),
            ));
        }
        let mut all = Vec::new();
        let mut from = 0;
        loop {
            let page = self
                .query_on(
                    program,
                    currency,
                    ledger_name,
                    LedgerQueryFilter {
                        user_data_128,
                        user_data_64: 0,
                        user_data_32: 0,
                        ledger: 0,
                        code: 0,
                        timestamp_min: from,
                        timestamp_max: 0,
                        limit: MAX_PAGE,
                        reversed: false,
                    },
                )
                .await?;
            all.extend(page.transfers);
            match page.next {
                Some(next) => from = next,
                None => break,
            }
        }
        let mut open = active_pending(&all, now);
        match open.len() {
            0 => Err(TransferError::NoActivePending { user_data_128 }),
            1 => Ok(open.remove(0)),
            _ => Err(TransferError::SeveralActivePending {
                user_data_128,
                ids: open.iter().map(|s| s.transfer.id).collect(),
            }),
        }
    }

    /// The transfers that debit or credit one account. The filter's account is
    /// the one asked for; its limit is bounded like an account listing's.
    pub async fn account_transfers(
        &self,
        program: &Program,
        account: AccountId,
        filter: LedgerAccountFilter,
    ) -> Result<TransferPage, TransferError> {
        let filter = self.scoped(program, account, filter).await?;
        let raw = self.ledger.get_account_transfers(&filter).await?;
        Ok(page(raw, filter.limit, filter.reversed))
    }

    /// The account's balance after each of its transfers: its history, for
    /// proving a balance at a point in time.
    pub async fn account_balances(
        &self,
        program: &Program,
        account: AccountId,
        filter: LedgerAccountFilter,
    ) -> Result<Vec<LedgerBalance>, TransferError> {
        let filter = self.scoped(program, account, filter).await?;
        Ok(self.ledger.get_account_balances(&filter).await?)
    }

    /// The program's transfers of one currency on its core ledger that match
    /// the filter. The filter's ledger is replaced by the program's.
    pub async fn query(
        &self,
        program: &Program,
        currency: Currency,
        filter: LedgerQueryFilter,
    ) -> Result<TransferPage, TransferError> {
        self.query_on(program, currency, DEFAULT_LEDGER, filter)
            .await
    }

    /// Like [`Self::query`], on the program's ledger of that name.
    pub async fn query_on(
        &self,
        program: &Program,
        currency: Currency,
        ledger_name: &str,
        filter: LedgerQueryFilter,
    ) -> Result<TransferPage, TransferError> {
        let ledger = self
            .accounts
            .ledger_of(program, currency, ledger_name)
            .await?;
        let filter = LedgerQueryFilter {
            ledger,
            limit: bounded(filter.limit),
            ..filter
        };
        let raw = self.ledger.query_transfers(&filter).await?;
        Ok(page(raw, filter.limit, filter.reversed))
    }

    /// The filter with the account fixed and the limit bounded, once the
    /// account is known to be the program's.
    async fn scoped(
        &self,
        program: &Program,
        id: AccountId,
        filter: LedgerAccountFilter,
    ) -> Result<LedgerAccountFilter, TransferError> {
        let state: LedgerAccountState = self
            .ledger
            .lookup_account(id)
            .await?
            .ok_or(TransferError::AccountNotFound(id))?;
        let ours = matches!(
            self.accounts.owner_of(state.account.ledger).await?,
            Some((owner, _)) if owner == program.id
        );
        if !ours || type_for_code(state.account.code) == Some(AccountType::Control) {
            return Err(TransferError::AccountNotFound(id));
        }
        Ok(LedgerAccountFilter {
            account_id: id,
            limit: bounded(filter.limit),
            ..filter
        })
    }
}

/// How many of the submitted transfers one request made, and the id of the
/// cash leg Quill added as the last of them, if it did.
struct Span {
    len: usize,
    leg: Option<TransferId>,
}

/// What the ledger answered for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// The request's own result. A request that lowered to a post and a new
    /// pending transfer answers with the post's result, or with whichever of
    /// the two was refused for its own reason. A refusal of the cash leg Quill
    /// added is this request's refusal too: the leg is chained to it.
    pub result: TransferResult,
    /// The cash leg Quill added after the request on a paired ledger, if it
    /// needed one: its id and what the ledger answered for it.
    pub offset: Option<(TransferId, TransferResult)>,
}

/// One answer per request.
fn answer_per_request(results: Vec<TransferResult>, spans: &[Span]) -> Vec<Answer> {
    let mut results = results.into_iter();
    spans
        .iter()
        .map(|span| {
            let group: Vec<TransferResult> = results.by_ref().take(span.len).collect();
            let cause = group
                .iter()
                .find(|r| matches!(r, Err(e) if *e != TransferRejection::LinkedEventFailed))
                .or_else(|| group.iter().find(|r| r.is_err()));
            let offset = span
                .leg
                .zip(group.last())
                .map(|(id, result)| (id, result.clone()));
            Answer {
                result: cause.unwrap_or(&group[0]).clone(),
                offset,
            }
        })
        .collect()
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

fn bounded(limit: u32) -> u32 {
    if limit == 0 {
        DEFAULT_PAGE
    } else {
        limit.min(MAX_PAGE)
    }
}

/// The transfers the server makes to freeze and close accounts are not the
/// caller's business: their counterparty is a control account.
fn is_shown(t: &LedgerTransferState) -> bool {
    ![CODE_FREEZE, CODE_CLOSE].contains(&t.transfer.code)
}

fn page(raw: Vec<LedgerTransferState>, limit: u32, reversed: bool) -> TransferPage {
    // A full page may be followed by another. The cursor comes from what the
    // ledger returned, not from what is shown.
    let next = raw
        .last()
        .filter(|_| raw.len() >= limit as usize)
        .and_then(|last| {
            if reversed {
                last.timestamp.checked_sub(1).filter(|t| *t > 0)
            } else {
                last.timestamp.checked_add(1)
            }
        });
    TransferPage {
        transfers: raw.into_iter().filter(is_shown).collect(),
        next,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::LedgerTransfer;

    fn state(timestamp: u64, code: u16) -> LedgerTransferState {
        LedgerTransferState {
            transfer: LedgerTransfer {
                code,
                ..LedgerTransfer::default()
            },
            timestamp,
        }
    }

    #[test]
    fn a_full_page_points_at_the_next_and_a_short_one_does_not() {
        let raw = vec![state(10, 1), state(11, 1)];
        assert_eq!(page(raw.clone(), 2, false).next, Some(12));
        assert_eq!(page(raw.clone(), 2, true).next, Some(10));
        assert_eq!(page(raw, 3, false).next, None);
        assert_eq!(page(vec![state(1, 1)], 1, true).next, None);
    }

    #[test]
    fn the_servers_own_transfers_are_hidden_but_still_count_for_the_cursor() {
        let raw = vec![state(10, 1), state(11, CODE_FREEZE), state(12, CODE_CLOSE)];
        let shown = page(raw, 3, false);
        assert_eq!(shown.transfers.len(), 1);
        assert_eq!(shown.next, Some(13));
    }

    #[test]
    fn limits_default_and_clamp() {
        assert_eq!(bounded(0), DEFAULT_PAGE);
        assert_eq!(bounded(5), 5);
        assert_eq!(bounded(u32::MAX), MAX_PAGE);
    }
}
