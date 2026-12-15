//! A small in-memory ledger, and a world to look at. The admin server only
//! reads, so the ledger does no accounting: tests say what it holds.
#![allow(dead_code, clippy::unwrap_used)]

use std::{collections::HashMap, sync::Mutex, time::Duration};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use http_body_util::BodyExt;
use quill_admin::{Admin, router};
use quill_sdk::{AccountId, Currency, Processor, TransferId};
use quill_server::{
    accounts::{Account, NewAccount},
    ledger::{
        BackendError, LedgerAccount, LedgerAccountFilter, LedgerAccountState, LedgerBackend,
        LedgerBalance, LedgerQueryFilter, LedgerTransfer, LedgerTransferState, StatusChange,
        TransferResult,
    },
    programs::{Program, ProgramSpec},
    state::AppState,
};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;

#[derive(Default)]
struct State {
    down: bool,
    accounts: HashMap<AccountId, LedgerAccount>,
    /// (debits_posted, credits_posted, debits_pending, credits_pending)
    balances: HashMap<AccountId, (u128, u128, u128, u128)>,
    transfers: Vec<LedgerTransferState>,
}

#[derive(Default)]
pub struct FakeLedger(Mutex<State>);

impl FakeLedger {
    pub fn set_down(&self, down: bool) {
        self.0.lock().unwrap().down = down;
    }

    pub fn set_balances(&self, id: AccountId, balances: (u128, u128, u128, u128)) {
        self.0.lock().unwrap().balances.insert(id, balances);
    }

    /// Records a transfer as made, at the next timestamp.
    pub fn add_transfer(&self, transfer: LedgerTransfer) -> u64 {
        let mut s = self.0.lock().unwrap();
        let timestamp = s.transfers.len() as u64 + 1_700_000_000_000_000_000;
        s.transfers.push(LedgerTransferState {
            transfer,
            timestamp,
        });
        timestamp
    }
}

fn outage() -> BackendError {
    BackendError::Unavailable("fake ledger is down".into())
}

fn within(timestamp: u64, min: u64, max: u64) -> bool {
    timestamp >= min && (max == 0 || timestamp <= max)
}

#[async_trait]
impl LedgerBackend for FakeLedger {
    async fn ping(&self) -> Result<(), BackendError> {
        if self.0.lock().unwrap().down {
            Err(outage())
        } else {
            Ok(())
        }
    }

    async fn create_accounts(&self, accounts: &[LedgerAccount]) -> Result<(), BackendError> {
        let mut s = self.0.lock().unwrap();
        for a in accounts {
            s.accounts.insert(a.id, *a);
        }
        Ok(())
    }

    async fn lookup_accounts(
        &self,
        ids: &[AccountId],
    ) -> Result<Vec<LedgerAccountState>, BackendError> {
        let s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        Ok(ids
            .iter()
            .filter_map(|id| s.accounts.get(id))
            .map(|a| {
                let (dp, cp, dpend, cpend) = s.balances.get(&a.id).copied().unwrap_or_default();
                LedgerAccountState {
                    account: *a,
                    debits_posted: dp,
                    credits_posted: cp,
                    debits_pending: dpend,
                    credits_pending: cpend,
                }
            })
            .collect())
    }

    async fn apply_status_change(&self, _: &StatusChange) -> Result<(), BackendError> {
        Ok(())
    }

    async fn create_transfers(
        &self,
        transfers: &[LedgerTransfer],
    ) -> Result<Vec<TransferResult>, BackendError> {
        for t in transfers {
            self.add_transfer(*t);
        }
        Ok(vec![])
    }

    async fn lookup_transfers(
        &self,
        ids: &[TransferId],
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        let s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        Ok(s.transfers
            .iter()
            .filter(|t| ids.contains(&t.transfer.id))
            .copied()
            .collect())
    }

    async fn get_account_transfers(
        &self,
        f: &LedgerAccountFilter,
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        let s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        let mut found: Vec<_> = s
            .transfers
            .iter()
            .filter(|x| {
                let t = &x.transfer;
                ((f.debits && t.debit_account_id == f.account_id)
                    || (f.credits && t.credit_account_id == f.account_id))
                    && within(x.timestamp, f.timestamp_min, f.timestamp_max)
            })
            .copied()
            .collect();
        if f.reversed {
            found.reverse();
        }
        found.truncate(f.limit as usize);
        Ok(found)
    }

