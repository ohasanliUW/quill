//! The pages: one per area of the business, each with the forms that drive
//! it, the state it works on, and the latest postings beside it.

use maud::{DOCTYPE, Markup, html};
use quill_sdk::AccountId;

use crate::world::{Ach, Entry, FileLine, Loan, Purchase, Snapshot, money, signed};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const HTMX_CONFIG: &str = "includeIndicatorCSS:false";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Deposits,
    Cards,
    Settlements,
    Loans,
    Treasury,
    Books,
}

impl Tab {
    pub const ALL: [Self; 6] = [
        Self::Deposits,
        Self::Cards,
        Self::Settlements,
        Self::Loans,
        Self::Treasury,
        Self::Books,
    ];

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Deposits => "deposits",
            Self::Cards => "cards",
            Self::Settlements => "settlements",
            Self::Loans => "loans",
            Self::Treasury => "treasury",
            Self::Books => "books",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Deposits => "Deposits",
            Self::Cards => "Card swipes",
            Self::Settlements => "Settlements",
            Self::Loans => "Loans",
            Self::Treasury => "Loan treasury",
            Self::Books => "Books",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.slug() == slug)
    }
}

/// A whole document, for a request that is not from HTMX.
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
                // Links and forms inside load into the content area. Children
                // inherit these only because of `:inherited`.
                div hx-boost:inherited="true" hx-target:inherited="#content" hx-swap:inherited="innerHTML"
                    hx-indicator:inherited="#progress" {
                    main #content { (content(tab, snap)) }
                }
                div #progress.progress aria-hidden="true" {}
            }
        }
    }
}

/// What HTMX swaps into the content area.
pub fn content(tab: Tab, snap: &Snapshot) -> Markup {
    html! {
        title { (tab.label()) " · Quill Simulator" }
        header.top {
            div.brand { span.logo { "Q" } strong { "Quill Simulator" } span.muted { "bnpl-debit · USD" } }
            nav {
                @for t in Tab::ALL {
                    a href={"/" (t.slug())} class=(if t == tab { "on" } else { "" }) { (t.label()) }
                }
            }
        }
        div.grid {
            section.main {
                @match tab {
                    Tab::Deposits => (deposits(snap)),
                    Tab::Cards => (cards(snap)),
                    Tab::Settlements => (settlements(snap)),
                    Tab::Loans => (loans(snap)),
                    Tab::Treasury => (treasury(snap)),
                    Tab::Books => (books(snap)),
                }
            }
            aside {
                (customers(snap))
                @if tab != Tab::Books {
                    h2 { "Latest postings" }
                    @if snap.journal.is_empty() {
                        p.muted { "Nothing has been posted yet." }
                    }
                    @for e in snap.journal.iter().take(3) { (entry(e)) }
                    @if snap.journal.len() > 3 { p.muted { a href="/books" { "All postings →" } } }
                }
            }
        }
    }
}

// ------------------------------------------------------------- building blocks

fn form(action: &str, tab: Tab, body: Markup) -> Markup {
    html! {
        form.inline method="post" action={"/do/" (action)} {
            input type="hidden" name="back" value=(tab.slug());
            (body)
        }
    }
}

fn user_select(snap: &Snapshot) -> Markup {
    html! {
        label { "Customer"
            select name="user" {
                @for (i, u) in snap.users.iter().enumerate() { option value=(i) { (u.name) } }
            }
        }
    }
}

pub(crate) fn amount_input(label: &str, default: u128) -> Markup {
    let value = if default == 0 {
        String::new()
    } else {
        format!("{}.{:02}", default / 100, default % 100)
    };
    html! {
        label { (label) input name="amount" inputmode="decimal" placeholder="0.00" value=(value) size="8" required[default == 0]; }
    }
}

pub(crate) fn cents_value(cents: u128) -> String {
    format!("{}.{:02}", cents / 100, cents % 100)
}

pub(crate) fn pill(ok: bool, yes: &str, no: &str) -> Markup {
    html! { span class=(if ok { "pill good" } else { "pill bad" }) { (if ok { yes } else { no }) } }
}

pub(crate) fn explain(lines: &[&str]) -> Markup {
    html! { div.explain { @for l in lines { p { (l) } } } }
}

pub(crate) fn flow(rows: &[(&str, &str, &str)]) -> Markup {
    html! {
        table.flow {
            thead { tr { th { "Step" } th { "Debit" } th { "Credit" } } }
            tbody { @for (step, dr, cr) in rows { tr { td { (step) } td { (dr) } td { (cr) } } } }
        }
    }
}

