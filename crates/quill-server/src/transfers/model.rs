use std::collections::HashSet;

use quill_sdk::{AccountId, Amount, TransferId};

use super::service::TransferError;
use crate::accounts::model::Role;
use crate::ledger::{
    CODE_CLOSE, CODE_FREEZE, CODE_SWEEP, LedgerTransfer, LedgerTransferState, Side, TransferFlags,
};

/// Caller-defined identifiers stored with a transfer, which can be filtered on
/// later. Zero means unset; on a post or void, unset inherits from the pending
/// transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UserData {
    pub u128: u128,
    pub u64: u64,
    pub u32: u32,
}

/// What a post does with the part of a pending transfer it does not settle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Finalize {
    /// The rest is released and the authorization is over. This is how
    /// TigerBeetle posts, and the default.
    #[default]
    Yes,
    /// The rest stays reserved, so more clearings can follow. TigerBeetle
    /// cannot post against a pending transfer twice, so the post is chained
    /// with a new pending transfer for the rest, which gets `next_id` and
    /// expires after `timeout_secs` (0 never). The timeout is the caller's to
    /// give: nothing is inherited from the pending transfer. A post that
    /// settles all of it leaves no rest and finalizes whatever this says.
    ///
    /// The pending transfer must carry a `user_data_128` reference, and the
    /// new one carries it too: that is how [`active_pending`] finds it after
    /// its id has changed.
    No {
        next_id: TransferId,
        timeout_secs: u32,
    },
}

/// A transfer a caller asks for. The id is required and is the idempotency key:
/// asking again with the same id and fields changes nothing, and with other
/// fields is a conflict. The caller makes it, so that no service has to wait
/// for one: [`TransferId::generate`] makes a fresh one, and
/// [`TransferId::try_from_uuid`] derives one from an id the caller already
/// has, such as a card processor's transaction token. Zero and the maximum are
/// refused.
///
/// Chains follow TigerBeetle: a request with `linked` set is chained to the one
/// after it, and the first request without it ends the chain. A chain lands
/// whole or not at all, and a request that is not linked and follows no linked
/// one stands alone. The last request of a batch cannot be linked. A request
/// that takes two transfers to carry out keeps both inside the chain.
///
/// Closing and imported transfers are not offered. Closing an account is a
/// status change, which the account service owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferRequest {
    /// Moves `amount` from `debit` to `credit` at once. With `balancing`, moves
    /// up to `amount`, as much as the account on that side allows.
    Single {
        id: TransferId,
        /// The next request is part of this one's chain. See [`TransferRequest`].
        linked: bool,
        debit: AccountId,
        credit: AccountId,
        amount: Amount,
        code: u16,
        user_data: UserData,
        balancing: Option<Side>,
    },
    /// Reserves `amount` without moving it, until it is posted or voided. A
    /// `timeout_secs` above zero voids it automatically after that long.
    Pending {
        id: TransferId,
        /// The next request is part of this one's chain. See [`TransferRequest`].
        linked: bool,
        debit: AccountId,
        credit: AccountId,
        amount: Amount,
        code: u16,
        user_data: UserData,
        timeout_secs: u32,
        balancing: Option<Side>,
    },
    /// Settles a pending transfer, for `amount` or if `None` all of it. What
    /// becomes of the rest of a partial post is up to `finalize`.
    Post {
        id: TransferId,
        /// The next request is part of this one's chain. See [`TransferRequest`].
        linked: bool,
        pending_id: TransferId,
        amount: Option<Amount>,
        user_data: UserData,
        finalize: Finalize,
    },
    /// An incremental authorization: the pending transfer is replaced by a new
    /// one for `amount`, the new total and not the increase. The void and the
    /// new hold are chained, so the old reservation is never released without
    /// the new one being booked, and the reference never has two open or none.
    /// The new hold expires after `timeout_secs` (0 never), and takes its
    /// accounts, code and `user_data_*` from the one it replaces.
    ///
    /// `id` is the id of the void. Like [`Finalize::No`], it needs the pending
    /// transfer to carry a `user_data_128` reference.
    Replace {
        id: TransferId,
        /// The next request is part of this one's chain. See [`TransferRequest`].
        linked: bool,
        pending_id: TransferId,
        next_id: TransferId,
        amount: Amount,
        timeout_secs: u32,
    },
    /// Releases a pending transfer.
    Void {
        id: TransferId,
        /// The next request is part of this one's chain. See [`TransferRequest`].
        linked: bool,
        pending_id: TransferId,
        user_data: UserData,
    },
}

impl TransferRequest {
    pub fn id(&self) -> TransferId {
        match *self {
            Self::Single { id, .. }
            | Self::Pending { id, .. }
            | Self::Post { id, .. }
            | Self::Replace { id, .. }
            | Self::Void { id, .. } => id,
        }
    }

