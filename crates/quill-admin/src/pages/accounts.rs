//! Account Balances, Internal Accounts, User Claims, Freezes & Closures, and
//! one account in detail.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use chrono::DateTime;
use maud::{Markup, html};
use quill_sdk::{
    AccountDetails, AccountId, AccountStatus, AccountType, Currency, CustomerDetails,
    DEFAULT_LEDGER, InternalDetails,
};
use quill_server::{
    accounts::{AccountFilter, AccountRecord},
    ledger::{LedgerAccountFilter, LedgerAccountState},
};
use serde::Deserialize;

use super::{load_program, parse, parse_slug, text, transfers};
use crate::{
    Admin,
    error::AdminError,
    hx::Hx,
    positions::{self, Position},
    queries::{self, ChangeCursor, ChangeRow},
    ui::{
        Nav, Page, Reply,
        components::{
            Choice, Stat, Tone, empty_state, filter_form, id_link, more_rows, notice, page_header,
            pill, select, stat_grid, status_pill, status_slug, text_input, type_label, type_slug,
        },
        fmt,
    },
};

/// Rows per page; the next page loads as the last row scrolls into view.
const PAGE: u32 = 50;

#[derive(Debug, Default, Deserialize)]
pub struct Params {
    #[serde(rename = "type")]
    account_type: Option<String>,
    currency: Option<String>,
    status: Option<String>,
    external_ref: Option<String>,
    account_number: Option<String>,
    after: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Balances,
    Internal,
    Claims,
}

impl View {
    fn nav(self) -> Nav {
        match self {
            Self::Balances => Nav::Balances,
            Self::Internal => Nav::Internal,
            Self::Claims => Nav::Claims,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Balances => "Account Balances",
            Self::Internal => "Internal Accounts",
            Self::Claims => "User Claims",
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Self::Balances => "Every account with its balance as the ledger holds it right now.",
            Self::Internal => {
                "The fintech's own books: FBO deposits, reserves, revenue, expense, suspense and settlement."
            }
            Self::Claims => "Each customer's claim on a share of an FBO deposit.",
        }
    }

    fn columns(self) -> usize {
        match self {
            Self::Balances | Self::Internal => 8,
            Self::Claims => 7,
        }
    }
}

pub async fn balances(
    state: State<Admin>,
    hx: Hx,
    program: Path<String>,
    params: Query<Params>,
) -> Result<Reply, AdminError> {
    list(View::Balances, state, hx, program, params).await
}

pub async fn internal(
    state: State<Admin>,
    hx: Hx,
    program: Path<String>,
    params: Query<Params>,
) -> Result<Reply, AdminError> {
    list(View::Internal, state, hx, program, params).await
}

pub async fn claims(
    state: State<Admin>,
    hx: Hx,
    program: Path<String>,
    params: Query<Params>,
) -> Result<Reply, AdminError> {
    list(View::Claims, state, hx, program, params).await
}

fn filter_of(view: View, params: &Params) -> Result<AccountFilter, AdminError> {
    let account_type = parse_slug::<AccountType>("type", &params.account_type)?;
    Ok(AccountFilter {
        external_ref: text(&params.external_ref).map(str::to_owned),
        account_number: text(&params.account_number).map(str::to_owned),
        account_type: match view {
            View::Claims => Some(AccountType::CustomerClaim),
            _ => account_type,
        },
        currency: parse::<Currency>("currency", &params.currency)?,
        status: parse_slug::<AccountStatus>("status", &params.status)?,
        custodial_account_id: None,
        internal_only: view == View::Internal,
        after: parse::<AccountId>("cursor", &params.after)?,
    })
}

