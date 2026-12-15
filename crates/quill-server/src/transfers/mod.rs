//! Transfers: moving money between accounts of one program and currency.
//!
//! There is no Postgres table. TigerBeetle is the record of transfers, so
//! `service` talks to the ledger only, and the hot path never reads Postgres.
//! `model` is the vocabulary: what a caller may ask for, and how it is turned
//! into the transfers TigerBeetle understands.

pub mod http;
pub mod model;
pub mod service;

pub use model::{Finalize, TransferPage, TransferRequest, UserData, active_pending};
pub use service::{Answer, TransferError, TransferService};
