//! Operator-only endpoints: refunds, review queue, receivables, disputes, settlements, audit log.

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::caller::{admin, audited, cards, payments};
use super::chain::LimitQuery;
use super::AppState;
use crate::audit::{self, AuditEntry};
use crate::cards::{CardReport, Discrepancy, ImportResult, Refund, SettlementLine};
use crate::errors::BankError;
use crate::models::Cents;
use crate::receivables::Receivable;
use crate::review::{Resolution, ReviewItem};

/// The endpoints of this area.
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/card-payments/{id}/refund", post(refund_card_payment))
        .route("/admin/card-report", get(card_report))
        .route("/admin/review", get(review_items))
        .route("/admin/review/{kind}/{id}/resolve", post(resolve_review))
        .route("/admin/receivables", get(list_receivables))
        .route("/admin/receivables/{id}/collect", post(collect_receivable))
        .route("/admin/receivables/{id}/write-off", post(write_off_receivable))
        .route("/admin/disputes/{provider_id}/contest", post(contest_dispute))
        .route("/admin/settlements/import", post(import_settlement))
        .route("/admin/settlements/discrepancies", get(settlement_discrepancies))
        .route("/admin/audit", get(audit_log))
}

#[derive(Deserialize)]
struct RefundBody {
    /// Leave out to refund everything still refundable.
    amount_minor: Option<Cents>,
}

#[derive(Deserialize)]
struct NoteBody {
    note: String,
}

#[derive(Deserialize)]
struct ContestBody {
    summary: String,
    #[serde(default)]
    submit: bool,
}

#[derive(Deserialize)]
struct OpenQuery {
    open: Option<bool>,
}

#[derive(Deserialize)]
struct DiscrepancyQuery {
    unsettled_after_days: Option<i64>,
}

async fn refund_card_payment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<RefundBody>,
) -> Result<(StatusCode, Json<Refund>), BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "refund", &id.to_string(), json!({ "amount_minor": body.amount_minor })).await?;
    let refund = cards(&state)?.refund(id, body.amount_minor).await?;
    Ok((StatusCode::CREATED, Json(refund)))
}

async fn card_report(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<CardReport>, BankError> {
    admin(&state, &headers)?;
    Ok(Json(cards(&state)?.report().await?))
}

/// Card items and unmatched UPI confirmations in one list.
async fn review_items(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Vec<ReviewItem>>, BankError> {
    admin(&state, &headers)?;
    let mut items = Vec::new();
    if let Some(c) = &state.cards {
        items.extend(c.review_items().await?);
    }
    if let Some(p) = &state.payments {
        items.extend(p.unmatched_items().await?);
    }
    if let Some(p) = &state.platform {
        items.extend(p.review_payouts().await?);
    }
    Ok(Json(items))
}

async fn resolve_review(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, Uuid)>,
    Json(body): Json<Resolution>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers)?;
    audited(
        &state,
        &actor,
        "resolve_review",
        &format!("{kind}/{id}"),
        json!({ "action": body.action, "account_id": body.account_id, "note": body.note }),
    )
    .await?;
    match kind.as_str() {
        "upi_confirmation" => payments(&state)?.resolve_unmatched(id, &body.action, body.account_id).await?,
        "payout" => {
            state.platform.as_ref().ok_or(BankError::PlatformDisabled)?.resolve_payout_review(id, &body.action).await?
        }
        _ => cards(&state)?.resolve_review(&kind, id, &body.action).await?,
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn list_receivables(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<OpenQuery>,
) -> Result<Json<Vec<Receivable>>, BankError> {
    admin(&state, &headers)?;
    Ok(Json(state.bank.receivables(q.open.unwrap_or(true)).await?))
}

async fn collect_receivable(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Receivable>, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "collect_receivable", &id.to_string(), json!({})).await?;
    Ok(Json(state.bank.collect_receivable(id).await?))
}

async fn write_off_receivable(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<NoteBody>,
) -> Result<Json<Receivable>, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "write_off_receivable", &id.to_string(), json!({ "note": body.note })).await?;
    Ok(Json(state.bank.write_off_receivable(id, &body.note).await?))
}

async fn contest_dispute(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(provider_id): Path<String>,
    Json(body): Json<ContestBody>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "contest_dispute", &provider_id, json!({ "submit": body.submit, "summary": body.summary }))
        .await?;
    cards(&state)?.contest_dispute(&provider_id, &body.summary, body.submit).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn import_settlement(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(lines): Json<Vec<SettlementLine>>,
) -> Result<Json<ImportResult>, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "import_settlement", "settlement", json!({ "lines": lines.len() })).await?;
    Ok(Json(cards(&state)?.import_settlement(&lines).await?))
}

async fn settlement_discrepancies(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DiscrepancyQuery>,
) -> Result<Json<Vec<Discrepancy>>, BankError> {
    admin(&state, &headers)?;
    let days = q.unsettled_after_days.unwrap_or(3).clamp(0, 365);
    Ok(Json(cards(&state)?.discrepancies(days * 86_400).await?))
}

async fn audit_log(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LimitQuery>,
) -> Result<Json<Vec<AuditEntry>>, BankError> {
    admin(&state, &headers)?;
    Ok(Json(audit::recent(state.bank.pool(), q.limit.unwrap_or(100)).await?))
}
