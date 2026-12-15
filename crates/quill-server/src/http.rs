use std::time::Duration;

use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use serde::Serialize;
use tower_http::{timeout::TimeoutLayer, trace::TraceLayer};

use crate::{accounts, programs, state::AppState, transfers};

pub fn router(state: AppState, request_timeout: Duration) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .nest(
            "/v1",
            programs::http::routes()
                .merge(accounts::http::routes())
                .merge(transfers::http::routes()),
        )
        .layer(TraceLayer::new_for_http())
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .with_state(state)
}

/// Liveness: the process is up. Checks no dependencies.
async fn healthz() -> &'static str {
    "ok"
}

#[derive(Serialize)]
struct Readiness {
    postgres: bool,
    ledger: bool,
}

/// Readiness: both stores are reachable.
async fn readyz(State(state): State<AppState>) -> (StatusCode, Json<Readiness>) {
    let (postgres, ledger) = tokio::join!(
        sqlx::query("SELECT 1").execute(&state.db),
        state.ledger.ping(),
    );
    if let Err(e) = &postgres {
        tracing::warn!(error = %e, "readiness: postgres check failed");
    }
    if let Err(e) = &ledger {
        tracing::warn!(error = %e, "readiness: ledger check failed");
    }
    let (postgres, ledger) = (postgres.is_ok(), ledger.is_ok());
    let status = if postgres && ledger {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(Readiness { postgres, ledger }))
}
