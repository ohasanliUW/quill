//! The pages of the `card-bnpl` simulation: the events that can be
//! played, and the books they leave behind.

use maud::{DOCTYPE, Markup, html};
use quill_sdk::AccountId;

use crate::{
    card::{Loan, PARTNERS, Purchase, SEED, Snapshot},
    codes::Code,
    pages::{amount_input, entry, explain, pill},
    world::{money, signed},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const HTMX_CONFIG: &str = "includeIndicatorCSS:false";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Events,
    Books,
}

impl Tab {
    pub const ALL: [Self; 2] = [Self::Events, Self::Books];

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Events => "events",
            Self::Books => "books",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Events => "Events",
            Self::Books => "Books and checks",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.slug() == slug)
    }
}

pub fn document(tab: Tab, snap: &Snapshot) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="htmx-config" content=(HTMX_CONFIG);
                title { "Quill Simulator" }
                link rel="stylesheet" href={"/assets/app.css?v=" (VERSION)};
                script src={"/assets/htmx.min.js?v=" (VERSION)} defer {}
            }
            body {
                div hx-boost:inherited="true" hx-target:inherited="#content" hx-swap:inherited="innerHTML"
                    hx-indicator:inherited="#progress" {
                    main #content { (content(tab, snap)) }
                }
                div #progress.progress aria-hidden="true" {}
            }
        }
    }
}

pub fn content(tab: Tab, snap: &Snapshot) -> Markup {
    html! {
        title { (tab.label()) " · Quill Simulator" }
        header.top {
            div.brand { span.logo { "Q" } strong { "Quill Simulator" } span.muted { "card-bnpl · USD" } }
            nav {
                @for t in Tab::ALL {
                    a href={"/" (t.slug())} class=(if t == tab { "on" } else { "" }) { (t.label()) }
                }
            }
        }
        div.grid {
            section.main {
                @match tab {
                    Tab::Events => (events(snap)),
                    Tab::Books => (books(snap)),
                }
            }
            aside {
                (customers(snap))
                h2 { "Latest postings" }
                @if snap.journal.is_empty() { p.muted { "Nothing has been posted yet." } }
                @for e in snap.journal.iter().take(if tab == Tab::Books { 12 } else { 4 }) { (entry(e)) }
            }
        }
    }
}

fn form(action: &str, tab: Tab, body: Markup) -> Markup {
    html! {
        form.inline method="post" action={"/do/" (action)} {
            input type="hidden" name="back" value=(tab.slug());
            (body)
        }
    }
}

fn name(snap: &Snapshot, id: AccountId) -> String {
    snap.names
        .get(&id)
        .cloned()
        .unwrap_or_else(|| id.to_string())
}

