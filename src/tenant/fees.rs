//! What a client pays for using the platform, per rail, set by the operator per client.
//!
//! A fee is `fixed + bps/10000 of the amount`, rounded half up, then raised to `min` and capped at `max`.
//! Three modes (per client):
//!   none    - no fees.
//!   deduct  - the fee is taken from the same account at once and credited to the platform's own fee
//!             account, so the money is visible in the ledger. If the payout then fails, the fee goes back.
//!   invoice - nothing moves; every fee is recorded and totalled in the billing statement.
//! Each payout or collection is charged ONCE (a database rule), whatever retries happen.
//! Rail keys: upi, imps, neft, rtgs (payouts) and collect (money coming in).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{Mode, Platform, TenantContext};
use crate::bank::{credit_in, debit_in, now_secs};
use crate::currency;
use crate::errors::BankError;
use crate::models::{Cents, TransactionKind};

const RAIL_KEYS: [&str; 5] = ["upi", "imps", "neft", "rtgs", "collect"];
/// The platform's own user, owner of the fee accounts. It has no password and no tenant.
const FEE_USER: Uuid = Uuid::from_u128(0xfee0);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeeRule {
    #[serde(default)]
    pub fixed_minor: Cents,
    /// 100 = 1%.
    #[serde(default)]
    pub bps: u32,
    #[serde(default)]
    pub min_minor: Cents,
    pub max_minor: Option<Cents>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeeSchedule {
    /// none, deduct or invoice
    pub mode: String,
    #[serde(default)]
    pub rules: BTreeMap<String, FeeRule>,
}

#[derive(Debug, Serialize)]
pub struct FeeQuote {
    pub rail: String,
    pub amount_minor: Cents,
    pub fee_minor: Cents,
    pub mode: String,
}

#[derive(Debug, Serialize)]
pub struct BillingLine {
    pub rail: String,
    pub currency: String,
    pub count: i64,
    pub volume_minor: Cents,
    pub fees_minor: Cents,
    /// Fees given back because the payout failed.
    pub reversed_minor: Cents,
}

#[derive(Debug, Serialize)]
pub struct TenantBilling {
    pub tenant_id: Uuid,
    pub tenant: String,
    pub lines: Vec<BillingLine>,
}

/// The fee for `amount` under `rule`.
pub fn compute_fee(rule: &FeeRule, amount: Cents) -> Cents {
    let percent = (amount as i128 * rule.bps as i128 + 5_000) / 10_000;
    let mut fee = (rule.fixed_minor as i128 + percent).max(rule.min_minor as i128);
    if let Some(max) = rule.max_minor {
        fee = fee.min(max as i128);
    }
    Cents::try_from(fee).unwrap_or(Cents::MAX)
}

impl Platform {
    pub async fn fee_schedule(&self, tenant_id: Uuid) -> Result<FeeSchedule, BankError> {
        let mode: String = sqlx::query_scalar("SELECT fee_mode FROM tenants WHERE id = $1")
            .bind(tenant_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::ItemNotFound)?;
        let rows =
            sqlx::query("SELECT rail, fixed_minor, bps, min_minor, max_minor FROM tenant_fees WHERE tenant_id = $1")
                .bind(tenant_id)
                .fetch_all(&self.pool)
                .await?;
        let mut rules = BTreeMap::new();
        for r in &rows {
            rules.insert(
                r.try_get::<String, _>("rail")?,
                FeeRule {
                    fixed_minor: r.try_get("fixed_minor")?,
                    bps: r.try_get::<i32, _>("bps")? as u32,
                    min_minor: r.try_get("min_minor")?,
                    max_minor: r.try_get("max_minor")?,
                },
            );
        }
        Ok(FeeSchedule { mode, rules })
    }

    /// Replace a client's whole fee schedule.
    pub async fn set_fee_schedule(&self, tenant_id: Uuid, schedule: FeeSchedule) -> Result<(), BankError> {
        if !["none", "deduct", "invoice"].contains(&schedule.mode.as_str()) {
            return Err(BankError::InvalidRequest);
        }
        for (rail, rule) in &schedule.rules {
            let ok = RAIL_KEYS.contains(&rail.as_str())
                && rule.fixed_minor >= 0
                && rule.bps <= 10_000
                && rule.min_minor >= 0
                && rule.max_minor.is_none_or(|m| m >= rule.min_minor);
            if !ok {
                return Err(BankError::InvalidRequest);
            }
        }
        let mut tx = self.pool.begin().await?;
        let done = sqlx::query("UPDATE tenants SET fee_mode = $1 WHERE id = $2")
            .bind(&schedule.mode)
            .bind(tenant_id)
            .execute(&mut *tx)
            .await?;
        if done.rows_affected() == 0 {
            return Err(BankError::ItemNotFound);
        }
        sqlx::query("DELETE FROM tenant_fees WHERE tenant_id = $1").bind(tenant_id).execute(&mut *tx).await?;
        for (rail, rule) in &schedule.rules {
            sqlx::query("INSERT INTO tenant_fees (tenant_id, rail, fixed_minor, bps, min_minor, max_minor) VALUES ($1, $2, $3, $4, $5, $6)")
                .bind(tenant_id)
                .bind(rail)
                .bind(rule.fixed_minor)
                .bind(rule.bps as i32)
                .bind(rule.min_minor)
                .bind(rule.max_minor)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// What a payment would cost this client. Clients call it before they send.
    pub async fn quote_fee(&self, ctx: &TenantContext, rail: &str, amount: Cents) -> Result<FeeQuote, BankError> {
        if !RAIL_KEYS.contains(&rail) || amount <= 0 {
            return Err(BankError::InvalidRequest);
        }
        let mut conn = self.pool.acquire().await?;
        let (fee, mode) = fee_for_in(&mut conn, ctx.tenant_id, rail, amount).await?;
        Ok(FeeQuote { rail: rail.into(), amount_minor: amount, fee_minor: fee, mode })
    }

    /// The client's own statement for a period (in the mode of the key used).
    pub async fn billing(&self, ctx: &TenantContext, from: i64, to: i64) -> Result<Vec<BillingLine>, BankError> {
        billing_lines(&self.pool, ctx.tenant_id, ctx.mode, from, to).await
    }

    /// All clients' LIVE fees for a period: what to invoice.
    pub async fn operator_billing(&self, from: i64, to: i64) -> Result<Vec<TenantBilling>, BankError> {
        let tenants = self.list_tenants().await?;
        let mut out = Vec::new();
        for t in tenants {
            let lines = billing_lines(&self.pool, t.id, Mode::Live, from, to).await?;
            if !lines.is_empty() {
                out.push(TenantBilling { tenant_id: t.id, tenant: t.name, lines });
            }
        }
        Ok(out)
    }
}

async fn billing_lines(
    pool: &sqlx::PgPool,
    tenant_id: Uuid,
    mode: Mode,
    from: i64,
    to: i64,
) -> Result<Vec<BillingLine>, BankError> {
    let rows = sqlx::query(
        "SELECT rail, currency,
                (count(*) FILTER (WHERE status = 'charged'))::bigint AS n,
                COALESCE(SUM(base_minor) FILTER (WHERE status = 'charged'), 0)::bigint AS volume,
                COALESCE(SUM(fee_minor)  FILTER (WHERE status = 'charged'), 0)::bigint AS fees,
                COALESCE(SUM(fee_minor)  FILTER (WHERE status = 'reversed'), 0)::bigint AS reversed
         FROM fee_ledger WHERE tenant_id = $1 AND mode = $2 AND created_at >= $3 AND created_at < $4
         GROUP BY rail, currency ORDER BY rail, currency",
    )
    .bind(tenant_id)
    .bind(mode.as_str())
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(BillingLine {
            rail: r.try_get("rail")?,
            currency: r.try_get("currency")?,
            count: r.try_get("n")?,
            volume_minor: r.try_get("volume")?,
            fees_minor: r.try_get("fees")?,
            reversed_minor: r.try_get("reversed")?,
        });
    }
    Ok(out)
}

/// (fee, mode) for this client, rail and amount. (0, "none") when there is no fee.
pub(super) async fn fee_for_in(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    rail: &str,
    amount: Cents,
) -> Result<(Cents, String), BankError> {
    let mode: String =
        sqlx::query_scalar("SELECT fee_mode FROM tenants WHERE id = $1").bind(tenant_id).fetch_one(&mut *conn).await?;
    if mode == "none" {
        return Ok((0, mode));
    }
    let row = sqlx::query(
        "SELECT fixed_minor, bps, min_minor, max_minor FROM tenant_fees WHERE tenant_id = $1 AND rail = $2",
    )
    .bind(tenant_id)
    .bind(rail)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok((0, mode)) };
    let rule = FeeRule {
        fixed_minor: row.try_get("fixed_minor")?,
        bps: row.try_get::<i32, _>("bps")? as u32,
        min_minor: row.try_get("min_minor")?,
        max_minor: row.try_get("max_minor")?,
    };
    Ok((compute_fee(&rule, amount), mode))
}

/// The platform's own account for fee income in this currency (made on first use).
async fn fee_account_in(conn: &mut PgConnection, currency_code: &str) -> Result<Uuid, BankError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("feeaccount|{currency_code}"))
        .execute(&mut *conn)
        .await?;
    sqlx::query("INSERT INTO users (id, email, password_hash, created_at) VALUES ($1, 'platform-fees@platform.invalid', '!', 0) ON CONFLICT DO NOTHING")
        .bind(FEE_USER)
        .execute(&mut *conn)
        .await?;
    if let Some(id) = sqlx::query_scalar("SELECT id FROM accounts WHERE user_id = $1 AND currency = $2")
        .bind(FEE_USER)
        .bind(currency_code)
        .fetch_optional(&mut *conn)
        .await?
    {
        return Ok(id);
    }
    let (code, digits) = currency::validate(currency_code)?;
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO accounts (id, user_id, owner, currency, minor_unit_digits, created_at) VALUES ($1, $2, 'Platform fees', $3, $4, $5)")
        .bind(id)
        .bind(FEE_USER)
        .bind(code)
        .bind(digits as i32)
        .bind(now_secs() as i64)
        .execute(&mut *conn)
        .await?;
    Ok(id)
}

