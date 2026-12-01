//! Credit and debit card payments, the safe way.
//!
//! RULE ONE: card numbers, expiry dates and CVVs never reach this server.
//! (Storing or even handling them would put the whole bank under PCI-DSS, and
//! Indian rules (RBI) forbid merchants storing card numbers at all.) Instead the
//! customer types the card on the payment provider's own checkout page / app
//! screen (Razorpay Checkout, `razorpay-flutter`), which handles 3-D Secure, OTPs
//! and card tokenisation.
//!
//! Flow:
//!   1. `create_order`: we ask the provider for an order of this amount.
//!      The customer's app opens the provider checkout with that order id.
//!   2. The customer pays (card, UPI, net banking... any method the provider offers).
//!   3. The provider calls our webhook with a SIGNED message. Only that message
//!      credits the account (`handle_webhook`). The app's "payment done" callback
//!      is never trusted.
//!
//! Safety rules in `handle_webhook`:
//!   - the signature must be valid (HMAC-SHA256 over the raw body),
//!   - the amount and currency must match the order exactly (else flagged for review, not credited),
//!   - one order credits at most once, and one provider payment id is accepted at most once,
//!   - the same webhook delivered again (providers retry) is harmless.
//!
//! Later life of a payment (one file each, in `cards/`):
//!   refunds.rs   - money going back to the customer's card
//!   disputes.rs  - chargebacks: the cardholder's bank takes the money back
//!   report.rs    - fees, totals, and the list of items a human must look at
//!   resolve.rs   - how an administrator settles those items
//!   settlement.rs- compare the provider's settlement report with our records

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::bank::{deposit_in, now_secs, Bank};

mod disputes;
mod refunds;
mod report;
mod resolve;
mod settlement;
#[cfg(test)]
mod test_support;

use crate::errors::{is_unique_violation, BankError};
use crate::models::Cents;
use crate::upi;
pub use refunds::Refund;
pub use report::CardReport;
pub use settlement::{Discrepancy, ImportResult, SettlementLine};

/// Policy limit for one card payment, in minor units (1,00,000.00 of the currency).
/// Raise it only together with your provider's limits and your risk rules.
const MAX_CARD_PAYMENT_MINOR: Cents = 10_000_000;