    /// This request chained to the next one, or not.
    #[must_use]
    pub fn with_linked(mut self, value: bool) -> Self {
        match &mut self {
            Self::Single { linked, .. }
            | Self::Pending { linked, .. }
            | Self::Post { linked, .. }
            | Self::Replace { linked, .. }
            | Self::Void { linked, .. } => *linked = value,
        }
        self
    }

    pub fn linked(&self) -> bool {
        match *self {
            Self::Single { linked, .. }
            | Self::Pending { linked, .. }
            | Self::Post { linked, .. }
            | Self::Replace { linked, .. }
            | Self::Void { linked, .. } => linked,
        }
    }

    /// The pending transfer a post or void names.
    fn pending_id(&self) -> Option<TransferId> {
        match *self {
            Self::Post { pending_id, .. }
            | Self::Replace { pending_id, .. }
            | Self::Void { pending_id, .. } => Some(pending_id),
            Self::Single { .. } | Self::Pending { .. } => None,
        }
    }

    /// The pending transfer to read before the request can be lowered: a post
    /// that keeps the rest reserved, and a replacement, build a new hold from
    /// the accounts, code and amount of the one they act on.
    pub(super) fn reads_pending(&self) -> Option<TransferId> {
        match *self {
            Self::Post {
                pending_id,
                finalize: Finalize::No { .. },
                ..
            }
            | Self::Replace { pending_id, .. } => Some(pending_id),
            _ => None,
        }
    }

    /// The accounts the request names. A post or void names none: they come
    /// from the pending transfer.
    pub(super) fn accounts(&self) -> Option<[AccountId; 2]> {
        match *self {
            Self::Single { debit, credit, .. } | Self::Pending { debit, credit, .. } => {
                Some([debit, credit])
            }
            Self::Post { .. } | Self::Replace { .. } | Self::Void { .. } => None,
        }
    }

    /// The transfer to submit, on `ledger`. Every transfer carries the ledger,
    /// posts and voids too, so that TigerBeetle refuses a pending transfer or
    /// an account of another program or currency.
    pub(super) fn lower(&self, ledger: u32) -> Result<LedgerTransfer, TransferError> {
        self.lower_unchained(ledger).map(|t| self.chained(t))
    }

    /// `t` with the chain flag this request asks for.
    fn chained(&self, t: LedgerTransfer) -> LedgerTransfer {
        if self.linked() {
            LedgerTransfer {
                flags: t.flags.union(TransferFlags::LINKED),
                ..t
            }
        } else {
            t
        }
    }

    fn lower_unchained(&self, ledger: u32) -> Result<LedgerTransfer, TransferError> {
        let invalid = |why: &str| {
            Err(TransferError::Invalid(format!(
                "transfer {}: {why}",
                self.id()
            )))
        };
        for id in std::iter::once(self.id()).chain(self.pending_id()) {
            if !id.is_valid() {
                return invalid("ids must be neither zero nor the maximum");
            }
        }
        let base = LedgerTransfer {
            id: self.id(),
            ledger,
            ..LedgerTransfer::default()
        };
        match *self {
            Self::Single {
                debit,
                credit,
                amount,
                code,
                user_data,
                balancing,
                ..
            }
            | Self::Pending {
                debit,
                credit,
                amount,
                code,
                user_data,
                balancing,
                ..
            } => {
                if code == 0 || [CODE_FREEZE, CODE_SWEEP, CODE_CLOSE].contains(&code) {
                    return invalid("code must be set, and not one the server uses itself");
                }
                if amount.get() == 0 && balancing.is_none() {
                    return invalid("amount must be above zero");
                }
                if amount.get() == u128::MAX && balancing.is_none() {
                    return invalid("amount is too large");
                }
                let (pending, timeout) = match *self {
                    Self::Pending { timeout_secs, .. } => (TransferFlags::PENDING, timeout_secs),
                    _ => (TransferFlags::NONE, 0),
                };
                let balancing = match balancing {
                    None => TransferFlags::NONE,
                    Some(Side::Debit) => TransferFlags::BALANCING_DEBIT,
                    Some(Side::Credit) => TransferFlags::BALANCING_CREDIT,
                };
                Ok(LedgerTransfer {
                    debit_account_id: debit,
                    credit_account_id: credit,
                    amount: amount.get(),
                    code,
                    timeout,
                    flags: pending.union(balancing),
                    ..with_user_data(base, user_data)
                })
            }
            Self::Post {
                pending_id,
                amount,
                user_data,
                finalize,
                ..
            } => {
                if finalize != Finalize::Yes {
                    return invalid(
                        "a post that keeps the rest pending is lowered with its pending transfer",
                    );
                }
                if amount.is_some_and(|a| a.get() == u128::MAX) {
                    return invalid("amount is too large; leave it unset to post it all");
                }
                Ok(LedgerTransfer {
                    pending_id: Some(pending_id),
                    // The maximum is the ledger's word for "all of it".
                    amount: amount.map_or(u128::MAX, Amount::get),
                    flags: TransferFlags::POST_PENDING_TRANSFER,
                    ..with_user_data(base, user_data)
                })
            }
            Self::Replace { .. } => {
                invalid("a replacement is lowered with the pending transfer it replaces")
            }
            Self::Void {
                pending_id,
                user_data,
                ..
            } => Ok(LedgerTransfer {
                pending_id: Some(pending_id),
                flags: TransferFlags::VOID_PENDING_TRANSFER,
                ..with_user_data(base, user_data)
            }),
        }
    }
}

