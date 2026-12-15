//! SQL for account metadata. Runtime-checked queries, so building the server
//! does not need a live database. Functions take an executor so the service
//! can run them inside a transaction.

use chrono::{DateTime, Utc};
use quill_sdk::{AccountId, AccountStatus, AccountType, Currency, ProgramId, TransferId};
use sqlx::{PgExecutor, Postgres, Transaction};

use super::model::{
    self, Account, AccountFilter, AccountRecord, AccountRow, RecordRow, Role, RoleRow,
    StatusChangeRecord, StatusChangeRow,
};
const ACCOUNT_COLUMNS: &str = "id, type, kind, currency, tb_ledger, tb_code, tb_flags, \
     program_id, status, created_at, activated_at, frozen_at, closed_at, \
     tb_closing_transfer_id";

const CHANGE_COLUMNS: &str = "id, account_id, from_status, to_status, reason, tb_transfer_id, \
     tb_pending_id, sweep_to, tb_sweep_transfer_id, requested_at, tb_synced_at";

/// Every account column and every detail column, with the detail tables
/// left-joined: only the ones that apply to an account have values.
const RECORD_SELECT: &str = "
    SELECT a.id, a.type, a.kind, a.currency, a.tb_ledger, a.tb_code, a.tb_flags,
           a.program_id, a.status, a.created_at, a.activated_at, a.frozen_at, a.closed_at,
           a.tb_closing_transfer_id,
           i.name, i.description, i.is_program_account,
           c.sponsor_bank, c.bank_account_number, c.account_holder_name,
           u.account_number, u.external_ref, u.custodial_account_id,
           i.offset_kind, o.name AS offset_name
    FROM accounts a
    LEFT JOIN internal_accounts i ON i.account_id = a.id
    LEFT JOIN internal_accounts o ON o.account_id = i.offset_account_id
    LEFT JOIN custodial_accounts c ON c.account_id = a.id
    LEFT JOIN customer_accounts u ON u.account_id = a.id";

fn records(rows: Vec<RecordRow>) -> sqlx::Result<Vec<AccountRecord>> {
    rows.into_iter().map(AccountRecord::try_from).collect()
}

pub async fn get_record(
    db: impl PgExecutor<'_>,
    id: AccountId,
) -> sqlx::Result<Option<AccountRecord>> {
    let row: Option<RecordRow> = sqlx::query_as(&format!("{RECORD_SELECT} WHERE a.id = $1"))
        .bind(id.to_uuid())
        .fetch_optional(db)
        .await?;
    row.map(AccountRecord::try_from).transpose()
}

/// The role of each account that exists, among `ids`.
pub async fn roles(
    db: impl PgExecutor<'_>,
    ids: &[AccountId],
) -> sqlx::Result<Vec<(AccountId, Role)>> {
    let ids: Vec<uuid::Uuid> = ids.iter().map(|id| id.to_uuid()).collect();
    let rows: Vec<RoleRow> = sqlx::query_as(
        "SELECT a.id, a.type, i.offset_kind, i.offset_account_id, u.custodial_account_id \
         FROM accounts a \
         LEFT JOIN internal_accounts i ON i.account_id = a.id \
         LEFT JOIN customer_accounts u ON u.account_id = a.id \
         WHERE a.id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(RoleRow::into_role).collect())
}

pub async fn find_by_account_number(
    db: impl PgExecutor<'_>,
    program: &ProgramId,
    account_number: &str,
) -> sqlx::Result<Option<AccountRecord>> {
    let row: Option<RecordRow> = sqlx::query_as(&format!(
        "{RECORD_SELECT} WHERE u.program_id = $1 AND u.account_number = $2"
    ))
    .bind(program)
    .bind(account_number)
    .fetch_optional(db)
    .await?;
    row.map(AccountRecord::try_from).transpose()
}

pub async fn find_by_internal_name(
    db: impl PgExecutor<'_>,
    program: &ProgramId,
    name: &str,
) -> sqlx::Result<Option<AccountRecord>> {
    let row: Option<RecordRow> = sqlx::query_as(&format!(
        "{RECORD_SELECT} WHERE i.program_id = $1 AND i.name = $2"
    ))
    .bind(program)
    .bind(name)
    .fetch_optional(db)
    .await?;
    row.map(AccountRecord::try_from).transpose()
}

/// The names of a program's internal accounts, leaving out the control
/// accounts the server opens itself.
pub async fn internal_names(
    db: impl PgExecutor<'_>,
    program: &ProgramId,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT name FROM internal_accounts \
         WHERE program_id = $1 AND type <> 'control' ORDER BY name",
    )
    .bind(program)
    .fetch_all(db)
    .await
}

