//! Programs: the tenants. Every account belongs to one program, and each
//! program has its own TigerBeetle ledger for each currency.
//!
//! `model` is the vocabulary, `service` the registry in Postgres, `ledgers` the
//! ledger ids and their cache, `onboarding` the YAML that declares programs and
//! their internal accounts, and `http` the read-only API.

pub mod http;
pub mod ledgers;
pub mod model;
pub mod onboarding;
pub mod service;

pub use model::{Program, ProgramSpec};
pub use service::{ProgramError, ProgramService};
