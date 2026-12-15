//! Quill ledger server.

pub mod accounts;
pub mod config;
pub mod db;
pub mod error;
pub mod extract;
pub mod http;
pub mod ledger;
pub mod programs;
pub mod state;
pub mod tigerbeetle;
pub mod transfers;
pub mod util;

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use tokio::{net::TcpListener, signal};

use crate::{
    accounts::{AccountService, SyncReport},
    config::Config,
    ledger::LedgerBackend,
    state::AppState,
    tigerbeetle::TigerBeetleLedger,
};

/// Connects to the stores and serves until SIGINT or SIGTERM.
pub async fn run(config: Config) -> anyhow::Result<()> {
    let ledger: Arc<dyn LedgerBackend> = Arc::new(
        TigerBeetleLedger::connect(
            config.tigerbeetle_cluster_id,
            &config.tigerbeetle_addresses,
            config.tigerbeetle_timeout(),
        )
        .context("connecting to tigerbeetle")?,
    );
    let db = db::connect(&config).await?;
    let state = AppState::new(db, ledger);
    let accounts = state.accounts.clone();

    // A cluster that is down at startup fails loudly here rather than at the
    // first request that needs it.
    state.ledger.ping().await.context("reaching tigerbeetle")?;
    // Warm the ledger cache. A program added later is found on a miss, so
    // nothing here needs a restart.
    let ledgers = state
        .accounts
        .load_ledgers()
        .await
        .context("loading ledgers")?;
    tracing::info!(ledgers, "ledger cache loaded");
    // Read and checked in full before anything is written; any error fails
    // startup rather than serving a half-onboarded program.
    if let Some(dir) = &config.programs_dir {
        let files = programs::onboarding::load_dir(dir)?;
        programs::onboarding::apply(&state.programs, &accounts, &files)
            .await
            .context("onboarding programs")?;
    }
    let sweeper = config
        .sweep_interval()
        .map(|every| tokio::spawn(sweep(accounts, every)));

    let listener = TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("binding {}", config.listen_addr))?;
    tracing::info!(addr = %config.listen_addr, "quill-server listening");

    axum::serve(listener, http::router(state, config.request_timeout()))
        .with_graceful_shutdown(async {
            if let Err(e) = shutdown_signal().await {
                // Without signal handlers we cannot shut down gracefully; keep serving.
                tracing::error!(error = %e, "installing signal handlers failed");
                std::future::pending::<()>().await;
            }
            tracing::info!("shutdown signal received");
        })
        .await
        .context("serving")?;

    if let Some(sweeper) = sweeper {
        sweeper.abort();
    }
    tracing::info!("shutdown complete");
    Ok(())
}

/// Periodically finishes work a crash or an outage left half done.
async fn sweep(accounts: AccountService, every: Duration) {
    let mut ticker = tokio::time::interval(every);
    loop {
        ticker.tick().await;
        match accounts.sync_unconfirmed(every).await {
            Ok(report) if report == SyncReport::default() => {}
            Ok(report) => tracing::info!(?report, "sweep finished work"),
            Err(e) => tracing::warn!(error = %e, "sweep failed"),
        }
    }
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
