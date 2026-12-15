# TigerBeetle Ledger Guide: the Bar for a Postgres Ledger

Purpose: record how TigerBeetle (TB) does ledgering, ignoring its consensus, storage and performance
internals, so a Postgres ledger can be measured against it.

How to read this document:
- **Parts 1-10** describe what TB does. Every claim cites the file and line in `tigerbeetle/src/`
  (or `tigerbeetle/docs/`) that I read.
- **Part 11 onward** is my proposal for Postgres. It is a sketch and has not been run.
  Treat it as a starting point.
- Line numbers refer to the checkout in this directory and will drift on upgrade.

---

## Table of contents

1. Where the logic lives
2. The data model
3. Core principle: double entry as the only write primitive
4. Immutability and corrections
5. Balance constraints (the account flags)
6. Transfer lifecycle: plain, pending, post, void, expire
7. Balancing transfers and closing accounts
8. Atomic chains (`linked`)
9. Idempotency and the validation order
10. History, time and invariants
11. Postgres: mapping each principle
12. Postgres: schema sketch
13. Postgres: `create_transfer` sketch
14. Postgres: post/void, expiry, chains
15. Postgres: concurrency and the hot-account problem
16. Postgres: reconciliation (the auditor)
17. Conformance checklist (the "bar")
18. Things TB deliberately does not do

---

## 1. Where the logic lives

| Concern | Location |
|---|---|
| Account/Transfer structs, flags, pending status | `src/tigerbeetle.zig:10-148` |
| Error codes in precedence order | `src/tigerbeetle.zig:153-400` |
| `create_account` | `src/state_machine.zig:3587` |
| `create_transfer` (plain/pending/balancing/closing) | `src/state_machine.zig:3693` |
| Idempotency comparison | `src/state_machine.zig:3971` (`create_transfer_exists`) |
| Post/void a pending transfer | `src/state_machine.zig:4036` |
| Batch execution and linked-chain rollback | `src/state_machine.zig:2976` (`execute_create`) |
| Burned ids on transient failure | `src/state_machine.zig:3189` (`transient_error`) |
| History row on every state change | `src/state_machine.zig:4379` (`account_event`) |
| Expiry of pending transfers | `src/state_machine.zig:5243` (`ExpirePendingTransfersWorker.execute`) |
| Independent invariant model used in tests | `src/state_machine/auditor.zig` |
| Design intent | `docs/concepts/debit-credit.md`, `docs/coding/two-phase-transfers.md`, `docs/coding/data-modeling.md`, `docs/coding/recipes/*` |

Everything outside these files is infrastructure. The ledger is about 1,500 lines of rules.

---

## 2. The data model

Two entities, nothing else.

### Account (128 bytes)

| Field | Type | Meaning |
|---|---|---|
| `id` | u128 | Unique across the cluster. Also the idempotency key. |
| `debits_pending` | u128 | Sum of reserved (not yet posted) debits. |
| `debits_posted` | u128 | Sum of settled debits. |
| `credits_pending` | u128 | Sum of reserved credits. |
| `credits_posted` | u128 | Sum of settled credits. |
| `ledger` | u32 | Currency or asset type. Must be non-zero. |
| `code` | u16 | Chart-of-accounts type (asset, liability, clearing...). Must be non-zero. |
| `user_data_128/64/32` | | Opaque, indexed pointers into your own systems. |
| `flags` | u16 | See below. |
| `timestamp` | u64 | Assigned by the cluster, unique and monotonic. |

Account flags: `linked`, `debits_must_not_exceed_credits`, `credits_must_not_exceed_debits`,
`history`, `imported`, `closed`.

### Transfer (128 bytes)

| Field | Meaning |
|---|---|
| `id` | Unique. Idempotency key. |
| `debit_account_id`, `credit_account_id` | Exactly one of each. |
| `amount` | u128, in the smallest unit of the asset. |
| `pending_id` | Set only when posting or voiding a pending transfer. |
| `timeout` | Seconds. Only valid on pending transfers. |
| `ledger`, `code` | Must match the accounts and be non-zero. |
| `user_data_*` | Opaque. |
| `flags` | `linked`, `pending`, `post_pending_transfer`, `void_pending_transfer`, `balancing_debit`, `balancing_credit`, `closing_debit`, `closing_credit`, `imported`. |
| `timestamp` | Assigned by the cluster. |

### One more tiny record: `TransferPending`

`{timestamp, status}`, with status one of `none | pending | posted | voided | expired`
(`tigerbeetle.zig:118`). It is the only mutable side-state for transfers. The transfer row itself
never changes.

### No stored balance

There is no `balance` field. The balance is derived by the application:

- Debit-normal account (assets, expenses): `balance = debits_posted - credits_posted`
- Credit-normal account (liabilities, equity, income): `balance = credits_posted - debits_posted`

From the database's perspective the convention is arbitrary (`docs/coding/data-modeling.md`).
The database only enforces the relationship between the counters through flags (Part 5).

### Why four counters instead of one balance

Each counter is monotonically increasing except the pending ones, which also decrease on resolve.
That gives:

- An audit trail you can verify: each counter equals the sum of the relevant transfers.
- Reservations that don't change the posted balance.
- A clean basis for constraints: pending plus posted can be compared against the other side.

### Example: the state after one pending transfer

Accounts `A` (the debit side) and `B` (the credit side), both on the USD ledger.

| Step | A.debits_pending | A.debits_posted | B.credits_pending | B.credits_posted |
|---|---:|---:|---:|---:|
| start | 0 | 0 | 0 | 0 |
| `pending` transfer of 123 | 123 | 0 | 123 | 0 |
| `post_pending_transfer` of 123 | 0 | 123 | 0 | 123 |

---

## 3. Core principle: double entry as the only write primitive

The conservation rule is two lines (`state_machine.zig:3918-3921`):

```zig
dr_account_new.debits_posted  += amount_actual;
cr_account_new.credits_posted += amount_actual;
```

Consequences:

- Money never appears or disappears. For any ledger, `sum(debits_posted) == sum(credits_posted)`.
  This is the reconciliation invariant (Part 16).