async fn list(
    view: View,
    State(admin): State<Admin>,
    hx: Hx,
    Path(name): Path<String>,
    Query(params): Query<Params>,
) -> Result<Reply, AdminError> {
    let program = load_program(&admin, &name).await?;
    let filter = filter_of(view, &params)?;
    let (records, next) = admin
        .app
        .accounts
        .list(&program, &filter, Some(PAGE))
        .await?;
    let ids: Vec<AccountId> = records.iter().map(|r| r.account.id).collect();
    let states = positions::lookup(admin.app.ledger.as_ref(), &ids).await;
    let ledger_names: HashMap<u32, String> = queries::ledgers(&admin.app.db, &program.id)
        .await?
        .into_iter()
        .map(|l| (l.id, l.name))
        .collect();

    let base = view.nav().href(program.id.as_str());
    let next_url = next.map(|after| {
        let cursor = after.to_string();
        let query = fmt::query_string(&[
            ("type", params.account_type.as_deref().unwrap_or("")),
            ("currency", params.currency.as_deref().unwrap_or("")),
            ("status", params.status.as_deref().unwrap_or("")),
            ("external_ref", params.external_ref.as_deref().unwrap_or("")),
            (
                "account_number",
                params.account_number.as_deref().unwrap_or(""),
            ),
            ("after", &cursor),
        ]);
        format!("{base}?{query}")
    });
    let rows = rows(
        view,
        program.id.as_str(),
        &records,
        states.as_ref(),
        &ledger_names,
        next_url.as_deref(),
    );

    // The sentinel row asked for more.
    if hx.request && params.after.is_some() {
        return Ok(Reply::Fragment(rows));
    }
    let results = html! {
        @if states.is_none() {
            (notice(Tone::Warn, "The ledger could not be reached, so balances are not shown."))
        }
        @if records.is_empty() {
            (empty_state("No accounts match", "Change the filters, or reset them."))
        } @else {
            div.table-wrap {
                table {
                    (head(view))
                    tbody { (rows) }
                }
            }
        }
    };
    if hx.wants_results() {
        return Ok(Reply::Fragment(results));
    }
    let body = html! {
        (page_header(view.title(), view.subtitle()))
        (filters(view, &base, &params))
        div #results.results { (results) }
    };
    Ok(Reply::Page(Page::new(view.title(), view.nav(), body)))
}

fn filters(view: View, action: &str, params: &Params) -> Markup {
    let value = |v: &Option<String>| v.clone().unwrap_or_default();
    let currencies: Vec<Choice<'_>> = Currency::ALL
        .iter()
        .map(|c| Choice {
            value: c.code(),
            label: c.code(),
        })
        .collect();
    let statuses = [
        AccountStatus::Pending,
        AccountStatus::Active,
        AccountStatus::Frozen,
        AccountStatus::Closed,
    ]
    .map(|s| Choice {
        value: status_slug(s),
        label: match s {
            AccountStatus::Pending => "Pending",
            AccountStatus::Active => "Active",
            AccountStatus::Frozen => "Frozen",
            AccountStatus::Closed => "Closed",
        },
    });
    let types: Vec<Choice<'_>> = AccountType::ALL
        .into_iter()
        .filter(|t| *t != AccountType::Control)
        .filter(|t| view != View::Internal || t.is_internal())
        .map(|t| Choice {
            value: type_slug(t),
            label: type_label(t),
        })
        .collect();
    filter_form(
        action,
        html! {
            @if view == View::Claims {
                (text_input("external_ref", "External ref", "The fintech's customer id", &value(&params.external_ref)))
                (text_input("account_number", "Account number", "Exact number", &value(&params.account_number)))
            } @else {
                (select("type", "Type", Some("All types"), &types, &value(&params.account_type)))
            }
            (select("currency", "Currency", Some("All currencies"), &currencies, &value(&params.currency)))
            (select("status", "Status", Some("Any status"), &statuses, &value(&params.status)))
        },
    )
}

