# The simulator

`quill-sim` is a web UI that plays a fintech's backend against `quill-server`'s HTTP API for the [`card-bnpl`](card-bnpl.md) program. It holds no ledger of its own: every action is a chain of transfers sent to the server, and every balance is read back from it. The admin dashboard shows the same transfers and balances, so you can play an event here and watch it land there.

It is guidance for integrators, not part of Quill's job: Quill holds the ledgers, and the integrator's backend decides what to book when an event arrives. Read each action as "this is what the backend would send".

```
make up                # Postgres and TigerBeetle
make run               # quill-server on :8080, applies programs/card-bnpl.yaml
make run-admin         # the dashboard on :8081
make run-sim           # quill-sim on :8082
```

Open the simulator at <http://127.0.0.1:8082> and the dashboard at <http://127.0.0.1:8081> (program `card-bnpl`). The simulator opens a claim for three customers (Alice, Bob, Carol) and seeds the Funding buffer with $1,000 on both ledgers, if it has not been seeded. The server must have applied the current program file: restart it after pulling.

| Setting | Default | |
|---|---|---|
| `QUILL_SIM_LISTEN_ADDR` | `127.0.0.1:8082` | There is no login: keep it on loopback |
| `QUILL_URL` | `http://127.0.0.1:8080` | Where `quill-server` listens |
| `QUILL_SIM_PROGRAM` | `card-bnpl` | The program to drive. `bnpl-debit` selects the older simulator, which is out of date |

The state of the simulator (the list of loans and purchases, the network file waiting, what the bank has yet to report) is kept in memory, so it starts empty on a restart. The ledger and the accounts are not affected, and the new run's loans and purchases are separate from the earlier ones.

## The events

The first column is where the event comes from: the card processor, the loan platform, the card network, Treasury or the bank. The recipe numbers are those of [`card-bnpl.md`](card-bnpl.md#the-recipes).

| From | Event | Action | Recipe | Transfers |
|---|---|---|---|---|
| Loan platform | `auth_charge`, the pre-purchase loan goes `CREATED` | Loan authorized | 1 | Loan Control → loan account |
| Marqeta | `authorization` | Card authorization | 2 | loan account → claim, Funding → FBO (both posted); claim → Network Activity (pending) |
| Marqeta | `authorization.clearing`, equal to the hold | Clearing | 3 | post the hold; FBO → Settlement |
| Marqeta | `authorization.clearing`, less than the hold | Clearing, with "last" | 3 | post part, release the rest, give back the unspent draw and cash |
| Marqeta | `authorization.clearing`, more than the hold | Clearing (an overcapture) | 3, 8 | post the hold; the excess drawn on a per-loan receivable, with its cash and Network Activity legs |
| Marqeta | `authorization.reversal`, `.issuerexpiration` | Reversal | 3 | release the hold; give back the draw and the cash. The loan is not voided |
| Marqeta | `refund`, `refund.authorization.clearing` | Refund | 4 | Network Activity → claim, Settlement → FBO, claim → loan account, FBO → Funding |
| Card network | the settlement CSV and VSS-115 | Network settlement batch | 5 | Settlement → card network (sales); card network → Settlement (refunds and interchange) |
| Treasury | the disbursement, an internal event | Treasury disbursement | 6 | Originator → Loan Control; Loan Origination → Funding |
| Bank | the BAI2 file | BAI2 file | 7 | bank ledger only: draws, book transfers, wires, the VSS net, ACH |
| Customer ACH | the recovery pull settles | Overcapture recovered | 8 | ACH → claim and FBO; claim → receivable; FBO → Funding |
| Finance | no recovery | Overcapture written off | 8 | write-off expense → receivable |
| Loan platform | `void_charge`, `expire_loan`, user cancel | Loan cancelled | 9 | loan account → Loan Control; if disbursed, the Treasury pair reversed |

A decline is the ledger refusing the chain: a draw above the undrawn principal, or cash the Funding buffer does not hold. The simulator then records the refusal and moves nothing.

Not simulated yet: `authorization.incremental` and `.advice`, disputes and chargebacks, loan finalization, and an ACH return. They are listed on the page with the reason.

## What each page shows

- **Events**: a form for every action, the loans and purchases with the actions each can take next, and the table above.
- **Books and checks**: every account on both ledgers with its balance, and the checks of the recipe. A check is *ok*, *waiting* (a file or a BAI2 report is still to come, which will close it) or *differs*:
  - the invariant, core FBO = the sum of the non-negative customer claims
  - FBO, Funding, Settlement and the card network, core against bank
  - the Loan Control alarm per partner
  - the overcapture exposure
  - the VSS-115 control total for the next batch
- **Latest postings** (on every page): each chain, with one row per transfer: its ledger, its code, the account debited and the account credited, the amount, and what the ledger answered.

## Transfer codes

| Code | Name | Used for |
|---|---|---|
| 10 | LOAN AUTHORIZATION | Loan Control → the loan account |
| 11 | DRAW | The loan account → the claim, and back |
| 12 | OVERCAPTURE DRAW | The overcapture receivable → the claim |
| 13 | LOAN CANCEL | The undrawn principal back to the control |
| 20 | FUNDING CASH | Funding → FBO, and back |
| 21 | CARD SPEND | The hold and the claim → Network Activity |
| 22 | CARD CASH OUT | FBO → Settlement |
| 30 | NETWORK SALE | Settlement → card network |
| 31 | NETWORK REFUND | Card network → Settlement |
| 32 | INTERCHANGE | Card network → Settlement |
| 40 | TREASURY CONTROL | Originator → Loan Control |
| 41 | TREASURY FUNDING | Loan Origination → Funding |
| 50 | RECOVERY | The ACH pull and its application |
| 51 | WRITE OFF | Write-off expense → receivable |
| 60 | BAI2 | Every transfer of a BAI2 file, on the bank ledger |

Quill gives codes no meaning; these are this program's own, as suggested in the recipe, and kept stable. Every transfer of a purchase carries the authorization token as `user_data_128`, which is also how the hold is found again.

## How it is tested

`crates/quill-server/tests/sim_card_events.rs` serves the real API on a free port over an in-memory ledger that enforces the account flags, starts the simulator against it, plays a day of events and checks that core FBO equals the claims after each step and that core and bank reconcile after the files. It needs `DATABASE_URL` (`make up`).

## What it does not do

It is not a model of Marqeta, a loan platform or a bank: there is a flat $2 of interchange per purchase, one clearing is not split by network rules, and a BAI2 file is derived from what the core ledger booked, so the two always agree unless you leave a file unreported. To see a difference, play an event and do not send the file that follows it.
