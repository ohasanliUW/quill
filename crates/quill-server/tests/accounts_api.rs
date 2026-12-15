//! The accounts HTTP API against a real Postgres and an in-memory ledger.
//! Needs `DATABASE_URL` (`make up`); each test gets its own database.
#![allow(clippy::unwrap_used)] // tests

mod common;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use common::{FakeLedger, acme_spec, program_spec, register};
use http_body_util::BodyExt;
use quill_server::{accounts::AccountService, http::router, state::AppState};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

struct Api {
    app: Router,
    ledger: Arc<FakeLedger>,
    accounts: AccountService,
}

/// An API with one program, `acme-debit`, onboarded for every currency.
async fn api(pool: &PgPool) -> Api {
    let ledger = Arc::new(FakeLedger::up());
    let state = AppState::new(pool.clone(), ledger.clone());
    let accounts = state.accounts.clone();
    let program = register(pool, &acme_spec()).await;
    common::provision_all(&accounts, &program).await;
    let app = router(state, Duration::from_secs(5));
    Api {
        app,
        ledger,
        accounts,
    }
}

impl Api {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(path);
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let res = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.call("GET", path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.call("POST", path, Some(body)).await
    }

    async fn fbo(&self) -> String {
        let (status, body) = self
            .post("/v1/programs/acme-debit/accounts", fbo_body())
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_owned()
    }

    async fn claim(&self, fbo: &str, number: &str, external_ref: &str) -> String {
        let (status, body) = self
            .post(
                "/v1/programs/acme-debit/accounts",
                claim_body(fbo, number, external_ref),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_owned()
    }
}

fn fbo_body() -> Value {
    json!({
        "type": "fbo", "currency": "USD", "name": "assets:fbo:acme-bank:usd",
        "sponsor_bank": "Acme Bank", "bank_account_number": "123456",
        "account_holder_name": "Fintech Inc",
    })
}

fn claim_body(fbo: &str, number: &str, external_ref: &str) -> Value {
    json!({
        "type": "customer_claim", "currency": "USD", "account_number": number,
        "external_ref": external_ref, "custodial_account_id": fbo,
    })
}

fn account_id(id: &str) -> quill_sdk::AccountId {
    id.parse().unwrap()
}

#[sqlx::test]
async fn opens_each_kind_of_account_and_returns_its_details(pool: PgPool) {
    let api = api(&pool).await;

    let (status, body) = api
        .post("/v1/programs/acme-debit/accounts", fbo_body())
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["type"], "fbo");
    assert_eq!(body["kind"], "liability");
    assert_eq!(body["status"], "active");
    assert_eq!(
        body["details"]["internal"]["name"],
        "assets:fbo:acme-bank:usd"
    );
    assert_eq!(
        body["details"]["internal"]["custodial"]["sponsor_bank"],
        "Acme Bank"
    );
    // Ledger internals stay inside.
    assert!(body.get("tb_code").is_none() && body.get("tb_flags").is_none());
    let fbo = body["id"].as_str().unwrap();

    let (status, body) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            claim_body(fbo, "BO-1", "cust_1"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["type"], "customer_claim");
    assert_eq!(body["kind"], "liability");
    assert_eq!(body["details"]["customer"]["external_ref"], "cust_1");
    assert_eq!(body["details"]["customer"]["custodial_account_id"], fbo);

    let (status, body) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            json!({"type": "revenue", "currency": "USD", "name": "revenue:fees:usd",
                   "description": "Card fees"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["details"]["internal"]["description"], "Card fees");
    assert!(body["details"]["internal"]["custodial"].is_null());
}

#[sqlx::test]
async fn open_while_the_ledger_is_down_is_accepted_and_left_pending(pool: PgPool) {
    let api = api(&pool).await;
    api.ledger.set_down(true);
    let (status, body) = api
        .post("/v1/programs/acme-debit/accounts", fbo_body())
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["status"], "pending");
    assert!(body["activated_at"].is_null());
}

