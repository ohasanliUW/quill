//! The JSON bodies of the HTTP API. Shared by the server and its clients, so
//! both sides agree on the wire format by construction.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    AccountId, AccountKind, AccountStatus, AccountType, Amount, Currency, ProgramId, SignedAmount,
    ValidationError,
    validation::{opaque_id, slug, text},
};

/// What to open. Internally tagged on `type`. There is no `control` variant:
/// control accounts are created by the server at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum OpenAccountRequest {
    /// The pooled custodial deposit at a sponsor bank.
    Fbo {
        currency: Currency,
        name: String,
        sponsor_bank: String,
        bank_account_number: String,
        account_holder_name: String,
        /// The program's ledger the deposit lives on, by name. See
        /// [`InternalSpec::ledger`].
        #[serde(default = "default_ledger")]
        ledger: String,
    },
    /// A customer's claim on a share of an FBO deposit. `external_ref` is the
    /// fintech's own id for the customer; Quill holds nothing more about them.
    CustomerClaim {
        currency: Currency,
        account_number: String,
        external_ref: String,
        custodial_account_id: AccountId,
    },
    Reserve(InternalSpec),
    Revenue(InternalSpec),
    Expense(InternalSpec),
    Suspense(InternalSpec),
    Settlement(InternalSpec),
    Equity(InternalSpec),
    Liability(InternalSpec),
}

impl OpenAccountRequest {
    pub fn currency(&self) -> Currency {
        match self {
            Self::Fbo { currency, .. } | Self::CustomerClaim { currency, .. } => *currency,
            Self::Reserve(s)
            | Self::Revenue(s)
            | Self::Expense(s)
            | Self::Suspense(s)
            | Self::Settlement(s)
            | Self::Equity(s)
            | Self::Liability(s) => s.currency,
        }
    }

    /// The account's name, if it has one: every account but a customer claim.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Fbo { name, .. } => Some(name),
            Self::CustomerClaim { .. } => None,
            Self::Reserve(s)
            | Self::Revenue(s)
            | Self::Expense(s)
            | Self::Suspense(s)
            | Self::Settlement(s)
            | Self::Equity(s)
            | Self::Liability(s) => Some(&s.name),
        }
    }

    /// The name of the program's ledger the account lives on. A claim is
    /// always on the core ledger.
    pub fn ledger_name(&self) -> &str {
        match self {
            Self::Fbo { ledger, .. } => ledger,
            Self::CustomerClaim { .. } => DEFAULT_LEDGER,
            Self::Reserve(s)
            | Self::Revenue(s)
            | Self::Expense(s)
            | Self::Suspense(s)
            | Self::Settlement(s)
            | Self::Equity(s)
            | Self::Liability(s) => &s.ledger,
        }
    }

    /// How the account pairs with cash, for the types that declare it.
    pub fn offset(&self) -> Option<&Offset> {
        match self {
            Self::Fbo { .. } | Self::CustomerClaim { .. } => None,
            Self::Reserve(s)
            | Self::Revenue(s)
            | Self::Expense(s)
            | Self::Suspense(s)
            | Self::Settlement(s)
            | Self::Equity(s)
            | Self::Liability(s) => s.offset.as_ref(),
        }
    }

    /// Rejects text the server would reject when opening the account. It
    /// cannot see what needs the database: whether a custodial account exists,
    /// or whether an offset names a cash account.
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Fbo {
                name,
                sponsor_bank,
                bank_account_number,
                account_holder_name,
                ledger,
                ..
            } => {
                text("name", name, 200)?;
                slug("ledger", ledger, 32, "-_")?;
                text("sponsor_bank", sponsor_bank, 200)?;
                text("bank_account_number", bank_account_number, 50)?;
                text("account_holder_name", account_holder_name, 100)?;
            }
            Self::CustomerClaim {
                account_number,
                external_ref,
                ..
            } => {
                opaque_id("account_number", account_number, 50)?;
                opaque_id("external_ref", external_ref, 200)?;
            }
            Self::Reserve(s)
            | Self::Revenue(s)
            | Self::Expense(s)
            | Self::Suspense(s)
            | Self::Settlement(s)
            | Self::Equity(s)
            | Self::Liability(s) => {
                text("name", &s.name, 200)?;
                slug("ledger", &s.ledger, 32, "-_")?;
            }
        }
        Ok(())
    }
}

