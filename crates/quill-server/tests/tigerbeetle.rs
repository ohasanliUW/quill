//! The adapter against a real TigerBeetle (`make up`). Ignored by default:
//! `cargo test -p quill-server --test tigerbeetle -- --ignored`.
//!
//! These check what the in-memory fake only assumes: that a zero-amount
//! pending closing transfer freezes an account without touching its balance,
//! that voiding it restores the account, and that closing sweeps the balance.
#![allow(clippy::unwrap_used)] // test helpers

mod common;

use std::time::Duration;

use quill_sdk::{AccountId, Amount, TransferId};
use quill_server::{
    ledger::{
        AccountFlags, BackendError, LedgerAccount, LedgerAccountFilter, LedgerAccountState,
        LedgerBackend, LedgerQueryFilter, LedgerTransfer, NormalSide, Side, StatusChange,
        TransferFlags, TransferRejection,
    },
    tigerbeetle::{TigerBeetleLedger, new_account_id, new_transfer_id},
    transfers::{Finalize, TransferRequest, UserData, active_pending},
};
use tigerbeetle as tb;

struct Harness {
    ledger: TigerBeetleLedger,
    raw: tb::Client,
    /// A ledger number no other test run uses, so runs cannot collide.
    ledger_no: u32,
    control: AccountId,
}

fn address() -> Vec<String> {
    vec![std::env::var("TIGERBEETLE_ADDRESSES").unwrap_or_else(|_| "127.0.0.1:3000".into())]
}

impl Harness {
    async fn new() -> Self {
        let addresses = address();
        let ledger = TigerBeetleLedger::connect(0, &addresses, Duration::from_secs(10)).unwrap();
        let raw = tb::Client::new(0, &addresses.join(",")).unwrap();
        let ledger_no = 1_000_000 + (tb::id() as u32 % 1_000_000);
        let control = new_account_id();
        let h = Self {
            ledger,
            raw,
            ledger_no,
            control,
        };
        h.open(control, 9, AccountFlags::NONE).await;
        h
    }

    async fn open(&self, id: AccountId, code: u16, flags: AccountFlags) {
        self.ledger
            .create_accounts(&[LedgerAccount {
                id,
                ledger: self.ledger_no,
                code,
                flags,
            }])
            .await
            .unwrap();
    }

    async fn state(&self, id: AccountId) -> LedgerAccountState {
        self.ledger
            .lookup_accounts(&[id])
            .await
            .unwrap()
            .pop()
            .unwrap()
    }

    /// Posts one transfer and returns how the cluster answered.
    async fn transfer(&self, t: tb::Transfer) -> tb::CreateTransferStatus {
        let t = tb::Transfer {
            ledger: self.ledger_no,
            code: 1,
            ..t
        };
        self.raw.create_transfers(&[t]).unwrap().await.unwrap()[0].status
    }

    async fn pay(&self, from: AccountId, to: AccountId, amount: u128) -> tb::CreateTransferStatus {
        self.transfer(tb::Transfer {
            id: tb::id(),
            debit_account_id: from.get(),
            credit_account_id: to.get(),
            amount,
            ..Default::default()
        })
        .await
    }

    fn freeze(&self, account: AccountId, closing: TransferId) -> StatusChange {
        StatusChange::Freeze {
            account,
            ledger: self.ledger_no,
            control: self.control,
            closing,
        }
    }
}