impl TransferRequest {
    /// A post that keeps the rest of `pending` reserved, as the transfers to
    /// submit, on `ledger`, in order.
    ///
    /// ```text
    /// t1: post   amount, linked, pending_id = pending
    /// t2: pending (pending.amount - amount), same accounts, code and user data,
    ///     and the timeout the caller gave
    /// ```
    ///
    /// Both land or neither does, so there is always exactly one pending
    /// transfer under the reference. Posting all of it gives t1 alone: nothing
    /// is left to keep.
    pub fn lower_continuing(
        &self,
        ledger: u32,
        pending: &LedgerTransfer,
    ) -> Result<Vec<LedgerTransfer>, TransferError> {
        let Self::Post {
            id,
            linked: _,
            pending_id,
            amount,
            user_data,
            finalize:
                Finalize::No {
                    next_id,
                    timeout_secs,
                },
        } = *self
        else {
            return Err(TransferError::Invalid(format!(
                "transfer {}: only a post that keeps the rest pending continues one",
                self.id()
            )));
        };
        let invalid = |why: &str| Err(TransferError::Invalid(format!("transfer {id}: {why}")));
        if !next_id.is_valid() || next_id == id || next_id == pending_id {
            return invalid("the new pending id must be valid and differ from the others");
        }
        if pending.id != pending_id || !pending.flags.contains(TransferFlags::PENDING) {
            return invalid("the transfer to continue is not that pending transfer");
        }
        let Some(amount) = amount else {
            return invalid("keeping the rest pending needs an amount");
        };
        if pending.user_data_128 == 0 {
            return invalid("the pending transfer has no user_data_128 reference to find it by");
        }
        if user_data.u128 != 0 && user_data.u128 != pending.user_data_128 {
            return invalid("user_data_128 must be the pending transfer's, or unset");
        }
        let Some(rest) = pending.amount.checked_sub(amount.get()) else {
            return invalid("amount exceeds the pending transfer");
        };

        let post = Self::Post {
            id,
            linked: false,
            pending_id,
            amount: Some(amount),
            user_data,
            finalize: Finalize::Yes,
        }
        .lower(ledger)?;
        if rest == 0 {
            return Ok(vec![self.chained(post)]);
        }
        let post = LedgerTransfer {
            flags: post.flags.union(TransferFlags::LINKED),
            ..post
        };
        let next = LedgerTransfer {
            id: next_id,
            debit_account_id: pending.debit_account_id,
            credit_account_id: pending.credit_account_id,
            amount: rest,
            user_data_128: pending.user_data_128,
            user_data_64: pending.user_data_64,
            user_data_32: pending.user_data_32,
            timeout: timeout_secs,
            ledger,
            code: pending.code,
            flags: TransferFlags::PENDING,
            ..LedgerTransfer::default()
        };
        // The caller's chain goes on past the pair, from its last transfer.
        Ok(vec![post, self.chained(next)])
    }
}

