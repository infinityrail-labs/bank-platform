//! Payouts: sending money OUT through a rail (UPI, IMPS, NEFT, RTGS).
//!
//! The order is chosen to protect the bank, the same way refunds work:
//!   1. In ONE database transaction: take the money out of the account, record the payout as
//!      `pending`, and queue the `payout.created` webhook. The client can never overspend,
//!      and a crash here loses nothing.
//!   2. Ask the rail. The answer decides what happens next:
//!      - Settled: status `settled`, event `payout.settled`.
//!      - Accepted: status `processing`; the final answer arrives later (callback).
//!      - Rejected: the money goes back, status `failed`, event `payout.failed`.
//!      - Unavailable: the money stays held, status `review`, event `payout.review`. It may have
//!        been sent, so putting it back could pay twice. A person decides.
//!   3. Retrying with the same Idempotency-Key never sends money twice.

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::fees::{charge_fee_in, fee_for_in, reverse_fee_in};
use super::{check_idempotency_key, Platform, TenantContext};
use crate::bank::{credit_in, debit_in, now_secs};
use crate::errors::BankError;
use crate::models::{Cents, TransactionKind};
use crate::rails::{validate_payout, Destination, PayoutRequest, RailAck, RailError, RailKind};
use crate::review::ReviewItem;
use crate::webhooks;

#[derive(Debug, Clone, Deserialize)]
pub struct NewPayout {
    pub account_id: Uuid,
    pub amount_minor: Cents,
    pub rail: RailKind,
    pub destination: Destination,
}

#[derive(Debug, Clone, Serialize)]
pub struct Payout {
    pub id: Uuid,
    pub account_id: Uuid,
    pub amount_minor: Cents,
    pub currency: String,
    pub rail: String,
    pub destination: serde_json::Value,
    /// pending, processing, settled, failed or review
    pub status: String,
    pub rail_reference: Option<String>,
    pub failure_reason: Option<String>,
    /// What the platform charged for this payout (0 if the client has no fees).
    pub fee_minor: Cents,
    pub livemode: bool,
    pub created_at: i64,
}

const COLS: &str =
    "id, account_id, amount_minor, currency, rail, destination, status, rail_reference, failure_reason, fee_minor, mode, created_at";

fn from_row(r: &sqlx::postgres::PgRow) -> Result<Payout, sqlx::Error> {
    Ok(Payout {
        id: r.try_get("id")?,
        account_id: r.try_get("account_id")?,
        amount_minor: r.try_get("amount_minor")?,
        currency: r.try_get("currency")?,
        rail: r.try_get("rail")?,
        destination: r.try_get("destination")?,
        status: r.try_get("status")?,
        rail_reference: r.try_get("rail_reference")?,
        failure_reason: r.try_get("failure_reason")?,
        fee_minor: r.try_get("fee_minor")?,
        livemode: r.try_get::<String, _>("mode")? == "live",
        created_at: r.try_get("created_at")?,
    })
}

async fn payout_in(conn: &mut PgConnection, id: Uuid) -> Result<Payout, BankError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {COLS} FROM payouts WHERE id = $1")))
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    Ok(from_row(&row)?)
}