/// The facts every other internal account needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalSpec {
    pub currency: Currency,
    /// Colon-delimited path, kind first: `revenue:fees:usd`. Unique within the program.
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// True for a physical account at the bank side, such as a reserve or
    /// settlement account the bank also holds. False (the default) for a book
    /// of our own, not held at the bank.
    #[serde(default)]
    pub is_program_account: bool,
    /// The program's ledger the account lives on, by name. The default is the
    /// program's own books, [`DEFAULT_LEDGER`]; any other name is a separate
    /// ledger of the same program, such as `external` for what banks and
    /// networks report. A transfer cannot cross ledgers.
    #[serde(default = "default_ledger")]
    pub ledger: String,
    /// How the account pairs with cash on a paired ledger. Required there,
    /// and refused anywhere else. See [`Offset`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<Offset>,
}

/// What an account on a paired ledger does when it moves.
///
/// A paired ledger keeps one rule: every movement on an account that is held
/// for someone (a customer claim, a loan, a payable) is matched, leg for leg,
/// by a movement on the cash account that backs it. Declare the pairing once,
/// on the account, and Quill books the cash leg of every transfer for you.
///
/// Written as a string: an account name, `none` or `self`. Account names
/// begin with their kind (`liabilities:funding:usd`), so neither word can
/// be one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Offset {
    /// The named account is this one's cash. Moving this account moves that
    /// one the same way: a debit here is a debit there. The target must
    /// declare itself `self`, and be declared before this account.
    Account(String),
    /// No cash moves with this account, such as a control that only marks an
    /// open item.
    Neutral,
    /// The account is cash: an offset target, or money held at the bank.
    Cash,
}

impl TryFrom<String> for Offset {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        match s.as_str() {
            "none" => Ok(Self::Neutral),
            "self" => Ok(Self::Cash),
            "" => Err("an offset is an account name, `none` or `self`".into()),
            _ => Ok(Self::Account(s)),
        }
    }
}

impl From<Offset> for String {
    fn from(o: Offset) -> String {
        match o {
            Offset::Account(name) => name,
            Offset::Neutral => "none".into(),
            Offset::Cash => "self".into(),
        }
    }
}

/// The ledger of an account that names none.
pub const DEFAULT_LEDGER: &str = "core";