const CLAIM: AccountFlags =
    AccountFlags::DEBITS_MUST_NOT_EXCEED_CREDITS.union(AccountFlags::HISTORY);

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn ping_and_account_creation_are_idempotent_and_reject_conflicting_reuse() {
    let h = Harness::new().await;
    h.ledger.ping().await.unwrap();

    let id = new_account_id();
    h.open(id, 2, CLAIM).await;
    h.open(id, 2, CLAIM).await; // a retry: exists with the same fields

    let state = h.state(id).await;
    assert_eq!(
        state.account,
        LedgerAccount {
            id,
            ledger: h.ledger_no,
            code: 2,
            flags: CLAIM,
        }
    );
    assert!(!state.is_closed());

    let err = h
        .ledger
        .create_accounts(&[LedgerAccount {
            id,
            ledger: h.ledger_no,
            code: 3,
            flags: CLAIM,
        }])
        .await
        .unwrap_err();
    assert!(matches!(err, BackendError::Conflict(_)), "{err:?}");
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn freeze_blocks_both_directions_keeps_the_balance_and_unfreeze_restores_it() {
    let h = Harness::new().await;
    let (source, claim) = (new_account_id(), new_account_id());
    h.open(source, 7, AccountFlags::NONE).await;
    h.open(claim, 2, CLAIM).await;

    assert_eq!(
        h.pay(source, claim, 7_500).await,
        tb::CreateTransferStatus::Created
    );
    // A card authorisation hold placed before the freeze.
    let hold = tb::id();
    let status = h
        .transfer(tb::Transfer {
            id: hold,
            debit_account_id: claim.get(),
            credit_account_id: source.get(),
            amount: 500,
            flags: tb::TransferFlags::Pending,
            ..Default::default()
        })
        .await;
    assert_eq!(status, tb::CreateTransferStatus::Created);
    let before = h.state(claim).await;

    // Freeze: a zero-amount pending closing transfer.
    let closing = new_transfer_id();
    h.ledger
        .apply_status_change(&h.freeze(claim, closing))
        .await
        .unwrap();
    let frozen = h.state(claim).await;
    assert!(frozen.is_closed());
    assert_eq!(
        (
            frozen.credits_posted,
            frozen.debits_posted,
            frozen.debits_pending,
            frozen.credits_pending
        ),
        (
            before.credits_posted,
            before.debits_posted,
            before.debits_pending,
            before.credits_pending
        ),
        "a freeze must not move money"
    );

    // Debits (a JIT authorisation) and credits are both refused by the ledger itself.
    assert_eq!(
        h.pay(claim, source, 100).await,
        tb::CreateTransferStatus::DebitAccountAlreadyClosed
    );
    assert_eq!(
        h.pay(source, claim, 100).await,
        tb::CreateTransferStatus::CreditAccountAlreadyClosed
    );

    // A hold that predates the freeze cannot be settled while the account is closed.
    let post = h
        .transfer(tb::Transfer {
            id: tb::id(),
            pending_id: hold,
            flags: tb::TransferFlags::PostPendingTransfer,
            ..Default::default()
        })
        .await;
    assert_ne!(
        post,
        tb::CreateTransferStatus::Created,
        "settling a hold on a frozen account"
    );

    // Re-sending the same freeze is a retry, not an error.
    h.ledger
        .apply_status_change(&h.freeze(claim, closing))
        .await
        .unwrap();
    assert!(h.state(claim).await.is_closed());

    // Unfreeze: void exactly that closing transfer.
    let void = new_transfer_id();
    let unfreeze = StatusChange::Unfreeze {
        void,
        pending: closing,
    };
    h.ledger.apply_status_change(&unfreeze).await.unwrap();
    h.ledger.apply_status_change(&unfreeze).await.unwrap(); // retry
    let reopened = h.state(claim).await;
    assert!(!reopened.is_closed());
    assert_eq!(
        reopened.credits_posted, before.credits_posted,
        "balance is what it was"
    );
    assert_eq!(reopened.debits_pending, before.debits_pending);

    // Everything works again, including settling the old hold.
    assert_eq!(
        h.pay(claim, source, 100).await,
        tb::CreateTransferStatus::Created
    );
    let post = h
        .transfer(tb::Transfer {
            id: tb::id(),
            pending_id: hold,
            flags: tb::TransferFlags::PostPendingTransfer,
            ..Default::default()
        })
        .await;
    assert_eq!(post, tb::CreateTransferStatus::Created);
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn a_void_cannot_name_a_freeze_that_does_not_exist() {
    let h = Harness::new().await;
    let err = h
        .ledger
        .apply_status_change(&StatusChange::Unfreeze {
            void: new_transfer_id(),
            pending: new_transfer_id(),
        })
        .await
        .unwrap_err();
    assert!(matches!(err, BackendError::Rejected(_)), "{err:?}");
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn closing_a_claim_sweeps_its_balance_and_blocks_it() {
    let h = Harness::new().await;
    let (source, claim, payout) = (new_account_id(), new_account_id(), new_account_id());
    h.open(source, 7, AccountFlags::NONE).await;
    h.open(claim, 2, CLAIM).await;
    h.open(payout, 7, AccountFlags::NONE).await;
    assert_eq!(
        h.pay(source, claim, 7_500).await,
        tb::CreateTransferStatus::Created
    );

    let close = StatusChange::Close {
        account: claim,
        ledger: h.ledger_no,
        side: NormalSide::Credit,
        control: h.control,
        sweep_to: payout,
        sweep: new_transfer_id(),
        closing: new_transfer_id(),
    };
    h.ledger.apply_status_change(&close).await.unwrap();
    h.ledger.apply_status_change(&close).await.unwrap(); // retry of the whole chain

    let claim_state = h.state(claim).await;
    assert!(claim_state.is_closed());
    assert_eq!(
        claim_state.credits_posted - claim_state.debits_posted,
        0,
        "balance swept"
    );
    assert_eq!(
        h.state(payout).await.credits_posted,
        7_500,
        "to the destination"
    );
    assert_eq!(
        h.pay(claim, source, 1).await,
        tb::CreateTransferStatus::DebitAccountAlreadyClosed
    );
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn closing_an_asset_sweeps_on_the_debit_normal_side() {
    let h = Harness::new().await;
    let (counterparty, deposit, payout) = (new_account_id(), new_account_id(), new_account_id());
    h.open(counterparty, 7, AccountFlags::NONE).await;
    h.open(
        deposit,
        1,
        AccountFlags::CREDITS_MUST_NOT_EXCEED_DEBITS.union(AccountFlags::HISTORY),
    )
    .await;
    h.open(payout, 7, AccountFlags::NONE).await;
    // An asset grows with debits.
    assert_eq!(
        h.pay(deposit, counterparty, 1_000).await,
        tb::CreateTransferStatus::Created
    );

    let close = StatusChange::Close {
        account: deposit,
        ledger: h.ledger_no,
        side: NormalSide::Debit,
        control: h.control,
        sweep_to: payout,
        sweep: new_transfer_id(),
        closing: new_transfer_id(),
    };
    h.ledger.apply_status_change(&close).await.unwrap();

    let state = h.state(deposit).await;
    assert!(state.is_closed());
    assert_eq!(
        state.debits_posted - state.credits_posted,
        0,
        "balance swept"
    );
    assert_eq!(h.state(payout).await.debits_posted, 1_000);
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn closing_an_empty_account_works() {
    let h = Harness::new().await;
    let (claim, payout) = (new_account_id(), new_account_id());
    h.open(claim, 2, CLAIM).await;
    h.open(payout, 7, AccountFlags::NONE).await;
    let close = StatusChange::Close {
        account: claim,
        ledger: h.ledger_no,
        side: NormalSide::Credit,
        control: h.control,
        sweep_to: payout,
        sweep: new_transfer_id(),
        closing: new_transfer_id(),
    };
    h.ledger.apply_status_change(&close).await.unwrap();
    assert!(h.state(claim).await.is_closed());
}

impl Harness {
    /// A single-phase transfer of `amount` on the harness's ledger.
    fn single(&self, from: AccountId, to: AccountId, amount: u128) -> LedgerTransfer {
        LedgerTransfer {
            id: new_transfer_id(),
            debit_account_id: from,
            credit_account_id: to,
            amount,
            ledger: self.ledger_no,
            code: 1,
            ..LedgerTransfer::default()
        }
    }

    /// Makes one transfer and returns how the cluster answered.
    async fn send(&self, t: LedgerTransfer) -> quill_server::ledger::TransferResult {
        self.ledger
            .create_transfers(&[t])
            .await
            .unwrap()
            .pop()
            .unwrap()
    }

    /// A funded claim and the source that funded it.
    async fn funded(&self, amount: u128) -> (AccountId, AccountId) {
        let (source, claim) = (new_account_id(), new_account_id());
        self.open(source, 7, AccountFlags::NONE).await;
        self.open(claim, 2, CLAIM).await;
        self.send(self.single(source, claim, amount)).await.unwrap();
        (source, claim)
    }
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn a_transfer_commits_once_and_a_retry_or_a_changed_reuse_is_told_apart() {
    let h = Harness::new().await;
    let (source, claim) = (new_account_id(), new_account_id());
    h.open(source, 7, AccountFlags::NONE).await;
    h.open(claim, 2, CLAIM).await;

    let t = h.single(source, claim, 700);
    let first = h.send(t).await.unwrap();
    let retry = h.send(t).await.unwrap();
    assert!(!first.existed && retry.existed);
    assert_eq!(first.timestamp, retry.timestamp);
    assert_eq!(h.state(claim).await.credits_posted, 700);

    let changed = LedgerTransfer { amount: 701, ..t };
    assert!(matches!(
        h.send(changed).await,
        Err(TransferRejection::Conflict(_))
    ));
    assert_eq!(
        h.send(h.single(claim, source, 701)).await,
        Err(TransferRejection::ExceedsCredits)
    );
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn pending_transfers_post_partly_post_fully_or_void() {
    let h = Harness::new().await;
    let (source, claim) = h.funded(1_000).await;

    let pending = |amount| LedgerTransfer {
        flags: TransferFlags::PENDING,
        timeout: 3_600,
        ..h.single(claim, source, amount)
    };
    let resolve = |pending: &LedgerTransfer, flags, amount| LedgerTransfer {
        id: new_transfer_id(),
        pending_id: Some(pending.id),
        amount,
        ledger: h.ledger_no,
        flags,
        ..LedgerTransfer::default()
    };

    let first = pending(300);
    h.send(first).await.unwrap();
    assert_eq!(h.state(claim).await.debits_pending, 300);
    // 200 of the 300 settles; the other 100 is released.
    h.send(resolve(&first, TransferFlags::POST_PENDING_TRANSFER, 200))
        .await
        .unwrap();
    let state = h.state(claim).await;
    assert_eq!((state.debits_pending, state.debits_posted), (0, 200));
    assert_eq!(
        h.send(resolve(
            &first,
            TransferFlags::POST_PENDING_TRANSFER,
            u128::MAX
        ))
        .await,
        Err(TransferRejection::PendingAlreadyPosted)
    );

    let second = pending(100);
    h.send(second).await.unwrap();
    h.send(resolve(
        &second,
        TransferFlags::POST_PENDING_TRANSFER,
        u128::MAX,
    ))
    .await
    .unwrap();
    assert_eq!(h.state(claim).await.debits_posted, 300);

    let third = pending(100);
    h.send(third).await.unwrap();
    h.send(resolve(&third, TransferFlags::VOID_PENDING_TRANSFER, 0))
        .await
        .unwrap();
    let state = h.state(claim).await;
    assert_eq!((state.debits_pending, state.debits_posted), (0, 300));
    assert_eq!(
        h.send(resolve(&third, TransferFlags::VOID_PENDING_TRANSFER, 0))
            .await,
        Err(TransferRejection::PendingAlreadyVoided)
    );

    // A post on another ledger than the pending transfer is refused.
    let fourth = pending(50);
    h.send(fourth).await.unwrap();
    let elsewhere = LedgerTransfer {
        ledger: h.ledger_no + 1,
        ..resolve(&fourth, TransferFlags::POST_PENDING_TRANSFER, u128::MAX)
    };
    assert!(matches!(
        h.send(elsewhere).await,
        Err(TransferRejection::PendingMismatch(_))
    ));
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn a_chain_commits_whole_or_not_at_all_and_names_its_cause() {
    let h = Harness::new().await;
    let (source, claim) = h.funded(100).await;

    let chain = [
        LedgerTransfer {
            flags: TransferFlags::LINKED,
            ..h.single(source, claim, 10)
        },
        LedgerTransfer {
            flags: TransferFlags::LINKED,
            ..h.single(claim, source, 1_000_000)
        },
        h.single(source, claim, 10),
    ];
    let results = h.ledger.create_transfers(&chain).await.unwrap();
    assert_eq!(results[0], Err(TransferRejection::LinkedEventFailed));
    assert_eq!(results[1], Err(TransferRejection::ExceedsCredits));
    assert_eq!(results[2], Err(TransferRejection::LinkedEventFailed));
    assert_eq!(h.state(claim).await.credits_posted, 100);

    // A chain left open is refused whole.
    let open = LedgerTransfer {
        flags: TransferFlags::LINKED,
        ..h.single(source, claim, 10)
    };
    assert!(h.send(open).await.is_err());
    assert_eq!(h.state(claim).await.credits_posted, 100);
}

/// The shape of a paired ledger's request: a movement between held accounts,
/// chained to the cash leg Quill adds after it. The leg refused means the
/// movement does not land either, and a retry of the pair answers `existed`
/// for both.
#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn a_cash_leg_that_fails_takes_the_movement_it_follows_with_it() {
    let h = Harness::new().await;
    let (source, loan, claim, funding, fbo) = (
        new_account_id(),
        new_account_id(),
        new_account_id(),
        new_account_id(),
        new_account_id(),
    );
    h.open(source, 7, AccountFlags::NONE).await;
    for id in [loan, claim] {
        h.open(id, 2, CLAIM).await;
    }
    // The cash accounts are credit-normal and cannot be overdrawn.
    for id in [funding, fbo] {
        h.open(id, 1, CLAIM).await;
    }
    h.send(h.single(source, loan, 100)).await.unwrap();
    h.send(h.single(source, funding, 50)).await.unwrap();

    // A draw of 80 needs 80 of cash in Funding, which holds 50.
    let refused = [
        LedgerTransfer {
            flags: TransferFlags::LINKED,
            ..h.single(loan, claim, 80)
        },
        h.single(funding, fbo, 80),
    ];
    let results = h.ledger.create_transfers(&refused).await.unwrap();
    assert_eq!(results[0], Err(TransferRejection::LinkedEventFailed));
    assert_eq!(results[1], Err(TransferRejection::ExceedsCredits));
    assert_eq!(
        h.state(loan).await.debits_posted,
        0,
        "the draw did not land"
    );
    assert_eq!(h.state(claim).await.credits_posted, 0);
    assert_eq!(h.state(funding).await.debits_posted, 0);
    assert_eq!(h.state(fbo).await.credits_posted, 0);

    // A draw Funding can cover lands as a pair, and so does its retry.
    let draw = [
        LedgerTransfer {
            flags: TransferFlags::LINKED,
            ..h.single(loan, claim, 30)
        },
        h.single(funding, fbo, 30),
    ];
    for attempt in 0..2 {
        let results = h.ledger.create_transfers(&draw).await.unwrap();
        assert!(
            results
                .iter()
                .all(|r| r.as_ref().is_ok_and(|c| c.existed == (attempt == 1))),
            "attempt {attempt}: {results:?}"
        );
    }
    assert_eq!(h.state(claim).await.credits_posted, 30);
    assert_eq!(h.state(fbo).await.credits_posted, 30);
    assert_eq!(h.state(funding).await.debits_posted, 30);
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn refusals_are_grouped_as_the_port_promises() {
    let h = Harness::new().await;
    let (source, claim) = h.funded(100).await;
    let missing = AccountId::new(tb::id());

    assert_eq!(
        h.send(h.single(source, missing, 1)).await,
        Err(TransferRejection::AccountNotFound(Side::Credit))
    );
    let wrong_ledger = LedgerTransfer {
        ledger: h.ledger_no + 1,
        ..h.single(source, claim, 1)
    };
    assert_eq!(
        h.send(wrong_ledger).await,
        Err(TransferRejection::LedgerMismatch)
    );
    assert!(matches!(
        h.send(LedgerTransfer {
            code: 0,
            ..h.single(source, claim, 1)
        })
        .await,
        Err(TransferRejection::Invalid(_))
    ));
    assert!(matches!(
        h.send(h.single(source, source, 1)).await,
        Err(TransferRejection::Invalid(_))
    ));
    // The sort of mistake the shared validation exists to catch in tests.
    for bad in [
        LedgerTransfer {
            code: 0,
            ..h.single(source, claim, 1)
        },
        LedgerTransfer {
            timeout: 5,
            ..h.single(source, claim, 1)
        },
    ] {
        let mine = quill_server::ledger::validate(&[bad]);
        let theirs = h.send(bad).await;
        assert!(mine[0].is_err() && theirs.is_err(), "{bad:?}");
    }
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn a_balancing_debit_moves_no_more_than_the_account_holds() {
    let h = Harness::new().await;
    let (source, claim) = h.funded(250).await;
    let drain = LedgerTransfer {
        flags: TransferFlags::BALANCING_DEBIT,
        ..h.single(claim, source, u128::MAX)
    };
    h.send(drain).await.unwrap();
    let state = h.state(claim).await;
    assert_eq!((state.debits_posted, state.credits_posted), (250, 250));
    let stored = h.ledger.lookup_transfer(drain.id).await.unwrap().unwrap();
    assert_eq!(stored.transfer.amount, 250);
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn transfers_and_balances_are_read_back_by_id_account_and_query() {
    let h = Harness::new().await;
    let (source, claim) = (new_account_id(), new_account_id());
    h.open(source, 7, AccountFlags::NONE).await;
    h.open(claim, 2, CLAIM).await;
    let tag = tb::id() as u64 | 1;
    let tagged = |from, to, amount, code| LedgerTransfer {
        user_data_64: tag,
        code,
        ..h.single(from, to, amount)
    };
    let (a, b, c) = (
        tagged(source, claim, 100, 11),
        tagged(source, claim, 50, 12),
        tagged(claim, source, 30, 11),
    );
    for t in [a, b, c] {
        h.send(t).await.unwrap();
    }

    assert!(
        h.ledger
            .lookup_transfer(new_transfer_id())
            .await
            .unwrap()
            .is_none()
    );
    let found = h.ledger.lookup_transfer(b.id).await.unwrap().unwrap();
    assert_eq!(found.transfer, b);
    assert!(found.timestamp > 0);

    let ids = |v: Vec<quill_server::ledger::LedgerTransferState>| -> Vec<TransferId> {
        v.iter().map(|s| s.transfer.id).collect()
    };
    let mut filter = LedgerAccountFilter::all(claim, 10);
    assert_eq!(
        ids(h.ledger.get_account_transfers(&filter).await.unwrap()),
        [a.id, b.id, c.id]
    );
    filter.reversed = true;
    filter.limit = 2;
    assert_eq!(
        ids(h.ledger.get_account_transfers(&filter).await.unwrap()),
        [c.id, b.id]
    );
    filter = LedgerAccountFilter::all(claim, 10);
    filter.credits = false;
    assert_eq!(
        ids(h.ledger.get_account_transfers(&filter).await.unwrap()),
        [c.id]
    );
    filter = LedgerAccountFilter::all(claim, 10);
    filter.code = 11;
    assert_eq!(
        ids(h.ledger.get_account_transfers(&filter).await.unwrap()),
        [a.id, c.id]
    );

    let balances = h
        .ledger
        .get_account_balances(&LedgerAccountFilter::all(claim, 10))
        .await
        .unwrap();
    let after: Vec<_> = balances
        .iter()
        .map(|b| (b.credits_posted, b.debits_posted))
        .collect();
    assert_eq!(after, [(100, 0), (150, 0), (150, 30)]);

    let query = LedgerQueryFilter {
        user_data_128: 0,
        user_data_64: tag,
        user_data_32: 0,
        ledger: h.ledger_no,
        code: 11,
        timestamp_min: 0,
        timestamp_max: 0,
        limit: 10,
        reversed: true,
    };
    assert_eq!(
        ids(h.ledger.query_transfers(&query).await.unwrap()),
        [c.id, a.id]
    );
}

/// The flags of a transfer, as the names a reader of the ledger knows.
fn flag_names(f: TransferFlags) -> String {
    let all = [
        (TransferFlags::LINKED, "linked"),
        (TransferFlags::PENDING, "pending"),
        (TransferFlags::POST_PENDING_TRANSFER, "post_pending"),
        (TransferFlags::VOID_PENDING_TRANSFER, "void_pending"),
    ];
    let names: Vec<_> = all
        .iter()
        .filter(|(b, _)| f.contains(*b))
        .map(|(_, n)| *n)
        .collect();
    if names.is_empty() {
        "-".into()
    } else {
        names.join("|")
    }
}

/// Prints what is stored under a reference, the way the ledger holds it.
fn dump(title: &str, found: &[quill_server::ledger::LedgerTransferState]) {
    println!("\n== {title}");
    println!(
        "{:>3} {:<8} {:<22} {:>6} {:<8} {:<14} {:>7}",
        "#", "id", "flags", "amount", "pending", "user_data_128", "timeout"
    );
    let short = |n: u128| format!("..{:04x}", n & 0xFFFF);
    let mut rows: Vec<_> = found.to_vec();
    rows.sort_by_key(|s| s.timestamp);
    for (i, s) in rows.iter().enumerate() {
        let t = &s.transfer;
        println!(
            "{:>3} {:<8} {:<22} {:>6} {:<8} {:<14} {:>7}",
            i,
            short(t.id.get()),
            flag_names(t.flags),
            t.amount,
            t.pending_id.map_or("-".into(), |p| short(p.get())),
            short(t.user_data_128),
            t.timeout,
        );
    }
}

fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn several_clearings_keep_one_open_pending_transfer_under_the_reference() {
    let h = Harness::new().await;
    let (source, claim) = h.funded(1_000).await;
    let reference = tb::id() | 1;
    let by_reference = || LedgerQueryFilter {
        user_data_128: reference,
        user_data_64: 0,
        user_data_32: 0,
        ledger: h.ledger_no,
        code: 0,
        timestamp_min: 0,
        timestamp_max: 0,
        limit: 100,
        reversed: false,
    };
    let open = || async {
        let found = h.ledger.query_transfers(&by_reference()).await.unwrap();
        let mut open = active_pending(&found, now_nanos());
        assert_eq!(open.len(), 1, "exactly one open pending transfer: {open:?}");
        open.remove(0)
    };
    // A clearing of `amount` against the open pending transfer, chained as the
    // service would send it.
    let clear = |pending: &quill_server::ledger::LedgerTransferState, amount| {
        TransferRequest::Post {
            id: new_transfer_id(),
            linked: false,
            pending_id: pending.transfer.id,
            amount: Some(Amount::new(amount)),
            user_data: UserData::default(),
            finalize: Finalize::No {
                next_id: new_transfer_id(),
                timeout_secs: 3_600,
            },
        }
        .lower_continuing(h.ledger_no, &pending.transfer)
        .unwrap()
    };

    // t0: a $100 authorization, found later by `reference` alone.
    let t0 = LedgerTransfer {
        flags: TransferFlags::PENDING,
        timeout: 3_600,
        user_data_128: reference,
        ..h.single(claim, source, 100)
    };
    h.send(t0).await.unwrap();
    assert_eq!(open().await.transfer.id, t0.id);

    for (cleared, left) in [(30, 70), (50, 20)] {
        let pending = open().await;
        let chain = clear(&pending, cleared);
        assert_eq!(chain.len(), 2);
        for r in h.ledger.create_transfers(&chain).await.unwrap() {
            r.unwrap();
        }
        let next = open().await;
        assert_ne!(next.transfer.id, pending.transfer.id);
        assert_eq!(next.transfer.amount, left);
        let state = h.state(claim).await;
        assert_eq!(state.debits_pending, left);
    }
    dump(
        "after two clearings: 100 authorized, 30 and 50 cleared, 20 still pending",
        &h.ledger.query_transfers(&by_reference()).await.unwrap(),
    );

    // A clearing against an id that is already posted fails whole: no post,
    // and no second pending transfer appears beside the open one.
    let before = h
        .ledger
        .query_transfers(&by_reference())
        .await
        .unwrap()
        .len();
    let stale = clear(&h.ledger.lookup_transfer(t0.id).await.unwrap().unwrap(), 10);
    let answers = h.ledger.create_transfers(&stale).await.unwrap();
    assert_eq!(answers[0], Err(TransferRejection::PendingAlreadyPosted));
    assert_eq!(answers[1], Err(TransferRejection::LinkedEventFailed));
    assert_eq!(
        h.ledger
            .query_transfers(&by_reference())
            .await
            .unwrap()
            .len(),
        before
    );
    assert_eq!(open().await.transfer.amount, 20);

    // The last 20 settles all that is left: one transfer, nothing stays open.
    let last = open().await;
    let chain = clear(&last, 20);
    assert_eq!(chain.len(), 1);
    h.send(chain[0]).await.unwrap();
    let found = h.ledger.query_transfers(&by_reference()).await.unwrap();
    assert!(active_pending(&found, now_nanos()).is_empty());
    dump("after the last clearing: nothing open", &found);

    let state = h.state(claim).await;
    assert_eq!((state.debits_pending, state.debits_posted), (0, 100));
    assert_eq!(state.credits_posted, 1_000);

    // Posts inherit the reference, which is why the query sees the whole story:
    // t0, then a post and a new pending transfer twice, then the last post.
    assert_eq!(found.len(), 6);
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn purchases_hold_their_own_and_an_increment_replaces_only_its_own() {
    let h = Harness::new().await;
    let (source, claim) = h.funded(1_000).await;
    // `| 1` keeps them non-zero; two ids a tick apart can collapse under it, so
    // the second is derived from the first.
    let ref_a = tb::id() | 1;
    let ref_b = ref_a + 2;
    let under = |reference| LedgerQueryFilter {
        user_data_128: reference,
        user_data_64: 0,
        user_data_32: 0,
        ledger: h.ledger_no,
        code: 0,
        timestamp_min: 0,
        timestamp_max: 0,
        limit: 100,
        reversed: false,
    };
    let hr = &h;
    let open = |reference| async move {
        let found = hr.ledger.query_transfers(&under(reference)).await.unwrap();
        let mut open = active_pending(&found, now_nanos());
        assert_eq!(open.len(), 1, "one open hold per purchase: {open:?}");
        open.remove(0)
    };
    let hold = |reference, amount| LedgerTransfer {
        flags: TransferFlags::PENDING,
        timeout: 3_600,
        user_data_128: reference,
        ..h.single(claim, source, amount)
    };

    // Two swipes back to back, for different purchases.
    let (a, b) = (hold(ref_a, 100), hold(ref_b, 40));
    h.send(a).await.unwrap();
    h.send(b).await.unwrap();
    assert_eq!(h.state(claim).await.debits_pending, 140);

    // An increment of the first to 130: void the old hold, book the new total.
    let replace = |pending: &quill_server::ledger::LedgerTransferState, total| {
        TransferRequest::Replace {
            id: new_transfer_id(),
            linked: false,
            pending_id: pending.transfer.id,
            next_id: new_transfer_id(),
            amount: Amount::new(total),
            timeout_secs: 3_600,
        }
        .lower_replacing(h.ledger_no, &pending.transfer)
        .unwrap()
    };
    let old = open(ref_a).await;
    for r in h
        .ledger
        .create_transfers(&replace(&old, 130))
        .await
        .unwrap()
    {
        r.unwrap();
    }
    assert_eq!(h.state(claim).await.debits_pending, 170);
    let now_open = open(ref_a).await;
    assert_ne!(now_open.transfer.id, old.transfer.id);
    assert_eq!(now_open.transfer.amount, 130);
    assert_eq!(open(ref_b).await.transfer.id, b.id);

    // An increment the claim cannot cover fails whole: the old hold stays.
    let answers = h
        .ledger
        .create_transfers(&replace(&now_open, 5_000))
        .await
        .unwrap();
    assert_eq!(answers[0], Err(TransferRejection::LinkedEventFailed));
    assert_eq!(answers[1], Err(TransferRejection::ExceedsCredits));
    assert_eq!(open(ref_a).await.transfer.id, now_open.transfer.id);
    assert_eq!(h.state(claim).await.debits_pending, 170);

    dump(
        "purchase A: 100 authorized, incremented to 130",
        &h.ledger.query_transfers(&under(ref_a)).await.unwrap(),
    );
    dump(
        "purchase B: 40 authorized, untouched",
        &h.ledger.query_transfers(&under(ref_b)).await.unwrap(),
    );
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn a_chain_left_open_is_refused_and_a_chain_next_to_a_single_is_not_affected() {
    use quill_server::ledger::TransferRejection as R;

    let h = Harness::new().await;
    let (source, claim) = h.funded(100).await;
    let linked = |t: LedgerTransfer| LedgerTransfer {
        flags: t.flags.union(TransferFlags::LINKED),
        ..t
    };
    // [single, a, b(linked, last)]: the single lands, the chain never ends.
    let batch = [
        h.single(source, claim, 1),
        linked(h.single(source, claim, 2)),
        linked(h.single(source, claim, 4)),
    ];
    let answers = h.ledger.create_transfers(&batch).await.unwrap();
    assert!(answers[0].is_ok());
    assert_eq!(answers[1], Err(R::LinkedEventFailed));
    assert_eq!(answers[2], Err(R::LinkedEventChainOpen));
    assert_eq!(h.state(claim).await.account.id, claim);
    assert_eq!(h.state(claim).await.credits_posted, 101);
}

#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn tigerbeetle_answers_every_flag_combination_as_documented() {
    use common::{FlagVerdict, flag_combinations, flag_verdict};
    use tb::CreateTransferStatus as S;

    let h = Harness::new().await;
    let (source, claim) = h.funded(1_000).await;
    for flags in flag_combinations() {
        let resolves = flags.intersects(
            TransferFlags::POST_PENDING_TRANSFER.union(TransferFlags::VOID_PENDING_TRANSFER),
        );
        let status = h
            .transfer(tb::Transfer {
                id: tb::id(),
                debit_account_id: source.get(),
                credit_account_id: claim.get(),
                amount: 1,
                // Names no transfer: only a flags error comes before that.
                pending_id: if resolves { tb::id() } else { 0 },
                flags: tb::TransferFlags(flags.0),
                ..Default::default()
            })
            .await;
        let expected = flag_verdict(flags);
        match expected {
            FlagVerdict::MutuallyExclusive => {
                assert_eq!(status, S::FlagsAreMutuallyExclusive, "{flags:?}")
            }
            FlagVerdict::ClosingNeedsPending => {
                assert_eq!(status, S::ClosingTransferMustBePending, "{flags:?}")
            }
            FlagVerdict::Fine => assert!(
                !matches!(
                    status,
                    S::FlagsAreMutuallyExclusive | S::ClosingTransferMustBePending
                ),
                "{flags:?} was refused for its flags: {status:?}"
            ),
        }
    }
}

/// An account id belongs to the cluster, not to a ledger: TigerBeetle refuses
/// the same id on a second ledger, so two programs cannot hold accounts "of the
/// same id". What the ledger does separate is who can transact with whom.
#[tokio::test]
#[ignore = "needs TigerBeetle"]
async fn an_account_id_belongs_to_one_ledger_and_ledgers_do_not_mix() {
    use quill_server::ledger::BackendError;

    let h = Harness::new().await;
    let (l1, l2) = (h.ledger_no, h.ledger_no + 1);
    let (s1, c1) = h.funded(100).await;
    let (s2, c2) = (new_account_id(), new_account_id());
    for (id, code, flags) in [(s2, 7, AccountFlags::NONE), (c2, 2, CLAIM)] {
        let account = LedgerAccount {
            id,
            ledger: l2,
            code,
            flags,
        };
        h.ledger.create_accounts(&[account]).await.unwrap();
    }
    let on_l2 = |t: LedgerTransfer| LedgerTransfer { ledger: l2, ..t };
    h.send(on_l2(h.single(s2, c2, 7))).await.unwrap();

    // The same account id cannot be opened on the other ledger, and the account
    // it names does not change.
    let clash = h
        .ledger
        .create_accounts(&[LedgerAccount {
            id: c1,
            ledger: l2,
            code: 2,
            flags: CLAIM,
        }])
        .await;
    assert!(matches!(clash, Err(BackendError::Conflict(_))), "{clash:?}");
    let raw = h
        .raw
        .create_accounts(&[tb::Account {
            id: c1.get(),
            ledger: l2,
            code: 2,
            flags: tb::AccountFlags(CLAIM.0),
            ..Default::default()
        }])
        .unwrap()
        .await
        .unwrap();
    assert_eq!(
        raw[0].status,
        tb::CreateAccountStatus::ExistsWithDifferentLedger
    );
    assert_eq!(h.state(c1).await.account.ledger, l1);
    assert_eq!(h.state(c1).await.credits_posted, 100);

    // Accounts of different ledgers cannot transact, whichever ledger the
    // transfer names.
    for ledger in [l1, l2] {
        let across = LedgerTransfer {
            ledger,
            ..h.single(s1, c2, 1)
        };
        assert_eq!(
            h.send(across).await,
            Err(TransferRejection::LedgerMismatch),
            "across ledgers, stamped {ledger}"
        );
    }
    // Nor can a transfer name a ledger its accounts are not on.
    let wrong = on_l2(h.single(s1, c1, 1));
    assert_eq!(h.send(wrong).await, Err(TransferRejection::LedgerMismatch));
    assert_eq!(h.state(c1).await.credits_posted, 100);
    assert_eq!(h.state(c2).await.credits_posted, 7);

    // A transfer id is the cluster's too. Reusing one from the other ledger is
    // a conflict, and neither ledger's data changes.
    let first = h.single(s1, c1, 5);
    h.send(first).await.unwrap();
    let reuse = LedgerTransfer {
        ledger: l2,
        debit_account_id: s2,
        credit_account_id: c2,
        ..first
    };
    let refused = h.send(reuse).await;
    assert!(
        matches!(refused, Err(TransferRejection::Conflict(_))),
        "{refused:?}"
    );
    assert_eq!(h.state(c1).await.credits_posted, 105);
    assert_eq!(h.state(c2).await.credits_posted, 7);
    let stored = h.ledger.lookup_transfer(first.id).await.unwrap().unwrap();
    assert_eq!(stored.transfer.ledger, l1);

    // The same user_data_128 on both ledgers finds each its own.
    let token = tb::id() | 1;
    let hold = |t: LedgerTransfer| LedgerTransfer {
        flags: TransferFlags::PENDING,
        timeout: 3_600,
        user_data_128: token,
        ..t
    };
    h.send(hold(h.single(c1, s1, 10))).await.unwrap();
    h.send(hold(on_l2(h.single(c2, s2, 3)))).await.unwrap();
    for (ledger, amount) in [(l1, 10), (l2, 3)] {
        let found = h
            .ledger
            .query_transfers(&LedgerQueryFilter {
                user_data_128: token,
                user_data_64: 0,
                user_data_32: 0,
                ledger,
                code: 0,
                timestamp_min: 0,
                timestamp_max: 0,
                limit: 10,
                reversed: false,
            })
            .await
            .unwrap();
        assert_eq!(
            found.iter().map(|t| t.transfer.amount).collect::<Vec<_>>(),
            [amount],
            "ledger {ledger}"
        );
    }
}
