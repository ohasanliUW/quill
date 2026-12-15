//! The pages. Each handler reads, renders and answers with a [`Page`] or a
//! fragment of one; none writes.

pub mod accounts;
pub mod overview;
pub mod reconciliation;
pub mod transfers;

use std::str::FromStr;

use axum::{
    Router,
    extract::{Path, State},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use maud::html;
use quill_server::programs::Program;
use serde::de::DeserializeOwned;

use crate::{
    Admin,
    error::AdminError,
    ui::{
        Nav, Page,
        components::{empty_state, page_header},
    },
};

pub fn routes() -> Router<Admin> {
    Router::new()
        .route("/p/{program}", get(overview::overview))
        .route("/p/{program}/accounts", get(to_balances))
        .route("/p/{program}/accounts/balances", get(accounts::balances))
        .route("/p/{program}/accounts/internal", get(accounts::internal))
        .route("/p/{program}/accounts/claims", get(accounts::claims))
        .route("/p/{program}/accounts/changes", get(accounts::changes))
        .route("/p/{program}/accounts/{id}", get(accounts::detail))
        .route("/p/{program}/transfers", get(to_transfers))
        .route("/p/{program}/transfers/all", get(transfers::all))
        .route("/p/{program}/transfers/pending", get(transfers::pending))
        .route("/p/{program}/transfers/system", get(transfers::system))
        .route("/p/{program}/transfers/find", get(transfers::find))
        .route("/p/{program}/transfers/{id}", get(transfers::detail))
        .route("/p/{program}/reconciliation", get(reconciliation::page))
}

async fn to_balances(Path(program): Path<String>) -> Redirect {
    Redirect::to(&Nav::Balances.href(&program))
}

async fn to_transfers(Path(program): Path<String>) -> Redirect {
    Redirect::to(&Nav::Transfers.href(&program))
}

/// `/`: the first program's overview, or a page saying there is none.
pub async fn home(State(admin): State<Admin>) -> Result<Response, AdminError> {
    let programs = admin.app.programs.list().await?;
    Ok(match programs.first() {
        Some(first) => Redirect::to(&Nav::Overview.href(first.id.as_str())).into_response(),
        None => Page::new(
            "Welcome",
            Nav::None,
            html! {
                (page_header("Welcome to Quill Admin", ""))
                (empty_state(
                    "No programs yet",
                    "Programs are onboarded from YAML when quill-server starts \
                     (QUILL_PROGRAMS_DIR). Once one exists it appears here.",
                ))
            },
        )
        .into_response(),
    })
}

/// The program the address names, or a 404.
pub async fn load_program(admin: &Admin, name: &str) -> Result<Program, AdminError> {
    let missing = || AdminError::not_found(format!("There is no program {name}."));
    let id = name.parse().map_err(|_| missing())?;
    match admin.app.programs.get(&id).await {
        Err(quill_server::programs::ProgramError::NotFound(_)) => Err(missing()),
        other => Ok(other?),
    }
}

/// A form field as the filter it stands for: blank means unset.
pub fn text(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

/// A filter value that parses as `T`, or a 400 naming the field.
pub fn parse<T: FromStr>(field: &str, value: &Option<String>) -> Result<Option<T>, AdminError> {
    text(value)
        .map(|v| {
            v.parse()
                .map_err(|_| AdminError::bad_request(format!("{v:?} is not a valid {field}.")))
        })
        .transpose()
}

/// Like [`parse`], for the `snake_case` names the SDK's enums use.
pub fn parse_slug<T: DeserializeOwned>(
    field: &str,
    value: &Option<String>,
) -> Result<Option<T>, AdminError> {
    text(value)
        .map(|v| {
            serde_json::from_value(serde_json::Value::String(v.to_owned()))
                .map_err(|_| AdminError::bad_request(format!("{v:?} is not a valid {field}.")))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use quill_sdk::{AccountStatus, Currency};

    use super::*;

    #[test]
    fn blank_filters_are_unset() {
        assert_eq!(text(&None), None);
        assert_eq!(text(&Some("  ".into())), None);
        assert_eq!(text(&Some(" x ".into())), Some("x"));
    }

    #[test]
    fn filters_parse_or_name_the_field() {
        assert_eq!(
            parse::<Currency>("currency", &Some("USD".into())).unwrap(),
            Some(Currency::Usd)
        );
        assert_eq!(
            parse::<Currency>("currency", &Some(String::new())).unwrap(),
            None
        );
        let err = parse::<Currency>("currency", &Some("usd".into())).unwrap_err();
        assert!(matches!(err, AdminError::BadRequest(m) if m.contains("currency")));
    }

    #[test]
    fn enums_parse_from_their_slugs() {
        assert_eq!(
            parse_slug::<AccountStatus>("status", &Some("frozen".into())).unwrap(),
            Some(AccountStatus::Frozen)
        );
        assert!(parse_slug::<AccountStatus>("status", &Some("Frozen".into())).is_err());
    }
}
