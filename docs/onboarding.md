# Onboarding a program

A fintech runs a card program through a processor (Stripe, Marqeta) or directly with a card network, sponsored by a bank. Quill calls that a **program**, and the program is the tenant: every account belongs to exactly one, and one program cannot see or touch another's accounts. A fintech with several programs onboards each one separately.

You declare a program in a YAML file. The server reads the files at startup and creates the program and its internal accounts. Customer claims are not part of onboarding: you open them over the [API](api-reference.md) once the program exists.

## Applying files

Point `QUILL_PROGRAMS_DIR` (or `--programs-dir`) at a directory. At startup the server reads every `*.yaml` and `*.yml` file in it, in file name order, and reconciles them with what exists:

| State | Result |
|---|---|
| Program or account is missing | Created |
| It exists with exactly the facts in the file | Accepted. Nothing changes, and an account left `pending` by a ledger outage is finished |
| It exists with different facts | Startup fails, naming the file and the entry |
| It exists but is not in the file | Left alone, with a warning in the log. Quill never deletes or edits |

So restarting with the same files is safe, and adding an account to a file creates just that account. Changing an existing account or a program's `processor` is refused: those are fixed once the program exists.

Every file is read and checked before anything is written. A typo in the third file does not leave the first two half applied. Startup fails, rather than serving a half-onboarded program, on any of: a YAML or validation error, two files declaring the same `program_id`, a clash with what exists, or an unreachable ledger or database.

Without `QUILL_PROGRAMS_DIR`, nothing is onboarded. Programs already in the database keep working.

### Checked at build time