/// A program's accounts matching the filter in creation order (ids are
/// time-ordered), starting after the cursor. Control accounts are the
/// server's own and are never listed.
pub async fn list(
    db: impl PgExecutor<'_>,
    program: &ProgramId,
    filter: &AccountFilter,
    limit: i64,
) -> sqlx::Result<Vec<AccountRecord>> {
    let mut query = sqlx::QueryBuilder::<Postgres>::new(RECORD_SELECT);
    query.push(" WHERE a.program_id = ").push_bind(program);
    query.push(" AND a.type <> 'control'");
    if let Some(v) = &filter.external_ref {
        query.push(" AND u.external_ref = ").push_bind(v);
    }
    if let Some(v) = &filter.account_number {
        query.push(" AND u.account_number = ").push_bind(v);
    }
    if let Some(v) = filter.account_type {
        query.push(" AND a.type = ").push_bind(v);
    }
    if let Some(v) = filter.currency {
        query.push(" AND a.currency = ").push_bind(v);
    }
    if let Some(v) = filter.status {
        query.push(" AND a.status = ").push_bind(v);
    }
    if let Some(v) = filter.custodial_account_id {
        query
            .push(" AND u.custodial_account_id = ")
            .push_bind(v.to_uuid());
    }
    if filter.internal_only {
        query.push(" AND a.type <> 'customer_claim'");
    }
    if let Some(v) = filter.after {
        query.push(" AND a.id > ").push_bind(v.to_uuid());
    }
    query.push(" ORDER BY a.id LIMIT ").push_bind(limit);
    records(query.build_query_as::<RecordRow>().fetch_all(db).await?)
}

pub async fn get(db: impl PgExecutor<'_>, id: AccountId) -> sqlx::Result<Option<Account>> {
    let row: Option<AccountRow> = sqlx::query_as(&format!(
        "SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE id = $1"
    ))
    .bind(id.to_uuid())
    .fetch_optional(db)
    .await?;
    Ok(row.map(Account::from))
}

/// Locks the row until the transaction ends, serialising status changes.
pub async fn get_for_update(
    tx: &mut Transaction<'_, Postgres>,
    id: AccountId,
) -> sqlx::Result<Option<Account>> {
    let row: Option<AccountRow> = sqlx::query_as(&format!(
        "SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE id = $1 FOR UPDATE"
    ))
    .bind(id.to_uuid())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(Account::from))
}

/// Stages an account on `ledger`, the TigerBeetle ledger of the program's
/// currency.
pub async fn insert_account(
    db: impl PgExecutor<'_>,
    id: AccountId,
    account_type: AccountType,
    currency: Currency,
    program: &ProgramId,
    ledger: u32,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO accounts \
         (id, type, kind, currency, tb_ledger, tb_code, tb_flags, program_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id.to_uuid())
    .bind(account_type)
    .bind(account_type.kind())
    .bind(currency)
    .bind(i32::try_from(ledger).unwrap_or(i32::MAX))
    .bind(i16::try_from(model::tb_code(account_type)).unwrap_or(i16::MAX))
    .bind(i16::try_from(model::tb_flags(account_type).0).unwrap_or(i16::MAX))
    .bind(program)
    .execute(db)
    .await
    .map(drop)
}

