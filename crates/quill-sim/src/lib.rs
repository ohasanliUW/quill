//! Quill simulator: a web UI that plays a fintech's backend against
//! quill-server's HTTP API, to show how deposits, card swipes, settlements,
//! loans and loan treasury settlements move money.
//!
//! It holds no ledger of its own. Every action is a batch of transfers sent to
//! `quill-server`, and every balance is read back from it.

pub mod card;
pub mod card_pages;
pub mod client;
pub mod codes;
pub mod pages;
pub mod world;

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use anyhow::Context;
use axum::{
    Form, Router,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::Parser;
use maud::Markup;
use tokio::{net::TcpListener, signal};
use tower_http::trace::TraceLayer;

use crate::{
    card::CardSim,
    client::Quill,
    pages::Tab,
    world::{Sim, parse_cents},
};

/// Simulator configuration. Every flag can be set from the environment.
#[derive(Debug, Parser)]
#[command(name = "quill-sim", version, about = "Quill simulator")]
pub struct Config {
    /// Address the simulator binds to. It has no login: keep it on loopback.
    #[arg(long, env = "QUILL_SIM_LISTEN_ADDR", default_value = "127.0.0.1:8082")]
    pub listen_addr: SocketAddr,

    /// Where quill-server listens.
    #[arg(long, env = "QUILL_URL", default_value = "http://127.0.0.1:8080")]
    pub quill_url: String,

    /// The program to simulate: `card-bnpl` (a loan-backed card) or
    /// `bnpl-debit` (out of date). It needs the accounts its YAML declares.
    #[arg(long, env = "QUILL_SIM_PROGRAM", default_value = "card-bnpl")]
    pub program: String,
}

const APP_CSS: &str = include_str!("../assets/app.css");
// htmx 4.0.0, shared with quill-admin. See assets/HTMX-LICENSE.
const HTMX_JS: &str = include_str!("../../quill-admin/assets/htmx.min.js");

#[derive(Clone)]
struct App {
    sim: Arc<Sim>,
}

pub fn router(sim: Arc<Sim>) -> Router {
    Router::new()
        .route("/", get(|s, h| page(s, h, Path("deposits".into()))))
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/assets/app.css",
            get(|| asset("text/css; charset=utf-8", APP_CSS)),
        )
        .route(
            "/assets/htmx.min.js",
            get(|| asset("text/javascript; charset=utf-8", HTMX_JS)),
        )
        .route("/do/{action}", post(act))
        .route("/{tab}", get(page))
        .layer(TraceLayer::new_for_http())
        .with_state(App { sim })
}

/// The card-bnpl simulation's routes.
pub fn card_router(sim: Arc<CardSim>) -> Router {
    Router::new()
        .route("/", get(|s, h| card_page(s, h, Path("events".into()))))
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/assets/app.css",
            get(|| asset("text/css; charset=utf-8", APP_CSS)),
        )
        .route(
            "/assets/htmx.min.js",
            get(|| asset("text/javascript; charset=utf-8", HTMX_JS)),
        )
        .route("/do/{action}", post(card_act))
        .route("/{tab}", get(card_page))
        .layer(TraceLayer::new_for_http())
        .with_state(CardApp { sim })
}

#[derive(Clone)]
struct CardApp {
    sim: Arc<CardSim>,
}

fn render_card(headers: &HeaderMap, tab: card_pages::Tab, snap: &card::Snapshot) -> Markup {
    if headers.get("hx-request").is_some_and(|v| v == "true") {
        card_pages::content(tab, snap)
    } else {
        card_pages::document(tab, snap)
    }
}

async fn card_page(
    State(app): State<CardApp>,
    headers: HeaderMap,
    Path(tab): Path<String>,
) -> Response {
    let Some(tab) = card_pages::Tab::from_slug(&tab) else {
        return (StatusCode::NOT_FOUND, "no such page").into_response();
    };
    render_card(&headers, tab, &app.sim.snapshot().await).into_response()
}

async fn card_act(
    State(app): State<CardApp>,
    headers: HeaderMap,
    Path(action): Path<String>,
    Form(f): Form<Fields>,
) -> Response {
    let tab = f
        .get("back")
        .and_then(|b| card_pages::Tab::from_slug(b))
        .unwrap_or(card_pages::Tab::Events);
    if let Err(e) = run_card(&app.sim, &action, &f).await {
        app.sim.reject(&action, format!("{e:#}")).await;
    }
    render_card(&headers, tab, &app.sim.snapshot().await).into_response()
}

