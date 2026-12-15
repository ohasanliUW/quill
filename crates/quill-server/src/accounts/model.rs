use chrono::{DateTime, Utc};
use quill_sdk::{
    AccountDetails, AccountId, AccountKind, AccountStatus, AccountType, Currency, CustodialDetails,
    CustomerDetails, DEFAULT_LEDGER, InternalDetails, Offset, OpenAccountRequest, ProgramId,
    TransferId,
};
use sqlx::FromRow;
use uuid::Uuid;

use crate::ledger::{AccountFlags, LedgerAccount, NormalSide};

/// The TigerBeetle `code` of an account type. TigerBeetle gives codes no
/// meaning; these categorise accounts for a reader of a report.
pub const fn tb_code(account_type: AccountType) -> u16 {
    match account_type {
        AccountType::Fbo => 1,
        AccountType::CustomerClaim => 2,
        AccountType::Reserve => 3,
        AccountType::Revenue => 4,
        AccountType::Expense => 5,
        AccountType::Suspense => 6,
        AccountType::Settlement => 7,
        AccountType::Equity => 8,
        AccountType::Control => 9,
        AccountType::Liability => 10,
    }
}

/// The account type a TigerBeetle `code` stands for: the inverse of [`tb_code`].
/// Lets a ledger-only read, such as a balance, learn what an account is.
pub fn type_for_code(code: u16) -> Option<AccountType> {
    AccountType::ALL.into_iter().find(|t| tb_code(*t) == code)
}

/// The TigerBeetle flags an account of this type is created with.
///
/// A claim cannot be overdrawn, and neither can the deposit that its claims
/// are on (credit-normal, like the claim) or the reserve (an asset). Suspense
/// accounts are negative by design, so they carry no limit. Every account keeps history, so its balance can always be proven at
/// a point in time.
pub const fn tb_flags(account_type: AccountType) -> AccountFlags {
    use AccountFlags as F;
    match account_type {
        AccountType::Fbo => F::DEBITS_MUST_NOT_EXCEED_CREDITS.union(F::HISTORY),
        AccountType::CustomerClaim => F::DEBITS_MUST_NOT_EXCEED_CREDITS.union(F::HISTORY),
        AccountType::Reserve => F::CREDITS_MUST_NOT_EXCEED_DEBITS.union(F::HISTORY),
        AccountType::Revenue
        | AccountType::Expense
        | AccountType::Suspense
        | AccountType::Settlement
        | AccountType::Equity
        | AccountType::Liability
        | AccountType::Control => F::HISTORY,
    }
}

/// Assets and expenses grow with debits; everything else grows with credits.
pub const fn normal_side(kind: AccountKind) -> NormalSide {
    match kind {
        AccountKind::Asset | AccountKind::Expense => NormalSide::Debit,
        AccountKind::Liability | AccountKind::Equity | AccountKind::Revenue => NormalSide::Credit,
    }
}

/// How an account of a paired ledger moves with cash, as stored: see
/// [`quill_sdk::Offset`]. A customer claim is a member of its custodial
/// account, and an FBO is always cash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Held for someone. Whatever moves it moves `cash` the same way.
    Member { cash: AccountId },
    /// Moves no cash.
    Neutral,
    /// Is cash.
    Cash,
}

/// One row of the role query, [`super::repo::roles`].
#[derive(FromRow)]
pub(super) struct RoleRow {
    id: Uuid,
    #[sqlx(rename = "type")]
    account_type: AccountType,
    offset_kind: Option<String>,
    offset_account_id: Option<Uuid>,
    custodial_account_id: Option<Uuid>,
}

