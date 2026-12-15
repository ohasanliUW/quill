# The `card-bnpl` program

A card whose purchases are funded by a buy-now-pay-later loan, where outside funding partners fund the loans. [`programs/card-bnpl.yaml`](../programs/card-bnpl.yaml) declares the accounts. This page is the rest of the recipe: what to debit and credit for each event, what to check, and why the program is shaped this way. [`card-bnpl-simulation.html`](card-bnpl-simulation.html) plays the whole thing step by step with balances and checks, and `crates/quill-server/tests/card_bnpl.rs` runs the same recipe against the ledger's rules.

Quill does not run this program. It holds the ledgers and refuses what the rules forbid. The integrator's backend decides which transfers to book when a webhook or a file arrives. Read this as guidance for that backend, and read the simulation as a model of it, not as code to copy.

Amounts below are the simulation's: three loans, L1 $100 and L2 $60 from partner A, L3 $80 from partner B, and flat $2 of interchange on each purchase.

## Two ledgers, one rule

| Ledger | Booked from | Names |
|---|---|---|
| `core` | Our own events: loan authorization, card authorization and clearing, the card network's files, the Treasury disbursement | `liabilities:fbo:usd` |
| `bank` | BAI2 files only | `bank:liabilities:fbo:usd` |

Core is never booked from a bank file, and bank is never booked from our events. If either copied the other, reconciling them would compare a thing with itself. TigerBeetle refuses a transfer between two ledgers, so the separation is enforced.

The one rule the core ledger must never break:

> **core FBO = the sum of every non-negative customer claim balance**

Every movement on a claim is paired, leg for leg, with a movement on FBO. A loan's cash reaches FBO through Funding, and leaves toward the network through Settlement:

```
Funding  ->  FBO  ->  Settlement          (cash, core)
Loan     ->  Claim -> Network Activity    (claims, core)
```

## Paired: you book the held side, Quill books the cash

