//! Reconciliation: announced, not built.

use axum::extract::{Path, State};
use maud::html;

use super::load_program;
use crate::{
    Admin,
    error::AdminError,
    ui::{
        Nav, Page, Reply,
        icons::{Icon, icon},
    },
};

pub async fn page(
    State(admin): State<Admin>,
    Path(name): Path<String>,
) -> Result<Reply, AdminError> {
    load_program(&admin, &name).await?;
    let planned = [
        (
            Icon::Balances,
            "Ledger against the bank",
            "Compare the FBO deposit's ledger balance with the sponsor bank's statement, and see the difference.",
        ),
        (
            Icon::Transfers,
            "Ledger against the processor",
            "Match settlement files from the card processor or network with the transfers that should explain them.",
        ),
        (
            Icon::Alert,
            "Breaks and suspense",
            "A queue of what does not match, with the suspense accounts that hold it, so each break gets an owner.",
        ),
    ];
    let body = html! {
        div.soon {
            span.soon-mark { (icon(Icon::Reconcile)) }
            span.badge { "Coming soon" }
            h1 { "Reconciliation" }
            p {
                "Proving that the ledger, the bank and the processor agree. "
                "It is not built yet; this is what it will cover."
            }
        }
        div.features {
            @for (glyph, title, text) in planned {
                section.card.feature {
                    (icon(glyph))
                    h2 { (title) }
                    p { (text) }
                }
            }
        }
    };
    Ok(Reply::Page(Page::new(
        "Reconciliation",
        Nav::Reconciliation,
        body,
    )))
}
