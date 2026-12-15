use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use maud::html;
use quill_server::{
    accounts::AccountError, ledger::BackendError, programs::ProgramError, transfers::TransferError,
};

use crate::ui::{
    Nav, Page,
    components::{Tone, notice, page_header},
};

/// Why a page could not be shown. Each becomes a page of its own, so that an
/// operator always sees what happened, in place.
#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    #[error("{0}")]
    NotFound(String),
    /// The request itself was wrong: a filter that does not parse.
    #[error("{0}")]
    BadRequest(String),
    /// A store could not be reached. Trying again later may work.
    #[error("{0}")]
    Unavailable(String),
    /// Anything else. The cause is logged, not shown.
    #[error("internal error")]
    Internal,
}

impl AdminError {
    pub fn not_found(what: impl Into<String>) -> Self {
        Self::NotFound(what.into())
    }

    pub fn bad_request(why: impl Into<String>) -> Self {
        Self::BadRequest(why.into())
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn heading(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "Not found",
            Self::BadRequest(_) => "That did not make sense",
            Self::Unavailable(_) => "A store is not reachable",
            Self::Internal => "Something went wrong",
        }
    }
}

fn internal(source: &dyn std::fmt::Display) -> AdminError {
    tracing::error!(error = %source, "request failed");
    AdminError::Internal
}

impl From<sqlx::Error> for AdminError {
    fn from(e: sqlx::Error) -> Self {
        internal(&e)
    }
}

impl From<BackendError> for AdminError {
    fn from(e: BackendError) -> Self {
        match e {
            BackendError::Unavailable(why) => Self::Unavailable(format!("The ledger: {why}")),
            other => internal(&other),
        }
    }
}

impl From<ProgramError> for AdminError {
    fn from(e: ProgramError) -> Self {
        match e {
            ProgramError::NotFound(id) => Self::not_found(format!("There is no program {id}.")),
            other => internal(&other),
        }
    }
}

impl From<AccountError> for AdminError {
    fn from(e: AccountError) -> Self {
        match e {
            AccountError::NotFound(id) => Self::not_found(format!("There is no account {id}.")),
            AccountError::Invalid(why) => Self::BadRequest(why),
            AccountError::Ledger(e) => e.into(),
            other => internal(&other),
        }
    }
}

impl From<TransferError> for AdminError {
    fn from(e: TransferError) -> Self {
        match e {
            TransferError::NotFound(id) => Self::not_found(format!("There is no transfer {id}.")),
            TransferError::AccountNotFound(id) => {
                Self::not_found(format!("There is no account {id}."))
            }
            TransferError::Invalid(why) => Self::BadRequest(why),
            TransferError::Ledger(e) => e.into(),
            TransferError::Accounts(e) => e.into(),
            other => internal(&other),
        }
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let tone = match self {
            Self::Unavailable(_) => Tone::Warn,
            _ => Tone::Bad,
        };
        let status = self.status();
        let heading = self.heading();
        let body = html! {
            (page_header(heading, &format!("HTTP {}", status.as_u16())))
            (notice(tone, &self.to_string()))
        };
        Page::new(heading, Nav::None, body)
            .with_status(status)
            .into_response()
    }
}