impl RoleRow {
    pub(super) fn into_role(self) -> (AccountId, Role) {
        let role = match (
            self.account_type,
            self.offset_kind.as_deref(),
            self.offset_account_id.or(self.custodial_account_id),
        ) {
            (AccountType::Fbo, ..) | (_, Some("self"), _) => Role::Cash,
            (AccountType::CustomerClaim, _, Some(cash)) | (_, Some("account"), Some(cash)) => {
                Role::Member {
                    cash: AccountId::from_uuid(cash),
                }
            }
            // A control, or an account of a ledger that is not paired.
            _ => Role::Neutral,
        };
        (AccountId::from_uuid(self.id), role)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: AccountId,
    pub account_type: AccountType,
    pub kind: AccountKind,
    pub currency: Currency,
    pub tb_ledger: u32,
    pub tb_code: u16,
    pub tb_flags: AccountFlags,
    /// The program that owns the account. Control accounts belong to one too.
    pub program_id: ProgramId,
    pub status: AccountStatus,
    pub created_at: DateTime<Utc>,
    pub activated_at: Option<DateTime<Utc>>,
    pub frozen_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    pub tb_closing_transfer_id: Option<TransferId>,
}

impl Account {
    /// The account as the ledger must hold it.
    pub fn to_ledger(&self) -> LedgerAccount {
        LedgerAccount {
            id: self.id,
            ledger: self.tb_ledger,
            code: self.tb_code,
            flags: self.tb_flags,
        }
    }
}

#[derive(FromRow)]
pub(super) struct AccountRow {
    id: Uuid,
    #[sqlx(rename = "type")]
    account_type: AccountType,
    kind: AccountKind,
    currency: Currency,
    tb_ledger: i32,
    tb_code: i16,
    tb_flags: i16,
    program_id: ProgramId,
    status: AccountStatus,
    created_at: DateTime<Utc>,
    activated_at: Option<DateTime<Utc>>,
    frozen_at: Option<DateTime<Utc>>,
    closed_at: Option<DateTime<Utc>>,
    tb_closing_transfer_id: Option<Uuid>,
}

impl From<AccountRow> for Account {
    fn from(r: AccountRow) -> Self {
        Self {
            id: AccountId::from_uuid(r.id),
            account_type: r.account_type,
            kind: r.kind,
            currency: r.currency,
            // The columns are range-checked above zero by the schema.
            tb_ledger: r.tb_ledger.unsigned_abs(),
            tb_code: r.tb_code.unsigned_abs(),
            tb_flags: AccountFlags(r.tb_flags.unsigned_abs()),
            program_id: r.program_id,
            status: r.status,
            created_at: r.created_at,
            activated_at: r.activated_at,
            frozen_at: r.frozen_at,
            closed_at: r.closed_at,
            tb_closing_transfer_id: r.tb_closing_transfer_id.map(TransferId::from_uuid),
        }
    }
}

/// An account together with the metadata of its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecord {
    pub account: Account,
    pub details: AccountDetails,
}

/// Filters for listing accounts. All optional, combined with AND.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountFilter {
    pub external_ref: Option<String>,
    pub account_number: Option<String>,
    pub account_type: Option<AccountType>,
    pub currency: Option<Currency>,
    pub status: Option<AccountStatus>,
    pub custodial_account_id: Option<AccountId>,
    /// Leave out customer claims. For readers that show the fintech's own books.
    pub internal_only: bool,
    pub after: Option<AccountId>,
}

/// An account row joined with whichever detail tables apply to it.
#[derive(FromRow)]
pub(super) struct RecordRow {
    #[sqlx(flatten)]
    account: AccountRow,
    name: Option<String>,
    description: Option<String>,
    is_program_account: Option<bool>,
    sponsor_bank: Option<String>,
    bank_account_number: Option<String>,
    account_holder_name: Option<String>,
    account_number: Option<String>,
    external_ref: Option<String>,
    custodial_account_id: Option<Uuid>,
    offset_kind: Option<String>,
    offset_name: Option<String>,
}

impl TryFrom<RecordRow> for AccountRecord {
    type Error = sqlx::Error;

    fn try_from(r: RecordRow) -> Result<Self, Self::Error> {
        let details = match (
            r.account_number,
            r.external_ref,
            r.custodial_account_id,
            r.name,
        ) {
            (Some(account_number), Some(external_ref), Some(custodial), _) => {
                AccountDetails::Customer(CustomerDetails {
                    account_number,
                    external_ref,
                    custodial_account_id: AccountId::from_uuid(custodial),
                })
            }
            (_, _, _, Some(name)) => AccountDetails::Internal(InternalDetails {
                name,
                description: r.description.unwrap_or_default(),
                // Written with every internal row, so the fallback is never used.
                is_program_account: r.is_program_account.unwrap_or(false),
                custodial: match (r.sponsor_bank, r.bank_account_number, r.account_holder_name) {
                    (Some(sponsor_bank), Some(bank_account_number), Some(account_holder_name)) => {
                        Some(CustodialDetails {
                            sponsor_bank,
                            bank_account_number,
                            account_holder_name,
                        })
                    }
                    _ => None,
                },
                offset: match (r.offset_kind.as_deref(), r.offset_name) {
                    (Some("account"), Some(name)) => Some(Offset::Account(name)),
                    (Some("none"), _) => Some(Offset::Neutral),
                    (Some("self"), _) => Some(Offset::Cash),
                    _ => None,
                },
            }),
            // Both rows are written in the transaction that creates the account.
            _ => return Err(sqlx::Error::Protocol("account has no details row".into())),
        };
        Ok(Self {
            account: r.account.into(),
            details,
        })
    }
}

