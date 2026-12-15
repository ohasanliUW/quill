//! All Transfers, Pending Holds, System Transfers, Find a Transfer, and one
//! transfer in detail.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Path, Query, State};
use chrono::NaiveDate;
use maud::{Markup, html};
use quill_sdk::{AccountId, Currency, TransferId, UserData128};
use quill_server::{
    ledger::{
        CODE_CLOSE, CODE_FREEZE, CODE_SWEEP, LedgerQueryFilter, LedgerTransfer,
        LedgerTransferState, TransferFlags,
    },
    programs::Program,
    transfers::model::active_pending,
};
use serde::Deserialize;

use super::{load_program, parse, text};
use crate::{
    Admin,
    error::AdminError,
    hx::Hx,
    queries::{self, Ledger},
    ui::{
        Nav, Page, Reply,
        components::{
            Choice, Stat, Tone, date_input, empty_state, filter_form, id_link, more_rows, notice,
            page_header, pill, select, stat_grid, text_input,
        },
        fmt,
    },
};

const PAGE: u32 = 50;
/// The pending-holds scan reads at most this many pages of 200.
const SCAN_PAGES: usize = 5;
const SCAN_PAGE: u32 = 200;
const COLUMNS: usize = 8;

#[derive(Debug, Default, Deserialize)]
pub struct Params {
    ledger: Option<String>,
    currency: Option<String>,
    code: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
    from: Option<String>,
    to: Option<String>,
    kind: Option<String>,
    id: Option<String>,
    /// Where the next page starts: a ledger timestamp.
    before: Option<String>,
}

type Ledgers = Vec<Ledger>;

/// The ledger asked for: `core` unless another name is given, in the currency
/// asked for, else the first the name has. `None` if the program has no ledger.
fn pick_ledger(
    ledgers: &Ledgers,
    name: &Option<String>,
    currency: &Option<String>,
) -> Result<Option<Ledger>, AdminError> {
    let Some(first) = ledgers.first() else {
        return Ok(None);
    };
    let name = text(name).unwrap_or(&first.name);
    let currency = parse::<Currency>("currency", currency)?;
    let mut named = ledgers.iter().filter(|l| l.name == name);
    let found = match currency {
        Some(c) => named.find(|l| l.currency == c),
        None => named.next(),
    };
    found.cloned().map(Some).ok_or_else(|| {
        AdminError::bad_request(match currency {
            Some(c) => format!("This program has no {name} ledger in {c}."),
            None => format!("This program has no {name} ledger."),
        })
    })
}

/// Selects for the ledger (when the program has more than one) and its currency.
fn ledger_selects(ledgers: &Ledgers, current: &Ledger) -> Markup {
    let mut names: Vec<&str> = ledgers.iter().map(|l| l.name.as_str()).collect();
    names.dedup();
    let names: Vec<Choice<'_>> = names
        .into_iter()
        .map(|n| Choice { value: n, label: n })
        .collect();
    let currencies: Vec<Choice<'_>> = ledgers
        .iter()
        .filter(|l| l.name == current.name)
        .map(|l| Choice {
            value: l.currency.code(),
            label: l.currency.code(),
        })
        .collect();
    html! {
        @if names.len() > 1 { (select("ledger", "Ledger", None, &names, &current.name)) }
        (select("currency", "Currency", None, &currencies, current.currency.code()))
    }
}

fn no_ledgers(title: &str, nav: Nav) -> Reply {
    Reply::Page(Page::new(
        title,
        nav,
        html! {
            (page_header(title, ""))
            (empty_state("No ledgers", "This program has no currency yet. Declare one in its program file."))
        },
    ))
}

