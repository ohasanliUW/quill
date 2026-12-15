//! The transfers endpoints. With the accounts module, the only place that
//! knows both the wire types of `quill-sdk` and the domain types of this crate.

use axum::{Json, Router, extract::State, routing::get};
use chrono::DateTime;
use quill_sdk::{
    AccountBalancesQuery, AccountId, AccountTransfersQuery, ActivePendingQuery, Amount,
    BalancePoint, BalancingSide, CreateTransfersRequest, CreateTransfersResponse, LedgerTimestamp,
    ListTransfersQuery, OffsetOutcome, OutcomeStatus, Page, Rejection, RejectionCode,
    TransferFlagsView, TransferId, TransferOutcome, TransferSide, TransferSpec, TransferView,
    UserData64, UserData128,
};
use serde::Deserialize;

use super::{
    model::{Finalize, TransferRequest, UserData},
    service::Answer,
};
use crate::{
    accounts::service::{DEFAULT_PAGE, MAX_PAGE},
    error::ApiError,
    extract::{ApiJson, ApiPath, ApiQuery},
    ledger::{
        LedgerAccountFilter, LedgerBalance, LedgerQueryFilter, LedgerTransferState, Side,
        TransferFlags, TransferRejection, TransferResult,
    },
    programs::http::ProgramScope,
    state::AppState,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/programs/{program_id}/transfers", get(list).post(create))
        // A static segment wins over `{id}`.
        .route(
            "/programs/{program_id}/transfers/active-pending",
            get(active_pending),
        )
        .route("/programs/{program_id}/transfers/{id}", get(fetch))
        .route(
            "/programs/{program_id}/accounts/{id}/transfers",
            get(account_transfers),
        )
        .route(
            "/programs/{program_id}/accounts/{id}/balances",
            get(account_balances),
        )
}

#[derive(Deserialize)]
struct TransferPath {
    id: TransferId,
}

#[derive(Deserialize)]
struct AccountPath {
    id: AccountId,
}

/// Always 200 once the request reached the ledger: a transfer the ledger
/// refused is an answer in `results`, not a failed request. A request that was
/// bad as a whole, or an account or pending transfer it names that does not
/// exist, is a 4xx and writes nothing.
async fn create(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiJson(body): ApiJson<CreateTransfersRequest>,
) -> Result<Json<CreateTransfersResponse>, ApiError> {
    let requests = body
        .transfers
        .into_iter()
        .map(request)
        .collect::<Result<Vec<_>, _>>()?;
    let answers = state
        .transfers
        .create_detailed_on(&program, body.currency, &body.ledger, &requests)
        .await?;
    Ok(Json(CreateTransfersResponse {
        results: requests
            .iter()
            .zip(answers)
            .map(|(r, answer)| outcome(r.id(), answer))
            .collect(),
    }))
}

async fn fetch(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiPath(TransferPath { id }): ApiPath<TransferPath>,
) -> Result<Json<TransferView>, ApiError> {
    Ok(Json(view(state.transfers.get(&program, id).await?)))
}

async fn active_pending(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiQuery(query): ApiQuery<ActivePendingQuery>,
) -> Result<Json<TransferView>, ApiError> {
    let open = state
        .transfers
        .active_pending_on(
            &program,
            query.currency,
            &query.ledger,
            query.user_data_128.get(),
        )
        .await?;
    Ok(Json(view(open)))
}

async fn list(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiQuery(query): ApiQuery<ListTransfersQuery>,
) -> Result<Json<Page<TransferView, LedgerTimestamp>>, ApiError> {
    let reversed = query.reversed.unwrap_or(false);
    let (timestamp_min, timestamp_max) = window(query.after, reversed);
    let filter = LedgerQueryFilter {
        user_data_128: query.user_data_128.map_or(0, UserData128::get),
        user_data_64: query.user_data_64.map_or(0, UserData64::get),
        user_data_32: query.user_data_32.unwrap_or(0),
        ledger: 0,
        code: query.code.unwrap_or(0),
        timestamp_min,
        timestamp_max,
        limit: query.limit.unwrap_or(0),
        reversed,
    };
    let page = state
        .transfers
        .query_on(&program, query.currency, &query.ledger, filter)
        .await?;
    Ok(Json(Page {
        data: page.transfers.into_iter().map(view).collect(),
        next_cursor: page.next.map(LedgerTimestamp::new),
    }))
}