fn head(view: View) -> Markup {
    html! {
        thead { tr {
            @match view {
                View::Balances => {
                    th { "Account" } th { "Type" } th { "Status" }
                    th.num { "Debits posted" } th.num { "Credits posted" }
                    th.num { "On hold" } th.num { "Balance" } th.num { "Available" }
                }
                View::Internal => {
                    th { "Account" } th { "Type" } th { "Status" } th { "Held at" }
                    th.num { "Balance" } th.num { "Available" } th { "Created" } th { "" }
                }
                View::Claims => {
                    th { "Account number" } th { "External ref" } th { "FBO deposit" }
                    th { "Status" } th.num { "Balance" } th.num { "Available" } th { "Created" }
                }
            }
        } }
    }
}

type States = HashMap<AccountId, LedgerAccountState>;

fn rows(
    view: View,
    program: &str,
    records: &[AccountRecord],
    states: Option<&States>,
    ledger_names: &HashMap<u32, String>,
    next_url: Option<&str>,
) -> Markup {
    html! {
        @for r in records {
            @let account = &r.account;
            // The ledger's name, shown for anything off the program's own books.
            @let ledger = ledger_names
                .get(&account.tb_ledger)
                .filter(|n| n.as_str() != DEFAULT_LEDGER)
                .map(String::as_str);
            @let position = states
                .and_then(|s| s.get(&account.id))
                .and_then(|s| Position::of(account.account_type, s));
            @let href = format!("/p/{program}/accounts/{}", account.id);
            tr {
                @match (view, &r.details) {
                    (View::Claims, AccountDetails::Customer(c)) => {
                        td { a.strong href=(href) { (c.account_number) }
                            span.sub { (account.currency.code()) " · " (id_link(&account.id.to_string(), None)) } }
                        td { (c.external_ref) }
                        td { (id_link(&c.custodial_account_id.to_string(),
                                Some(&format!("/p/{program}/accounts/{}", c.custodial_account_id)))) }
                        td { (status_pill(account.status)) }
                        (balance_cells(account.currency, position, states.is_some(), account.status))
                        td.muted { (fmt::datetime(&account.created_at)) }
                    }
                    (View::Internal, AccountDetails::Internal(d)) => {
                        td { (account_cell(&href, &d.name, account.currency, ledger, account.id)) }
                        td { (type_label(account.account_type)) }
                        td { (status_pill(account.status)) }
                        td { (held_at(d)) }
                        (balance_cells(account.currency, position, states.is_some(), account.status))
                        td.muted { (fmt::datetime(&account.created_at)) }
                        td {}
                    }
                    (_, details) => {
                        td { (account_cell(&href, &label_of(details).0, account.currency, ledger, account.id)) }
                        td { (type_label(account.account_type)) }
                        td { (status_pill(account.status)) }
                        @if let Some(p) = position {
                            td.num { (fmt::amount_unsigned(account.currency, p.debits_posted)) }
                            td.num { (fmt::amount_unsigned(account.currency, p.credits_posted)) }
                            td.num { (fmt::amount(account.currency, p.balance - p.available)) }
                        } @else {
                            td.num.muted { "—" } td.num.muted { "—" } td.num.muted { "—" }
                        }
                        (balance_cells(account.currency, position, states.is_some(), account.status))
                    }
                }
            }
        }
        @if let Some(url) = next_url { (more_rows(url, view.columns())) }
    }
}

/// Balance and available, or a dash saying why there are none.
fn balance_cells(
    currency: Currency,
    position: Option<Position>,
    ledger_reached: bool,
    status: AccountStatus,
) -> Markup {
    html! {
        @if let Some(p) = position {
            td.num.neg[p.balance < 0] { strong { (fmt::amount(currency, p.balance)) } }
            td.num.neg[p.available < 0] { (fmt::amount(currency, p.available)) }
        } @else {
            @let why = if !ledger_reached { "The ledger could not be reached" }
                else if status == AccountStatus::Pending { "Not in the ledger yet" }
                else { "The ledger holds nothing for this account" };
            td.num.muted title=(why) { "—" }
            td.num.muted title=(why) { "—" }
        }
    }
}

