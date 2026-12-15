use std::time::Duration;

use anyhow::Context;
use secrecy::ExposeSecret;
use sqlx::{Executor, PgPool, postgres::PgPoolOptions};

use crate::config::Config;

/// Connects to Postgres for reading only.
///
/// Every session is read-only and has a statement timeout, so that no bug in
/// the admin server can write to the ledger's metadata, and no slow query can
/// hold the database against the hot path. Migrations belong to `quill-server`.
pub async fn connect(config: &Config) -> anyhow::Result<PgPool> {
    read_only_pool(
        config.database_url.expose_secret(),
        config.db_max_connections,
        config.statement_timeout(),
    )
    .await
}

pub async fn read_only_pool(
    url: &str,
    max_connections: u32,
    statement_timeout: Duration,
) -> anyhow::Result<PgPool> {
    let setup = format!(
        "SET default_transaction_read_only = on; SET statement_timeout = {}",
        statement_timeout.as_millis()
    );
    PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(move |conn, _| {
            let setup = setup.clone();
            Box::pin(async move {
                conn.execute(setup.as_str()).await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .context("connecting to postgres")
}