impl NewAccount {
    /// Does an account that already exists hold exactly what this asks for?
    /// Decides whether a repeated request is a replay or a clash.
    pub fn matches(&self, existing: &AccountRecord) -> bool {
        let account = &existing.account;
        if account.account_type != self.account_type() || account.currency != self.currency() {
            return false;
        }
        match (self, &existing.details) {
            (
                Self::Fbo {
                    name,
                    sponsor_bank,
                    bank_account_number,
                    account_holder_name,
                    ..
                },
                AccountDetails::Internal(d),
            ) => {
                d.name == *name
                    && d.is_program_account
                    && d.offset.is_none()
                    && d.custodial.as_ref().is_some_and(|c| {
                        c.sponsor_bank == *sponsor_bank
                            && c.bank_account_number == *bank_account_number
                            && c.account_holder_name == *account_holder_name
                    })
            }
            (
                Self::CustomerClaim {
                    account_number,
                    external_ref,
                    custodial_account_id,
                    ..
                },
                AccountDetails::Customer(d),
            ) => {
                d.account_number == *account_number
                    && d.external_ref == *external_ref
                    && d.custodial_account_id == *custodial_account_id
            }
            (
                Self::Internal {
                    name,
                    description,
                    is_program_account,
                    offset,
                    ..
                },
                AccountDetails::Internal(d),
            ) => {
                d.name == *name
                    && d.description == *description
                    && d.is_program_account == *is_program_account
                    && d.offset == *offset
                    && d.custodial.is_none()
            }
            _ => false,
        }
    }
}

impl From<OpenAccountRequest> for NewAccount {
    fn from(request: OpenAccountRequest) -> Self {
        use OpenAccountRequest as R;
        let internal = |account_type, spec: quill_sdk::InternalSpec| Self::Internal {
            account_type,
            currency: spec.currency,
            name: spec.name,
            description: spec.description,
            is_program_account: spec.is_program_account,
            ledger: spec.ledger,
            offset: spec.offset,
        };
        match request {
            R::Fbo {
                currency,
                name,
                sponsor_bank,
                bank_account_number,
                account_holder_name,
                ledger,
            } => Self::Fbo {
                currency,
                name,
                sponsor_bank,
                bank_account_number,
                account_holder_name,
                ledger,
            },
            R::CustomerClaim {
                currency,
                account_number,
                external_ref,
                custodial_account_id,
            } => Self::CustomerClaim {
                currency,
                account_number,
                external_ref,
                custodial_account_id,
            },
            R::Reserve(s) => internal(AccountType::Reserve, s),
            R::Revenue(s) => internal(AccountType::Revenue, s),
            R::Expense(s) => internal(AccountType::Expense, s),
            R::Suspense(s) => internal(AccountType::Suspense, s),
            R::Settlement(s) => internal(AccountType::Settlement, s),
            R::Equity(s) => internal(AccountType::Equity, s),
            R::Liability(s) => internal(AccountType::Liability, s),
        }
    }
}

/// What to open. Each variant carries exactly the facts its account needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewAccount {
    /// The pooled custodial deposit at a sponsor bank.
    Fbo {
        currency: Currency,
        name: String,
        sponsor_bank: String,
        bank_account_number: String,
        account_holder_name: String,
        /// See [`quill_sdk::InternalSpec::ledger`].
        ledger: String,
    },
    /// A customer's claim on a share of an FBO deposit. Quill holds no identity
    /// for the customer: `external_ref` is the fintech's own id for them.
    CustomerClaim {
        currency: Currency,
        account_number: String,
        external_ref: String,
        custodial_account_id: AccountId,
    },
    /// Any other account the fintech holds itself.
    Internal {
        account_type: AccountType,
        currency: Currency,
        name: String,
        description: String,
        /// A physical account at the bank side (true), or only a book of ours.
        /// An FBO is always the former and has no field for it.
        is_program_account: bool,
        /// The program's ledger the account lives on, by name.
        ledger: String,
        /// How the account pairs with cash. Required on a paired ledger and
        /// refused on any other, which [`AccountService`](super::service::AccountService)
        /// checks: whether a ledger is paired is not known here.
        offset: Option<Offset>,
    },
}

