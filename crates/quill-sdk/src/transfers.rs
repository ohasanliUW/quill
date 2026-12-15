//! The JSON bodies of the transfers API.
//!
//! Ids and `user_data_128` are hyphenated UUIDs. Amounts, `user_data_64` and
//! ledger timestamps are decimal strings, because JSON numbers cannot hold
//! them exactly. Chains work as in TigerBeetle: a transfer with `linked` set
//! is chained to the one after it, and the first without it ends the chain.

use std::{fmt, str::FromStr};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{AccountId, Amount, Currency, ParseError, TransferId, UserData128};

/// Defines a `u64` newtype that crosses the wire as a decimal string.
macro_rules! u64_string {
    ($(#[$meta:meta])* $name:ident, $what:literal) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash,
            Serialize, Deserialize,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(u64);

        impl $name {
            pub const fn new(value: u64) -> Self {
                Self(value)
            }

            pub const fn get(self) -> u64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = ParseError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                s.parse().map(Self).map_err(|_| ParseError::new($what, s))
            }
        }

        impl TryFrom<String> for $name {
            type Error = ParseError;

            fn try_from(s: String) -> Result<Self, Self::Error> {
                s.parse()
            }
        }

        impl From<$name> for String {
            fn from(v: $name) -> String {
                v.to_string()
            }
        }
    };
}

u64_string!(
    /// A caller-defined 64-bit value stored with a transfer. Zero means unset.
    UserData64,
    "an unsigned 64-bit decimal integer"
);
u64_string!(
    /// When the ledger applied a transfer, in nanoseconds since the UNIX epoch.
    /// Unique and increasing, so it orders transfers and is the paging cursor.
    LedgerTimestamp,
    "an unsigned 64-bit decimal integer"
);

fn default_ledger() -> String {
    crate::DEFAULT_LEDGER.into()
}

fn yes() -> bool {
    true
}

/// Which side of the transfer a balancing transfer adjusts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalancingSide {
    Debit,
    Credit,
}

/// `POST /v1/programs/{program_id}/transfers`. The transfers are applied in
/// order, and a chain lands whole or not at all. The last one cannot be linked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTransfersRequest {
    pub currency: Currency,
    /// The program's ledger to post to, by name. Defaults to `core`.
    #[serde(default = "default_ledger")]
    pub ledger: String,
    pub transfers: Vec<TransferSpec>,
}

/// One transfer to make, tagged on `type`. `id` is the idempotency key: asking
/// again with the same fields changes nothing, and with other fields is a
/// conflict. Every kind takes `linked` (default false).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TransferSpec {
    /// Moves `amount` from `debit` to `credit` at once.
    Single {
        id: TransferId,
        #[serde(default)]
        linked: bool,
        debit: AccountId,
        credit: AccountId,
        amount: Amount,
        code: u16,
        #[serde(default)]
        user_data_128: UserData128,
        #[serde(default)]
        user_data_64: UserData64,
        #[serde(default)]
        user_data_32: u32,
        balancing: Option<BalancingSide>,
    },
    /// Reserves `amount` without moving it. `timeout_secs` is required: 0
    /// never expires, anything else voids the hold after that long.
    Pending {
        id: TransferId,
        #[serde(default)]
        linked: bool,
        debit: AccountId,
        credit: AccountId,
        amount: Amount,
        code: u16,
        #[serde(default)]
        user_data_128: UserData128,
        #[serde(default)]
        user_data_64: UserData64,
        #[serde(default)]
        user_data_32: u32,
        timeout_secs: u32,
        balancing: Option<BalancingSide>,
    },
    /// Settles a pending transfer for `amount`, or all of it if unset. With
    /// `finalize` false the rest stays held under `next_id`, which then needs
    /// `timeout_secs` too; with `finalize` true neither may be given.
    Post {
        id: TransferId,
        #[serde(default)]
        linked: bool,
        pending_id: TransferId,
        amount: Option<Amount>,
        #[serde(default)]
        user_data_128: UserData128,
        #[serde(default)]
        user_data_64: UserData64,
        #[serde(default)]
        user_data_32: u32,
        #[serde(default = "yes")]
        finalize: bool,
        next_id: Option<TransferId>,
        timeout_secs: Option<u32>,
    },
    /// Voids a pending transfer and books a new one under `next_id` for
    /// `amount`, the new total. `id` is the id of the void.
    Replace {
        id: TransferId,
        #[serde(default)]
        linked: bool,
        pending_id: TransferId,
        next_id: TransferId,
        amount: Amount,
        timeout_secs: u32,
    },
    /// Releases a pending transfer.
    Void {
        id: TransferId,
        #[serde(default)]
        linked: bool,
        pending_id: TransferId,
        #[serde(default)]
        user_data_128: UserData128,
        #[serde(default)]
        user_data_64: UserData64,
        #[serde(default)]
        user_data_32: u32,
    },
}

