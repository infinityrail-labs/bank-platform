//! Numbers for the finance team: what was captured, what the provider charged,
//! what went back to customers, and which items need a person to look at them.

use std::collections::BTreeMap;

use super::*;
use crate::review::ReviewItem;

/// Totals for one currency, in minor units.
#[derive(Debug, Default, Serialize)]
pub struct CurrencyReport {
    pub captured_count: i64,
    pub captured_minor: Cents,
    /// The provider's fees and the tax on them. The customer was credited in full, so this
    /// is a cost to the bank: the provider settles with you net of it.
    pub fees_minor: Cents,
    pub tax_minor: Cents,
    pub refunded_minor: Cents,
    /// Refunds started but not yet confirmed (or waiting for review).
    pub refunds_in_flight_minor: Cents,
    /// Disputed amounts currently held while the dispute is decided.
    pub disputes_held_minor: Cents,
    pub disputes_lost_minor: Cents,
}

#[derive(Debug, Serialize)]
pub struct CardReport {
    pub by_currency: BTreeMap<String, CurrencyReport>,
    pub items_needing_review: i64,
}

impl Cards {
    pub async fn report(&self) -> Result<CardReport, BankError> {
        let mut by_currency: BTreeMap<String, CurrencyReport> = BTreeMap::new();

        let payments = sqlx::query(
            "SELECT currency,
                    (count(*) FILTER (WHERE status = 'captured'))::bigint AS captured_count,
                    COALESCE(SUM(amount_minor) FILTER (WHERE status = 'captured'), 0)::bigint AS captured_minor,
                    COALESCE(SUM(fee_minor) FILTER (WHERE status = 'captured'), 0)::bigint AS fees_minor,
                    COALESCE(SUM(tax_minor) FILTER (WHERE status = 'captured'), 0)::bigint AS tax_minor
             FROM card_payments GROUP BY currency",
        )
        .fetch_all(&self.pool)
        .await?;
        for row in &payments {
            let entry = by_currency.entry(row.try_get("currency")?).or_default();
            entry.captured_count = row.try_get("captured_count")?;
            entry.captured_minor = row.try_get("captured_minor")?;
            entry.fees_minor = row.try_get("fees_minor")?;
            entry.tax_minor = row.try_get("tax_minor")?;
        }

        let refunds = sqlx::query(
            "SELECT p.currency,
                    COALESCE(SUM(r.amount_minor) FILTER (WHERE r.status = 'processed'), 0)::bigint AS done,
                    COALESCE(SUM(r.amount_minor) FILTER (WHERE r.status IN ('pending', 'review')), 0)::bigint AS in_flight
             FROM refunds r JOIN card_payments p ON p.id = r.card_payment_id GROUP BY p.currency",
        )
        .fetch_all(&self.pool)
        .await?;
        for row in &refunds {
            let entry = by_currency.entry(row.try_get("currency")?).or_default();
            entry.refunded_minor = row.try_get("done")?;
            entry.refunds_in_flight_minor = row.try_get("in_flight")?;
        }

        let disputes = sqlx::query(
            "SELECT p.currency,
                    COALESCE(SUM(d.amount_minor) FILTER (WHERE d.status = 'open'), 0)::bigint AS held,
                    COALESCE(SUM(d.amount_minor) FILTER (WHERE d.status = 'lost'), 0)::bigint AS lost
             FROM disputes d JOIN card_payments p ON p.id = d.card_payment_id GROUP BY p.currency",
        )
        .fetch_all(&self.pool)
        .await?;
        for row in &disputes {
            let entry = by_currency.entry(row.try_get("currency")?).or_default();
            entry.disputes_held_minor = row.try_get("held")?;
            entry.disputes_lost_minor = row.try_get("lost")?;
        }

        let items_needing_review = self.review_items().await?.len() as i64;
        Ok(CardReport { by_currency, items_needing_review })
    }

    /// Everything stuck in `review`, oldest first.
    pub async fn review_items(&self) -> Result<Vec<ReviewItem>, BankError> {
        let rows = sqlx::query(
            "SELECT kind, id, provider_id, amount_minor, currency, reason FROM (
                 SELECT 'payment'::text AS kind, id, provider_order_id AS provider_id, amount_minor, currency, created_at,
                        'the provider reported a different amount or currency'::text AS reason
                   FROM card_payments WHERE status = 'review'
                 UNION ALL
                 SELECT 'refund'::text, r.id, r.provider_refund_id, r.amount_minor, p.currency, r.created_at,
                        'refund outcome unclear or larger than the payment'::text
                   FROM refunds r JOIN card_payments p ON p.id = r.card_payment_id WHERE r.status = 'review'
                 UNION ALL
                 SELECT 'dispute'::text, d.id, d.provider_dispute_id, d.amount_minor, p.currency, d.created_at,
                        'the disputed amount could not be held, the customer had spent it'::text
                   FROM disputes d JOIN card_payments p ON p.id = d.card_payment_id WHERE d.status = 'review'
             ) items ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let kind: String = row.try_get("kind")?;
            out.push(ReviewItem {
                kind: match kind.as_str() {
                    "payment" => "payment",
                    "refund" => "refund",
                    _ => "dispute",
                },
                id: row.try_get("id")?,
                provider_id: row.try_get("provider_id")?,
                amount_minor: row.try_get("amount_minor")?,
                currency: row.try_get("currency")?,
                reason: row.try_get("reason")?,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[sqlx::test]
    async fn report_adds_up_payments_refunds_and_disputes(pool: PgPool) {
        let (_, cards, user, acct) = setup(pool).await;
        let a = cards.create_order(user, acct, 100_000).await.unwrap();
        let body = captured_event_with_fees(a.provider_order_id.as_deref().unwrap(), "pay_a", 100_000, 2_000, 360);
        deliver(&cards, &body).await.unwrap();
        let b = cards.create_order(user, acct, 50_000).await.unwrap();
        let body = captured_event_with_fees(b.provider_order_id.as_deref().unwrap(), "pay_b", 50_000, 1_000, 180);
        deliver(&cards, &body).await.unwrap();

        let refund = cards.refund(a.id, Some(20_000)).await.unwrap();
        deliver(&cards, &refund_event("refund.processed", "rfnd_1", "pay_a", 20_000, Some(refund.id))).await.unwrap();
        cards.refund(a.id, Some(10_000)).await.unwrap(); // still pending
        deliver(&cards, &dispute_event("payment.dispute.created", "d1", "pay_b", 50_000)).await.unwrap();

        let report = cards.report().await.unwrap();
        let r = &report.by_currency["INR"];
        assert_eq!((r.captured_count, r.captured_minor), (2, 150_000));
        assert_eq!((r.fees_minor, r.tax_minor), (3_000, 540));
        assert_eq!((r.refunded_minor, r.refunds_in_flight_minor), (20_000, 10_000));
        assert_eq!((r.disputes_held_minor, r.disputes_lost_minor), (50_000, 0));
        assert_eq!(report.items_needing_review, 0);
    }

    #[sqlx::test]
    async fn empty_report_is_empty(pool: PgPool) {
        let (_, cards, ..) = setup(pool).await;
        let report = cards.report().await.unwrap();
        assert!(report.by_currency.is_empty());
        assert_eq!(report.items_needing_review, 0);
    }
}
