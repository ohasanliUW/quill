//! Which TigerBeetle ledger holds a program's accounts of a currency.
//!
//! Each (program, currency, name) has its own ledger, so TigerBeetle itself
//! refuses a transfer between two programs, two currencies or two named ledgers
//! of one program. The name of a program's own books is `core`. The ids are allocated once,
//! stored in `program_ledgers` and never change, so this cache is never
//! invalidated: it only fills. It is loaded in full at startup, and in full again
//! on a miss, so a program that another instance or a later run added is picked
//! up without a restart.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, PoisonError, RwLock},
};

use quill_sdk::{Currency, ProgramId};
use sqlx::PgExecutor;

#[derive(Default)]
struct Maps {
    by_owner: HashMap<(ProgramId, Currency, String), u32>,
    by_ledger: HashMap<u32, (ProgramId, Currency)>,
    /// The ledgers that keep their accounts paired with cash (migration 0008).
    paired: HashSet<u32>,
}

/// An in-memory cache of ledger ids, keyed by program, currency and name, with the
/// reverse lookup from a ledger id. Cheap to clone; clones share the cache.
#[derive(Clone, Default)]
pub struct LedgerCache(Arc<RwLock<Maps>>);

impl LedgerCache {
    pub fn get(&self, program: &ProgramId, currency: Currency, name: &str) -> Option<u32> {
        let maps = self.0.read().unwrap_or_else(PoisonError::into_inner);
        maps.by_owner
            .get(&(program.clone(), currency, name.to_owned()))
            .copied()
    }

    /// The program and currency a ledger belongs to.
    pub fn owner(&self, ledger: u32) -> Option<(ProgramId, Currency)> {
        let maps = self.0.read().unwrap_or_else(PoisonError::into_inner);
        maps.by_ledger.get(&ledger).cloned()
    }

    /// How many ledgers the cache holds.
    pub fn len(&self) -> usize {
        let maps = self.0.read().unwrap_or_else(PoisonError::into_inner);
        maps.by_ledger.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Does the ledger pair its accounts with cash? Fixed when the ledger is
    /// allocated.
    pub fn is_paired(&self, ledger: u32) -> bool {
        let maps = self.0.read().unwrap_or_else(PoisonError::into_inner);
        maps.paired.contains(&ledger)
    }

    pub fn set_paired(&self, ledger: u32) {
        let mut maps = self.0.write().unwrap_or_else(PoisonError::into_inner);
        maps.paired.insert(ledger);
    }

    pub fn insert(&self, program: &ProgramId, currency: Currency, name: &str, ledger: u32) {
        let mut maps = self.0.write().unwrap_or_else(PoisonError::into_inner);
        maps.by_owner
            .insert((program.clone(), currency, name.to_owned()), ledger);
        maps.by_ledger.insert(ledger, (program.clone(), currency));
    }
}

/// The ledger id of a program's named ledger in a currency, allocating it if it
/// has none yet, and whether it is paired. `paired` applies only to a new
/// ledger: an existing one keeps what it was given, and the caller compares.
/// Safe to run from several instances at once: they all get the same id. Only
/// onboarding a program calls this; requests read ledgers and never allocate.
pub async fn ensure(
    db: impl PgExecutor<'_> + Copy,
    program: &ProgramId,
    currency: Currency,
    name: &str,
    paired: bool,
) -> sqlx::Result<(u32, bool)> {
    sqlx::query(
        "INSERT INTO program_ledgers (program_id, currency, name, paired) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (program_id, currency, name) DO NOTHING",
    )
    .bind(program)
    .bind(currency)
    .bind(name)
    .bind(paired)
    .execute(db)
    .await?;
    // A separate statement: its snapshot sees a row another instance committed
    // while the insert above waited on it.
    let (id, paired): (i32, bool) = sqlx::query_as(
        "SELECT ledger_id, paired FROM program_ledgers \
         WHERE program_id = $1 AND currency = $2 AND name = $3",
    )
    .bind(program)
    .bind(currency)
    .bind(name)
    .fetch_one(db)
    .await?;
    Ok((ledger_number(id), paired))
}

/// A ledger as allocated: its owner, its name, its id and whether it is paired.
pub type LedgerRow = (ProgramId, Currency, String, u32, bool);

/// Every ledger that has been allocated.
pub async fn load_all(db: impl PgExecutor<'_>) -> sqlx::Result<Vec<LedgerRow>> {
    let rows: Vec<(ProgramId, Currency, String, i32, bool)> =
        sqlx::query_as("SELECT program_id, currency, name, ledger_id, paired FROM program_ledgers")
            .fetch_all(db)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(program, currency, name, id, paired)| {
            (program, currency, name, ledger_number(id), paired)
        })
        .collect())
}

/// The column is range-checked above zero by the schema.
fn ledger_number(id: i32) -> u32 {
    id.unsigned_abs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_looks_up_both_ways() {
        let cache = LedgerCache::default();
        let acme: ProgramId = "acme".parse().unwrap();
        let other: ProgramId = "other".parse().unwrap();
        assert_eq!(cache.get(&acme, Currency::Usd, "core"), None);

        cache.insert(&acme, Currency::Usd, "core", 1);
        cache.insert(&acme, Currency::Eur, "core", 2);
        cache.insert(&other, Currency::Usd, "core", 3);
        cache.insert(&acme, Currency::Usd, "external", 4);

        assert_eq!(cache.get(&acme, Currency::Usd, "core"), Some(1));
        assert_eq!(cache.get(&acme, Currency::Eur, "core"), Some(2));
        assert_eq!(cache.get(&other, Currency::Usd, "core"), Some(3));
        assert_eq!(cache.get(&other, Currency::Eur, "core"), None);
        // A named ledger is a ledger of its own, owned by the same program.
        assert_eq!(cache.get(&acme, Currency::Usd, "external"), Some(4));
        assert_eq!(cache.owner(4), Some((acme.clone(), Currency::Usd)));
        assert_eq!(cache.owner(2), Some((acme, Currency::Eur)));
        assert_eq!(cache.owner(9), None);
    }

    #[test]
    fn clones_share_one_cache() {
        let cache = LedgerCache::default();
        let clone = cache.clone();
        let acme: ProgramId = "acme".parse().unwrap();
        clone.insert(&acme, Currency::Usd, "core", 7);
        assert_eq!(cache.get(&acme, Currency::Usd, "core"), Some(7));
    }
}