fn account_cell(
    href: &str,
    name: &str,
    currency: Currency,
    ledger: Option<&str>,
    id: AccountId,
) -> Markup {
    html! {
        a.strong href=(href) { (name) }
        span.sub {
            (currency.code()) " · "
            @if let Some(ledger) = ledger { (ledger) " ledger · " }
            (id_link(&id.to_string(), None))
        }
    }
}

fn held_at(d: &InternalDetails) -> Markup {
    html! {
        @match &d.custodial {
            Some(c) => { (c.sponsor_bank) span.sub { (fmt::masked(&c.bank_account_number)) } },
            None if d.is_program_account => "Bank account",
            None => span.muted { "Our books only" },
        }
    }
}

/// An account's name or number, and a second line to tell it by.
fn label_of(details: &AccountDetails) -> (String, String) {
    match details {
        AccountDetails::Internal(d) => (d.name.clone(), d.description.clone()),
        AccountDetails::Customer(CustomerDetails {
            account_number,
            external_ref,
            ..
        }) => (account_number.clone(), external_ref.clone()),
    }
}

// ---------------------------------------------------------------- changes ----

#[derive(Debug, Default, Deserialize)]
pub struct ChangeParams {
    state: Option<String>,
    to: Option<String>,
    before: Option<String>,
}

fn change_cursor(value: &Option<String>) -> Result<Option<ChangeCursor>, AdminError> {
    let bad = || AdminError::bad_request("That page cursor is not valid.");
    text(value)
        .map(|v| {
            let (micros, id) = v.split_once('-').ok_or_else(bad)?;
            Ok(ChangeCursor {
                requested_at: micros
                    .parse()
                    .ok()
                    .and_then(DateTime::from_timestamp_micros)
                    .ok_or_else(bad)?,
                id: id.parse().map_err(|_| bad())?,
            })
        })
        .transpose()
}

pub async fn changes(
    State(admin): State<Admin>,
    hx: Hx,
    Path(name): Path<String>,
    Query(params): Query<ChangeParams>,
) -> Result<Reply, AdminError> {
    let program = load_program(&admin, &name).await?;
    let unconfirmed_only = text(&params.state) == Some("unconfirmed");
    let to = parse_slug::<AccountStatus>("status", &params.to)?;
    let before = change_cursor(&params.before)?;
    let mut found = queries::status_changes(
        &admin.app.db,
        &program.id,
        unconfirmed_only,
        to,
        before,
        i64::from(PAGE) + 1,
    )
    .await?;
    let more = found.len() > PAGE as usize;
    found.truncate(PAGE as usize);
    let base = Nav::Changes.href(program.id.as_str());
    let next_url = more.then(|| found.last()).flatten().map(|last| {
        let cursor = format!("{}-{}", last.requested_at.timestamp_micros(), last.id);
        let query = fmt::query_string(&[
            ("state", params.state.as_deref().unwrap_or("")),
            ("to", params.to.as_deref().unwrap_or("")),
            ("before", &cursor),
        ]);
        format!("{base}?{query}")
    });
    let rows = change_rows(program.id.as_str(), &found, next_url.as_deref());

    if hx.request && params.before.is_some() {
        return Ok(Reply::Fragment(rows));
    }
    let results = html! {
        @if found.is_empty() {
            (empty_state("No status changes", "Freezes, unfreezes and closures appear here once an account has had one."))
        } @else {
            div.table-wrap { table {
                thead { tr {
                    th { "Requested" } th { "Account" } th { "Change" } th { "Reason" }
                    th { "Ledger" } th { "Swept to" }
                } }
                tbody { (rows) }
            } }
        }
    };
    if hx.wants_results() {
        return Ok(Reply::Fragment(results));
    }
    let statuses = [
        Choice {
            value: "frozen",
            label: "Freezes",
        },
        Choice {
            value: "active",
            label: "Unfreezes",
        },
        Choice {
            value: "closed",
            label: "Closures",
        },
    ];
    let states = [Choice {
        value: "unconfirmed",
        label: "Awaiting the ledger",
    }];
    let body = html! {
        (page_header(
            "Freezes & Closures",
            "Every status change, and whether the ledger has confirmed it. An unconfirmed freeze is not yet enforced."))
        (filter_form(&base, html! {
            (select("to", "Kind", Some("All changes"), &statuses, params.to.as_deref().unwrap_or("")))
            (select("state", "Ledger", Some("Any"), &states, params.state.as_deref().unwrap_or("")))
        }))
        div #results.results { (results) }
    };
    Ok(Reply::Page(Page::new(
        "Freezes & Closures",
        Nav::Changes,
        body,
    )))
}

