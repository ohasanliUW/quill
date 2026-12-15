//! The programs endpoints, and the extractor that scopes a request to one.
//! Programs are declared in YAML (see `onboarding`); the API only reads them.

use std::collections::HashMap;

use axum::{
    Json, Router,
    extract::{FromRequestParts, Path, State},
    http::request::Parts,
    routing::get,
};
use quill_sdk::{ProgramId, ProgramView};

use super::model::Program;
use crate::{error::ApiError, extract::ApiPath, state::AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/programs", get(list))
        .route("/programs/{program_id}", get(fetch))
}

/// The program named by the `{program_id}` segment of the path. A request for a
/// program that does not exist is a 404 before its handler runs.
pub struct ProgramScope(pub Program);

impl FromRequestParts<AppState> for ProgramScope {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Path(params) = Path::<HashMap<String, String>>::from_request_parts(parts, state)
            .await
            .map_err(|r| ApiError::BadRequest(r.body_text()))?;
        let id: ProgramId = params
            .get("program_id")
            .ok_or_else(|| ApiError::Internal(anyhow::anyhow!("route has no program_id")))?
            .parse()
            .map_err(|e: quill_sdk::ParseError| ApiError::BadRequest(e.to_string()))?;
        Ok(Self(state.programs.get(&id).await?))
    }
}

async fn list(State(state): State<AppState>) -> Result<Json<Vec<ProgramView>>, ApiError> {
    let programs = state.programs.list().await?;
    Ok(Json(programs.iter().map(Program::view).collect()))
}

async fn fetch(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<ProgramId>,
) -> Result<Json<ProgramView>, ApiError> {
    Ok(Json(state.programs.get(&id).await?.view()))
}
