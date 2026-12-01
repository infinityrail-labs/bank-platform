//! Disputes (chargebacks): the cardholder's bank asks for the money back.
//!
//! Policy, chosen to protect the bank:
//!
//! - dispute OPENED: HOLD the disputed amount right away (debit the account, status `open`),
//!   so the customer cannot spend money that may be taken back.
//! - dispute WON: give the held amount back (status `won`).
//! - dispute LOST: the held amount stays debited for good (status `lost`).
//! - If the balance is already too low to hold the amount, nothing is debited and the
//!   dispute is marked `review` (an admin can retry the hold or dismiss it).
//! - When a dispute is LOST and the money cannot be taken in full, the whole amount becomes
//!   a receivable (receivables.rs): whatever the balance has is collected now, the rest later.
//!
//! Events can arrive twice or out of order; each combination is handled below.

use super::*;
use crate::bank::{credit_in, debit_in};
use crate::models::TransactionKind;
use crate::receivables::create_and_sweep;

impl Cards {
    /// A `payment.dispute.*` event from the provider's webhook.
    pub(super) async fn apply_dispute_event(
        &self,
        event: &str,
        d: &DisputeEntity,
    ) -> Result<WebhookOutcome, BankError> {
        let kind = event.strip_prefix("payment.dispute.").unwrap_or("");
        if d.amount <= 0 {
            return Err(BankError::InvalidRequest);
        }
        let mut tx = self.pool.begin().await?;

        // Unknown payment: answer with an error so the provider retries later.
        let payment = sqlx::query("SELECT id, account_id FROM card_payments WHERE provider_payment_id = $1")
            .bind(&d.payment_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(BankError::OrderNotFound)?;
        let payment_id: Uuid = payment.try_get("id")?;
        let account_id: Uuid = payment.try_get("account_id")?;

        // Deliveries for the same dispute wait for each other.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("dispute|{}", d.id))
            .execute(&mut *tx)
            .await?;
        let existing = sqlx::query("SELECT id, status FROM disputes WHERE provider_dispute_id = $1 FOR UPDATE")
            .bind(&d.id)
            .fetch_optional(&mut *tx)
            .await?;
        let existing: Option<(Uuid, String)> = match existing {
            Some(row) => Some((row.try_get("id")?, row.try_get("status")?)),
            None => None,
        };

        let outcome = match (kind, existing) {
            // ---- the dispute is opened, or moves through review stages ----
            ("created" | "under_review" | "action_required", None) => {
                if hold(&mut tx, account_id, d.amount).await? {
                    insert_dispute(&mut tx, payment_id, d, "open").await?;
                    WebhookOutcome::DisputeHeld
                } else {
                    insert_dispute(&mut tx, payment_id, d, "review").await?;
                    WebhookOutcome::NeedsReview
                }
            }
            ("created" | "under_review" | "action_required", Some(_)) => WebhookOutcome::AlreadyProcessed,

            // ---- we won ----
            ("won", None) => {
                insert_dispute(&mut tx, payment_id, d, "won").await?;
                WebhookOutcome::DisputeReleased
            }
            ("won", Some((id, status))) => match status.as_str() {
                "open" => {
                    credit_in(&mut tx, account_id, d.amount, TransactionKind::ChargebackReversal).await?;
                    set_status(&mut tx, id, "won").await?;
                    WebhookOutcome::DisputeReleased
                }
                "review" => {
                    // Nothing was ever held, so nothing to give back.
                    set_status(&mut tx, id, "won").await?;
                    WebhookOutcome::DisputeReleased
                }
                _ => WebhookOutcome::AlreadyProcessed, // already won or lost: first decision stands
            },

            // ---- we lost ----
            ("lost", None) => {
                if !hold(&mut tx, account_id, d.amount).await? {
                    create_and_sweep(&mut tx, account_id, d.amount, "dispute", "lost dispute, balance too low").await?;
                }
                insert_dispute(&mut tx, payment_id, d, "lost").await?;
                WebhookOutcome::DisputeLost
            }
            ("lost", Some((id, status))) => match status.as_str() {
                "open" => {
                    set_status(&mut tx, id, "lost").await?;
                    WebhookOutcome::DisputeLost
                }
                "review" => {
                    if !hold(&mut tx, account_id, d.amount).await? {
                        create_and_sweep(&mut tx, account_id, d.amount, "dispute", "lost dispute, balance too low")
                            .await?;
                    }
                    set_status(&mut tx, id, "lost").await?;
                    WebhookOutcome::DisputeLost
                }
                _ => WebhookOutcome::AlreadyProcessed,
            },

            // closed, and anything else
            _ => WebhookOutcome::Ignored,
        };
        tx.commit().await?;
        Ok(outcome)
    }
}

impl Cards {
    /// Send our evidence to the provider to contest an open dispute.
    /// `submit` = false saves a draft at the provider; true sends it for final review.
    pub async fn contest_dispute(
        &self,
        provider_dispute_id: &str,
        summary: &str,
        submit: bool,
    ) -> Result<(), BankError> {
        let summary = summary.trim();
        if !is_safe_id(provider_dispute_id) || summary.is_empty() || summary.len() > 5_000 {
            return Err(BankError::InvalidRequest);
        }
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM disputes WHERE provider_dispute_id = $1")
            .bind(provider_dispute_id)
            .fetch_optional(&self.pool)
            .await?;
        match status.as_deref() {
            None => return Err(BankError::ItemNotFound),
            Some("open" | "review") => {}
            Some(_) => return Err(BankError::AlreadyResolved),
        }
        let url = format!("{}/v1/disputes/{}/contest", self.config.api_base.trim_end_matches('/'), provider_dispute_id);
        let response = self
            .http
            .post(url)
            .basic_auth(&self.config.key_id, Some(&self.config.key_secret))
            .json(&json!({ "summary": summary, "submit": submit }))
            .send()
            .await
            .map_err(|e| {
                tracing::error!("card provider contest request failed: {}", e.without_url());
                BankError::ProviderError
            })?;
        if !response.status().is_success() {
            tracing::error!("card provider refused the dispute evidence: HTTP {}", response.status());
            return Err(BankError::ProviderError);
        }
        sqlx::query("UPDATE disputes SET contest_summary = $1, contested_at = $2, updated_at = $2 WHERE provider_dispute_id = $3")
            .bind(summary)
            .bind(now_secs() as i64)
            .bind(provider_dispute_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// Try to take the disputed amount from the account. Returns false (and changes
/// nothing) if the balance is too low.
pub(super) async fn hold(conn: &mut sqlx::PgConnection, account_id: Uuid, amount: Cents) -> Result<bool, BankError> {
    match debit_in(conn, account_id, amount, TransactionKind::Chargeback).await {
        Ok(_) => Ok(true),
        Err(BankError::InsufficientFunds) => Ok(false),
        Err(other) => Err(other),
    }
}

async fn insert_dispute(
    conn: &mut sqlx::PgConnection,
    payment_id: Uuid,
    d: &DisputeEntity,
    status: &str,
) -> Result<(), BankError> {
    let now = now_secs() as i64;
    sqlx::query(
        "INSERT INTO disputes (id, card_payment_id, provider_dispute_id, amount_minor, status, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $6)",
    )
    .bind(Uuid::new_v4())
    .bind(payment_id)
    .bind(&d.id)
    .bind(d.amount)
    .bind(status)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(super) async fn set_status(conn: &mut sqlx::PgConnection, id: Uuid, status: &str) -> Result<(), BankError> {
    sqlx::query("UPDATE disputes SET status = $1, updated_at = $2 WHERE id = $3")
        .bind(status)
        .bind(now_secs() as i64)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    async fn paid(pool: PgPool) -> (Bank, Cards, Uuid, Uuid) {
        let (bank, cards, user, acct) = setup(pool).await;
        paid_order(&cards, user, acct, 100_000, "pay_1").await;
        (bank, cards, user, acct)
    }

    fn event(name: &str) -> Vec<u8> {
        dispute_event(&format!("payment.dispute.{name}"), "disp_1", "pay_1", 100_000)
    }

    #[sqlx::test]
    async fn opening_a_dispute_holds_the_money(pool: PgPool) {
        let (bank, cards, user, acct) = paid(pool).await;
        assert_eq!(deliver(&cards, &event("created")).await.unwrap(), WebhookOutcome::DisputeHeld);
        assert_eq!(balance(&bank, user, acct).await, 0);
        // The same event again changes nothing.
        assert_eq!(deliver(&cards, &event("created")).await.unwrap(), WebhookOutcome::AlreadyProcessed);
        assert_eq!(balance(&bank, user, acct).await, 0);
        assert_eq!(deliver(&cards, &event("under_review")).await.unwrap(), WebhookOutcome::AlreadyProcessed);
        assert!(bank.verify_chain().await.unwrap().valid);
    }

    #[sqlx::test]
    async fn winning_gives_the_money_back_exactly_once(pool: PgPool) {
        let (bank, cards, user, acct) = paid(pool).await;
        deliver(&cards, &event("created")).await.unwrap();
        assert_eq!(deliver(&cards, &event("won")).await.unwrap(), WebhookOutcome::DisputeReleased);
        assert_eq!(deliver(&cards, &event("won")).await.unwrap(), WebhookOutcome::AlreadyProcessed);
        assert_eq!(balance(&bank, user, acct).await, 100_000);
    }

    #[sqlx::test]
    async fn losing_keeps_the_money_taken(pool: PgPool) {
        let (bank, cards, user, acct) = paid(pool).await;
        deliver(&cards, &event("created")).await.unwrap();
        assert_eq!(deliver(&cards, &event("lost")).await.unwrap(), WebhookOutcome::DisputeLost);
        assert_eq!(deliver(&cards, &event("lost")).await.unwrap(), WebhookOutcome::AlreadyProcessed);
        // A contradictory later "won" does not undo a final loss.
        assert_eq!(deliver(&cards, &event("won")).await.unwrap(), WebhookOutcome::AlreadyProcessed);
        assert_eq!(balance(&bank, user, acct).await, 0);
    }

    #[sqlx::test]
    async fn dispute_when_the_money_is_already_spent_goes_to_review_then_becomes_a_receivable(pool: PgPool) {
        let (bank, cards, user, acct) = paid(pool).await;
        bank.withdraw(user, acct, 95_000).await.unwrap();
        assert_eq!(deliver(&cards, &event("created")).await.unwrap(), WebhookOutcome::NeedsReview);
        assert_eq!(balance(&bank, user, acct).await, 5_000); // nothing partial taken
        assert_eq!(cards.review_items().await.unwrap()[0].kind, "dispute");

        // Lost: the 5,000 still there is collected, the other 95,000 is owed.
        assert_eq!(deliver(&cards, &event("lost")).await.unwrap(), WebhookOutcome::DisputeLost);
        assert_eq!(balance(&bank, user, acct).await, 0);
        let owed = &bank.receivables(true).await.unwrap()[0];
        assert_eq!((owed.amount_minor, owed.collected_minor), (100_000, 5_000));
        assert!(cards.review_items().await.unwrap().is_empty());

        // When money arrives, recovery collects the rest.
        bank.deposit(acct, 95_000).await.unwrap();
        bank.collect_receivable(owed.id).await.unwrap();
        assert_eq!(balance(&bank, user, acct).await, 0);
        assert!(bank.receivables(true).await.unwrap().is_empty());
    }

    #[sqlx::test]
    async fn a_lost_dispute_with_no_earlier_hold_and_no_money_still_creates_a_receivable(pool: PgPool) {
        let (bank, cards, user, acct) = paid(pool).await;
        bank.withdraw(user, acct, 100_000).await.unwrap();
        assert_eq!(deliver(&cards, &event("lost")).await.unwrap(), WebhookOutcome::DisputeLost);
        assert_eq!(bank.receivables(true).await.unwrap()[0].amount_minor, 100_000);
    }

    #[sqlx::test]
    async fn evidence_can_be_sent_for_an_open_dispute_only(pool: PgPool) {
        let (_, cards, ..) = paid(pool).await;
        assert_eq!(cards.contest_dispute("disp_1", "x", false).await.unwrap_err(), BankError::ItemNotFound);
        deliver(&cards, &event("created")).await.unwrap();
        assert_eq!(cards.contest_dispute("disp_1", "  ", false).await.unwrap_err(), BankError::InvalidRequest);
        assert_eq!(cards.contest_dispute("../x", "proof", false).await.unwrap_err(), BankError::InvalidRequest);
        cards.contest_dispute("disp_1", "Goods delivered on 3 Dec, tracking attached.", true).await.unwrap();
        deliver(&cards, &event("lost")).await.unwrap();
        assert_eq!(cards.contest_dispute("disp_1", "late", true).await.unwrap_err(), BankError::AlreadyResolved);
    }

    #[sqlx::test]
    async fn winning_a_review_dispute_gives_back_nothing_extra(pool: PgPool) {
        let (bank, cards, user, acct) = paid(pool).await;
        bank.withdraw(user, acct, 95_000).await.unwrap();
        deliver(&cards, &event("created")).await.unwrap();
        assert_eq!(deliver(&cards, &event("won")).await.unwrap(), WebhookOutcome::DisputeReleased);
        assert_eq!(balance(&bank, user, acct).await, 5_000);
    }

    #[sqlx::test]
    async fn events_arriving_out_of_order_are_handled(pool: PgPool) {
        let (bank, cards, user, acct) = paid(pool).await;
        // "won" shows up before "created": recorded as won, and a late "created" does not hold money.
        assert_eq!(deliver(&cards, &event("won")).await.unwrap(), WebhookOutcome::DisputeReleased);
        assert_eq!(deliver(&cards, &event("created")).await.unwrap(), WebhookOutcome::AlreadyProcessed);
        assert_eq!(balance(&bank, user, acct).await, 100_000);
        // A "lost" with no earlier "created" takes the money.
        let other = dispute_event("payment.dispute.lost", "disp_2", "pay_1", 40_000);
        assert_eq!(deliver(&cards, &other).await.unwrap(), WebhookOutcome::DisputeLost);
        assert_eq!(balance(&bank, user, acct).await, 60_000);
    }

    #[sqlx::test]
    async fn closed_events_and_unknown_payments(pool: PgPool) {
        let (_, cards, ..) = paid(pool).await;
        assert_eq!(deliver(&cards, &event("closed")).await.unwrap(), WebhookOutcome::Ignored);
        let unknown = dispute_event("payment.dispute.created", "disp_9", "pay_nope", 100);
        assert_eq!(deliver(&cards, &unknown).await.unwrap_err(), BankError::OrderNotFound);
    }

    #[sqlx::test]
    async fn simultaneous_deliveries_hold_only_once(pool: PgPool) {
        let (bank, cards, user, acct) = paid(pool).await;
        let body = event("created");
        let handles: Vec<_> = (0..5)
            .map(|_| {
                let (cards, body) = (cards.clone(), body.clone());
                tokio::spawn(async move { deliver(&cards, &body).await })
            })
            .collect();
        for h in handles {
            h.await.unwrap().unwrap();
        }
        assert_eq!(balance(&bank, user, acct).await, 0);
    }
}