/// One answer per transfer of the request, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTransfersResponse {
    pub results: Vec<TransferOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferOutcome {
    pub id: TransferId,
    pub status: OutcomeStatus,
    /// Set for `created` and `existed`.
    pub timestamp: Option<LedgerTimestamp>,
    /// Set for `rejected`. When the cash leg Quill added is what the ledger
    /// refused, this is that refusal, and `offset` says so.
    pub rejection: Option<Rejection>,
    /// The cash leg Quill added after this transfer on a [paired ledger], if
    /// it needed one. It is chained to the transfer, so both land or neither
    /// does: when `offset.status` is `rejected` with a cause other than
    /// `linked_event_failed`, the leg is why the transfer did not land, and
    /// `rejection` repeats that cause.
    ///
    /// [paired ledger]: https://github.com/orkhan-hasanli/quill/blob/main/docs/onboarding.md#paired-ledgers
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<OffsetOutcome>,
}

/// What became of the cash leg Quill added to a transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffsetOutcome {
    /// Derived from the id of the transfer it follows.
    pub id: TransferId,
    pub status: OutcomeStatus,
    /// Set for `created` and `existed`.
    pub timestamp: Option<LedgerTimestamp>,
    /// Set for `rejected`.
    pub rejection: Option<Rejection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeStatus {
    Created,
    /// The transfer was already there with the same fields: a retry.
    Existed,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejection {
    pub code: RejectionCode,
    pub message: String,
}

/// Why the ledger refused a transfer, in groups a caller can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionCode {
    /// The id exists with different fields.
    Conflict,
    /// Fine in itself, but another transfer of its chain failed.
    LinkedEventFailed,
    /// The last transfer of the request was linked.
    LinkedEventChainOpen,
    ExceedsCredits,
    ExceedsDebits,
    AccountNotFound,
    AccountClosed,
    LedgerMismatch,
    PendingNotFound,
    PendingNotPending,
    PendingAlreadyPosted,
    PendingAlreadyVoided,
    PendingExpired,
    PendingMismatch,
    Overflow,
    Invalid,
}

/// A transfer as the ledger holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferView {
    pub id: TransferId,
    pub debit_account_id: AccountId,
    pub credit_account_id: AccountId,
    pub amount: Amount,
    /// The pending transfer a post or void settles.
    pub pending_id: Option<TransferId>,
    pub user_data_128: UserData128,
    pub user_data_64: UserData64,
    pub user_data_32: u32,
    pub timeout_secs: u32,
    pub code: u16,
    pub flags: TransferFlagsView,
    pub timestamp: LedgerTimestamp,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferFlagsView {
    pub linked: bool,
    pub pending: bool,
    pub post_pending: bool,
    pub void_pending: bool,
    pub balancing_debit: bool,
    pub balancing_credit: bool,
    pub closing_debit: bool,
    pub closing_credit: bool,
}

/// Filters for `GET /v1/programs/{program_id}/transfers`, combined with AND.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListTransfersQuery {
    pub currency: Currency,
    /// The program's ledger to read, by name. Defaults to `core`.
    #[serde(default = "default_ledger")]
    pub ledger: String,
    pub user_data_128: Option<UserData128>,
    pub user_data_64: Option<UserData64>,
    pub user_data_32: Option<u32>,
    pub code: Option<u16>,
    /// Cursor: a page's `next_cursor`.
    pub after: Option<LedgerTimestamp>,
    /// Newest first. Defaults to oldest first.
    pub reversed: Option<bool>,
    /// Page size. Defaults to 50, at most 200.
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferSide {
    Debits,
    Credits,
}

/// Filters for `GET .../accounts/{id}/transfers`, combined with AND.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountTransfersQuery {
    pub user_data_128: Option<UserData128>,
    pub user_data_64: Option<UserData64>,
    pub user_data_32: Option<u32>,
    pub code: Option<u16>,
    /// Only transfers that debit, or only those that credit, the account.
    /// Both if unset.
    pub side: Option<TransferSide>,
    pub after: Option<LedgerTimestamp>,
    pub reversed: Option<bool>,
    pub limit: Option<u32>,
}

/// `GET .../transfers/active-pending`: the pending transfer that is still open
/// among those carrying this `user_data_128`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivePendingQuery {
    pub currency: Currency,
    /// The program's ledger to read, by name. Defaults to `core`.
    #[serde(default = "default_ledger")]
    pub ledger: String,
    pub user_data_128: UserData128,
}

/// Paging for `GET .../accounts/{id}/balances`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountBalancesQuery {
    pub after: Option<LedgerTimestamp>,
    pub reversed: Option<bool>,
    pub limit: Option<u32>,
}