- A transfer touches exactly two accounts and exactly one ledger. Rules enforced in `create_transfer`:
  - `accounts_must_be_different` (line 3730)
  - `accounts_must_have_the_same_ledger` (line 3769)
  - `transfer_must_have_the_same_ledger_as_accounts` (line 3770)
- Anything bigger is composed from simple transfers (Part 8).

### Example: one-to-many (fees)

Customer pays 10,000; the fee is 50. All three transfers are `linked`, so they apply or fail together.

| Debit | Credit | Amount | linked |
|---|---|---:|---|
| `customer` | `merchant` | 10000 | true |
| `customer` | `fee_income` | 50 | false |

### Example: many-to-many through a control account

(`docs/coding/recipes/multi-debit-credit-transfers.md`)

| Debit | Credit | Amount | linked |
|---|---|---:|---|
| `A` | `Control` | 10000 | true |
| `B` | `Control` | 50 | true |
| `Control` | `X` | 9000 | true |
| `Control` | `Y` | 1000 | true |
| `Control` | `Z` | 50 | false |

`Control` nets to zero after the chain. The docs recommend always using a control account for
compound entries and only optimizing later.

### Example: currency exchange

Different ledgers cannot transact directly. Exchange is two same-ledger transfers through
liquidity accounts owned by the liquidity provider (`docs/coding/recipes/currency-exchange.md`):

| Ledger | Debit | Credit | Amount | linked |
|---|---|---|---:|---|
| USD | `A1` | `L1` | 10000 | true |
| INR | `L2` | `A2` | 824214 | false |

A spread is a separate transfer (`A1` to `L1`, 10) in the same chain. That keeps the exchange rate
and the fee separately recoverable from the history.

### Amounts are integers

Amounts are u128 in the smallest useful unit (cents for USD, fils for KWD). The asset scale is a
property of the ledger and can't change later, so pick a generous scale up front. Changing it
means a new ledger and copying accounts (`data-modeling.md`).

---

## 4. Immutability and corrections

- Transfers are never updated or deleted.
- Accounts are never deleted. Their counters and the `closed` flag change, nothing else.
- Resolving a pending transfer inserts a new transfer. The `TransferPending` status flips from
  `pending` to `posted`/`voided`/`expired` (`transfer_update_pending_status`, line 4488).
- The `account_events` log is append-only (Part 10).

### Corrections are new transfers

(`docs/coding/recipes/correcting-transfers.md`)

Original, both with `user_data_128 = 123456`:

| Debit | Credit | Amount | code |
|---|---|---:|---:|
| `A` | `X` | 10000 | 600 |
| `A` | `Y` | 50 | 9000 |

Both amounts were 10% too high. Corrections go in the opposite direction, carry the same
`user_data_128` and a dedicated "correction" `code`:

| Debit | Credit | Amount | code |
|---|---|---:|---:|
| `X` | `A` | 1000 | 10000 |
| `Y` | `A` | 5 | 10000 |

A correction can itself be corrected. The full timeline is permanent, and reporting layers can
downsample.

---

## 5. Balance constraints (the account flags)

Two flags, mutually exclusive on one account (`flags_are_mutually_exclusive`, line 3611):

```zig
// tigerbeetle.zig:34
debits_exceed_credits(amount) =
    flags.debits_must_not_exceed_credits and
    debits_pending + debits_posted + amount > credits_posted

// tigerbeetle.zig:39
credits_exceed_debits(amount) =
    flags.credits_must_not_exceed_debits and
    credits_pending + credits_posted + amount > debits_posted
```

| Flag | Use for | Effect |
|---|---|---|
| `debits_must_not_exceed_credits` | Credit-normal accounts: customer wallets, deposits (liabilities) | Balance (`credits - debits`) can't go negative |
| `credits_must_not_exceed_debits` | Debit-normal accounts: assets | Balance (`debits - credits`) can't go negative |

Failure codes: `exceeds_credits` (debit account would overdraw) and `exceeds_debits` (credit account
would overdraw), lines 3886-3887.

### Pessimistic reservation

Pending amounts count against the limit. From `docs/coding/two-phase-transfers.md`:

> An account with `debits_must_not_exceed_credits` has `credits_posted = 100` and
> `debits_posted = 70`. A pending transfer causing `debits_pending = 50` fails immediately. It does
> not wait to reach `posted` to fail.

So the second step of a two-phase transfer cannot violate the invariant, whether it posts or voids.

### Example: wallet that can't overdraft

| Account | Flags | credits_posted | debits_posted | debits_pending |
|---|---|---:|---:|---:|
| `wallet` | `debits_must_not_exceed_credits` | 100 | 70 | 0 |

| Request | Outcome |
|---|---|
| debit `wallet` 30 | `created`. 70+30 = 100 <= 100. |
| debit `wallet` 31 | `exceeds_credits`. |
| pending debit `wallet` 20, then a plain debit of 20 | The first is `created`. The second is `exceeds_credits` (70+20+20 > 100). |

### Upper and lower bounds

TB only supports a floor directly. An upper bound is built from five linked transfers
(`recipes/balance-bounds.md`): the real transfer, a control account set to the limit, a pending
balancing transfer that fails if the destination exceeds the limit, a void of that pending
transfer, and a reset of the control account. This is useful as a demonstration of how far the
two flags plus pending and balancing transfers go.

---

## 6. Transfer lifecycle

```
                     +--------> post (full or partial) --> posted
 pending (reserve) --+--------> void                   --> voided
                     +--------> timeout elapses        --> expired
```

A plain transfer (no `pending` flag) is one step: it goes straight to the posted counters.

### State changes per operation

Let `a` be the actual amount and `p` the pending transfer's amount.

| Operation | Debit account | Credit account |
|---|---|---|
| plain | `debits_posted += a` | `credits_posted += a` |
| pending | `debits_pending += a` | `credits_pending += a` |
| post | `debits_pending -= p`, `debits_posted += a` | `credits_pending -= p`, `credits_posted += a` |
| void | `debits_pending -= p` | `credits_pending -= p` |
| expire | `debits_pending -= p` | `credits_pending -= p` |

(`state_machine.zig:3908-3921`, `4235-4258`, `5289-5292`)

