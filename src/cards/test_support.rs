//! Helpers shared by the card tests (not part of the real server).

use axum::{
    extract::{Json, Path},
    http::{HeaderMap, StatusCode},
    routing::post,
    Router,
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{CardConfig, CardOrder, Cards, WebhookOutcome};
use crate::bank::Bank;
use crate::errors::BankError;
use crate::models::Cents;
use crate::testutil::insert_user;
use crate::upi;

pub const WEBHOOK_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

/// A tiny fake of the provider's API: "create order" and "refund a payment".
/// Ids it returns spell out what it was asked for.
pub async fn spawn_fake_provider(order_status: StatusCode, refund_status: StatusCode) -> String {
    let app = Router::new()
        .route(
            "/v1/orders",
            post(move |headers: HeaderMap, Json(request): Json<serde_json::Value>| async move {
                let has_basic_auth = headers.get("authorization").is_some_and(|v| v.as_bytes().starts_with(b"Basic "));
                if !has_basic_auth {
                    return (StatusCode::UNAUTHORIZED, Json(json!({})));
                }
                let id = format!("order_{}_{}", request["amount"], request["currency"].as_str().unwrap_or("?"));
                (order_status, Json(json!({ "id": id })))
            }),
        )
        .route("/v1/disputes/{dispute_id}/contest", post(|| async { Json(json!({})) }))
        .route(
            "/v1/payments/{payment_id}/refund",
            post(move |Path(payment_id): Path<String>, Json(request): Json<serde_json::Value>| async move {
                (refund_status, Json(json!({ "id": format!("rfnd_{}_{}", payment_id, request["amount"]) })))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A bank, a card service wired to the fake provider, a customer, and an INR account.
pub async fn setup_with(
    pool: PgPool,
    order_status: StatusCode,
    refund_status: StatusCode,
) -> (Bank, Cards, Uuid, Uuid) {
    let bank = Bank::new(pool.clone()).await.unwrap();
    let user = insert_user(&pool).await;
    let account = bank.open_account(user, "Asha", "INR").await.unwrap().id;
    let config = CardConfig {
        key_id: "rzp_test_key".into(),
        key_secret: "secret".into(),
        webhook_secret: WEBHOOK_SECRET.to_vec(),
        api_base: spawn_fake_provider(order_status, refund_status).await,
    };
    (bank.clone(), Cards::new(pool, bank, config).unwrap(), user, account)
}

pub async fn setup(pool: PgPool) -> (Bank, Cards, Uuid, Uuid) {
    setup_with(pool, StatusCode::OK, StatusCode::OK).await
}

pub fn captured_event(order_id: &str, payment_id: &str, amount: i64, currency: &str) -> Vec<u8> {
    json!({
        "event": "payment.captured",
        "payload": { "payment": { "entity": {
            "id": payment_id, "order_id": order_id, "amount": amount,
            "currency": currency, "status": "captured", "method": "card"
        }}}
    })
    .to_string()
    .into_bytes()
}

pub fn captured_event_with_fees(order_id: &str, payment_id: &str, amount: i64, fee: i64, tax: i64) -> Vec<u8> {
    json!({
        "event": "payment.captured",
        "payload": { "payment": { "entity": {
            "id": payment_id, "order_id": order_id, "amount": amount, "currency": "INR",
            "status": "captured", "fee": fee, "tax": tax
        }}}
    })
    .to_string()
    .into_bytes()
}

/// `event` is "refund.processed" or "refund.failed". `our_id` is the id we sent in the notes.
pub fn refund_event(event: &str, refund_id: &str, payment_id: &str, amount: i64, our_id: Option<Uuid>) -> Vec<u8> {
    let notes = match our_id {
        Some(id) => json!({ "refund": id.to_string() }),
        None => json!([]), // the provider sends [] when there are no notes
    };
    json!({
        "event": event,
        "payload": { "refund": { "entity": {
            "id": refund_id, "payment_id": payment_id, "amount": amount, "notes": notes
        }}}
    })
    .to_string()
    .into_bytes()
}

/// `event` is e.g. "payment.dispute.created", ".won", ".lost".
pub fn dispute_event(event: &str, dispute_id: &str, payment_id: &str, amount: i64) -> Vec<u8> {
    json!({
        "event": event,
        "payload": { "dispute": { "entity": { "id": dispute_id, "payment_id": payment_id, "amount": amount }}}
    })
    .to_string()
    .into_bytes()
}

/// Send a webhook the way the provider would: correctly signed.
pub async fn deliver(cards: &Cards, body: &[u8]) -> Result<WebhookOutcome, BankError> {
    cards.handle_webhook(body, &upi::sign(WEBHOOK_SECRET, body)).await
}

pub async fn balance(bank: &Bank, user: Uuid, id: Uuid) -> Cents {
    bank.get_account_for(user, id).await.unwrap().balance_minor
}

/// Create an order and have the provider confirm it paid. Returns our order.
pub async fn paid_order(cards: &Cards, user: Uuid, acct: Uuid, amount: Cents, payment_id: &str) -> CardOrder {
    let order = cards.create_order(user, acct, amount).await.unwrap();
    let body = captured_event(order.provider_order_id.as_deref().unwrap(), payment_id, amount, "INR");
    assert_eq!(deliver(cards, &body).await.unwrap(), WebhookOutcome::Credited);
    order
}
