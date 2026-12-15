//! The transfers HTTP API against a real Postgres and an in-memory ledger.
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
use quill_sdk::TransferId;
use quill_server::{http::router, state::AppState};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const TOKEN: &str = "198d1132-b34e-4445-a5ca-2e0fe4a55e26";
const OTHER_TOKEN: &str = "5a1c0d34-0000-4000-8000-00000000beef";

struct Api {
    app: Router,
    fbo: String,
    /// A neutral account the claim's transfers are made against. The FBO is
    /// credit-normal and cannot be debited past its credits, like the claim.
    src: String,
    claim: String,
}

fn id() -> String {
    TransferId::generate().to_string()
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
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.call("GET", path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.call("POST", path, Some(body)).await
    }

    /// Posts the transfers and returns the answers, which must be a 200.
    async fn send(&self, transfers: Vec<Value>) -> Vec<Value> {
        let (status, body) = self.try_send(transfers).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["results"].as_array().unwrap().clone()
    }

    async fn try_send(&self, transfers: Vec<Value>) -> (StatusCode, Value) {
        self.post(
            "/v1/programs/acme-debit/transfers",
            json!({"currency": "USD", "transfers": transfers}),
        )
        .await
    }

    /// Posts the transfers to any program, whatever the answer.
    async fn send_to(&self, program: &str, transfers: Vec<Value>) -> (StatusCode, Value) {
        self.post(
            &format!("/v1/programs/{program}/transfers"),
            json!({"currency": "USD", "transfers": transfers}),
        )
        .await
    }

    /// `(balance, available)` of an account of any program.
    async fn balance_in(&self, program: &str, account: &str) -> (String, String) {
        let (status, body) = self
            .get(&format!(
                "/v1/programs/{program}/accounts/{account}/balance"
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        (
            body["balance"].as_str().unwrap().to_owned(),
            body["available"].as_str().unwrap().to_owned(),
        )
    }

    async fn fund(&self, cents: u128) {
        let results = self
            .send(vec![self.single(&self.src, &self.claim, cents)])
            .await;
        assert_eq!(results[0]["status"], "created", "{results:?}");
    }

    fn single(&self, debit: &str, credit: &str, cents: u128) -> Value {
        json!({
            "type": "single", "id": id(), "debit": debit, "credit": credit,
            "amount": cents.to_string(), "code": 7,
        })
    }

    /// A hold on the claim, carrying `user_data_128`.
    fn hold(&self, hold_id: &str, cents: u128, user_data_128: &str) -> Value {
        json!({
            "type": "pending", "id": hold_id, "debit": self.claim, "credit": self.src,
            "amount": cents.to_string(), "code": 7,
            "user_data_128": user_data_128, "timeout_secs": 0,
        })
    }

    /// A partial post that keeps the rest held under a new id.
    fn clear(&self, pending_id: &str, cents: u128, next_id: &str) -> Value {
        json!({
            "type": "post", "id": id(), "pending_id": pending_id,
            "amount": cents.to_string(),
            "finalize": false, "next_id": next_id, "timeout_secs": 0,
        })
    }

    async fn open_hold(&self, user_data_128: &str) -> Value {
        let (status, body) = self
            .get(&format!(
                "/v1/programs/acme-debit/transfers/active-pending?currency=USD&user_data_128={user_data_128}"
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// `(balance, available)` of the claim, in cents.
    async fn claim_balance(&self) -> (String, String) {
        let (status, body) = self
            .get(&format!(
                "/v1/programs/acme-debit/accounts/{}/balance",
                self.claim
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        (
            body["balance"].as_str().unwrap().to_owned(),
            body["available"].as_str().unwrap().to_owned(),
        )
    }
}

async fn api(pool: &PgPool) -> Api {
    let state = AppState::new(pool.clone(), Arc::new(FakeLedger::up()));
    let accounts = state.accounts.clone();
    let program = register(pool, &acme_spec()).await;
    common::provision_all(&accounts, &program).await;
    // A second program on the same ledger, for the tests of tenancy.
    let other = register(pool, &program_spec("other-credit")).await;
    common::provision_all(&accounts, &other).await;
    let mut api = Api {
        app: router(state, Duration::from_secs(5)),
        fbo: String::new(),
        src: String::new(),
        claim: String::new(),
    };
    let (status, fbo) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            json!({
                "type": "fbo", "currency": "USD", "name": "assets:fbo:acme-bank:usd",
                "sponsor_bank": "Acme Bank", "bank_account_number": "123456",
                "account_holder_name": "Fintech Inc",
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{fbo}");
    api.fbo = fbo["id"].as_str().unwrap().to_owned();
    let (status, src) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            json!({"type": "settlement", "currency": "USD", "name": "assets:counterpart:usd"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{src}");
    api.src = src["id"].as_str().unwrap().to_owned();
    let (status, claim) = api
        .post(
            "/v1/programs/acme-debit/accounts",
            json!({
                "type": "customer_claim", "currency": "USD", "account_number": "BO-1",
                "external_ref": "cust_1", "custodial_account_id": api.fbo,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{claim}");
    api.claim = claim["id"].as_str().unwrap().to_owned();
    api
}

fn statuses(results: &[Value]) -> Vec<&str> {
    results
        .iter()
        .map(|r| r["status"].as_str().unwrap())
        .collect()
}

fn codes(results: &[Value]) -> Vec<&str> {
    results
        .iter()
        .map(|r| r["rejection"]["code"].as_str().unwrap_or("-"))
        .collect()
}

#[sqlx::test]
async fn an_authorization_cleared_in_parts_keeps_one_open_hold(pool: PgPool) {
    let api = api(&pool).await;
    api.fund(50_000).await;

    // A $100.00 authorization, carrying its token as user_data_128.
    let auth = id();
    let results = api.send(vec![api.hold(&auth, 10_000, TOKEN)]).await;
    assert_eq!(statuses(&results), ["created"]);
    assert!(
        results[0]["timestamp"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .is_ok()
    );
    assert_eq!(api.claim_balance().await, ("50000".into(), "40000".into()));
    assert_eq!(api.open_hold(TOKEN).await["id"], auth);

    // Two clearings that keep the rest held. The hold changes id each time.
    let mut hold = auth;
    for (cents, balance) in [(4_000, "46000"), (2_000, "44000")] {
        let next = id();
        let results = api.send(vec![api.clear(&hold, cents, &next)]).await;
        assert_eq!(statuses(&results), ["created"]);
        let open = api.open_hold(TOKEN).await;
        assert_eq!(open["id"], next);
        assert_eq!(open["user_data_128"], TOKEN);
        assert_eq!(open["flags"]["pending"], true);
        assert_eq!(api.claim_balance().await, (balance.into(), "40000".into()));
        hold = next;
    }

    // The last clearing takes what is left, so there is nothing to hold.
    let last = json!({
        "type": "post", "id": id(), "pending_id": hold, "amount": "4000",
        "finalize": false, "next_id": id(), "timeout_secs": 0,
    });
    api.send(vec![last]).await;
    assert_eq!(api.claim_balance().await, ("40000".into(), "40000".into()));
    let (status, body) = api
        .get(&format!(
            "/v1/programs/acme-debit/transfers/active-pending?currency=USD&user_data_128={TOKEN}"
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "not_found");
}

#[sqlx::test]
async fn purchases_hold_their_own_and_an_increment_replaces_only_its_own(pool: PgPool) {
    let api = api(&pool).await;
    api.fund(50_000).await;

    let (a, b) = (id(), id());
    api.send(vec![api.hold(&a, 10_000, TOKEN)]).await;
    api.send(vec![api.hold(&b, 2_500, OTHER_TOKEN)]).await;
    assert_eq!(api.claim_balance().await, ("50000".into(), "37500".into()));
    assert_eq!(api.open_hold(TOKEN).await["id"], a);
    assert_eq!(api.open_hold(OTHER_TOKEN).await["id"], b);

    // An increment to a new total of $130.00 replaces the first hold only.
    let replacement = id();
    let replace = json!({
        "type": "replace", "id": id(), "pending_id": a, "next_id": replacement,
        "amount": "13000", "timeout_secs": 0,
    });
    let results = api.send(vec![replace]).await;
    assert_eq!(statuses(&results), ["created"]);
    assert_eq!(api.open_hold(TOKEN).await["id"], replacement);
    assert_eq!(api.open_hold(OTHER_TOKEN).await["id"], b);
    assert_eq!(api.claim_balance().await, ("50000".into(), "34500".into()));

    // A total the claim cannot cover leaves the old hold in place.
    let too_much = json!({
        "type": "replace", "id": id(), "pending_id": replacement, "next_id": id(),
        "amount": "9000000", "timeout_secs": 0,
    });
    let results = api.send(vec![too_much]).await;
    assert_eq!(codes(&results), ["exceeds_credits"]);
    assert_eq!(api.open_hold(TOKEN).await["id"], replacement);
}

#[sqlx::test]
async fn a_retry_exists_and_a_changed_retry_conflicts(pool: PgPool) {
    let api = api(&pool).await;
    let transfer = api.single(&api.src, &api.claim, 100);
    let first = api.send(vec![transfer.clone()]).await;
    assert_eq!(statuses(&first), ["created"]);

    let again = api.send(vec![transfer.clone()]).await;
    assert_eq!(statuses(&again), ["existed"]);
    assert_eq!(again[0]["timestamp"], first[0]["timestamp"]);

    let mut changed = transfer;
    changed["amount"] = json!("101");
    let conflict = api.send(vec![changed]).await;
    assert_eq!(statuses(&conflict), ["rejected"]);
    assert_eq!(codes(&conflict), ["conflict"]);
    assert_eq!(api.claim_balance().await.0, "100");
}

#[sqlx::test]
async fn a_refused_transfer_answers_for_itself_and_the_rest_still_land(pool: PgPool) {
    let api = api(&pool).await;
    api.fund(100).await;
    let results = api
        .send(vec![
            api.single(&api.src, &api.claim, 10),
            api.single(&api.claim, &api.src, 1_000_000),
            api.single(&api.src, &api.claim, 10),
        ])
        .await;
    assert_eq!(statuses(&results), ["created", "rejected", "created"]);
    assert_eq!(codes(&results), ["-", "exceeds_credits", "-"]);
    assert_eq!(api.claim_balance().await.0, "120");
}

#[sqlx::test]
async fn chains_and_single_transfers_mix_in_one_batch(pool: PgPool) {
    let api = api(&pool).await;
    api.fund(100).await;

    let linked = |mut t: Value| {
        t["linked"] = json!(true);
        t
    };
    // [single, A(linked), B(linked), C, single], where B is refused.
    let results = api
        .send(vec![
            api.single(&api.src, &api.claim, 1),
            linked(api.single(&api.src, &api.claim, 2)),
            linked(api.single(&api.claim, &api.src, 1_000_000)),
            api.single(&api.src, &api.claim, 4),
            api.single(&api.src, &api.claim, 8),
        ])
        .await;
    assert_eq!(
        codes(&results),
        [
            "-",
            "linked_event_failed",
            "exceeds_credits",
            "linked_event_failed",
            "-"
        ]
    );
    assert_eq!(
        statuses(&results),
        ["created", "rejected", "rejected", "rejected", "created"]
    );
    assert_eq!(api.claim_balance().await.0, "109");

    // The chain that succeeds lands whole.
    let results = api
        .send(vec![
            linked(api.single(&api.src, &api.claim, 1)),
            api.single(&api.claim, &api.src, 1),
        ])
        .await;
    assert_eq!(statuses(&results), ["created", "created"]);
}

#[sqlx::test]
async fn a_batch_cannot_end_on_a_linked_transfer(pool: PgPool) {
    let api = api(&pool).await;
    let mut dangling = api.single(&api.src, &api.claim, 5);
    dangling["linked"] = json!(true);
    let results = api.send(vec![dangling]).await;
    assert_eq!(codes(&results), ["linked_event_chain_open"]);
    assert_eq!(api.claim_balance().await.0, "0");
}

#[sqlx::test]
async fn a_chain_can_span_the_two_transfers_of_a_partial_post(pool: PgPool) {
    let api = api(&pool).await;
    api.fund(1_000).await;
    let (auth, rest) = (id(), id());
    api.send(vec![api.hold(&auth, 100, TOKEN)]).await;

    // Clear 30 and keep 70 held, then void the 70 in the same chain.
    let mut partial = api.clear(&auth, 30, &rest);
    partial["linked"] = json!(true);
    let void = json!({"type": "void", "id": id(), "pending_id": rest});
    let results = api.send(vec![partial, void]).await;
    assert_eq!(statuses(&results), ["created", "created"], "{results:?}");
    assert_eq!(api.claim_balance().await, ("970".into(), "970".into()));

    // Were the void refused, the clearing would not stand either.
    let (auth, rest) = (id(), id());
    api.send(vec![api.hold(&auth, 100, OTHER_TOKEN)]).await;
    let mut partial = api.clear(&auth, 30, &rest);
    partial["linked"] = json!(true);
    let bad_void = json!({"type": "void", "id": id(), "pending_id": id()});
    let results = api.send(vec![partial, bad_void]).await;
    assert_eq!(statuses(&results), ["rejected", "rejected"]);
    assert_eq!(codes(&results)[1], "pending_not_found");
    assert_eq!(api.open_hold(OTHER_TOKEN).await["id"], auth);
}

#[sqlx::test]
async fn a_bad_batch_is_a_400_and_writes_nothing(pool: PgPool) {
    let api = api(&pool).await;
    api.fund(100).await;
    let balance = api.claim_balance().await;

    let no_timeout = {
        let mut hold = api.hold(&id(), 10, TOKEN);
        hold.as_object_mut().unwrap().remove("timeout_secs");
        hold
    };
    let finalize_without_next = json!({
        "type": "post", "id": id(), "pending_id": id(), "amount": "1", "finalize": false,
    });
    let next_while_finalizing = json!({
        "type": "post", "id": id(), "pending_id": id(), "next_id": id(), "timeout_secs": 0,
    });
    let typo = {
        let mut single = api.single(&api.src, &api.claim, 1);
        single["ammount"] = json!("1");
        single
    };
    for bad in [
        no_timeout,
        finalize_without_next,
        next_while_finalizing,
        typo,
    ] {
        let (status, body) = api
            .try_send(vec![api.single(&api.src, &api.claim, 5), bad])
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"]["code"], "bad_request");
    }
    assert_eq!(api.claim_balance().await, balance);

    // The chain flag is per transfer; there is no top-level one.
    let (status, _) = api
        .post(
            "/v1/programs/acme-debit/transfers",
            json!({"currency": "USD", "linked": true, "transfers": [api.single(&api.src, &api.claim, 1)]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = api.try_send(vec![]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = api
        .get("/v1/programs/acme-debit/transfers/active-pending?currency=USD&user_data_128=00000000-0000-0000-0000-000000000000")
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[sqlx::test]
async fn unknown_things_are_a_404(pool: PgPool) {
    let api = api(&pool).await;
    let missing = id();
    let (status, body) = api
        .get(&format!("/v1/programs/acme-debit/transfers/{missing}"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // An account the program does not have.
    let (status, _) = api.try_send(vec![api.single(&api.src, &id(), 1)]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A post that keeps the rest held needs the hold to exist.
    let (status, _) = api.try_send(vec![api.clear(&id(), 1, &id())]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = api.get("/v1/programs/nope/transfers?currency=USD").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn a_program_cannot_read_another_programs_transfers(pool: PgPool) {
    let api = api(&pool).await;
    api.fund(10).await;
    api.send(vec![api.hold(&id(), 5, TOKEN)]).await;
    let (_, page) = api
        .get(&format!(
            "/v1/programs/acme-debit/accounts/{}/transfers",
            api.claim
        ))
        .await;
    let seen = page["data"][0]["id"].as_str().unwrap();

    // Both programs share the ledger, so only the program scope can refuse.
    let (status, _) = api
        .get(&format!("/v1/programs/acme-debit/transfers/{seen}"))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = api
        .get(&format!("/v1/programs/other-credit/transfers/{seen}"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = api
        .get(&format!(
            "/v1/programs/other-credit/accounts/{}/transfers",
            api.claim
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = api
        .get(&format!(
            "/v1/programs/other-credit/transfers/active-pending?currency=USD&user_data_128={TOKEN}"
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Nor can its transfers touch the account.
    let (status, _) = api
        .post(
            "/v1/programs/other-credit/transfers",
            json!({"currency": "USD", "transfers": [api.single(&api.src, &api.claim, 1)]}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(api.claim_balance().await.0, "10");
}

#[sqlx::test]
async fn listings_page_with_a_cursor_and_the_servers_own_transfers_are_hidden(pool: PgPool) {
    let api = api(&pool).await;
    for _ in 0..3 {
        api.fund(10).await;
    }

    let base = "/v1/programs/acme-debit/transfers?currency=USD&limit=2";
    let (status, first) = api.get(base).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["data"].as_array().unwrap().len(), 2);
    let cursor = first["next_cursor"].as_str().unwrap();
    let (_, second) = api.get(&format!("{base}&after={cursor}")).await;
    assert_eq!(second["data"].as_array().unwrap().len(), 1);
    assert!(second["next_cursor"].is_null());
    assert_ne!(first["data"][1]["id"], second["data"][0]["id"]);

    // Newest first.
    let (_, newest) = api
        .get("/v1/programs/acme-debit/transfers?currency=USD&reversed=true&limit=1")
        .await;
    assert_eq!(newest["data"][0]["id"], second["data"][0]["id"]);

    // Filtering on user_data_128 finds the hold, and the sides split.
    api.send(vec![api.hold(&id(), 5, TOKEN)]).await;
    let (_, found) = api
        .get(&format!(
            "/v1/programs/acme-debit/transfers?currency=USD&user_data_128={TOKEN}"
        ))
        .await;
    assert_eq!(found["data"].as_array().unwrap().len(), 1);
    let of_claim = |side: &str| {
        format!(
            "/v1/programs/acme-debit/accounts/{}/transfers?side={side}",
            api.claim
        )
    };
    let (_, debits) = api.get(&of_claim("debits")).await;
    let (_, credits) = api.get(&of_claim("credits")).await;
    assert_eq!(debits["data"].as_array().unwrap().len(), 1);
    assert_eq!(credits["data"].as_array().unwrap().len(), 3);

    // Freezing moves a zero amount through a control account, which is no
    // business of the caller's.
    let (status, _) = api
        .post(
            &format!("/v1/programs/acme-debit/accounts/{}/freeze", api.claim),
            json!({"reason": "test"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, all) = api
        .get(&format!(
            "/v1/programs/acme-debit/accounts/{}/transfers",
            api.claim
        ))
        .await;
    assert!(
        all["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["code"] == 7),
        "{all}"
    );
}

#[sqlx::test]
async fn balances_come_as_a_history(pool: PgPool) {
    let api = api(&pool).await;
    api.fund(100).await;
    api.fund(50).await;
    let (status, body) = api
        .get(&format!(
            "/v1/programs/acme-debit/accounts/{}/balances",
            api.claim
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let credits: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["credits_posted"].as_str().unwrap())
        .collect();
    assert_eq!(credits, ["100", "150"]);
}

/// Account and transfer ids belong to the whole cluster, so Quill makes them
/// itself and two programs never share one. What the programs may share, with
/// nothing leaking, is everything the caller picks: amounts, tokens in
/// `user_data_128`, and even a transfer id.
#[sqlx::test]
async fn two_programs_with_the_same_tokens_and_amounts_never_mix(pool: PgPool) {
    let a = api(&pool).await;
    let other = "/v1/programs/other-credit";
    let (status, fbo) = a
        .post(
            &format!("{other}/accounts"),
            json!({
                "type": "fbo", "currency": "USD", "name": "assets:fbo:other-bank:usd",
                "sponsor_bank": "Other Bank", "bank_account_number": "654321",
                "account_holder_name": "Other Inc",
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{fbo}");
    let b_fbo = fbo["id"].as_str().unwrap().to_owned();
    let (status, claim) = a
        .post(
            &format!("{other}/accounts"),
            json!({
                "type": "customer_claim", "currency": "USD", "account_number": "BO-1",
                "external_ref": "cust_1", "custodial_account_id": b_fbo,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{claim}");
    let b_claim = claim["id"].as_str().unwrap().to_owned();
    let (status, src) = a
        .post(
            &format!("{other}/accounts"),
            json!({"type": "settlement", "currency": "USD", "name": "assets:counterpart:usd"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{src}");
    let b_src = src["id"].as_str().unwrap().to_owned();
    // The same account number and external ref, and still different accounts.
    assert_ne!(a.claim, b_claim);
    assert_ne!(a.fbo, b_fbo);

    // The same transfer id, with the same amount, in both programs. The id is
    // the cluster's: the second program is told it conflicts, and nothing of
    // the first program's is read or changed.
    let shared_id = id();
    let fund_a = json!({
        "type": "single", "id": shared_id, "debit": a.src, "credit": a.claim,
        "amount": "1000", "code": 7,
    });
    assert_eq!(statuses(&a.send(vec![fund_a]).await), ["created"]);
    let fund_b = json!({
        "type": "single", "id": shared_id, "debit": b_src, "credit": b_claim,
        "amount": "1000", "code": 7,
    });
    let (status, body) = a.send_to("other-credit", vec![fund_b]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(body["results"].as_array().unwrap()), ["conflict"]);
    assert_eq!(
        a.balance_in("other-credit", &b_claim).await,
        ("0".into(), "0".into())
    );
    assert_eq!(a.claim_balance().await, ("1000".into(), "1000".into()));

    // With an id of its own, it funds fine and the balances stay apart.
    let (status, body) = a
        .send_to(
            "other-credit",
            vec![json!({
                "type": "single", "id": id(), "debit": b_src, "credit": b_claim,
                "amount": "1000", "code": 7,
            })],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(statuses(body["results"].as_array().unwrap()), ["created"]);

    // One token, a hold in each program: each finds its own, in listings too.
    let (hold_a, hold_b) = (id(), id());
    a.send(vec![a.hold(&hold_a, 100, TOKEN)]).await;
    let (status, body) = a
        .send_to(
            "other-credit",
            vec![json!({
                "type": "pending", "id": hold_b, "debit": b_claim, "credit": b_src,
                "amount": "40", "code": 7, "user_data_128": TOKEN, "timeout_secs": 0,
            })],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(a.open_hold(TOKEN).await["id"], hold_a);
    let (status, found) = a
        .get(&format!(
            "{other}/transfers/active-pending?currency=USD&user_data_128={TOKEN}"
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["id"], hold_b);
    for (base, mine) in [("/v1/programs/acme-debit", &hold_a), (other, &hold_b)] {
        let (_, listed) = a
            .get(&format!(
                "{base}/transfers?currency=USD&user_data_128={TOKEN}"
            ))
            .await;
        let ids: Vec<&Value> = listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| &t["id"])
            .collect();
        assert_eq!(ids, [mine], "{base}");
    }
    assert_eq!(a.claim_balance().await, ("1000".into(), "900".into()));
    assert_eq!(
        a.balance_in("other-credit", &b_claim).await,
        ("1000".into(), "960".into())
    );

    // Neither can move money in the other's accounts.
    let (status, _) = a.try_send(vec![a.single(&a.src, &b_claim, 1)]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = a
        .send_to(
            "other-credit",
            vec![json!({
                "type": "single", "id": id(), "debit": b_src, "credit": a.claim,
                "amount": "1", "code": 7,
            })],
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(a.claim_balance().await, ("1000".into(), "900".into()));
    assert_eq!(
        a.balance_in("other-credit", &b_claim).await,
        ("1000".into(), "960".into())
    );
}

#[sqlx::test]
async fn a_named_ledger_takes_its_own_transfers_and_never_mixes_with_core(pool: PgPool) {
    use quill_sdk::Currency;
    use quill_server::accounts::NewAccount;

    let state = AppState::new(pool.clone(), Arc::new(FakeLedger::up()));
    let program = register(&pool, &acme_spec()).await;
    state
        .accounts
        .provision_ledger(&program, Currency::Usd)
        .await
        .unwrap();
    state
        .accounts
        .provision_named_ledger(&program, Currency::Usd, "external")
        .await
        .unwrap();
    let open = |name: &str, ledger: &str| NewAccount::Internal {
        account_type: quill_sdk::AccountType::Settlement,
        currency: Currency::Usd,
        name: name.into(),
        description: String::new(),
        is_program_account: false,
        ledger: ledger.into(),
        offset: None,
    };
    let mut ids = Vec::new();
    for (name, ledger) in [
        ("core:a", "core"),
        ("core:b", "core"),
        ("ext:a", "external"),
        ("ext:b", "external"),
    ] {
        ids.push(
            state
                .accounts
                .open_account(&program, open(name, ledger))
                .await
                .unwrap()
                .id
                .to_string(),
        );
    }
    let api = Api {
        app: router(state, Duration::from_secs(5)),
        fbo: String::new(),
        src: String::new(),
        claim: String::new(),
    };
    let post = |ledger: Option<&str>, debit: &str, credit: &str| {
        let mut body = json!({"currency": "USD", "transfers": [
            {"type": "single", "id": id(), "debit": debit, "credit": credit, "amount": "500", "code": 2}]});
        if let Some(l) = ledger {
            body["ledger"] = json!(l);
        }
        api.post("/v1/programs/acme-debit/transfers", body)
    };

    // The default is the core ledger.
    let (status, body) = post(None, &ids[0], &ids[1]).await;
    assert_eq!(
        (status, body["results"][0]["status"].as_str()),
        (StatusCode::OK, Some("created")),
        "{body}"
    );
    let (_, body) = post(Some("external"), &ids[2], &ids[3]).await;
    assert_eq!(body["results"][0]["status"], "created", "{body}");

    // Accounts of another ledger of the program cannot be mixed in: the
    // request names accounts that are not on the ledger it posts to.
    let (status, body) = post(Some("external"), &ids[0], &ids[3]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = post(None, &ids[2], &ids[1]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Each ledger lists only its own.
    for (ledger, count) in [("core", 1), ("external", 1)] {
        let (status, page) = api
            .get(&format!(
                "/v1/programs/acme-debit/transfers?currency=USD&ledger={ledger}"
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(
            page["data"].as_array().unwrap().len(),
            count,
            "{ledger}: {page}"
        );
    }
    // A ledger the program does not have is a 400, not a new ledger.
    let (status, _) = api
        .get("/v1/programs/acme-debit/transfers?currency=USD&ledger=nope")
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