### Post rules (`state_machine.zig:4099-4112`)

- `amount == maxInt(u128)` means post the full pending amount.
- `amount > p.amount` fails with `exceeds_pending_transfer_amount`.
- `amount < p.amount` is a partial post: only `amount` moves to posted and the rest of the
  reservation is released.
- A zero amount is allowed, and posts nothing while releasing everything.

### Void rules

- `amount == 0` means the full pending amount.
- Any other amount must equal `p.amount`, otherwise `pending_transfer_has_different_amount`.

### What a post/void transfer must match

Fields `debit_account_id`, `credit_account_id`, `ledger`, `code` may be zero (inherited from the
pending transfer) or must match (lines 4084-4095). `user_data_*` fields may differ, and are
inherited when zero (lines 4192-4194).

### Resolve once

The pending record's status decides (lines 4116-4127):

| Status | Result |
|---|---|
| `pending` | continue |
| `posted` | `pending_transfer_already_posted` |
| `voided` | `pending_transfer_already_voided` |
| `expired` | `pending_transfer_expired` |

Also, if `p.timestamp + timeout_ns <= now` the transfer is treated as expired even if the
expiry sweep hasn't run yet (line 4132).

### Expiry

A background step finds pending transfers whose `expires_at <= now`, releases the reservation (same
as void), marks them `expired`, and writes a history row with `amount_requested = 0`
(lines 5271-5351). Timeouts are relative seconds, and the cluster's own clock decides expiry.

### Example: partial post

| Step | A.debits_pending | A.debits_posted | B.credits_pending | B.credits_posted |
|---|---:|---:|---:|---:|
| pending 123 | 123 | 0 | 123 | 0 |
| post amount 100 | 0 | 100 | 0 | 100 |

The 23 left over is released automatically.

---

## 7. Balancing transfers and closing accounts

### Balancing transfers

`balancing_debit` and `balancing_credit` mean "move as much as possible up to `amount`"
(`state_machine.zig:3824-3837`):

```zig
if (balancing_debit) {
    dr_balance = dr.debits_posted + dr.debits_pending;
    amount = min(amount, dr.credits_posted -| dr_balance);   // saturating subtract
}
if (balancing_credit) {
    cr_balance = cr.credits_posted + cr.credits_pending;
    amount = min(amount, cr.debits_posted -| cr_balance);
}
```

The stored transfer amount is the clamped amount, not the requested amount. The requested amount is
kept in the history row as `amount_requested`. After clamping, the normal limit checks still apply.

Use case: "sweep this account to zero" without reading the balance first. Use `amount = AMOUNT_MAX`.

### Closing accounts

(`recipes/close-account.md`)

1. A balancing transfer with `AMOUNT_MAX` zeroes the account into a control account.
2. A *closing* transfer (`closing_debit` or `closing_credit`) sets `flags.closed`. It must be pending
   (`closing_transfer_must_be_pending`, line 3736), so it can be reversed.
3. A closed account rejects further transfers (`debit_account_already_closed`, line 3820).
4. The only movement allowed on a closed account is voiding a pending transfer
   (lines 4177-4183).
5. Voiding the closing transfer reopens the account (lines 4247-4258). The expiry of a closing
   transfer reopens it too (lines 5294-5301).

Example for account `A` with `debits_posted=10`, `credits_posted=20`, control account `C`:

| id | Debit | Credit | Amount | Flags | Recorded amount |
|---|---|---|---:|---|---:|
| T1 | `A` | `C` | MAX | `balancing_debit`, `linked` | 10 |
| T2 | `A` | `C` | 0 | `closing_debit`, `pending` | 0 |

Afterwards `A` has `debits_posted=20`, `credits_posted=20` and `closed`. To reopen:

| id | Debit | Credit | Amount | pending_id | Flags |
|---|---|---|---:|---|---|
| T5 | `A` | `C` | 0 | T2 | `void_pending_transfer` |

---

## 8. Atomic chains (`linked`)

(`state_machine.zig:2976-3187`)

- `linked` on event *i* means "event *i* and event *i+1* succeed or fail together".
  A chain ends at the first event without `linked`.
- The last event in a batch must not be `linked` (`linked_event_chain_open`).
- When a chain starts, the engine opens a scope. If any event fails, the scope is discarded.
  If the chain finishes cleanly it is persisted.
- Earlier events in the failed chain are reported as `linked_event_failed`. The event that
  actually failed keeps its own specific code. Later events in the chain also get
  `linked_event_failed`.
- Within a chain, each event sees the effects of the earlier ones.
- Every event gets its own result in the response.

### Example

| # | Transfer | linked | Result |
|---:|---|---|---|
| 1 | A to B, 10 | true | `linked_event_failed` (rolled back) |
| 2 | B to C, 5 | true | `exceeds_credits` (the real failure) |
| 3 | C to D, 5 | false | `linked_event_failed` |
| 4 | E to F, 7 | false | `created` (a separate chain, unaffected) |

---

## 9. Idempotency and the validation order

### Idempotency

- The client generates `id` and persists it before sending (`docs/coding/reliable-transaction-submission.md`).
- Retrying with the same `id` and identical fields returns `exists`.
- If any field differs, the result names the first differing field, in this order for transfers:
  flags, pending_id, timeout, debit_account_id, credit_account_id, amount, user_data_128/64/32,
  ledger, code (`state_machine.zig:3971-4034`).
  `flags` is compared first because it changes how the remaining comparisons work.
- Special case: for balancing transfers, a resubmitted `amount` must be >= the stored amount, not
  equal. The actual amount depends on the balance at original execution time.
- **Burned ids:** if a transfer fails with a *transient* code, its `id` is recorded as "orphaned"
  and is rejected afterwards with `id_already_failed` (lines 3189-3226, 3710). Transient codes
  (`tigerbeetle.zig:322-333`): `debit_account_not_found`, `credit_account_not_found`,
  `pending_transfer_not_found`, `exceeds_credits`, `exceeds_debits`,
  `debit_account_already_closed`, `credit_account_already_closed`.
  The reason: the outcome depends on system state, so replaying the same `id` could flip from
  "failed" to "succeeded" and make the caller's view ambiguous. A retry after a transient
  failure must use a new `id`. Non-transient (deterministic) failures can be retried with the same
  `id` and always give the same answer.
