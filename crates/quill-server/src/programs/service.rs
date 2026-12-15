use quill_sdk::ProgramId;
use sqlx::{PgExecutor, PgPool};

use super::model::{Program, ProgramRow, ProgramSpec};

#[derive(Debug, thiserror::Error)]
pub enum ProgramError {
    #[error("program {0}")]
    NotFound(ProgramId),
    #[error("{0}")]
    Conflict(String),
    #[error("database error")]
    Database(#[from] sqlx::Error),
}

const COLUMNS: &str = "id, processor, created_at";

async fn find(db: impl PgExecutor<'_>, id: &ProgramId) -> sqlx::Result<Option<Program>> {
    let row: Option<ProgramRow> =
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM programs WHERE id = $1"))
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(row.map(Program::from))
}

#[derive(Clone)]
pub struct ProgramService {
    db: PgPool,
}

impl ProgramService {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }

    pub async fn get(&self, id: &ProgramId) -> Result<Program, ProgramError> {
        find(&self.db, id)
            .await?
            .ok_or_else(|| ProgramError::NotFound(id.clone()))
    }

    pub async fn list(&self) -> Result<Vec<Program>, ProgramError> {
        let rows: Vec<ProgramRow> =
            sqlx::query_as(&format!("SELECT {COLUMNS} FROM programs ORDER BY id"))
                .fetch_all(&self.db)
                .await?;
        Ok(rows.into_iter().map(Program::from).collect())
    }

    /// Registers a program. Repeating a registration with the same facts
    /// returns the program that exists; the same id with different facts is a
    /// conflict.
    pub async fn register(&self, spec: &ProgramSpec) -> Result<Program, ProgramError> {
        if let Some(existing) = find(&self.db, &spec.id).await? {
            return same_facts(spec, existing);
        }
        let inserted: Result<ProgramRow, _> = sqlx::query_as(&format!(
            "INSERT INTO programs (id, processor) VALUES ($1, $2) RETURNING {COLUMNS}"
        ))
        .bind(&spec.id)
        .bind(spec.processor)
        .fetch_one(&self.db)
        .await;
        match inserted {
            Ok(row) => Ok(row.into()),
            Err(e)
                if e.as_database_error()
                    .is_some_and(|d| d.is_unique_violation()) =>
            {
                // Another instance registered this program a moment ago.
                match find(&self.db, &spec.id).await? {
                    Some(existing) => same_facts(spec, existing),
                    None => Err(e.into()),
                }
            }
            Err(e) => Err(e.into()),
        }
    }
}

fn same_facts(spec: &ProgramSpec, existing: Program) -> Result<Program, ProgramError> {
    if spec.matches(&existing) {
        Ok(existing)
    } else {
        Err(ProgramError::Conflict(format!(
            "program {} exists with a different processor: {:?}",
            existing.id, existing.processor
        )))
    }
}
