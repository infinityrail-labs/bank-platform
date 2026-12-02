//! Customer accounts and money: open, list, withdraw, transfer, statements, exchange rates.

use std::collections::BTreeMap;

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::caller::{admin, audited, AuthUser};
use super::AppState;
use crate::bank::{now_secs, HistoryPage};
use crate::errors::BankError;
use crate::models::{Account, Cents, Transaction, TransferReceipt};
use crate::operators::Need;

/// The endpoints of this area.
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/accounts", post(open_account).get(list_accounts))
        .route("/accounts/{id}", get(get_account))
        .route("/accounts/{id}/deposit", post(deposit))
        .route("/accounts/{id}/withdraw", post(withdraw))
        .route("/accounts/{id}/transactions", get(history))
        .route("/accounts/{id}/statement.pdf", get(statement_pdf))
        .route("/rates", get(list_rates))
        .route("/rates/{code}", put(set_rate))
        .route("/transfers", post(transfer))
}

#[derive(Deserialize)]
struct OpenAccountBody {
    owner: String,
    /// ISO 4217 code such as "INR", "USD", "EUR", "JPY".
    currency: String,
}

#[derive(Deserialize)]
struct AmountBody {
    amount_minor: Cents,
}

#[derive(Deserialize)]
struct RateBody {
    /// Units of this currency per 1 USD, as text so no precision is lost: "83.12".
    per_usd: String,
}

#[derive(Deserialize)]
struct TransferBody {
    from: Uuid,
    to: Uuid,
    amount_minor: Cents,
    idempotency_key: Option<String>,
    /// Needed when the customer has set an MPIN.
    mpin: Option<String>,
}

#[derive(Deserialize)]
struct WithdrawBody {
    amount_minor: Cents,
    /// Needed when the customer has set an MPIN.
    mpin: Option<String>,
}

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<i64>,
    before: Option<i64>,
}

async fn open_account(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<OpenAccountBody>,
) -> Result<(StatusCode, Json<Account>), BankError> {
    let account = state.bank.open_account(user.id, &body.owner, &body.currency).await?;
    Ok((StatusCode::CREATED, Json(account)))
}

async fn list_accounts(State(state): State<AppState>, user: AuthUser) -> Result<Json<Vec<Account>>, BankError> {
    Ok(Json(state.bank.list_accounts(user.id).await?))
}

async fn get_account(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Account>, BankError> {
    Ok(Json(state.bank.get_account_for(user.id, id).await?))
}

/// Admin only: customers cannot create money for themselves.
async fn deposit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<AmountBody>,
) -> Result<Json<Transaction>, BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "deposit", &id.to_string(), json!({ "amount_minor": body.amount_minor })).await?;
    Ok(Json(state.bank.deposit(id, body.amount_minor).await?))
}

async fn withdraw(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<WithdrawBody>,
) -> Result<Json<Transaction>, BankError> {
    state.auth.require_mpin(user.id, body.mpin.as_deref(), now_secs()).await?;
    Ok(Json(state.bank.withdraw(user.id, id, body.amount_minor).await?))
}

async fn history(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<HistoryQuery>,
) -> Result<Json<HistoryPage>, BankError> {
    Ok(Json(state.bank.history_page(user.id, id, q.limit.unwrap_or(50), q.before).await?))
}

/// The statement as a PDF file: the latest transactions (up to 200), newest first.
async fn statement_pdf(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<HistoryQuery>,
) -> Result<impl IntoResponse, BankError> {
    let account = state.bank.get_account_for(user.id, id).await?;
    let page = state.bank.history_page(user.id, id, q.limit.unwrap_or(200), q.before).await?;
    let bytes = crate::pdf::statement(&account, &page.transactions, now_secs());
    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"statement-{}.pdf\"", &id.to_string()[..8])),
        ],
        bytes,
    ))
}

async fn transfer(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<TransferBody>,
) -> Result<Json<TransferReceipt>, BankError> {
    state.auth.require_mpin(user.id, body.mpin.as_deref(), now_secs()).await?;
    let receipt = state.bank.transfer(user.id, body.from, body.to, body.amount_minor, body.idempotency_key).await?;
    Ok(Json(receipt))
}

async fn list_rates(State(state): State<AppState>) -> Result<Json<BTreeMap<String, String>>, BankError> {
    Ok(Json(state.bank.rates().await?))
}

async fn set_rate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(code): Path<String>,
    Json(body): Json<RateBody>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "set_rate", &code, json!({ "per_usd": body.per_usd })).await?;
    state.bank.set_rate(&code, &body.per_usd).await?;
    Ok(StatusCode::NO_CONTENT)
}