/// Reads the form and plays the event.
async fn run_card(sim: &CardSim, action: &str, f: &Fields) -> anyhow::Result<()> {
    let text = |k: &str| f.get(k).map(|v| v.trim()).unwrap_or_default();
    let amount = || parse_cents(text("amount"));
    let index = |k: &str| {
        text(k)
            .parse::<usize>()
            .with_context(|| format!("choose a {k}"))
    };
    let purchase = || {
        text("n")
            .parse::<u32>()
            .context("n is not a purchase number")
    };
    match action {
        "loan-authorized" => {
            sim.loan_authorized(index("user")?, index("partner")?, amount()?)
                .await
        }
        "loan-cancelled" => sim.loan_cancelled(index("loan")?).await,
        "authorization" => {
            sim.authorization(index("loan")?, text("merchant").to_owned(), amount()?)
                .await
        }
        "clearing" => {
            sim.clearing(purchase()?, amount()?, text("last") == "1")
                .await
        }
        "reversal" => sim.reversal(purchase()?).await,
        "refund" => sim.refund(purchase()?, amount()?).await,
        "recover" => sim.recover(purchase()?).await,
        "write-off" => sim.write_off(purchase()?).await,
        "network-batch" => sim.network_batch().await,
        "treasury" => sim.treasury(index("loan")?).await,
        "bai2" => sim.bai2().await,
        other => anyhow::bail!("there is no event {other:?}"),
    }
    Ok(())
}

async fn asset(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        body,
    )
}

/// HTMX gets the content area; anything else gets a whole document.
fn render(headers: &HeaderMap, tab: Tab, snap: &world::Snapshot) -> Markup {
    if headers.get("hx-request").is_some_and(|v| v == "true") {
        pages::content(tab, snap)
    } else {
        pages::document(tab, snap)
    }
}

async fn page(State(app): State<App>, headers: HeaderMap, Path(tab): Path<String>) -> Response {
    let Some(tab) = Tab::from_slug(&tab) else {
        return (StatusCode::NOT_FOUND, "no such page").into_response();
    };
    render(&headers, tab, &app.sim.snapshot().await).into_response()
}

type Fields = HashMap<String, String>;

async fn act(
    State(app): State<App>,
    headers: HeaderMap,
    Path(action): Path<String>,
    Form(f): Form<Fields>,
) -> Response {
    let tab = f
        .get("back")
        .and_then(|b| Tab::from_slug(b))
        .unwrap_or(Tab::Deposits);
    if let Err(e) = run(&app.sim, &action, &f).await {
        app.sim.reject(&action, format!("{e:#}")).await;
    }
    render(&headers, tab, &app.sim.snapshot().await).into_response()
}

/// Reads the form and does the action. An error here is a bad form; what the
/// ledger refuses is recorded by the action itself.
async fn run(sim: &Sim, action: &str, f: &Fields) -> anyhow::Result<()> {
    let text = |k: &str| f.get(k).map(|v| v.trim()).unwrap_or_default();
    let amount = || parse_cents(text("amount"));
    let number = |k: &str| {
        text(k)
            .parse::<u32>()
            .with_context(|| format!("{k} is not a number"))
    };
    let user = || text("user").parse::<usize>().context("choose a customer");
    match action {
        "ach-deposit" => sim.ach_deposit(user()?, amount()?).await,
        "ach-settle" => sim.ach_settle(number("n")?).await,
        "swipe" => {
            let claim = text("claim")
                .parse()
                .map_err(|_| anyhow::anyhow!("choose an account to pay from"))?;
            sim.swipe(claim, text("merchant").to_owned(), amount()?)
                .await;
        }
        "clear" => sim.clear(number("n")?, amount()?).await,
        "reverse" => sim.reverse(number("n")?).await,
        "refund" => sim.refund(number("n")?, amount()?).await,
        "dispute" => sim.dispute(number("n")?, amount()?).await,
        "chargeback" => sim.chargeback(number("n")?).await,
        "net-settle" => sim.network_settlement().await,
        "receive-file" => sim.receive_file().await,
        "loan" => sim.loan_capture(user()?, amount()?).await,
        "downpayment" => sim.downpayment(text("loan"), amount()?).await,
        "downpayment-refund" => sim.downpayment_refund(text("loan"), amount()?).await,
        "loan-refund" => sim.loan_refund(text("loan")).await,
        "loan-adjust" => {
            sim.loan_adjustment(text("loan"), amount()?, text("direction") != "down")
                .await
        }
        "treasury" => {
            let amount = if text("amount").is_empty() {
                None
            } else {
                Some(amount()?)
            };
            sim.treasury_settlement(amount).await;
        }
        other => anyhow::bail!("there is no action {other:?}"),
    }
    Ok(())
}

pub async fn run_server(config: Config) -> anyhow::Result<()> {
    let quill = Quill::new(&config.quill_url, &config.program);
    let app = if config.program == "card-bnpl" {
        card_router(Arc::new(
            CardSim::start(quill)
                .await
                .context("starting the simulator")?,
        ))
    } else {
        router(Arc::new(
            Sim::start(quill).await.context("starting the simulator")?,
        ))
    };
    let listener = TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("binding {}", config.listen_addr))?;
    tracing::info!(addr = %config.listen_addr, quill = %config.quill_url, program = %config.program, "quill-sim listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