fn customers(snap: &Snapshot) -> Markup {
    html! {
        h2 { "Customers" }
        @for (i, u) in snap.users.iter().enumerate() {
            div.customer {
                strong { (u.name) }
                table {
                    tr { td.muted { "Claim" } td.num { (signed(snap.balance(u.claim))) } td.num.muted { "avail " (signed(snap.available(u.claim))) } }
                    @for l in snap.loans.iter().filter(|l| l.user == i) {
                        tr {
                            td.muted { (l.number) @if l.cancelled { " (cancelled)" } }
                            td.num { (signed(snap.balance(l.claim))) }
                            td.num.muted { "of " (money(l.principal)) }
                        }
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------- events

/// What can be simulated: where the event comes from, the action
/// here, and what it books.
const CATALOGUE: &[(&str, &str, &str, &str, &str)] = &[
    (
        "Loan platform",
        "auth_charge (pre-purchase loan goes CREATED)",
        "Loan authorized",
        "1",
        "Loan Control → loan account",
    ),
    (
        "Marqeta",
        "authorization (after the JIT decision)",
        "Card authorization",
        "2",
        "loan account → claim; Funding → FBO; claim → Network Activity (pending)",
    ),
    (
        "Marqeta",
        "authorization.clearing, the amount equal to the hold",
        "Clearing, in full",
        "3",
        "post the hold; FBO → Settlement",
    ),
    (
        "Marqeta",
        "authorization.clearing, less than the hold",
        "Clearing, in part or final",
        "3",
        "post part; on the last one release the rest and give back the unspent draw",
    ),
    (
        "Marqeta",
        "authorization.clearing, more than the hold",
        "Overcapture",
        "3, 8",
        "the excess drawn on a per-loan receivable; booked, never declined",
    ),
    (
        "Marqeta",
        "authorization.reversal, .issuerexpiration",
        "Reversal",
        "3",
        "release the hold; give back the draw and the cash. The loan is not voided",
    ),
    (
        "Marqeta",
        "refund, refund.authorization.clearing",
        "Refund",
        "4",
        "Network Activity → claim; Settlement → FBO; claim → loan account; FBO → Funding",
    ),
    (
        "Card network",
        "settlement CSV and VSS-115",
        "Network settlement batch",
        "5",
        "Settlement → card network for sales; the reverse for refunds and interchange",
    ),
    (
        "Treasury",
        "disbursement (internal event)",
        "Treasury disbursement",
        "6",
        "Originator → Loan Control; Loan Origination → Funding",
    ),
    (
        "Bank",
        "BAI2 file",
        "BAI2 file",
        "7",
        "bank ledger only: draws, book transfers, wires, the VSS net, ACH",
    ),
    (
        "Customer ACH",
        "recovery pull settles",
        "Overcapture recovered",
        "8",
        "ACH → claim and FBO; claim → overcapture receivable; FBO → Funding",
    ),
    (
        "Finance",
        "no recovery",
        "Overcapture written off",
        "8",
        "Write-off expense → overcapture receivable",
    ),
    (
        "Loan platform",
        "void_charge, expire_loan, user cancel",
        "Loan cancelled",
        "9",
        "loan account → Loan Control; if disbursed, reverse the Treasury pair",
    ),
];

const NOT_YET: &[(&str, &str)] = &[
    (
        "authorization.incremental, authorization.advice",
        "the draw grows and the hold is replaced; see docs/recipes.md",
    ),
    (
        "Disputes and chargebacks (the dispute-open swap, win, loss)",
        "the booking is not designed yet",
    ),
    (
        "Loan finalization (the unused capture handed back)",
        "a delayed event of its own; not designed yet",
    ),
    (
        "ACH return within 60 days",
        "see scratch/instructions-ach.txt",
    ),
];

fn events(snap: &Snapshot) -> Markup {
    let loans_open: Vec<(usize, &Loan)> = snap
        .loans
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.cancelled)
        .collect();
    html! {
        h1 { "Events" }
        (explain(&[
            "Each action below is an event an integrator's backend would book. It sends one chain of transfers to quill-server and shows what the ledger answered. The admin dashboard shows the same transfers and balances for the program. The recipes are in docs/card-bnpl.md.",
        ]))

        h2 { "Loans" }
        (form("loan-authorized", Tab::Events, html! {
            label { "Customer" select name="user" { @for (i, u) in snap.users.iter().enumerate() { option value=(i) { (u.name) } } } }
            label { "Funding partner" select name="partner" { @for (i, p) in PARTNERS.iter().enumerate() { option value=(i) { (p) } } } }
            (amount_input("Principal ($)", 10_000))
            button { "Loan authorized" }
        }))
        @if !snap.loans.is_empty() {
            table.list {
                thead { tr { th { "Loan" } th { "Partner" } th.num { "Principal" } th.num { "Undrawn" } th { "Treasury" } th { "Actions" } } }
                tbody {
                    @for (i, l) in snap.loans.iter().enumerate().rev() {
                        tr {
                            td { (l.number) " " span.muted { "(" (snap.users[l.user].name) ")" } }
                            td { (PARTNERS[l.partner]) }
                            td.num { (money(l.principal)) }
                            td.num { (signed(snap.balance(l.claim))) }
                            td {
                                @if l.cancelled { (pill(false, "", "cancelled")) }
                                @else if l.disbursed { (pill(true, "disbursed", "")) }
                                @else { span.pill.warn { "waiting" } }
                            }
                            td.actions {
                                @if !l.cancelled {
                                    @if !l.disbursed {
                                        (form("treasury", Tab::Events, html! { input type="hidden" name="loan" value=(i); button { "Treasury disbursement" } }))
                                    }
                                    (form("loan-cancelled", Tab::Events, html! { input type="hidden" name="loan" value=(i); button.secondary { "Loan cancelled" } }))
                                }
                            }
                        }
                    }
                }
            }
        }

        h2 { "Card" }
        @if loans_open.is_empty() {
            p.muted { "Authorize a loan first: a card authorization draws on a loan." }
        } @else {
            (form("authorization", Tab::Events, html! {
                label { "On loan" select name="loan" {
                    @for (i, l) in &loans_open { option value=(i) { (l.number) " · " (snap.users[l.user].name) " · " (money(l.principal)) } }
                } }
                label { "Merchant" input name="merchant" placeholder="Coffee Shop" size="16"; }
                (amount_input("Amount ($)", 2_500))
                button { "Card authorization" }
            }))
        }
        @if !snap.purchases.is_empty() {
            table.list {
                thead { tr { th { "#" } th { "Merchant" } th.num { "Authorized" } th.num { "Held" } th.num { "Cleared" } th.num { "Refunded" } th.num { "Overcapture owed" } th { "Actions" } } }
                tbody { @for p in snap.purchases.iter().rev() { (purchase_row(snap, p)) } }
            }
        }

        h2 { "Files and treasury" }
        div.row {
            (form("network-batch", Tab::Events, html! {
                button { "Network settlement batch" }
                span.muted { (snap.file.len()) " lines waiting" }
            }))
            (form("bai2", Tab::Events, html! {
                button { "BAI2 file" }
                span.muted { @if snap.bank.is_empty() { "nothing new" } @else { "bank has activity to report" } }
            }))
        }

        h2 { "Events you can simulate" }
        table.list {
            thead { tr { th { "From" } th { "Event" } th { "Action here" } th { "Recipe" } th { "Books" } } }
            tbody { @for (from, ev, action, recipe, books) in CATALOGUE { tr { td { (from) } td { code { (ev) } } td { (action) } td { (recipe) } td { (books) } } } }
        }
        h2 { "Not simulated yet" }
        table.list {
            tbody { @for (ev, why) in NOT_YET { tr { td { code { (ev) } } td.muted { (why) } } } }
        }
    }
}

fn purchase_row(snap: &Snapshot, p: &Purchase) -> Markup {
    let hidden = html! { input type="hidden" name="n" value=(p.n); };
    let loan = &snap.loans[p.loan];
    html! {
        tr {
            td { (p.n) }
            td { (p.merchant) " " span.sub { (loan.number) } }
            td.num { (money(p.authorized)) }
            td.num { (money(p.held())) }
            td.num { (money(p.cleared)) }
            td.num { (money(p.refunded)) }
            td.num { @if p.exposure() > 0 { span.pill.warn { (money(p.exposure())) } } @else { "—" } }
            td.actions {
                @if p.held() > 0 || p.cleared == 0 {
                    (form("clearing", Tab::Events, html! {
                        (hidden) (amount_input("", p.held()))
                        label { "last" input type="checkbox" name="last" value="1"; }
                        button { "Clearing" }
                    }))
                } @else {
                    (form("clearing", Tab::Events, html! {
                        (hidden) (amount_input("", 0)) button.secondary { "Late clearing" }
                    }))
                }
                @if p.held() > 0 { (form("reversal", Tab::Events, html! { (hidden) button.secondary { "Reversal" } })) }
                @if p.cleared > p.refunded {
                    (form("refund", Tab::Events, html! { (hidden) (amount_input("", p.cleared - p.refunded)) button.secondary { "Refund" } }))
                }
                @if p.exposure() > 0 {
                    (form("recover", Tab::Events, html! { (hidden) button.secondary { "Overcapture recovered" } }))
                    (form("write-off", Tab::Events, html! { (hidden) button.secondary { "Write off" } }))
                }
            }
        }
    }
}

// -------------------------------------------------------------------- books

struct Check {
    name: &'static str,
    rule: &'static str,
    state: State,
    detail: String,
}

enum State {
    Good,
    Waiting,
    Bad,
}

fn checks(snap: &Snapshot) -> Vec<Check> {
    let b = &snap.books;
    let waiting = !snap.bank.is_empty() || !snap.file.is_empty();
    let claims: i128 = snap
        .users
        .iter()
        .map(|u| snap.balance(u.claim).max(0))
        .sum();
    let mut v = vec![Check {
        name: "The invariant",
        rule: "core FBO = the sum of every non-negative customer claim",
        state: if snap.balance(b.fbo) == claims {
            State::Good
        } else {
            State::Bad
        },
        detail: format!(
            "FBO {} · claims {}",
            signed(snap.balance(b.fbo)),
            signed(claims)
        ),
    }];
    let pair = |name: &'static str, rule: &'static str, core: AccountId, bank: AccountId| {
        let (c, k) = (snap.balance(core), snap.balance(bank));
        Check {
            name,
            rule,
            state: if c == k {
                State::Good
            } else if waiting {
                State::Waiting
            } else {
                State::Bad
            },
            detail: format!("core {} · bank {}", signed(c), signed(k)),
        }
    };
    v.push(pair(
        "FBO, core against bank",
        "equal once the bank has reported",
        b.fbo,
        b.bank_fbo,
    ));
    v.push(pair(
        "Funding, core against bank",
        "equal once the bank has reported the wires",
        b.funding,
        b.bank_funding,
    ));
    v.push(pair(
        "Settlement, core against bank",
        "equal once the net is paid; what remains is interchange",
        b.settlement,
        b.bank_settlement,
    ));
    v.push(pair(
        "Card network, core against bank",
        "the net paid, equal to the sum of the VSS-115 files",
        b.network,
        b.bank_network,
    ));
    for (i, p) in PARTNERS.iter().enumerate() {
        let bal = snap.balance(b.control[i]);
        let waiting_loans = snap
            .loans
            .iter()
            .filter(|l| l.partner == i && !l.disbursed && !l.cancelled)
            .count();
        v.push(Check {
            name: "Loan Control alarm",
            rule: "zero once Treasury disburses; negative is a loan with no disbursement",
            state: match bal {
                0 => State::Good,
                x if x < 0 && waiting_loans > 0 => State::Waiting,
                _ => State::Bad,
            },
            detail: format!("{p}: {} · {waiting_loans} loan(s) waiting", signed(bal)),
        });
    }
    let open: u128 = snap.purchases.iter().map(Purchase::exposure).sum();
    v.push(Check {
        name: "Overcapture exposure",
        rule: "recovered or written off",
        state: if open == 0 {
            State::Good
        } else {
            State::Waiting
        },
        detail: format!("{} owed", money(open)),
    });
    let (mut sales, mut refunds, mut fees) = (0i128, 0i128, 0i128);
    for l in &snap.file {
        match l {
            crate::card::FileLine::Sale(a) => sales += i128::try_from(*a).unwrap_or(0),
            crate::card::FileLine::Refund(a) => refunds += i128::try_from(*a).unwrap_or(0),
            crate::card::FileLine::Interchange(a) => fees += i128::try_from(*a).unwrap_or(0),
        }
    }
    v.push(Check {
        name: "VSS-115 control total",
        rule: "the lines of a batch add up to the net the network reports",
        state: if snap.file.is_empty() {
            State::Good
        } else {
            State::Waiting
        },
        detail: format!(
            "next batch: {} sales − {} refunds − {} interchange = {}",
            signed(sales),
            signed(refunds),
            signed(fees),
            signed(sales - refunds - fees)
        ),
    });
    v
}

fn books(snap: &Snapshot) -> Markup {
    let b = &snap.books;
    let row = |id: AccountId| {
        html! { tr { td { (name(snap, id)) } td.num { (signed(snap.balance(id))) } td.num.muted { (signed(snap.available(id))) } } }
    };
    html! {
        h1 { "Books and checks" }
        (explain(&[
            &format!("The Funding buffer starts at {} on both ledgers. The cash accounts are credit-normal: a credit raises them. A balance is shown signed, as the ledger reports it.", money(SEED)),
        ]))
        h2 { "Checks" }
        table.list {
            thead { tr { th { "Check" } th { "Rule" } th { "Now" } th {} } }
            tbody {
                @for c in checks(snap) {
                    tr {
                        td { (c.name) }
                        td.muted { (c.rule) }
                        td { (c.detail) }
                        td {
                            @match c.state {
                                State::Good => span.pill.good { "ok" },
                                State::Waiting => span.pill.warn { "waiting" },
                                State::Bad => span.pill.bad { "differs" },
                            }
                        }
                    }
                }
            }
        }
        h2 { "Core ledger" }
        table.list {
            thead { tr { th { "Account" } th.num { "Balance" } th.num { "Available" } } }
            tbody {
                @for id in [b.fbo, b.funding, b.settlement, b.network, b.activity, b.origination] { (row(id)) }
                @for i in 0..PARTNERS.len() { (row(b.control[i])) (row(b.originator[i])) }
                @for id in [b.receivables, b.originations, b.write_off, b.equity] { (row(id)) }
                @for u in &snap.users { (row(u.claim)) }
                @for l in &snap.loans { (row(l.claim)) }
                @for id in snap.over.values() { (row(*id)) }
            }
        }
        h2 { "Bank ledger" }
        table.list {
            thead { tr { th { "Account" } th.num { "Balance" } th.num { "Available" } } }
            tbody {
                @for id in [b.bank_fbo, b.bank_funding, b.bank_settlement, b.bank_network, b.bank_ach, b.bank_equity] { (row(id)) }
                @for i in 0..PARTNERS.len() { (row(b.bank_originator[i])) }
            }
        }
        h2 { "Transfer codes" }
        table.list {
            tbody { @for c in Code::CARD_BNPL { tr { td { (c.number()) } td { (c.label()) } } } }
        }
        h2 { "All postings" }
        @for e in &snap.journal { (entry(e)) }
    }
}