#[sqlx::test]
async fn repeating_an_open_returns_the_same_account(pool: PgPool) {
    let api = api(&pool).await;
    let fbo = api.fbo().await;
    let first = api.claim(&fbo, "BO-1", "cust_1").await;

    let (status, body) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            claim_body(&fbo, "BO-1", "cust_1"),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], first.as_str());

    let (status, body) = api
        .post("/v1/programs/acme-debit/accounts", fbo_body())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], fbo.as_str());
}

#[sqlx::test]
async fn repeating_an_open_after_an_outage_finishes_it(pool: PgPool) {
    let api = api(&pool).await;
    api.ledger.set_down(true);
    let (_, first) = api
        .post("/v1/programs/acme-debit/accounts", fbo_body())
        .await;
    assert_eq!(first["status"], "pending");

    api.ledger.set_down(false);
    let (status, body) = api
        .post("/v1/programs/acme-debit/accounts", fbo_body())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], first["id"]);
    assert_eq!(body["status"], "active");
}

#[sqlx::test]
async fn the_same_key_with_a_different_body_is_a_conflict(pool: PgPool) {
    let api = api(&pool).await;
    let fbo = api.fbo().await;
    api.claim(&fbo, "BO-1", "cust_1").await;

    let (status, body) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            claim_body(&fbo, "BO-1", "someone_else"),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "conflict");

    let mut other_bank = fbo_body();
    other_bank["sponsor_bank"] = json!("Other Bank");
    let (status, _) = api
        .post("/v1/programs/acme-debit/accounts", other_bank)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[sqlx::test]