/// A day's first nanosecond as a ledger timestamp.
fn day_start(day: &Option<String>, field: &str) -> Result<Option<u64>, AdminError> {
    text(day)
        .map(|d| {
            NaiveDate::parse_from_str(d, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .and_then(|t| t.and_utc().timestamp_nanos_opt())
                .and_then(|n| u64::try_from(n).ok())
                .ok_or_else(|| {
                    AdminError::bad_request(format!("{d:?} is not a valid {field} date."))
                })
        })
        .transpose()
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Up to `limit` transfers, newest first, with no filter; callers narrow it.
fn newest(limit: u32) -> LedgerQueryFilter {
    LedgerQueryFilter {
        user_data_128: 0,
        user_data_64: 0,
        user_data_32: 0,
        ledger: 0,
        code: 0,
        timestamp_min: 0,
        timestamp_max: 0,
        limit,
        reversed: true,
    }
}

// -------------------------------------------------------------------- all ----

pub async fn all(
    State(admin): State<Admin>,
    hx: Hx,
    Path(name): Path<String>,
    Query(params): Query<Params>,
) -> Result<Reply, AdminError> {
    let program = load_program(&admin, &name).await?;
    let ledgers = queries::ledgers(&admin.app.db, &program.id).await?;
    let Some(ledger) = pick_ledger(&ledgers, &params.ledger, &params.currency)? else {
        return Ok(no_ledgers("All Transfers", Nav::Transfers));
    };
    let currency = ledger.currency;
    let reference =
        parse::<UserData128>("reference", &params.reference)?.map_or(0, UserData128::get);
    let from = day_start(&params.from, "from")?.unwrap_or(0);
    // The end of the last day asked for.
    let until = day_start(&params.to, "to")?.map_or(0, |d| d + 86_400_000_000_000 - 1);
    let cursor = parse::<u64>("cursor", &params.before)?;
    let filter = LedgerQueryFilter {
        user_data_128: reference,
        code: parse::<u16>("code", &params.code)?.unwrap_or(0),
        timestamp_min: from,
        timestamp_max: cursor.unwrap_or(until),
        ..newest(PAGE)
    };
    let page = admin
        .app
        .transfers
        .query_on(&program, currency, &ledger.name, filter)
        .await?;

    let base = Nav::Transfers.href(program.id.as_str());
    let next_url = page.next.map(|next| {
        let cursor = next.to_string();
        let query = fmt::query_string(&[
            ("ledger", &ledger.name),
            ("currency", currency.code()),
            ("code", params.code.as_deref().unwrap_or("")),
            ("ref", params.reference.as_deref().unwrap_or("")),
            ("from", params.from.as_deref().unwrap_or("")),
            ("to", params.to.as_deref().unwrap_or("")),
            ("before", &cursor),
        ]);
        format!("{base}?{query}")
    });
    let rows = html! {
        (rows(program.id.as_str(), currency, &page.transfers))
        @if let Some(url) = &next_url { (more_rows(url, COLUMNS)) }
    };
    if hx.request && params.before.is_some() {
        return Ok(Reply::Fragment(rows));
    }
    let results = html! {
        @if page.transfers.is_empty() && next_url.is_none() {
            (empty_state("No transfers match", "Change the filters, or reset them."))
        } @else {
            div.table-wrap { table { (head()) tbody { (rows) } } }
        }
    };
    if hx.wants_results() {
        return Ok(Reply::Fragment(results));
    }
    let body = html! {
        (page_header("All Transfers", "Every transfer on the program's ledger, newest first."))
        (filter_form(&base, html! {
            (ledger_selects(&ledgers, &ledger))
            (text_input("code", "Code", "e.g. 100", params.code.as_deref().unwrap_or("")))
            (text_input("ref", "Reference (user_data_128)", "UUID", params.reference.as_deref().unwrap_or("")))
            (date_input("from", "From", params.from.as_deref().unwrap_or("")))
            (date_input("to", "To", params.to.as_deref().unwrap_or("")))
        }))
        div #results.results { (results) }
    };
    Ok(Reply::Page(Page::new(
        "All Transfers",
        Nav::Transfers,
        body,
    )))
}

// ---------------------------------------------------------------- pending ----

pub async fn pending(
    State(admin): State<Admin>,
    hx: Hx,
    Path(name): Path<String>,
    Query(params): Query<Params>,
) -> Result<Reply, AdminError> {
    let program = load_program(&admin, &name).await?;
    let ledgers = queries::ledgers(&admin.app.db, &program.id).await?;
    let Some(ledger) = pick_ledger(&ledgers, &params.ledger, &params.currency)? else {
        return Ok(no_ledgers("Pending Holds", Nav::Pending));
    };
    let currency = ledger.currency;

    // A pending transfer is open until a later post or void names it. Both
    // appear in a window of the newest transfers, so reading the window is
    // enough to tell which holds are still open in it.
    let mut scanned = Vec::new();
    let mut before = 0;
    let mut complete = false;
    for _ in 0..SCAN_PAGES {
        let page = admin
            .app
            .transfers
            .query_on(
                &program,
                currency,
                &ledger.name,
                LedgerQueryFilter {
                    timestamp_max: before,
                    ..newest(SCAN_PAGE)
                },
            )
            .await?;
        scanned.extend(page.transfers);
        match page.next {
            Some(next) => before = next,
            None => {
                complete = true;
                break;
            }
        }
    }
    let now = now_nanos();
    let open = active_pending(&scanned, now);

    let base = Nav::Pending.href(program.id.as_str());
    let results = html! {
        @if open.is_empty() {
            (empty_state("No open holds", "Every pending transfer in the window has been posted, voided or has expired."))
        } @else {
            div.table-wrap { table {
                thead { tr {
                    th { "Created" } th { "Transfer" } th { "Debit account" } th { "Credit account" }
                    th.num { "Amount" } th { "Expires" } th { "Reference" }
                } }
                tbody {
                    @for s in &open {
                        @let t = &s.transfer;
                        tr {
                            td.muted { (fmt::ledger_time(s.timestamp)) }
                            td { (id_link(&t.id.to_string(), Some(&format!("/p/{name}/transfers/{}", t.id)))) }
                            td { (account_link(&name, t.debit_account_id)) }
                            td { (account_link(&name, t.credit_account_id)) }
                            td.num { strong { (fmt::amount_unsigned(currency, t.amount)) } }
                            td { (expiry(s, now)) }
                            td { (reference(t)) }
                        }
                    }
                }
            } }
        }
    };
    if hx.wants_results() {
        return Ok(Reply::Fragment(results));
    }
    let body = html! {
        (page_header("Pending Holds", "Pending transfers that are still open: funds are reserved but not yet moved."))
        (filter_form(&base, html! { (ledger_selects(&ledgers, &ledger)) }))
        (notice(
            if complete { Tone::Neutral } else { Tone::Warn },
            &if complete {
                format!("Looked through all {} transfers of this ledger.", scanned.len())
            } else {
                format!(
                    "Looked through the latest {} transfers only. An older hold that is still open is not listed here.",
                    scanned.len()
                )
            },
        ))
        div #results.results { (results) }
    };
    Ok(Reply::Page(Page::new("Pending Holds", Nav::Pending, body)))
}

fn expiry(s: &LedgerTransferState, now: u64) -> Markup {
    let t = &s.transfer;
    html! {
        @if t.timeout == 0 {
            span.muted { "Never" }
        } @else {
            @let at = s.timestamp.saturating_add(u64::from(t.timeout) * 1_000_000_000);
            (fmt::ledger_time(at))
            @if at.saturating_sub(now) < 3_600_000_000_000 { " " (pill(Tone::Warn, "within the hour")) }
        }
    }
}

// ----------------------------------------------------------------- system ----

pub async fn system(
    State(admin): State<Admin>,
    hx: Hx,
    Path(name): Path<String>,
    Query(params): Query<Params>,
) -> Result<Reply, AdminError> {
    let program = load_program(&admin, &name).await?;
    let ledgers = queries::ledgers(&admin.app.db, &program.id).await?;
    let Some(picked) = pick_ledger(&ledgers, &params.ledger, &params.currency)? else {
        return Ok(no_ledgers("System Transfers", Nav::System));
    };
    let (currency, ledger) = (picked.currency, picked.id);
    let (kind, code) = match text(&params.kind) {
        None | Some("freeze") => ("freeze", CODE_FREEZE),
        Some("sweep") => ("sweep", CODE_SWEEP),
        Some("close") => ("close", CODE_CLOSE),
        Some(other) => {
            return Err(AdminError::bad_request(format!(
                "{other:?} is not a kind of system transfer."
            )));
        }
    };
    let cursor = parse::<u64>("cursor", &params.before)?.unwrap_or(0);
    let found = admin
        .app
        .ledger
        .query_transfers(&LedgerQueryFilter {
            ledger,
            code,
            timestamp_max: cursor,
            ..newest(PAGE)
        })
        .await?;
    let next = found
        .last()
        .filter(|_| found.len() >= PAGE as usize)
        .and_then(|l| l.timestamp.checked_sub(1))
        .filter(|t| *t > 0);

    let base = Nav::System.href(program.id.as_str());
    let next_url = next.map(|next| {
        let cursor = next.to_string();
        let query = fmt::query_string(&[
            ("ledger", &picked.name),
            ("currency", currency.code()),
            ("kind", kind),
            ("before", &cursor),
        ]);
        format!("{base}?{query}")
    });
    let rows = html! {
        (rows(program.id.as_str(), currency, &found))
        @if let Some(url) = &next_url { (more_rows(url, COLUMNS)) }
    };
    if hx.request && params.before.is_some() {
        return Ok(Reply::Fragment(rows));
    }
    let results = html! {
        @if found.is_empty() {
            (empty_state("None yet", "The server has made no transfer of this kind on this ledger."))
        } @else {
            div.table-wrap { table { (head()) tbody { (rows) } } }
        }
    };
    if hx.wants_results() {
        return Ok(Reply::Fragment(results));
    }
    let kinds = [
        Choice {
            value: "freeze",
            label: "Freezes",
        },
        Choice {
            value: "sweep",
            label: "Sweeps on close",
        },
        Choice {
            value: "close",
            label: "Closures",
        },
    ];
    let body = html! {
        (page_header(
            "System Transfers",
            "Transfers the server makes by itself to freeze and close accounts. The public API does not show them."))
        (filter_form(&base, html! {
            (ledger_selects(&ledgers, &picked))
            (select("kind", "Kind", None, &kinds, kind))
        }))
        div #results.results { (results) }
    };
    Ok(Reply::Page(Page::new(
        "System Transfers",
        Nav::System,
        body,
    )))
}

// ------------------------------------------------------------------- find ----

pub async fn find(
    State(admin): State<Admin>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
) -> Result<Reply, AdminError> {
    let program = load_program(&admin, &name).await?;
    let asked = text(&params.id).unwrap_or("");
    let form = html! {
        form.filters method="get" action=(Nav::Find.href(&name)) {
            (text_input("id", "Transfer id", "e.g. 019b3c52-…", asked))
            button.primary type="submit" { "Find" }
        }
    };
    let (status, result) = lookup(&admin, &program, asked).await?;
    let body = html! {
        (page_header("Find a Transfer", "Look a transfer up by its id."))
        (form)
        div.results { (result) }
    };
    Ok(Reply::Page(
        Page::new("Find a Transfer", Nav::Find, body).with_status(status),
    ))
}

/// The result of looking `asked` up, and the status to answer with. A
/// transfer that is not there is an answer; any other error is not.
async fn lookup(
    admin: &Admin,
    program: &Program,
    asked: &str,
) -> Result<(axum::http::StatusCode, Markup), AdminError> {
    if asked.is_empty() {
        return Ok((
            axum::http::StatusCode::OK,
            html! {
                (empty_state("Look up a transfer", "Paste a transfer id to see its state in the ledger."))
            },
        ));
    }
    let Ok(id) = asked.parse::<TransferId>() else {
        return Ok((
            axum::http::StatusCode::BAD_REQUEST,
            notice(
                Tone::Bad,
                &format!(
                    "{asked:?} is not a transfer id. Ids look like 019b3c52-aaaa-bbbb-cccc-0123456789ab."
                ),
            ),
        ));
    };
    match show(admin, program, id).await {
        Ok(card) => Ok((axum::http::StatusCode::OK, card)),
        Err(AdminError::NotFound(why)) => {
            Ok((axum::http::StatusCode::NOT_FOUND, notice(Tone::Warn, &why)))
        }
        Err(e) => Err(e),
    }
}

// ----------------------------------------------------------------- detail ----

pub async fn detail(
    State(admin): State<Admin>,
    Path((name, id)): Path<(String, String)>,
) -> Result<Reply, AdminError> {
    let program = load_program(&admin, &name).await?;
    let id: TransferId = id
        .parse()
        .map_err(|_| AdminError::not_found(format!("{id:?} is not a transfer id.")))?;
    let card = show(&admin, &program, id).await?;
    let body = html! {
        (page_header(&format!("Transfer {}", fmt::short_id(&id.to_string())), "A transfer as the ledger holds it."))
        (card)
    };
    Ok(Reply::Page(Page::new("Transfer", Nav::Find, body)))
}

/// What became of a pending transfer.
enum Resolution {
    Open,
    Posted(TransferId),
    Voided(TransferId),
    Expired,
    /// Nothing ties a later post or void to it that can be searched for.
    Unknown,
}

async fn resolution(
    admin: &Admin,
    program: &Program,
    ledger: &Ledger,
    state: &LedgerTransferState,
) -> Result<Resolution, AdminError> {
    let t = &state.transfer;
    if t.user_data_128 != 0 {
        let page = admin
            .app
            .transfers
            .query_on(
                program,
                ledger.currency,
                &ledger.name,
                LedgerQueryFilter {
                    user_data_128: t.user_data_128,
                    timestamp_min: state.timestamp,
                    reversed: false,
                    ..newest(SCAN_PAGE)
                },
            )
            .await?;
        let settled = page
            .transfers
            .iter()
            .map(|later| &later.transfer)
            .filter(|later| later.pending_id == Some(t.id))
            .find_map(settled_by);
        if let Some(settled) = settled {
            return Ok(settled);
        }
    }
    let expires = state
        .timestamp
        .saturating_add(u64::from(t.timeout) * 1_000_000_000);
    if t.timeout != 0 && expires <= now_nanos() {
        return Ok(Resolution::Expired);
    }
    Ok(if t.user_data_128 == 0 {
        Resolution::Unknown
    } else {
        Resolution::Open
    })
}

/// What `later` did to the pending transfer it names, if it posted or voided it.
fn settled_by(later: &LedgerTransfer) -> Option<Resolution> {
    if later.flags.contains(TransferFlags::POST_PENDING_TRANSFER) {
        Some(Resolution::Posted(later.id))
    } else if later.flags.contains(TransferFlags::VOID_PENDING_TRANSFER) {
        Some(Resolution::Voided(later.id))
    } else {
        None
    }
}

/// One transfer, in full, including the ones the server makes itself. Not
/// found if it is on another program's ledger.
async fn show(admin: &Admin, program: &Program, id: TransferId) -> Result<Markup, AdminError> {
    let ledgers = queries::ledgers(&admin.app.db, &program.id).await?;
    let not_found = || AdminError::not_found(format!("There is no transfer {id}."));
    let state = admin
        .app
        .ledger
        .lookup_transfer(id)
        .await?
        .ok_or_else(not_found)?;
    let t = &state.transfer;
    let ledger = ledgers
        .iter()
        .find(|l| l.id == t.ledger)
        .ok_or_else(not_found)?;
    let currency = ledger.currency;
    let name = program.id.as_str();
    let (kind, tone) = kind_of(t);
    let resolved = if t.flags.contains(TransferFlags::PENDING) {
        Some(resolution(admin, program, ledger, &state).await?)
    } else {
        None
    };
    let stats = [
        Stat {
            label: "Amount",
            value: format!(
                "{} {}",
                fmt::amount_unsigned(currency, t.amount),
                currency.code()
            ),
            hint: "",
            tone: Tone::Neutral,
        },
        Stat {
            label: "Recorded",
            value: fmt::ledger_time(state.timestamp),
            hint: "Assigned by the ledger",
            tone: Tone::Neutral,
        },
    ];
    Ok(html! {
        div.chips {
            (pill(tone, kind))
            @if t.flags.contains(TransferFlags::LINKED) { (pill(Tone::Neutral, "linked")) }
            @if let Some(r) = &resolved {
                @match r {
                    Resolution::Open => (pill(Tone::Warn, "Open")),
                    Resolution::Posted(_) => (pill(Tone::Good, "Posted")),
                    Resolution::Voided(_) => (pill(Tone::Neutral, "Voided")),
                    Resolution::Expired => (pill(Tone::Neutral, "Expired")),
                    Resolution::Unknown => (pill(Tone::Neutral, "Resolution unknown")),
                }
            }
        }
        (stat_grid(&stats))
        section.card {
            h2 { "Details" }
            dl {
                dt { "Transfer id" } dd.mono { (t.id) }
                dt { "Debit account" } dd { (account_link(name, t.debit_account_id)) }
                dt { "Credit account" } dd { (account_link(name, t.credit_account_id)) }
                @if let Some(p) = t.pending_id {
                    dt { "Acts on pending transfer" }
                    dd { a.mono href={"/p/" (name) "/transfers/" (p)} { (p) } }
                }
                @match &resolved {
                    Some(Resolution::Posted(by)) => { dt { "Posted by" } dd { a.mono href={"/p/" (name) "/transfers/" (by)} { (by) } } },
                    Some(Resolution::Voided(by)) => { dt { "Voided by" } dd { a.mono href={"/p/" (name) "/transfers/" (by)} { (by) } } },
                    Some(Resolution::Unknown) => {
                        dt { "Resolution" }
                        dd.muted { "Without a user_data_128 reference there is no way to search for the post or void." }
                    },
                    _ => {},
                }
                @if t.timeout != 0 {
                    dt { "Expires" }
                    dd { (fmt::ledger_time(state.timestamp.saturating_add(u64::from(t.timeout) * 1_000_000_000))) " (after " (t.timeout) " s)" }
                }
                dt { "Ledger" } dd { (ledger.name) " · " (t.ledger) " · " (currency.code()) }
                dt { "Code" } dd { (code_label(t.code)) }
                dt { "Flags" } dd { (flag_names(t.flags)) }
                dt { "user_data_128" } dd.mono { (UserData128::new(t.user_data_128)) }
                dt { "user_data_64" } dd.mono { (t.user_data_64) }
                dt { "user_data_32" } dd.mono { (t.user_data_32) }
            }
        }
    })
}

// ----------------------------------------------------------------- shared ----

fn account_link(program: &str, id: AccountId) -> Markup {
    // Zero is what a post or void leaves unset.
    if id.get() == 0 {
        return html! { span.muted { "from the pending transfer" } };
    }
    id_link(
        &id.to_string(),
        Some(&format!("/p/{program}/accounts/{id}")),
    )
}

fn reference(t: &LedgerTransfer) -> Markup {
    html! {
        @if t.user_data_128 == 0 { span.muted { "—" } }
        @else { (id_link(&UserData128::new(t.user_data_128).to_string(), None)) }
    }
}

/// What kind of movement this is, from its flags.
pub fn kind_of(t: &LedgerTransfer) -> (&'static str, Tone) {
    let f = t.flags;
    if f.contains(TransferFlags::POST_PENDING_TRANSFER) {
        ("Post", Tone::Good)
    } else if f.contains(TransferFlags::VOID_PENDING_TRANSFER) {
        ("Void", Tone::Neutral)
    } else if f.intersects(TransferFlags::CLOSING_DEBIT.union(TransferFlags::CLOSING_CREDIT)) {
        ("Closing hold", Tone::Info)
    } else if f.contains(TransferFlags::PENDING) {
        ("Pending hold", Tone::Warn)
    } else {
        ("Transfer", Tone::Neutral)
    }
}

pub fn code_label(code: u16) -> String {
    match code {
        CODE_FREEZE => format!("{code} · freeze"),
        CODE_SWEEP => format!("{code} · sweep on close"),
        CODE_CLOSE => format!("{code} · close"),
        _ => code.to_string(),
    }
}

fn flag_names(flags: TransferFlags) -> String {
    let names = [
        (TransferFlags::LINKED, "linked"),
        (TransferFlags::PENDING, "pending"),
        (
            TransferFlags::POST_PENDING_TRANSFER,
            "post_pending_transfer",
        ),
        (
            TransferFlags::VOID_PENDING_TRANSFER,
            "void_pending_transfer",
        ),
        (TransferFlags::BALANCING_DEBIT, "balancing_debit"),
        (TransferFlags::BALANCING_CREDIT, "balancing_credit"),
        (TransferFlags::CLOSING_DEBIT, "closing_debit"),
        (TransferFlags::CLOSING_CREDIT, "closing_credit"),
        (TransferFlags::IMPORTED, "imported"),
    ];
    let set: Vec<&str> = names
        .iter()
        .filter(|(f, _)| flags.contains(*f))
        .map(|(_, n)| *n)
        .collect();
    if set.is_empty() {
        "none".into()
    } else {
        set.join(", ")
    }
}

/// The header of a table of [`rows`].
pub fn head() -> Markup {
    html! {
        thead { tr {
            th { "Recorded" } th { "Transfer" } th { "Kind" } th { "Debit account" }
            th { "Credit account" } th.num { "Amount" } th { "Code" } th { "Reference" }
        } }
    }
}

/// Transfers as table rows, under [`head`].
pub fn rows(program: &str, currency: Currency, transfers: &[LedgerTransferState]) -> Markup {
    html! {
        @for s in transfers {
            @let t = &s.transfer;
            @let (kind, tone) = kind_of(t);
            tr {
                td.muted { (fmt::ledger_time(s.timestamp)) }
                td { (id_link(&t.id.to_string(), Some(&format!("/p/{program}/transfers/{}", t.id)))) }
                td { (pill(tone, kind)) }
                td { (account_link(program, t.debit_account_id)) }
                td { (account_link(program, t.credit_account_id)) }
                td.num { strong { (fmt::amount_unsigned(currency, t.amount)) } }
                td { (code_label(t.code)) }
                td { (reference(t)) }
            }
        }
    }
}