- Account creation has no burned ids, because its errors are all deterministic.

### Validation order for a plain transfer (`state_machine.zig:3703-3887`)

The order is part of the contract. Each check returns a named code.

1. reserved flag bits set
2. `id` is zero or max
3. **existing id** -> idempotency result (`exists*`) or `id_already_failed`
4. post/void flags -> separate path (Part 6)
5. debit/credit account id zero or max; same account for both
6. `pending_id` must be zero; `timeout` and closing flags only valid with `pending`
7. `ledger` and `code` non-zero
8. accounts exist
9. accounts share a ledger; transfer ledger matches
10. (imported-timestamp checks, if used)
11. either account `closed`
12. compute the actual amount (balancing clamp)
13. overflow checks (pending, posted, pending+posted, timeout)
14. balance limits: `exceeds_credits`, `exceeds_debits`
15. write: transfer row, counter updates, pending record, history row

Everything before step 15 is read-only. After step 14 the transfer cannot fail
(`defer assert(...)` at line 3890).

---

## 10. History, time and invariants

### History (`account_event`, line 4379)

For every successful event TB inserts one row with:

- both accounts' ids and timestamps
- both accounts' **four counters after the change**, and their flags
- `amount_requested` and `amount` (actual)
- transfer flags, pending id, pending status, pending flags
- ledger

It is written unconditionally (for CDC). The account `history` flag only controls whether the row is
indexed per account for balance-over-time queries (`get_account_balances`).

This gives point-in-time balances without replaying every transfer.

### Time

- A single leader assigns a unique, strictly increasing timestamp to every event
  (`timestamp_event = timestamp - events.len + index + 1`, line 3005). It also timestamps
  expiries.
- A transfer's timestamp must be later than both accounts' timestamps (asserted at lines
  3817-3818).
- Execution is serial (strict serializability), so there are no concurrent writers to reason about.
- Business time (when it happened in the real world) goes in `user_data_64` (bitemporality), not in
  the system timestamp.

### Invariants the tests check (auditor)

After every operation the auditor asserts, for the touched accounts:

```
!dr.debits_exceed_credits(0)
!dr.credits_exceed_debits(0)
!cr.debits_exceed_credits(0)
!cr.credits_exceed_debits(0)
```

(`auditor.zig:480-483`, `722-725`, `761-764`.) Pending transfers are tracked independently, and
expiries are modelled and compared against the real result.

---

## 11. Postgres: mapping each principle

TB gets most of its guarantees from serial execution. Postgres is concurrent, so every principle
needs an explicit mechanism.

| TB principle | Postgres mechanism |
|---|---|
| Serial execution, strict serializability | Lock both account rows with `SELECT ... FOR UPDATE` in a fixed order. Run the read-check-write inside one transaction. |
| Counters on the account | Keep the four counters on `accounts` and update them in the same transaction as the transfer insert. |
| Balance flags enforced with the write | Explicit pre-check in the function (named error code) plus a `CHECK` constraint as a backstop. |
| Immutable transfers | Trigger that raises on `UPDATE`/`DELETE`. Revoke those privileges from the app role. |
| Account never deleted | Same trigger on `accounts` for `DELETE`. Restrict `UPDATE` to the counter and `closed` columns. |
| `id` as idempotency key | Primary key plus compare-all-fields on conflict. |
| Burned ids | A `failed_transfer_ids` table, written so it survives rollback of the chain. |
| Linked chains | One transaction per chain, with a sub-transaction that rolls back the chain. |
| Pending, post, void, expire | A `transfer_pending` status row, locked on resolve, plus a sweeper. |
| Ordered, named errors | The function returns a status code and does not raise. |
| History row | Append-only `account_events`, in the same transaction. |
| Same-ledger rule | Composite FK and a check in the function. |
| u128 | `numeric(39,0)` with non-negative checks, or `bigint` if your amounts fit. |
| Auditor | A reconciliation job (Part 16) run in tests and in production. |

Design rule: **the function returns a status instead of raising an error.** A raise rolls back the
whole transaction, including the `failed_transfer_ids` insert, so burned ids wouldn't stick.

---

## 12. Postgres: schema sketch

Untested sketch. Names are suggestions.