/// Provider ids look like `order_Abc123`. We only ever put such ids into URLs and
/// database rows, so anything with other characters is refused.
fn is_safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Settings for the card provider (Razorpay-compatible).
#[derive(Clone)]
pub struct CardConfig {
    /// Public key id, safe to give to the customer's app.
    pub key_id: String,
    /// Secret key. Never logged, never returned.
    pub key_secret: String,
    /// Secret used to sign webhooks, set in the provider dashboard.
    pub webhook_secret: Vec<u8>,
    /// e.g. https://api.razorpay.com (a local mock in tests).
    pub api_base: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CardOrder {
    pub id: Uuid,
    pub account_id: Uuid,
    pub amount_minor: Cents,
    pub currency: String,
    pub status: String,
    /// Hand this and `key_id` to the provider checkout in the app.
    pub provider_order_id: Option<String>,
    pub key_id: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookOutcome {
    /// Money confirmed and the account was credited.
    Credited,
    /// We already handled this order (the provider retried).
    AlreadyProcessed,
    /// Amount or currency did not match. NOT credited; needs a human.
    NeedsReview,
    /// A refund was recorded as processed.
    Refunded,
    /// The provider could not refund, so the debit was put back.
    RefundReversed,
    /// A dispute began: the disputed amount is held (debited) until it is decided.
    DisputeHeld,
    /// We won a dispute: the held amount was given back.
    DisputeReleased,
    /// We lost a dispute: the held amount stays debited.
    DisputeLost,
    /// An event we do not act on.
    Ignored,
}

#[derive(Clone)]
pub struct Cards {
    pool: PgPool,
    bank: Bank,
    http: reqwest::Client,
    config: CardConfig,
}

// ---- the parts of the provider's webhook we read ----

#[derive(Deserialize)]
struct WebhookEvent {
    event: String,
    payload: Option<WebhookPayload>,
}
#[derive(Deserialize)]
struct WebhookPayload {
    payment: Option<EntityWrapper<PaymentEntity>>,
    refund: Option<EntityWrapper<RefundEntity>>,
    dispute: Option<EntityWrapper<DisputeEntity>>,
}
#[derive(Deserialize)]
struct EntityWrapper<T> {
    entity: T,
}
#[derive(Deserialize)]
struct PaymentEntity {
    id: String,
    order_id: Option<String>,
    amount: i64,
    currency: String,
    status: Option<String>,
    /// The provider's fee and the tax on it, in minor units (sent once captured).
    fee: Option<i64>,
    tax: Option<i64>,
}
#[derive(Deserialize)]
struct RefundEntity {
    id: String,
    payment_id: String,
    amount: i64,
    /// The provider echoes the notes we sent; ours carries our refund id.
    notes: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct DisputeEntity {
    id: String,
    payment_id: String,
    amount: i64,
}

#[derive(Deserialize)]
struct ProviderOrder {
    id: String,
}

impl Cards {
    pub fn new(pool: PgPool, bank: Bank, config: CardConfig) -> Result<Cards, BankError> {
        let http =
            reqwest::Client::builder().timeout(Duration::from_secs(10)).build().map_err(|_| BankError::Internal)?;
        Ok(Cards { pool, bank, http, config })
    }

    /// Start a card payment into one of the customer's own accounts.
    pub async fn create_order(&self, user_id: Uuid, account_id: Uuid, amount: Cents) -> Result<CardOrder, BankError> {
        if amount <= 0 || amount > MAX_CARD_PAYMENT_MINOR {
            return Err(BankError::InvalidAmount);
        }
        let account = self.bank.get_account_for(user_id, account_id).await?;
        let id = Uuid::new_v4();
        let now = now_secs() as i64;

        // Record our side first, so the provider's webhook can always find it.
        sqlx::query(
            "INSERT INTO card_payments (id, user_id, account_id, amount_minor, currency, status, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 'created', $6, $6)",
        )
        .bind(id)
        .bind(user_id)
        .bind(account_id)
        .bind(amount)
        .bind(&account.currency)
        .bind(now)
        .execute(&self.pool)
        .await?;

        match self.create_provider_order(id, amount, &account.currency).await {
            Ok(provider_order_id) => {
                sqlx::query("UPDATE card_payments SET provider_order_id = $1, updated_at = $2 WHERE id = $3")
                    .bind(&provider_order_id)
                    .bind(now_secs() as i64)
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
                Ok(CardOrder {
                    id,
                    account_id,
                    amount_minor: amount,
                    currency: account.currency,
                    status: "created".into(),
                    provider_order_id: Some(provider_order_id),
                    key_id: self.config.key_id.clone(),
                })
            }
            Err(e) => {
                sqlx::query("UPDATE card_payments SET status = 'failed', updated_at = $1 WHERE id = $2")
                    .bind(now_secs() as i64)
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
                Err(e)
            }
        }
    }

    /// Ask the provider to create an order. Amounts are in minor units (paise).
    async fn create_provider_order(&self, id: Uuid, amount: Cents, currency: &str) -> Result<String, BankError> {
        let response = self
            .http
            .post(format!("{}/v1/orders", self.config.api_base.trim_end_matches('/')))
            .basic_auth(&self.config.key_id, Some(&self.config.key_secret))
            .json(&json!({
                "amount": amount,
                "currency": currency,
                "receipt": id.to_string(),
                "notes": { "order": id.to_string() },
            }))
            .send()
            .await
            .map_err(|e| {
                tracing::error!("card provider request failed: {}", e.without_url());
                BankError::ProviderError
            })?;
        if !response.status().is_success() {
            tracing::error!("card provider refused the order: HTTP {}", response.status());
            return Err(BankError::ProviderError);
        }
        let order: ProviderOrder = response.json().await.map_err(|_| BankError::ProviderError)?;
        if !is_safe_id(&order.id) {
            return Err(BankError::ProviderError);
        }
        Ok(order.id)
    }

    /// One of the customer's own card orders.
    pub async fn get_order(&self, user_id: Uuid, id: Uuid) -> Result<CardOrder, BankError> {
        let row = sqlx::query(
            "SELECT id, account_id, amount_minor, currency, status, provider_order_id
             FROM card_payments WHERE id = $1 AND user_id = $2",
        )
        .bind(id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::OrderNotFound)?;
        Ok(CardOrder {
            id: row.try_get("id")?,
            account_id: row.try_get("account_id")?,
            amount_minor: row.try_get("amount_minor")?,
            currency: row.try_get("currency")?,
            status: row.try_get("status")?,
            provider_order_id: row.try_get("provider_order_id")?,
            key_id: self.config.key_id.clone(),
        })
    }

    /// The provider's webhook. `body` must be the RAW bytes that were sent.
    pub async fn handle_webhook(&self, body: &[u8], signature: &str) -> Result<WebhookOutcome, BankError> {
        if !upi::verify_signature(&self.config.webhook_secret, body, signature) {
            return Err(BankError::BadSignature);
        }
        let event: WebhookEvent = serde_json::from_slice(body).map_err(|_| BankError::InvalidRequest)?;
        let payload = event.payload;
        match event.event.as_str() {
            "payment.captured" => {
                let payment = payload.and_then(|p| p.payment).map(|w| w.entity).ok_or(BankError::InvalidRequest)?;
                if payment.status.as_deref().is_some_and(|s| s != "captured") {
                    return Ok(WebhookOutcome::Ignored);
                }
                self.apply_captured(&payment).await
            }
            "refund.processed" | "refund.failed" => {
                let refund = payload.and_then(|p| p.refund).map(|w| w.entity).ok_or(BankError::InvalidRequest)?;
                self.apply_refund_event(&event.event, &refund).await
            }
            name if name.starts_with("payment.dispute.") => {
                let dispute = payload.and_then(|p| p.dispute).map(|w| w.entity).ok_or(BankError::InvalidRequest)?;
                self.apply_dispute_event(name, &dispute).await
            }
            // payment.failed and the rest: the customer can simply try again on the same order.
            _ => Ok(WebhookOutcome::Ignored),
        }
    }

    async fn apply_captured(&self, payment: &PaymentEntity) -> Result<WebhookOutcome, BankError> {
        let provider_order_id = payment.order_id.as_deref().ok_or(BankError::InvalidRequest)?;
        let mut tx = self.pool.begin().await?;

        // Lock the order so two deliveries of the same webhook cannot both credit.
        let row = sqlx::query(
            "SELECT id, account_id, amount_minor, currency, status
             FROM card_payments WHERE provider_order_id = $1 FOR UPDATE",
        )
        .bind(provider_order_id)
        .fetch_optional(&mut *tx)
        .await?
        // Unknown order: answer with an error so the provider retries later.
        .ok_or(BankError::OrderNotFound)?;

        let id: Uuid = row.try_get("id")?;
        let account_id: Uuid = row.try_get("account_id")?;
        let amount: Cents = row.try_get("amount_minor")?;
        let currency: String = row.try_get("currency")?;
        let status: String = row.try_get("status")?;

        match status.as_str() {
            "captured" => return Ok(WebhookOutcome::AlreadyProcessed),
            "created" => {}
            _ => return Ok(WebhookOutcome::Ignored),
        }

        if payment.amount != amount || payment.currency != currency {
            tracing::error!("card payment {id}: provider reported a different amount or currency; flagged for review");
            sqlx::query(
                "UPDATE card_payments
                 SET status = 'review', updated_at = $1,
                     reported_amount_minor = $2, reported_currency = $3, reported_payment_id = $4
                 WHERE id = $5",
            )
            .bind(now_secs() as i64)
            .bind(payment.amount)
            .bind(&payment.currency)
            .bind(&payment.id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(WebhookOutcome::NeedsReview);
        }

        // Credit and mark captured, together or not at all.
        deposit_in(&mut tx, account_id, amount).await?;
        let marked = sqlx::query(
            "UPDATE card_payments
             SET status = 'captured', provider_payment_id = $1, updated_at = $2, fee_minor = $3, tax_minor = $4
             WHERE id = $5",
        )
        .bind(&payment.id)
        .bind(now_secs() as i64)
        .bind(payment.fee.unwrap_or(0).max(0))
        .bind(payment.tax.unwrap_or(0).max(0))
        .bind(id)
        .execute(&mut *tx)
        .await;
        match marked {
            Ok(_) => {}
            // The same provider payment id was already used by another order.
            Err(e) if is_unique_violation(&e) => return Err(BankError::DuplicateUtr),
            Err(e) => return Err(e.into()),
        }
        tx.commit().await?;
        Ok(WebhookOutcome::Credited)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::testutil::insert_user;
    use axum::http::StatusCode;

    #[sqlx::test]
    async fn order_is_created_at_the_provider_with_the_right_amount(pool: PgPool) {
        let (_, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        assert_eq!(order.provider_order_id.as_deref(), Some("order_49900_INR"));
        assert_eq!(order.key_id, "rzp_test_key");
        assert_eq!(cards.get_order(user, order.id).await.unwrap().status, "created");
    }

    #[sqlx::test]
    async fn provider_failure_is_reported_and_nothing_is_credited(pool: PgPool) {
        let (bank, cards, user, acct) = setup_with(pool, StatusCode::BAD_REQUEST, StatusCode::OK).await;
        assert_eq!(cards.create_order(user, acct, 49_900).await.unwrap_err(), BankError::ProviderError);
        assert_eq!(balance(&bank, user, acct).await, 0);
    }

    #[sqlx::test]
    async fn bad_amounts_and_foreign_accounts_are_refused(pool: PgPool) {
        let (_, cards, user, acct) = setup(pool.clone()).await;
        assert_eq!(cards.create_order(user, acct, 0).await.unwrap_err(), BankError::InvalidAmount);
        assert_eq!(
            cards.create_order(user, acct, MAX_CARD_PAYMENT_MINOR + 1).await.unwrap_err(),
            BankError::InvalidAmount
        );
        let stranger = insert_user(&pool).await;
        assert_eq!(cards.create_order(stranger, acct, 1_000).await.unwrap_err(), BankError::AccountNotFound);
    }

    #[sqlx::test]
    async fn customers_cannot_read_each_others_orders(pool: PgPool) {
        let (_, cards, user, acct) = setup(pool.clone()).await;
        let order = cards.create_order(user, acct, 1_000).await.unwrap();
        let stranger = insert_user(&pool).await;
        assert_eq!(cards.get_order(stranger, order.id).await.unwrap_err(), BankError::OrderNotFound);
    }

    #[sqlx::test]
    async fn captured_webhook_credits_the_account(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        let body = captured_event(order.provider_order_id.as_deref().unwrap(), "pay_1", 49_900, "INR");
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::Credited);
        assert_eq!(balance(&bank, user, acct).await, 49_900);
        assert_eq!(cards.get_order(user, order.id).await.unwrap().status, "captured");
        assert!(bank.verify_chain().await.unwrap().valid);
    }

    #[sqlx::test]
    async fn provider_fees_are_recorded_but_the_customer_gets_the_full_amount(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 100_000).await.unwrap();
        let body = captured_event_with_fees(order.provider_order_id.as_deref().unwrap(), "pay_1", 100_000, 2_000, 360);
        deliver(&cards, &body).await.unwrap();
        assert_eq!(balance(&bank, user, acct).await, 100_000);
        let report = cards.report().await.unwrap();
        let inr = &report.by_currency["INR"];
        assert_eq!((inr.captured_count, inr.captured_minor, inr.fees_minor, inr.tax_minor), (1, 100_000, 2_000, 360));
    }

    #[sqlx::test]
    async fn retried_webhook_credits_only_once(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        let body = captured_event(order.provider_order_id.as_deref().unwrap(), "pay_1", 49_900, "INR");
        deliver(&cards, &body).await.unwrap();
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::AlreadyProcessed);
        assert_eq!(balance(&bank, user, acct).await, 49_900);
    }

    #[sqlx::test]
    async fn simultaneous_deliveries_credit_only_once(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        let body = captured_event(order.provider_order_id.as_deref().unwrap(), "pay_1", 49_900, "INR");
        let handles: Vec<_> = (0..5)
            .map(|_| {
                let (cards, body) = (cards.clone(), body.clone());
                tokio::spawn(async move { deliver(&cards, &body).await })
            })
            .collect();
        for h in handles {
            h.await.unwrap().unwrap();
        }
        assert_eq!(balance(&bank, user, acct).await, 49_900);
    }

    #[sqlx::test]
    async fn forged_webhook_is_rejected(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        let body = captured_event(order.provider_order_id.as_deref().unwrap(), "pay_1", 49_900, "INR");
        assert_eq!(cards.handle_webhook(&body, "deadbeef").await.unwrap_err(), BankError::BadSignature);
        assert_eq!(cards.handle_webhook(&body, "").await.unwrap_err(), BankError::BadSignature);
        let wrong_key = upi::sign(b"some other secret entirely 1234567", &body);
        assert_eq!(cards.handle_webhook(&body, &wrong_key).await.unwrap_err(), BankError::BadSignature);
        assert_eq!(balance(&bank, user, acct).await, 0);
    }

    #[sqlx::test]
    async fn wrong_amount_is_flagged_for_review_and_not_credited(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        let provider_order = order.provider_order_id.as_deref().unwrap();
        assert_eq!(
            deliver(&cards, &captured_event(provider_order, "pay_1", 100, "INR")).await.unwrap(),
            WebhookOutcome::NeedsReview
        );
        assert_eq!(balance(&bank, user, acct).await, 0);
        assert_eq!(cards.get_order(user, order.id).await.unwrap().status, "review");
        let items = cards.review_items().await.unwrap();
        assert_eq!((items.len(), items[0].kind), (1, "payment"));
    }

    #[sqlx::test]
    async fn wrong_currency_is_flagged_for_review(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        let body = captured_event(order.provider_order_id.as_deref().unwrap(), "pay_1", 49_900, "USD");
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::NeedsReview);
        assert_eq!(balance(&bank, user, acct).await, 0);
    }

    #[sqlx::test]
    async fn unknown_order_is_an_error_so_the_provider_retries(pool: PgPool) {
        let (_, cards, ..) = setup(pool).await;
        let body = captured_event("order_unknown", "pay_1", 100, "INR");
        assert_eq!(deliver(&cards, &body).await.unwrap_err(), BankError::OrderNotFound);
    }

    #[sqlx::test]
    async fn failed_payment_event_changes_nothing_and_a_retry_can_still_succeed(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        let provider_order = order.provider_order_id.clone().unwrap();
        let failed = serde_json::json!({"event": "payment.failed", "payload": {"payment": {"entity": {
            "id": "pay_bad", "order_id": provider_order, "amount": 49_900, "currency": "INR", "status": "failed"
        }}}})
        .to_string()
        .into_bytes();
        assert_eq!(deliver(&cards, &failed).await.unwrap(), WebhookOutcome::Ignored);
        assert_eq!(balance(&bank, user, acct).await, 0);
        // The customer tries another card on the same order and it works.
        let ok = captured_event(&provider_order, "pay_good", 49_900, "INR");
        assert_eq!(deliver(&cards, &ok).await.unwrap(), WebhookOutcome::Credited);
        assert_eq!(balance(&bank, user, acct).await, 49_900);
    }

    #[sqlx::test]
    async fn garbage_body_with_a_valid_signature_is_rejected(pool: PgPool) {
        let (_, cards, ..) = setup(pool).await;
        assert_eq!(deliver(&cards, b"not json").await.unwrap_err(), BankError::InvalidRequest);
    }

    #[sqlx::test]
    async fn one_provider_payment_cannot_credit_two_orders(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        let o1 = cards.create_order(user, acct, 1_000).await.unwrap();
        // A second order with a different amount gets a different fake provider id.
        let o2 = cards.create_order(user, acct, 2_000).await.unwrap();
        deliver(&cards, &captured_event(o1.provider_order_id.as_deref().unwrap(), "pay_same", 1_000, "INR"))
            .await
            .unwrap();
        let second =
            deliver(&cards, &captured_event(o2.provider_order_id.as_deref().unwrap(), "pay_same", 2_000, "INR")).await;
        assert_eq!(second.unwrap_err(), BankError::DuplicateUtr);
        assert_eq!(balance(&bank, user, acct).await, 1_000);
    }
}