async fn bad_requests_get_the_json_error_body(pool: PgPool) {
    let api = api(&pool).await;
    let fbo = api.fbo().await;

    for (name, body) in [
        (
            "control",
            json!({"type": "control", "currency": "USD", "name": "x"}),
        ),
        (
            "unknown currency",
            json!({"type": "revenue", "currency": "XXX", "name": "x"}),
        ),
        (
            "blank name",
            json!({"type": "revenue", "currency": "USD", "name": " "}),
        ),
        (
            "claim in the wrong currency",
            json!({"type": "customer_claim", "currency": "EUR", "account_number": "BO-9",
                   "external_ref": "c", "custodial_account_id": fbo}),
        ),
        (
            "claim against a missing deposit",
            claim_body("00000000-0000-0000-0000-000000000009", "BO-8", "c"),
        ),
    ] {
        let (status, res) = api.post("/v1/programs/acme-debit/accounts", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {res}");
        assert_eq!(res["error"]["code"], "bad_request", "{name}");
    }

    let (status, res) = api.get("/v1/programs/acme-debit/accounts/not-a-uuid").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(res["error"]["code"], "bad_request");

    let (status, res) = api.get("/v1/programs/acme-debit/accounts?limit=abc").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(res["error"]["code"], "bad_request");
}

#[sqlx::test]
async fn gets_an_account_and_reports_unknown_ids_as_not_found(pool: PgPool) {
    let api = api(&pool).await;
    let fbo = api.fbo().await;

    let (status, body) = api
        .get(&format!("/v1/programs/acme-debit/accounts/{fbo}"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], fbo.as_str());

    let (status, body) = api
        .get("/v1/programs/acme-debit/accounts/00000000-0000-0000-0000-000000000001")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

#[sqlx::test]
async fn lists_with_filters_and_walks_pages_in_creation_order(pool: PgPool) {
    let api = api(&pool).await;
    let fbo = api.fbo().await;
    let a = api.claim(&fbo, "BO-1", "cust_1").await;
    let b = api.claim(&fbo, "BO-2", "cust_1").await;
    let c = api.claim(&fbo, "BO-3", "cust_2").await;

    let (_, body) = api
        .get("/v1/programs/acme-debit/accounts?external_ref=cust_1")
        .await;
    let ids: Vec<_> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, [a.clone(), b.clone()]);
    assert!(body["next_cursor"].is_null());

    let (_, body) = api
        .get("/v1/programs/acme-debit/accounts?account_number=BO-3")
        .await;
    assert_eq!(body["data"][0]["id"], c.as_str());

    let (_, body) = api.get("/v1/programs/acme-debit/accounts?type=fbo").await;
    assert_eq!(body["data"].as_array().unwrap().len(), 1);

    let (_, body) = api
        .get(&format!(
            "/v1/programs/acme-debit/accounts?custodial_account_id={fbo}&status=active"
        ))
        .await;
    assert_eq!(body["data"].as_array().unwrap().len(), 3);

    // Walk every account one at a time: each appears once, oldest first.
    let mut seen = Vec::new();
    let mut path = "/v1/programs/acme-debit/accounts?type=customer_claim&limit=1".to_owned();
    loop {
        let (status, body) = api.get(&path).await;
        assert_eq!(status, StatusCode::OK);
        seen.push(body["data"][0]["id"].as_str().unwrap().to_owned());
        match body["next_cursor"].as_str() {
            Some(cursor) => {
                path = format!(
                    "/v1/programs/acme-debit/accounts?type=customer_claim&limit=1&after={cursor}"
                );
            }
            None => break,
        }
    }
    assert_eq!(seen, [a, b, c]);
}

#[sqlx::test]
async fn freeze_unfreeze_and_close_a_claim_and_list_the_changes(pool: PgPool) {
    let api = api(&pool).await;
    let fbo = api.fbo().await;
    let claim = api.claim(&fbo, "BO-1", "cust_1").await;

    let (status, body) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{claim}/freeze"),
            json!({"reason": "fraud review"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enforced"], true);
    assert_eq!(body["account"]["status"], "frozen");
    assert!(api.ledger.is_closed(account_id(&claim)));

    let (status, body) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{claim}/unfreeze"),
            json!({"reason": "cleared"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["account"]["status"], "active");

    let (status, body) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{claim}/close"),
            json!({"sweep_to": fbo, "reason": "customer left"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["account"]["status"], "closed");

    let (status, body) = api
        .get(&format!(
            "/v1/programs/acme-debit/accounts/{claim}/status-changes"
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    let steps: Vec<_> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["from_status"].as_str().unwrap(),
                c["to_status"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("active", "frozen"),
            ("frozen", "active"),
            ("active", "closed")
        ]
    );
    assert_eq!(body[0]["reason"], "fraud review");
    assert!(!body[0]["synced_at"].is_null());
    assert!(body[0].get("tb_transfer_id").is_none());
}

#[sqlx::test]
async fn a_change_the_ledger_has_not_confirmed_is_accepted_not_ok(pool: PgPool) {
    let api = api(&pool).await;
    let fbo = api.fbo().await;
    let claim = api.claim(&fbo, "BO-1", "cust_1").await;

    api.ledger.set_down(true);
    let (status, body) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{claim}/freeze"),
            json!({"reason": "x"}),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["enforced"], false);
    assert_eq!(body["account"]["status"], "frozen");

    // Until the ledger confirms it, no second change may overtake the first.
    let (status, body) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{claim}/unfreeze"),
            json!({"reason": "y"}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "conflict");
}

#[sqlx::test]
async fn only_claims_can_be_frozen_or_closed(pool: PgPool) {
    let api = api(&pool).await;
    let fbo = api.fbo().await;
    let (_, revenue) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            json!({"type": "revenue", "currency": "USD", "name": "revenue:fees:usd"}),
        )
        .await;
    let revenue = revenue["id"].as_str().unwrap().to_owned();

    let (status, _) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{fbo}/freeze"),
            json!({"reason": "x"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{fbo}/close"),
            json!({"sweep_to": revenue, "reason": "x"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("claims")
    );
}

#[sqlx::test]
async fn balance_reads_the_ledger_on_each_accounts_normal_side(pool: PgPool) {
    let api = api(&pool).await;
    let fbo = api.fbo().await;
    let claim = api.claim(&fbo, "BO-1", "cust_1").await;

    // A claim grows with credits: 1000 in, 300 out, 200 reserved by a hold.
    api.ledger
        .set_balances(account_id(&claim), 300, 1000, 200, 0);
    let (status, body) = api
        .get(&format!("/v1/programs/acme-debit/accounts/{claim}/balance"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["currency"], "USD");
    assert_eq!(body["credits_posted"], "1000");
    assert_eq!(body["balance"], "700");
    assert_eq!(body["available"], "500");

    // The deposit behind it grows with credits too, and mirrors the claims.
    api.ledger.set_balances(account_id(&fbo), 300, 1000, 50, 0);
    let (_, body) = api
        .get(&format!("/v1/programs/acme-debit/accounts/{fbo}/balance"))
        .await;
    assert_eq!(body["balance"], "700");
    assert_eq!(body["available"], "650");

    // Frozen accounts keep their balance.
    api.post(
        &format!("/v1/programs/acme-debit/accounts/{claim}/freeze"),
        json!({"reason": "x"}),
    )
    .await;
    let (status, body) = api
        .get(&format!("/v1/programs/acme-debit/accounts/{claim}/balance"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["balance"], "700");
}

#[sqlx::test]
async fn balance_can_be_negative_where_the_account_may_run_negative(pool: PgPool) {
    let api = api(&pool).await;
    let (_, suspense) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            json!({"type": "suspense", "currency": "USD", "name": "assets:suspense:usd"}),
        )
        .await;
    let id = suspense["id"].as_str().unwrap();
    api.ledger.set_balances(account_id(id), 100, 250, 0, 0);
    let (_, body) = api
        .get(&format!("/v1/programs/acme-debit/accounts/{id}/balance"))
        .await;
    assert_eq!(body["balance"], "-150");
}

#[sqlx::test]
async fn balance_of_an_account_the_ledger_lacks_is_not_found(pool: PgPool) {
    let api = api(&pool).await;
    api.ledger.set_down(true);
    let (_, pending) = api
        .post("/v1/programs/acme-debit/accounts", fbo_body())
        .await;
    api.ledger.set_down(false);
    let id = pending["id"].as_str().unwrap();

    let (status, body) = api
        .get(&format!("/v1/programs/acme-debit/accounts/{id}/balance"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");

    api.ledger.set_down(true);
    let (status, _) = api
        .get(&format!("/v1/programs/acme-debit/accounts/{id}/balance"))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[sqlx::test]
async fn internal_accounts_say_whether_they_are_physical_program_accounts(pool: PgPool) {
    let api = api(&pool).await;
    let path = "/v1/programs/acme-debit/accounts";

    // Only a book of ours unless said otherwise.
    let (status, body) = api
        .post(
            path,
            json!({"type": "revenue", "currency": "USD", "name": "revenue:fees:usd"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["details"]["internal"]["is_program_account"], false);

    // A reserve the bank also holds.
    let reserve = json!({"type": "reserve", "currency": "USD", "name": "assets:reserve:usd",
                         "is_program_account": true});
    let (status, body) = api.post(path, reserve.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["details"]["internal"]["is_program_account"], true);
    let id = body["id"].clone();

    // Repeating it is a replay; flipping the flag is a different account under the same name.
    let (status, body) = api.post(path, reserve).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], id);
    let flipped = json!({"type": "reserve", "currency": "USD", "name": "assets:reserve:usd"});
    let (status, _) = api.post(path, flipped).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // An FBO is the deposit at the bank, so it is always a program account.
    let fbo = api.fbo().await;
    let (_, body) = api.get(&format!("{path}/{fbo}")).await;
    assert_eq!(body["details"]["internal"]["is_program_account"], true);
    let mut claimed = fbo_body();
    claimed["is_program_account"] = json!(true);
    let (status, _) = api.post(path, claimed).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[sqlx::test]
async fn a_liability_account_grows_with_credits(pool: PgPool) {
    let api = api(&pool).await;
    let path = "/v1/programs/acme-debit/accounts";
    let (status, body) = api
        .post(
            path,
            json!({"type": "liability", "currency": "USD", "name": "liabilities:network-payable:usd"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["type"], "liability");
    assert_eq!(body["kind"], "liability");
    let id = body["id"].as_str().unwrap();

    // 700 owed to the network, 200 of it already paid.
    api.ledger.set_balances(account_id(id), 200, 700, 0, 0);
    let (_, body) = api.get(&format!("{path}/{id}/balance")).await;
    assert_eq!(body["balance"], "500");
}

const OTHER: &str = "/v1/programs/other-credit/accounts";

/// A second program, `other-credit`, next to `acme-debit`.
async fn with_other_program(pool: &PgPool) -> Api {
    let api = api(pool).await;
    let other = register(pool, &program_spec("other-credit")).await;
    common::provision_all(&api.accounts, &other).await;
    api
}

fn other_fbo_body() -> Value {
    let mut body = fbo_body();
    // The bank account is a fact about the world: two programs cannot share one.
    body["bank_account_number"] = json!("654321");
    body
}

#[sqlx::test]
async fn each_program_and_currency_is_on_its_own_ledger(pool: PgPool) {
    let api = with_other_program(&pool).await;
    let ledger_of = |id: &str| api.ledger.account(account_id(id)).unwrap().ledger;

    let (_, body) = {
        let fbo = api.fbo().await;
        api.get(&format!("/v1/programs/acme-debit/accounts/{fbo}"))
            .await
    };
    assert_eq!(body["program_id"], "acme-debit");
    let acme_usd = ledger_of(body["id"].as_str().unwrap());

    let (_, theirs) = api.post(OTHER, other_fbo_body()).await;
    let other_usd = ledger_of(theirs["id"].as_str().unwrap());

    let (_, eur) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            json!({"type": "revenue", "currency": "EUR", "name": "revenue:fees:eur"}),
        )
        .await;
    let acme_eur = ledger_of(eur["id"].as_str().unwrap());

    // TigerBeetle refuses a transfer across ledgers, so no two of these can mix.
    let all = [acme_usd, other_usd, acme_eur];
    assert_eq!(
        all.iter().collect::<std::collections::HashSet<_>>().len(),
        3,
        "{all:?}"
    );

    // The control account that serves a ledger is on that ledger, and the API
    // never shows it: not in a list, not by id, not its balance.
    let control: (uuid::Uuid, i32) = sqlx::query_as(
        "SELECT id, tb_ledger FROM accounts \
         WHERE type = 'control' AND program_id = 'acme-debit' AND currency = 'USD'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(control.1.unsigned_abs(), acme_usd);
    let control_id = quill_sdk::AccountId::from_uuid(control.0).to_string();
    let base = "/v1/programs/acme-debit/accounts";
    assert_eq!(
        api.get(&format!("{base}/{control_id}")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api.get(&format!("{base}/{control_id}/balance")).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, listed) = api.get(base).await;
    assert!(
        listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["id"] != control_id.as_str() && a["type"] != "control")
    );
}

#[sqlx::test]
async fn programs_are_listed_and_fetched_and_unknown_ones_are_not_found(pool: PgPool) {
    let api = with_other_program(&pool).await;

    let (status, body) = api.get("/v1/programs").await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<_> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["program_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["acme-debit", "other-credit"]);

    let (status, body) = api.get("/v1/programs/acme-debit").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("bank_id").is_none() && body.get("partner_id").is_none());
    assert_eq!(body["processor"], "marqeta");

    for path in [
        "/v1/programs/nope",
        "/v1/programs/nope/accounts",
        "/v1/programs/nope/accounts/00000000-0000-0000-0000-000000000001",
    ] {
        let (status, body) = api.get(path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body["error"]["code"], "not_found", "{path}");
    }
    let (status, _) = api
        .post(
            "/v1/programs/nope/accounts",
            json!({"type": "revenue", "currency": "USD", "name": "r"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = api.get("/v1/programs/Not_A_Program").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "bad_request");
}

#[sqlx::test]
async fn a_program_cannot_see_or_touch_another_programs_accounts(pool: PgPool) {
    let api = with_other_program(&pool).await;
    let fbo = api.fbo().await;
    let claim = api.claim(&fbo, "BO-1", "cust_1").await;
    api.ledger.set_balances(account_id(&claim), 0, 500, 0, 0);

    // The account is really there, and visible in its own program.
    let own = format!("/v1/programs/acme-debit/accounts/{claim}/balance");
    assert_eq!(api.get(&own).await.1["balance"], "500");

    for path in [
        format!("{OTHER}/{claim}"),
        format!("{OTHER}/{claim}/balance"),
        format!("{OTHER}/{claim}/status-changes"),
    ] {
        let (status, body) = api.get(&path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body["error"]["code"], "not_found", "{path}");
    }
    for action in ["freeze", "unfreeze"] {
        let (status, _) = api
            .post(&format!("{OTHER}/{claim}/{action}"), json!({"reason": "x"}))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}");
    }
    let (status, _) = api
        .post(
            &format!("{OTHER}/{claim}/close"),
            json!({"sweep_to": fbo, "reason": "x"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!api.ledger.is_closed(account_id(&claim)));

    let (_, body) = api.get(OTHER).await;
    assert!(body["data"].as_array().unwrap().is_empty());
    let (_, body) = api.get(&format!("{OTHER}?external_ref=cust_1")).await;
    assert!(body["data"].as_array().unwrap().is_empty());
}

#[sqlx::test]
async fn programs_cannot_reach_across_for_a_deposit_or_a_sweep_destination(pool: PgPool) {
    let api = with_other_program(&pool).await;
    let fbo = api.fbo().await;
    let claim = api.claim(&fbo, "BO-1", "cust_1").await;
    let (status, other_fbo) = api.post(OTHER, other_fbo_body()).await;
    assert_eq!(status, StatusCode::CREATED, "{other_fbo}");
    let other_fbo = other_fbo["id"].as_str().unwrap();

    // A claim is against an FBO of its own program.
    let (status, body) = api.post(OTHER, claim_body(&fbo, "BO-2", "cust_2")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // And its balance is swept to an account of its own program.
    let (status, _) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{claim}/close"),
            json!({"sweep_to": other_fbo, "reason": "x"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!api.ledger.is_closed(account_id(&claim)));
}

#[sqlx::test]
async fn names_and_account_numbers_are_unique_within_a_program_only(pool: PgPool) {
    let api = with_other_program(&pool).await;
    let fbo = api.fbo().await;
    api.claim(&fbo, "BO-1", "cust_1").await;

    // The same names and numbers in another program are other accounts.
    let (status, other_fbo) = api.post(OTHER, other_fbo_body()).await;
    assert_eq!(status, StatusCode::CREATED, "{other_fbo}");
    let (status, body) = api
        .post(
            OTHER,
            claim_body(other_fbo["id"].as_str().unwrap(), "BO-1", "cust_1"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = api
        .post(
            OTHER,
            json!({"type": "revenue", "currency": "USD", "name": "revenue:fees:usd"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            json!({"type": "revenue", "currency": "USD", "name": "revenue:fees:usd"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    // But one bank account cannot back two deposits, in any program.
    let (status, _) = api.post(OTHER, fbo_body()).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// The same API over a real TigerBeetle (`make up`): checks that the account
/// code the server writes is what a balance read maps back to a type, and that
/// a freeze through HTTP leaves the balance readable.
/// `cargo test -p quill-server --test accounts_api -- --ignored`
#[sqlx::test]
#[ignore = "needs TigerBeetle"]
async fn open_balance_and_freeze_over_a_real_ledger(pool: PgPool) {
    let addresses =
        vec![std::env::var("TIGERBEETLE_ADDRESSES").unwrap_or_else(|_| "127.0.0.1:3000".into())];
    let ledger = Arc::new(
        quill_server::tigerbeetle::TigerBeetleLedger::connect(
            0,
            &addresses,
            Duration::from_secs(10),
        )
        .unwrap(),
    );
    let state = AppState::new(pool.clone(), ledger);
    let accounts = state.accounts.clone();
    let program = register(&pool, &acme_spec()).await;
    common::provision_all(&accounts, &program).await;
    let app = router(state, Duration::from_secs(10));
    let api = Api {
        app,
        ledger: Arc::new(FakeLedger::up()),
        accounts,
    };

    let fbo = api.fbo().await;
    let claim = api.claim(&fbo, "BO-1", "cust_1").await;

    let (status, body) = api
        .get(&format!("/v1/programs/acme-debit/accounts/{claim}/balance"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["currency"], "USD");
    assert_eq!(body["balance"], "0");

    let (status, body) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{claim}/freeze"),
            json!({"reason": "x"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enforced"], true);

    let (status, body) = api
        .get(&format!("/v1/programs/acme-debit/accounts/{claim}/balance"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["balance"], "0");

    let (status, _) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{claim}/unfreeze"),
            json!({"reason": "x"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}
