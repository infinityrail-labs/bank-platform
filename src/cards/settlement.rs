//! Settlement reconciliation: does the provider's own report agree with our records?
//!
//! The provider pays us out in batches and sends a report. An administrator imports its
//! lines here (`POST /admin/settlements/import`); `discrepancies` then lists every place
//! where the two disagree, so missing or wrong money is noticed instead of assumed.

use super::*;

/// One line of the provider's settlement report.
#[derive(Debug, Deserialize)]
pub struct SettlementLine {
    pub settlement_id: String,
    /// For kind "payment": the provider payment id. For kind "refund": the provider refund id.
    pub provider_payment_id: String,
    /// "payment" or "refund".
    pub kind: String,
    pub amount_minor: Cents,
    #[serde(default)]
    pub fee_minor: Cents,
    #[serde(default)]
    pub tax_minor: Cents,
    pub currency: String,
    pub settled_at: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct ImportResult {
    pub imported: usize,
    /// Lines we already had (importing the same report twice is harmless).
    pub already_known: usize,
}

#[derive(Debug, Serialize)]
pub struct Discrepancy {
    /// unknown_payment, not_captured_here, amount_mismatch, fee_mismatch,
    /// unknown_refund, refund_not_processed, unsettled
    pub kind: &'static str,
    pub provider_id: String,
    pub detail: String,
}

const MAX_LINES_PER_IMPORT: usize = 5_000;

impl Cards {
    pub async fn import_settlement(&self, lines: &[SettlementLine]) -> Result<ImportResult, BankError> {
        if lines.is_empty() || lines.len() > MAX_LINES_PER_IMPORT {
            return Err(BankError::InvalidRequest);
        }
        for l in lines {
            let ok = is_safe_id(&l.settlement_id)
                && is_safe_id(&l.provider_payment_id)
                && matches!(l.kind.as_str(), "payment" | "refund")
                && l.amount_minor >= 0
                && l.fee_minor >= 0
                && l.tax_minor >= 0
                && l.currency.len() == 3
                && l.currency.chars().all(|c| c.is_ascii_uppercase());
            if !ok {
                return Err(BankError::InvalidRequest);
            }
        }
        // All or nothing: a report with one bad line imports nothing.
        let mut tx = self.pool.begin().await?;
        let mut imported = 0;
        for l in lines {
            let done = sqlx::query(
                "INSERT INTO settlement_lines
                   (id, settlement_id, provider_payment_id, kind, amount_minor, fee_minor, tax_minor, currency, settled_at, imported_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                 ON CONFLICT (settlement_id, provider_payment_id, kind) DO NOTHING",
            )
            .bind(Uuid::new_v4())
            .bind(&l.settlement_id)
            .bind(&l.provider_payment_id)
            .bind(&l.kind)
            .bind(l.amount_minor)
            .bind(l.fee_minor)
            .bind(l.tax_minor)
            .bind(&l.currency)
            .bind(l.settled_at)
            .bind(now_secs() as i64)
            .execute(&mut *tx)
            .await?;
            imported += done.rows_affected() as usize;
        }
        tx.commit().await?;
        Ok(ImportResult { imported, already_known: lines.len() - imported })
    }

    /// Everything that does not agree. `unsettled_after_secs`: how long a captured payment
    /// may go without appearing in any settlement before it is reported (providers settle
    /// a few days after capture).
    pub async fn discrepancies(&self, unsettled_after_secs: i64) -> Result<Vec<Discrepancy>, BankError> {
        let mut out = Vec::new();

        let payments = sqlx::query(
            "SELECT l.provider_payment_id, l.amount_minor AS l_amount, l.currency AS l_currency,
                    l.fee_minor AS l_fee, l.tax_minor AS l_tax,
                    p.status, p.amount_minor AS p_amount, p.currency AS p_currency,
                    p.fee_minor AS p_fee, p.tax_minor AS p_tax, (p.id IS NOT NULL) AS known
             FROM settlement_lines l
             LEFT JOIN card_payments p ON p.provider_payment_id = l.provider_payment_id
             WHERE l.kind = 'payment' ORDER BY l.imported_at, l.provider_payment_id",
        )
        .fetch_all(&self.pool)
        .await?;
        for r in &payments {
            let id: String = r.try_get("provider_payment_id")?;
            if !r.try_get::<bool, _>("known")? {
                out.push(Discrepancy {
                    kind: "unknown_payment",
                    provider_id: id,
                    detail: "settled by the provider, not in our records".into(),
                });
            } else if r.try_get::<String, _>("status")? != "captured" {
                out.push(Discrepancy {
                    kind: "not_captured_here",
                    provider_id: id,
                    detail: "settled by the provider, but we never credited it".into(),
                });
            } else if r.try_get::<i64, _>("l_amount")? != r.try_get::<i64, _>("p_amount")?
                || r.try_get::<String, _>("l_currency")? != r.try_get::<String, _>("p_currency")?
            {
                out.push(Discrepancy {
                    kind: "amount_mismatch",
                    provider_id: id,
                    detail: format!(
                        "provider {} {}, we credited {} {}",
                        r.try_get::<i64, _>("l_amount")?,
                        r.try_get::<String, _>("l_currency")?,
                        r.try_get::<i64, _>("p_amount")?,
                        r.try_get::<String, _>("p_currency")?
                    ),
                });
            } else if r.try_get::<i64, _>("l_fee")? != r.try_get::<i64, _>("p_fee")?
                || r.try_get::<i64, _>("l_tax")? != r.try_get::<i64, _>("p_tax")?
            {
                out.push(Discrepancy {
                    kind: "fee_mismatch",
                    provider_id: id,
                    detail: format!(
                        "provider fee/tax {}/{}, recorded {}/{}",
                        r.try_get::<i64, _>("l_fee")?,
                        r.try_get::<i64, _>("l_tax")?,
                        r.try_get::<i64, _>("p_fee")?,
                        r.try_get::<i64, _>("p_tax")?
                    ),
                });
            }
        }

        let refunds = sqlx::query(
            "SELECT l.provider_payment_id, l.amount_minor AS l_amount,
                    r.status, r.amount_minor AS r_amount, (r.id IS NOT NULL) AS known
             FROM settlement_lines l
             LEFT JOIN refunds r ON r.provider_refund_id = l.provider_payment_id
             WHERE l.kind = 'refund' ORDER BY l.imported_at, l.provider_payment_id",
        )
        .fetch_all(&self.pool)
        .await?;
        for r in &refunds {
            let id: String = r.try_get("provider_payment_id")?;
            if !r.try_get::<bool, _>("known")? {
                out.push(Discrepancy {
                    kind: "unknown_refund",
                    provider_id: id,
                    detail: "refunded by the provider, not in our records".into(),
                });
            } else if r.try_get::<String, _>("status")? != "processed" {
                out.push(Discrepancy {
                    kind: "refund_not_processed",
                    provider_id: id,
                    detail: "settled as a refund, but we do not show it as processed".into(),
                });
            } else if r.try_get::<i64, _>("l_amount")? != r.try_get::<i64, _>("r_amount")? {
                out.push(Discrepancy {
                    kind: "amount_mismatch",
                    provider_id: id,
                    detail: format!(
                        "provider refunded {}, we recorded {}",
                        r.try_get::<i64, _>("l_amount")?,
                        r.try_get::<i64, _>("r_amount")?
                    ),
                });
            }
        }

        let unsettled = sqlx::query(
            "SELECT provider_payment_id FROM card_payments p
             WHERE status = 'captured' AND updated_at <= $1
               AND NOT EXISTS (SELECT 1 FROM settlement_lines l
                               WHERE l.kind = 'payment' AND l.provider_payment_id = p.provider_payment_id)
             ORDER BY updated_at",
        )
        .bind(now_secs() as i64 - unsettled_after_secs)
        .fetch_all(&self.pool)
        .await?;
        for r in &unsettled {
            out.push(Discrepancy {
                kind: "unsettled",
                provider_id: r.try_get("provider_payment_id")?,
                detail: "captured by us but not in any imported settlement".into(),
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    fn line(id: &str, kind: &str, amount: i64, fee: i64, tax: i64) -> SettlementLine {
        SettlementLine {
            settlement_id: "setl_1".into(),
            provider_payment_id: id.into(),
            kind: kind.into(),
            amount_minor: amount,
            fee_minor: fee,
            tax_minor: tax,
            currency: "INR".into(),
            settled_at: Some(1),
        }
    }

    #[sqlx::test]
    async fn a_matching_report_has_no_discrepancies(pool: PgPool) {
        let (_, cards, user, acct) = setup(pool).await;
        let order = cards.create_order(user, acct, 100_000).await.unwrap();
        let body = captured_event_with_fees(order.provider_order_id.as_deref().unwrap(), "pay_1", 100_000, 2_000, 360);
        deliver(&cards, &body).await.unwrap();
        let result = cards.import_settlement(&[line("pay_1", "payment", 100_000, 2_000, 360)]).await.unwrap();
        assert_eq!((result.imported, result.already_known), (1, 0));
        let again = cards.import_settlement(&[line("pay_1", "payment", 100_000, 2_000, 360)]).await.unwrap();
        assert_eq!((again.imported, again.already_known), (0, 1));
        assert!(cards.discrepancies(0).await.unwrap().is_empty());
    }

    #[sqlx::test]
    async fn every_kind_of_disagreement_is_reported(pool: PgPool) {
        let (_, cards, user, acct) = setup(pool).await;
        for (n, amount) in [("pay_ok", 1_000), ("pay_fee", 2_000), ("pay_amt", 3_000), ("pay_missing", 4_000)] {
            let order = cards.create_order(user, acct, amount).await.unwrap();
            let body = captured_event_with_fees(order.provider_order_id.as_deref().unwrap(), n, amount, 20, 4);
            deliver(&cards, &body).await.unwrap();
        }
        cards
            .import_settlement(&[
                line("pay_ok", "payment", 1_000, 20, 4),
                line("pay_fee", "payment", 2_000, 99, 4), // fee differs
                line("pay_amt", "payment", 2_900, 20, 4), // amount differs
                line("pay_ghost", "payment", 500, 0, 0),  // we never heard of it
                line("rfnd_ghost", "refund", 500, 0, 0),  // nor this refund
            ])
            .await
            .unwrap();
        let found = cards.discrepancies(0).await.unwrap();
        let kinds: Vec<_> = found.iter().map(|d| (d.kind, d.provider_id.as_str())).collect();
        assert!(kinds.contains(&("fee_mismatch", "pay_fee")));
        assert!(kinds.contains(&("amount_mismatch", "pay_amt")));
        assert!(kinds.contains(&("unknown_payment", "pay_ghost")));
        assert!(kinds.contains(&("unknown_refund", "rfnd_ghost")));
        assert!(kinds.contains(&("unsettled", "pay_missing")));
        assert_eq!(found.len(), 5);
        // Recently captured payments are not "unsettled" yet.
        assert!(!cards.discrepancies(86_400).await.unwrap().iter().any(|d| d.kind == "unsettled"));
    }

    #[sqlx::test]
    async fn bad_reports_are_refused_whole(pool: PgPool) {
        let (_, cards, ..) = setup(pool).await;
        assert_eq!(cards.import_settlement(&[]).await.unwrap_err(), BankError::InvalidRequest);
        let bad = [line("pay_1", "payment", 100, 0, 0), line("pay_2", "bogus", 100, 0, 0)];
        assert_eq!(cards.import_settlement(&bad).await.unwrap_err(), BankError::InvalidRequest);
        let negative = [line("pay_1", "payment", -1, 0, 0)];
        assert_eq!(cards.import_settlement(&negative).await.unwrap_err(), BankError::InvalidRequest);
        // Nothing from the bad report was kept.
        cards.import_settlement(&[line("pay_1", "payment", 100, 0, 0)]).await.unwrap();
    }
}
