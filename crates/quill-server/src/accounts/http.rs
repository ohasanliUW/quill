//! The accounts endpoints. The only module that knows both the wire types of
//! `quill-sdk` and the domain types of this crate.

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use quill_sdk::{
    AccountId, AccountStatus, AccountView, Balance, CloseRequest, ListAccountsQuery,
    OpenAccountRequest, Page, StatusChangeRequest, StatusChangeResponse, StatusChangeView,
};
use serde::Deserialize;

use super::{
    model::{AccountFilter, AccountRecord, NewAccount},
    service::{Opened, StatusOutcome},
};
use crate::{
    error::ApiError,
    extract::{ApiJson, ApiPath, ApiQuery},
    programs::{Program, http::ProgramScope},
    state::AppState,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/programs/{program_id}/accounts", post(open).get(list))
        .route("/programs/{program_id}/accounts/{id}", get(fetch))
        .route("/programs/{program_id}/accounts/{id}/balance", get(balance))
        .route(
            "/programs/{program_id}/accounts/{id}/status-changes",
            get(status_changes),
        )
        .route("/programs/{program_id}/accounts/{id}/freeze", post(freeze))
        .route(
            "/programs/{program_id}/accounts/{id}/unfreeze",
            post(unfreeze),
        )
        .route("/programs/{program_id}/accounts/{id}/close", post(close))
}

/// The `{id}` segment. The program segment is read by [`ProgramScope`].
#[derive(Deserialize)]
struct AccountPath {
    id: AccountId,
}

fn view(record: AccountRecord) -> Result<AccountView, ApiError> {
    let AccountRecord { account, details } = record;
    Ok(AccountView {
        id: account.id,
        program_id: account.program_id,
        account_type: account.account_type,
        kind: account.kind,
        currency: account.currency,
        status: account.status,
        created_at: account.created_at,
        activated_at: account.activated_at,
        frozen_at: account.frozen_at,
        closed_at: account.closed_at,
        details,
    })
}

/// 201 for a new account, 200 for a repeat of an earlier request, and 202 if
/// the account is still waiting on the ledger.
async fn open(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiJson(request): ApiJson<OpenAccountRequest>,
) -> Result<(StatusCode, Json<AccountView>), ApiError> {
    let spec = NewAccount::from(request);
    let (created, account) = match state.accounts.open_or_replay(&program, spec).await? {
        Opened::Created(a) => (true, a),
        Opened::Existing(a) => (false, a),
    };
    let status = match (account.status, created) {
        (AccountStatus::Pending, _) => StatusCode::ACCEPTED,
        (_, true) => StatusCode::CREATED,
        (_, false) => StatusCode::OK,
    };
    let record = state.accounts.get_record(&program, account.id).await?;
    Ok((status, Json(view(record)?)))
}

async fn fetch(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiPath(AccountPath { id }): ApiPath<AccountPath>,
) -> Result<Json<AccountView>, ApiError> {
    Ok(Json(view(state.accounts.get_record(&program, id).await?)?))
}

async fn list(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiQuery(query): ApiQuery<ListAccountsQuery>,
) -> Result<Json<Page<AccountView>>, ApiError> {
    let filter = AccountFilter {
        external_ref: query.external_ref,
        account_number: query.account_number,
        account_type: query.account_type,
        currency: query.currency,
        status: query.status,
        custodial_account_id: query.custodial_account_id,
        internal_only: false,
        after: query.after,
    };
    let (records, next_cursor) = state.accounts.list(&program, &filter, query.limit).await?;
    Ok(Json(Page {
        data: records.into_iter().map(view).collect::<Result<_, _>>()?,
        next_cursor,
    }))
}

async fn balance(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiPath(AccountPath { id }): ApiPath<AccountPath>,
) -> Result<Json<Balance>, ApiError> {
    Ok(Json(state.accounts.balance(&program, id).await?))
}

async fn status_changes(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiPath(AccountPath { id }): ApiPath<AccountPath>,
) -> Result<Json<Vec<StatusChangeView>>, ApiError> {
    let changes = state.accounts.status_changes(&program, id).await?;
    Ok(Json(
        changes
            .into_iter()
            .map(|c| StatusChangeView {
                from_status: c.from_status,
                to_status: c.to_status,
                reason: c.reason,
                requested_at: c.requested_at,
                synced_at: c.tb_synced_at,
            })
            .collect(),
    ))
}

async fn freeze(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiPath(AccountPath { id }): ApiPath<AccountPath>,
    ApiJson(body): ApiJson<StatusChangeRequest>,
) -> Result<(StatusCode, Json<StatusChangeResponse>), ApiError> {
    let outcome = state.accounts.freeze(&program, id, &body.reason).await?;
    changed(&state, &program, outcome).await
}

async fn unfreeze(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiPath(AccountPath { id }): ApiPath<AccountPath>,
    ApiJson(body): ApiJson<StatusChangeRequest>,
) -> Result<(StatusCode, Json<StatusChangeResponse>), ApiError> {
    let outcome = state.accounts.unfreeze(&program, id, &body.reason).await?;
    changed(&state, &program, outcome).await
}

async fn close(
    State(state): State<AppState>,
    ProgramScope(program): ProgramScope,
    ApiPath(AccountPath { id }): ApiPath<AccountPath>,
    ApiJson(body): ApiJson<CloseRequest>,
) -> Result<(StatusCode, Json<StatusChangeResponse>), ApiError> {
    let outcome = state
        .accounts
        .close(&program, id, body.sweep_to, &body.reason)
        .await?;
    changed(&state, &program, outcome).await
}

/// 200 once the ledger enforces the change, 202 while it is only recorded.
async fn changed(
    state: &AppState,
    program: &Program,
    outcome: StatusOutcome,
) -> Result<(StatusCode, Json<StatusChangeResponse>), ApiError> {
    let record = state
        .accounts
        .get_record(program, outcome.account.id)
        .await?;
    let status = if outcome.enforced {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((
        status,
        Json(StatusChangeResponse {
            account: view(record)?,
            enforced: outcome.enforced,
        }),
    ))
}