```sql
CREATE TYPE pending_status AS ENUM ('pending', 'posted', 'voided', 'expired');

CREATE TABLE accounts (
  id            uuid PRIMARY KEY CHECK (id <> '00000000-0000-0000-0000-000000000000'),
  ledger        integer  NOT NULL CHECK (ledger > 0),
  code          smallint NOT NULL CHECK (code > 0),

  debits_pending  numeric(39,0) NOT NULL DEFAULT 0 CHECK (debits_pending  >= 0),
  debits_posted   numeric(39,0) NOT NULL DEFAULT 0 CHECK (debits_posted   >= 0),
  credits_pending numeric(39,0) NOT NULL DEFAULT 0 CHECK (credits_pending >= 0),
  credits_posted  numeric(39,0) NOT NULL DEFAULT 0 CHECK (credits_posted  >= 0),

  debits_must_not_exceed_credits boolean NOT NULL DEFAULT false,
  credits_must_not_exceed_debits boolean NOT NULL DEFAULT false,
  history   boolean NOT NULL DEFAULT false,
  closed    boolean NOT NULL DEFAULT false,

  user_data_128 uuid, user_data_64 bigint, user_data_32 integer,
  created_seq   bigint NOT NULL DEFAULT nextval('ledger_seq'),

  CONSTRAINT flags_exclusive
    CHECK (NOT (debits_must_not_exceed_credits AND credits_must_not_exceed_debits)),
  -- Backstop for TB's rule (tigerbeetle.zig:34,39), applied to the post-state:
  CONSTRAINT dr_limit
    CHECK (NOT debits_must_not_exceed_credits
           OR debits_pending + debits_posted <= credits_posted),
  CONSTRAINT cr_limit
    CHECK (NOT credits_must_not_exceed_debits
           OR credits_pending + credits_posted <= debits_posted),
  UNIQUE (id, ledger)                       -- target for composite FKs
);

CREATE TABLE transfers (
  id               uuid PRIMARY KEY CHECK (id <> '00000000-0000-0000-0000-000000000000'),
  debit_account_id  uuid NOT NULL,
  credit_account_id uuid NOT NULL,
  amount           numeric(39,0) NOT NULL CHECK (amount >= 0),
  pending_id       uuid REFERENCES transfers(id),
  timeout_seconds  integer NOT NULL DEFAULT 0 CHECK (timeout_seconds >= 0),
  ledger           integer NOT NULL CHECK (ledger > 0),
  code             smallint NOT NULL CHECK (code > 0),
  -- flags
  pending boolean NOT NULL DEFAULT false,
  post_pending boolean NOT NULL DEFAULT false,
  void_pending boolean NOT NULL DEFAULT false,
  balancing_debit boolean NOT NULL DEFAULT false,
  balancing_credit boolean NOT NULL DEFAULT false,
  closing_debit boolean NOT NULL DEFAULT false,
  closing_credit boolean NOT NULL DEFAULT false,
  user_data_128 uuid, user_data_64 bigint, user_data_32 integer,
  seq              bigint NOT NULL DEFAULT nextval('ledger_seq'),
  created_at       timestamptz NOT NULL DEFAULT clock_timestamp(),

  CHECK (debit_account_id <> credit_account_id),
  -- Same-ledger rule enforced by the schema, not just the function:
  FOREIGN KEY (debit_account_id,  ledger) REFERENCES accounts (id, ledger),
  FOREIGN KEY (credit_account_id, ledger) REFERENCES accounts (id, ledger),
  CHECK (timeout_seconds = 0 OR pending),
  CHECK ((closing_debit OR closing_credit) <= pending),
  CHECK (NOT (post_pending AND void_pending))
);
CREATE INDEX ON transfers (debit_account_id, seq);
CREATE INDEX ON transfers (credit_account_id, seq);

-- Mutable side-state, like TB's TransferPending. One row per pending transfer.
CREATE TABLE transfer_pending (
  transfer_id uuid PRIMARY KEY REFERENCES transfers(id),
  status      pending_status NOT NULL DEFAULT 'pending',
  expires_at  timestamptz               -- NULL when there is no timeout
);
CREATE INDEX ON transfer_pending (expires_at) WHERE status = 'pending' AND expires_at IS NOT NULL;

-- Burned ids (TB: insert_orphaned_primary_key, state_machine.zig:3222)
CREATE TABLE failed_transfer_ids (id uuid PRIMARY KEY, status text NOT NULL);

-- Append-only balance history (TB: account_event, state_machine.zig:4379)
CREATE TABLE account_events (
  seq bigint PRIMARY KEY,                -- = transfers.seq, or a fresh seq for expiries
  transfer_id uuid NOT NULL REFERENCES transfers(id),
  account_id  uuid NOT NULL REFERENCES accounts(id),
  side        char(1) NOT NULL CHECK (side IN ('D','C')),
  debits_pending numeric(39,0) NOT NULL, debits_posted numeric(39,0) NOT NULL,
  credits_pending numeric(39,0) NOT NULL, credits_posted numeric(39,0) NOT NULL,
  amount_requested numeric(39,0) NOT NULL, amount numeric(39,0) NOT NULL,
  pending_status pending_status, ledger integer NOT NULL
);
```

(`account_events` here has one row per account per event instead of TB's one wide row. That is
easier to index and query per account. `PRIMARY KEY (seq)` would then need to become
`PRIMARY KEY (seq, account_id)`. Adjust when you build it.)

Immutability:

```sql
CREATE FUNCTION forbid_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN RAISE EXCEPTION '% on % is not allowed', TG_OP, TG_TABLE_NAME; END $$;

CREATE TRIGGER transfers_immutable BEFORE UPDATE OR DELETE ON transfers
  FOR EACH ROW EXECUTE FUNCTION forbid_mutation();
CREATE TRIGGER account_events_immutable BEFORE UPDATE OR DELETE ON account_events
  FOR EACH ROW EXECUTE FUNCTION forbid_mutation();
CREATE TRIGGER accounts_no_delete BEFORE DELETE ON accounts
  FOR EACH ROW EXECUTE FUNCTION forbid_mutation();

-- Also: the app role gets INSERT/SELECT on transfers, never UPDATE/DELETE.
-- Only the ledger functions (SECURITY DEFINER) may UPDATE accounts / transfer_pending.
```

A trigger can be bypassed by a superuser or table owner. Privileges and the trigger are two
layers, and TB's append-only guarantee is stronger than either.

---

## 13. Postgres: `create_transfer` sketch

This follows the validation order from Part 9. It handles plain, pending and balancing
transfers. It returns a status text. The function does not raise on business failures.

