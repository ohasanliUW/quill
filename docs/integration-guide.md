# Integration guide

How to integrate a fintech's backend with Quill. For the exact request and response shapes, see the [API reference](api-reference.md).

## What Quill is, and is not

Quill is a ledger: **accounts, transactions and reconciliation**. Balances live in TigerBeetle, which is the source of truth. Postgres holds account metadata only.

Quill does not store customer identity, PII or KYC data, not even in its database. Your system owns the customer; Quill stores one opaque string, `external_ref`, which is your id for them. Keep everything else on your side.

**What Quill enforces:** `external_ref` and `account_number` accept only the characters of an id (letters, digits and `. _ : -`), so a name, an email address or a phone number is rejected with a 400. The database repeats the check. **What it cannot enforce:** that the value is truly opaque. `jane.doe` passes. Send a surrogate id (a UUID or your internal customer key), never something derived from personal data. The same goes for free-text fields (`reason`, `description`, `name`): do not put customer details in them.

**What exists today:** programs (read-only, declared in YAML), the accounts API (open, read, list, balance, freeze, unfreeze, close) and the transfers API (create singly or in chains, read, list, find an open hold, balance history). **Not yet available:** a reconciliation API. [Transfer ids](#transfer-ids-and-the-card-processor-hot-path) describes the id convention to build your processing around.

## Concepts

### Programs

A **program** is one card program of a fintech: a processor (Stripe, Marqeta) or a direct network integration, sponsored by a bank. It is Quill's tenant. Every account belongs to exactly one program, every account URL starts with `/v1/programs/{program_id}`, and a program cannot see, freeze, close or sweep into another's accounts: those requests get a 404, as if the account did not exist. A fintech with several programs runs each as its own program.

Programs are not created over the API. An operator declares them in YAML, together with the internal accounts each starts with, and the server applies the files at startup. See [Onboarding a program](onboarding.md). `GET /v1/programs` lists what exists.

Account `name`s and customer `account_number`s are unique **within a program**, so two programs can both have `liabilities:fbo:usd` and a customer `BO-1001`. The one exception is an FBO's bank account (`sponsor_bank` with `bank_account_number`), which is unique across programs, because it is a real account at a real bank.

### Accounts

There are two classes of account.

**Internal accounts** are your own books.

| `type` | Kind | Use |
|---|---|---|
| `fbo` | liability | The pooled custodial deposit at your sponsor bank, held for the benefit of your customers. Credit-normal, as the bank and a BAI2 file see a deposit: money in is a credit, and its balance is the sum of the claims on it. |
| `reserve` | asset | Funds you set aside at the bank. |
| `settlement` | asset | In-flight settlement with a rail or processor. Also a good home for funding and origination flows. |
| `suspense` | asset | In-flight or unexplained amounts, such as provisional credits awaiting a chargeback. Negative by design. |
| `revenue` | revenue | Income, e.g. fees. |
| `expense` | expense | Costs. |
| `equity` | equity | Equity. |
| `liability` | liability | An amount we owe, such as a payable to the card network or the second leg of a loan origination. |

How a debit or a credit moves each type's balance is in [Debits, credits and balances](#debits-credits-and-balances).

Each internal account also says whether it is a **program account** (`is_program_account`). `true` means it is physical: a real account at the bank side, such as a reserve or settlement account the bank also holds. `false`, the default, means a book of our own that mirrors nothing at the bank. An FBO is always `true`. Quill records the flag and returns it; it does not change how the account behaves.

**Customer claims** (`customer_claim`, a liability) are a customer's claim on a share of one FBO deposit. The bank holds one account; you hold a subledger of claims against it. A claim cannot be overdrawn.

A claim must name an FBO (`custodial_account_id`) that is `active`, in the **same currency** and in the **same program**. A customer can hold several claims, so `external_ref` is not unique.

There is one more type, `control`. The server opens one on each of a program's ledgers (one per currency the program works in) and uses it internally for freezes. It is never visible through the API, and you cannot create, freeze or close it.

### Debits, credits and balances

Every transfer names one account to **debit** and one to **credit**, for the same amount. Moving money "from A to B" debits A and credits B. What that does to an account's balance depends on its **kind**, which its type fixes. Each kind has a **normal side**, the side that increases its balance:

| Kind | Normal side | A debit | A credit |
|---|---|---|---|
| asset | debit | increases the balance | decreases it |
| expense | debit | increases the balance | decreases it |
| liability | credit | decreases the balance | increases it |
| equity | credit | decreases the balance | increases it |
| revenue | credit | decreases the balance | increases it |

So, by account type:

| `type` | Kind | Increases with | Decreases with | Can the balance go negative? |
|---|---|---|---|---|
| `fbo` | liability | credit | debit | No. The ledger rejects a debit that would overdraw it, like a claim |
| `reserve` | asset | debit | credit | No. The ledger rejects a credit that would take it below zero |
| `settlement` | asset | debit | credit | Yes |
| `suspense` | asset | debit | credit | Yes, by design |
| `expense` | expense | debit | credit | Yes |
| `customer_claim` | liability | credit | debit | No. The ledger rejects a debit that would overdraw it |
| `liability` | liability | credit | debit | Yes |
| `equity` | equity | credit | debit | Yes |
| `revenue` | revenue | credit | debit | Yes |
| `control` | equity | credit | debit | Only ever moved by zero-amount transfers, so always 0 |

The `balance` the API returns is always signed from the normal side: debits minus credits for an asset or expense, credits minus debits for a liability, equity or revenue. A positive balance means the account holds what its type is for (cash held at the bank for customers, an amount owed). A negative balance means the opposite side has overtaken it. For the types that cannot go negative the ledger enforces that, and a transfer that would break it fails.

The FBO and the claims on it are both credit-normal, so they grow and shrink together. A deposit credits the claim and credits the FBO, each against a debit on an account of its own (a receivable or an origination account). A purchase debits both, again each against a counterpart of its own. Do not move value between a claim and the FBO in one transfer: that would take one down as the other goes up, and the claims would stop adding up to the deposit.

`available` is `balance` minus what pending transfers have reserved to leave the account, which is the pending amount on the opposite side of the normal side. A card authorization hold on a claim is a pending debit of the claim, so it lowers `available` and leaves `balance` unchanged until it settles.

Three examples, as they would look on the `test-fintech` program. The transfers API is not available yet, so this shows how the accounts are meant to move, not an endpoint you can call:

| Event | Debit | Credit | Effect on balances |
|---|---|---|---|
| A customer takes a loan for a purchase: the money originates outside and lands in Funding | `Funding` (asset) | `Loan Origination` (liability) | Funding +10000, Loan Origination +10000 |
| A disputed transaction gets a provisional credit before the network settles it | `Adjustment` (asset) | the customer's claim (liability) | Adjustment +2500 (an amount owed back to us), claim +2500 |
| The chargeback settles and the money comes back | `Settlement` (asset) | `Adjustment` (asset) | Settlement +2500, Adjustment −2500, back to 0 |

### Ids and amounts

- **Account ids** are UUIDs in hyphenated text form, generated by Quill. The id is also the TigerBeetle account id, so code that talks to TigerBeetle directly can use the same value. Ids are time-ordered: sorting by id is sorting by creation time.
- **Transfer ids** are UUIDs in the same text form, but **you** choose them, and they are required. See [Transfer ids](#transfer-ids-and-the-card-processor-hot-path).
- **Transfer codes** are small integers that say what a transfer is for. You choose them, and they have rules. See [Transfer codes](#transfer-codes).
- **Amounts** are integers in the currency's **minor unit** (cents for USD, yen for JPY), sent as **decimal strings** (`"1050"`, not `1050`). They are 128-bit values that JSON numbers cannot represent. Never use floats.
- **Balances** can be negative, so they are signed strings (`"-150"`). The four raw counters are never negative.
- **Currencies** are ISO 4217 codes. Supported today: `USD`, `EUR` and `GBP` (2 decimal places) and `JPY` (none). Each program has a separate ledger for each currency, and an account's currency cannot change.
- **Timestamps** are RFC 3339 in UTC.

### Account lifecycle

```
pending → active ⇄ frozen → closed
```

- `pending`: recorded, but not yet confirmed in the ledger. It cannot transact. This happens only if the ledger was unreachable when you opened it.
- `active`: open for business.
- `frozen`: every transfer to and from the account is blocked. The balance is kept. Reversible.
- `closed`: final. The balance was swept to another account.

Quill finishes `pending` accounts on its own (a background sweep every 30 seconds by default), and you can finish one at once by repeating your open request.

## Opening accounts

`POST /v1/programs/{program_id}/accounts`, with a body tagged by `type`. The FBO is usually declared in the program's YAML. If you open one yourself, do it first, then the claims against it:

```sh
curl -sX POST localhost:8080/v1/programs/acme-debit/accounts -H 'content-type: application/json' -d '{
  "type": "fbo", "currency": "USD", "name": "liabilities:fbo:acme-bank:usd",
  "sponsor_bank": "Acme Bank", "bank_account_number": "123456",
  "account_holder_name": "Fintech Inc"
}'

curl -sX POST localhost:8080/v1/programs/acme-debit/accounts -H 'content-type: application/json' -d '{
  "type": "customer_claim", "currency": "USD", "account_number": "BO-1001",
  "external_ref": "cust_8f2a", "custodial_account_id": "<fbo id>"
}'
```

Naming conventions:

- **`name`** (internal accounts): a colon-delimited path with the kind first, e.g. `revenue:fees:usd`. Unique across Quill.
- **`account_number`** (claims): the number your customer and sponsor bank see. Unique, never reused, never changed. You choose it. 1 to 50 id characters.
- **`external_ref`** (claims): your customer id. Opaque to Quill. 1 to 200 id characters.

### Retrying an open

Opening is **safe to retry**. A claim is identified by its `account_number`, every other account by its `name`. If you send a request for a key that already exists:

- with the **same fields**, you get the existing account back (HTTP 200), and if it was left `pending`, Quill finishes opening it first;
- with **different fields**, you get **409**. That is a clash, not a retry.

So, after a timeout or a dropped connection, send the same request again. Do not generate a fresh `account_number` for a retry, or you will create a second account.

| Response | Meaning |
|---|---|
| 201 | Created and active |
| 202 | Created but still `pending`: the ledger was unreachable. Nothing to retry; Quill will finish it. |
| 200 | Your request repeated an earlier one; this is that account |

## Reading accounts and balances

- `GET /v1/programs/{program_id}/accounts/{id}` returns one account.
- `GET /v1/programs/{program_id}/accounts` lists accounts, filtered and paginated. To find a customer's claims, filter on `external_ref`. To check whether you already opened a claim, filter on `account_number`.
- `GET /v1/programs/{program_id}/accounts/{id}/balance` returns the balance from TigerBeetle. It never touches Postgres, so it is cheap and always current.

Listing walks in creation order. Each page returns `next_cursor`; pass it back as `after` until it is `null`:

```sh
curl 'localhost:8080/v1/programs/acme-debit/accounts?type=customer_claim&limit=100'
curl 'localhost:8080/v1/programs/acme-debit/accounts?type=customer_claim&limit=100&after=<next_cursor>'
```

### Reading a balance

```json
{
  "account_id": "…", "currency": "USD",
  "debits_posted": "300", "credits_posted": "1000",
  "debits_pending": "200", "credits_pending": "0",
  "balance": "700", "available": "500"
}
```

- `balance` is the posted balance on the account's **normal side**: credits minus debits for a claim and for an FBO, which grow together.
- `available` is `balance` minus what pending transfers have reserved to leave the account (a card authorization hold, for example). **Use `available` to decide whether a customer can spend.**
- A frozen or closed account still reports its balance.
- An account that is `pending` is not in the ledger yet, so its balance request returns 404.

## Freezing, unfreezing and closing

Only **customer claims** can be frozen or closed. These are per-customer controls (fraud, compliance, disputes). Freezing your FBO would stall every customer at once, so Quill does not allow it.

Each call takes a mandatory `reason`, which is stored in the account's history (`GET …/status-changes`).

### Freeze and unfreeze

`POST /v1/programs/{program_id}/accounts/{id}/freeze` and `…/unfreeze`.

A freeze **closes the account in TigerBeetle**, so every transfer in either direction fails at the ledger. Quill does not need to be consulted for each transaction, which is what keeps a card authorization on the fast path. Unfreezing restores the account with its balance unchanged.

Things to know before you rely on it:

1. **A freeze blocks credits as well as debits.** A frozen account cannot receive money either. The "money may arrive, none may leave" rule cannot be expressed this way.
2. **Pending holds cannot be settled while frozen.** A hold placed before the freeze can neither be posted nor voided until you unfreeze; it can only expire. To settle one, unfreeze, post, and freeze again.
3. **A freeze needs an `active` account.** Freezing a frozen, closed or pending account is a 409.

### Close

`POST /v1/programs/{program_id}/accounts/{id}/close` with `{"sweep_to": "<account id>", "reason": "…"}`.

Closing **moves the entire balance** to `sweep_to`, then closes the account for good. It cannot be undone. The destination must be a different account in the same currency and `active`. For a claim, that is typically a payout or settlement account. A frozen claim must be unfrozen before it can be closed.

### 200 versus 202

If TigerBeetle is unreachable, the change is still **recorded** and will be applied as soon as the ledger is back, but it is not enforced yet. The response then has HTTP **202** and `"enforced": false`.

- A freeze with `enforced: false` is **not protecting you yet**: the account can still transact. If a freeze is urgent, treat 202 as "retry or escalate", not as success.
- While a change is unconfirmed, any further status change on the same account returns 409.

You do not need to resend a change that returned 202.

### Retrying a status change

Freeze, unfreeze and close are not idempotency-keyed. If a call times out and you do not know the outcome, **read before you retry**:

```sh
curl localhost:8080/v1/programs/acme-debit/accounts/<id>
curl localhost:8080/v1/programs/acme-debit/accounts/<id>/status-changes
```

If the account already has the status you wanted, you are done. If you retry anyway, you get a 409 rather than a duplicate change.

## Transfer ids and the card-processor hot path

Unlike account ids, a **transfer id is chosen by the caller and is required**. Quill never makes one up for you. The id does two jobs:

- **It is the idempotency key.** Sending the same id with the same fields again changes nothing and answers "already exists". The same id with different fields is a conflict.
- **It is how a later transfer finds an earlier one.** Posting or voiding a pending transfer names it by its id (`pending_id`) and nothing else. The accounts and the amount come from the pending transfer.

Ids are unique across the whole ledger, not per program.

### Why not generate a random id for every transfer

You can: `TransferId::generate()` in the Rust SDK returns a time-ordered id that is unique without any coordination. That is the right choice for transfers that start with you, such as a payout, a fee or a ledger adjustment.

For a card authorization it costs you a database lookup. You create a hold when the authorization arrives. Days later the clearing arrives, and to post it you need the hold's id. If that id was random, you had to save it somewhere, keyed by something the clearing carries, and read it back on every clearing. That read sits on the hot path, needs its own storage, and is one more thing to lose.

### Derive the id from the processor's UUID instead

Processors give every event a unique token, and a clearing refers to the authorization it settles. Use those tokens as the transfer ids:

1. When the authorization arrives, use its token as the **id of the pending transfer**.
2. When the clearing arrives, use the token it carries for the authorization it settles as the **`pending_id`** of the post. You already have the id in the event, so there is nothing to look up.
3. Use the clearing's own token as the **id of the post**.

Quill transfer ids are UUIDs in their text form, so the token goes in as it is. A UUID and the 128-bit id map to each other exactly, in both directions:

```rust
use quill_sdk::TransferId;

// From text, in any case:
let hold: TransferId = "198d1132-b34e-4445-a5ca-2e0fe4a55e26".parse()?;
// From a `uuid::Uuid` you already hold:
let hold = TransferId::try_from_uuid(token)?;
// No vendor id to use:
let fresh = TransferId::generate();
```

`try_from_uuid` and `parse` refuse the all-zero and all-ones values, which the ledger reserves. A missing token that defaulted to the nil UUID is rejected with an error rather than becoming a transfer.

### Example: Marqeta

The payloads are abbreviated to the fields that matter here, and follow Marqeta's public documentation for [JIT Funding messages](https://www.marqeta.com/docs/core-api/gateway-jit-funding-messages), [transactions](https://www.marqeta.com/docs/developer-guides/about-transactions) and [webhooks](https://www.marqeta.com/docs/developer-guides/about-webhooks). Check them against the API version you are on.

**1. The JIT Funding request.** Marqeta asks your gateway to approve a purchase. The top-level `token` identifies this authorization transaction:

```json
{
  "type": "authorization",
  "state": "PENDING",
  "token": "198d1132-b34e-4445-a5ca-2e0fe4a55e26",
  "user_token": "user-158634",
  "card_token": "card-158634",
  "amount": 29.74,
  "currency_code": "USD",
  "gpa_order": {
    "token": "b849f8a2-77a6-4745-bbb3-1dd8710427fa",
    "amount": 29.74,
    "jit_funding": {
      "token": "0b199f94-2d5c-4fc4-9357-be998eaeebfd",
      "method": "pgfs.authorization",
      "user_token": "user-158634",
      "amount": 29.74
    }
  }
}
```

You decide whether the customer's claim can cover it (use `available`, not `balance`). If it can, you create a **pending** transfer with `id = 198d1132-b34e-4445-a5ca-2e0fe4a55e26`, the top-level `token`. It debits the customer's claim and credits the account your in-flight card spend sits in. Set `user_data_128` to the same token: it is the [group id](#on-a-transfer-a-group-id) that finds this purchase's open hold after a partial clearing. Pass `timeout_secs: 0` (see [the rules below](#rules-to-keep-this-safe)). Then you answer Marqeta.

Do not confuse the two tokens. Marqeta requires the `jit_funding.token` in your response to **match the request's** `gpa_order.jit_funding.token` (`0b199f94…`), which is a different value. That token is Marqeta's business and never reaches Quill. The transaction `token` is the one that later events point back to.

**2. The clearing,** days later. Marqeta sends it as a transaction webhook, whose body is a `transactions` array. It has its own `token`, and `preceding_related_transaction_token` points back at the authorization:

```json
{
  "transactions": [{
    "type": "authorization.clearing",
    "state": "COMPLETION",
    "token": "5b0f6e8e-9b64-4a36-a0cb-52f6d1a3b3a7",
    "preceding_related_transaction_token": "198d1132-b34e-4445-a5ca-2e0fe4a55e26",
    "amount": 29.74,
    "currency_code": "USD",
    "card_token": "card-158634",
    "user_token": "user-158634"
  }]
}
```

**3. The reversal,** when the merchant cancels before clearing. It has the same shape as the clearing, with `type` `authorization.reversal`, its own `token`, and `preceding_related_transaction_token` set to the authorization's token. The handler voids the hold: `id` is the reversal's `token`, `pending_id` is the authorization's token. Like the clearing, it reads nothing from your database, and a redelivered reversal is answered "already exists".

A reversal that arrives after the clearing finds the hold already posted and is refused; one that arrives twice for different amounts is a conflict. Both are cases to log, not retry.

(A JIT Funding program is also told about a clearing through its gateway, as an informative message with method `pgfs.authorization.capture`. This guide uses the webhook; check which fields the gateway message carries before you build on it instead.)

| Marqeta field | Becomes |
|---|---|
| authorization `token` | `id` of the pending transfer |
| clearing `preceding_related_transaction_token` | `pending_id` of the post |
| clearing `token` | `id` of the post |
| clearing `amount` | amount of the post, in minor units |
| reversal `preceding_related_transaction_token` | `pending_id` of the void |
| reversal `token` | `id` of the void |

The clearing handler reads nothing from your database. It takes the three fields out of the payload, builds the post, and sends it. Any instance can handle any clearing, and the outcome does not depend on a cache that could have been flushed.

Two practical points:

- **The authorization step still needs the customer's claim.** It has to know which account to debit, and Marqeta gives you `card_token` and `user_token`. Keep that mapping on your side and cache it: the account a card belongs to does not change, and neither does the account's id. Only the authorization needs it. A post takes its accounts from the pending transfer.
- **Convert the amount without a float.** Marqeta sends amounts as decimal numbers in major units (`29.74`). Quill takes integers in the minor unit as strings (`"2974"`). Parse the decimal text, use the currency's exponent, and never go through `f64`.

### Retries and redelivered webhooks

Because every id comes from the event, a redelivered event is the same request, and the ledger tells you so. This matters with Marqeta: its webhooks can arrive more than once and out of order, and a failed delivery is retried with growing delays for up to about 12 days (10 attempts). Answer 200 once you have processed an event, or Marqeta sends it again.

| What happened | Result |
|---|---|
| The authorization is sent again | The same hold answers "already exists". No second hold. |
| The clearing webhook is delivered twice | The same post answers "already exists". The balance moves once. |
| The post uses a **random** id instead of the clearing token | The second attempt fails: the hold is already posted. You cannot tell that from a real second clearing. Use the clearing token. |
| A token is reused with a different amount or account | Conflict. Treat it as an error, not a retry. |

### Rules to keep this safe

- **Use a vendor token for exactly one transfer.** An authorization token is the id of the hold and nothing else. If two different transfers use one token, the second is a conflict.
- **Only use tokens the vendor guarantees are unique.** Ids are unique across all programs. A token that two customers or two vendors could both produce would collide. Do not build ids from anything a customer can choose.
- **A vendor id that is not a UUID** (Stripe's are text such as `iauth_…`) can still be used with no lookup: hash it to 128 bits in a fixed way, such as a name-based (v5) UUID under a namespace you fix per vendor, and use that. Everyone who does the same hashing gets the same id.
- **Create the hold with `timeout_secs: 0`, and void it when Marqeta sends the reversal.** The timeout is a required field with no default. A hold with a timeout expires on its own, and an expired hold cannot be posted, so a clearing that arrives late would fail. With `0` the hold stays until Marqeta's `authorization.reversal` or the clearing resolves it. Marqeta's documentation does not say when an authorization that never clears expires, so a hold whose reversal never arrives would stand indefinitely; reconcile open holds against Marqeta periodically.
- **A frozen claim cannot settle a hold.** See [Freeze and unfreeze](#freeze-and-unfreeze).

### Cases the token mapping does not cover

A pending transfer is resolved **once**: posted in full or in part, or voided, and then it is finished. Marqeta's documentation describes events that do not fit that, and Quill does not decide for you how to record them. Settle each before you go live.

- **Split clearings.** One authorization can clear in parts (Marqeta's example is a $100 authorization cleared as $40, then $20). TigerBeetle posts a hold once, so a post that should leave the rest held is chained with a new hold for the rest (`Finalize::No`), found again by the authorization token as `user_data_128`. See [Recipes](recipes.md). A **partial reversal** leaves part of the hold standing and is the same case.
- **A clearing with no `preceding_related_transaction_token`.** Marqeta says it does not link every clearing to its authorization, because the card networks give it too little to match on. It then settles the clearing itself (as `pgfs.force_capture`) with no preceding token. There is no hold to post. Record it as a single-phase transfer whose id is the clearing's `token`.
- **Incremental authorizations.** An increase arrives as a further authorization that carries a `preceding_related_transaction_token` for the one before it. It replaces the earlier hold rather than adding to it: send `TransferRequest::Replace` with the new total (see [Recipes](recipes.md#when-the-amount-of-an-authorization-changes)). The documentation does not say which token a later clearing then points to. Test against the sandbox before you rely on it.

## Transfer codes

Every transfer you create carries a `code`: an integer from 1 to 65535 that says what the transfer is for, such as a card purchase, a fee or a payout. TigerBeetle gives codes no meaning of its own. Quill does not either. The codes are yours to define, and they are what you filter on later to find, say, every fee in a day.

The rules:

- **Required on a single or pending transfer.** There is no default. Zero is refused.
- **Not 1001, 1002 or 1003.** Quill uses those for the transfers it makes itself: 1001 freezes an account, 1002 sweeps the balance when closing, 1003 closes the account. A transfer of yours with one of these codes is refused, so that your transfers can never be mistaken for, or hidden as, those. Transfers with codes 1001 and 1003 are also hidden from transfer listings and lookups, because their counterparty is a control account. A sweep (1002) is shown: it moves real balance between real accounts.
- **Not set on a post or a void.** They inherit the code of the pending transfer they settle. Leave it unset. If you do set one, it must match the pending transfer's, or TigerBeetle refuses the post or void.
- **Fixed once the transfer exists.** Sending the same id again with a different code is a conflict, like any other changed field.
- **Not the account type codes.** Accounts have codes too (1 to 10, one per account type), but that is a separate thing and does not limit what you use for transfers.

Pick the codes once, write them down, and keep them stable: a code is part of the transfer's permanent record, and nothing can change it afterwards. A short list is enough, for example:

| Code | Meaning |
|---|---|
| 1 | Card purchase |
| 2 | Card refund |
| 3 | Fee |
| 4 | Payout |

This table is an example, not something Quill defines. For anything finer than a code, such as the event a transfer belongs to, use the [`user_data` fields](#user-data), which you can also filter on.

## User data

TigerBeetle lets both accounts and transfers carry three identifiers of your own (`user_data_128`, `user_data_64`, `user_data_32`). They are stored with the record and indexed. This guide suggests one use for each of the 128-bit fields:

| Where | `user_data_128` holds | Why |
|---|---|---|
| **The account** | Who owns it, and which loan | Anyone holding an account id can tell the owner from the ledger, with no database lookup |
| **A transfer** | A group id shared by related transfers | Finds every transfer that belongs to one business event, and the one open hold of a card purchase |

`user_data_64` and `user_data_32` stay free on both. A transfer already points at its two accounts, so it needs no owner of its own: read the owner from the account it moves money to or from.

### On the account: who owns it

> **Status: a convention for integrators to design around. Opening an account through the API does not accept user data yet.**

An account in TigerBeetle cannot be edited after it is created, so the owner is set once, when the account is opened. Pack two 64-bit halves into `user_data_128`. The example assumes a user id of the form `1234-5678-ABCD` and a loan id of 8 characters; adapt the packing to the formats of your own ids:

```
 account user_data_128
 |<-------- 64 bits -------->|<-------- 64 bits -------->|
 |        loan id            |        user id            |
 |  8 raw bytes              | 16 bits | 16 bits | 32 bits|
 |  (0 if not a loan account)|  1234   |  5678   |  ABCD  |
```

- **Right half, the user id.** The user id looks like `1234-5678-ABCD`: four digits, four digits, four uppercase letters. Take the first group as a number in 16 bits, the second group as a number in 16 bits, and the four letters as their 4 ASCII bytes in the last 32 bits. This loses nothing: the groups are fixed width, so the leading zeros come back when you print each number with four digits.
- **Left half, the loan id.** A loan id is 8 bytes once its hyphen is removed. Read those 8 bytes as one big-endian 64-bit number.
- **Depository accounts have no loan,** so their left half stays `0`. Accounts that belong to a loan carry both halves.
- **Accounts that belong to no customer** (your own books: the FBO, settlement, revenue) leave the whole field `0`, which means unset.

```rust
/// "1234-5678-ABCD" -> 16 + 16 + 32 bits. None for anything that is not that shape.
fn pack_user_id(id: &str) -> Option<u64> {
    let b = id.as_bytes();
    if b.len() != 14
        || b[4] != b'-'
        || b[9] != b'-'
        || !b[..4].iter().chain(&b[5..9]).all(u8::is_ascii_digit)
        || !b[10..].iter().all(u8::is_ascii_uppercase)
    {
        return None;
    }
    let first: u64 = id[..4].parse().ok()?;
    let second: u64 = id[5..9].parse().ok()?;
    let letters = u32::from_be_bytes(b[10..14].try_into().ok()?);
    Some(first << 48 | second << 32 | u64::from(letters))
}

fn unpack_user_id(v: u64) -> String {
    let letters = (v as u32).to_be_bytes();
    format!("{:04}-{:04}-{}", v >> 48, (v >> 32) & 0xFFFF, String::from_utf8_lossy(&letters))
}

/// A loan id is 8 bytes once its hyphen is removed. The bytes are the number.
fn pack_loan_id(id: &str) -> Option<u64> {
    let bytes: Vec<u8> = id.bytes().filter(|b| *b != b'-').collect();
    let bytes: [u8; 8] = bytes.try_into().ok()?; // exactly 8 bytes, or None
    bytes.iter().all(|b| b.is_ascii_graphic()).then(|| u64::from_be_bytes(bytes))
}

/// Loan in the left half (0 if none), user in the right.
fn account_user_data(loan: Option<u64>, user: u64) -> u128 {
    u128::from(loan.unwrap_or(0)) << 64 | u128::from(user)
}

// Reading it back:
//   user = unpack_user_id(value as u64)
//   loan = (value >> 64) as u64   (0 means no loan; otherwise its 8 bytes)
```

The values below are made up:

| | Value |
|---|---|
| User id `1234-5678-ABCD` | `0x04D2162E41424344` (347364509180117828) |
| Loan id `A1B2-C3D4`, hyphen removed `A1B2C3D4` | `0x4131423243334434` (4697608669967369268) |
| `user_data_128` of a loan account | `0x413142324333443404D2162E41424344` |
| `user_data_128` of a depository account | `0x000000000000000004D2162E41424344` |

Why this packing:

- **Never zero for a customer.** The last group is letters, and the smallest, `AAAA`, is `0x41414141`. So a customer account is never mistaken for "unset".
- **Same order as the text.** Sorting the packed numbers sorts the ids the same way as sorting their text.
- **Nothing to keep.** There is no hash and no mapping table, so there are no collisions. It is also the same user id that you already store as the claim's `external_ref`, so the two never need reconciling: derive one from the other.

How it saves lookups:

- **From a transfer to its owner.** The transfer names the accounts it debits and credits. Fetch those accounts from the ledger, which Quill already does in one batched read for every transfer request, and decode `user_data_128`. There is no Postgres read and no call to the processor.
- **From an account id to its owner,** for a card authorization, a balance check or a feed, the same way.
- **From an owner to their accounts** still goes through Postgres: list accounts filtered by `external_ref`. TigerBeetle matches a filter against the **whole** field, so a search for one `user_data_128` finds only accounts with exactly that loan and user. It cannot find every account of one user across all their loans.

Because TigerBeetle cannot edit an account, a wrong owner cannot be fixed afterwards, and opening the same account again with a different owner is a conflict. **Validate strictly before you open the account.** The user id must match `[0-9]{4}-[0-9]{4}-[A-Z]{4}`, and the code above returns `None` otherwise. The loan hyphen does not come back from the packed bytes: put it back where your own format has it.

### On a transfer: a group id

One event in your business often becomes several transfers: a card purchase with its hold, the settlement, an interchange fee and a revenue share; a refund and its reversal. Give them all the **same `user_data_128`** and one query finds the whole set.

- **Make it a UUID.** Use the identifier of the event that started it, such as the processor's authorization token, or a fresh one from `TransferId::generate()`. Both are 128 bits, converted the way [transfer ids](#transfer-ids-and-the-card-processor-hot-path) are.
- **Set it on every transfer of the event.** A post or a void inherits it from the pending transfer when you leave it unset, so a hold and its settlement share it automatically. Set it yourself on the transfers that are not posts or voids, such as the fee.
- **Find them.** Query the program's transfers by `user_data_128`, or filter one account's transfers by it. It works because every transfer of the event carries the identical value.
- **It is not an idempotency key.** Quill still uses the transfer id for that. Many transfers share a group id; each has its own id.
- **Zero means unset.** Do not use the nil UUID as a real group.

#### The open hold of a purchase

For a card purchase the group id is the authorization token, and it also finds the purchase's hold. A partial clearing (`Finalize::No`) and an incremental authorization (`Replace`) each replace the hold with a new pending transfer under a new id, so the id the authorization began with goes stale. The group id does not. `GET /v1/programs/{program_id}/transfers/active-pending?currency=USD&user_data_128=…` queries it and returns the pending transfer that no post or void has resolved and that has not expired. See the [API reference](api-reference.md#find-the-open-pending-transfer) and [Recipes](recipes.md).

- **One open hold per group id.** A fee or a settlement under the same group id is a single-phase transfer, which is never pending, so it does not count. Do not create a second *pending* transfer under a group id that already has one: replace the first. The lookup answers 409 if it finds two, and 404 if the hold was posted in full, voided or has expired.
- **Different purchases have different group ids,** so many holds can be open on one claim at the same time.
- **A group id is required to continue or replace a hold.** `Finalize::No` and `Replace` refuse a pending transfer whose `user_data_128` is zero, because the new hold could not be found afterwards. They also refuse a post that sets a different `user_data_128` from the hold's.
- **The owner is not in this field.** It is on the account, so the group id is free to be the event.

### Things to know

- **Fixed once the record exists.** Sending the same transfer id again with different user data is a conflict.
- **Opaque ids only.** The same rule as everywhere else in Quill: the values are your own identifiers (customer ids, UUIDs), not a name, an email address or a phone number.

## Errors

Every non-2xx response has the same body:

```json
{ "error": { "code": "conflict", "message": "account … has a status change the ledger has not confirmed yet" } }
```

| HTTP | `code` | When |
|---|---|---|
| 400 | `bad_request` | Malformed JSON, id or query string; blank or over-long field; unsupported currency; a rule violation such as freezing a non-claim |
| 404 | `not_found` | No such account (or, for balances, not in the ledger yet) |
| 409 | `conflict` | Key already used with different fields; wrong state for the action; an earlier change unconfirmed |
| 503 | `unavailable` | TigerBeetle could not be reached for a request that needs it right now, such as a balance read. Retry. |
| 500 | `internal` | Server-side fault. The cause is logged, not returned. |
| 408 | (none) | The request exceeded the server's timeout (30 seconds by default) |

Match on `code`, not on `message`: messages are for people and may change. The Rust SDK exposes the codes as `quill_sdk::ErrorCode`.

## Using the Rust SDK types

`quill-sdk` has the request and response types, so a Rust client and the server agree on the wire format by construction. It does not include an HTTP client yet; use any HTTP library with these types:

```rust
use quill_sdk::{AccountView, Currency, OpenAccountRequest};

let request = OpenAccountRequest::CustomerClaim {
    currency: Currency::Usd,
    account_number: "BO-1001".into(),
    external_ref: "cust_8f2a".into(),
    custodial_account_id: fbo_id,
};
// POST it as JSON, then deserialize the response:
let account: AccountView = response.json().await?;
```

## Operating notes

- **No authentication.** Quill has no auth of its own. Deploy it on a private network behind your gateway or mTLS, and do not expose it to the internet.
- **Health.** `GET /healthz` is liveness and checks nothing else. `GET /readyz` returns 200 only when both Postgres and TigerBeetle are reachable (503 otherwise), with a body saying which one is down.
- **Configuration** is by flag or environment variable:

  | Variable | Default | |
  |---|---|---|
  | `DATABASE_URL` | required | Postgres connection string |
  | `TIGERBEETLE_ADDRESSES` | `127.0.0.1:3000` | Comma-separated replica addresses |
  | `TIGERBEETLE_CLUSTER_ID` | `0` | The id the cluster was formatted with |
  | `TIGERBEETLE_TIMEOUT_SECS` | `5` | How long to wait for the ledger |
  | `QUILL_LISTEN_ADDR` | `0.0.0.0:8080` | |
  | `QUILL_PROGRAMS_DIR` | unset | Directory of [program YAML files](onboarding.md), applied at startup |
  | `QUILL_SWEEP_INTERVAL_SECS` | `30` | Finishes pending accounts and unconfirmed changes; `0` disables |
  | `QUILL_REQUEST_TIMEOUT_SECS` | `30` | |
  | `QUILL_DB_MAX_CONNECTIONS` | `10` | |
  | `QUILL_SKIP_MIGRATIONS` | `false` | Migrations run at startup unless set |
  | `QUILL_LOG_FORMAT` | `pretty` | `json` for production |

- **Startup** checks that TigerBeetle is reachable, loads the ledger ids into memory, then applies the program files, and fails loudly if it is not or a file does not apply. A program's ledger and control account for each currency are created when the program is onboarded; a request never creates one.
- **Running locally:** see the [README](../README.md) (`make up`, `make run`).
