//! How an administrator settles a review item. Every action here is meant to be
//! recorded in the audit log by the caller (routes.rs does this BEFORE calling).

use super::disputes::{hold, set_status};
use super::refunds::{reverse_refund_in, set_refund_status};
use super::*;
use crate::bank::credit_in;
use crate::models::TransactionKind;
use crate::receivables::create_and_sweep;

impl Cards {
    /// `kind` is "payment", "refund" or "dispute".
    pub async fn resolve_review(&self, kind: &str, id: Uuid, action: &str) -> Result<(), BankError> {
        match kind {
            "payment" => self.resolve_payment(id, action).await,
            "refund" => self.resolve_refund(id, action).await,
            "dispute" => self.resolve_dispute(id, action).await,
            _ => Err(BankError::InvalidAction),
        }
    }

    /// A payment whose reported amount did not match the order.
    ///   credit: accept what the provider really captured and credit exactly that.
    ///   reject: do not credit; the money is at the provider and must be refunded there.
    async fn resolve_payment(&self, id: Uuid, action: &str) -> Result<(), BankError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT account_id, status, currency, reported_amount_minor, reported_currency, reported_payment_id
             FROM card_payments WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        let status: String = row.try_get("status")?;
        if status != "review" {
            return Err(BankError::AlreadyResolved);
        }
        match action {
            "credit" => {
                let amount: Option<Cents> = row.try_get("reported_amount_minor")?;
                let reported_currency: Option<String> = row.try_get("reported_currency")?;
                let payment_id: Option<String> = row.try_get("reported_payment_id")?;
                let currency: String = row.try_get("currency")?;
                let (Some(amount), Some(payment_id)) = (amount, payment_id) else {
                    return Err(BankError::InvalidAction);
                };
                if reported_currency.as_deref() != Some(currency.as_str()) || amount <= 0 {
                    return Err(BankError::InvalidAction); // a different currency cannot be credited here
                }
                credit_in(&mut tx, row.try_get("account_id")?, amount, TransactionKind::Deposit).await?;
                let marked = sqlx::query(
                    "UPDATE card_payments SET status = 'captured', provider_payment_id = $1, updated_at = $2 WHERE id = $3",
                )
                .bind(payment_id)
                .bind(now_secs() as i64)
                .bind(id)
                .execute(&mut *tx)
                .await;
                match marked {
                    Ok(_) => {}
                    Err(e) if is_unique_violation(&e) => return Err(BankError::DuplicateUtr),
                    Err(e) => return Err(e.into()),
                }
            }
            "reject" => {
                sqlx::query("UPDATE card_payments SET status = 'rejected', updated_at = $1 WHERE id = $2")
                    .bind(now_secs() as i64)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            _ => return Err(BankError::InvalidAction),
        }
        tx.commit().await?;
        Ok(())
    }