impl TransferRequest {
    /// A replacement of `pending`, as the transfers to submit, on `ledger`, in
    /// order:
    ///
    /// ```text
    /// t1: void    pending, linked
    /// t2: pending amount, same accounts, code and user data, the given timeout
    /// ```
    ///
    /// Both land or neither does. The void comes first, so the new amount is
    /// checked against what the account holds once the old hold is released.
    pub fn lower_replacing(
        &self,
        ledger: u32,
        pending: &LedgerTransfer,
    ) -> Result<Vec<LedgerTransfer>, TransferError> {
        let Self::Replace {
            id,
            linked: _,
            pending_id,
            next_id,
            amount,
            timeout_secs,
        } = *self
        else {
            return Err(TransferError::Invalid(format!(
                "transfer {}: only a replacement replaces a pending transfer",
                self.id()
            )));
        };
        let invalid = |why: &str| Err(TransferError::Invalid(format!("transfer {id}: {why}")));
        if ![id, pending_id, next_id].iter().all(|i| i.is_valid()) {
            return invalid("ids must be neither zero nor the maximum");
        }
        if id == next_id || id == pending_id || next_id == pending_id {
            return invalid("the void, the pending transfer and the new one need different ids");
        }
        if pending.id != pending_id || !pending.flags.contains(TransferFlags::PENDING) {
            return invalid("the transfer to replace is not that pending transfer");
        }
        if pending.user_data_128 == 0 {
            return invalid("the pending transfer has no user_data_128 reference to find it by");
        }
        if amount.get() == 0 || amount.get() == u128::MAX {
            return invalid("amount must be above zero and not the maximum");
        }
        let void = Self::Void {
            id,
            linked: false,
            pending_id,
            user_data: UserData::default(),
        }
        .lower(ledger)?;
        let void = LedgerTransfer {
            flags: void.flags.union(TransferFlags::LINKED),
            ..void
        };
        let next = LedgerTransfer {
            id: next_id,
            debit_account_id: pending.debit_account_id,
            credit_account_id: pending.credit_account_id,
            amount: amount.get(),
            user_data_128: pending.user_data_128,
            user_data_64: pending.user_data_64,
            user_data_32: pending.user_data_32,
            timeout: timeout_secs,
            ledger,
            code: pending.code,
            flags: TransferFlags::PENDING,
            ..LedgerTransfer::default()
        };
        Ok(vec![void, self.chained(next)])
    }
}

/// The pending transfers under a `user_data_128` reference that are still open,
/// given every transfer with that reference. A pending transfer is open until a
/// post or a void names it, or its timeout runs out at `now` (nanoseconds since
/// the UNIX epoch, the unit of the ledger's timestamps).
///
/// A reference is meant to have exactly one. Posting part of a pending transfer
/// with [`Finalize::No`] keeps it so: the post and the new pending transfer
/// land together.
pub fn active_pending(
    under_reference: &[LedgerTransferState],
    now: u64,
) -> Vec<LedgerTransferState> {
    let resolved: HashSet<TransferId> = under_reference
        .iter()
        .filter(|s| {
            s.transfer.flags.intersects(
                TransferFlags::POST_PENDING_TRANSFER.union(TransferFlags::VOID_PENDING_TRANSFER),
            )
        })
        .filter_map(|s| s.transfer.pending_id)
        .collect();
    under_reference
        .iter()
        .filter(|s| {
            let t = &s.transfer;
            let expires = u64::from(t.timeout).saturating_mul(1_000_000_000);
            t.flags.contains(TransferFlags::PENDING)
                && !resolved.contains(&t.id)
                && (t.timeout == 0 || s.timestamp.saturating_add(expires) > now)
        })
        .copied()
        .collect()
}

/// The accounts of the cash leg that pairs a transfer of `debit` to `credit`
/// on a paired ledger, as (debit, credit), or `None` if no cash moves.
///
/// Members move their cash accounts the same way: a debit here is a debit
/// there. Nothing moves if either side is neutral, if both are cash, or if
/// both members share a cash account. A member against cash is refused:
/// the cash leg would be booked twice, once by the caller and once here.
pub(super) fn offset_accounts(
    debit: Role,
    credit: Role,
) -> Result<Option<(AccountId, AccountId)>, &'static str> {
    match (debit, credit) {
        (Role::Member { cash: d }, Role::Member { cash: c }) => Ok((d != c).then_some((d, c))),
        (Role::Member { .. }, Role::Cash) | (Role::Cash, Role::Member { .. }) => Err(
            "an account held for someone cannot be moved against a cash account: Quill books \
             the cash leg itself, so send only the movement between the held accounts",
        ),
        _ => Ok(None),
    }
}

/// The id of the cash leg Quill adds to the transfer `id`. It comes from `id`
/// alone, so repeating a request repeats the leg with the same id and the
/// ledger answers `exists` for both.
pub(super) fn offset_id(id: TransferId) -> TransferId {
    const NAMESPACE: uuid::Uuid = uuid::Uuid::from_u128(0x7175_696c_6c5f_6f66_6673_6574_5f69_6430);
    let derived = uuid::Uuid::new_v5(&NAMESPACE, &id.get().to_be_bytes());
    // A hash is neither nil nor all ones in practice, and if it ever were the
    // request would be refused as invalid, not mis-booked.
    TransferId::from_uuid(derived)
}