/// The row of an internal account.
pub struct NewInternal<'a> {
    pub id: AccountId,
    pub account_type: AccountType,
    pub currency: Currency,
    pub program: &'a ProgramId,
    pub name: &'a str,
    pub description: &'a str,
    pub is_program_account: bool,
    /// `account`, `none` or `self` on a paired ledger, else null.
    pub offset_kind: Option<&'static str>,
    pub offset_account: Option<AccountId>,
}

pub async fn insert_internal(db: impl PgExecutor<'_>, row: &NewInternal<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO internal_accounts \
         (account_id, type, currency, program_id, name, description, is_program_account, \
          offset_kind, offset_account_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(row.id.to_uuid())
    .bind(row.account_type)
    .bind(row.currency)
    .bind(row.program)
    .bind(row.name)
    .bind(row.description)
    .bind(row.is_program_account)
    .bind(row.offset_kind)
    .bind(row.offset_account.map(AccountId::to_uuid))
    .execute(db)
    .await
    .map(drop)
}

pub async fn insert_custodial(
    db: impl PgExecutor<'_>,
    id: AccountId,
    currency: Currency,
    program: &ProgramId,
    sponsor_bank: &str,
    bank_account_number: &str,
    account_holder_name: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO custodial_accounts \
         (account_id, type, currency, program_id, sponsor_bank, bank_account_number, \
          account_holder_name) \
         VALUES ($1, 'fbo', $2, $3, $4, $5, $6)",
    )
    .bind(id.to_uuid())
    .bind(currency)
    .bind(program)
    .bind(sponsor_bank)
    .bind(bank_account_number)
    .bind(account_holder_name)
    .execute(db)
    .await
    .map(drop)
}

pub async fn insert_customer(
    db: impl PgExecutor<'_>,
    id: AccountId,
    currency: Currency,
    program: &ProgramId,
    account_number: &str,
    external_ref: &str,
    custodial_account_id: AccountId,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO customer_accounts \
         (account_id, type, currency, program_id, account_number, external_ref, \
          custodial_account_id) \
         VALUES ($1, 'customer_claim', $2, $3, $4, $5, $6)",
    )
    .bind(id.to_uuid())
    .bind(currency)
    .bind(program)
    .bind(account_number)
    .bind(external_ref)
    .bind(custodial_account_id.to_uuid())
    .execute(db)
    .await
    .map(drop)
}

/// Marks a staged account active. A no-op if it already is.
pub async fn mark_active(db: impl PgExecutor<'_>, id: AccountId) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE accounts SET status = 'active', activated_at = now() \
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id.to_uuid())
    .execute(db)
    .await
    .map(drop)
}

/// Accounts staged before `cutoff` that never became active.
pub async fn pending_before(
    db: impl PgExecutor<'_>,
    cutoff: DateTime<Utc>,
) -> sqlx::Result<Vec<Account>> {
    let rows: Vec<AccountRow> = sqlx::query_as(&format!(
        "SELECT {ACCOUNT_COLUMNS} FROM accounts \
         WHERE status = 'pending' AND created_at < $1 ORDER BY id"
    ))
    .bind(cutoff)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Account::from).collect())
}

/// The control account of a ledger, in whatever state it is.
pub async fn control_of(db: impl PgExecutor<'_>, ledger: u32) -> sqlx::Result<Option<Account>> {
    let row: Option<AccountRow> = sqlx::query_as(&format!(
        "SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE type = 'control' AND tb_ledger = $1"
    ))
    .bind(i32::try_from(ledger).unwrap_or(i32::MAX))
    .fetch_optional(db)
    .await?;
    Ok(row.map(Account::from))
}