impl Platform {
    pub async fn create_payout(
        &self,
        ctx: &TenantContext,
        idempotency_key: &str,
        request: NewPayout,
    ) -> Result<Payout, BankError> {
        check_idempotency_key(idempotency_key)?;
        let account = self.account_in_scope(ctx, request.account_id).await?;
        validate_payout(request.rail, request.amount_minor, &account.currency, &request.destination)?;
        // Fail BEFORE any money moves if there is no bank for this rail.
        let banks = self.route(ctx.mode, request.rail, request.amount_minor).await?;
        let destination = serde_json::to_value(&request.destination).map_err(|_| BankError::Internal)?;

        let id = Uuid::new_v4();
        let now = now_secs() as i64;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("payout|{}|{}|{idempotency_key}", ctx.tenant_id, ctx.mode.as_str()))
            .execute(&mut *tx)
            .await?;
        let earlier = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM payouts WHERE tenant_id = $1 AND mode = $2 AND idempotency_key = $3"
        )))
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .bind(idempotency_key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = earlier {
            let existing = from_row(&row)?;
            let same = existing.account_id == request.account_id
                && existing.amount_minor == request.amount_minor
                && existing.rail == request.rail.as_str()
                && existing.destination == destination;
            return if same { Ok(existing) } else { Err(BankError::IdempotencyConflict) };
        }

        // With the account locked: is it allowed to send this much, and does the client's own cap allow it?
        let locked = crate::bank::lock_accounts(&mut tx, &[account.id])
            .await?
            .into_iter()
            .next()
            .ok_or(BankError::AccountNotFound)?;
        crate::controls::check_outflow_in(&mut tx, &locked, request.amount_minor, now).await?;
        self.check_tenant_payout_limits(&mut tx, ctx, request.amount_minor, now).await?;

        debit_in(&mut tx, account.id, request.amount_minor, TransactionKind::Payout).await?;
        let (fee, fee_mode) = fee_for_in(&mut tx, ctx.tenant_id, request.rail.as_str(), request.amount_minor).await?;
        charge_fee_in(
            &mut tx,
            ctx,
            "payout",
            id,
            request.rail.as_str(),
            account.id,
            &account.currency,
            request.amount_minor,
            fee,
            &fee_mode,
        )
        .await?;
        sqlx::query(
            "INSERT INTO payouts (id, tenant_id, mode, account_id, amount_minor, currency, rail, destination, status, idempotency_key, fee_minor, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending', $9, $11, $10, $10)",
        )
        .bind(id)
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .bind(account.id)
        .bind(request.amount_minor)
        .bind(&account.currency)
        .bind(request.rail.as_str())
        .bind(&destination)
        .bind(idempotency_key)
        .bind(now)
        .bind(fee)
        .execute(&mut *tx)
        .await?;
        let created = payout_in(&mut tx, id).await?;
        webhooks::emit(&mut tx, ctx.tenant_id, ctx.mode.livemode(), "payout.created", json!(created)).await?;
        tx.commit().await?;

        // The money is held and recorded. Now ask the rail.
        let (answer, adapter) = self
            .payout_via(
                &banks,
                &PayoutRequest {
                    payout_id: id,
                    rail: request.rail,
                    amount_minor: request.amount_minor,
                    destination: request.destination,
                },
            )
            .await;
        if let Some(name) = adapter {
            sqlx::query("UPDATE payouts SET adapter = $1 WHERE id = $2")
                .bind(name)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        match answer {
            Ok(RailAck::Settled { reference }) => self.mark_payout_settled(id, Some(&reference)).await?,
            Ok(RailAck::Accepted { reference }) => {
                sqlx::query("UPDATE payouts SET status = 'processing', rail_reference = $1, updated_at = $2 WHERE id = $3 AND status = 'pending'")
                    .bind(reference)
                    .bind(now_secs() as i64)
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
            }
            Err(RailError::Rejected(reason)) => self.mark_payout_failed(id, &reason).await?,
            Err(RailError::Unavailable(reason)) => self.mark_payout_review(id, &reason).await?,
            // payout_via turns "nothing was sent anywhere" into Rejected, so this cannot happen here.
            Err(RailError::NotSent(reason)) => self.mark_payout_failed(id, &reason).await?,
        }
        self.get_payout(ctx, id).await
    }

    pub async fn get_payout(&self, ctx: &TenantContext, id: Uuid) -> Result<Payout, BankError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM payouts WHERE id = $1 AND tenant_id = $2 AND mode = $3"
        )))
        .bind(id)
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        Ok(from_row(&row)?)
    }

    pub async fn list_payouts(&self, ctx: &TenantContext, limit: i64) -> Result<Vec<Payout>, BankError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM payouts WHERE tenant_id = $1 AND mode = $2 ORDER BY created_at DESC, id LIMIT $3"
        )))
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| from_row(r).map_err(BankError::from)).collect()
    }

    /// Test mode only: finish a payout that is `processing` (what a bank callback does in real life).
    pub async fn sandbox_settle_payout(
        &self,
        ctx: &TenantContext,
        id: Uuid,
        success: bool,
    ) -> Result<Payout, BankError> {
        if ctx.mode != super::Mode::Test {
            return Err(BankError::SandboxOnly);
        }
        self.get_payout(ctx, id).await?;
        if success {
            self.mark_payout_settled(id, None).await?;
        } else {
            self.mark_payout_failed(id, "failed by the sandbox").await?;
        }
        self.get_payout(ctx, id).await
    }

    // ---------- payouts a person must decide ----------

    /// Payouts whose outcome is unclear: the money is held until someone decides.
    pub async fn review_payouts(&self) -> Result<Vec<ReviewItem>, BankError> {
        let rows = sqlx::query(
            "SELECT id, amount_minor, currency, rail_reference, failure_reason FROM payouts WHERE status = 'review' ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let reason: Option<String> = row.try_get("failure_reason")?;
            out.push(ReviewItem {
                kind: "payout",
                id: row.try_get("id")?,
                provider_id: row.try_get("rail_reference")?,
                amount_minor: row.try_get("amount_minor")?,
                currency: row.try_get("currency")?,
                reason: format!("the bank gave no clear answer ({})", reason.unwrap_or_default()),
            });
        }
        Ok(out)
    }

    /// `confirm_settled`: check with the bank that it was sent, then say so.
    /// `mark_failed`: check that it was NOT sent; the money goes back to the account.
    pub async fn resolve_payout_review(&self, id: Uuid, action: &str) -> Result<(), BankError> {
        let status: String = sqlx::query_scalar("SELECT status FROM payouts WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::ItemNotFound)?;
        if status != "review" {
            return Err(BankError::AlreadyResolved);
        }
        match action {
            "confirm_settled" => self.mark_payout_settled(id, None).await,
            "mark_failed" => self.mark_payout_failed(id, "marked failed by an administrator").await,
            _ => Err(BankError::InvalidAction),
        }
    }

    // ---------- state changes (each safe to repeat) ----------

    pub(super) async fn mark_payout_settled(&self, id: Uuid, reference: Option<&str>) -> Result<(), BankError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT tenant_id, mode, status FROM payouts WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(BankError::ItemNotFound)?;
        let (tenant_id, mode, status): (Uuid, String, String) =
            (row.try_get("tenant_id")?, row.try_get("mode")?, row.try_get("status")?);
        match status.as_str() {
            "settled" => return Ok(()),
            "failed" => {
                // We gave the money back, but the rail says it was sent. Someone must sort this out.
                tracing::error!(payout = %id, "rail reports a payout settled AFTER it was reversed");
                sqlx::query("UPDATE payouts SET status = 'review', failure_reason = 'settled after it was reversed', updated_at = $1 WHERE id = $2")
                    .bind(now_secs() as i64)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                let object = payout_in(&mut tx, id).await?;
                webhooks::emit(&mut tx, tenant_id, mode == "live", "payout.review", json!(object)).await?;
            }
            _ => {
                sqlx::query("UPDATE payouts SET status = 'settled', rail_reference = COALESCE($1, rail_reference), failure_reason = NULL, updated_at = $2 WHERE id = $3")
                    .bind(reference)
                    .bind(now_secs() as i64)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                let object = payout_in(&mut tx, id).await?;
                webhooks::emit(&mut tx, tenant_id, mode == "live", "payout.settled", json!(object)).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn mark_payout_failed(&self, id: Uuid, reason: &str) -> Result<(), BankError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT tenant_id, mode, status, account_id, amount_minor FROM payouts WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        let (tenant_id, mode, status): (Uuid, String, String) =
            (row.try_get("tenant_id")?, row.try_get("mode")?, row.try_get("status")?);
        match status.as_str() {
            "failed" => return Ok(()),
            "settled" => {
                // The money already reached the beneficiary. Do not give it back as well.
                tracing::error!(payout = %id, "rail reports a failure for a payout already settled; ignored");
                return Ok(());
            }
            _ => {}
        }
        credit_in(&mut tx, row.try_get("account_id")?, row.try_get("amount_minor")?, TransactionKind::PayoutReversal)
            .await?;
        // The fee goes back with the money: a payout that never happened costs nothing.
        reverse_fee_in(&mut tx, "payout", id).await?;
        sqlx::query("UPDATE payouts SET status = 'failed', failure_reason = $1, updated_at = $2 WHERE id = $3")
            .bind(reason.chars().take(200).collect::<String>())
            .bind(now_secs() as i64)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let object = payout_in(&mut tx, id).await?;
        webhooks::emit(&mut tx, tenant_id, mode == "live", "payout.failed", json!(object)).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn mark_payout_review(&self, id: Uuid, reason: &str) -> Result<(), BankError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT tenant_id, mode FROM payouts WHERE id = $1 AND status = 'pending' FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else { return Ok(()) };
        sqlx::query("UPDATE payouts SET status = 'review', failure_reason = $1, updated_at = $2 WHERE id = $3")
            .bind(reason.chars().take(200).collect::<String>())
            .bind(now_secs() as i64)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let object = payout_in(&mut tx, id).await?;
        webhooks::emit(
            &mut tx,
            row.try_get("tenant_id")?,
            row.try_get::<String, _>("mode")? == "live",
            "payout.review",
            json!(object),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
