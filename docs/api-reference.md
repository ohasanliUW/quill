# API reference

Base path `/v1`. JSON requests and responses (`content-type: application/json`). Errors share one body, described in the [integration guide](integration-guide.md#errors). Ids are hyphenated UUIDs, amounts are decimal strings in minor units, timestamps are RFC 3339 UTC.

Accounts live under a [program](onboarding.md): every account path starts with `/v1/programs/{program_id}`. A program that does not exist is a 404, and so is an account that belongs to a different program, exactly as if it did not exist.

| Method | Path | Purpose |
|---|---|---|
| GET | [`/v1/programs`](#programs) | List programs |
| GET | [`/v1/programs/{program_id}`](#programs) | Get one program |
| POST | [`/v1/programs/{program_id}/accounts`](#open-an-account) | Open an account |
| GET | [`/v1/programs/{program_id}/accounts/{id}`](#get-an-account) | Get one account |
| GET | [`/v1/programs/{program_id}/accounts`](#list-accounts) | List and filter accounts |
| GET | [`/v1/programs/{program_id}/accounts/{id}/balance`](#get-a-balance) | Read a balance from the ledger |
| POST | [`/v1/programs/{program_id}/accounts/{id}/freeze`](#freeze-and-unfreeze) | Block a claim |
| POST | [`/v1/programs/{program_id}/accounts/{id}/unfreeze`](#freeze-and-unfreeze) | Lift a freeze |
| POST | [`/v1/programs/{program_id}/accounts/{id}/close`](#close-an-account) | Sweep a claim's balance and close it |
| GET | [`/v1/programs/{program_id}/accounts/{id}/status-changes`](#status-change-history) | Freeze, unfreeze and close history |
| POST | [`/v1/programs/{program_id}/transfers`](#create-transfers) | Create transfers, singly or in chains |
| GET | [`/v1/programs/{program_id}/transfers`](#list-transfers) | List and filter transfers |
| GET | [`/v1/programs/{program_id}/transfers/{id}`](#get-a-transfer) | Get one transfer |
| GET | [`/v1/programs/{program_id}/transfers/active-pending`](#find-the-open-pending-transfer) | The pending transfer still open under a `user_data_128` |
| GET | [`/v1/programs/{program_id}/accounts/{id}/transfers`](#an-accounts-transfers) | An account's transfers |
| GET | [`/v1/programs/{program_id}/accounts/{id}/balances`](#an-accounts-balance-history) | An account's balance after each transfer |

Outside `/v1`: `GET /healthz` (liveness, `ok`) and `GET /readyz` (`{"postgres": bool, "ledger": bool}`; 200 if both are true, else 503).

## Programs

Programs are declared in YAML and applied at startup (see [onboarding](onboarding.md)). The API only reads them.

`GET /v1/programs` returns an array of programs ordered by `program_id`. `GET /v1/programs/{program_id}` returns one, or 404.

```json
{ "program_id": "acme-debit", "processor": "marqeta", "created_at": "2026-10-02T09:00:00Z" }
```

## Objects

### Account

```json
{
  "id": "0199f3c2-8d1e-7a40-b2c4-5e6f7a8b9c0d",
  "program_id": "acme-debit",
  "type": "customer_claim",
  "kind": "liability",
  "currency": "USD",
  "status": "active",
  "created_at": "2026-10-02T09:15:00Z",
  "activated_at": "2026-10-02T09:15:00Z",
  "frozen_at": null,
  "closed_at": null,
  "details": { "customer": { "account_number": "BO-1001", "external_ref": "cust_8f2a",
                             "custodial_account_id": "0199f3c2-…" } }
}
```

| Field | Type | |
|---|---|---|
| `id` | uuid | Also the TigerBeetle account id |
| `program_id` | string | The program the account belongs to |
| `type` | string | `fbo`, `customer_claim`, `reserve`, `revenue`, `expense`, `suspense`, `settlement`, `equity`, `liability`. Control accounts belong to no program and are not shown |
| `kind` | string | `asset`, `liability`, `equity`, `revenue`, `expense`. Fixed by `type` |
| `currency` | string | `USD`, `EUR`, `GBP`, `JPY` |
| `status` | string | `pending`, `active`, `frozen`, `closed` |
| `created_at`, `activated_at`, `frozen_at`, `closed_at` | timestamp or null | `frozen_at` is set only while frozen |
| `details` | object | Exactly one of the two shapes below |

`details` for claims is `{"customer": {account_number, external_ref, custodial_account_id}}`.

`details` for everything else is `{"internal": {name, description, is_program_account, custodial}}`. `is_program_account` is `true` for a physical account at the bank side and `false` for a book of our own; an FBO is always `true`. `custodial` is `null` except for an FBO, where it is `{sponsor_bank, bank_account_number, account_holder_name}`.

## Open an account

`POST /v1/programs/{program_id}/accounts`

The body is tagged by `type`. Required fields differ per type. All strings must be non-blank.

**`fbo`**

| Field | Type | Limit |
|---|---|---|
| `currency` | string | |
| `name` | string | 200 chars, unique within the program |
| `sponsor_bank` | string | 200 |
| `bank_account_number` | string | 50. Unique with `sponsor_bank` across all programs |
| `account_holder_name` | string | 100 |

**`customer_claim`**

| Field | Type | Limit |
|---|---|---|
| `currency` | string | Must equal the FBO's |
| `account_number` | string | 1 to 50 id characters (`A-Z a-z 0-9 . _ : -`), unique within the program, immutable |
| `external_ref` | string | 1 to 200 id characters, not unique. Your opaque customer reference |
| `custodial_account_id` | uuid | An `active` FBO of the same program |

**`reserve`, `revenue`, `expense`, `suspense`, `settlement`, `equity`, `liability`**

| Field | Type | Limit |
|---|---|---|
| `currency` | string | |
| `name` | string | 200, unique within the program |
| `description` | string | Optional |
| `is_program_account` | boolean | Optional, default `false`: a book of our own that mirrors nothing at the bank. `true` for a physical account at the bank side, such as a reserve or settlement account the bank also holds |
| `offset` | string | Required on a [paired ledger](onboarding.md#paired-ledgers) and refused on any other: the name of the cash account this one moves with, `none` or `self`. A named account must exist, be cash and be on the same ledger and currency. Fixed once the account exists |

`control` is rejected (400), and so is any field not listed above. An `fbo` takes no `is_program_account`: it is the deposit at the bank, so it is always `true`.

**Responses.** The body is the [Account](#account).

| Status | |
|---|---|
| 201 | Created and `active` |
| 202 | Created, `status: "pending"`: the ledger was unreachable. Quill will finish it. |
| 200 | Repeat of an earlier identical request: the existing account (finished first if it was pending) |
| 400 | Invalid input or an unknown field, a currency the program does not work in, wrong-currency claim, custodial account missing, in another program, or not an FBO |
| 404 | No such program |
| 409 | The `account_number` or `name` exists in the program with different fields (`is_program_account` included); duplicate `sponsor_bank` and `bank_account_number`; custodial account not `active` |

## Get an account

`GET /v1/programs/{program_id}/accounts/{id}` returns the [Account](#account), or 404.

## List accounts

`GET /v1/programs/{program_id}/accounts`

| Query | Type | |
|---|---|---|
| `external_ref` | string | A customer's claims |
| `account_number` | string | |
| `type` | string | Account type |
| `currency` | string | |
| `status` | string | |
| `custodial_account_id` | uuid | Claims against one FBO |
| `after` | uuid | Cursor: only accounts created after this one |
| `limit` | integer | Default 50, maximum 200 (larger values are capped) |

Lists the program's accounts only. Filters combine with AND. `external_ref`, `account_number` and `custodial_account_id` only match claims. Results come in creation order.

```json
{ "data": [ /* Accounts */ ], "next_cursor": "0199f3c2-…" }
```

`next_cursor` is `null` on the last page. An unknown or malformed filter value is a 400.

## Get a balance

`GET /v1/programs/{program_id}/accounts/{id}/balance`

```json
{
  "account_id": "0199f3c2-…",
  "currency": "USD",
  "debits_posted": "300",
  "credits_posted": "1000",
  "debits_pending": "200",
  "credits_pending": "0",
  "balance": "700",
  "available": "500"
}
```

| Field | |
|---|---|
| `debits_posted`, `credits_posted`, `debits_pending`, `credits_pending` | Raw ledger counters, unsigned, in minor units |
| `balance` | Signed. Posted net on the account's normal side: credits − debits for liability, equity and revenue; debits − credits for asset and expense. See [debits, credits and balances](integration-guide.md#debits-credits-and-balances) for what a debit or credit does to each type |
| `available` | Signed. `balance` minus the pending amount that would leave the account |

Read from TigerBeetle only. Works on frozen and closed accounts. Returns 404 for an unknown account, for one that is still `pending`, and for one that belongs to another program (each program has its own ledger, and the server knows each ledger's program from memory, so this check needs no Postgres read once a ledger has been seen); 503 if the ledger is unreachable.

## Freeze and unfreeze

`POST /v1/programs/{program_id}/accounts/{id}/freeze`
`POST /v1/programs/{program_id}/accounts/{id}/unfreeze`

```json
{ "reason": "fraud review" }
```

`reason` is required and non-blank. Freeze needs an `active` claim; unfreeze needs a `frozen` one.

**Response**

```json
{ "account": { /* Account */ }, "enforced": true }
```

| Status | |
|---|---|
| 200 | `enforced: true`. The ledger now blocks (or allows) the account |
| 202 | `enforced: false`. Recorded; the ledger was unreachable. It will be applied automatically. Until then the ledger behaves as before the call |
| 400 | Not a customer claim; blank reason |
| 404 | No such account |
| 409 | Account is in the wrong state; or an earlier change is unconfirmed |

## Close an account

`POST /v1/programs/{program_id}/accounts/{id}/close`

```json
{ "sweep_to": "0199f3c2-…", "reason": "customer left" }
```

Moves the whole balance to `sweep_to`, then closes the claim permanently. Requires an `active` customer claim (unfreeze a frozen one first). `sweep_to` must be a different, `active` account of the same program in the same currency; an account of another program is a 404.

Response and status codes are the same as [freeze](#freeze-and-unfreeze). A bad `sweep_to` (missing, same account, other currency) is a 400 or 404; a `sweep_to` that is not active is a 409.

## Status change history

`GET /v1/programs/{program_id}/accounts/{id}/status-changes`

Oldest first. 404 for an unknown account.

```json
[
  { "from_status": "active", "to_status": "frozen", "reason": "fraud review",
    "requested_at": "2026-10-02T10:00:00Z", "synced_at": "2026-10-02T10:00:00Z" }
]
```

`synced_at` is `null` while the ledger has not confirmed the change.

## Transfers

Amounts and `user_data_64` are decimal strings. Ids and `user_data_128` are hyphenated UUIDs. `user_data_32`, `code` and `timeout_secs` are numbers. Zero means unset for the three `user_data_*` fields. Ledger timestamps are decimal strings of nanoseconds since the UNIX epoch, unique and increasing, and they are the paging cursor.

Quill does not interpret `user_data_*`. How you use them is yours to track; the fields are named as in [TigerBeetle](https://docs.tigerbeetle.com/reference/transfer/).

### Create transfers

`POST /v1/programs/{program_id}/transfers`

```json
{
  "currency": "USD",
  "ledger": "core",
  "transfers": [
    { "type": "pending", "id": "198d1132-…", "debit": "<account>", "credit": "<account>",
      "amount": "10000", "code": 1, "user_data_128": "198d1132-…", "timeout_secs": 0 },
    { "type": "single", "id": "0b6e…", "debit": "<account>", "credit": "<account>",
      "amount": "500", "code": 2 }
  ]
}
```

`ledger` names the program's ledger to post to and defaults to `core`; the list and active-pending reads take the same `ledger` query parameter. A program has other ledgers only if its file declares accounts on them (see [named ledgers](onboarding.md#named-ledgers)). Every account of a transfer must be on that ledger, or the request is a 404, and a ledger the program does not have is a 400.

On a [paired ledger](onboarding.md#paired-ledgers), a `single`, or the `post` of a pending transfer, between two accounts held for someone is followed in the same chain by the matching transfer between their cash accounts, which you do not send. A held account against a cash account is a 400. A request's result is the first refusal of its transfers, the added one included. The result also carries an `offset` object (`id`, `status`, `timestamp`, `rejection`, as for a transfer) for the leg that was added, and no `offset` when none was. The leg is chained to its transfer, so both land or neither does. If `offset.rejection.code` is anything but `linked_event_failed`, the leg is why the transfer was refused (Funding cannot cover a draw, say) and the result repeats that cause; if it is `linked_event_failed`, the transfer was refused for its own reason and the leg only followed.

Each transfer is one of these, tagged by `type`. All of them take `id` (the idempotency key) and `linked`.

| `type` | Fields | Does |
|---|---|---|
| `single` | `debit`, `credit`, `amount`, `code`, `user_data_*`, `balancing` | Moves the amount at once. `balancing` (`debit` or `credit`) moves up to the amount, as much as that side allows |
| `pending` | as `single`, plus **`timeout_secs`** | Reserves the amount. `timeout_secs` is required: `0` never expires, anything else voids the hold after that many seconds |
| `post` | `pending_id`, `amount?`, `user_data_*`, `finalize` (default `true`), `next_id?`, `timeout_secs?` | Settles a pending transfer for `amount`, or all of it if unset. See below |
| `replace` | `pending_id`, `next_id`, `amount`, `timeout_secs` | Voids the pending transfer and books a new one under `next_id` for `amount`, the new **total**. `id` is the id of the void. Both land or neither does |
| `void` | `pending_id`, `user_data_*` | Releases a pending transfer |

**Flags.** You never set TigerBeetle's flags yourself; the `type` decides them, and no `type` can produce a combination TigerBeetle's [compatibility matrix](https://docs.tigerbeetle.com/reference/requests/create_transfers/#flags_are_mutually_exclusive) forbids:

| `type` | Ledger flags | Why it is safe |
|---|---|---|
| `single` | none, or `balancing_debit` / `balancing_credit` | Balancing excludes only post and void |
| `pending` | `pending`, plus optionally one balancing flag | Pending excludes only post and void |
| `post`, `void` | `post_pending_transfer` or `void_pending_transfer`, alone | They exclude every other flag, so they take no `balancing`, `timeout_secs` or accounts |
| `replace` | a `void_pending_transfer`, then a `pending` | Two separate transfers, never one with both flags |

**The matrix.** This is TigerBeetle's table of which flags can be set together on one transfer (✓ can, ✗ cannot). A ✗ is `flags_are_mutually_exclusive`. The ledger enforces it, and so does Quill's own validator, which the in-memory ledger uses. Tests check both against this table for all 128 combinations of the seven flags other than `imported`, and Quill's validator with and without `imported` too.

| | `pending` | `post_pending_transfer` | `void_pending_transfer` | `balancing_debit` | `balancing_credit` | `closing_debit` | `closing_credit` | `imported` |
|---|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|
| **`pending`** | | ✗ | ✗ | ✓ | ✓ | ✓ | ✓ | ✓ |
| **`post_pending_transfer`** | ✗ | | ✗ | ✗ | ✗ | ✗ | ✗ | ✓ |
| **`void_pending_transfer`** | ✗ | ✗ | | ✗ | ✗ | ✗ | ✗ | ✓ |
| **`balancing_debit`** | ✓ | ✗ | ✗ | | ✓ | ✓ | ✓ | ✓ |
| **`balancing_credit`** | ✓ | ✗ | ✗ | ✓ | | ✓ | ✓ | ✓ |
| **`closing_debit`** | ✓ | ✗ | ✗ | ✓ | ✓ | | ✓ | ✓ |
| **`closing_credit`** | ✓ | ✗ | ✗ | ✓ | ✓ | ✓ | | ✓ |
| **`imported`** | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | |

In words:

- `pending`, `post_pending_transfer` and `void_pending_transfer` exclude one another: a transfer is at most one of a hold, a post and a void.
- A post or a void excludes every other flag except `imported` (TigerBeetle gives the reason for the balancing flags: posting or voiding a pending transfer never exceeds or overflows an account's limits).
- Everything else combines freely, including both balancing flags together.
- A closing flag also **requires** `pending`. Setting `closing_debit` or `closing_credit` without it is `closing_transfer_must_be_pending`, which the matrix does not show because it is a missing requirement, not a clash.
- Fields follow the flags. Only a pending transfer has a nonzero `timeout` (`timeout_reserved_for_pending_transfer`), and only a post or a void has a `pending_id` (`pending_id_must_be_zero`).

TigerBeetle checks the clashes before the closing requirement, so a post with a closing flag is reported as mutually exclusive, not as missing `pending`.

`linked` goes with any of them, and `imported` and the closing flags are not offered (a closing transfer is how the server freezes an account). A field that belongs to another type, such as `balancing` on a `post`, is refused as an unknown field.

`code` must be set on `single` and `pending`, and cannot be one the server uses itself (1001 to 1003).

**Post.** TigerBeetle posts a pending transfer once. With `finalize: true` (the default) the part not settled is released. With `finalize: false`, the part not settled stays held under a new pending transfer, `next_id`, which expires after `timeout_secs`. `next_id` and `timeout_secs` are required with `finalize: false` and refused with `true`. Settling everything that is left finalizes whatever `finalize` says. The pending transfer needs a non-zero `user_data_128`, and so does the one that replaces it. A post that sets a different `user_data_128` from the pending transfer's is refused; leave it unset to inherit it. `replace` has the same requirements.

**Chains** work as in TigerBeetle. `linked: true` chains a transfer to the one after it, and the first transfer without it ends the chain. A chain lands whole or not at all, and a transfer that is not linked and follows no linked one stands alone, so singles and chains mix in one request. The last transfer of a request cannot be linked. A `post` with `finalize: false`, and a `replace`, are each two ledger transfers that are already chained to each other; `linked` continues the caller's chain from the second.

**Response: 200**, whenever the request reached the ledger. There is one result for each transfer, in order:

```json
{ "results": [
  { "id": "198d1132-…", "status": "created", "timestamp": "1791043200123456789" },
  { "id": "0b6e…", "status": "existed", "timestamp": "1791043200001000000" },
  { "id": "9c1e…", "status": "rejected",
    "rejection": { "code": "exceeds_credits", "message": "exceeds credits" } }
] }
```

- `existed`: the transfer was already there with the same fields, as when a request is retried.
- `rejected`: the ledger refused it. In a failed chain the transfer that caused the failure carries its own code, and every other transfer of the chain is `linked_event_failed`. Transfers outside the chain are unaffected.
- `rejection.code` is one of `conflict` (the id exists with other fields), `linked_event_failed`, `linked_event_chain_open`, `exceeds_credits`, `exceeds_debits`, `account_not_found`, `account_closed`, `ledger_mismatch`, `pending_not_found`, `pending_not_pending`, `pending_already_posted`, `pending_already_voided`, `pending_expired`, `pending_mismatch`, `overflow`, `invalid`.

**400** for a request that is bad as a whole (a `pending` without `timeout_secs`, `finalize: false` without `next_id`, an unknown field, no transfers, an invalid id); **404** for an account that is not the program's, or for the pending transfer a `post` with `finalize: false` or a `replace` has to read. Nothing is written in either case.

### Transfer object

```json
{
  "id": "e5bd…", "debit_account_id": "…", "credit_account_id": "…", "amount": "6000",
  "pending_id": null,
  "user_data_128": "198d1132-b34e-4445-a5ca-2e0fe4a55e26", "user_data_64": "0", "user_data_32": 0,
  "timeout_secs": 0, "code": 1,
  "flags": { "linked": false, "pending": true, "post_pending": false, "void_pending": false,
             "balancing_debit": false, "balancing_credit": false,
             "closing_debit": false, "closing_credit": false },
  "timestamp": "1791043200123456789", "created_at": "2026-10-04T12:00:00.123456789Z"
}
```

`pending_id` is set on a post or void, and names the pending transfer it settled. The transfers the server makes on its own to freeze, sweep and close accounts are not shown anywhere.

### Get a transfer

`GET /v1/programs/{program_id}/transfers/{id}`. 404 for an unknown transfer, or one of another program.

### List transfers

`GET /v1/programs/{program_id}/transfers?currency=USD`

Filters, combined with AND: `user_data_128`, `user_data_64`, `user_data_32`, `code`. `reversed=true` lists newest first. `limit` defaults to 50, at most 200. Returns `{ "data": [transfer…], "next_cursor": "…" | null }`; pass the cursor as `after` for the next page.

### Find the open pending transfer

`GET /v1/programs/{program_id}/transfers/active-pending?currency=USD&user_data_128=…`

Returns the one pending transfer carrying this `user_data_128` that no post or void has settled and that has not expired. A `post` with `finalize: false` and a `replace` give the hold a new id, so look it up here before the next one. 404 if nothing is open (or the value is unset: zero is a 400), and 409 if several are, with their ids in the message. Expiry is worked out from the transfer's timestamp and `timeout_secs` against the server's clock.

### An account's transfers

`GET /v1/programs/{program_id}/accounts/{id}/transfers`

The same filters and paging as [List transfers](#list-transfers) without `currency`, plus `side=debits` or `side=credits` for only the transfers that debit, or credit, the account. Both if unset.

### An account's balance history

`GET /v1/programs/{program_id}/accounts/{id}/balances`

The account's balances after each of its transfers, for proving a balance at a point in time. Paged like the lists above (`after`, `reversed`, `limit`). Only accounts opened with history have it.

```json
{ "data": [ { "timestamp": "1791043200123456789", "debits_pending": "0", "debits_posted": "0",
              "credits_pending": "0", "credits_posted": "100" } ],
  "next_cursor": null }
```
