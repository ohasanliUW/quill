//! Reads that only the admin server makes, so they live here rather than in the
//! services the hot path uses. Runtime-checked, like the server's own SQL.

use chrono::{DateTime, Utc};
use quill_sdk::{AccountId, AccountStatus, AccountType, Currency, ProgramId};
use sqlx::{FromRow, PgExecutor, Postgres};
use uuid::Uuid;

/// One TigerBeetle ledger of a program: a name (`core` is its own books) and a currency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ledger {
    pub name: String,
    pub currency: Currency,
    pub id: u32,
}

/// The programs' ledgers: `core` first, then by name, then by currency.
pub async fn ledgers(db: impl PgExecutor<'_>, program: &ProgramId) -> sqlx::Result<Vec<Ledger>> {
    let rows: Vec<(String, Currency, i32)> = sqlx::query_as(
        "SELECT name, currency, ledger_id FROM program_ledgers WHERE program_id = $1 \
         ORDER BY name <> 'core', name, currency",
    )
    .bind(program)
    .fetch_all(db)
    .await?;
    // The column is range-checked above zero by the schema.
    Ok(rows
        .into_iter()
        .map(|(name, currency, id)| Ledger {
            name,
            currency,
            id: id.unsigned_abs(),
        })
        .collect())
}

/// What a program holds, counted. Control accounts are the server's own and are left out.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Counts {
    pub by_status: Vec<(AccountStatus, i64)>,
    pub by_type: Vec<(AccountType, i64)>,
    /// `pending` for over a minute: the sweep should have finished them.
    pub stuck_pending: i64,
    /// Status changes the ledger has not confirmed.
    pub unconfirmed_changes: i64,
}

impl Counts {
    pub fn total(&self) -> i64 {
        self.by_status.iter().map(|(_, n)| n).sum()
    }

    pub fn with_status(&self, status: AccountStatus) -> i64 {
        self.by_status
            .iter()
            .find(|(s, _)| *s == status)
            .map_or(0, |(_, n)| *n)
    }
}

pub async fn counts(db: &sqlx::PgPool, program: &ProgramId) -> sqlx::Result<Counts> {
    let by_status = sqlx::query_as(
        "SELECT status, count(*) FROM accounts \
         WHERE program_id = $1 AND type <> 'control' GROUP BY status ORDER BY status",
    )
    .bind(program)
    .fetch_all(db);
    let by_type = sqlx::query_as(
        "SELECT type, count(*) FROM accounts \
         WHERE program_id = $1 AND type <> 'control' GROUP BY type ORDER BY type",
    )
    .bind(program)
    .fetch_all(db);
    let stuck = sqlx::query_scalar(
        "SELECT count(*) FROM accounts WHERE program_id = $1 AND type <> 'control' \
         AND status = 'pending' AND created_at < now() - interval '1 minute'",
    )
    .bind(program)
    .fetch_one(db);
    let unconfirmed = sqlx::query_scalar(
        "SELECT count(*) FROM account_status_changes c JOIN accounts a ON a.id = c.account_id \
         WHERE a.program_id = $1 AND c.tb_synced_at IS NULL",
    )
    .bind(program)
    .fetch_one(db);
    let (by_status, by_type, stuck_pending, unconfirmed_changes) =
        tokio::try_join!(by_status, by_type, stuck, unconfirmed)?;
    Ok(Counts {
        by_status,
        by_type,
        stuck_pending,
        unconfirmed_changes,
    })
}

/// A status change, with the account it is about.
#[derive(Debug, Clone, FromRow)]
pub struct ChangeRow {
    pub id: Uuid,
    pub account_id: Uuid,
    #[sqlx(rename = "type")]
    pub account_type: AccountType,
    pub currency: Currency,
    /// The account's name or number.
    pub label: Option<String>,
    pub from_status: AccountStatus,
    pub to_status: AccountStatus,
    pub reason: String,
    pub sweep_to: Option<Uuid>,
    pub requested_at: DateTime<Utc>,
    pub tb_synced_at: Option<DateTime<Utc>>,
}

impl ChangeRow {
    pub fn account(&self) -> AccountId {
        AccountId::from_uuid(self.account_id)
    }
}

/// Where the next page of status changes starts: just before this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeCursor {
    pub requested_at: DateTime<Utc>,
    pub id: Uuid,
}

/// A program's status changes, newest first.
pub async fn status_changes(
    db: impl PgExecutor<'_>,
    program: &ProgramId,
    unconfirmed_only: bool,
    to_status: Option<AccountStatus>,
    before: Option<ChangeCursor>,
    limit: i64,
) -> sqlx::Result<Vec<ChangeRow>> {
    let mut query = sqlx::QueryBuilder::<Postgres>::new(
        "SELECT c.id, c.account_id, a.type, a.currency, \
                coalesce(u.account_number, i.name) AS label, \
                c.from_status, c.to_status, c.reason, c.sweep_to, c.requested_at, c.tb_synced_at \
         FROM account_status_changes c \
         JOIN accounts a ON a.id = c.account_id \
         LEFT JOIN internal_accounts i ON i.account_id = a.id \
         LEFT JOIN customer_accounts u ON u.account_id = a.id \
         WHERE a.program_id = ",
    );
    query.push_bind(program);
    if unconfirmed_only {
        query.push(" AND c.tb_synced_at IS NULL");
    }
    if let Some(status) = to_status {
        query.push(" AND c.to_status = ").push_bind(status);
    }
    if let Some(cursor) = before {
        query
            .push(" AND (c.requested_at, c.id) < (")
            .push_bind(cursor.requested_at)
            .push(", ")
            .push_bind(cursor.id)
            .push(")");
    }
    query
        .push(" ORDER BY c.requested_at DESC, c.id DESC LIMIT ")
        .push_bind(limit);
    query.build_query_as::<ChangeRow>().fetch_all(db).await
}
