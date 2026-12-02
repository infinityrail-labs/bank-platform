//! Collections: money coming IN through a rail (a UPI collect request to a payer).
//!
//!   1. We record the request (`pending`, valid for 30 minutes) and ask the rail to send it.
//!   2. The payer approves in their UPI app; the rail tells us (callback), and only THEN is the
//!      account credited. Nothing is credited on the client's say-so.
//!   3. A payment that arrives after the request expired still credits (the money really came),
//!      and the event says `late: true`.

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::fees::{charge_fee_in, fee_for_in};
use super::{check_idempotency_key, Platform, TenantContext};
use crate::bank::{credit_in, now_secs};
use crate::errors::BankError;
use crate::models::{Cents, TransactionKind};
use crate::rails::{CollectionRequest, RailAck, RailError, RailKind};
use crate::upi::validate_vpa;
use crate::webhooks;

const LIFETIME_SECS: i64 = 30 * 60;
const UPI_COLLECT: RailKind = RailKind::Upi;

#[derive(Debug, Clone, Deserialize)]
pub struct NewCollection {
    pub account_id: Uuid,
    pub amount_minor: Cents,
    /// The payer's UPI address.
    pub payer_vpa: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Collection {
    pub id: Uuid,
    pub account_id: Uuid,
    pub amount_minor: Cents,
    pub currency: String,
    pub rail: String,
    pub payer: serde_json::Value,
    /// pending, succeeded, failed or expired
    pub status: String,
    pub rail_reference: Option<String>,
    pub failure_reason: Option<String>,
    /// What the platform charged when the money arrived.
    pub fee_minor: Cents,
    pub expires_at: i64,
    pub livemode: bool,
    pub created_at: i64,
}

const COLS: &str =
    "id, account_id, amount_minor, currency, rail, payer, status, rail_reference, failure_reason, fee_minor, expires_at, mode, created_at";

fn from_row(r: &sqlx::postgres::PgRow) -> Result<Collection, sqlx::Error> {
    Ok(Collection {
        id: r.try_get("id")?,
        account_id: r.try_get("account_id")?,
        amount_minor: r.try_get("amount_minor")?,
        currency: r.try_get("currency")?,
        rail: r.try_get("rail")?,
        payer: r.try_get("payer")?,
        status: r.try_get("status")?,
        rail_reference: r.try_get("rail_reference")?,
        failure_reason: r.try_get("failure_reason")?,
        fee_minor: r.try_get("fee_minor")?,
        expires_at: r.try_get("expires_at")?,
        livemode: r.try_get::<String, _>("mode")? == "live",
        created_at: r.try_get("created_at")?,
    })
}

async fn collection_in(conn: &mut PgConnection, id: Uuid) -> Result<Collection, BankError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {COLS} FROM collections WHERE id = $1")))
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    Ok(from_row(&row)?)
}

