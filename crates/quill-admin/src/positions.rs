//! An account's balances as the ledger holds them.
//!
//! The same arithmetic as `AccountService::balance`, applied to a whole page of
//! accounts from one ledger request.

use std::collections::HashMap;

use quill_sdk::{AccountId, AccountKind, AccountType};
use quill_server::ledger::{BackendError, LedgerAccountState, LedgerBackend};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub debits_posted: u128,
    pub credits_posted: u128,
    pub debits_pending: u128,
    pub credits_pending: u128,
    /// Posted money on the account's normal side, less the other side.
    pub balance: i128,
    /// The balance less what pending transfers have reserved to leave.
    pub available: i128,
    pub closed: bool,
}

impl Position {
    /// `None` if the amounts do not fit a signed 128-bit number.
    pub fn of(account_type: AccountType, state: &LedgerAccountState) -> Option<Self> {
        let (normal, other, reserved) = match account_type.kind() {
            AccountKind::Asset | AccountKind::Expense => (
                state.debits_posted,
                state.credits_posted,
                state.credits_pending,
            ),
            AccountKind::Liability | AccountKind::Equity | AccountKind::Revenue => (
                state.credits_posted,
                state.debits_posted,
                state.debits_pending,
            ),
        };
        let balance = if normal >= other {
            i128::try_from(normal - other).ok()?
        } else {
            i128::try_from(other - normal).ok()?.checked_neg()?
        };
        let available = balance.checked_sub(i128::try_from(reserved).ok()?)?;
        Some(Self {
            debits_posted: state.debits_posted,
            credits_posted: state.credits_posted,
            debits_pending: state.debits_pending,
            credits_pending: state.credits_pending,
            balance,
            available,
            closed: state.is_closed(),
        })
    }
}

/// The ledger's state of each account it holds, by id. An account it does not
/// hold (one still `pending`) is absent. If the ledger cannot be reached the
/// answer is `None`, and the caller shows what it can without balances.
pub async fn lookup(
    ledger: &dyn LedgerBackend,
    ids: &[AccountId],
) -> Option<HashMap<AccountId, LedgerAccountState>> {
    if ids.is_empty() {
        return Some(HashMap::new());
    }
    match ledger.lookup_accounts(ids).await {
        Ok(states) => Some(states.into_iter().map(|s| (s.account.id, s)).collect()),
        Err(BackendError::Unavailable(why)) => {
            tracing::warn!(%why, "ledger unavailable; showing accounts without balances");
            None
        }
        Err(e) => {
            tracing::error!(error = %e, "ledger lookup failed; showing accounts without balances");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use quill_server::ledger::{AccountFlags, LedgerAccount};

    use super::*;

    fn state(
        dp: u128,
        cp: u128,
        dpend: u128,
        cpend: u128,
        flags: AccountFlags,
    ) -> LedgerAccountState {
        LedgerAccountState {
            account: LedgerAccount {
                id: AccountId::new(1),
                ledger: 1,
                code: 1,
                flags,
            },
            debits_posted: dp,
            credits_posted: cp,
            debits_pending: dpend,
            credits_pending: cpend,
        }
    }

    #[test]
    fn an_asset_grows_with_debits_and_reserves_credits() {
        let s = state(100, 30, 0, 20, AccountFlags::NONE);
        let p = Position::of(AccountType::Reserve, &s).unwrap();
        assert_eq!((p.balance, p.available), (70, 50));
    }

    #[test]
    fn the_fbo_grows_with_credits_like_the_claims_on_it() {
        let s = state(30, 100, 20, 0, AccountFlags::NONE);
        let p = Position::of(AccountType::Fbo, &s).unwrap();
        assert_eq!((p.balance, p.available), (70, 50));
    }

    #[test]
    fn a_liability_grows_with_credits_and_reserves_debits() {
        let s = state(30, 100, 20, 0, AccountFlags::NONE);
        let p = Position::of(AccountType::CustomerClaim, &s).unwrap();
        assert_eq!((p.balance, p.available), (70, 50));
    }

    #[test]
    fn a_suspense_account_may_be_negative() {
        let p = Position::of(
            AccountType::Suspense,
            &state(10, 40, 0, 0, AccountFlags::NONE),
        )
        .unwrap();
        assert_eq!(p.balance, -30);
    }

    #[test]
    fn the_closed_flag_is_reported() {
        let p = Position::of(AccountType::Fbo, &state(0, 0, 0, 0, AccountFlags::CLOSED)).unwrap();
        assert!(p.closed);
    }

    #[test]
    fn amounts_beyond_i128_are_refused() {
        let s = state(u128::MAX, 0, 0, 0, AccountFlags::NONE);
        assert!(Position::of(AccountType::Fbo, &s).is_none());
    }
}
