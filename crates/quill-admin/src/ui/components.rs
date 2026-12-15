//! Building blocks shared by the pages.

use maud::{Markup, html};
use quill_sdk::{AccountStatus, AccountType};

use super::{
    fmt,
    icons::{Icon, icon},
};

/// The title block at the top of a page.
pub fn page_header(title: &str, subtitle: &str) -> Markup {
    html! {
        header.page-header {
            h1 { (title) }
            @if !subtitle.is_empty() { p.subtitle { (subtitle) } }
        }
    }
}

pub struct Stat<'a> {
    pub label: &'a str,
    pub value: String,
    pub hint: &'a str,
    pub tone: Tone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Info,
    Good,
    Warn,
    Bad,
}

impl Tone {
    fn class(self) -> &'static str {
        match self {
            Self::Neutral => "tone-neutral",
            Self::Info => "tone-info",
            Self::Good => "tone-good",
            Self::Warn => "tone-warn",
            Self::Bad => "tone-bad",
        }
    }
}

pub fn stat_grid(stats: &[Stat<'_>]) -> Markup {
    html! {
        div.stats {
            @for s in stats {
                div class={"stat " (s.tone.class())} {
                    span.stat-label { (s.label) }
                    span.stat-value { (s.value) }
                    @if !s.hint.is_empty() { span.stat-hint { (s.hint) } }
                }
            }
        }
    }
}

pub fn status_pill(status: AccountStatus) -> Markup {
    let (class, label) = match status {
        AccountStatus::Pending => ("pill-warn", "Pending"),
        AccountStatus::Active => ("pill-good", "Active"),
        AccountStatus::Frozen => ("pill-info", "Frozen"),
        AccountStatus::Closed => ("pill-muted", "Closed"),
    };
    html! { span class={"pill " (class)} { (label) } }
}

pub fn pill(tone: Tone, label: &str) -> Markup {
    html! { span class={"pill pill-" (tone_suffix(tone))} { (label) } }
}

fn tone_suffix(tone: Tone) -> &'static str {
    match tone {
        Tone::Neutral => "muted",
        Tone::Info => "info",
        Tone::Good => "good",
        Tone::Warn => "warn",
        Tone::Bad => "bad",
    }
}

pub fn type_label(account_type: AccountType) -> &'static str {
    match account_type {
        AccountType::Fbo => "FBO deposit",
        AccountType::CustomerClaim => "Customer claim",
        AccountType::Reserve => "Reserve",
        AccountType::Revenue => "Revenue",
        AccountType::Expense => "Expense",
        AccountType::Suspense => "Suspense",
        AccountType::Settlement => "Settlement",
        AccountType::Equity => "Equity",
        AccountType::Liability => "Liability",
        AccountType::Control => "Control",
    }
}

pub fn status_slug(status: AccountStatus) -> &'static str {
    match status {
        AccountStatus::Pending => "pending",
        AccountStatus::Active => "active",
        AccountStatus::Frozen => "frozen",
        AccountStatus::Closed => "closed",
    }
}

pub fn type_slug(account_type: AccountType) -> &'static str {
    match account_type {
        AccountType::Fbo => "fbo",
        AccountType::CustomerClaim => "customer_claim",
        AccountType::Reserve => "reserve",
        AccountType::Revenue => "revenue",
        AccountType::Expense => "expense",
        AccountType::Suspense => "suspense",
        AccountType::Settlement => "settlement",
        AccountType::Equity => "equity",
        AccountType::Liability => "liability",
        AccountType::Control => "control",
    }
}

/// An id as a monospace link to its page, or as plain text with no link.
pub fn id_link(id: &str, href: Option<&str>) -> Markup {
    html! {
        @match href {
            Some(href) => a.id href=(href) title=(id) { (fmt::short_id(id)) },
            None => span.id title=(id) { (fmt::short_id(id)) },
        }
    }
}

/// Money in a right-aligned cell. Negative amounts are marked.
pub fn money_cell(text: &str, negative: bool) -> Markup {
    html! { td.num.neg[negative] { (text) } }
}

pub fn empty_state(title: &str, detail: &str) -> Markup {
    html! {
        div.empty {
            (icon(Icon::Inbox))
            h3 { (title) }
            @if !detail.is_empty() { p { (detail) } }
        }
    }
}

pub fn notice(tone: Tone, text: &str) -> Markup {
    html! {
        div class={"notice " (tone.class())} role="status" {
            (icon(match tone {
                Tone::Good => Icon::Check,
                Tone::Neutral | Tone::Info => Icon::Info,
                Tone::Warn | Tone::Bad => Icon::Alert,
            }))
            span { (text) }
        }
    }
}

/// One option of a `<select>`.
pub struct Choice<'a> {
    pub value: &'a str,
    pub label: &'a str,
}

/// A labelled `<select>` with a first option that means "any".
pub fn select(
    name: &str,
    label: &str,
    any: Option<&str>,
    choices: &[Choice<'_>],
    current: &str,
) -> Markup {
    html! {
        label.field {
            span { (label) }
            select name=(name) {
                @if let Some(any) = any { option value="" selected[current.is_empty()] { (any) } }
                @for c in choices {
                    option value=(c.value) selected[c.value == current] { (c.label) }
                }
            }
        }
    }
}

pub fn text_input(name: &str, label: &str, placeholder: &str, current: &str) -> Markup {
    html! {
        label.field {
            span { (label) }
            input type="search" name=(name) value=(current) placeholder=(placeholder)
                autocomplete="off" spellcheck="false";
        }
    }
}

pub fn date_input(name: &str, label: &str, current: &str) -> Markup {
    html! {
        label.field {
            span { (label) }
            input type="date" name=(name) value=(current);
        }
    }
}

/// A form that reloads its results as its fields change.
///
/// The form is its own trigger, so HTMX sends its fields with the GET. Typing
/// waits for a pause, a newer request replaces an older one, and the address
/// bar follows so that a filtered view can be shared and reloaded.
pub fn filter_form(action: &str, fields: Markup) -> Markup {
    html! {
        form.filters method="get" action=(action)
            hx-get=(action) hx-target="#results" hx-swap="innerHTML"
            hx-trigger="change, input changed delay:300ms, submit"
            hx-push-url="true" hx-sync="this:replace" hx-indicator="#results" {
            (fields)
            a.reset href=(action) { "Reset" }
        }
    }
}

/// The last row of a page of rows: when it scrolls into view it is replaced by
/// the next page, which ends with its own such row if more follows.
pub fn more_rows(next_url: &str, columns: usize) -> Markup {
    html! {
        tr.more hx-get=(next_url) hx-trigger="revealed" hx-target="this" hx-swap="outerHTML"
            hx-push-url="false" {
            td colspan=(columns) { span.spinner aria-hidden="true" {} " Loading more…" }
        }
    }
}
