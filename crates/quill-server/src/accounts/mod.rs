//! Accounts: Postgres metadata for accounts that live in the ledger.
//!
//! `model` is the vocabulary, `repo` the SQL, and `service` the flows that
//! keep the two stores in step (write-last, read-first).

pub mod http;
pub mod model;
pub mod repo;
pub mod service;

pub use model::{Account, AccountFilter, AccountRecord, NewAccount, StatusChangeRecord};
pub use service::{AccountError, AccountService, Opened, StatusOutcome, SyncReport};