pub async fn customer_accounts_of(
    db: impl PgExecutor<'_>,
    external_ref: &str,
) -> sqlx::Result<Vec<Account>> {
    let rows: Vec<AccountRow> = sqlx::query_as(&format!(
        "SELECT {} FROM accounts a JOIN customer_accounts c ON c.account_id = a.id \
         WHERE c.external_ref = $1 ORDER BY a.id",
        ACCOUNT_COLUMNS
            .split(", ")
            .map(|c| format!("a.{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    ))
    .bind(external_ref)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Account::from).collect())
}

pub async fn set_frozen(
    db: impl PgExecutor<'_>,
    id: AccountId,
    closing: TransferId,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE accounts SET status = 'frozen', frozen_at = now(), tb_closing_transfer_id = $2 \
         WHERE id = $1",
    )
    .bind(id.to_uuid())
    .bind(closing.to_uuid())
    .execute(db)
    .await
    .map(drop)
}

pub async fn set_active_again(db: impl PgExecutor<'_>, id: AccountId) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE accounts SET status = 'active', frozen_at = NULL, tb_closing_transfer_id = NULL \
         WHERE id = $1",
    )
    .bind(id.to_uuid())
    .execute(db)
    .await
    .map(drop)
}

pub async fn set_closed(
    db: impl PgExecutor<'_>,
    id: AccountId,
    closing: TransferId,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE accounts SET status = 'closed', closed_at = now(), frozen_at = NULL, \
         tb_closing_transfer_id = $2 WHERE id = $1",
    )
    .bind(id.to_uuid())
    .bind(closing.to_uuid())
    .execute(db)
    .await
    .map(drop)
}

pub async fn insert_status_change(
    db: impl PgExecutor<'_>,
    change: &StatusChangeRecord,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO account_status_changes \
         (id, account_id, from_status, to_status, reason, tb_transfer_id, tb_pending_id, \
          sweep_to, tb_sweep_transfer_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(change.id)
    .bind(change.account_id.to_uuid())
    .bind(change.from_status)
    .bind(change.to_status)
    .bind(&change.reason)
    .bind(change.tb_transfer_id.to_uuid())
    .bind(change.tb_pending_id.map(TransferId::to_uuid))
    .bind(change.sweep_to.map(AccountId::to_uuid))
    .bind(change.tb_sweep_transfer_id.map(TransferId::to_uuid))
    .execute(db)
    .await
    .map(drop)
}

pub async fn has_unsynced_change(db: impl PgExecutor<'_>, id: AccountId) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM account_status_changes \
         WHERE account_id = $1 AND tb_synced_at IS NULL)",
    )
    .bind(id.to_uuid())
    .fetch_one(db)
    .await
}

pub async fn mark_change_synced(db: impl PgExecutor<'_>, id: uuid::Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE account_status_changes SET tb_synced_at = now() \
         WHERE id = $1 AND tb_synced_at IS NULL",
    )
    .bind(id)
    .execute(db)
    .await
    .map(drop)
}

/// Changes requested before `cutoff` that TigerBeetle has not confirmed, oldest first.
pub async fn unsynced_changes_before(
    db: impl PgExecutor<'_>,
    cutoff: DateTime<Utc>,
) -> sqlx::Result<Vec<StatusChangeRecord>> {
    let rows: Vec<StatusChangeRow> = sqlx::query_as(&format!(
        "SELECT {CHANGE_COLUMNS} FROM account_status_changes \
         WHERE tb_synced_at IS NULL AND requested_at < $1 ORDER BY requested_at, id"
    ))
    .bind(cutoff)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(StatusChangeRecord::from).collect())
}

pub async fn status_changes_of(
    db: impl PgExecutor<'_>,
    id: AccountId,
) -> sqlx::Result<Vec<StatusChangeRecord>> {
    let rows: Vec<StatusChangeRow> = sqlx::query_as(&format!(
        "SELECT {CHANGE_COLUMNS} FROM account_status_changes \
         WHERE account_id = $1 ORDER BY requested_at, id"
    ))
    .bind(id.to_uuid())
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(StatusChangeRecord::from).collect())
}

pub async fn status_of(
    db: impl PgExecutor<'_>,
    id: AccountId,
) -> sqlx::Result<Option<AccountStatus>> {
    sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(id.to_uuid())
        .fetch_optional(db)
        .await
}