    /// A refund whose outcome is unclear.
    ///   confirm_processed: the refund did happen at the provider.
    ///   mark_failed: it did not happen; the money goes back to the customer's account.
    async fn resolve_refund(&self, id: Uuid, action: &str) -> Result<(), BankError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT r.status, r.origin, r.amount_minor, p.account_id
             FROM refunds r JOIN card_payments p ON p.id = r.card_payment_id
             WHERE r.id = $1 FOR UPDATE OF r",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        let status: String = row.try_get("status")?;
        if status != "review" {
            return Err(BankError::AlreadyResolved);
        }
        let origin: String = row.try_get("origin")?;
        let amount: Cents = row.try_get("amount_minor")?;
        let account_id: Uuid = row.try_get("account_id")?;
        match (action, origin.as_str()) {
            // We already took the money when we started it.
            ("confirm_processed", "admin") => set_refund_status(&mut tx, id, "processed", None).await?,
            // The provider refunded on its own and we never took the money: take it now (or owe it).
            ("confirm_processed", _) => {
                match crate::bank::debit_in(&mut tx, account_id, amount, TransactionKind::Refund).await {
                    Ok(_) => {}
                    Err(BankError::InsufficientFunds) => {
                        create_and_sweep(&mut tx, account_id, amount, "refund", "refund confirmed on spent money")
                            .await?;
                    }
                    Err(other) => return Err(other),
                }
                set_refund_status(&mut tx, id, "processed", None).await?;
            }
            ("mark_failed", "admin") => {
                reverse_refund_in(&mut tx, id).await?;
            }
            ("mark_failed", _) => set_refund_status(&mut tx, id, "failed", None).await?,
            _ => return Err(BankError::InvalidAction),
        }
        tx.commit().await?;
        Ok(())
    }

    /// A dispute we could not hold money for.
    ///   retry_hold: try to hold the amount again (works once the customer has money).
    ///   dismiss: close it without money moving; the administrator accepts the risk.
    async fn resolve_dispute(&self, id: Uuid, action: &str) -> Result<(), BankError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT d.status, d.amount_minor, p.account_id
             FROM disputes d JOIN card_payments p ON p.id = d.card_payment_id
             WHERE d.id = $1 FOR UPDATE OF d",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        let status: String = row.try_get("status")?;
        if status != "review" {
            return Err(BankError::AlreadyResolved);
        }
        match action {
            "retry_hold" => {
                if !hold(&mut tx, row.try_get("account_id")?, row.try_get("amount_minor")?).await? {
                    return Err(BankError::InsufficientFunds);
                }
                set_status(&mut tx, id, "open").await?;
            }
            "dismiss" => set_status(&mut tx, id, "won").await?,
            _ => return Err(BankError::InvalidAction),
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    async fn flagged(pool: PgPool) -> (Bank, Cards, Uuid, Uuid, CardOrder) {
        let (bank, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        // The provider reports 50,000 for an order of 49,900.
        let body = captured_event(order.provider_order_id.as_deref().unwrap(), "pay_1", 50_000, "INR");
        assert_eq!(deliver(&cards, &body).await.unwrap(), WebhookOutcome::NeedsReview);
        (bank, cards, user, acct, order)
    }

    #[sqlx::test]
    async fn crediting_a_mismatched_payment_credits_what_the_provider_really_took(pool: PgPool) {
        let (bank, cards, user, acct, order) = flagged(pool).await;
        cards.resolve_review("payment", order.id, "credit").await.unwrap();
        assert_eq!(balance(&bank, user, acct).await, 50_000);
        assert_eq!(cards.get_order(user, order.id).await.unwrap().status, "captured");
        assert_eq!(cards.resolve_review("payment", order.id, "credit").await.unwrap_err(), BankError::AlreadyResolved);
        assert!(cards.review_items().await.unwrap().is_empty());
    }

    #[sqlx::test]
    async fn rejecting_a_mismatched_payment_credits_nothing(pool: PgPool) {
        let (bank, cards, user, acct, order) = flagged(pool).await;
        cards.resolve_review("payment", order.id, "reject").await.unwrap();
        assert_eq!(balance(&bank, user, acct).await, 0);
        assert_eq!(cards.get_order(user, order.id).await.unwrap().status, "rejected");
    }

    #[sqlx::test]
    async fn a_currency_mismatch_cannot_be_credited(pool: PgPool) {
        let (_, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 49_900).await.unwrap();
        let body = captured_event(order.provider_order_id.as_deref().unwrap(), "pay_1", 49_900, "USD");
        deliver(&cards, &body).await.unwrap();
        assert_eq!(cards.resolve_review("payment", order.id, "credit").await.unwrap_err(), BankError::InvalidAction);
        assert_eq!(cards.resolve_review("payment", order.id, "bogus").await.unwrap_err(), BankError::InvalidAction);
        assert_eq!(cards.resolve_review("nonsense", order.id, "credit").await.unwrap_err(), BankError::InvalidAction);
    }

    #[sqlx::test]
    async fn unclear_refund_can_be_confirmed_or_marked_failed(pool: PgPool) {
        let (bank, cards, user, acct) =
            setup_with(pool, axum::http::StatusCode::OK, axum::http::StatusCode::INTERNAL_SERVER_ERROR).await;
        let order = paid_order(&cards, user, acct, 100_000, "pay_1").await;
        let first = cards.refund(order.id, Some(40_000)).await.unwrap();
        let second = cards.refund(order.id, Some(30_000)).await.unwrap();
        assert_eq!((first.status.as_str(), second.status.as_str()), ("review", "review"));
        assert_eq!(balance(&bank, user, acct).await, 30_000);

        cards.resolve_review("refund", first.id, "confirm_processed").await.unwrap();
        assert_eq!(balance(&bank, user, acct).await, 30_000); // stays debited
        cards.resolve_review("refund", second.id, "mark_failed").await.unwrap();
        assert_eq!(balance(&bank, user, acct).await, 60_000); // given back
        assert!(cards.review_items().await.unwrap().is_empty());
        assert!(bank.verify_chain().await.unwrap().valid);
    }

    #[sqlx::test]
    async fn a_review_dispute_can_be_held_later_or_dismissed(pool: PgPool) {
        let (bank, cards, user, acct) = setup(pool).await;
        paid_order(&cards, user, acct, 100_000, "pay_1").await;
        bank.withdraw(user, acct, 100_000).await.unwrap();
        deliver(&cards, &dispute_event("payment.dispute.created", "d1", "pay_1", 100_000)).await.unwrap();
        deliver(&cards, &dispute_event("payment.dispute.created", "d2", "pay_1", 1_000)).await.unwrap();
        let items = cards.review_items().await.unwrap();
        assert_eq!(items.len(), 2);

        let first = items.iter().find(|i| i.provider_id.as_deref() == Some("d1")).unwrap().id;
        let second = items.iter().find(|i| i.provider_id.as_deref() == Some("d2")).unwrap().id;
        assert_eq!(
            cards.resolve_review("dispute", first, "retry_hold").await.unwrap_err(),
            BankError::InsufficientFunds
        );
        bank.deposit(acct, 100_000).await.unwrap();
        cards.resolve_review("dispute", first, "retry_hold").await.unwrap();
        assert_eq!(balance(&bank, user, acct).await, 0);
        cards.resolve_review("dispute", second, "dismiss").await.unwrap();
        assert!(cards.review_items().await.unwrap().is_empty());
    }
}
