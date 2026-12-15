//! The frame around every page: sidebar, content area, and the same page as a
//! fragment for HTMX.

use maud::{DOCTYPE, Markup, html};

use super::{
    Nav, Page, fmt,
    icons::{Icon, icon},
};

/// The person using the admin server, as the authenticating proxy named them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator {
    pub name: String,
    pub email: Option<String>,
}

impl Operator {
    /// Used when no proxy has said who is asking, as on a developer's machine.
    pub fn local() -> Self {
        Self {
            name: "Local operator".into(),
            email: None,
        }
    }
}

/// A program in the switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramLink {
    pub id: String,
    pub processor: String,
}

/// Everything the frame needs besides the page itself.
pub struct Frame<'a> {
    pub page: &'a Page,
    pub operator: &'a Operator,
    pub programs: &'a [ProgramLink],
    /// The program named in the address, if it exists.
    pub current: Option<&'a ProgramLink>,
}

/// The assets are cached for a year, so their address changes with the release.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// HTMX settings. The indicator stylesheet it would inject is a `<style>` the
/// content security policy refuses, so `app.css` carries it instead.
const HTMX_CONFIG: &str = "includeIndicatorCSS:false";

/// The logo mark as a data URI, so there is nothing to fetch (`img-src` allows `data:`).
const FAVICON: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'%3E\
%3Crect width='32' height='32' rx='8' fill='%234f46e5'/%3E\
%3Ctext x='16' y='23' font-family='sans-serif' font-size='19' font-weight='700' text-anchor='middle' fill='white'%3EQ%3C/text%3E%3C/svg%3E";

pub fn document(frame: &Frame<'_>) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="color-scheme" content="light dark";
                meta name="htmx-config" content=(HTMX_CONFIG);
                meta name="robots" content="noindex, nofollow";
                title { (title(frame.page)) }
                link rel="icon" href=(FAVICON);
                link rel="stylesheet" href={"/assets/app.css?v=" (VERSION)};
                script src={"/assets/htmx.min.js?v=" (VERSION)} defer {}
            }
            body {
                a.skip href="#content" { "Skip to content" }
                // Links and boosted forms inside the shell load into the content
                // area. Children inherit these only because of `:inherited`.
                div.shell hx-boost:inherited="true" hx-target:inherited="#content"
                    hx-swap:inherited="innerHTML" hx-indicator:inherited="#progress" {
                    (sidebar(frame))
                    main #content.content tabindex="-1" { (frame.page.body) }
                }
                div #progress.progress aria-hidden="true" {}
            }
        }
    }
}

/// What HTMX swaps into the content area: the title, the content, and the
/// sidebar again so that its active item follows.
pub fn fragment(frame: &Frame<'_>) -> Markup {
    html! {
        title { (title(frame.page)) }
        hx-partial hx-target="#nav" hx-swap="outerHTML" { (nav(frame)) }
        (frame.page.body)
    }
}

fn title(page: &Page) -> String {
    format!("{} · Quill Admin", page.title)
}

fn sidebar(frame: &Frame<'_>) -> Markup {
    html! {
        aside.sidebar {
            a.brand href="/" {
                span.logo aria-hidden="true" { "Q" }
                span.brand-text { strong { "Quill" } span { "Admin" } }
            }
            (program_switcher(frame))
            (nav(frame))
            (profile(frame.operator))
        }
    }
}

fn program_switcher(frame: &Frame<'_>) -> Markup {
    // Switching keeps the section: the same page of another program.
    let here = frame.page.nav;
    html! {
        details.switcher {
            summary {
                span.switcher-label { "Program" }
                @match frame.current {
                    Some(p) => {
                        span.switcher-name { (p.id) }
                        span.switcher-meta { (p.processor) }
                    }
                    None => span.switcher-name { "None selected" },
                }
                (icon(Icon::Chevron))
            }
            @if !frame.programs.is_empty() {
                ul {
                    @for p in frame.programs {
                        li {
                            a href=(here.href(&p.id)) aria-current=[(frame.current == Some(p)).then_some("true")] {
                                span { (p.id) }
                                small { (p.processor) }
                            }
                        }
                    }
                }
            }
        }
    }
}

struct Item {
    nav: Nav,
    label: &'static str,
    icon: Icon,
    soon: bool,
}

const fn item(nav: Nav, label: &'static str, icon: Icon) -> Item {
    Item {
        nav,
        label,
        icon,
        soon: false,
    }
}

/// The sidebar's links, in sections. Also swapped on its own after navigation.
pub fn nav(frame: &Frame<'_>) -> Markup {
    let sections: [(&str, Icon, Vec<Item>); 3] = [
        (
            "Accounts",
            Icon::Accounts,
            vec![
                item(Nav::Balances, "Account Balances", Icon::Balances),
                item(Nav::Internal, "Internal Accounts", Icon::Internal),
                item(Nav::Claims, "User Claims", Icon::Claims),
                item(Nav::Changes, "Freezes & Closures", Icon::Freeze),
            ],
        ),
        (
            "Transfers",
            Icon::Transfers,
            vec![
                item(Nav::Transfers, "All Transfers", Icon::All),
                item(Nav::Pending, "Pending Holds", Icon::Pending),
                item(Nav::System, "System Transfers", Icon::System),
                item(Nav::Find, "Find a Transfer", Icon::Search),
            ],
        ),
        (
            "Reconciliation",
            Icon::Reconcile,
            vec![Item {
                soon: true,
                ..item(Nav::Reconciliation, "Reconciliation", Icon::Reconcile)
            }],
        ),
    ];
    let program = frame.current.map(|p| p.id.as_str());
    html! {
        nav #nav aria-label="Main" {
            @if let Some(program) = program {
                (link(&item(Nav::Overview, "Overview", Icon::Overview), program, frame.page.nav))
                @for (heading, _, items) in &sections {
                    // A section with one entry is that entry.
                    @if items.len() == 1 {
                        @for i in items { (link(i, program, frame.page.nav)) }
                    } @else {
                        div.nav-section {
                            h2 { (heading) }
                            @for i in items { (link(i, program, frame.page.nav)) }
                        }
                    }
                }
            } @else {
                p.nav-empty { "Pick a program to start." }
            }
        }
    }
}

fn link(item: &Item, program: &str, active: Nav) -> Markup {
    html! {
        a.nav-link href=(item.nav.href(program))
            aria-current=[(item.nav == active).then_some("page")] {
            (icon(item.icon))
            span { (item.label) }
            @if item.soon { span.badge { "Soon" } }
        }
    }
}

fn profile(operator: &Operator) -> Markup {
    html! {
        div.profile {
            span.avatar aria-hidden="true" { (fmt::initials(&operator.name)) }
            div.who {
                strong { (operator.name) }
                @if let Some(email) = &operator.email { span title=(email) { (email) } }
                @else { span { "Not signed in" } }
            }
        }
    }
}