The core ledger is a [paired ledger](onboarding.md#paired-ledgers). Each account declares an `offset` in the YAML: the cash account it moves with, `none`, or `self` for cash itself. When you debit X and credit Y, Quill adds the transfer from X's cash to Y's cash in the same chain. So **you send only the movements between held accounts** and never the FBO, Funding or Settlement leg. A held account against a cash account is refused: that is the hand-written cash leg, which would now be booked twice.

| Account | `offset` | So a debit on it also debits |
|---|---|---|
| a customer claim | its FBO | `liabilities:fbo` |
| a loan account (a claim on Funding) | Funding | `liabilities:funding` |
| `assets:overcapture:<loan id>` | `liabilities:funding:usd`, given when it is opened | `liabilities:funding` |
| `liabilities:network-activity` | `liabilities:settlement` | `liabilities:settlement` |
| `assets:ach-receivables` | `assets:ach-originations` | `assets:ach-originations` |
| loan control, originator, loan origination, adjustment, write-off, interchange, opening balance | `none` | nothing |
| FBO, Funding, Settlement, card network, ACH originations | cash (`self`, or an `fbo`) | nothing: it is cash |

Two held accounts with the same cash add nothing, so claim to claim on one FBO moves no cash. A pending hold moves nothing; the cash leg comes when the hold is **posted**, for the amount posted. A void adds nothing. Cash against cash, such as Settlement to the card network, is yours to book: it is a cash move with no held side.

The recipes below show only what you send, and then what Quill adds.

## Reading debit and credit here

Every transfer names one account to debit and one to credit. What that does to a balance depends on the account's **kind** (see [Debits, credits and balances](integration-guide.md#debits-credits-and-balances)).

The cash accounts are **credit-normal**, like the claims they back: the FBO, Funding, Settlement and the card network all grow with a credit. That is how the bank sees a deposit, and how a BAI2 file reads: a credit line is money in. So cash moving from Funding to FBO **debits Funding and credits FBO**, and the arrow `Funding -> FBO` in this page and in the simulation points from the account debited to the account credited.

| Grows with | Accounts here |
|---|---|
| a credit | FBO, Funding, Settlement, card network, customer claim, loan account, Network Activity, Loan Origination, Loan Control, Originator, and every `bank:` cash account |
| a debit | ACH receivables, ACH originations, the overcapture receivable, Adjustment, the write-off expense |

A type name says which side grows, not what the account is for. The `fbo` type is credit-normal. Settlement and the card network are declared as `liability`, the other credit-normal type, because they may go negative where an `fbo` may not. Everything that must stay at zero or above is enforced by the ledger: an `fbo` and a claim both refuse a debit that would overdraw them.

## Accounts

Declared in the YAML (core unless marked `bank`):

| Account | Type | Role |
|---|---|---|
| `liabilities:fbo:usd` | `fbo` | The pooled deposit. Customer claims are claims on it. Never negative |
| `liabilities:funding:usd` | `fbo` | The funding buffer. Loan accounts are claims on it. Never negative, so a draw the buffer cannot cover is refused |
| `liabilities:settlement:usd` | `liability` | Cash held to pay the network. What is left after settlement is interchange |
| `liabilities:card-network:usd` | `liability` | Net paid to the network, a running total |
| `liabilities:network-activity:usd` | `liability` | What we owe the network. A running total, not netted |
| `liabilities:loan-origination:usd` | `liability` | The contra of Funding. Each Treasury disbursement debits it, so it runs negative: the total disbursed |
| `liabilities:loan-control:<partner>:usd` | `liability` | Negative from loan authorization until Treasury disburses. One per partner |
| `liabilities:originator:<partner>:usd` | `liability` | A mirror of the outside world. Its balance is minus what Treasury has disbursed |
| `assets:ach-receivables:usd`, `assets:ach-originations:usd` | `settlement` | The two sides of the ACH pull that recovers an overcapture |
| `assets:adjustment:usd` | `suspense` | Where a settlement difference waits for a cause |
| `expenses:overcapture-write-off:usd` | `expense` | An overcapture that cannot be recovered |
| `revenue:interchange:usd` | `revenue` | Interchange once recognized. The recipes leave it in Settlement |
| `equity:opening-balance:usd` | `equity` | The other side of seeding Funding |
| `bank:liabilities:{fbo,funding,settlement,card-network}:usd` | `liability` | The bank's accounts, as BAI2 reports them |
| `bank:liabilities:originator:<partner>:usd` | `liability` | The source of a partner's wire |
| `bank:liabilities:fed-ach:usd` | `liability` | The source of the ACH credit that recovers an overcapture |
| `bank:equity:opening-balance:usd` | `equity` | The other side of a BAI2 opening balance |

The bank ledger uses types with no balance limit on purpose. It copies what the bank reported, and a posting must never be refused. A surprise on the bank side is something to reconcile, not to reject.

Opened over the API, never declared:

| Account | Type | Against | When |
|---|---|---|---|
| Customer claim | `customer_claim` | `liabilities:fbo:usd` | One per customer |
| Loan account | `customer_claim` | `liabilities:funding:usd` | One per loan, at loan authorization |
| `assets:overcapture:<loan id>:usd` | `suspense` | none | The first time that loan is overcaptured |

A claim cannot be overdrawn. That is why a loan account can never go negative, and so the exposure of an overcapture lives in its own receivable. It also means an ordinary draw is capped at the undrawn principal by the ledger itself.

Seed both Funding accounts once, from the bank's opening balance: on core debit `equity:opening-balance:usd`, credit `liabilities:funding:usd`; on bank debit `bank:equity:opening-balance:usd`, credit `bank:liabilities:funding:usd`. The simulation starts at $1,000.

## The recipes

Each block is one linked chain unless it says otherwise: all of it lands or none of it. Order inside a chain matters: a claim must be funded before it is spent. Tables list what you send; **Quill adds** names the cash leg it books after each one.

### 1. Loan authorization (core)

| Debit | Credit | Amount |
|---|---|---|
| `liabilities:loan-control:<partner>` | the loan account | the principal |

The control goes to minus the principal. That is the open item the Treasury disbursement clears. No cash moves: the Funding buffer covers the same-day spend.

### 2. Card authorization of A (core)

| | Debit | Credit | |
|---|---|---|---|
| a | the loan account | the customer claim | posted: the draw. Refused if A is more than the undrawn principal |
| c | the customer claim | `liabilities:network-activity` | **pending**, `user_data_128` = the authorization token, `timeout_secs` 0: the hold |

**Quill adds** after (a): debit `liabilities:funding`, credit `liabilities:fbo`, for A. It is refused if Funding holds less than A, and the chain with it: decline the swipe. (c) is pending and adds nothing.

After the chain, claim and FBO have each gone up by A, so the rule holds, and the hold ties the claim up without moving a balance.

The draw is posted, not pending, because TigerBeetle checks a claim's pending debit against its posted credits. A pending credit does not count, so a pending draw and a pending hold in one chain would be refused. There is one pending transfer per authorization, so [`active_pending`](recipes.md) finds it by the token. Put the cash leg in the clearing, not in a second hold under the same token.

### 3. Clearing of C against the authorization A (core)

The clearing posts the hold and pays out the cash, in one chain.

| | Debit | Credit | |
|---|---|---|---|
| d | | | **post** the hold of (c) for min(C, A). See [Recipes](recipes.md) for partial and repeated clearings |

**Quill adds** after the post: debit `liabilities:fbo`, credit `liabilities:settlement`, for the amount posted (e), the cash toward the network. Over the whole clearing the cash out is C.

- **C = A.** Post the whole hold (`Finalize::Yes`).
- **C < A and nothing more will clear.** `Finalize::Yes` releases the rest of the hold. Then give back the unspent draw, A − C: debit the customer claim and credit the loan account. Quill adds debit `liabilities:fbo`, credit `liabilities:funding`.
- **C > A: an overcapture of X = C − A.** The network cleared more than was drawn. **Do not reject it.** It has already happened. Post the hold in full, then in the same chain:

| | Debit | Credit | |
|---|---|---|---|
| f | `assets:overcapture:<loan id>` | the customer claim | posted: the excess, a tagged draw. This is the exposure |
| h | the customer claim | `liabilities:network-activity` | posted: X |

**Quill adds** after (f): debit `liabilities:funding`, credit `liabilities:fbo`, for X (g). After (h) and after the post: debit `liabilities:fbo`, credit `liabilities:settlement`, for X and for A, so **C** in all (e).

The loan account stays at zero or above, the claim ends where it started, and Funding ends X lower than it would have. The partner funds principal only, so the X is the company's money until it is recovered or written off. If (g) is refused, the buffer is exhausted: book the clearing through an alerting path of your own, because the network will still settle it.

### 4. A merchant refund of R on a loan-backed purchase (core)

The refund goes back into the loan's account, not into the claim. One chain, claim side then cash side:

| | Debit | Credit |
|---|---|---|
| 1 | `liabilities:network-activity` | the customer claim |
| 3 | the customer claim | the loan account |

**Quill adds** after (1): debit `liabilities:settlement`, credit `liabilities:fbo` (2). After (3): debit `liabilities:fbo`, credit `liabilities:funding` (4).

Settlement goes negative until the network pays it, and that is allowed. The settlement file's refund line (recipe 5) closes it.

### 5. The network's settlement files (core)

The CSV is per transaction. Book one chain per settlement batch.

| Line | Debit | Credit |
|---|---|---|
| Sale S | `liabilities:settlement` | `liabilities:card-network` |
| Refund R | `liabilities:card-network` | `liabilities:settlement` |
| Interchange I | `liabilities:card-network` | `liabilities:settlement` |
| Adjustment | either way, by sign | |

VSS-115 is the net settlement: **Σ sales − Σ refunds − Σ interchange ± adjustments** must equal it. It is a control total, not a booking. If the batch does not match, do not book it. Park the difference in `assets:adjustment:usd` and find the cause. Network Activity is **not** netted here: the card-network account carries the cash side, and Network Activity keeps its total.

After a batch, Settlement holds the interchange: for the three loans, $240 − $240 + $6 = $6, and the card network holds $234.

### 6. The Treasury disbursement (core)

An internal event of ours. It is **not** the bank file and does not wait for it. Per disbursed loan, one linked pair:

| | Debit | Credit |
|---|---|---|
| clears the loan's funding | `liabilities:originator:<partner>` | `liabilities:loan-control:<partner>` |
| refills Funding | `liabilities:loan-origination` | `liabilities:funding` |

The control returns to zero, and Funding goes back up by the principal. An amount that matches no loan (a double payment) is booked as the same pair, tagged unapplied. It makes the control positive.

### 7. BAI2 files (bank ledger)

One transfer per transaction record. BAI2 balance records are assertions to check, not transfers: opening balance plus the transactions must equal the closing balance. Make the id from the file id and the record sequence, so a resent file changes nothing.

| BAI2 line | Debit | Credit |
|---|---|---|
| Draws leave the Funding buffer | `bank:liabilities:funding` | `bank:liabilities:fbo` |
| Book transfer, FBO to Settlement | `bank:liabilities:fbo` | `bank:liabilities:settlement` |
| A partner's wire | `bank:liabilities:originator:<partner>` | `bank:liabilities:funding` |
| The VSS-115 net paid | `bank:liabilities:settlement` | `bank:liabilities:card-network` |
| ACH credit (recovery) | `bank:liabilities:fed-ach` | `bank:liabilities:fbo` |
| Recovered cash swept back (assumed) | `bank:liabilities:fbo` | `bank:liabilities:funding` |

### 8. Overcapture afterwards

The exposure is the balance of `assets:overcapture:<loan id>`, and Funding is short by the same amount. There are two ways out.

**Recovered by ACH.** The ACH recipe books the pull. When it settles, the claim and FBO are credited together, then the claim is applied to the exposure, with a paired cash leg that refills Funding:

| | Debit | Credit |
|---|---|---|
| ACH settles | `assets:ach-receivables` | the customer claim |
| Apply to the overcapture | the customer claim | `assets:overcapture:<loan id>` |

**Quill adds** after the first: debit `assets:ach-originations`, credit `liabilities:fbo`. After the second: debit `liabilities:fbo`, credit `liabilities:funding`, which refills it.

The receivable and Funding are back to where they were.

**Written off.** Debit `expenses:overcapture-write-off`, credit `assets:overcapture:<loan id>`. The loss is booked and the receivable is zero. Funding stays short, in core and at the bank, until the company tops it up. That top-up is not modeled.

### 9. A loan cancelled with principal undrawn

Debit the loan account, credit `liabilities:loan-control:<partner>`, for the undrawn part. If Treasury has already disbursed it, reverse the pair of recipe 6: debit `liabilities:loan-control`, credit `liabilities:originator`, and debit `liabilities:funding`, credit `liabilities:loan-origination`.

## Ids, codes and user data

Suggestions, to fix once and keep. The rules are in the [integration guide](integration-guide.md#transfer-codes).

- **Id.** Derive it from the event: a name-based UUID over the authorization or clearing token, the loan id, the settlement batch and line, or the BAI2 file id and sequence. A redelivered event is then the same request, and changes nothing.
- **`user_data_128`.** The authorization token on every leg of a purchase, which is also how its hold is found. For a loan's own legs, a UUID made from the loan id.
- **Codes**, for example: 10 loan authorization, 11 draw, 12 overcapture draw, 20 funding cash, 21 card spend, 22 card cash out, 30 network sale, 31 network refund, 32 interchange, 40 Treasury control, 41 Treasury funding, 50 recovery, 51 write-off.

## What to check

Quill has no reconciliation API yet, so these are queries of your own over balances and transfers. The simulation shows each of them.

| Check | Rule | If it fails |
|---|---|---|
| The invariant | Core FBO = Σ non-negative customer claims, always | A leg was booked without its pair. Stop |
| VSS-115 control total | Σ settled lines = the VSS-115 net | Park the difference in the adjustment account |
| Settlement | Core settlement = bank settlement once the net is paid. The remainder is interchange | A line is missing on one side |
| Loan Control alarm | Zero after Treasury disburses. Negative: a loan with no disbursement. Positive: one paid twice | Name the loans with the match below |
| Per-loan match | Every authorization has a disbursement keyed by loan. Lists the loans without one and the unapplied amounts | The balance only says something is wrong. This says what |
| Treasury against bank | Per partner, what Treasury recorded (the originator, in core) against the BAI2 wire (the originator, on the bank ledger) | A wire is short or over |
| Funding | Core Funding against the bank buffer. They differ by the wire gap above and nothing else | |
| Overcapture | Every `assets:overcapture:*` with a balance, with its age. Plus the written-off total | Chase the recovery, or write it off |

One control account per partner, not one for all: with a single account, a missing loan and a double payment cancel and the balance reads zero. The match still names both.

What each failure looks like in the simulation:

| Day-1 event | Loan Control | Treasury vs bank | Per-loan match |
|---|---|---|---|
| All disbursed, wires match | all zero | ties | clean |
| Wire short | zero | partner A short $60 | clean |
| Treasury skips L2 | A: −$60 | ties | L2 has no disbursement |
| Skips L2, B double-paid | A −$60, B +$60 (a single account shows zero) | ties | names L2 and the unapplied $60 |

## What Quill changed for this program

- **The `fbo` type is credit-normal.** Before, Quill treated an FBO as an asset: it grew with a debit and refused a credit that would take it below zero. That is the opposite of how the bank, a BAI2 file and the claims on the deposit see it. An FBO is now a liability-kind account, grows with a credit, and refuses a debit that would overdraw it, like a claim. This is a change in the SDK (`AccountType::kind`), the server's account flags, the `kind_matches_type` check in migration `0007`, the admin positions and the docs. An FBO made before the change cannot be converted, because TigerBeetle accounts are immutable: the migration refuses to run on a database that holds one, so reset the database and TigerBeetle.
- **`bnpl-debit` is affected.** Its FBO and Funding are `fbo` accounts, so their direction flips with this change, and `docs/simulator.md` (already marked out of date) describes the old one.

## Choices worth knowing

- **The draw is posted at authorization.** The hold is the only pending transfer. See recipe 2 for why.
- **Overcapture is a receivable, not a negative loan.** A claim cannot be overdrawn, so the exposure is its own account per loan.
- **FBO and Funding are `fbo` accounts on core.** A claim has to name an `fbo`, and the invariant needs FBO on the core ledger. They are declared with placeholder bank accounts (`910002`, `910003`): replace them with the real ones. A bank account is unique across all programs.
- **Network Activity is not netted.** An alternative you may prefer: at settlement, debit Network Activity and credit Settlement for the sale (so it goes to zero), and credit `revenue:interchange` for the interchange. That drops the card-network account on both ledgers. This program keeps the account, because a running total of the net paid is something to reconcile against the VSS-115 files.

## Not covered

Incremental authorizations (the draw grows, and the hold is replaced: see [Recipes](recipes.md#when-the-amount-of-an-authorization-changes)), chargebacks and disputes, ACH returns on the recovery pull, a company top-up of Funding after a write-off, sweeping interchange to revenue, loan repayment, and the real sponsor-bank accounts. `processor` is recorded and nothing more: set it to the one you integrate with.
