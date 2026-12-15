# The admin server

`quill-admin` is a second server beside `quill-server`. It serves the operator's web UI, and is where any
management API will go. It is a separate process on purpose: looking at accounts and managing them must not
share a process, a port, a connection pool or a restart with the hot path (transfers and balances).

```
make up                # Postgres and TigerBeetle
make run               # quill-server on :8080 (migrates, onboards programs)
make run-admin         # quill-admin on :8081
```

Open <http://127.0.0.1:8081>. It starts on the first program.

## What it does

Everything is scoped to a program (`/p/{program}/...`); the switcher at the top of the sidebar changes program
and keeps the section.

| Section | Page | Shows |
|---|---|---|
| | Overview | Accounts by status and type, accounts stuck opening, unconfirmed status changes, the program's ledgers, whether both stores are reachable |
| Accounts | Account Balances | Every account with its live balance from TigerBeetle: posted debits and credits, holds, balance, available |
| | Internal Accounts | The fintech's own books: FBO deposits (with sponsor bank), reserves, revenue, expense, suspense, settlement |
| | User Claims | Customers' claims; filter by external ref or account number |
| | Freezes & Closures | Every status change, and whether the ledger has confirmed it |
| | Account detail | Metadata, balances, status history, recent transfers |
| Transfers | All Transfers | Every transfer of a currency's ledger, newest first; filter by code, `user_data_128`, dates |
| | Pending Holds | Pending transfers still open, with expiry. Reads the newest 1,000 transfers and says so |
| | System Transfers | The freeze, sweep and close transfers the server makes itself, which the public API hides |
| | Find a Transfer | Look one up by id |
| | Reconciliation | Coming soon |

## What it does not do

It writes nothing. Its Postgres sessions are read-only (`default_transaction_read_only`) with a statement
timeout, it never runs migrations, onboarding or the sweep, and it only reads from TigerBeetle. Its pool is
small (`QUILL_ADMIN_DB_MAX_CONNECTIONS`, default 4) so it cannot take connections from the main server.

## Security

There is **no login**. The server binds to `127.0.0.1` by default; put it behind an authenticating proxy
(oauth2-proxy, an identity-aware proxy, a VPN) before exposing it. The proxy names the operator in request
headers, which the profile card at the bottom of the sidebar shows:

| Setting | Default |
|---|---|
| `QUILL_ADMIN_USER_HEADER` | `x-forwarded-email` |
| `QUILL_ADMIN_NAME_HEADER` | `x-forwarded-user` |

The headers are for display only; nothing is decided by them. Reaching the server directly lets anyone claim
any name, which is one more reason it must only be reachable through the proxy.

Every response carries a strict content security policy (`script-src 'self'; style-src 'self'`, nothing from
elsewhere), `X-Frame-Options: DENY` and `Cache-Control: no-store`. The page loads one script, HTMX 4, which is
compiled into the binary, and uses no inline script or style. Page content is escaped by `maud`.

## Configuration

| Variable | Default | |
|---|---|---|
| `DATABASE_URL` | | The same Postgres as `quill-server` |
| `TIGERBEETLE_ADDRESSES`, `TIGERBEETLE_CLUSTER_ID`, `TIGERBEETLE_TIMEOUT_SECS` | as `quill-server` | |
| `QUILL_ADMIN_LISTEN_ADDR` | `127.0.0.1:8081` | |
| `QUILL_ADMIN_DB_MAX_CONNECTIONS` | `4` | |
| `QUILL_ADMIN_STATEMENT_TIMEOUT_SECS` | `5` | |
| `QUILL_ADMIN_REQUEST_TIMEOUT_SECS` | `30` | |
| `QUILL_LOG_FORMAT` | `pretty` | `pretty` or `json` |

`/healthz` is liveness and `/readyz` checks both stores, as on `quill-server`.

## How it is built

- Rust, `axum`, and `maud` for HTML. No JavaScript build step, no npm, no framework: the only script is
  `crates/quill-admin/assets/htmx.min.js` (HTMX 4.0.0, with its licence beside it).
- It reuses `quill-server` as a library (`AppState`, the account, program and transfer services), so what it
  shows is what the API would return. Reads only the admin needs are in `src/queries.rs`.
- `src/shell.rs` is a middleware. Handlers return a `Page` (just the content); the middleware wraps it in the
  full document for a normal request, or for an HTMX request in a fragment: the title, the content, and the
  sidebar again in an `<hx-partial>` so its active item follows. Filter forms swap only `#results`, and long
  lists load the next page when a last "loading" row scrolls into view.
- HTMX 4 inheritance is explicit (`hx-boost:inherited`, `hx-target:inherited`). Nothing uses `hx-on`, `js:`
  values or trigger filters, which are the only paths to `eval`, so the policy needs no `unsafe-eval`.

## Adding a page, or an API

A page is a function returning `Result<Reply, AdminError>` in `src/pages/`, a route in `pages::routes`, and an
entry in `ui::Nav` and the sidebar (`ui/layout.rs`). Management APIs go under `/api` in `lib.rs::router`, outside
the HTML shell; anything that writes needs its own database role rather than the read-only pool.

## Tests

`cargo test -p quill-admin` (needs `DATABASE_URL`, as `make test` sets). Unit tests cover formatting, balance
arithmetic and header handling. `tests/pages.rs` runs every page against a real Postgres and an in-memory
ledger: whole document and HTMX fragment, filters, paging, program isolation, escaping, security headers, and
that the pool is read-only.
