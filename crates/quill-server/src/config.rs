use std::{net::SocketAddr, path::PathBuf, time::Duration};

use clap::{Parser, ValueEnum};
use secrecy::SecretString;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LogFormat {
    Pretty,
    Json,
}

/// Server configuration. Every flag can be set from the environment, which is
/// how a deployment is expected to configure it.
///
/// Secrets are wrapped so that `Debug` output (and so any log line) redacts them.
#[derive(Debug, Parser)]
#[command(name = "quill-server", version, about = "Quill ledger server")]
pub struct Config {
    /// Address the HTTP API binds to.
    #[arg(long, env = "QUILL_LISTEN_ADDR", default_value = "0.0.0.0:8080")]
    pub listen_addr: SocketAddr,

    /// Postgres connection string (metadata store). Contains credentials.
    #[arg(long, env = "DATABASE_URL", value_parser = parse_secret, hide_env_values = true)]
    pub database_url: SecretString,

    #[arg(long, env = "QUILL_DB_MAX_CONNECTIONS", default_value_t = 10)]
    pub db_max_connections: u32,

    /// Skip running embedded migrations at startup.
    #[arg(long, env = "QUILL_SKIP_MIGRATIONS", default_value_t = false)]
    pub skip_migrations: bool,

    /// TigerBeetle replica addresses, comma separated (`host:port`).
    #[arg(
        long,
        env = "TIGERBEETLE_ADDRESSES",
        value_delimiter = ',',
        default_value = "127.0.0.1:3000"
    )]
    pub tigerbeetle_addresses: Vec<String>,

    /// Cluster id the TigerBeetle cluster was formatted with.
    #[arg(long, env = "TIGERBEETLE_CLUSTER_ID", default_value_t = 0)]
    pub tigerbeetle_cluster_id: u128,

    /// How long to wait for TigerBeetle to answer, in seconds. The client
    /// itself retries a dead replica forever.
    #[arg(long, env = "TIGERBEETLE_TIMEOUT_SECS", default_value_t = 5)]
    pub tigerbeetle_timeout_secs: u64,

    /// How often to finish half-done work (pending accounts, unconfirmed
    /// status changes), in seconds. Zero disables the sweep.
    #[arg(long, env = "QUILL_SWEEP_INTERVAL_SECS", default_value_t = 30)]
    pub sweep_interval_secs: u64,

    /// Per-request timeout, in seconds.
    #[arg(long, env = "QUILL_REQUEST_TIMEOUT_SECS", default_value_t = 30)]
    pub request_timeout_secs: u64,

    /// Directory of program YAML files, applied at startup. Programs are not
    /// onboarded when it is unset.
    #[arg(long, env = "QUILL_PROGRAMS_DIR")]
    pub programs_dir: Option<PathBuf>,

    #[arg(long, env = "QUILL_LOG_FORMAT", value_enum, default_value = "pretty")]
    pub log_format: LogFormat,
}

impl Config {
    pub fn request_timeout(&self) -> Duration {
        Duration::from_secs(self.request_timeout_secs)
    }

    pub fn tigerbeetle_timeout(&self) -> Duration {
        Duration::from_secs(self.tigerbeetle_timeout_secs)
    }

    pub fn sweep_interval(&self) -> Option<Duration> {
        (self.sweep_interval_secs > 0).then(|| Duration::from_secs(self.sweep_interval_secs))
    }
}

#[expect(clippy::unnecessary_wraps, reason = "clap value_parser signature")]
fn parse_secret(s: &str) -> Result<SecretString, std::convert::Infallible> {
    Ok(SecretString::from(s))
}
