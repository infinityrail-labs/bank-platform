//! Adding money by UPI: payment sessions, the QR code, and the bank's signed confirmation.

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::caller::{payments, AuthUser};
use super::AppState;
use crate::bank::now_secs;
use crate::errors::BankError;
use crate::models::Cents;
use crate::payments::PaymentSession;
use crate::upi;

/// The endpoints of this area.
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/upi/sessions", post(create_session))
        .route("/upi/sessions/{id}", get(get_session))
        .route("/upi/sessions/{id}/qr", get(session_qr))
        .route("/upi/confirmations", post(confirm_payment))
}

#[derive(Deserialize)]
/// An account and an amount: shared with card orders in `cards.rs`.
pub(super) struct NewSessionBody {
    pub(super) account_id: Uuid,
    pub(super) amount_minor: Cents,
}

#[derive(Deserialize)]
struct ConfirmBody {
    session_id: Uuid,
    utr: String,
    amount_minor: Cents,
}

async fn create_session(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<NewSessionBody>,
) -> Result<(StatusCode, Json<PaymentSession>), BankError> {
    let session = payments(&state)?.create(user.id, body.account_id, body.amount_minor, now_secs()).await?;
    Ok((StatusCode::CREATED, Json(session)))
}

async fn get_session(State(state): State<AppState>, Path(id): Path<Uuid>) -> Result<Json<PaymentSession>, BankError> {
    Ok(Json(payments(&state)?.get(id, now_secs()).await?))
}

async fn session_qr(State(state): State<AppState>, Path(id): Path<Uuid>) -> Result<Response, BankError> {
    let session = payments(&state)?.get(id, now_secs()).await?;
    let svg = upi::qr_svg(&session.upi_uri)?;
    Ok(([(header::CONTENT_TYPE, "image/svg+xml")], svg).into_response())
}

/// The bank / payment provider calls this. We read the RAW body so the signature covers
/// exactly the bytes that were sent. A signed confirmation we cannot match to a session is
/// SAVED for an administrator (answer 202), never dropped: the money really arrived.
async fn confirm_payment(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), BankError> {
    let secret = state.confirmation_secret.as_ref().ok_or(BankError::ConfirmationsDisabled)?;
    let signature = headers.get("x-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !upi::verify_signature(secret, &body, signature) {
        return Err(BankError::BadSignature);
    }
    let c: ConfirmBody = serde_json::from_slice(&body).map_err(|_| BankError::InvalidRequest)?;
    let payments = payments(&state)?;
    match payments.confirm(c.session_id, &c.utr, c.amount_minor, now_secs()).await {
        Ok(session) => {
            state.metrics.event("upi_confirmation_credited");
            Ok((StatusCode::OK, Json(json!(session))))
        }
        Err(
            reason @ (BankError::SessionNotFound
            | BankError::AmountMismatch
            | BankError::DuplicateUtr
            | BankError::SessionNotPending),
        ) => {
            payments.record_unmatched(c.session_id, &c.utr, c.amount_minor, &reason.to_string()).await?;
            state.metrics.event("upi_confirmation_unmatched");
            tracing::warn!(utr = %c.utr, reason = %reason, "UPI confirmation saved for review");
            Ok((StatusCode::ACCEPTED, Json(json!({ "status": "recorded_for_review", "reason": reason.to_string() }))))
        }
        Err(other) => Err(other),
    }
}