`cargo build -p quill-server` reads every `*.yaml` and `*.yml` file of the repository's `programs/` directory and fails, naming the file and the reason, on anything startup would refuse for the file's own content: an unknown or misspelled key, a bad name, an account on a [paired ledger](#paired-ledgers) with no `offset`, an offset that names an account that is not cash or is declared later, an offset on an unpaired ledger, a `paired_ledgers` entry nothing is on, or two files declaring one `program_id`. Adding, editing or deleting a file reruns the check. The build script (`crates/quill-server/build.rs`) and the server run the same code, the `quill-programs` crate, so they cannot disagree.

It cannot see what needs the database, such as a clash with an account that already exists, or a directory that `QUILL_PROGRAMS_DIR` points to outside the repository. The server still checks those at startup.

## The file

```yaml
program_id: acme-debit
processor: marqeta
currencies: [USD]
internal_accounts:
  - type: fbo
    currency: USD
    name: liabilities:fbo:usd
    sponsor_bank: Acme Bank
    bank_account_number: "123456"
    account_holder_name: Acme Debit FBO
  - type: revenue
    currency: USD
    name: revenue:interchange:usd
    description: Interchange income
```

[`programs/example.yaml`](../programs/example.yaml) is a fuller starting point. Unknown fields are errors, so a misspelled `descripton` fails loudly instead of being ignored.

| Field | Type | |
|---|---|---|
| `program_id` | string | 1 to 63 characters: `a-z`, `0-9`, `_`, `-`, not starting with `_` or `-`. Appears in URLs. Never changes |
| `processor` | string | `stripe`, `marqeta` or `direct`. Recorded and returned by the API; Quill does not behave differently for any of them |
| `currencies` | list | Optional. The currencies the program works in (`USD`, `EUR`, `GBP`, `JPY`). Each gets a [ledger](#ledgers) when the program is onboarded, and no other currency can be used afterwards. The currencies of `internal_accounts` are always included |
| `paired_ledgers` | list | Optional. The ledgers that keep their accounts [paired with cash](#paired-ledgers), by name (`core`, `bank`). Fixed when the ledger is first made |
| `internal_accounts` | list | Optional. Opened in order |

A program has no bank or partner id: it is told apart by its `program_id` and its ledgers.

### Internal accounts

Each entry has the fields of the matching [open request](api-reference.md#open-an-account), and the same validation:

| `type` | Fields besides `type` |
|---|---|
| `fbo` | `currency`, `name`, `sponsor_bank`, `bank_account_number`, `account_holder_name`, optional `ledger` |
| `reserve`, `revenue`, `expense`, `suspense`, `settlement`, `equity`, `liability` | `currency`, `name`, optional `description`, optional `is_program_account`, optional `ledger`, and `offset` on a paired ledger |

`is_program_account` says whether the account is physical, a real account at the bank side, or only a book of ours. It defaults to `false`, our own book, which mirrors nothing at the bank. Set it to `true` for an account the bank also holds, such as a reserve or settlement account. An FBO is the deposit at the sponsor bank, so it is always `true` and takes no such field. Changing the flag of an existing account is a clash like any other changed fact.

`customer_claim` and `control` entries are rejected. A `name` is unique within the program, so two programs can both have `liabilities:fbo:usd`. The bank account of an FBO (`sponsor_bank` with `bank_account_number`) is unique across all programs, because it is a real account at a real bank.

### Named ledgers

A program can keep more than one ledger in a currency, to hold two views of its money apart. The `bnpl-debit` program keeps `core`, what the product knows (customers' claims and our own books), and `bank`, what the bank knows (its real accounts, nothing about customers).

```yaml
internal_accounts:
  - type: fbo
    currency: USD
    name: bank:assets:fbo:usd
    sponsor_bank: Test Bank
    bank_account_number: "900002"
    account_holder_name: BNPL Debit FBO
    ledger: bank                        # a ledger of its own
  - type: settlement
    currency: USD
    name: assets:settlement:usd         # no ledger: core
```

- `ledger` names the program's ledger the account lives on. It defaults to `core`, the program's own books. Any other name (lowercase `a-z`, `0-9`, `_`, `-`, up to 32 characters) is a separate ledger of the same program, allocated with the first account that names it, with its own control account. TigerBeetle refuses a transfer between two ledgers, so nothing posted to one can touch the other.
- Account names are unique within the program, not within a ledger, so an account that exists on both ledgers needs two names. `bnpl-debit` prefixes the bank's with `bank:`.
- Customer claims are always on the core ledger, whatever FBO they are claims on. A claim's FBO can be on another ledger.
- Quill does not relate accounts of different ledgers. What the two ledgers have in common is for reconciliation to check.
- `ledger` is fixed once the account exists. Repeating a file that moves an account to another ledger is a clash like any other changed fact.

The transfers API takes a `ledger` (default `core`); see the [API reference](api-reference.md#create-transfers).

### Paired ledgers

Money that is held for someone moves with the cash behind it: a loan draw moves a claim and, with it, Funding and FBO. Booking only one of the two is silent, because TigerBeetle balances each transfer and not the pairing. On a **paired ledger** you declare the pairing once, on the account, and Quill books the cash leg of every transfer.

```yaml
paired_ledgers: [core]

internal_accounts:
  - type: liability
    name: liabilities:settlement:usd
    offset: self                          # it is cash
  - type: liability
    name: liabilities:network-activity:usd
    offset: liabilities:settlement:usd    # its cash is Settlement
  - type: equity
    name: equity:opening-balance:usd
    offset: none                          # no cash moves with it
```

| `offset` | Meaning |
|---|---|
| an account name | That account is this one's cash. Moving this account moves that one the same way: a debit here is a debit there. The target must be an `fbo` or declare `offset: self`, on the same ledger and currency, and be declared before this account |
| `none` | No cash moves with this account: a control, an expense, equity |
| `self` | The account is cash, what the others point at |

An `fbo` is always cash and declares nothing. A customer claim pairs with the FBO it is a claim on, so a loan account, a claim on Funding, pairs with Funding. An account opened over the API takes the same `offset` field.

For a transfer from X to Y on a paired ledger, Quill adds, in the same chain, a transfer from X's cash to Y's cash, for the same amount:

| X, Y | Added |
|---|---|
| both held, with different cash | debit X's cash, credit Y's cash |
| both held, with the same cash | nothing |
| either `none`, or both cash | nothing |
| one held, one cash | refused (400): the cash leg would be booked twice, so send only the movement between the held accounts |

The added transfer takes the code and `user_data_*` of the one it follows, and an id derived from its id, so repeating a request repeats both and the ledger answers `exists`. A pending transfer moves nothing and adds nothing; **posting** it adds the leg, for the amount posted. A void adds nothing. If the added leg is refused (Funding cannot cover a draw), the whole chain is, with that reason, and the transfer's `offset` answer shows that the leg was the cause. A balancing transfer between held accounts is refused, and so is a post of a pending transfer made in the same batch, since the leg needs to read it.

A paired ledger requires `offset` on every account but its control: a file that leaves one out fails to load, and so does an `offset` on a ledger that is not in `paired_ledgers`. Accounts are checked as the file is read. Pairing cannot be turned on or off for a ledger that exists.

## Ledgers

Each program has its own TigerBeetle **ledger** for each currency, and one more for each [named ledger](#named-ledgers) it uses. TigerBeetle only allows a transfer between two accounts on the same ledger, so it refuses a transfer between two programs, or between two currencies, by itself.

- **Allocation.** Onboarding allocates a ledger id for each of the program's currencies (the `currencies` list plus those of its accounts), from a Postgres sequence. The id is stored in `program_ledgers` and never changes. You do not configure ledger ids. Nothing else allocates one: a request for a currency the program has no ledger for fails with a 400, and a program that does not exist cannot get one. To add a currency to a program, add it to the file and restart; the new ledger is allocated and the rest is left alone.
- **Cache.** The server keeps the ledger of each program and currency in memory, so opening an account or reading a balance does not look it up in Postgres. It loads every ledger from the database at startup. On a miss it reads the database again and loads all of them, not just the one asked for, so a program onboarded since startup (by another instance, or by a later run) is found without restarting this process. A miss never writes: if the database has no such ledger the request fails. Several instances agree because the id is stored in the database, and ids never change, so the cache is never invalidated.
- **Use.** Every account is created in TigerBeetle on its program's ledger for its currency, and a balance read learns an account's program and currency from its ledger. A balance request for an account on another program's ledger returns 404.
- **Control accounts.** A freeze is a transfer between the frozen account and a zero-amount **control account**, which has to be on the same ledger. So each ledger gets its own control account, opened with the ledger itself during onboarding, before any account on it. Control accounts belong to the program but the API never shows them: not in listings, not by id, not their balance.

## Moving an existing database

Quill has no releases yet, so the migration that introduces programs (`0004_programs.sql`) does not convert old accounts. They belong to no program and sit on the old per-currency ledgers, so it refuses to run on a database that holds any. Reset the database and the TigerBeetle data (`docker compose down -v`, then `make up`) and onboard from YAML. A database that had the earlier, separate versions of this migration applied needs the same reset.
