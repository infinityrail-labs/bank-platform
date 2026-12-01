//! Refunds: sending money back to the customer's card.
//!
//! The order of events is chosen to protect the bank:
//!   1. In ONE database transaction we check how much is still refundable and
//!      DEBIT the customer's account (so they cannot spend it meanwhile), and
//!      record the refund as `pending`.
//!   2. Then we ask the provider to refund the card.
//!        - provider says no (HTTP 4xx)  -> we put the money back, status `failed`.
//!        - provider unreachable / 5xx   -> we cannot know if it happened, so we keep
//!          the money held and mark `review` for a human. (Putting it back could
//!          pay the customer twice.)
//!        - provider accepts             -> stays `pending` until its webhook says `processed`.
//!   3. The provider's `refund.processed` / `refund.failed` webhooks finish the story.
//!
//! A refund started in the provider's dashboard (not by us) arrives as `refund.processed`
//! for an id we do not know. We debit the account then; if the customer's balance is too
//! low, whatever is there is collected and the rest becomes a receivable (receivables.rs).

use sqlx::PgConnection;

use super::*;
use crate::bank::{credit_in, debit_in};
use crate::models::TransactionKind;
use crate::receivables::create_and_sweep;

#[derive(Debug, Clone, Serialize)]
pub struct Refund {
    pub id: Uuid,
    pub card_payment_id: Uuid,
    pub provider_refund_id: Option<String>,
    pub amount_minor: Cents,
    pub status: String,
    pub origin: String,
}

enum ProviderRefund {
    /// The provider accepted it and gave this refund id.
    Created(String),
    /// The provider definitely refused.
    Rejected,
    /// No clear answer (timeout, server error): it may or may not have happened.
    Unknown,
}

impl Cards {
    /// Admin action: refund a captured payment, fully (amount = None) or partly.
    pub async fn refund(&self, card_payment_id: Uuid, amount: Option<Cents>) -> Result<Refund, BankError> {
        let refund_id = Uuid::new_v4();
        let now = now_secs() as i64;
        let mut tx = self.pool.begin().await?;

        // Lock the payment so two refund requests cannot both use the same remaining amount.
        let row = sqlx::query(
            "SELECT account_id, amount_minor, status, provider_payment_id
             FROM card_payments WHERE id = $1 FOR UPDATE",
        )
        .bind(card_payment_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(BankError::OrderNotFound)?;
        let account_id: Uuid = row.try_get("account_id")?;
        let total: Cents = row.try_get("amount_minor")?;
        let status: String = row.try_get("status")?;
        let provider_payment_id: Option<String> = row.try_get("provider_payment_id")?;
        let provider_payment_id = match provider_payment_id {
            Some(id) if status == "captured" && is_safe_id(&id) => id,
            _ => return Err(BankError::NotRefundable),
        };

        let remaining = total - refunded_so_far(&mut tx, card_payment_id).await?;
        let amount = amount.unwrap_or(remaining);
        if amount <= 0 || amount > remaining {
            return Err(BankError::InvalidAmount);
        }

        // Take the money out of the account first (fails cleanly if it was already spent).
        debit_in(&mut tx, account_id, amount, TransactionKind::Refund).await?;
        sqlx::query(
            "INSERT INTO refunds (id, card_payment_id, amount_minor, status, origin, created_at, updated_at)
             VALUES ($1, $2, $3, 'pending', 'admin', $4, $4)",
        )
        .bind(refund_id)
        .bind(card_payment_id)
        .bind(amount)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        // Now ask the provider.
        let mut refund = Refund {
            id: refund_id,
            card_payment_id,
            provider_refund_id: None,
            amount_minor: amount,
            status: "pending".into(),
            origin: "admin".into(),
        };
        match self.create_provider_refund(refund_id, &provider_payment_id, amount).await {
            ProviderRefund::Created(provider_refund_id) => {
                sqlx::query("UPDATE refunds SET provider_refund_id = $1, updated_at = $2 WHERE id = $3")
                    .bind(&provider_refund_id)
                    .bind(now_secs() as i64)
                    .bind(refund_id)
                    .execute(&self.pool)
                    .await?;
                refund.provider_refund_id = Some(provider_refund_id);
                Ok(refund)
            }
            ProviderRefund::Rejected => {
                let mut tx = self.pool.begin().await?;
                reverse_refund_in(&mut tx, refund_id).await?;
                tx.commit().await?;
                Err(BankError::ProviderError)
            }
            ProviderRefund::Unknown => {
                sqlx::query("UPDATE refunds SET status = 'review', updated_at = $1 WHERE id = $2")
                    .bind(now_secs() as i64)
                    .bind(refund_id)
                    .execute(&self.pool)
                    .await?;
                refund.status = "review".into();
                Ok(refund)
            }
        }
    }

    async fn create_provider_refund(&self, id: Uuid, provider_payment_id: &str, amount: Cents) -> ProviderRefund {
        let url = format!("{}/v1/payments/{}/refund", self.config.api_base.trim_end_matches('/'), provider_payment_id);
        let response = self
            .http
            .post(url)
            .basic_auth(&self.config.key_id, Some(&self.config.key_secret))
            .json(&json!({
                "amount": amount,
                "receipt": id.to_string(),
                "notes": { "refund": id.to_string() },
            }))
            .send()
            .await;
        let response = match response {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("card provider refund request failed: {}", e.without_url());
                return ProviderRefund::Unknown;
            }
        };
        let status = response.status();
        // 408 and 429 mean "try again later", not "no".
        if status.is_client_error() && status.as_u16() != 408 && status.as_u16() != 429 {
            tracing::error!("card provider refused the refund: HTTP {status}");
            return ProviderRefund::Rejected;
        }
        if !status.is_success() {
            return ProviderRefund::Unknown;
        }
        match response.json::<ProviderOrder>().await {
            Ok(created) if is_safe_id(&created.id) => ProviderRefund::Created(created.id),
            _ => ProviderRefund::Unknown,
        }
    }