/// A posting: what was asked and what the ledger answered.
pub(crate) fn entry(e: &Entry) -> Markup {
    html! {
        article.entry.failed[!e.ok] {
            header {
                strong { "#" (e.n) " " (e.title) }
                (pill(e.ok, "posted", "not posted"))
            }
            @if let Some(m) = &e.message { p.msg { (m) } }
            @if !e.rows.is_empty() {
                table {
                    tbody {
                        @for r in &e.rows {
                            tr.bad[!r.ok] {
                                td { span.tag { (r.ledger) } }
                                td { span.code { (r.code.label()) } " " span.muted { "(" (r.code.number()) ", " (r.kind) ")" } }
                                td { (r.debit) span.arrow { " → " } (r.credit) }
                                td.num { (money(r.amount)) }
                                td.muted { (r.outcome) }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn customers(snap: &Snapshot) -> Markup {
    html! {
        h2 { "Customers" }
        @for (i, u) in snap.users.iter().enumerate() {
            div.customer {
                strong { (u.name) }
                table {
                    tbody {
                        tr { td { "Deposit" } td.num { (signed(snap.balance(u.deposit))) } td.num.muted { (signed(snap.available(u.deposit))) " avail." } }
                        @for l in snap.user_loans(i) {
                            tr { td { (l.number) } td.num { (signed(snap.balance(l.claim))) } td.num.muted { (signed(snap.available(l.claim))) " avail." } }
                        }
                    }
                }
            }
        }
    }
}

// ----------------------------------------------------------------- deposits

fn deposits(snap: &Snapshot) -> Markup {
    html! {
        h1 { "ACH deposits" }
        (explain(&[
            "A customer funds their account by ACH. We credit their deposit claim straight away, against ACH Originations: cash the bank has yet to deliver. When the bank settles the ACH, the cash reaches the FBO deposit and ACH Originations clears.",
        ]))
        (flow(&[
            ("ACH initiated", "ACH Originations", "customer deposit"),
            ("ACH settles at the bank", "FBO deposit", "ACH Originations"),
        ]))
        (form("ach-deposit", Tab::Deposits, html! {
            (user_select(snap)) (amount_input("Amount ($)", 0))
            button { "Deposit by ACH" }
        }))
        h2 { "ACH deposits" }
        @if snap.aches.is_empty() { p.muted { "None yet." } } @else {
            table.list {
                thead { tr { th { "#" } th { "Customer" } th.num { "Amount" } th { "Status" } th {} } }
                tbody { @for a in snap.aches.iter().rev() { (ach_row(snap, a)) } }
            }
        }
    }
}

fn ach_row(snap: &Snapshot, a: &Ach) -> Markup {
    html! {
        tr {
            td { (a.n) } td { (snap.users[a.user].name) } td.num { (money(a.amount)) }
            td { (pill(a.settled, "settled at the bank", "in flight")) }
            td { @if !a.settled { (form("ach-settle", Tab::Deposits, html! {
                input type="hidden" name="n" value=(a.n); button { "Settle at bank" }
            })) } }
        }
    }
}

// -------------------------------------------------------------------- cards

fn claim_options(snap: &Snapshot) -> Vec<(AccountId, String)> {
    let mut out = Vec::new();
    for (i, u) in snap.users.iter().enumerate() {
        out.push((
            u.deposit,
            format!(
                "{} · deposit · {} available",
                u.name,
                money(snap.available(u.deposit).max(0).unsigned_abs())
            ),
        ));
        for l in snap.user_loans(i) {
            out.push((
                l.claim,
                format!(
                    "{} · loan {} · {} available",
                    u.name,
                    l.number,
                    money(snap.available(l.claim).max(0).unsigned_abs())
                ),
            ));
        }
    }
    out
}

fn cards(snap: &Snapshot) -> Markup {
    html! {
        h1 { "Card swipes" }
        (explain(&[
            "A swipe is an authorization: it holds the amount on the claim that funds it, in favour of Settlement. The hold lowers available and leaves the balance alone. Nothing posts until the merchant clears, which can happen in parts. A refund, a dispute with its provisional credit, and the chargeback that settles it follow.",
        ]))
        (flow(&[
            ("Authorization (hold)", "customer claim", "Settlement"),
            ("Clearing (post)", "customer claim", "Settlement"),
            ("Refund", "Settlement", "customer claim"),
            ("Dispute: provisional credit", "Adjustment", "customer claim"),
            ("Chargeback settles", "Settlement", "Adjustment"),
        ]))
        (form("swipe", Tab::Cards, html! {
            label { "Pays from"
                select name="claim" {
                    @for (id, label) in claim_options(snap) { option value=(id) { (label) } }
                }
            }
            label { "Merchant" input name="merchant" placeholder="Coffee Shop" size="14"; }
            (amount_input("Amount ($)", 0))
            button { "Swipe card" }
        }))
        h2 { "Purchases" }
        @if snap.purchases.is_empty() { p.muted { "No swipes yet." } } @else {
            table.list {
                thead { tr { th { "#" } th { "Purchase" } th.num { "Amount" } th { "State" } th { "Actions" } } }
                tbody { @for p in snap.purchases.iter().rev() { (purchase_row(snap, p)) } }
            }
        }
    }
}

fn purchase_state(p: &Purchase) -> Markup {
    html! {
        @if p.reversed { span.pill.warn { "reversed" } }
        @else if p.remaining() == 0 { span.pill.good { "cleared" } }
        @else if p.cleared > 0 { span.pill.info { "part cleared" } }
        @else { span.pill.info { "authorized" } }
        span.sub {
            @if p.cleared > 0 { "cleared " (money(p.cleared)) }
            @if p.remaining() > 0 { " held " (money(p.remaining())) }
            @if p.refunded > 0 { " refunded " (money(p.refunded)) }
            @if p.disputed > 0 { " disputed " (money(p.disputed)) }
            @if p.charged_back > 0 { " recovered " (money(p.charged_back)) }
        }
    }
}

fn purchase_row(snap: &Snapshot, p: &Purchase) -> Markup {
    let n = p.n;
    let hidden = html! { input type="hidden" name="n" value=(n); };
    html! {
        tr {
            td { (n) }
            td { (p.merchant) span.sub { (snap.name(p.claim)) } }
            td.num { (money(p.amount)) }
            td { (purchase_state(p)) }
            td.actions {
                @if p.remaining() > 0 {
                    (form("clear", Tab::Cards, html! { (hidden) (amount_input("", p.remaining())) button { "Clear" } }))
                    (form("reverse", Tab::Cards, html! { (hidden) button.secondary { "Reverse" } }))
                }
                @if p.cleared > p.refunded {
                    (form("refund", Tab::Cards, html! { (hidden) (amount_input("", p.cleared - p.refunded)) button.secondary { "Refund" } }))
                }
                @if p.cleared > p.disputed {
                    (form("dispute", Tab::Cards, html! { (hidden) (amount_input("", p.cleared - p.disputed)) button.secondary { "Dispute" } }))
                }
                @if p.disputed > p.charged_back {
                    (form("chargeback", Tab::Cards, html! { (hidden) button { "Chargeback settles" } }))
                }
            }
        }
    }
}

// -------------------------------------------------------------- settlements

fn settlements(snap: &Snapshot) -> Markup {
    let b = &snap.books;
    let core = snap.balance(b.settlement);
    let external = snap.balance(b.external_settlement);
    html! {
        h1 { "Settlements" }
        (explain(&[
            "Two views of the same money. The core ledger is ours: card clearings move Settlement at once. The external ledger is what the network and the bank report, and it is posted only when their settlement file arrives. Settlement and External settlement carry one canonical id in user_data_128, so the two can be paired. They agree once the file has been posted.",
            "Settling with the network moves the net in cash through the FBO deposit, and brings Settlement back to zero.",
        ]))
        (flow(&[
            ("We owe the network: settle in cash", "Settlement", "FBO deposit"),
            ("File: sale cleared (external ledger)", "Network activity", "External settlement"),
            ("File: refund or chargeback won", "External settlement", "Network activity"),
            ("File: cash settled", "External settlement", "External bank"),
        ]))
        div.cards {
            div.card { span.muted { "Settlement (core)" } strong { (signed(core)) } span.sub { "negative: we owe the network" } }
            div.card { span.muted { "External settlement" } strong { (signed(external)) } span.sub { "as the file reports" } }
            div.card { span.muted { "Difference" } strong { (signed(core - external)) }
                (pill(core == external, "agree", "timing difference")) }
        }
        div.row {
            (form("net-settle", Tab::Settlements, html! { button { "Settle with the network" } }))
            (form("receive-file", Tab::Settlements, html! { button.secondary disabled[snap.file.is_empty()] { "Receive settlement file" } }))
        }
        h2 { "Waiting in the settlement file" }
        @if snap.file.is_empty() { p.muted { "The external ledger is up to date." } } @else {
            ul { @for l in &snap.file { li { (describe(*l)) } } }
        }
    }
}

fn describe(l: FileLine) -> String {
    l.describe()
}

// -------------------------------------------------------------------- loans

fn loans(snap: &Snapshot) -> Markup {
    html! {
        h1 { "Loans" }
        (explain(&[
            "A loan is taken for a purchase and captured: its proceeds land in Funding (the lender owes us) and fund a claim of their own, by way of Loan origination. A swipe can then draw on the loan. The customer's downpayment moves from their deposit into the loan claim. A cancelled loan returns what is unused to the lender.",
        ]))
        (flow(&[
            ("Loan capture: proceeds owed by the lender", "Funding", "Loan origination"),
            ("Loan capture: fund the claim", "Loan origination", "loan claim"),
            ("Downpayment", "customer deposit", "loan claim"),
            ("Downpayment refund", "loan claim", "customer deposit"),
            ("Loan refund: unused amount returns", "loan claim, then Loan origination", "Loan origination, then Funding"),
            ("Loan adjustment", "as capture (up) or refund (down)", ""),
        ]))
        (form("loan", Tab::Loans, html! {
            (user_select(snap)) (amount_input("Loan amount ($)", 0)) button { "Take a loan" }
        }))
        h2 { "Loans" }
        @if snap.loans.is_empty() { p.muted { "No loans yet." } } @else {
            table.list {
                thead { tr { th { "Loan" } th { "Customer" } th.num { "Principal" } th.num { "Balance" } th.num { "Available" } th { "Actions" } } }
                tbody { @for l in snap.loans.iter().rev() { (loan_row(snap, l)) } }
            }
        }
    }
}

fn loan_row(snap: &Snapshot, l: &Loan) -> Markup {
    let hidden = html! { input type="hidden" name="loan" value=(l.number); };
    html! {
        tr {
            td { (l.number) } td { (snap.users[l.user].name) }
            td.num { @if let Some(p) = l.principal { (money(p)) } @else { "—" } }
            td.num { (signed(snap.balance(l.claim))) } td.num { (signed(snap.available(l.claim))) }
            td.actions {
                (form("downpayment", Tab::Loans, html! { (hidden) (amount_input("", 0)) button { "Downpayment" } }))
                (form("downpayment-refund", Tab::Loans, html! { (hidden) (amount_input("", 0)) button.secondary { "Refund downpayment" } }))
                (form("loan-adjust", Tab::Loans, html! {
                    (hidden) (amount_input("", 0))
                    select name="direction" { option value="up" { "increase" } option value="down" { "decrease" } }
                    button.secondary { "Adjust" }
                }))
                (form("loan-refund", Tab::Loans, html! { (hidden) button.secondary { "Cancel loan" } }))
            }
        }
    }
}

// ----------------------------------------------------------------- treasury

fn treasury(snap: &Snapshot) -> Markup {
    let b = &snap.books;
    let funding = snap.balance(b.funding);
    html! {
        h1 { "Loan treasury settlement" }
        (explain(&[
            "Capturing a loan funds its claim before any cash has moved: the lender owes us the proceeds, and Funding holds that receivable. Treasury settles it. The lender wires the cash into the FBO deposit and Funding clears. If loans were cancelled after the wire, Funding goes negative and we wire back.",
        ]))
        (flow(&[
            ("The lender wires the proceeds", "FBO deposit", "Funding"),
            ("We wire back what we owe", "Funding", "FBO deposit"),
        ]))
        div.cards {
            div.card { span.muted { "Funding (owed by the lender)" } strong { (signed(funding)) } }
            div.card { span.muted { "FBO deposit" } strong { (signed(snap.balance(b.fbo))) } }
        }
        (form("treasury", Tab::Treasury, html! {
            label { "Amount ($, empty for all)" input name="amount" inputmode="decimal" placeholder=(cents_value(funding.unsigned_abs())) size="10"; }
            button { "Settle with the lender" }
        }))
    }
}

// -------------------------------------------------------------------- books

fn books(snap: &Snapshot) -> Markup {
    let (assets, liabilities) = snap.books_check();
    let rows = |ids: &[(AccountId, &str)]| {
        html! { @for (id, label) in ids { tr { td { (label) } td.num { (signed(snap.balance(*id))) } td.num.muted { (signed(snap.available(*id))) } } } }
    };
    let b = &snap.books;
    html! {
        h1 { "Books" }
        div.cards {
            div.card { span.muted { "Assets" } strong { (signed(assets)) } }
            div.card { span.muted { "Liabilities" } strong { (signed(liabilities)) } }
            div.card { span.muted { "Check" } (pill(assets == liabilities, "balanced", "out of balance")) }
        }
        h2 { "Core ledger" }
        table.list {
            thead { tr { th { "Account" } th.num { "Balance" } th.num { "Available" } } }
            tbody {
                (rows(&[
                    (b.fbo, "FBO deposit"), (b.ach, "ACH Originations"), (b.settlement, "Settlement"), (b.funding, "Funding"),
                    (b.adjustment, "Adjustment"), (b.origination, "Loan origination"), (b.network_payable, "Network payable"),
                ]))
            }
        }
        h2 { "External ledger" }
        table.list {
            thead { tr { th { "Account" } th.num { "Balance" } th.num { "Available" } } }
            tbody { (rows(&[(b.external_settlement, "External settlement"), (b.external_bank, "External bank"), (b.external_network, "External network activity")])) }
        }
        h2 { "Transfer codes" }
        table.list {
            tbody { @for c in crate::codes::Code::ALL { tr { td { (c.number()) } td { (c.label()) } } } }
        }
        h2 { "All postings" }
        @for e in &snap.journal { (entry(e)) }
    }
}