pub(super) fn change_rows(program: &str, found: &[ChangeRow], next_url: Option<&str>) -> Markup {
    html! {
        @for c in found {
            tr {
                td.muted { (fmt::datetime(&c.requested_at)) }
                td {
                    a.strong href={"/p/" (program) "/accounts/" (c.account())} {
                        (c.label.as_deref().unwrap_or("—"))
                    }
                    span.sub { (type_label(c.account_type)) " · " (c.currency.code()) }
                }
                td { (status_pill(c.from_status)) " → " (status_pill(c.to_status)) }
                td.wrap { (c.reason) }
                td {
                    @match c.tb_synced_at {
                        Some(at) => { (pill(Tone::Good, "Confirmed")) span.sub { (fmt::datetime(&at)) } },
                        None => (pill(Tone::Warn, "Awaiting ledger")),
                    }
                }
                td {
                    @if let Some(to) = c.sweep_to {
                        (id_link(&AccountId::from_uuid(to).to_string(),
                            Some(&format!("/p/{program}/accounts/{}", AccountId::from_uuid(to)))))
                    }
                }
            }
        }
        @if let Some(url) = next_url { (more_rows(url, 6)) }
    }
}

// ----------------------------------------------------------------- detail ----

pub async fn detail(
    State(admin): State<Admin>,
    Path((name, id)): Path<(String, String)>,
) -> Result<Reply, AdminError> {
    let program = load_program(&admin, &name).await?;
    let id: AccountId = id
        .parse()
        .map_err(|_| AdminError::not_found(format!("{id:?} is not an account id.")))?;
    let record = admin.app.accounts.get_record(&program, id).await?;
    let account = &record.account;

    let state = positions::lookup(admin.app.ledger.as_ref(), &[id]).await;
    let ledger_names: HashMap<u32, String> = queries::ledgers(&admin.app.db, &program.id)
        .await?
        .into_iter()
        .map(|l| (l.id, l.name))
        .collect();
    let position = state
        .as_ref()
        .and_then(|s| s.get(&id))
        .and_then(|s| Position::of(account.account_type, s));
    let history = admin.app.accounts.status_changes(&program, id).await?;

    let mut recent = LedgerAccountFilter::all(id, 20);
    recent.reversed = true;
    let recent_transfers = match admin
        .app
        .transfers
        .account_transfers(&program, id, recent)
        .await
    {
        Ok(page) => Some(page.transfers),
        Err(e) => {
            tracing::warn!(error = %e, "recent transfers unavailable");
            None
        }
    };

    let (name_or_number, second) = label_of(&record.details);
    let cur = account.currency;
    let stats = position.map(|p| {
        [
            Stat {
                label: "Balance",
                value: fmt::amount(cur, p.balance),
                hint: "Posted, on the account's normal side",
                tone: if p.balance < 0 {
                    Tone::Bad
                } else {
                    Tone::Neutral
                },
            },
            Stat {
                label: "Available",
                value: fmt::amount(cur, p.available),
                hint: "Balance less holds that will leave",
                tone: Tone::Neutral,
            },
            Stat {
                label: "On hold",
                value: fmt::amount(cur, p.balance - p.available),
                hint: "Pending transfers out",
                tone: if p.balance == p.available {
                    Tone::Neutral
                } else {
                    Tone::Warn
                },
            },
            Stat {
                label: "Posted debits / credits",
                value: format!(
                    "{} / {}",
                    fmt::amount_unsigned(cur, p.debits_posted),
                    fmt::amount_unsigned(cur, p.credits_posted)
                ),
                hint: "",
                tone: Tone::Neutral,
            },
        ]
    });
    let ledger_state = state.as_ref().and_then(|s| s.get(&id));

    let body = html! {
        (page_header(&name_or_number, &format!("{} · {}", type_label(account.account_type), cur.code())))
        div.chips {
            (status_pill(account.status))
            @if ledger_state.is_some_and(LedgerAccountState::is_closed) && account.status != AccountStatus::Closed {
                (pill(Tone::Info, "Closed in the ledger"))
            }
            @if !second.is_empty() { span.muted { (second) } }
        }
        @match (&stats, &state) {
            (Some(stats), _) => (stat_grid(stats)),
            (None, None) => (notice(Tone::Warn, "The ledger could not be reached, so the balance is not shown.")),
            (None, Some(_)) => (notice(Tone::Neutral, "The ledger holds nothing for this account yet.")),
        }
        div.cols {
            section.card {
                h2 { "Details" }
                dl {
                    dt { "Account id" } dd.mono { (account.id) }
                    dt { "Program" } dd { (account.program_id) }
                    dt { "Ledger" } dd {
                        @if let Some(n) = ledger_names.get(&account.tb_ledger) { (n) " · " }
                        (account.tb_ledger) " · code " (account.tb_code)
                    }
                    dt { "Created" } dd { (fmt::datetime(&account.created_at)) }
                    @if let Some(at) = account.activated_at { dt { "Activated" } dd { (fmt::datetime(&at)) } }
                    @if let Some(at) = account.frozen_at { dt { "Frozen" } dd { (fmt::datetime(&at)) } }
                    @if let Some(at) = account.closed_at { dt { "Closed" } dd { (fmt::datetime(&at)) } }
                    @match &record.details {
                        AccountDetails::Customer(c) => {
                            dt { "External ref" } dd { (c.external_ref) }
                            dt { "FBO deposit" } dd {
                                a href={"/p/" (name) "/accounts/" (c.custodial_account_id)} {
                                    (c.custodial_account_id)
                                }
                            }
                        }
                        AccountDetails::Internal(d) => {
                            dt { "Held at" } dd { (held_at(d)) }
                            @if let Some(c) = &d.custodial {
                                dt { "Account holder" } dd { (c.account_holder_name) }
                            }
                        }
                    }
                }
            }
            section.card {
                h2 { "Status history" }
                @if history.is_empty() {
                    p.muted { "No status changes." }
                } @else {
                    ol.timeline {
                        @for h in &history {
                            li {
                                div { (status_pill(h.from_status)) " → " (status_pill(h.to_status)) }
                                p { (h.reason) }
                                span.muted {
                                    (fmt::datetime(&h.requested_at))
                                    @if h.tb_synced_at.is_none() { " · " (pill(Tone::Warn, "Awaiting ledger")) }
                                }
                            }
                        }
                    }
                }
            }
        }
        section.card {
            h2 { "Recent transfers" }
            @match &recent_transfers {
                Some(t) if t.is_empty() => p.muted { "No transfers yet." },
                Some(t) => div.table-wrap { table {
                    (transfers::head())
                    tbody { (transfers::rows(&name, cur, t)) }
                } },
                None => (notice(Tone::Warn, "Transfers could not be read from the ledger.")),
            }
        }
    };
    Ok(Reply::Page(Page::new(
        format!("Account {name_or_number}"),
        match account.account_type {
            AccountType::CustomerClaim => Nav::Claims,
            _ => Nav::Internal,
        },
        body,
    )))
}