```sql
CREATE FUNCTION create_transfer(t transfers) RETURNS text
LANGUAGE plpgsql AS $$
DECLARE
  e transfers; dr accounts; cr accounts;
  amt numeric(39,0); u128_max constant numeric := 340282366920938463463374607431768211455;
BEGIN
  -- 1. id checks are in the table CHECKs for storage, but return codes here
  IF t.id = '00000000-0000-0000-0000-000000000000' THEN RETURN 'id_must_not_be_zero'; END IF;

  -- 2. idempotency: existing id, or burned id
  SELECT * INTO e FROM transfers WHERE id = t.id;
  IF FOUND THEN RETURN transfer_exists_status(t, e); END IF;     -- compare in TB's order
  IF EXISTS (SELECT 1 FROM failed_transfer_ids WHERE id = t.id) THEN
    RETURN 'id_already_failed';
  END IF;

  IF t.post_pending OR t.void_pending THEN RETURN post_or_void(t); END IF;

  IF t.debit_account_id = t.credit_account_id THEN RETURN 'accounts_must_be_different'; END IF;
  IF t.pending_id IS NOT NULL THEN RETURN 'pending_id_must_be_zero'; END IF;
  IF NOT t.pending AND (t.timeout_seconds <> 0) THEN RETURN 'timeout_reserved_for_pending_transfer'; END IF;
  IF NOT t.pending AND (t.closing_debit OR t.closing_credit) THEN
    RETURN 'closing_transfer_must_be_pending'; END IF;

  -- Lock BOTH accounts in id order, always. This is what makes it deadlock-free.
  PERFORM 1 FROM accounts
   WHERE id IN (t.debit_account_id, t.credit_account_id)
   ORDER BY id FOR UPDATE;
  SELECT * INTO dr FROM accounts WHERE id = t.debit_account_id;
  IF NOT FOUND THEN RETURN burn(t.id, 'debit_account_not_found'); END IF;
  SELECT * INTO cr FROM accounts WHERE id = t.credit_account_id;
  IF NOT FOUND THEN RETURN burn(t.id, 'credit_account_not_found'); END IF;

  IF dr.ledger <> cr.ledger THEN RETURN 'accounts_must_have_the_same_ledger'; END IF;
  IF t.ledger  <> dr.ledger THEN RETURN 'transfer_must_have_the_same_ledger_as_accounts'; END IF;
  IF dr.closed THEN RETURN burn(t.id, 'debit_account_already_closed'); END IF;
  IF cr.closed THEN RETURN burn(t.id, 'credit_account_already_closed'); END IF;

  -- Balancing: clamp (saturating subtract), TB state_machine.zig:3824-3836
  amt := t.amount;
  IF t.balancing_debit THEN
    amt := LEAST(amt, GREATEST(dr.credits_posted - (dr.debits_posted + dr.debits_pending), 0));
  END IF;
  IF t.balancing_credit THEN
    amt := LEAST(amt, GREATEST(cr.debits_posted - (cr.credits_posted + cr.credits_pending), 0));
  END IF;

  -- Overflow checks (only needed if you chose numeric > u128; keep for parity)
  IF dr.debits_posted + amt > u128_max THEN RETURN 'overflows_debits_posted'; END IF;
  IF cr.credits_posted + amt > u128_max THEN RETURN 'overflows_credits_posted'; END IF;

  -- Balance limits, including pending (TB tigerbeetle.zig:34,39)
  IF dr.debits_must_not_exceed_credits
     AND dr.debits_pending + dr.debits_posted + amt > dr.credits_posted THEN
    RETURN burn(t.id, 'exceeds_credits');
  END IF;
  IF cr.credits_must_not_exceed_debits
     AND cr.credits_pending + cr.credits_posted + amt > cr.debits_posted THEN
    RETURN burn(t.id, 'exceeds_debits');
  END IF;

  -- ---- After this point the transfer must succeed ----
  INSERT INTO transfers (id, debit_account_id, credit_account_id, amount, timeout_seconds,
                         ledger, code, pending, balancing_debit, balancing_credit,
                         closing_debit, closing_credit, user_data_128, user_data_64, user_data_32)
  VALUES (t.id, t.debit_account_id, t.credit_account_id, amt, t.timeout_seconds,
          t.ledger, t.code, t.pending, t.balancing_debit, t.balancing_credit,
          t.closing_debit, t.closing_credit, t.user_data_128, t.user_data_64, t.user_data_32)
  RETURNING * INTO e;

  IF t.pending THEN
    UPDATE accounts SET debits_pending  = debits_pending  + amt,
                        closed = closed OR t.closing_debit  WHERE id = dr.id;
    UPDATE accounts SET credits_pending = credits_pending + amt,
                        closed = closed OR t.closing_credit WHERE id = cr.id;
    INSERT INTO transfer_pending (transfer_id, status, expires_at)
    VALUES (t.id, 'pending',
            CASE WHEN t.timeout_seconds > 0
                 THEN e.created_at + make_interval(secs => t.timeout_seconds) END);
  ELSE
    UPDATE accounts SET debits_posted  = debits_posted  + amt WHERE id = dr.id;
    UPDATE accounts SET credits_posted = credits_posted + amt WHERE id = cr.id;
  END IF;

  PERFORM write_account_events(e, dr.id, cr.id, t.amount, amt, NULL);
  RETURN 'created';
END $$;

CREATE FUNCTION burn(p_id uuid, p_status text) RETURNS text LANGUAGE sql AS $$
  INSERT INTO failed_transfer_ids VALUES (p_id, p_status) ON CONFLICT DO NOTHING;
  SELECT p_status;
$$;
```

Notes:

- `burn()` is only called for the transient codes from TB's list. Deterministic failures are
  not recorded, because retrying them with the same `id` gives the same answer.
- Because the function *returns* the status, the `failed_transfer_ids` row commits with the caller's
  transaction. Don't `RAISE` after calling it.
- The `CHECK` constraints on `accounts` are the backstop. If your function has a bug, the `UPDATE`
  fails and the whole transaction rolls back instead of silently overdrafting.
- `transfer_exists_status(t, e)` should compare the fields in TB's order and return
  `exists_with_different_<field>` or `exists`. For balancing transfers use `t.amount < e.amount`
  as the mismatch test (TB: line 4011).

### Example calls

```sql
INSERT INTO accounts (id, ledger, code, debits_must_not_exceed_credits) VALUES (:wallet, 1, 100, true);
INSERT INTO accounts (id, ledger, code)                                 VALUES (:funding, 1, 200);

-- fund the wallet: funding -> wallet 100
SELECT create_transfer(ROW(:t1, :funding, :wallet, 100, ...)::transfers);   -- 'created'
SELECT create_transfer(ROW(:t1, :funding, :wallet, 100, ...)::transfers);   -- 'exists'  (retry)
SELECT create_transfer(ROW(:t1, :funding, :wallet, 999, ...)::transfers);   -- 'exists_with_different_amount'

-- spend 130 from the wallet
SELECT create_transfer(ROW(:t2, :wallet, :merchant, 130, ...)::transfers);  -- 'exceeds_credits' (id :t2 now burned)
SELECT create_transfer(ROW(:t2, :wallet, :merchant,  50, ...)::transfers);  -- 'id_already_failed'
SELECT create_transfer(ROW(:t3, :wallet, :merchant,  50, ...)::transfers);  -- 'created' (new id)
```

---