/// Charge the fee for one payout or collection. `fee_mode` is what `fee_for_in` returned.
#[allow(clippy::too_many_arguments)]
pub(super) async fn charge_fee_in(
    conn: &mut PgConnection,
    ctx: &TenantContext,
    kind: &str,
    item_id: Uuid,
    rail: &str,
    account_id: Uuid,
    currency_code: &str,
    base: Cents,
    fee: Cents,
    fee_mode: &str,
) -> Result<(), BankError> {
    if fee <= 0 || fee_mode == "none" {
        return Ok(());
    }
    if fee_mode == "deduct" {
        let income = fee_account_in(conn, currency_code).await?;
        debit_in(conn, account_id, fee, TransactionKind::Fee).await?;
        credit_in(conn, income, fee, TransactionKind::FeeIncome).await?;
    }
    let now = now_secs() as i64;
    sqlx::query(
        "INSERT INTO fee_ledger (id, tenant_id, mode, kind, item_id, account_id, rail, currency, base_minor, fee_minor, charged_via, status, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'charged', $12, $12)",
    )
    .bind(Uuid::new_v4())
    .bind(ctx.tenant_id)
    .bind(ctx.mode.as_str())
    .bind(kind)
    .bind(item_id)
    .bind(account_id)
    .bind(rail)
    .bind(currency_code)
    .bind(base)
    .bind(fee)
    .bind(fee_mode)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Give the fee back (the payout failed). Safe to call twice.
pub(super) async fn reverse_fee_in(conn: &mut PgConnection, kind: &str, item_id: Uuid) -> Result<(), BankError> {
    let row = sqlx::query("SELECT account_id, currency, fee_minor, charged_via, status FROM fee_ledger WHERE kind = $1 AND item_id = $2 FOR UPDATE")
        .bind(kind)
        .bind(item_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(row) = row else { return Ok(()) };
    if row.try_get::<String, _>("status")? != "charged" {
        return Ok(());
    }
    let fee: Cents = row.try_get("fee_minor")?;
    if row.try_get::<String, _>("charged_via")? == "deduct" {
        let income = fee_account_in(conn, &row.try_get::<String, _>("currency")?).await?;
        debit_in(conn, income, fee, TransactionKind::FeeIncomeReversal).await?;
        credit_in(conn, row.try_get("account_id")?, fee, TransactionKind::FeeReversal).await?;
    }
    sqlx::query("UPDATE fee_ledger SET status = 'reversed', updated_at = $1 WHERE kind = $2 AND item_id = $3")
        .bind(now_secs() as i64)
        .bind(kind)
        .bind(item_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(fixed: Cents, bps: u32, min: Cents, max: Option<Cents>) -> FeeRule {
        FeeRule { fixed_minor: fixed, bps, min_minor: min, max_minor: max }
    }

    #[test]
    fn fees_are_fixed_plus_a_percentage_rounded_half_up() {
        assert_eq!(compute_fee(&rule(200, 0, 0, None), 1_000_000), 200);
        assert_eq!(compute_fee(&rule(0, 100, 0, None), 1_000_000), 10_000); // 1%
        assert_eq!(compute_fee(&rule(500, 50, 0, None), 100_000), 1_000); // 5.00 + 0.5%
        assert_eq!(compute_fee(&rule(0, 100, 0, None), 150), 2); // 1.5 rounds up
        assert_eq!(compute_fee(&rule(0, 100, 0, None), 149), 1); // 1.49 rounds down
    }

    #[test]
    fn minimum_and_maximum_apply_after_the_sum() {
        assert_eq!(compute_fee(&rule(0, 100, 500, None), 10_000), 500); // 1% = 100 -> raised to 500
        assert_eq!(compute_fee(&rule(0, 100, 0, Some(5_000)), 10_000_000), 5_000); // 1% = 100000 -> capped
        assert_eq!(compute_fee(&rule(0, 0, 0, None), 10_000_000), 0);
        assert_eq!(compute_fee(&rule(100, 100, 0, Some(150)), 1_000_000), 150);
    }

    #[test]
    fn huge_amounts_do_not_overflow() {
        assert_eq!(compute_fee(&rule(0, 10_000, 0, None), i64::MAX), i64::MAX);
    }
}
