//! The landing page of a program: what it holds and whether anything needs a look.

use axum::extract::{Path, State};
use maud::html;
use quill_sdk::AccountStatus;

use super::{accounts::change_rows, load_program};
use crate::{
    Admin,
    error::AdminError,
    queries,
    ui::{
        Nav, Page, Reply,
        components::{Stat, Tone, empty_state, page_header, pill, stat_grid, type_label},
        fmt,
    },
};

pub async fn overview(
    State(admin): State<Admin>,
    Path(name): Path<String>,
) -> Result<Reply, AdminError> {
    let program = load_program(&admin, &name).await?;
    let (counts, ledgers, recent, postgres, ledger) = tokio::join!(
        queries::counts(&admin.app.db, &program.id),
        queries::ledgers(&admin.app.db, &program.id),
        queries::status_changes(&admin.app.db, &program.id, false, None, None, 5),
        sqlx::query("SELECT 1").execute(&admin.app.db),
        admin.app.ledger.ping(),
    );
    let (counts, ledgers, recent) = (counts?, ledgers?, recent?);

    let stats = [
        Stat {
            label: "Accounts",
            value: counts.total().to_string(),
            hint: "Excluding the server's control accounts",
            tone: Tone::Neutral,
        },
        Stat {
            label: "Active",
            value: counts.with_status(AccountStatus::Active).to_string(),
            hint: "Can transact",
            tone: Tone::Good,
        },
        Stat {
            label: "Frozen",
            value: counts.with_status(AccountStatus::Frozen).to_string(),
            hint: "Blocked in the ledger",
            tone: Tone::Neutral,
        },
        Stat {
            label: "Stuck opening",
            value: counts.stuck_pending.to_string(),
            hint: "Pending for over a minute",
            tone: if counts.stuck_pending > 0 {
                Tone::Bad
            } else {
                Tone::Good
            },
        },
        Stat {
            label: "Unconfirmed changes",
            value: counts.unconfirmed_changes.to_string(),
            hint: "Freezes and closures the ledger has not confirmed",
            tone: if counts.unconfirmed_changes > 0 {
                Tone::Warn
            } else {
                Tone::Good
            },
        },
    ];
    let p = program.id.as_str();
    let body = html! {
        (page_header(
            &format!("{} overview", program.id),
            &format!("Processor: {:?}. Registered {}.", program.processor, fmt::datetime(&program.created_at))))
        (stat_grid(&stats))
        div.cols {
            section.card {
                h2 { "Accounts by type" }
                @if counts.by_type.is_empty() {
                    (empty_state("No accounts yet", "Accounts are opened through the API or a program file."))
                } @else {
                    table.compact { tbody {
                        @for (t, n) in &counts.by_type {
                            tr { td { (type_label(*t)) } td.num { (n) } }
                        }
                    } }
                }
            }
            section.card {
                h2 { "Ledgers" }
                @if ledgers.is_empty() {
                    p.muted { "No currency is declared for this program." }
                } @else {
                    table.compact { tbody {
                        @for l in &ledgers {
                            tr {
                                td { (l.name) " · " (l.currency.code()) " " span.muted { (l.currency.name()) } }
                                td.num { "ledger " (l.id) }
                            }
                        }
                    } }
                }
                h2.spaced { "Stores" }
                div.chips {
                    @if postgres.is_ok() { (pill(Tone::Good, "Postgres reachable")) }
                    @else { (pill(Tone::Bad, "Postgres unreachable")) }
                    @if ledger.is_ok() { (pill(Tone::Good, "TigerBeetle reachable")) }
                    @else { (pill(Tone::Bad, "TigerBeetle unreachable")) }
                }
            }
        }
        section.card {
            h2 { "Latest status changes" }
            @if recent.is_empty() {
                p.muted { "No account has been frozen or closed." }
            } @else {
                div.table-wrap { table {
                    thead { tr {
                        th { "Requested" } th { "Account" } th { "Change" } th { "Reason" }
                        th { "Ledger" } th { "Swept to" }
                    } }
                    tbody { (change_rows(p, &recent, None)) }
                } }
                p.more { a href=(Nav::Changes.href(p)) { "All freezes & closures →" } }
            }
        }
    };
    Ok(Reply::Page(Page::new("Overview", Nav::Overview, body)))
}