fn default_ledger() -> String {
    DEFAULT_LEDGER.into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountView {
    pub id: AccountId,
    pub program_id: ProgramId,
    #[serde(rename = "type")]
    pub account_type: AccountType,
    pub kind: AccountKind,
    pub currency: Currency,
    pub status: AccountStatus,
    pub created_at: DateTime<Utc>,
    pub activated_at: Option<DateTime<Utc>>,
    pub frozen_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    pub details: AccountDetails,
}

/// The metadata that depends on what the account is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountDetails {
    Internal(InternalDetails),
    Customer(CustomerDetails),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalDetails {
    pub name: String,
    pub description: String,
    /// True for a physical account at the bank side (an FBO always is), false
    /// for a book of our own.
    pub is_program_account: bool,
    /// Present for an FBO account.
    pub custodial: Option<CustodialDetails>,
    /// Present for an account of a paired ledger. An FBO is always cash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<Offset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustodialDetails {
    pub sponsor_bank: String,
    pub bank_account_number: String,
    pub account_holder_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomerDetails {
    pub account_number: String,
    pub external_ref: String,
    pub custodial_account_id: AccountId,
}

/// Filters for `GET /v1/accounts`. All optional, combined with AND.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAccountsQuery {
    pub external_ref: Option<String>,
    pub account_number: Option<String>,
    #[serde(rename = "type")]
    pub account_type: Option<AccountType>,
    pub currency: Option<Currency>,
    pub status: Option<AccountStatus>,
    pub custodial_account_id: Option<AccountId>,
    /// Cursor: return accounts created after this one.
    pub after: Option<AccountId>,
    /// Page size. Defaults to 50, at most 200.
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T, C = AccountId> {
    pub data: Vec<T>,
    /// Pass as `after` to get the next page. `None` on the last page.
    pub next_cursor: Option<C>,
}

/// Body of freeze and unfreeze.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusChangeRequest {
    pub reason: String,
}

/// Body of close: the balance is swept to `sweep_to` first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseRequest {
    pub sweep_to: AccountId,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusChangeResponse {
    pub account: AccountView,
    /// False while the ledger has not confirmed the change. It is recorded and
    /// will be retried; the HTTP status is 202 until then.
    pub enforced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusChangeView {
    pub from_status: AccountStatus,
    pub to_status: AccountStatus,
    pub reason: String,
    pub requested_at: DateTime<Utc>,
    pub synced_at: Option<DateTime<Utc>>,
}

/// An account's balance as the ledger holds it, in minor units.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balance {
    pub account_id: AccountId,
    pub currency: Currency,
    pub debits_posted: Amount,
    pub credits_posted: Amount,
    pub debits_pending: Amount,
    pub credits_pending: Amount,
    /// Posted balance on the account's normal side: credits minus debits for a
    /// customer claim and for an FBO, debits minus credits for an asset such as
    /// a reserve. Negative only for accounts that may run negative, such as
    /// suspense.
    pub balance: SignedAmount,
    /// `balance` less what pending transfers have reserved to leave the account.
    pub available: SignedAmount,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    NotFound,
    Conflict,
    Unavailable,
    Internal,
}

/// Every non-2xx response carries this body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorDetail {
    pub code: ErrorCode,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn open_request_is_tagged_by_type() {
        let req: OpenAccountRequest = serde_json::from_value(json!({
            "type": "customer_claim",
            "currency": "USD",
            "account_number": "BO-1",
            "external_ref": "cust_1",
            "custodial_account_id": "00000000-0000-0000-0000-000000000001",
        }))
        .unwrap();
        assert!(matches!(req, OpenAccountRequest::CustomerClaim { .. }));

        let req: OpenAccountRequest = serde_json::from_value(json!({
            "type": "revenue", "currency": "EUR", "name": "revenue:fees:eur",
        }))
        .unwrap();
        assert_eq!(
            req,
            OpenAccountRequest::Revenue(InternalSpec {
                currency: Currency::Eur,
                name: "revenue:fees:eur".into(),
                description: String::new(),
                is_program_account: false,
                ledger: DEFAULT_LEDGER.into(),
                offset: None,
            })
        );
    }

    #[test]
    fn the_program_account_flag_defaults_to_false() {
        let spec = |extra: serde_json::Value| {
            let mut v = json!({"type": "reserve", "currency": "USD", "name": "r"});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<OpenAccountRequest>(v).unwrap()
        };
        let OpenAccountRequest::Reserve(s) = spec(json!({})) else {
            panic!()
        };
        assert!(!s.is_program_account);
        let OpenAccountRequest::Reserve(s) = spec(json!({"is_program_account": true})) else {
            panic!()
        };
        assert!(s.is_program_account);
    }

    #[test]
    fn an_fbo_takes_no_program_account_flag() {
        // It is always a program account, so the field does not exist for it.
        let fbo = json!({
            "type": "fbo", "currency": "USD", "name": "x", "sponsor_bank": "b",
            "bank_account_number": "1", "account_holder_name": "h",
            "is_program_account": true,
        });
        assert!(serde_json::from_value::<OpenAccountRequest>(fbo).is_err());
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let typo = json!({"type": "revenue", "currency": "USD", "name": "x", "descripton": "y"});
        assert!(serde_json::from_value::<OpenAccountRequest>(typo).is_err());
        let typo = json!({
            "type": "fbo", "currency": "USD", "name": "x", "sponsor_bank": "b",
            "bank_account_number": "1", "account_holder_name": "h", "extra": 1,
        });
        assert!(serde_json::from_value::<OpenAccountRequest>(typo).is_err());
    }

    #[test]
    fn control_accounts_cannot_be_requested() {
        let control = json!({"type": "control", "currency": "USD", "name": "x"});
        assert!(serde_json::from_value::<OpenAccountRequest>(control).is_err());
    }

    #[test]
    fn balance_amounts_are_strings() {
        let balance = Balance {
            account_id: AccountId::new(1),
            currency: Currency::Usd,
            debits_posted: Amount::new(u128::MAX),
            credits_posted: Amount::new(0),
            debits_pending: Amount::new(0),
            credits_pending: Amount::new(0),
            balance: SignedAmount::new(-1),
            available: SignedAmount::new(-1),
        };
        let json = serde_json::to_value(&balance).unwrap();
        assert_eq!(json["debits_posted"], u128::MAX.to_string());
        assert_eq!(json["balance"], "-1");
    }

    #[test]
    fn details_are_keyed_by_their_kind() {
        let details = AccountDetails::Customer(CustomerDetails {
            account_number: "BO-1".into(),
            external_ref: "c".into(),
            custodial_account_id: AccountId::new(1),
        });
        let json = serde_json::to_value(&details).unwrap();
        assert_eq!(json["customer"]["account_number"], "BO-1");
    }
}
