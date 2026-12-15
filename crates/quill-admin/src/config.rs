use std::{net::SocketAddr, time::Duration};

use clap::Parser;
use quill_server::config::LogFormat;
use secrecy::SecretString;

/// Admin server configuration. Every flag can be set from the environment.
///
/// The admin server shares `DATABASE_URL` and the TigerBeetle settings with
/// `quill-server`, but listens on its own address, and has its own small pool
/// so that it cannot starve the hot path of connections.
#[derive(Debug, Parser)]
#[command(name = "quill-admin", version, about = "Quill management server")]
pub struct Config {
    /// Address the admin server binds to. Loopback by default: it has no login
    /// of its own and belongs behind an authenticating proxy.
    #[arg(
        long,
        env = "QUILL_ADMIN_LISTEN_ADDR",
        default_value = "127.0.0.1:8081"
    )]
    pub listen_addr: SocketAddr,

    /// Postgres connection string. Contains credentials.
    #[arg(long, env = "DATABASE_URL", value_parser = parse_secret, hide_env_values = true)]
    pub database_url: SecretString,

    #[arg(long, env = "QUILL_ADMIN_DB_MAX_CONNECTIONS", default_value_t = 4)]
    pub db_max_connections: u32,

    /// Longest a Postgres statement may run, in seconds.
    #[arg(long, env = "QUILL_ADMIN_STATEMENT_TIMEOUT_SECS", default_value_t = 5)]
    pub statement_timeout_secs: u64,

    /// TigerBeetle replica addresses, comma separated (`host:port`).
    #[arg(
        long,
        env = "TIGERBEETLE_ADDRESSES",
        value_delimiter = ',',
        default_value = "127.0.0.1:3000"
    )]
    pub tigerbeetle_addresses: Vec<String>,

    #[arg(long, env = "TIGERBEETLE_CLUSTER_ID", default_value_t = 0)]
    pub tigerbeetle_cluster_id: u128,

    #[arg(long, env = "TIGERBEETLE_TIMEOUT_SECS", default_value_t = 5)]
    pub tigerbeetle_timeout_secs: u64,

    /// Per-request timeout, in seconds.
    #[arg(long, env = "QUILL_ADMIN_REQUEST_TIMEOUT_SECS", default_value_t = 30)]
    pub request_timeout_secs: u64,

    /// Request header in which the authenticating proxy puts the operator's email.
    #[arg(
        long,
        env = "QUILL_ADMIN_USER_HEADER",
        default_value = "x-forwarded-email"
    )]
    pub user_header: String,

    /// Request header in which the proxy puts the operator's display name.
    #[arg(
        long,
        env = "QUILL_ADMIN_NAME_HEADER",
        default_value = "x-forwarded-user"
    )]
    pub name_header: String,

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

    pub fn statement_timeout(&self) -> Duration {
        Duration::from_secs(self.statement_timeout_secs)
    }
}

#[expect(clippy::unnecessary_wraps, reason = "clap value_parser signature")]
fn parse_secret(s: &str) -> Result<SecretString, std::convert::Infallible> {
    Ok(SecretString::from(s))
}