    async fn get_account_balances(
        &self,
        _: &LedgerAccountFilter,
    ) -> Result<Vec<LedgerBalance>, BackendError> {
        Ok(vec![])
    }

    async fn query_transfers(
        &self,
        f: &LedgerQueryFilter,
    ) -> Result<Vec<LedgerTransferState>, BackendError> {
        let s = self.0.lock().unwrap();
        if s.down {
            return Err(outage());
        }
        let mut found: Vec<_> = s
            .transfers
            .iter()
            .filter(|x| {
                let t = &x.transfer;
                (f.ledger == 0 || t.ledger == f.ledger)
                    && (f.code == 0 || t.code == f.code)
                    && (f.user_data_128 == 0 || t.user_data_128 == f.user_data_128)
                    && within(x.timestamp, f.timestamp_min, f.timestamp_max)
            })
            .copied()
            .collect();
        if f.reversed {
            found.reverse();
        }
        found.truncate(f.limit as usize);
        Ok(found)
    }
}

/// The admin router over a database and a fake ledger.
pub struct World {
    pub app: Router,
    pub state: AppState,
    pub ledger: Arc<FakeLedger>,
}

pub fn world(pool: &PgPool) -> World {
    let ledger = Arc::new(FakeLedger::default());
    let state = AppState::new(pool.clone(), ledger.clone());
    let admin = Admin::new(state.clone(), "x-forwarded-email", "x-forwarded-user").unwrap();
    World {
        app: router(admin, Duration::from_secs(5)),
        state,
        ledger,
    }
}

impl World {
    /// Registers a program with a ledger for every currency.
    pub async fn program(&self, id: &str) -> Program {
        let program = self
            .state
            .programs
            .register(&ProgramSpec {
                id: id.parse().unwrap(),
                processor: Processor::Marqeta,
            })
            .await
            .unwrap();
        for currency in Currency::ALL {
            self.state
                .accounts
                .provision_ledger(&program, currency)
                .await
                .unwrap();
        }
        program
    }

    pub async fn open(&self, program: &Program, spec: NewAccount) -> Account {
        self.state
            .accounts
            .open_account(program, spec)
            .await
            .unwrap()
    }

    pub async fn ledger_of(&self, pool: &PgPool, program: &Program, currency: Currency) -> u32 {
        let id: i32 = sqlx::query_scalar(
            "SELECT ledger_id FROM program_ledgers WHERE program_id = $1 AND currency = $2 \
             AND name = 'core'",
        )
        .bind(program.id.as_str())
        .bind(currency.code())
        .fetch_one(pool)
        .await
        .unwrap();
        id.unsigned_abs()
    }

    pub async fn get(&self, uri: &str, headers: &[(&str, &str)]) -> Reply {
        let mut request = Request::builder().uri(uri);
        for (k, v) in headers {
            request = request.header(*k, *v);
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    /// As HTMX asks for the content area when a link in the shell is clicked.
    pub async fn get_content(&self, uri: &str) -> Reply {
        self.get(
            uri,
            &[("hx-request", "true"), ("hx-target", "main#content")],
        )
        .await
    }

    /// As HTMX asks when a filter form changes.
    pub async fn get_results(&self, uri: &str) -> Reply {
        self.get(uri, &[("hx-request", "true"), ("hx-target", "div#results")])
            .await
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

pub fn fbo(name: &str) -> NewAccount {
    NewAccount::Fbo {
        currency: Currency::Usd,
        name: name.into(),
        sponsor_bank: "Example Bank".into(),
        bank_account_number: "123456789".into(),
        account_holder_name: "Example Fintech Inc".into(),
        ledger: "core".into(),
    }
}

pub fn claim(number: &str, external_ref: &str, fbo: AccountId) -> NewAccount {
    NewAccount::CustomerClaim {
        currency: Currency::Usd,
        account_number: number.into(),
        external_ref: external_ref.into(),
        custodial_account_id: fbo,
    }
}

pub fn internal(account_type: quill_sdk::AccountType, name: &str) -> NewAccount {
    NewAccount::Internal {
        account_type,
        currency: Currency::Usd,
        name: name.into(),
        description: String::new(),
        is_program_account: false,
        ledger: "core".into(),
        offset: None,
    }
}
