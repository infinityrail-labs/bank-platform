//! Card payments: create an order, read it, and the provider's signed webhook.

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use uuid::Uuid;

use super::caller::{cards, AuthUser};
use super::upi::NewSessionBody;
use super::AppState;
use crate::cards::{CardOrder, WebhookOutcome};
use crate::errors::BankError;

/// The endpoints of this area.
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/card/orders", post(create_card_order))
        .route("/card/orders/{id}", get(get_card_order))
        .route("/card/webhook", post(card_webhook))
}

async fn create_card_order(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<NewSessionBody>,
) -> Result<(StatusCode, Json<CardOrder>), BankError> {
    let order = cards(&state)?.create_order(user.id, body.account_id, body.amount_minor).await?;
    Ok((StatusCode::CREATED, Json(order)))
}

async fn get_card_order(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<CardOrder>, BankError> {
    Ok(Json(cards(&state)?.get_order(user.id, id).await?))
}

/// The card provider calls this. Raw body, so the signature covers the exact bytes sent.
async fn card_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<WebhookOutcome>, BankError> {
    let signature = headers.get("x-razorpay-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    let outcome = cards(&state)?.handle_webhook(&body, signature).await?;
    state.metrics.event(&format!("card_webhook_{outcome:?}").to_lowercase());
    Ok(Json(outcome))
}