async fn account_transfers(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiPath(AccountPath { id }): ApiPath<AccountPath>,
    ApiQuery(query): ApiQuery<AccountTransfersQuery>,
) -> Result<Json<Page<TransferView, LedgerTimestamp>>, ApiError> {
    let reversed = query.reversed.unwrap_or(false);
    let (timestamp_min, timestamp_max) = window(query.after, reversed);
    let filter = LedgerAccountFilter {
        account_id: id,
        user_data_128: query.user_data_128.map_or(0, UserData128::get),
        user_data_64: query.user_data_64.map_or(0, UserData64::get),
        user_data_32: query.user_data_32.unwrap_or(0),
        code: query.code.unwrap_or(0),
        timestamp_min,
        timestamp_max,
        limit: query.limit.unwrap_or(0),
        debits: query.side != Some(TransferSide::Credits),
        credits: query.side != Some(TransferSide::Debits),
        reversed,
    };
    let page = state
        .transfers
        .account_transfers(&program, id, filter)
        .await?;
    Ok(Json(Page {
        data: page.transfers.into_iter().map(view).collect(),
        next_cursor: page.next.map(LedgerTimestamp::new),
    }))
}

/// The account's balances after each of its transfers. Only an account kept
/// with history has them.
async fn account_balances(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiPath(AccountPath { id }): ApiPath<AccountPath>,
    ApiQuery(query): ApiQuery<AccountBalancesQuery>,
) -> Result<Json<Page<BalancePoint, LedgerTimestamp>>, ApiError> {
    let reversed = query.reversed.unwrap_or(false);
    let (timestamp_min, timestamp_max) = window(query.after, reversed);
    let limit = match query.limit.unwrap_or(0) {
        0 => DEFAULT_PAGE,
        n => n.min(MAX_PAGE),
    };
    let mut filter = LedgerAccountFilter::all(id, limit);
    filter.timestamp_min = timestamp_min;
    filter.timestamp_max = timestamp_max;
    filter.reversed = reversed;
    let points = state
        .transfers
        .account_balances(&program, id, filter)
        .await?;
    let next_cursor = points
        .last()
        .filter(|_| points.len() >= limit as usize)
        .and_then(|last| {
            if reversed {
                last.timestamp.checked_sub(1).filter(|t| *t > 0)
            } else {
                last.timestamp.checked_add(1)
            }
        })
        .map(LedgerTimestamp::new);
    Ok(Json(Page {
        data: points.into_iter().map(balance_point).collect(),
        next_cursor,
    }))
}

/// The timestamp bounds of a page that starts at the cursor.
fn window(after: Option<LedgerTimestamp>, reversed: bool) -> (u64, u64) {
    match (after.map(LedgerTimestamp::get), reversed) {
        (None, _) => (0, 0),
        (Some(t), false) => (t, 0),
        (Some(t), true) => (0, t),
    }
}

fn request(spec: TransferSpec) -> Result<TransferRequest, ApiError> {
    let side = |s: BalancingSide| match s {
        BalancingSide::Debit => Side::Debit,
        BalancingSide::Credit => Side::Credit,
    };
    let data = |u128: UserData128, u64: UserData64, u32: u32| UserData {
        u128: u128.get(),
        u64: u64.get(),
        u32,
    };
    Ok(match spec {
        TransferSpec::Single {
            id,
            linked,
            debit,
            credit,
            amount,
            code,
            user_data_128,
            user_data_64,
            user_data_32,
            balancing,
        } => TransferRequest::Single {
            id,
            linked,
            debit,
            credit,
            amount,
            code,
            user_data: data(user_data_128, user_data_64, user_data_32),
            balancing: balancing.map(side),
        },
        TransferSpec::Pending {
            id,
            linked,
            debit,
            credit,
            amount,
            code,
            user_data_128,
            user_data_64,
            user_data_32,
            timeout_secs,
            balancing,
        } => TransferRequest::Pending {
            id,
            linked,
            debit,
            credit,
            amount,
            code,
            user_data: data(user_data_128, user_data_64, user_data_32),
            timeout_secs,
            balancing: balancing.map(side),
        },
        TransferSpec::Post {
            id,
            linked,
            pending_id,
            amount,
            user_data_128,
            user_data_64,
            user_data_32,
            finalize,
            next_id,
            timeout_secs,
        } => {
            let finalize = match (finalize, next_id, timeout_secs) {
                (true, None, None) => Finalize::Yes,
                (false, Some(next_id), Some(timeout_secs)) => Finalize::No {
                    next_id,
                    timeout_secs,
                },
                (true, ..) => {
                    return Err(ApiError::BadRequest(format!(
                        "transfer {id}: next_id and timeout_secs are for a post with finalize false"
                    )));
                }
                (false, ..) => {
                    return Err(ApiError::BadRequest(format!(
                        "transfer {id}: a post with finalize false needs next_id and timeout_secs"
                    )));
                }
            };
            TransferRequest::Post {
                id,
                linked,
                pending_id,
                amount,
                user_data: data(user_data_128, user_data_64, user_data_32),
                finalize,
            }
        }
        TransferSpec::Replace {
            id,
            linked,
            pending_id,
            next_id,
            amount,
            timeout_secs,
        } => TransferRequest::Replace {
            id,
            linked,
            pending_id,
            next_id,
            amount,
            timeout_secs,
        },
        TransferSpec::Void {
            id,
            linked,
            pending_id,
            user_data_128,
            user_data_64,
            user_data_32,
        } => TransferRequest::Void {
            id,
            linked,
            pending_id,
            user_data: data(user_data_128, user_data_64, user_data_32),
        },
    })
}