## 14. Postgres: post/void, expiry, chains

### Post / void (follow TB lines 4036-4294)

Steps in order:

1. Flag exclusivity (post+void, pending, balancing, closing together are errors).
2. `pending_id` not null, not equal to `id`, `timeout = 0`.
3. Load the pending transfer `p`. Return `pending_transfer_not_found` (transient, burn) if missing.
   Return `pending_transfer_not_pending` if it lacks the `pending` flag.
4. Lock both accounts in id order, then lock the `transfer_pending` row `FOR UPDATE`. Check
   in this order: matching account ids, ledger and code (if provided), amount rules, then status
   (`already_posted`, `already_voided`, `expired`).
5. Expired if `expires_at <= now()`, even if the sweeper hasn't flipped the status.
6. Closed accounts reject a post but still allow a void.
7. Insert the new transfer, inheriting accounts, ledger, code and (when zero) user data from `p`.
8. Update counters (table in Part 6). If a void of a closing transfer, clear `closed`.
9. `UPDATE transfer_pending SET status = 'posted'|'voided'`.
10. Write the history rows.

The status flip in step 9 must happen in the same transaction as step 8. The `FOR UPDATE` on the
`transfer_pending` row in step 4 is what stops two concurrent resolves from both succeeding.

### Expiry sweeper

```sql
-- Run periodically, e.g. every second, in its own transaction
WITH due AS (
  SELECT transfer_id FROM transfer_pending
   WHERE status = 'pending' AND expires_at <= now()
   ORDER BY expires_at
   LIMIT 500
   FOR UPDATE SKIP LOCKED
)
SELECT expire_pending(transfer_id) FROM due;
```

`expire_pending` does the same as a void (release `*_pending`, reopen accounts closed by the pending
transfer), sets the status to `expired`, and writes a history row with
`amount_requested = 0` (TB: lines 5342-5351). It must lock the accounts in id order like everything
else.

### Chains

TB discards the scope on failure. In Postgres use a sub-transaction (an `EXCEPTION` block):

```sql
CREATE FUNCTION create_chain(ts transfers[]) RETURNS text[]
LANGUAGE plpgsql AS $$
DECLARE results text[] := '{}'; r text; i int;
BEGIN
  BEGIN                                           -- opens a savepoint
    FOR i IN 1 .. array_length(ts, 1) LOOP
      r := create_transfer(ts[i]);
      results := results || r;
      IF r <> 'created' THEN
        RAISE EXCEPTION USING ERRCODE = 'P0001', MESSAGE = 'chain_failed', DETAIL = r;
      END IF;
    END LOOP;
  EXCEPTION WHEN SQLSTATE 'P0001' THEN
    -- everything above is rolled back, including burned ids written inside the block.
    -- Rebuild per-event results as TB does:
    --   events before the failing one: 'linked_event_failed'
    --   the failing event:             its own code (and burn its id if transient)
    --   events after it:               'linked_event_failed'
    -- (omitted here for brevity)
    NULL;
  END;
  RETURN results;
END $$;
```

Important: because the block rolls back its inserts, the burn of the failing event's id must be
redone *after* the block, just as TB calls `transient_error` after `scope_close(.discard)`
(lines 3095 and 3146). Write that explicitly.

Also decide whether a batch is one transaction or one transaction per chain. One per chain keeps
lock hold times short.

---

## 15. Postgres: concurrency and the hot-account problem

### What TB doesn't have to think about

Serial execution means no deadlocks, no lost updates and no lock waits. In Postgres:

| Hazard | Mitigation |
|---|---|
| Deadlock between `A to B` and `B to A` | Always lock account rows `ORDER BY id`. |
| Lost update on counters | Rows are locked `FOR UPDATE` before read. Never read-modify-write without the lock. |
| Double resolve of a pending transfer | Lock the `transfer_pending` row. |
| Duplicate submission racing | `id` primary key. Two concurrent inserts of the same `id`: one wins, the other waits then sees the existing row and returns `exists`. Handle `unique_violation` by re-reading. |
| Snapshot anomalies | Use `READ COMMITTED` with explicit row locks, or `SERIALIZABLE` and retry on `40001`. Do not use `REPEATABLE READ` with read-then-write on balances. |
| Constraint violated by a bug | Table `CHECK`s as a backstop. |

### Hot accounts

A single account (a fee account, a settlement account) touched by every transfer serializes
all transfers through one row lock. TB doesn't care because it is single-threaded by design
and optimized for exactly that. In Postgres this limits throughput to roughly one commit's latency
per transfer per hot account.

These are my suggestions, not from TB:

- **Shard the hot account** into N sub-accounts with the same `ledger` and `code`, pick one at
  random per transfer, and sum them for reporting. This works for accounts without balance
  flags (fee income, settlement, control accounts). It does *not* work for accounts that enforce
  `must_not_exceed`, since the limit applies to the individual shard.
- **Batch the transfers** that hit one account into a single transaction so the lock is taken once.
- **Keep transactions short**: one function call, no application round-trips inside the
  transaction (TB's point about "10 SQL queries per transaction", `docs/concepts/debit-credit.md`).
- If this still isn't enough, the account-update step can be deferred (write transfers only and
  aggregate balances asynchronously), but then you give up in-transaction balance constraints for
  those accounts.

### Global ordering

TB's timestamp is a single total order that matches execution order. A Postgres `sequence`
gives uniqueness, but values are not visible in commit order (a later `seq` can commit before an
earlier one). Consequences:

- Readers paginating by `seq` can skip a row that commits late.
- Fixes: use a per-account order that is serialized by the account lock (store the account's own
  running event number in the locked account row), or have the CDC reader tolerate gaps and re-read,
  or take a single advisory lock per ledger to assign `seq` (costly).

The per-account running event number is the cleanest option for `get_account_balances`-style
queries and fits the existing lock.

---

## 16. Postgres: reconciliation (the auditor)

TB's auditor re-derives state independently and asserts it matches. Do the same with SQL, in tests
and as a scheduled production job. Each query should return zero rows.

