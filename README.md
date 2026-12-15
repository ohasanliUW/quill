<h1 align="center">Quill</h1>

<p align="center">
  <b>A double-entry ledger for fintechs and card programs.</b><br>
  TigerBeetle holds the money. Postgres holds the metadata. Quill gives you the HTTP API in between.
</p>

<p align="center">
  <img alt="Rust 1.88+" src="https://img.shields.io/badge/rust-1.88%2B-b7410e">
  <img alt="Ledger: TigerBeetle" src="https://img.shields.io/badge/ledger-TigerBeetle-1f6feb">
  <img alt="Postgres 17" src="https://img.shields.io/badge/metadata-Postgres%2017-336791">
  <img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-3da639">
  <img alt="Status: pre-release" src="https://img.shields.io/badge/status-pre--release-d4a017">
</p>

<p align="center">
  <img src="docs/images/admin-transfers.png" width="880" alt="The Quill admin UI listing a program's transfers: pending holds, posts and single transfers with their accounts, amounts, codes and references">
</p>

Quill is the ledger behind a card or wallet product: accounts, transfers, holds and balances, with the
rules a sponsor-bank program needs built in. It is ledger only. Customer identity, KYC and card processing
stay in your systems; Quill knows a customer as one opaque `external_ref`.

- **Balances cannot drift.** Every movement is a double-entry transfer in [TigerBeetle](https://tigerbeetle.com),
  which is the source of truth. Postgres stores names, bank details and status history, never a balance.
- **Card flows are first class.** Pending holds, full and partial posts, replacements and voids map directly
  onto authorization, clearing, incremental authorization and reversal.
- **Retries are safe by construction.** You choose every transfer id, so a redelivered webhook is the same
  request and the ledger answers `existed`. Opening an account is idempotent on its account number or name.
- **Tenants are isolated in the ledger itself.** Each program gets its own TigerBeetle ledger per currency,
  so a transfer between two programs is refused by TigerBeetle, not by an `if`.
- **Atomic chains.** Link transfers and they land together or not at all.
- **A freeze costs the hot path nothing.** Freezing closes the account in TigerBeetle, so an authorization
  against a frozen claim fails at the ledger without a Postgres read.
- **Programs are configuration.** Tenants and their internal accounts are declared in YAML, validated at
  build time, and applied at startup.

## Contents

- [How it fits together](#how-it-fits-together)
- [Quick start](#quick-start)
- [A card purchase, end to end](#a-card-purchase-end-to-end)
- [Concepts](#concepts)
- [HTTP API](#http-api)
- [Admin UI and simulator](#admin-ui-and-simulator)
- [Rust SDK](#rust-sdk)
- [Configuration](#configuration)
- [Repository layout](#repository-layout)
- [Documentation](#documentation)
- [Development](#development)
- [Status](#status)

## How it fits together

```mermaid
flowchart LR
    backend["Your backend<br/>webhooks, payouts, fees"]
    operator["Operators"]

    subgraph quill["Quill"]
        server["quill-server<br/>HTTP API"]
        admin["quill-admin<br/>read-only web UI"]
        sim["quill-sim<br/>event simulator"]
    end

    tb[("TigerBeetle<br/>transfers and balances")]
    pg[("Postgres<br/>account metadata")]

    backend -- "JSON /v1" --> server
    sim -- "JSON /v1" --> server
    operator --> admin
    server --> tb
    server --> pg
    admin -. "reads" .-> tb
    admin -. "reads" .-> pg
```

`quill-server` is the only writer. `quill-admin` is a separate process with a read-only database session and
its own small connection pool, so looking at the books can never slow down or restart the path that moves
money. `quill-sim` plays the part of an integrator's backend and talks to the server over the same public API
you would use.

## Quick start

You need Docker, git and a stable Rust toolchain (1.88 or newer).

```sh
git clone https://github.com/ohasanliUW/quill.git && cd quill

make up                                  # Postgres 17 and a single-replica TigerBeetle
cp .env.example .env && set -a && . ./.env && set +a
QUILL_PROGRAMS_DIR=programs make run     # migrates, onboards programs/*.yaml, serves :8080
```

The first `make run` clones TigerBeetle at the pinned tag and builds its Rust client into `vendor/` (the
client is not on crates.io), which takes a few minutes. After that, in another terminal:

```sh
curl localhost:8080/healthz        # ok
curl localhost:8080/readyz         # {"postgres":true,"ledger":true}
curl localhost:8080/v1/programs    # the programs declared in programs/
```

## A card purchase, end to end

This walks a customer's money through a deposit, a card authorization and its clearing on the `acme-debit`
program from [`programs/example.yaml`](programs/example.yaml). The responses shown are what the server
returns. It needs `jq`.

```sh
Q=localhost:8080/v1/programs/acme-debit
post() { curl -s -X POST "$Q/$1" -H 'content-type: application/json' -d "$2"; }
```

**1. Open the accounts.** The FBO is the pooled deposit at the sponsor bank, the claim is one customer's
share of it, and the settlement account is where money in flight with the processor sits.

```sh
FBO=$(post accounts '{
  "type": "fbo", "currency": "USD", "name": "liabilities:fbo:usd",
  "sponsor_bank": "Acme Bank", "bank_account_number": "123456",
  "account_holder_name": "Acme Debit FBO"
}' | jq -r .id)

SETTLEMENT=$(post accounts '{
  "type": "settlement", "currency": "USD", "name": "assets:settlement:usd"
}' | jq -r .id)

CLAIM=$(post accounts '{
  "type": "customer_claim", "currency": "USD", "account_number": "BO-1001",
  "external_ref": "cust_8f2a", "custodial_account_id": "'$FBO'"
}' | jq -r .id)
```

**2. Deposit $100.00.** Amounts are integers in minor units, sent as strings. Transfer codes are yours to
define; here `1` is a card purchase and `5` a deposit.

```sh
post transfers '{"currency": "USD", "transfers": [
  {"type": "single", "id": "7d0c3a52-1f0e-4b8a-9c57-2f1f6f0a4e11",
   "debit": "'$SETTLEMENT'", "credit": "'$CLAIM'", "amount": "10000", "code": 5}
]}'
```

**3. Authorize a $29.74 purchase.** The processor's authorization token becomes the id of a pending
transfer, and the `user_data_128` that groups everything belonging to this purchase.

```sh
post transfers '{"currency": "USD", "transfers": [
  {"type": "pending", "id": "198d1132-b34e-4445-a5ca-2e0fe4a55e26",
   "debit": "'$CLAIM'", "credit": "'$SETTLEMENT'", "amount": "2974", "code": 1,
   "user_data_128": "198d1132-b34e-4445-a5ca-2e0fe4a55e26", "timeout_secs": 0}
]}'

curl -s $Q/accounts/$CLAIM/balance | jq -c '{balance, available}'
```

```json
{"balance":"10000","available":"7026"}
```

The hold lowers `available` and leaves `balance` alone. Spending more than is available is refused by the
ledger, not by application code:

```json
{"results":[{"id":"c1a7e0de-…","status":"rejected","timestamp":null,
             "rejection":{"code":"exceeds_credits","message":"exceeds credits"}}]}
```

**4. Clear it.** The clearing webhook carries its own token (the id of the post) and the authorization's
token (the `pending_id`), so the handler looks nothing up.

```sh
post transfers '{"currency": "USD", "transfers": [
  {"type": "post", "id": "5b0f6e8e-9b64-4a36-a0cb-52f6d1a3b3a7",
   "pending_id": "198d1132-b34e-4445-a5ca-2e0fe4a55e26"}
]}' | jq -c '.results[] | {id, status}'
```

```json
{"id":"5b0f6e8e-9b64-4a36-a0cb-52f6d1a3b3a7","status":"created"}
```

Send the same request again, as a redelivered webhook would, and nothing moves:

```json
{"id":"5b0f6e8e-9b64-4a36-a0cb-52f6d1a3b3a7","status":"existed"}
```

```sh
curl -s $Q/accounts/$CLAIM/balance | jq -c '{balance, available}'
```

```json
{"balance":"7026","available":"7026"}
```

**5. Read the purchase back** by its group id:

```sh
curl -s "$Q/transfers?currency=USD&user_data_128=198d1132-b34e-4445-a5ca-2e0fe4a55e26" \
  | jq -c '.data[] | {id, amount, pending_id}'
```

```json
{"id":"198d1132-b34e-4445-a5ca-2e0fe4a55e26","amount":"2974","pending_id":null}
{"id":"5b0f6e8e-9b64-4a36-a0cb-52f6d1a3b3a7","amount":"2974","pending_id":"198d1132-b34e-4445-a5ca-2e0fe4a55e26"}
```

This is the shortest path through the API, not a complete set of books: a real deposit also credits the FBO
in the same chain, so that the claims always add up to the deposit. The
[integration guide](docs/integration-guide.md) covers that, and [recipes](docs/recipes.md) covers split
clearings, several purchases in flight and incremental authorizations.

## Concepts

**Programs** are the tenants. A program is one card program of a fintech: a processor (Stripe, Marqeta) or a
direct network integration, sponsored by a bank. Every account belongs to exactly one program, every URL
starts with `/v1/programs/{program_id}`, and another program's account is a 404, as if it did not exist.
Programs are declared in YAML and applied at startup. See [onboarding](docs/onboarding.md).

**Accounts** come in two classes. Balances are signed from each account's normal side.

| Class | Types | Notes |
|---|---|---|
| Customer claims | `customer_claim` | A customer's claim on a share of one FBO deposit. Cannot be overdrawn. The only type that can be frozen or closed |
| Internal accounts | `fbo`, `reserve`, `settlement`, `suspense`, `revenue`, `expense`, `equity`, `liability` | Your own books. `fbo` and `reserve` cannot go negative; the others can |

An account's id is its TigerBeetle id. Opening is write-last: the row is staged `pending`, the account is
created in TigerBeetle, then the row is marked `active`, and a background sweep finishes anything a crash or
a ledger outage left half done.

```
pending → active ⇄ frozen → closed
```

**Transfers** are sent in batches to one endpoint. Each is one of five types, and the type decides the
TigerBeetle flags, so no request can produce a combination the ledger forbids.

| `type` | Does |
|---|---|
| `single` | Moves the amount at once |
| `pending` | Reserves the amount (a hold). `timeout_secs` says when it expires, `0` for never |
| `post` | Settles a hold, in full or in part; can keep the remainder held under a new id |
| `replace` | Voids a hold and books a new one for a new total, atomically |
| `void` | Releases a hold |

Set `linked: true` to chain a transfer to the next one. A chain lands whole or not at all, and single
transfers and chains can share a request.

**Named and paired ledgers.** A program can keep more than one ledger per currency, for example `core` (what
the product knows) and `bank` (what the bank reports), and reconcile one against the other. On a paired
ledger, Quill books the cash leg that goes with a transfer between held accounts, in the same chain.

## HTTP API

JSON under `/v1`. Ids are hyphenated UUIDs, amounts are decimal strings in minor units, timestamps are RFC
3339 UTC. Every error has the body `{"error": {"code", "message"}}`.

| Method | Path | |
|---|---|---|
| GET | `/v1/programs`, `/v1/programs/{program_id}` | Programs (read-only) |
| POST | `…/accounts` | Open an account. `201` created, `202` left pending while the ledger is down, `200` repeat of an earlier request |
| GET | `…/accounts`, `…/accounts/{id}` | List with filters and cursor paging, or get one |
| GET | `…/accounts/{id}/balance` | Balance and available balance, read from TigerBeetle only |
| POST | `…/accounts/{id}/freeze`, `/unfreeze`, `/close` | Claims only. `200` once enforced, `202` while only recorded |
| GET | `…/accounts/{id}/status-changes` | Freeze, unfreeze and close history |
| POST | `…/transfers` | Create transfers, singly or in chains |
| GET | `…/transfers`, `…/transfers/{id}` | List by `user_data_*` and `code`, or get one |
| GET | `…/transfers/active-pending` | The hold still open under a `user_data_128` |
| GET | `…/accounts/{id}/transfers`, `/balances` | An account's transfers, and its balance after each |
| GET | `/healthz`, `/readyz` | Liveness, and whether Postgres and TigerBeetle are reachable |

`…` stands for `/v1/programs/{program_id}`. The full shapes are in the
[API reference](docs/api-reference.md).

> [!IMPORTANT]
> Quill has no authentication of its own. Run it on a private network behind your gateway or mTLS, and do
> not expose it to the internet.

## Admin UI and simulator

`quill-admin` is an operator's view of a program: live balances, internal accounts, customer claims, freezes
and closures, every transfer, open holds, and the system transfers the public API hides. It writes nothing.
It is server-rendered Rust with [HTMX](https://htmx.org), has no JavaScript build step, and sends a strict
content security policy. See [`docs/admin.md`](docs/admin.md).

`quill-sim` plays a loan-backed card program against the server: loan authorizations, card authorizations,
clearings, reversals, refunds, network settlement files, Treasury disbursements and BAI2 files, with a page
of the recipe's reconciliation checks. See [`docs/simulator.md`](docs/simulator.md).

<p align="center">
  <img src="docs/images/simulator.png" width="880" alt="The Quill simulator: loans, card authorizations with their held and cleared amounts, customer balances, and the chain of transfers each event posted">
</p>

Each needs the same environment as the server:

```sh
make run-admin    # http://127.0.0.1:8081
make run-sim      # http://127.0.0.1:8082
```

## Rust SDK

`quill-sdk` holds the request and response types the server itself uses, so a Rust client and the server
agree on the wire format by construction. It does not include an HTTP client yet; use any HTTP library with
these types.

```rust
use quill_sdk::{AccountView, Currency, OpenAccountRequest, TransferId};

let request = OpenAccountRequest::CustomerClaim {
    currency: Currency::Usd,
    account_number: "BO-1001".into(),
    external_ref: "cust_8f2a".into(),
    custodial_account_id: fbo_id,
};
// POST it as JSON, then deserialize the response:
let account: AccountView = response.json().await?;

// A processor's token is a transfer id as it stands:
let hold: TransferId = "198d1132-b34e-4445-a5ca-2e0fe4a55e26".parse()?;
// And when there is no vendor id to use, a time-ordered one:
let fresh = TransferId::generate();
```

## Configuration

Everything is a flag or an environment variable. The ones you will set first:

| Variable | Default | |
|---|---|---|
| `DATABASE_URL` | required | Postgres connection string |
| `TIGERBEETLE_ADDRESSES` | `127.0.0.1:3000` | Comma-separated replica addresses |
| `TIGERBEETLE_CLUSTER_ID` | `0` | The id the cluster was formatted with |
| `QUILL_LISTEN_ADDR` | `0.0.0.0:8080` | |
| `QUILL_PROGRAMS_DIR` | unset | Directory of program YAML files, applied at startup |
| `QUILL_LOG_FORMAT` | `pretty` | `json` for production |

The rest (timeouts, pool size, the sweep interval, skipping migrations) are listed in the
[integration guide](docs/integration-guide.md#operating-notes), and the admin server's in
[`docs/admin.md`](docs/admin.md#configuration).

## Repository layout

| Path | |
|---|---|
| [`crates/quill-server`](crates/quill-server) | The HTTP server (axum): accounts, transfers, programs, the TigerBeetle and Postgres layers, sqlx migrations |
| [`crates/quill-sdk`](crates/quill-sdk) | Shared types and the JSON bodies of the HTTP API |
| [`crates/quill-programs`](crates/quill-programs) | Parses and validates program YAML; used by the server at startup and by its build script |
| [`crates/quill-admin`](crates/quill-admin) | The read-only operator web UI |
| [`crates/quill-sim`](crates/quill-sim) | The event simulator |
| [`programs/`](programs) | Program definitions, from a minimal [`example.yaml`](programs/example.yaml) to a two-ledger loan-backed card program |
| [`docs/`](docs) | Guides, reference and recipes |
| [`scripts/vendor-tigerbeetle.sh`](scripts/vendor-tigerbeetle.sh) | Builds the official TigerBeetle Rust client into `vendor/` |

## Documentation

| | |
|---|---|
| [Integration guide](docs/integration-guide.md) | Start here. Concepts, debits and credits, transfer ids and the card hot path, codes, user data, errors, operating notes |
| [API reference](docs/api-reference.md) | Every endpoint, field and status code |
| [Onboarding a program](docs/onboarding.md) | The program YAML, named ledgers and paired ledgers |
| [Recipes](docs/recipes.md) | Card flows as request sequences: one clearing, split clearings, two purchases in flight, incremental authorizations |
| [A loan-backed card program](docs/card-bnpl.md) | A worked two-ledger program: what to debit and credit for each event, and what to reconcile |
| [The admin server](docs/admin.md) | What it shows, how it is secured, how to add a page |
| [The simulator](docs/simulator.md) | The events it plays and the checks it runs |
| [TigerBeetle ledger guide](docs/TIGERBEETLE_LEDGER_GUIDE.md) | How TigerBeetle does ledgering, as a reference point |

Two walk-throughs are animated HTML pages. Clone the repository and open them in a browser:
[`docs/ledger-flow.html`](docs/ledger-flow.html) shows how Postgres and TigerBeetle record a deposit, a card
purchase and a network drawdown, and
[`docs/card-bnpl-simulation.html`](docs/card-bnpl-simulation.html) plays the loan-backed
program step by step.

## Development

```sh
make test          # starts the dependencies and runs the workspace tests
make test-ledger   # the tests that need a real TigerBeetle
make lint          # cargo fmt --check and clippy with warnings denied
make fmt
make down          # stop Postgres and TigerBeetle
```

The workspace forbids `unsafe` and warns on `unwrap` and `expect` outside tests. Program files under
`programs/` are checked by `cargo build -p quill-server`, with the same code the server runs at startup, so
a bad file fails the build instead of the deploy.

If `make up` stops at `tigerbeetle-init`, the data volume is already formatted and TigerBeetle will not
format over it. `docker compose down -v` clears both stores for a clean start.

The compose file is for development: it runs one TigerBeetle replica, and production needs at least three.

## Status

Quill is pre-release (`0.1.0`), and its API can still change.

- **Available:** programs, the accounts API (open, read, list, balance, freeze, unfreeze, close), the
  transfers API (create singly or in chains, read, list, find an open hold, balance history), the admin UI
  and the simulator.
- **Not yet:** a reconciliation API, an HTTP client in the SDK, and user data on accounts.
- **Outside Quill:** authentication (run it behind your gateway), customer identity and KYC.

## License

Apache-2.0, as declared in [`Cargo.toml`](Cargo.toml).