fn outcome(id: TransferId, answer: Answer) -> TransferOutcome {
    let Answer { result, offset } = answer;
    let (status, timestamp, rejection) = outcome_parts(result);
    TransferOutcome {
        id,
        status,
        timestamp,
        rejection,
        offset: offset.map(|(id, result)| {
            let (status, timestamp, rejection) = outcome_parts(result);
            OffsetOutcome {
                id,
                status,
                timestamp,
                rejection,
            }
        }),
    }
}

fn outcome_parts(
    answer: TransferResult,
) -> (OutcomeStatus, Option<LedgerTimestamp>, Option<Rejection>) {
    match answer {
        Ok(created) => (
            if created.existed {
                OutcomeStatus::Existed
            } else {
                OutcomeStatus::Created
            },
            Some(LedgerTimestamp::new(created.timestamp)),
            None,
        ),
        Err(rejection) => (
            OutcomeStatus::Rejected,
            None,
            Some(Rejection {
                code: code(&rejection),
                message: rejection.to_string(),
            }),
        ),
    }
}

fn code(rejection: &TransferRejection) -> RejectionCode {
    use RejectionCode as C;
    use TransferRejection as R;
    match rejection {
        R::Conflict(_) => C::Conflict,
        R::LinkedEventFailed => C::LinkedEventFailed,
        R::LinkedEventChainOpen => C::LinkedEventChainOpen,
        R::ExceedsCredits => C::ExceedsCredits,
        R::ExceedsDebits => C::ExceedsDebits,
        R::AccountNotFound(_) => C::AccountNotFound,
        R::AccountClosed(_) => C::AccountClosed,
        R::LedgerMismatch => C::LedgerMismatch,
        R::PendingNotFound => C::PendingNotFound,
        R::PendingNotPending => C::PendingNotPending,
        R::PendingAlreadyPosted => C::PendingAlreadyPosted,
        R::PendingAlreadyVoided => C::PendingAlreadyVoided,
        R::PendingExpired => C::PendingExpired,
        R::PendingMismatch(_) => C::PendingMismatch,
        R::Overflow(_) => C::Overflow,
        R::Invalid(_) => C::Invalid,
    }
}

fn view(state: LedgerTransferState) -> TransferView {
    let LedgerTransferState {
        transfer: t,
        timestamp,
    } = state;
    let has = |flag: TransferFlags| t.flags.contains(flag);
    TransferView {
        id: t.id,
        debit_account_id: t.debit_account_id,
        credit_account_id: t.credit_account_id,
        amount: Amount::new(t.amount),
        pending_id: t.pending_id,
        user_data_128: UserData128::new(t.user_data_128),
        user_data_64: UserData64::new(t.user_data_64),
        user_data_32: t.user_data_32,
        timeout_secs: t.timeout,
        code: t.code,
        flags: TransferFlagsView {
            linked: has(TransferFlags::LINKED),
            pending: has(TransferFlags::PENDING),
            post_pending: has(TransferFlags::POST_PENDING_TRANSFER),
            void_pending: has(TransferFlags::VOID_PENDING_TRANSFER),
            balancing_debit: has(TransferFlags::BALANCING_DEBIT),
            balancing_credit: has(TransferFlags::BALANCING_CREDIT),
            closing_debit: has(TransferFlags::CLOSING_DEBIT),
            closing_credit: has(TransferFlags::CLOSING_CREDIT),
        },
        timestamp: LedgerTimestamp::new(timestamp),
        created_at: DateTime::from_timestamp_nanos(i64::try_from(timestamp).unwrap_or(i64::MAX)),
    }
}

fn balance_point(b: LedgerBalance) -> BalancePoint {
    BalancePoint {
        timestamp: LedgerTimestamp::new(b.timestamp),
        debits_pending: Amount::new(b.debits_pending),
        debits_posted: Amount::new(b.debits_posted),
        credits_pending: Amount::new(b.credits_pending),
        credits_posted: Amount::new(b.credits_posted),
    }
}
