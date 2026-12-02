//! The tamper-evident hash chain: read it, verify it, publish anchors.

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

use super::caller::{admin, audited};
use super::AppState;
use crate::chain::{Anchor, Block, ChainStatus};
use crate::errors::BankError;
use crate::operators::Need;

/// The endpoints of this area.
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/chain/anchor", post(record_anchor))
        .route("/chain", get(chain_blocks))
        .route("/chain/verify", get(chain_verify))
        .route("/chain/anchors", get(list_anchors))
}

#[derive(Deserialize)]
struct ChainQuery {
    after: Option<i64>,
    limit: Option<i64>,
}

#[derive(Deserialize)]
/// `?limit=`: shared with the audit log in `admin.rs`.
pub(super) struct LimitQuery {
    pub(super) limit: Option<i64>,
}

async fn chain_blocks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ChainQuery>,
) -> Result<Json<Vec<Block>>, BankError> {
    admin(&state, &headers, Need::Read).await?;
    Ok(Json(state.bank.blocks_page(q.after.unwrap_or(-1), q.limit.unwrap_or(1_000)).await?))
}

async fn chain_verify(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<ChainStatus>, BankError> {
    admin(&state, &headers, Need::Read).await?;
    let status = state.bank.verify_chain().await?;
    state.metrics.set_chain_ok(status.valid);
    Ok(Json(status))
}

async fn record_anchor(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<Anchor>), BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "record_anchor", "chain", json!({})).await?;
    Ok((StatusCode::CREATED, Json(state.bank.record_anchor().await?)))
}

/// Public on purpose: auditors and partners keep copies of these hashes outside the bank.
async fn list_anchors(
    State(state): State<AppState>,
    Query(q): Query<LimitQuery>,
) -> Result<Json<Vec<Anchor>>, BankError> {
    Ok(Json(state.bank.anchors(q.limit.unwrap_or(100)).await?))
}
