# Recipes

Three card flows, from the simplest to the one with two purchases in flight. Each is a request sequence against `TransferService`, and each runs as a test (`recipe_1` to `recipe_3` in `crates/quill-server/tests/transfers.rs`), so the numbers below are what the ledger does.

The examples use a Marqeta card on a BNPL loan claim. Amounts are in cents, and the claim starts with 50,000 (a $500.00 loan). Ids come from the event, never from a random generator, so a redelivered webhook is the same request and changes nothing. See [Transfer ids and the card-processor hot path](integration-guide.md#transfer-ids-and-the-card-processor-hot-path).

## The ideas the recipes use

- **The authorization token is the reference.** Put it in `user_data_128` of the hold. Every later transfer of that purchase carries it too, so one query by that value returns the purchase's whole history. A clearing's `preceding_related_transaction_token` is the authorization token, so a clearing handler has the reference without reading a database.
- **A hold is posted once.** TigerBeetle cannot post against a pending transfer twice. To clear in parts, a post that leaves something over is chained with a new pending transfer for the rest, and the pair lands together or not at all. The new hold has a new id, so find it by the reference with `active_pending`, not by remembering ids.
- **A post of the whole hold finalizes by itself.** `Finalize::No` on a clearing that takes everything that is left leaves nothing to hold, so it posts and stops. You do not need to know that a clearing is the last one.
- **`timeout_secs` is always yours to give.** There is no default, and a continuation does not inherit the timeout of the hold it replaces. The recipes use `0`, which never expires, following the rule in the [integration guide](integration-guide.md#rules-to-keep-this-safe). Use a number if you want the hold to release itself.
- **Several holds can be open at once, one per purchase.** What must never happen is two open under one reference. `active_pending` returns an error if it finds that.

Two helpers appear below.

```rust
/// The authorization: hold `cents` on the claim, against the account that
/// carries in-flight card spend.
fn authorization(auth: TransferId, claim: AccountId, in_flight: AccountId, cents: u128) -> TransferRequest {
    TransferRequest::Pending {
        id: auth,                          // the authorization's `token`
        linked: false,
        debit: claim,
        credit: in_flight,
        amount: Amount::new(cents),
        code: CODE_CARD_SPEND,
        user_data: UserData { u128: auth.get(), ..UserData::default() }, // the reference
        timeout_secs: 0,
        balancing: None,
    }
}

/// A clearing that settles `cents` and keeps the rest held, if there is any.
/// `rest` is the id of the hold that takes over; derive it from the clearing's
/// token in a fixed way (a name-based v5 UUID under your namespace), so a
/// redelivered clearing builds the same request.
fn clearing(clearing: TransferId, hold: TransferId, cents: u128, rest: TransferId) -> TransferRequest {
    TransferRequest::Post {
        id: clearing,                      // the clearing's `token`
        linked: false,
        pending_id: hold,
        amount: Some(Amount::new(cents)),
        user_data: UserData::default(),    // unset: inherits the reference
        finalize: Finalize::No { next_id: rest, timeout_secs: 0 },
    }
}
```

## 1. An authorization and one clearing

A $29.74 purchase that clears once, for the same amount.

```rust
// Authorization webhook: token 198d1132-… becomes `auth`.
transfers.create(&program, USD, &[authorization(auth, claim, in_flight, 2_974)]).await?;

// Clearing webhook: its own token is the id of the post, and
// `preceding_related_transaction_token` is `auth`.
transfers.create(&program, USD, &[TransferRequest::Post {
    id: clearing_token,
    linked: false,
    pending_id: auth,
    amount: Some(Amount::new(2_974)),
    user_data: UserData::default(),
    finalize: Finalize::Yes,               // nothing is left to hold
}]).await?;
```

| Step | Claim balance | Available | Open holds |
|---|---|---|---|
| Authorization | 10,000 | 7,026 | 1 |
| Clearing | 7,026 | 7,026 | 0 |

(The recipe test funds the claim with 10,000.) If the clearing is for less than the authorization, `Finalize::Yes` releases the difference. A redelivered clearing answers `existed` and moves nothing.

## 2. An authorization and several clearings

A $100.00 authorization that the merchant clears as $40.00, $20.00 and $40.00.

```rust
transfers.create(&program, USD, &[authorization(auth, claim, in_flight, 10_000)]).await?;

// For each clearing webhook, in the order they arrive:
let hold = transfers.active_pending(&program, USD, auth.get()).await?.transfer.id;
transfers.create(&program, USD, &[clearing(clearing_token, hold, cents, rest_id)]).await?;
```

| Clearing | Posts | Open hold afterwards | Balance | Available |
|---|---|---|---|---|
| (authorization) | | 100.00 | 500.00 | 400.00 |
| 1 | 40.00 | 60.00 | 460.00 | 400.00 |
| 2 | 20.00 | 40.00 | 440.00 | 400.00 |
| 3 | 40.00 | none | 400.00 | 400.00 |

Available does not move: the part that clears is spent, and the part still held is already out of reach. Clearing 3 takes the whole hold, so it finalizes.

What the ledger stores, read from TigerBeetle after two clearings (`flags` are the transfer's, `ref` is `user_data_128`):

```
# id     flags                amount  pending  ref
0 ..7c8e pending                 100  -        ..7c8d   the authorization
1 ..8af6 linked|post_pending      30  ..7c8e   ..7c8d   clearing 1
2 ..8af7 pending                  70  -        ..7c8d   the rest, a new hold
3 ..e5bc linked|post_pending      50  ..8af7   ..7c8d   clearing 2
4 ..e5bd pending                  20  -        ..7c8d   the rest, a new hold
```

Each post is linked to the pending transfer that follows it, so there is never a moment with the rest unheld or held twice. A retry of a clearing that went through answers `existed`. A clearing built against an id that is already posted, such as the original authorization, is refused with `PendingAlreadyPosted` and writes nothing.

If the merchant stops clearing and the reversal arrives, void whichever hold is open: `active_pending` for the reference, then `TransferRequest::Void { pending_id, .. }`.

### The same over HTTP

Every request is `POST /v1/programs/{program_id}/transfers` with `"currency": "USD"`, and the lookup is a `GET`. The hold is found by `user_data_128`, the field the authorization token was put in.

```jsonc
// Authorization webhook
{ "transfers": [ { "type": "pending", "id": "<auth token>", "debit": "<claim>", "credit": "<in flight>",
                   "amount": "10000", "code": 1, "user_data_128": "<auth token>", "timeout_secs": 0 } ] }

// Before each clearing: which hold is open?
GET /v1/programs/{program_id}/transfers/active-pending?currency=USD&user_data_128=<auth token>
//   -> the transfer object; use its "id" as pending_id

// Clearing webhook: settle 40.00 and keep the rest held under a new id
{ "transfers": [ { "type": "post", "id": "<clearing token>", "pending_id": "<open hold id>",
                   "amount": "4000", "finalize": false,
                   "next_id": "<derived from the clearing token>", "timeout_secs": 0 } ] }
```

The answer is `200` with `{"results": [{"id": "<clearing token>", "status": "created", …}]}`; a redelivered clearing answers `"status": "existed"`. When nothing is held any more the lookup answers `404`. To clear and release a hold in one atomic step, chain them: set `"linked": true` on the post and follow it with a `void` of its `next_id`.

## 3. Two purchases, one cleared in parts

A $100.00 authorization (A) gets a first clearing of $40.00 that may not be the last. A second swipe, for a different purchase (B, $25.00), is authorized before A finishes. Then each purchase's remaining clearing arrives.

```rust
// A: authorized, then a first clearing of 40.00 that keeps 60.00 held.
transfers.create(&program, USD, &[authorization(a, claim, in_flight, 10_000)]).await?;
let hold_a = transfers.active_pending(&program, USD, a.get()).await?.transfer.id;
transfers.create(&program, USD, &[clearing(c1, hold_a, 4_000, rest_1)]).await?;

// B: a different token, so a different reference and a hold of its own.
transfers.create(&program, USD, &[authorization(b, claim, in_flight, 2_500)]).await?;

// The two remaining clearings, each against its own purchase's hold.
let hold_a = transfers.active_pending(&program, USD, a.get()).await?.transfer.id;
transfers.create(&program, USD, &[clearing(c2, hold_a, 6_000, rest_2)]).await?;   // all that is left of A
let hold_b = transfers.active_pending(&program, USD, b.get()).await?.transfer.id;
transfers.create(&program, USD, &[clearing(c3, hold_b, 2_500, rest_3)]).await?;   // all of B
```

| After | Holds open | Balance | Available |
|---|---|---|---|
| A authorized (100.00) | A 100.00 | 500.00 | 400.00 |
| A cleared 40.00 | A 60.00 | 460.00 | 400.00 |
| B authorized (25.00) | A 60.00, B 25.00 | 460.00 | 375.00 |
| A cleared 60.00 | B 25.00 | 400.00 | 375.00 |
| B cleared 25.00 | none | 375.00 | 375.00 |

The two purchases never touch each other. A and B have different references, so `active_pending(a)` and `active_pending(b)` each find one hold, and a clearing for one cannot post the other's.

## When the amount of an authorization changes

An incremental authorization replaces the earlier hold. It is not a second hold under the same reference. Send `TransferRequest::Replace` with the new **total**:

```rust
let hold = transfers.active_pending(&program, USD, auth.get()).await?.transfer.id;
transfers.create(&program, USD, &[TransferRequest::Replace {
    id: void_id,                // the id of the void; derive it from the increment's token
    linked: false,
    pending_id: hold,
    next_id: new_hold_id,       // likewise
    amount: Amount::new(13_000),
    timeout_secs: 0,
}]).await?;
```

It voids the old hold and books the new one as a linked pair. If the claim cannot cover the new total, nothing changes and the old hold stays. See the ledger view of a $100.00 hold replaced by a $130.00 one in the tests (`purchases_hold_their_own_and_an_increment_replaces_only_its_own`).

## Things to check before you rely on this

- **Marqeta's real sequence.** The recipes assume a clearing's `preceding_related_transaction_token` is the authorization's token. For an incremental authorization, the guide says Marqeta's documentation does not say which token a later clearing points to. Test against the sandbox.
- **The reference is the transfer's `user_data_128`, and the owner is not.** The owner is packed into the *account's* `user_data_128`, so the two do not compete; see [User data](integration-guide.md#user-data). Do not pack anything else into a transfer's `user_data_128`: it has to be the authorization token for the hold to be found.
- **Expiry is inferred.** `active_pending` treats a hold as expired once its timestamp plus its timeout has passed, using the local clock. With `timeout_secs: 0` this does not apply.