```sql
-- I1. Per ledger, debits equal credits (the double-entry invariant)
SELECT ledger,
       sum(debits_posted) AS d, sum(credits_posted) AS c
  FROM accounts GROUP BY ledger
HAVING sum(debits_posted) <> sum(credits_posted);

-- I2. Same, for pending
SELECT ledger FROM accounts GROUP BY ledger
HAVING sum(debits_pending) <> sum(credits_pending);

-- I3. Account counters match the transfers (posted)
WITH t AS (
  SELECT id, debit_account_id d, credit_account_id c, amount, pending, post_pending, void_pending
    FROM transfers
), posted_dr AS (
  SELECT d AS account_id, sum(amount) s FROM t
   WHERE NOT pending AND NOT void_pending GROUP BY d
), posted_cr AS (
  SELECT c AS account_id, sum(amount) s FROM t
   WHERE NOT pending AND NOT void_pending GROUP BY c
)
SELECT a.id
  FROM accounts a
  LEFT JOIN posted_dr dr ON dr.account_id = a.id
  LEFT JOIN posted_cr cr ON cr.account_id = a.id
 WHERE a.debits_posted  <> coalesce(dr.s, 0)
    OR a.credits_posted <> coalesce(cr.s, 0);

-- I4. Pending counters equal the sum of transfers still pending
SELECT a.id
  FROM accounts a
  LEFT JOIN (SELECT t.debit_account_id id, sum(t.amount) s
               FROM transfers t JOIN transfer_pending p ON p.transfer_id = t.id
              WHERE p.status = 'pending' GROUP BY 1) dr ON dr.id = a.id
  LEFT JOIN (SELECT t.credit_account_id id, sum(t.amount) s
               FROM transfers t JOIN transfer_pending p ON p.transfer_id = t.id
              WHERE p.status = 'pending' GROUP BY 1) cr ON cr.id = a.id
 WHERE a.debits_pending  <> coalesce(dr.s, 0)
    OR a.credits_pending <> coalesce(cr.s, 0);

-- I5. Flag invariants hold (the auditor's four assertions)
SELECT id FROM accounts
 WHERE (debits_must_not_exceed_credits AND debits_pending + debits_posted > credits_posted)
    OR (credits_must_not_exceed_debits AND credits_pending + credits_posted > debits_posted);

-- I6. Last history row equals the account's current counters
-- I7. Every posted/voided/expired transfer_pending row has exactly one resolving transfer
--     (or an expiry history row)
```

I3 treats post transfers as ordinary posted amounts and ignores the pending transfers that were
posted. That works because a post inserts its own transfer with the posted amount. Check this
against your implementation, since a partial post inserts a transfer for the posted amount only.

Also run a randomized stress test with concurrent workers (pending, post, void, expire, linked
chains, retries with the same id) and run I1-I7 afterwards. This is the analogue of TB's
simulation-driven auditor.

---

## 17. Conformance checklist (the "bar")

A Postgres ledger is at TB's level when each of these is demonstrably true.

**Model**
- [ ] Two entities (account, transfer), one debit and one credit per transfer
- [ ] Four counters per account; no stored balance
- [ ] `ledger` and `code` non-zero; same-ledger rule enforced in the schema
- [ ] Amounts are non-negative integers in minor units

**Immutability**
- [ ] `UPDATE`/`DELETE` on transfers and history rejected (trigger and privileges)
- [ ] Accounts can't be deleted; only counters and `closed` change
- [ ] Corrections are new transfers

**Constraints**
- [ ] Both `must_not_exceed` flags, mutually exclusive
- [ ] Pending counts against the limit
- [ ] `CHECK` constraint backstop in the table
- [ ] Overflow handled (or impossible by type)

**Two-phase**
- [ ] pending / post (full, partial, max) / void / expire
- [ ] Resolve at most once, under concurrency
- [ ] Expired if past `expires_at` even before the sweeper runs
- [ ] Post rejected on a closed account, void allowed

**Balancing and closing**
- [ ] Balancing clamp includes pending; stored amount is the clamped amount
- [ ] Closing must be pending; void or expiry reopens

**Atomicity**
- [ ] Linked chains roll back together; per-event results match TB's rules
- [ ] Chain left open is an error

**Idempotency**
- [ ] Same id and same fields returns `exists`
- [ ] Any different field returns `exists_with_different_<field>`, in a fixed order
- [ ] Balancing resubmission uses the `>=` rule
- [ ] Transient failure burns the id (`id_already_failed`); deterministic failure doesn't
- [ ] Burned ids survive chain rollback

**Errors and ordering**
- [ ] One named status per failure; validation order fixed and documented
- [ ] No partial effects before the final check passes

**History and audit**
- [ ] A history row per state change, including expiry, with post-change balances
- [ ] Reconciliation queries I1-I7 return zero rows after a concurrent stress run

**Concurrency**
- [ ] Locks always taken in id order; no deadlocks under `A to B` / `B to A` load
- [ ] Hot-account behavior measured and documented

---

## 18. Things TB deliberately does not do

Knowing the boundary stops you from over-building or under-building:

- **No fees, taxes, FX rates or rounding.** They are application logic. TB records the results as
  transfers (see the spread example).
- **No multi-leg transfers.** Everything is a single debit and single credit, composed with chains.
- **No cross-ledger transfers.** Exchange is two linked transfers.
- **No balance field and no debit/credit normality.** The application computes balances.
- **No metadata beyond `user_data_*`, `code` and `ledger`.** Keep a control-plane database for
  names, ledger definitions, customer mappings and so on (`docs/coding/system-architecture.md`).
- **No updates or deletes**, ever, including GDPR-style deletion. Privacy comes from deleting
  your mapping, not the ledger row (`docs/concepts/debit-credit.md`).
- **No client-supplied clock for normal events.** TB assigns time. The `imported` flag exists for
  migrating historical data with past timestamps, with its own rules that I did not cover here.

### Things I did not read

So you know the limits of this guide: the `imported` event rules in detail, the query and index
machinery (`get_account_balances`, `query_*`), `docs/coding/linked-events.md`,
`docs/coding/time.md` and `docs/coding/financial-accounting.md` in full, and the CDC
(`get_change_events`) path. They don't change the core rules above, but read them before building
migration or reporting features.
