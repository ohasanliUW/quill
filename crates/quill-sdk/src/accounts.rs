use serde::{Deserialize, Serialize};

/// Accounting category, which fixes the normal balance side (book App. A).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "account_kind", rename_all = "snake_case")
)]
pub enum AccountKind {
    Asset,
    Liability,
    Equity,
    Revenue,
    Expense,
}

/// What an account is for. Internal accounts are the fintech's own books; a
/// `CustomerClaim` is a customer's claim on a share of an `Fbo` deposit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "account_type", rename_all = "snake_case")
)]
pub enum AccountType {
    /// The pooled custodial deposit at the sponsor bank, held for benefit of customers.
    /// Credit-normal, like the bank's own view of a deposit and a BAI2 credit line: money
    /// in is a credit, and its balance is the sum of the claims on it. It cannot be overdrawn.
    Fbo,
    CustomerClaim,
    /// Funds the fintech sets aside at the bank.
    Reserve,
    Revenue,
    Expense,
    /// Holds in-flight or unexplained amounts; negative by design.
    Suspense,
    /// In-flight settlement with a rail or processor.
    Settlement,
    Equity,
    /// A liability of our own, such as an amount owed to the card network.
    /// Customer claims are liabilities too, but have their own type.
    Liability,
    /// Zero-amount counterparty for freeze transfers. One per currency.
    Control,
}

impl AccountType {
    pub const ALL: [Self; 10] = [
        Self::Fbo,
        Self::CustomerClaim,
        Self::Reserve,
        Self::Revenue,
        Self::Expense,
        Self::Suspense,
        Self::Settlement,
        Self::Equity,
        Self::Liability,
        Self::Control,
    ];

    pub const fn kind(self) -> AccountKind {
        match self {
            Self::Reserve | Self::Suspense | Self::Settlement => AccountKind::Asset,
            Self::Fbo | Self::CustomerClaim | Self::Liability => AccountKind::Liability,
            Self::Revenue => AccountKind::Revenue,
            Self::Expense => AccountKind::Expense,
            Self::Equity | Self::Control => AccountKind::Equity,
        }
    }

    /// True for accounts the fintech holds itself, as opposed to customer claims.
    pub const fn is_internal(self) -> bool {
        !matches!(self, Self::CustomerClaim)
    }
}

/// Lifecycle: `pending → active ⇄ frozen → closed`. `closed` is terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(type_name = "account_status", rename_all = "snake_case")
)]
pub enum AccountStatus {
    /// Staged in Postgres; not yet confirmed in the ledger. Cannot transact.
    Pending,
    Active,
    /// Blocked in the ledger; reversible. Only customer claims can be frozen.
    Frozen,
    Closed,
}

impl AccountStatus {
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Pending, Self::Active)
                | (Self::Active, Self::Frozen | Self::Closed)
                | (Self::Frozen, Self::Active | Self::Closed)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_snake_case() {
        let json = serde_json::to_string(&AccountType::CustomerClaim).unwrap();
        assert_eq!(json, "\"customer_claim\"");
    }

    #[test]
    fn claims_and_the_fbo_are_credit_normal() {
        assert_eq!(AccountType::CustomerClaim.kind(), AccountKind::Liability);
        assert_eq!(AccountType::Fbo.kind(), AccountKind::Liability);
        assert_eq!(AccountType::Reserve.kind(), AccountKind::Asset);
        assert_eq!(AccountType::Liability.kind(), AccountKind::Liability);
        assert!(AccountType::ALL.iter().filter(|t| !t.is_internal()).count() == 1);
    }

    #[test]
    fn lifecycle_transitions() {
        use AccountStatus::*;
        let all = [Pending, Active, Frozen, Closed];
        let allowed = [
            (Pending, Active),
            (Active, Frozen),
            (Active, Closed),
            (Frozen, Active),
            (Frozen, Closed),
        ];
        for from in all {
            for to in all {
                assert_eq!(
                    from.can_transition_to(to),
                    allowed.contains(&(from, to)),
                    "{from:?} -> {to:?}"
                );
            }
        }
    }
}
