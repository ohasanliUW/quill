use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use quill_sdk::{ErrorBody, ErrorCode, ErrorDetail, UserData128};

use crate::{
    accounts::AccountError, ledger::BackendError, programs::ProgramError, transfers::TransferError,
};

/// The error type for HTTP handlers. Handlers return `Result<_, ApiError>`
/// and use `?`; this is the one place that maps errors to responses.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0} not found")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("service unavailable")]
    Unavailable(#[source] anyhow::Error),
    #[error("internal error")]
    Internal(#[source] anyhow::Error),
}

impl From<BackendError> for ApiError {
    fn from(e: BackendError) -> Self {
        match e {
            BackendError::Unavailable(_) => Self::Unavailable(e.into()),
            BackendError::Conflict(reason) => Self::Conflict(reason),
            BackendError::Rejected(_) => Self::Internal(e.into()),
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.into())
    }
}

impl From<AccountError> for ApiError {
    fn from(e: AccountError) -> Self {
        match e {
            AccountError::Invalid(m) => Self::BadRequest(m),
            AccountError::NotFound(id) => Self::NotFound(format!("account {id}")),
            AccountError::InvalidState(m) => Self::Conflict(m),
            AccountError::Conflict(c) => Self::Conflict(format!("already exists: {c}")),
            AccountError::ChangeInFlight(_) => Self::Conflict(e.to_string()),
            AccountError::MissingControl(..) | AccountError::Inconsistent(_) => {
                Self::Internal(e.into())
            }
            AccountError::Ledger(inner) => inner.into(),
            AccountError::Database(inner) => Self::Internal(inner.into()),
        }
    }
}

impl From<TransferError> for ApiError {
    fn from(e: TransferError) -> Self {
        match e {
            TransferError::Invalid(m) => Self::BadRequest(m),
            TransferError::AccountNotFound(id) => Self::NotFound(format!("account {id}")),
            TransferError::NotFound(id) => Self::NotFound(format!("transfer {id}")),
            TransferError::NoActivePending { user_data_128 } => Self::NotFound(format!(
                "pending transfer with user_data_128 {}",
                UserData128::new(user_data_128)
            )),
            TransferError::SeveralActivePending { user_data_128, ids } => Self::Conflict(format!(
                "{} pending transfers with user_data_128 {}: {}",
                ids.len(),
                UserData128::new(user_data_128),
                ids.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            TransferError::Ledger(inner) => inner.into(),
            TransferError::Accounts(inner) => inner.into(),
        }
    }
}

impl From<ProgramError> for ApiError {
    fn from(e: ProgramError) -> Self {
        match e {
            ProgramError::NotFound(_) => Self::NotFound(e.to_string()),
            ProgramError::Conflict(m) => Self::Conflict(m),
            ProgramError::Database(inner) => Self::Internal(inner.into()),
        }
    }
}

impl ApiError {
    fn parts(&self) -> (StatusCode, ErrorCode) {
        match self {
            Self::BadRequest(_) => (StatusCode::BAD_REQUEST, ErrorCode::BadRequest),
            Self::NotFound(_) => (StatusCode::NOT_FOUND, ErrorCode::NotFound),
            Self::Conflict(_) => (StatusCode::CONFLICT, ErrorCode::Conflict),
            Self::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, ErrorCode::Unavailable),
            Self::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = self.parts();
        // The cause of a server-side failure is logged, never sent to the caller.
        if let Self::Unavailable(source) | Self::Internal(source) = &self {
            tracing::error!(error = ?source, ?code, "request failed");
        }
        let body = ErrorBody {
            error: ErrorDetail {
                code,
                message: self.to_string(),
            },
        };
        (status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_status_and_hides_internal_cause() {
        let res = ApiError::Internal(anyhow::anyhow!("db password is hunter2")).into_response();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            ApiError::NotFound("account x".into())
                .into_response()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ApiError::Internal(anyhow::anyhow!("x")).to_string(),
            "internal error"
        );
    }
}