pub use quill_sdk::ValidationError;
use quill_sdk::validation::{opaque_id, slug, text};

impl NewAccount {
    pub fn account_type(&self) -> AccountType {
        match self {
            Self::Fbo { .. } => AccountType::Fbo,
            Self::CustomerClaim { .. } => AccountType::CustomerClaim,
            Self::Internal { account_type, .. } => *account_type,
        }
    }

    /// The name of the program's ledger the account lives on. Only internal
    /// accounts can live elsewhere than `core`.
    pub fn ledger_name(&self) -> &str {
        match self {
            Self::Fbo { ledger, .. } | Self::Internal { ledger, .. } => ledger,
            Self::CustomerClaim { .. } => DEFAULT_LEDGER,
        }
    }

    pub fn currency(&self) -> Currency {
        match self {
            Self::Fbo { currency, .. }
            | Self::CustomerClaim { currency, .. }
            | Self::Internal { currency, .. } => *currency,
        }
    }

    /// Rejects input the schema would only reject later, with a clearer message.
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
            Self::Internal {
                account_type,
                name,
                ledger,
                ..
            } => {
                if matches!(account_type, AccountType::Fbo | AccountType::CustomerClaim) {
                    return Err(ValidationError(format!(
                        "{account_type:?} accounts have their own constructor"
                    )));
                }
                text("name", name, 200)?;
                slug("ledger", ledger, 32, "-_")?;
            }
        }
        Ok(())
    }
}

/// One row of `account_status_changes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusChangeRecord {
    pub id: Uuid,
    pub account_id: AccountId,
    pub from_status: AccountStatus,
    pub to_status: AccountStatus,
    pub reason: String,
    pub tb_transfer_id: TransferId,
    pub tb_pending_id: Option<TransferId>,
    pub sweep_to: Option<AccountId>,
    pub tb_sweep_transfer_id: Option<TransferId>,
    pub requested_at: DateTime<Utc>,
    pub tb_synced_at: Option<DateTime<Utc>>,
}

#[derive(FromRow)]
pub(super) struct StatusChangeRow {
    id: Uuid,
    account_id: Uuid,
    from_status: AccountStatus,
    to_status: AccountStatus,
    reason: String,
    tb_transfer_id: Uuid,
    tb_pending_id: Option<Uuid>,
    sweep_to: Option<Uuid>,
    tb_sweep_transfer_id: Option<Uuid>,
    requested_at: DateTime<Utc>,
    tb_synced_at: Option<DateTime<Utc>>,
}

impl From<StatusChangeRow> for StatusChangeRecord {
    fn from(r: StatusChangeRow) -> Self {
        Self {
            id: r.id,
            account_id: AccountId::from_uuid(r.account_id),
            from_status: r.from_status,
            to_status: r.to_status,
            reason: r.reason,
            tb_transfer_id: TransferId::from_uuid(r.tb_transfer_id),
            tb_pending_id: r.tb_pending_id.map(TransferId::from_uuid),
            sweep_to: r.sweep_to.map(AccountId::from_uuid),
            tb_sweep_transfer_id: r.tb_sweep_transfer_id.map(TransferId::from_uuid),
            requested_at: r.requested_at,
            tb_synced_at: r.tb_synced_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_is_defined_for_every_type_and_codes_are_unique() {
        let mut codes: Vec<u16> = AccountType::ALL.iter().map(|t| tb_code(*t)).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), AccountType::ALL.len());
    }

    #[test]
    fn claims_and_deposits_cannot_be_overdrawn_but_suspense_can() {
        assert!(
            tb_flags(AccountType::CustomerClaim)
                .contains(AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS)
        );
        assert!(tb_flags(AccountType::Fbo).contains(AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS));
        assert!(
            tb_flags(AccountType::Reserve).contains(AccountFlags::CREDITS_MUST_NOT_EXCEED_DEBITS)
        );
        let suspense = tb_flags(AccountType::Suspense);
        assert!(!suspense.contains(AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS));
        assert!(!suspense.contains(AccountFlags::CREDITS_MUST_NOT_EXCEED_DEBITS));
        // The closed flag is set by the ledger, never at creation.
        assert!(
            AccountType::ALL
                .iter()
                .all(|t| !tb_flags(*t).contains(AccountFlags::CLOSED))
        );
    }

