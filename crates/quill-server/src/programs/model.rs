use chrono::{DateTime, Utc};
use quill_sdk::{Processor, ProgramId, ProgramView};
use sqlx::FromRow;

/// A registered program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub id: ProgramId,
    pub processor: Processor,
    pub created_at: DateTime<Utc>,
}

impl Program {
    pub fn view(&self) -> ProgramView {
        ProgramView {
            program_id: self.id.clone(),
            processor: self.processor,
            created_at: self.created_at,
        }
    }
}

/// What defines a program, before it is registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramSpec {
    pub id: ProgramId,
    pub processor: Processor,
}

impl ProgramSpec {
    /// Does a registered program have exactly these facts?
    pub fn matches(&self, program: &Program) -> bool {
        self.id == program.id && self.processor == program.processor
    }
}

#[derive(FromRow)]
pub(super) struct ProgramRow {
    id: ProgramId,
    processor: Processor,
    created_at: DateTime<Utc>,
}

impl From<ProgramRow> for Program {
    fn from(r: ProgramRow) -> Self {
        Self {
            id: r.id,
            processor: r.processor,
            created_at: r.created_at,
        }
    }
}