/// `legs`, the transfers a request lowered to, with the cash leg `leg` chained
/// after them. The leg ends the chain unless the request itself is linked.
pub(super) fn with_offset(
    mut lowered: Vec<LedgerTransfer>,
    linked: bool,
    leg: LedgerTransfer,
) -> Vec<LedgerTransfer> {
    if let Some(last) = lowered.last_mut() {
        last.flags = last.flags.union(TransferFlags::LINKED);
    }
    let flags = if linked {
        TransferFlags::LINKED
    } else {
        TransferFlags::NONE
    };
    lowered.push(LedgerTransfer { flags, ..leg });
    lowered
}

fn with_user_data(t: LedgerTransfer, data: UserData) -> LedgerTransfer {
    LedgerTransfer {
        user_data_128: data.u128,
        user_data_64: data.u64,
        user_data_32: data.u32,
        ..t
    }
}

/// Transfers of a read, and where the next page starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferPage {
    pub transfers: Vec<LedgerTransferState>,
    /// Set when the page may not be the last: the timestamp bound that starts
    /// the next page. It is `timestamp_min` of the next filter, or
    /// `timestamp_max` when reading newest first.
    ///
    /// Transfers the server makes on its own, to freeze and close accounts,
    /// are left out, so a page can hold fewer than the limit and still have
    /// a next one.
    pub next: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single(code: u16, amount: u128) -> TransferRequest {
        TransferRequest::Single {
            id: TransferId::new(1),
            linked: false,
            debit: AccountId::new(2),
            credit: AccountId::new(3),
            amount: Amount::new(amount),
            code,
            user_data: UserData::default(),
            balancing: None,
        }
    }

    #[test]
    fn a_single_transfer_carries_the_ledger_and_no_flags() {
        let t = single(7, 100).lower(840).unwrap();
        assert_eq!((t.ledger, t.amount, t.code), (840, 100, 7));
        assert_eq!(t.flags, TransferFlags::NONE);
        assert_eq!(t.pending_id, None);
    }

    #[test]
    fn posts_and_voids_name_the_pending_transfer_and_take_the_ledger() {
        let pending_id = TransferId::new(9);
        let post = TransferRequest::Post {
            id: TransferId::new(1),
            linked: false,
            pending_id,
            amount: None,
            user_data: UserData::default(),
            finalize: Finalize::Yes,
        }
        .lower(840)
        .unwrap();
        assert_eq!(post.amount, u128::MAX);
        assert_eq!(post.pending_id, Some(pending_id));
        assert_eq!(post.ledger, 840);
        assert_eq!(post.flags, TransferFlags::POST_PENDING_TRANSFER);
        assert_eq!(post.debit_account_id, AccountId::new(0));

        let void = TransferRequest::Void {
            id: TransferId::new(1),
            linked: false,
            pending_id,
            user_data: UserData::default(),
        }
        .lower(840)
        .unwrap();
        assert_eq!((void.amount, void.code), (0, 0));
        assert_eq!(void.flags, TransferFlags::VOID_PENDING_TRANSFER);
    }

    #[test]
    fn refuses_the_ids_tigerbeetle_reserves() {
        for reserved in [0, u128::MAX] {
            let id = TransferId::new(reserved);
            let single = TransferRequest::Single {
                id,
                linked: false,
                debit: AccountId::new(2),
                credit: AccountId::new(3),
                amount: Amount::new(1),
                code: 7,
                user_data: UserData::default(),
                balancing: None,
            };
            let void = TransferRequest::Void {
                id: TransferId::generate(),
                linked: false,
                pending_id: id,
                user_data: UserData::default(),
            };
            for bad in [single, void] {
                assert!(
                    matches!(bad.lower(840), Err(TransferError::Invalid(_))),
                    "{bad:?}"
                );
            }
        }
        let fresh = TransferId::generate();
        assert!(single(7, 1).lower(840).is_ok());
        assert!(fresh.is_valid());
    }

    #[test]
    fn refuses_what_the_server_reserves_or_cannot_mean() {
        for bad in [
            single(0, 100),
            single(CODE_FREEZE, 100),
            single(CODE_SWEEP, 100),
            single(CODE_CLOSE, 100),
            single(7, 0),
            single(7, u128::MAX),
        ] {
            assert!(
                matches!(bad.lower(840), Err(TransferError::Invalid(_))),
                "{bad:?}"
            );
        }
        let post_max = TransferRequest::Post {
            id: TransferId::new(1),
            linked: false,
            pending_id: TransferId::new(2),
            amount: Some(Amount::new(u128::MAX)),
            user_data: UserData::default(),
            finalize: Finalize::Yes,
        };
        assert!(post_max.lower(840).is_err());
    }

    #[test]
    fn balancing_may_ask_for_the_maximum_or_nothing() {
        for amount in [0, u128::MAX] {
            let t = TransferRequest::Single {
                id: TransferId::new(1),
                linked: false,
                debit: AccountId::new(2),
                credit: AccountId::new(3),
                amount: Amount::new(amount),
                code: 7,
                user_data: UserData::default(),
                balancing: Some(Side::Debit),
            }
            .lower(840)
            .unwrap();
            assert_eq!(t.flags, TransferFlags::BALANCING_DEBIT);
        }
    }
    fn pending(amount: u128, reference: u128) -> LedgerTransfer {
        LedgerTransfer {
            id: TransferId::new(10),
            debit_account_id: AccountId::new(2),
            credit_account_id: AccountId::new(3),
            amount,
            user_data_128: reference,
            user_data_64: 64,
            user_data_32: 32,
            timeout: 3_600,
            ledger: 840,
            code: 7,
            flags: TransferFlags::PENDING,
            ..LedgerTransfer::default()
        }
    }

    fn keeping(amount: Option<u128>) -> TransferRequest {
        TransferRequest::Post {
            id: TransferId::new(11),
            linked: false,
            pending_id: TransferId::new(10),
            amount: amount.map(Amount::new),
            user_data: UserData::default(),
            finalize: Finalize::No {
                next_id: TransferId::new(12),
                timeout_secs: 900,
            },
        }
    }

    #[test]
    fn a_partial_post_that_keeps_the_rest_chains_a_new_pending_transfer() {
        let chain = keeping(Some(30))
            .lower_continuing(840, &pending(100, 5))
            .unwrap();
        let [post, next] = chain[..] else {
            panic!("{chain:?}")
        };
        assert_eq!(post.amount, 30);
        assert_eq!(post.pending_id, Some(TransferId::new(10)));
        assert_eq!(
            post.flags,
            TransferFlags::POST_PENDING_TRANSFER.union(TransferFlags::LINKED)
        );
        // The rest is reserved again, under the same reference and accounts.
        assert_eq!((next.id, next.amount), (TransferId::new(12), 70));
        assert_eq!(next.flags, TransferFlags::PENDING);
        assert_eq!(next.pending_id, None);
        assert_eq!(
            (next.debit_account_id, next.credit_account_id, next.code),
            (AccountId::new(2), AccountId::new(3), 7)
        );
        assert_eq!(
            (next.user_data_128, next.user_data_64, next.user_data_32),
            (5, 64, 32)
        );
        // The timeout is the caller's, not the old pending transfer's (3600).
        assert_eq!((next.timeout, next.ledger), (900, 840));
    }

    #[test]
    fn posting_all_of_it_leaves_nothing_to_keep() {
        let chain = keeping(Some(100))
            .lower_continuing(840, &pending(100, 5))
            .unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].flags, TransferFlags::POST_PENDING_TRANSFER);
    }

    #[test]
    fn keeping_the_rest_needs_something_to_find_it_by_and_a_sound_request() {
        let ok = pending(100, 5);
        for (request, pending) in [
            (keeping(None), ok),
            (keeping(Some(101)), ok),
            (keeping(Some(30)), pending(100, 0)),
            (
                keeping(Some(30)),
                LedgerTransfer {
                    flags: TransferFlags::NONE,
                    ..ok
                },
            ),
            (
                keeping(Some(30)),
                LedgerTransfer {
                    id: TransferId::new(99),
                    ..ok
                },
            ),
        ] {
            assert!(
                matches!(
                    request.lower_continuing(840, &pending),
                    Err(TransferError::Invalid(_))
                ),
                "{request:?} {pending:?}"
            );
        }
        // Another reference on the post would make the chain unfindable.
        let TransferRequest::Post {
            id,
            linked: false,
            pending_id,
            finalize,
            ..
        } = keeping(Some(30))
        else {
            unreachable!()
        };
        let elsewhere = TransferRequest::Post {
            id,
            linked: false,
            pending_id,
            amount: Some(Amount::new(30)),
            user_data: UserData {
                u128: 6,
                ..UserData::default()
            },
            finalize,
        };
        assert!(elsewhere.lower_continuing(840, &ok).is_err());
        // Plain lowering would drop the rest, so it refuses.
        assert!(keeping(Some(30)).lower(840).is_err());
    }

    fn state(t: LedgerTransfer, timestamp: u64) -> LedgerTransferState {
        LedgerTransferState {
            transfer: t,
            timestamp,
        }
    }

    #[test]
    fn the_open_pending_transfer_is_the_one_nothing_has_resolved() {
        let t0 = state(pending(100, 5), 1);
        let chain = keeping(Some(30))
            .lower_continuing(840, &t0.transfer)
            .unwrap();
        let (t1, t2) = (state(chain[0], 2), state(chain[1], 2));
        let found = active_pending(&[t0, t1, t2], 10);
        assert_eq!(found, [t2]);
        // Voiding the rest closes the reference.
        let void = LedgerTransfer {
            id: TransferId::new(13),
            pending_id: Some(t2.transfer.id),
            flags: TransferFlags::VOID_PENDING_TRANSFER,
            user_data_128: 5,
            ..LedgerTransfer::default()
        };
        assert!(active_pending(&[t0, t1, t2, state(void, 3)], 10).is_empty());
    }

    #[test]
    fn an_expired_pending_transfer_is_not_open() {
        let t0 = state(pending(100, 5), 1_000);
        let deadline = 1_000 + 3_600 * 1_000_000_000;
        assert_eq!(active_pending(&[t0], deadline - 1), [t0]);
        assert!(active_pending(&[t0], deadline).is_empty());
    }

    fn replacing(amount: u128) -> TransferRequest {
        TransferRequest::Replace {
            id: TransferId::new(11),
            linked: false,
            pending_id: TransferId::new(10),
            next_id: TransferId::new(12),
            amount: Amount::new(amount),
            timeout_secs: 900,
        }
    }

    #[test]
    fn a_replacement_voids_the_old_hold_and_books_the_new_total_in_one_chain() {
        let chain = replacing(130)
            .lower_replacing(840, &pending(100, 5))
            .unwrap();
        let [void, next] = chain[..] else {
            panic!("{chain:?}")
        };
        assert_eq!(void.pending_id, Some(TransferId::new(10)));
        assert_eq!(
            void.flags,
            TransferFlags::VOID_PENDING_TRANSFER.union(TransferFlags::LINKED)
        );
        assert_eq!((next.id, next.amount), (TransferId::new(12), 130));
        assert_eq!(next.flags, TransferFlags::PENDING);
        assert_eq!(
            (next.debit_account_id, next.credit_account_id, next.code),
            (AccountId::new(2), AccountId::new(3), 7)
        );
        assert_eq!(
            (next.user_data_128, next.user_data_64, next.user_data_32),
            (5, 64, 32)
        );
        assert_eq!((next.timeout, next.ledger), (900, 840));
        // Not lowered alone: it needs the hold it replaces.
        assert!(replacing(130).lower(840).is_err());
    }

    #[test]
    fn a_replacement_needs_a_sound_request_and_a_reference() {
        let ok = pending(100, 5);
        for (request, pending) in [
            (replacing(0), ok),
            (replacing(u128::MAX), ok),
            (replacing(130), pending(100, 0)),
            (
                replacing(130),
                LedgerTransfer {
                    flags: TransferFlags::NONE,
                    ..ok
                },
            ),
            (
                replacing(130),
                LedgerTransfer {
                    id: TransferId::new(99),
                    ..ok
                },
            ),
        ] {
            assert!(
                matches!(
                    request.lower_replacing(840, &pending),
                    Err(TransferError::Invalid(_))
                ),
                "{request:?} {pending:?}"
            );
        }
    }

    /// Every request kind, in every form that changes its flags, lowered.
    fn every_lowered_form() -> Vec<(String, Vec<LedgerTransfer>)> {
        let ledger = 840;
        let (a, b) = (AccountId::new(2), AccountId::new(3));
        let held = LedgerTransfer {
            id: TransferId::new(5),
            debit_account_id: a,
            credit_account_id: b,
            amount: 100,
            user_data_128: 7,
            ledger,
            code: 1,
            flags: TransferFlags::PENDING,
            ..LedgerTransfer::default()
        };
        let id = TransferId::new;
        let mut forms = Vec::new();
        for linked in [false, true] {
            for balancing in [None, Some(Side::Debit), Some(Side::Credit)] {
                let single = TransferRequest::Single {
                    id: id(1),
                    linked,
                    debit: a,
                    credit: b,
                    amount: Amount::new(50),
                    code: 7,
                    user_data: UserData::default(),
                    balancing,
                };
                let pending = TransferRequest::Pending {
                    id: id(1),
                    linked,
                    debit: a,
                    credit: b,
                    amount: Amount::new(50),
                    code: 7,
                    user_data: UserData::default(),
                    timeout_secs: 60,
                    balancing,
                };
                forms.push((format!("{single:?}"), vec![single.lower(ledger).unwrap()]));
                forms.push((format!("{pending:?}"), vec![pending.lower(ledger).unwrap()]));
            }
            for amount in [None, Some(Amount::new(30)), Some(Amount::new(100))] {
                for finalize in [
                    Finalize::Yes,
                    Finalize::No {
                        next_id: id(3),
                        timeout_secs: 60,
                    },
                ] {
                    let post = TransferRequest::Post {
                        id: id(1),
                        linked,
                        pending_id: id(5),
                        amount,
                        user_data: UserData::default(),
                        finalize,
                    };
                    let lowered = match finalize {
                        Finalize::Yes => post.lower(ledger).map(|t| vec![t]),
                        Finalize::No { .. } => post.lower_continuing(ledger, &held),
                    };
                    // A partial post needs an amount; refusing one is allowed.
                    if let Ok(lowered) = lowered {
                        forms.push((format!("{post:?}"), lowered));
                    }
                }
            }
            let replace = TransferRequest::Replace {
                id: id(1),
                linked,
                pending_id: id(5),
                next_id: id(3),
                amount: Amount::new(130),
                timeout_secs: 60,
            };
            forms.push((
                format!("{replace:?}"),
                replace.lower_replacing(ledger, &held).unwrap(),
            ));
            let void = TransferRequest::Void {
                id: id(1),
                linked,
                pending_id: id(5),
                user_data: UserData::default(),
            };
            forms.push((format!("{void:?}"), vec![void.lower(ledger).unwrap()]));
        }
        forms
    }

    #[test]
    fn no_request_lowers_to_a_flag_combination_tigerbeetle_forbids() {
        let forms = every_lowered_form();
        // Per value of `linked`: 3 singles and 3 pendings (no balancing, debit,
        // credit), 3 full posts and 2 partial ones (a partial post needs an
        // amount), a replacement and a void.
        assert_eq!(forms.len(), 2 * 13);
        for (request, mut lowered) in forms {
            // A chain cannot end the batch, so put an unlinked transfer after it.
            lowered.push(LedgerTransfer {
                id: TransferId::new(99),
                debit_account_id: AccountId::new(2),
                credit_account_id: AccountId::new(3),
                amount: 1,
                ledger: 840,
                code: 1,
                ..LedgerTransfer::default()
            });
            for (t, answer) in lowered.iter().zip(crate::ledger::validate(&lowered)) {
                assert_eq!(answer, Ok(()), "{request} lowered to {t:?}");
            }
            // The flags that make a transfer a post, a void or a closing one are
            // only ever the ones its kind asks for.
            for t in &lowered {
                assert!(
                    !t.flags.intersects(
                        TransferFlags::CLOSING_DEBIT
                            .union(TransferFlags::CLOSING_CREDIT)
                            .union(TransferFlags::IMPORTED)
                    ),
                    "{request} lowered to {t:?}"
                );
            }
        }
    }

    #[test]
    fn members_move_their_cash_the_same_way_and_nothing_else_does() {
        let acct = AccountId::new;
        let member = |n| Role::Member { cash: acct(n) };
        // A debit here is a debit there.
        assert_eq!(
            offset_accounts(member(1), member(2)),
            Ok(Some((acct(1), acct(2))))
        );
        // Two members of one cash account: no cash moves.
        assert_eq!(offset_accounts(member(1), member(1)), Ok(None));
        // Neutral against anything, and cash against cash, move no cash.
        for (d, c) in [
            (Role::Neutral, member(1)),
            (member(1), Role::Neutral),
            (Role::Neutral, Role::Cash),
            (Role::Cash, Role::Neutral),
            (Role::Cash, Role::Cash),
            (Role::Neutral, Role::Neutral),
        ] {
            assert_eq!(offset_accounts(d, c), Ok(None), "{d:?} -> {c:?}");
        }
        // The cash leg would be booked twice.
        assert!(offset_accounts(member(1), Role::Cash).is_err());
        assert!(offset_accounts(Role::Cash, member(1)).is_err());
    }

    #[test]
    fn the_cash_leg_is_chained_after_the_transfer_and_has_a_stable_id() {
        let a = TransferId::new(1);
        let b = TransferId::new(2);
        assert_eq!(offset_id(a), offset_id(a));
        assert_ne!(offset_id(a), offset_id(b));
        assert_ne!(offset_id(a), a);
        assert!(offset_id(a).is_valid());

        let original = LedgerTransfer {
            id: a,
            ..LedgerTransfer::default()
        };
        let leg = LedgerTransfer {
            id: offset_id(a),
            ..LedgerTransfer::default()
        };
        // Alone, the pair is a chain that ends on the leg.
        let alone = with_offset(vec![original], false, leg);
        assert!(alone[0].flags.contains(TransferFlags::LINKED));
        assert!(!alone[1].flags.contains(TransferFlags::LINKED));
        // Inside the caller's chain, the leg carries the link on.
        let inside = with_offset(vec![original], true, leg);
        assert!(inside[1].flags.contains(TransferFlags::LINKED));
    }
}