    #[test]
    fn every_internal_account_keeps_history() {
        for t in AccountType::ALL.into_iter().filter(|t| t.is_internal()) {
            assert!(tb_flags(t).contains(AccountFlags::HISTORY), "{t:?}");
        }
    }

    #[test]
    fn limits_sit_on_the_side_that_cannot_run_out() {
        for t in AccountType::ALL {
            let flags = tb_flags(t);
            match normal_side(t.kind()) {
                NormalSide::Credit => assert!(
                    !flags.contains(AccountFlags::CREDITS_MUST_NOT_EXCEED_DEBITS),
                    "{t:?}"
                ),
                NormalSide::Debit => assert!(
                    !flags.contains(AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS),
                    "{t:?}"
                ),
            }
        }
    }

    #[test]
    fn code_maps_back_to_its_type() {
        for t in AccountType::ALL {
            assert_eq!(type_for_code(tb_code(t)), Some(t));
        }
        assert_eq!(type_for_code(0), None);
    }

    fn claim(account_number: &str) -> NewAccount {
        NewAccount::CustomerClaim {
            currency: Currency::Usd,
            account_number: account_number.into(),
            external_ref: "cust_1".into(),
            custodial_account_id: AccountId::new(1),
        }
    }

    #[test]
    fn customer_references_must_look_like_ids_not_names_or_emails() {
        for ok in [
            "cust_42",
            "BO-1",
            "0199f3c2-8d1e-7a40",
            "urn:acme:cust:42",
            "a.b",
        ] {
            assert!(claim(ok).validate().is_ok(), "{ok}");
        }
        for bad in [
            "Jane Doe",
            "jane@example.com",
            "+1 555 0100",
            "o'brien",
            "é",
            "",
        ] {
            assert!(claim(bad).validate().is_err(), "{bad:?} as account number");
            let as_ref = NewAccount::CustomerClaim {
                currency: Currency::Usd,
                account_number: "BO-1".into(),
                external_ref: bad.into(),
                custodial_account_id: AccountId::new(1),
            };
            assert!(as_ref.validate().is_err(), "{bad:?} as external_ref");
        }
    }

    #[test]
    fn validation_rejects_bad_input() {
        assert!(claim("BO-1").validate().is_ok());
        assert!(claim("  ").validate().is_err());
        assert!(claim(&"x".repeat(51)).validate().is_err());
        let internal_fbo = NewAccount::Internal {
            account_type: AccountType::Fbo,
            currency: Currency::Usd,
            name: "x".into(),
            description: String::new(),
            is_program_account: false,
            ledger: DEFAULT_LEDGER.into(),
            offset: None,
        };
        assert!(internal_fbo.validate().is_err());
    }

    /// The build script checks program files with `OpenAccountRequest::validate`
    /// and the server opens accounts with `NewAccount::validate`. They share
    /// their rules, and this keeps their lists of fields from drifting apart.
    #[test]
    fn a_program_file_check_and_opening_an_account_agree() {
        use quill_sdk::InternalSpec;
        let spec = |name: &str, ledger: &str| InternalSpec {
            currency: Currency::Usd,
            name: name.into(),
            description: String::new(),
            is_program_account: false,
            ledger: ledger.into(),
            offset: None,
        };
        let fbo = |name: &str, bank: &str, holder: &str| OpenAccountRequest::Fbo {
            currency: Currency::Usd,
            name: name.into(),
            sponsor_bank: "Bank".into(),
            bank_account_number: bank.into(),
            account_holder_name: holder.into(),
            ledger: DEFAULT_LEDGER.into(),
        };
        let requests = [
            OpenAccountRequest::Liability(spec("liabilities:x:usd", "core")),
            OpenAccountRequest::Liability(spec("  ", "core")),
            OpenAccountRequest::Equity(spec("equity:x:usd", "Bank")),
            OpenAccountRequest::Revenue(spec(&"x".repeat(201), "core")),
            fbo("liabilities:fbo:usd", "123", "Holder"),
            fbo("liabilities:fbo:usd", &"9".repeat(51), "Holder"),
            fbo("liabilities:fbo:usd", "123", " "),
            OpenAccountRequest::CustomerClaim {
                currency: Currency::Usd,
                account_number: "BO-1".into(),
                external_ref: "jane@example.com".into(),
                custodial_account_id: AccountId::new(1),
            },
        ];
        for request in requests {
            assert_eq!(
                request.validate().is_ok(),
                NewAccount::from(request.clone()).validate().is_ok(),
                "{request:?}"
            );
        }
    }
}