/// An account's balances as of one of its transfers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalancePoint {
    pub timestamp: LedgerTimestamp,
    pub debits_pending: Amount,
    pub debits_posted: Amount,
    pub credits_pending: Amount,
    pub credits_posted: Amount,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ID: &str = "198d1132-b34e-4445-a5ca-2e0fe4a55e26";
    const ACCOUNT: &str = "00000000-0000-0000-0000-000000000001";

    fn spec(v: serde_json::Value) -> Result<TransferSpec, serde_json::Error> {
        serde_json::from_value(v)
    }

    #[test]
    fn a_transfer_is_tagged_by_type_and_unlinked_by_default() {
        let t = spec(json!({
            "type": "single", "id": ID, "debit": ACCOUNT, "credit": ACCOUNT,
            "amount": "5000", "code": 10,
        }))
        .unwrap();
        let TransferSpec::Single {
            linked,
            amount,
            user_data_128,
            user_data_64,
            ..
        } = t
        else {
            panic!("not a single")
        };
        assert!(!linked);
        assert_eq!(amount, Amount::new(5000));
        assert_eq!(user_data_128, UserData128::default());
        assert_eq!(user_data_64.get(), 0);
    }

    #[test]
    fn a_pending_transfer_must_say_when_it_expires() {
        let body = |extra: serde_json::Value| {
            let mut v = json!({
                "type": "pending", "id": ID, "debit": ACCOUNT, "credit": ACCOUNT,
                "amount": "1", "code": 1,
            });
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            spec(v)
        };
        assert!(body(json!({})).is_err());
        assert!(body(json!({"timeout_secs": 0})).is_ok());
        // A replacement has no default either.
        assert!(
            spec(json!({
                "type": "replace", "id": ID, "pending_id": ID, "next_id": ID, "amount": "1",
            }))
            .is_err()
        );
    }

    #[test]
    fn a_post_finalizes_unless_told_otherwise() {
        let post = spec(json!({"type": "post", "id": ID, "pending_id": ID})).unwrap();
        let TransferSpec::Post {
            finalize, amount, ..
        } = post
        else {
            panic!("not a post")
        };
        assert!(finalize);
        assert_eq!(amount, None);
    }

    #[test]
    fn user_data_is_a_uuid_a_decimal_string_and_a_number() {
        let t = spec(json!({
            "type": "void", "id": ID, "pending_id": ID, "linked": true,
            "user_data_128": ID, "user_data_64": "18446744073709551615", "user_data_32": 7,
        }))
        .unwrap();
        let TransferSpec::Void {
            linked,
            user_data_128,
            user_data_64,
            user_data_32,
            ..
        } = t
        else {
            panic!("not a void")
        };
        assert!(linked);
        assert_eq!(user_data_128.to_string(), ID);
        assert_eq!(user_data_64.get(), u64::MAX);
        assert_eq!(user_data_32, 7);
        // A JSON number cannot carry 64 bits.
        assert!(
            spec(json!({
                "type": "void", "id": ID, "pending_id": ID, "user_data_64": 5,
            }))
            .is_err()
        );
    }

    #[test]
    fn unknown_fields_and_kinds_are_rejected() {
        assert!(spec(json!({"type": "void", "id": ID, "pending_id": ID, "extra": 1})).is_err());
        assert!(spec(json!({"type": "close", "id": ID})).is_err());
        // The chain flag lives on the transfer, never on the request.
        assert!(
            serde_json::from_value::<CreateTransfersRequest>(json!({
                "currency": "USD", "linked": true, "transfers": [],
            }))
            .is_err()
        );
    }

    #[test]
    fn outcomes_carry_a_code_and_timestamps_are_strings() {
        let outcome = TransferOutcome {
            id: TransferId::new(1),
            status: OutcomeStatus::Rejected,
            timestamp: None,
            rejection: Some(Rejection {
                code: RejectionCode::LinkedEventChainOpen,
                message: "linked event chain open".into(),
            }),
            offset: None,
        };
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["status"], "rejected");
        assert_eq!(json["rejection"]["code"], "linked_event_chain_open");

        let created = TransferOutcome {
            timestamp: Some(LedgerTimestamp::new(u64::MAX)),
            ..outcome
        };
        let json = serde_json::to_value(&created).unwrap();
        assert_eq!(json["timestamp"], u64::MAX.to_string());
    }

    #[test]
    fn the_cash_leg_is_reported_only_when_there_is_one() {
        let outcome = |offset| TransferOutcome {
            id: TransferId::new(1),
            status: OutcomeStatus::Rejected,
            timestamp: None,
            rejection: Some(Rejection {
                code: RejectionCode::ExceedsCredits,
                message: "exceeds credits".into(),
            }),
            offset,
        };
        // Absent, it is not on the wire, so the answer is as it was before.
        assert!(
            serde_json::to_value(outcome(None))
                .unwrap()
                .get("offset")
                .is_none()
        );
        let with_leg = outcome(Some(OffsetOutcome {
            id: TransferId::new(2),
            status: OutcomeStatus::Rejected,
            timestamp: None,
            rejection: Some(Rejection {
                code: RejectionCode::ExceedsCredits,
                message: "exceeds credits".into(),
            }),
        }));
        let json = serde_json::to_value(&with_leg).unwrap();
        assert_eq!(json["offset"]["status"], "rejected");
        assert_eq!(json["offset"]["rejection"]["code"], "exceeds_credits");
        let back: TransferOutcome = serde_json::from_value(json).unwrap();
        assert_eq!(back, with_leg);
    }
}
