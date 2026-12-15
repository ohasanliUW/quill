//! Quill management server.
//!
//! A second process beside `quill-server`, for the things an operator does that
//! the hot path should not carry: looking at accounts and transfers, and later
//! managing them. It reads through the same services as the main server, from its
//! own small read-only Postgres pool and its own TigerBeetle client, and writes
//! nothing. Pages are HTML rendered here and driven by HTMX; the management
//! APIs, when there are any, belong under `/api`.

pub mod assets;
pub mod config;
pub mod db;
pub mod error;
pub mod hx;
pub mod pages;
pub mod positions;
pub mod queries;
pub mod shell;
pub mod ui;

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, HeaderName, StatusCode},
    middleware,
    routing::get,
};
use serde::Serialize;
use tokio::{net::TcpListener, signal};
use tower_http::{timeout::TimeoutLayer, trace::TraceLayer};

use quill_server::{state::AppState, tigerbeetle::TigerBeetleLedger};

use crate::{config::Config, ui::layout::Operator};

/// What every handler shares.
#[derive(Clone)]
pub struct Admin {
    /// The services of the main server, built on the admin's own connections.
    pub app: AppState,
    identity: Arc<Identity>,
}

/// The headers in which the authenticating proxy names the operator.
struct Identity {
    email: HeaderName,
    name: HeaderName,
}

impl Admin {
    pub fn new(app: AppState, email_header: &str, name_header: &str) -> anyhow::Result<Self> {
        Ok(Self {
            app,
            identity: Arc::new(Identity {
                email: email_header
                    .parse()
                    .with_context(|| format!("{email_header:?} is not a header name"))?,
                name: name_header
                    .parse()
                    .with_context(|| format!("{name_header:?} is not a header name"))?,
            }),
        })
    }

    /// Who is asking, as far as the proxy says. This is for display only: the
    /// server trusts the header because it is meant to be reachable only through
    /// the proxy, and decides nothing by it.
    pub fn operator(&self, headers: &HeaderMap) -> Operator {
        let text = |name: &HeaderName| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty() && v.len() <= 200)
                .map(str::to_owned)
        };
        let email = text(&self.identity.email);
        let name = text(&self.identity.name).or_else(|| {
            email
                .as_deref()
                .map(|e| e.split('@').next().unwrap_or(e).replace(['.', '_'], " "))
        });
        match name {
            Some(name) => Operator { name, email },
            None => Operator::local(),
        }
    }
}

pub fn router(admin: Admin, request_timeout: Duration) -> Router {
    Router::new()
        .route("/", get(pages::home))
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .merge(assets::routes())
        .merge(pages::routes())
        .layer(middleware::from_fn_with_state(admin.clone(), shell::shell))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(admin)
}

#[derive(Serialize)]
struct Readiness {
    postgres: bool,
    ledger: bool,
}

/// Readiness: both stores are reachable.
async fn readyz(State(admin): State<Admin>) -> (StatusCode, Json<Readiness>) {
    let (postgres, ledger) = tokio::join!(
        sqlx::query("SELECT 1").execute(&admin.app.db),
        admin.app.ledger.ping(),
    );
    let (postgres, ledger) = (postgres.is_ok(), ledger.is_ok());
    let status = if postgres && ledger {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(Readiness { postgres, ledger }))
}

/// Connects to the stores and serves until SIGINT or SIGTERM.
pub async fn run(config: Config) -> anyhow::Result<()> {
    let ledger: Arc<dyn quill_server::ledger::LedgerBackend> = Arc::new(
        TigerBeetleLedger::connect(
            config.tigerbeetle_cluster_id,
            &config.tigerbeetle_addresses,
            config.tigerbeetle_timeout(),
        )
        .context("connecting to tigerbeetle")?,
    );
    let db = db::connect(&config).await?;
    let app = AppState::new(db, ledger);
    app.ledger.ping().await.context("reaching tigerbeetle")?;
    // Warm the ledger cache; a program added later is found on a miss.
    let ledgers = app
        .accounts
        .load_ledgers()
        .await
        .context("loading ledgers")?;
    tracing::info!(ledgers, "ledger cache loaded");

    let admin = Admin::new(app, &config.user_header, &config.name_header)?;
    let listener = TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("binding {}", config.listen_addr))?;
    tracing::info!(addr = %config.listen_addr, "quill-admin listening");

    axum::serve(listener, router(admin, config.request_timeout()))
        .with_graceful_shutdown(async {
            if let Err(e) = shutdown_signal().await {
                tracing::error!(error = %e, "installing signal handlers failed");
                std::future::pending::<()>().await;
            }
            tracing::info!("shutdown signal received");
        })
        .await
        .context("serving")?;
    Ok(())
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut term = signal::unix::signal(signal::unix::SignalKind::terminate())?;
        tokio::select! {
            res = signal::ctrl_c() => res,
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    signal::ctrl_c().await
}