impl Platform {
    pub async fn create_collection(
        &self,
        ctx: &TenantContext,
        idempotency_key: &str,
        request: NewCollection,
    ) -> Result<Collection, BankError> {
        check_idempotency_key(idempotency_key)?;
        let account = self.account_in_scope(ctx, request.account_id).await?;
        let (min, max) = UPI_COLLECT.limits();
        if account.currency != "INR" || request.amount_minor < min || request.amount_minor > max {
            return Err(BankError::InvalidRail);
        }
        validate_vpa(&request.payer_vpa).map_err(|_| BankError::InvalidDestination)?;
        let banks = self.route(ctx.mode, UPI_COLLECT, request.amount_minor).await?;
        let payer = json!({ "vpa": request.payer_vpa });

        let id = Uuid::new_v4();
        let now = now_secs() as i64;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("collection|{}|{}|{idempotency_key}", ctx.tenant_id, ctx.mode.as_str()))
            .execute(&mut *tx)
            .await?;
        let earlier = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM collections WHERE tenant_id = $1 AND mode = $2 AND idempotency_key = $3"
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
                && existing.payer == payer;
            return if same { Ok(existing) } else { Err(BankError::IdempotencyConflict) };
        }
        sqlx::query(
            "INSERT INTO collections (id, tenant_id, mode, account_id, amount_minor, currency, rail, payer, status, idempotency_key, expires_at, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 'INR', 'upi', $6, 'pending', $7, $8, $9, $9)",
        )
        .bind(id)
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .bind(account.id)
        .bind(request.amount_minor)
        .bind(&payer)
        .bind(idempotency_key)
        .bind(now + LIFETIME_SECS)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let created = collection_in(&mut tx, id).await?;
        webhooks::emit(&mut tx, ctx.tenant_id, ctx.mode.livemode(), "collection.created", json!(created)).await?;
        tx.commit().await?;

        let (answer, adapter) = self
            .collection_via(
                &banks,
                &CollectionRequest {
                    collection_id: id,
                    amount_minor: request.amount_minor,
                    payer_vpa: request.payer_vpa,
                },
            )
            .await;
        if let Some(name) = adapter {
            sqlx::query("UPDATE collections SET adapter = $1 WHERE id = $2")
                .bind(name)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        match answer {
            Ok(RailAck::Settled { reference }) => self.mark_collection_succeeded(id, Some(&reference)).await?,
            Ok(RailAck::Accepted { reference }) => {
                sqlx::query(
                    "UPDATE collections SET rail_reference = $1, updated_at = $2 WHERE id = $3 AND status = 'pending'",
                )
                .bind(reference)
                .bind(now_secs() as i64)
                .bind(id)
                .execute(&self.pool)
                .await?;
            }
            Err(RailError::Rejected(reason) | RailError::NotSent(reason)) => {
                self.mark_collection_failed(id, &reason).await?
            }
            // No clear answer: leave it pending. A callback may still arrive, otherwise it expires.
            Err(RailError::Unavailable(reason)) => {
                tracing::warn!(collection = %id, %reason, "rail gave no answer to a collect request")
            }
        }
        self.get_collection(ctx, id).await
    }

    pub async fn get_collection(&self, ctx: &TenantContext, id: Uuid) -> Result<Collection, BankError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM collections WHERE id = $1 AND tenant_id = $2 AND mode = $3"
        )))
        .bind(id)
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        Ok(from_row(&row)?)
    }

    pub async fn list_collections(&self, ctx: &TenantContext, limit: i64) -> Result<Vec<Collection>, BankError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM collections WHERE tenant_id = $1 AND mode = $2 ORDER BY created_at DESC, id LIMIT $3"
        )))
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| from_row(r).map_err(BankError::from)).collect()
    }

    /// Test mode only: the payer approves (or refuses) a pending request.
    pub async fn sandbox_resolve_collection(
        &self,
        ctx: &TenantContext,
        id: Uuid,
        success: bool,
    ) -> Result<Collection, BankError> {
        if ctx.mode != super::Mode::Test {
            return Err(BankError::SandboxOnly);
        }
        self.get_collection(ctx, id).await?;
        if success {
            self.mark_collection_succeeded(id, None).await?;
        } else {
            self.mark_collection_failed(id, "declined by the payer in the sandbox").await?;
        }
        self.get_collection(ctx, id).await
    }

    pub(super) async fn mark_collection_succeeded(&self, id: Uuid, reference: Option<&str>) -> Result<(), BankError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT tenant_id, mode, status, account_id, amount_minor, currency FROM collections WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        let (tenant_id, mode, status): (Uuid, String, String) =
            (row.try_get("tenant_id")?, row.try_get("mode")?, row.try_get("status")?);
        if status == "succeeded" {
            return Ok(());
        }
        // The money really arrived, so credit it even if the request had expired or been marked failed.
        let (account_id, amount, currency): (Uuid, Cents, String) =
            (row.try_get("account_id")?, row.try_get("amount_minor")?, row.try_get("currency")?);
        credit_in(&mut tx, account_id, amount, TransactionKind::Collection).await?;
        // The platform's fee for money coming in. Never more than the money that came.
        let live = mode == "live";
        let ctx = TenantContext {
            tenant_id,
            mode: if live { super::Mode::Live } else { super::Mode::Test },
            key_id: Uuid::nil(),
            rate_limit_per_min: None,
        };
        let (fee, fee_mode) = fee_for_in(&mut tx, tenant_id, "collect", amount).await?;
        let fee = if fee <= amount { fee } else { 0 };
        charge_fee_in(&mut tx, &ctx, "collection", id, "collect", account_id, &currency, amount, fee, &fee_mode)
            .await?;
        sqlx::query("UPDATE collections SET fee_minor = $1 WHERE id = $2").bind(fee).bind(id).execute(&mut *tx).await?;
        sqlx::query("UPDATE collections SET status = 'succeeded', rail_reference = COALESCE($1, rail_reference), failure_reason = NULL, updated_at = $2 WHERE id = $3")
            .bind(reference)
            .bind(now_secs() as i64)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let mut object = json!(collection_in(&mut tx, id).await?);
        if status != "pending" {
            object["late"] = json!(true);
        }
        webhooks::emit(&mut tx, tenant_id, mode == "live", "collection.succeeded", object).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn mark_collection_failed(&self, id: Uuid, reason: &str) -> Result<(), BankError> {
        let mut tx = self.pool.begin().await?;
        let row =
            sqlx::query("SELECT tenant_id, mode FROM collections WHERE id = $1 AND status = 'pending' FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(row) = row else { return Ok(()) };
        sqlx::query("UPDATE collections SET status = 'failed', failure_reason = $1, updated_at = $2 WHERE id = $3")
            .bind(reason.chars().take(200).collect::<String>())
            .bind(now_secs() as i64)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let object = collection_in(&mut tx, id).await?;
        webhooks::emit(
            &mut tx,
            row.try_get("tenant_id")?,
            row.try_get::<String, _>("mode")? == "live",
            "collection.failed",
            json!(object),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Close requests nobody answered in time. Run by the background worker.
    pub async fn expire_collections(&self, now: i64) -> Result<usize, BankError> {
        let mut tx = self.pool.begin().await?;
        let due = sqlx::query(
            "UPDATE collections SET status = 'expired', updated_at = $1
             WHERE id IN (SELECT id FROM collections WHERE status = 'pending' AND expires_at <= $1 LIMIT 500 FOR UPDATE SKIP LOCKED)
             RETURNING id, tenant_id, mode",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        for row in &due {
            let object = collection_in(&mut tx, row.try_get("id")?).await?;
            webhooks::emit(
                &mut tx,
                row.try_get("tenant_id")?,
                row.try_get::<String, _>("mode")? == "live",
                "collection.expired",
                json!(object),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(due.len())
    }
}
