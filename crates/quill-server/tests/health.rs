#![allow(clippy::unwrap_used)] // test helpers

mod common;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use common::FakeLedger;
use quill_server::{http::router, state::AppState};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

fn app(ledger_up: bool) -> Router {
    // Lazy pool pointed at a dead port: Postgres is always "down" here.
    let db = PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(200))
        .connect_lazy("postgres://localhost:1/none")
        .unwrap();
    let ledger = FakeLedger::up();
    ledger.set_down(!ledger_up);
    let ledger = Arc::new(ledger);
    router(AppState::new(db, ledger), Duration::from_secs(5))
}

async fn get(app: Router, path: &str) -> StatusCode {
    app.oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn healthz_is_ok_even_when_stores_are_down() {
    assert_eq!(get(app(false), "/healthz").await, StatusCode::OK);
}

#[tokio::test]
async fn readyz_is_unavailable_when_postgres_is_down() {
    assert_eq!(
        get(app(true), "/readyz").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn readyz_is_unavailable_when_ledger_is_down() {
    assert_eq!(
        get(app(false), "/readyz").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}
