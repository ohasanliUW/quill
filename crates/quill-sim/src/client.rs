//! A small client of quill-server's HTTP API, for one program.

use anyhow::{Context, Result, bail};
use quill_sdk::{
    AccountId, AccountView, ActivePendingQuery, Balance, CreateTransfersRequest,
    CreateTransfersResponse, Currency, ErrorBody, OpenAccountRequest, Page, TransferOutcome,
    TransferSpec, TransferView, UserData128,
};
use reqwest::StatusCode;
use serde::{Serialize, de::DeserializeOwned};

#[derive(Clone)]
pub struct Quill {
    http: reqwest::Client,
    base: String,
    program: String,
}

impl Quill {
    pub fn new(base: &str, program: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: base.trim_end_matches('/').to_owned(),
            program: program.to_owned(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/v1/programs/{}{path}", self.base, self.program)
    }

    pub async fn ping(&self) -> Result<()> {
        let url = format!("{}/v1/programs/{}", self.base, self.program);
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("reaching quill-server at {}", self.base))?;
        if response.status() == StatusCode::NOT_FOUND {
            bail!("quill-server has no program {}", self.program);
        }
        decode::<serde_json::Value>(response).await.map(drop)
    }

    /// Every account of the program that matches the query, across pages.
    pub async fn accounts(&self, query: &[(&str, &str)]) -> Result<Vec<AccountView>> {
        let mut all = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut params: Vec<(&str, &str)> = query.to_vec();
            params.push(("limit", "200"));
            if let Some(a) = &after {
                params.push(("after", a));
            }
            let response = self
                .http
                .get(self.url("/accounts"))
                .query(&params)
                .send()
                .await?;
            let page: Page<AccountView> = decode(response).await?;
            all.extend(page.data);
            match page.next_cursor {
                Some(next) => after = Some(next.to_string()),
                None => return Ok(all),
            }
        }
    }

    /// Opens a customer claim. Asking again for the same account number
    /// returns the account that already exists.
    pub async fn open(&self, request: &OpenAccountRequest) -> Result<AccountView> {
        let response = self
            .http
            .post(self.url("/accounts"))
            .json(request)
            .send()
            .await?;
        decode(response).await
    }

    pub async fn balance(&self, id: AccountId) -> Result<Balance> {
        let response = self
            .http
            .get(self.url(&format!("/accounts/{id}/balance")))
            .send()
            .await?;
        decode(response).await
    }

    /// Posts a batch to one of the program's ledgers, by name.
    pub async fn transfer(
        &self,
        ledger: &str,
        transfers: Vec<TransferSpec>,
    ) -> Result<Vec<TransferOutcome>> {
        let body = CreateTransfersRequest {
            currency: Currency::Usd,
            ledger: ledger.to_owned(),
            transfers,
        };
        let response = self
            .http
            .post(self.url("/transfers"))
            .json(&body)
            .send()
            .await?;
        let answer: CreateTransfersResponse = decode(response).await?;
        Ok(answer.results)
    }

    /// The open hold carrying this reference, if there is one.
    pub async fn open_hold(
        &self,
        ledger: &str,
        reference: UserData128,
    ) -> Result<Option<TransferView>> {
        let query = ActivePendingQuery {
            currency: Currency::Usd,
            ledger: ledger.to_owned(),
            user_data_128: reference,
        };
        let response = self
            .http
            .get(self.url("/transfers/active-pending"))
            .query(&flatten(&query))
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        decode(response).await.map(Some)
    }
}

/// A query struct as the pairs reqwest sends.
fn flatten<T: Serialize>(query: &T) -> Vec<(String, String)> {
    let Ok(serde_json::Value::Object(map)) = serde_json::to_value(query) else {
        return Vec::new();
    };
    map.into_iter()
        .filter_map(|(k, v)| match v {
            serde_json::Value::String(s) => Some((k, s)),
            serde_json::Value::Null => None,
            other => Some((k, other.to_string())),
        })
        .collect()
}

async fn decode<T: DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        let message = serde_json::from_str::<ErrorBody>(&text)
            .map(|e| e.error.message)
            .unwrap_or(text);
        bail!("quill-server answered {status}: {message}");
    }
    serde_json::from_str(&text).with_context(|| format!("reading the answer: {text}"))
}