    /// A refund event from the provider's webhook.
    pub(super) async fn apply_refund_event(&self, event: &str, e: &RefundEntity) -> Result<WebhookOutcome, BankError> {
        if e.amount <= 0 {
            return Err(BankError::InvalidRequest);
        }
        let our_id = e
            .notes
            .as_ref()
            .and_then(|n| n.get("refund"))
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok());

        let mut tx = self.pool.begin().await?;
        // Deliveries for the same provider refund wait for each other.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("refund|{}", e.id))
            .execute(&mut *tx)
            .await?;
        let existing =
            sqlx::query("SELECT id, status, origin FROM refunds WHERE id = $1 OR provider_refund_id = $2 FOR UPDATE")
                .bind(our_id)
                .bind(&e.id)
                .fetch_optional(&mut *tx)
                .await?;

        match (event, existing) {
            ("refund.processed", Some(row)) => {
                let id: Uuid = row.try_get("id")?;
                let status: String = row.try_get("status")?;
                let origin: String = row.try_get("origin")?;
                match (origin.as_str(), status.as_str()) {
                    (_, "processed") => Ok(WebhookOutcome::AlreadyProcessed),
                    ("admin", "pending" | "review") => {
                        set_refund_status(&mut tx, id, "processed", Some(&e.id)).await?;
                        tx.commit().await?;
                        Ok(WebhookOutcome::Refunded)
                    }
                    // We had put the money back, yet the provider did refund: a human must sort it out.
                    ("admin", _) => {
                        set_refund_status(&mut tx, id, "review", Some(&e.id)).await?;
                        tx.commit().await?;
                        Ok(WebhookOutcome::NeedsReview)
                    }
                    // A provider-started refund we could not debit earlier. Still waiting for a human.
                    _ => Ok(WebhookOutcome::NeedsReview),
                }
            }
            ("refund.processed", None) => self.apply_external_refund(tx, e).await,
            ("refund.failed", Some(row)) => {
                let id: Uuid = row.try_get("id")?;
                let status: String = row.try_get("status")?;
                let origin: String = row.try_get("origin")?;
                if origin == "admin" && (status == "pending" || status == "review") {
                    reverse_refund_in(&mut tx, id).await?;
                    tx.commit().await?;
                    Ok(WebhookOutcome::RefundReversed)
                } else {
                    Ok(WebhookOutcome::Ignored)
                }
            }
            _ => Ok(WebhookOutcome::Ignored),
        }
    }

    /// A refund the provider made on its own (for example from its dashboard).
    async fn apply_external_refund(
        &self,
        mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
        e: &RefundEntity,
    ) -> Result<WebhookOutcome, BankError> {
        // Unknown payment: answer with an error so the provider retries later.
        let payment = sqlx::query(
            "SELECT id, account_id, amount_minor FROM card_payments WHERE provider_payment_id = $1 FOR UPDATE",
        )
        .bind(&e.payment_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(BankError::OrderNotFound)?;
        let payment_id: Uuid = payment.try_get("id")?;
        let account_id: Uuid = payment.try_get("account_id")?;
        let total: Cents = payment.try_get("amount_minor")?;

        let fits = e.amount <= total - refunded_so_far(&mut tx, payment_id).await?;
        let status = if !fits {
            // More than was ever paid: the numbers disagree, a person must look.
            "review"
        } else {
            match debit_in(&mut tx, account_id, e.amount, TransactionKind::Refund).await {
                Ok(_) => "processed",
                Err(BankError::InsufficientFunds) => {
                    // The money is already gone: collect what is there, owe the rest.
                    create_and_sweep(&mut tx, account_id, e.amount, "refund", "provider refund on spent money").await?;
                    "processed"
                }
                Err(other) => return Err(other),
            }
        };
        let now = now_secs() as i64;
        sqlx::query(
            "INSERT INTO refunds (id, card_payment_id, provider_refund_id, amount_minor, status, origin, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 'provider', $6, $6)",
        )
        .bind(Uuid::new_v4())
        .bind(payment_id)
        .bind(&e.id)
        .bind(e.amount)
        .bind(status)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(if status == "processed" { WebhookOutcome::Refunded } else { WebhookOutcome::NeedsReview })
    }
}

/// How much of this payment is already refunded or being refunded.
async fn refunded_so_far(conn: &mut PgConnection, card_payment_id: Uuid) -> Result<Cents, BankError> {
    let taken: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_minor), 0)::bigint FROM refunds WHERE card_payment_id = $1 AND status <> 'failed'",
    )
    .bind(card_payment_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(taken)
}

pub(super) async fn set_refund_status(
    conn: &mut PgConnection,
    id: Uuid,
    status: &str,
    provider_refund_id: Option<&str>,
) -> Result<(), BankError> {
    sqlx::query(
        "UPDATE refunds SET status = $1, provider_refund_id = COALESCE(provider_refund_id, $2), updated_at = $3 WHERE id = $4",
    )
    .bind(status)
    .bind(provider_refund_id)
    .bind(now_secs() as i64)
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Put a failed refund's money back on the account. Only an admin-started refund that is
/// still pending/review had its money taken, so only those are reversed. Safe to call twice.
pub(super) async fn reverse_refund_in(conn: &mut PgConnection, refund_id: Uuid) -> Result<bool, BankError> {
    let row = sqlx::query(
        "SELECT r.status, r.origin, r.amount_minor, p.account_id
         FROM refunds r JOIN card_payments p ON p.id = r.card_payment_id
         WHERE r.id = $1 FOR UPDATE OF r",
    )
    .bind(refund_id)
    .fetch_one(&mut *conn)
    .await?;
    let status: String = row.try_get("status")?;
    let origin: String = row.try_get("origin")?;
    if origin != "admin" || !(status == "pending" || status == "review") {
        return Ok(false);
    }
    let amount: Cents = row.try_get("amount_minor")?;
    let account_id: Uuid = row.try_get("account_id")?;
    credit_in(conn, account_id, amount, TransactionKind::RefundReversal).await?;
    set_refund_status(conn, refund_id, "failed", None).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use axum::http::StatusCode;

    /// A payment of 1000.00 INR, already confirmed by the provider.
    async fn paid(pool: PgPool) -> (Bank, Cards, Uuid, Uuid, CardOrder) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = paid_order(&cards, user, acct, 100_000, "pay_1").await;
        (bank, cards, user, acct, order)
    }

    #[sqlx::test]
    async fn full_refund_debits_first_then_the_provider_confirms(pool: PgPool) {
        let (bank, cards, user, acct, order) = paid(pool).await;
        let refund = cards.refund(order.id, None).await.unwrap();
        assert_eq!((refund.status.as_str(), refund.amount_minor), ("pending", 100_000));
        assert_eq!(refund.provider_refund_id.as_deref(), Some("rfnd_pay_1_100000"));
        assert_eq!(balance(&bank, user, acct).await, 0); // already held

        let body = refund_event("refund.processed", "rfnd_pay_1_100000", "pay_1", 100_000, Some(refund.id));
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::Refunded);
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::AlreadyProcessed);
        assert_eq!(balance(&bank, user, acct).await, 0);
        assert!(bank.verify_chain().await.unwrap().valid);
    }

    #[sqlx::test]
    async fn partial_refunds_cannot_add_up_to_more_than_the_payment(pool: PgPool) {
        let (bank, cards, user, acct, order) = paid(pool).await;
        cards.refund(order.id, Some(60_000)).await.unwrap();
        assert_eq!(cards.refund(order.id, Some(50_000)).await.unwrap_err(), BankError::InvalidAmount);
        cards.refund(order.id, Some(40_000)).await.unwrap();
        assert_eq!(cards.refund(order.id, None).await.unwrap_err(), BankError::InvalidAmount);
        assert_eq!(balance(&bank, user, acct).await, 0);
    }

    #[sqlx::test]
    async fn only_a_captured_payment_can_be_refunded(pool: PgPool) {
        let (_, cards, user, acct) = setup(pool).await;
        let unpaid = cards.create_order(user, acct, 1_000).await.unwrap();
        assert_eq!(cards.refund(unpaid.id, None).await.unwrap_err(), BankError::NotRefundable);
        assert_eq!(cards.refund(Uuid::new_v4(), None).await.unwrap_err(), BankError::OrderNotFound);
    }

    #[sqlx::test]
    async fn refund_is_refused_when_the_customer_already_spent_the_money(pool: PgPool) {
        let (bank, cards, user, acct, order) = paid(pool).await;
        bank.withdraw(user, acct, 90_000).await.unwrap();
        assert_eq!(cards.refund(order.id, None).await.unwrap_err(), BankError::InsufficientFunds);
        assert_eq!(balance(&bank, user, acct).await, 10_000);
        // Nothing was recorded, so a smaller refund still works.
        cards.refund(order.id, Some(10_000)).await.unwrap();
    }

    #[sqlx::test]
    async fn provider_saying_no_puts_the_money_back(pool: PgPool) {
        let (bank, cards, user, acct) = setup_with(pool, StatusCode::OK, StatusCode::BAD_REQUEST).await;
        let order = paid_order(&cards, user, acct, 100_000, "pay_1").await;
        assert_eq!(cards.refund(order.id, None).await.unwrap_err(), BankError::ProviderError);
        assert_eq!(balance(&bank, user, acct).await, 100_000);
        // The failed attempt does not use up the refundable amount.
        assert_eq!(
            cards.refund(order.id, None).await.unwrap_err(),
            BankError::ProviderError // still refused by the fake, but it got as far as asking again
        );
    }

    #[sqlx::test]
    async fn unclear_provider_answer_keeps_the_money_held_for_review(pool: PgPool) {
        let (bank, cards, user, acct) = setup_with(pool, StatusCode::OK, StatusCode::INTERNAL_SERVER_ERROR).await;
        let order = paid_order(&cards, user, acct, 100_000, "pay_1").await;
        let refund = cards.refund(order.id, None).await.unwrap();
        assert_eq!(refund.status, "review");
        assert_eq!(balance(&bank, user, acct).await, 0); // NOT put back: the refund may have happened
        assert_eq!(cards.review_items().await.unwrap().len(), 1);
        // The provider later confirms it did happen: the review item resolves.
        let body = refund_event("refund.processed", "rfnd_x", "pay_1", 100_000, Some(refund.id));
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::Refunded);
        assert!(cards.review_items().await.unwrap().is_empty());
    }

    #[sqlx::test]
    async fn refund_failed_webhook_puts_the_money_back_once(pool: PgPool) {
        let (bank, cards, user, acct, order) = paid(pool).await;
        let refund = cards.refund(order.id, None).await.unwrap();
        let body = refund_event("refund.failed", "rfnd_pay_1_100000", "pay_1", 100_000, Some(refund.id));
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::RefundReversed);
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::Ignored);
        assert_eq!(balance(&bank, user, acct).await, 100_000);
        assert!(bank.verify_chain().await.unwrap().valid);
    }

    #[sqlx::test]
    async fn refund_started_in_the_provider_dashboard_is_debited(pool: PgPool) {
        let (bank, cards, user, acct, _) = paid(pool).await;
        let body = refund_event("refund.processed", "rfnd_dash", "pay_1", 30_000, None);
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::Refunded);
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::AlreadyProcessed);
        assert_eq!(balance(&bank, user, acct).await, 70_000);
    }

    #[sqlx::test]
    async fn dashboard_refund_on_spent_money_collects_what_is_left_and_records_the_debt(pool: PgPool) {
        let (bank, cards, user, acct, _) = paid(pool).await;
        bank.withdraw(user, acct, 90_000).await.unwrap();
        let body = refund_event("refund.processed", "rfnd_dash", "pay_1", 30_000, None);
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::Refunded);
        assert_eq!(balance(&bank, user, acct).await, 0);
        let owed = &bank.receivables(true).await.unwrap()[0];
        assert_eq!((owed.amount_minor, owed.collected_minor), (30_000, 10_000));
    }

    #[sqlx::test]
    async fn dashboard_refund_larger_than_the_payment_goes_to_review(pool: PgPool) {
        let (bank, cards, user, acct, _) = paid(pool).await;
        let body = refund_event("refund.processed", "rfnd_dash", "pay_1", 150_000, None);
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::NeedsReview);
        assert_eq!(balance(&bank, user, acct).await, 100_000);
        assert_eq!(cards.review_items().await.unwrap()[0].kind, "refund");
    }

    #[sqlx::test]
    async fn simultaneous_refund_requests_cannot_refund_more_than_was_paid(pool: PgPool) {
        let (bank, cards, user, acct, order) = paid(pool).await;
        let handles: Vec<_> = (0..5)
            .map(|_| {
                let cards = cards.clone();
                tokio::spawn(async move { cards.refund(order.id, None).await })
            })
            .collect();
        let mut succeeded = 0;
        for h in handles {
            if h.await.unwrap().is_ok() {
                succeeded += 1;
            }
        }
        assert_eq!(succeeded, 1);
        assert_eq!(balance(&bank, user, acct).await, 0);
    }
}
