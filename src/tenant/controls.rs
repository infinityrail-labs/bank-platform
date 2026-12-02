//! A client's tools to control its own customers and accounts: freeze, limits, close, KYC status.
//! The operator can do the same to any account, and what the operator froze, only the operator can unfreeze.
//! The rules themselves (what a frozen account or a limit blocks) live in ../controls.rs.

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

use super::{Customer, Platform, TenantContext};
use crate::bank::now_secs;
use crate::errors::BankError;
use crate::models::{Account, Cents};
use crate::webhooks;

/// Limits the operator sets for one client. `None` clears a limit.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TenantLimits {
    /// Largest single payout.
    pub max_payout_minor: Option<Cents>,
    /// Largest total of payouts in any 24 hours, across all of the client's accounts.
    pub daily_payout_limit_minor: Option<Cents>,
    /// What a customer who has NOT passed KYC may send out in 24 hours (0 = nothing).
    pub unverified_daily_limit_minor: Option<Cents>,
    /// Requests per minute per API key (default 1,200).
    pub api_rate_limit_per_min: Option<i32>,
}

/// Everything the operator has set for a client, as the client sees it.
#[derive(Debug, Serialize)]
pub struct TenantSettings {
    pub name: String,
    pub status: String,
    pub webhook_url: Option<String>,
    pub max_payout_minor: Option<Cents>,
    pub daily_payout_limit_minor: Option<Cents>,
    pub unverified_daily_limit_minor: Option<Cents>,
    pub api_rate_limit_per_min: Option<i32>,
    pub fee_mode: String,
}

impl Platform {
    pub async fn tenant_settings(&self, tenant_id: Uuid) -> Result<TenantSettings, BankError> {
        let r = sqlx::query(
            "SELECT name, status, webhook_url, max_payout_minor, daily_payout_limit_minor,
                    unverified_daily_limit_minor, api_rate_limit_per_min, fee_mode FROM tenants WHERE id = $1",
        )
        .bind(tenant_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        Ok(TenantSettings {
            name: r.try_get("name")?,
            status: r.try_get("status")?,
            webhook_url: r.try_get("webhook_url")?,
            max_payout_minor: r.try_get("max_payout_minor")?,
            daily_payout_limit_minor: r.try_get("daily_payout_limit_minor")?,
            unverified_daily_limit_minor: r.try_get("unverified_daily_limit_minor")?,
            api_rate_limit_per_min: r.try_get("api_rate_limit_per_min")?,
            fee_mode: r.try_get("fee_mode")?,
        })
    }

    // ---------- the client's own accounts ----------

    pub async fn freeze_account(&self, ctx: &TenantContext, id: Uuid, reason: &str) -> Result<Account, BankError> {
        self.account_in_scope(ctx, id).await?;
        let account = self.bank.set_account_frozen(id, true, Some(reason), "tenant").await?;
        self.announce_account(&account, "account.frozen").await?;
        Ok(account)
    }

    pub async fn unfreeze_account(&self, ctx: &TenantContext, id: Uuid) -> Result<Account, BankError> {
        self.account_in_scope(ctx, id).await?;
        let account = self.bank.set_account_frozen(id, false, None, "tenant").await?;
        self.announce_account(&account, "account.unfrozen").await?;
        Ok(account)
    }

    pub async fn set_limits(
        &self,
        ctx: &TenantContext,
        id: Uuid,
        per_txn: Option<Cents>,
        daily: Option<Cents>,
    ) -> Result<Account, BankError> {
        self.account_in_scope(ctx, id).await?;
        self.bank.set_account_limits(id, per_txn, daily).await
    }

    pub async fn close_account(&self, ctx: &TenantContext, id: Uuid) -> Result<Account, BankError> {
        self.account_in_scope(ctx, id).await?;
        let account = self.bank.close_account(id).await?;
        self.announce_account(&account, "account.closed").await?;
        Ok(account)
    }

    /// Set or clear one customer's daily cap across all their accounts (per currency). `None` clears it.
    /// It is checked in the same transaction as the money move, with the customer row locked.
    pub async fn set_customer_limit(
        &self,
        ctx: &TenantContext,
        customer_id: Uuid,
        daily: Option<Cents>,
    ) -> Result<Customer, BankError> {
        if daily.is_some_and(|d| d <= 0) {
            return Err(BankError::InvalidAmount);
        }
        self.get_customer(ctx, customer_id).await?;
        sqlx::query("UPDATE users SET daily_limit_minor = $1 WHERE id = $2")
            .bind(daily)
            .bind(customer_id)
            .execute(&self.pool)
            .await?;
        self.get_customer(ctx, customer_id).await
    }

    /// `unverified`, `pending`, `verified` or `rejected`. Rejected freezes all the customer's accounts.
    pub async fn set_kyc_status(
        &self,
        ctx: &TenantContext,
        customer_id: Uuid,
        status: &str,
    ) -> Result<Customer, BankError> {
        if !["unverified", "pending", "verified", "rejected"].contains(&status) {
            return Err(BankError::InvalidAction);
        }
        self.get_customer(ctx, customer_id).await?;
        sqlx::query("UPDATE users SET kyc_status = $1 WHERE id = $2")
            .bind(status)
            .bind(customer_id)
            .execute(&self.pool)
            .await?;
        if status == "rejected" {
            for account in self.bank.list_accounts(customer_id).await? {
                if account.status == "active" {
                    let frozen = self.bank.set_account_frozen(account.id, true, Some("KYC rejected"), "tenant").await?;
                    self.announce_account(&frozen, "account.frozen").await?;
                }
            }
        }
        let customer = self.get_customer(ctx, customer_id).await?;
        let mut conn = self.pool.acquire().await?;
        webhooks::emit(&mut conn, ctx.tenant_id, ctx.mode.livemode(), "customer.kyc_updated", json!(customer)).await?;
        Ok(customer)
    }

    // ---------- the operator ----------

    /// Freeze or unfreeze ANY account as the operator.
    pub async fn operator_set_frozen(
        &self,
        account_id: Uuid,
        frozen: bool,
        reason: Option<&str>,
    ) -> Result<Account, BankError> {
        let account = self.bank.set_account_frozen(account_id, frozen, reason, "operator").await?;
        self.announce_account(&account, if frozen { "account.frozen" } else { "account.unfrozen" }).await?;
        Ok(account)
    }

    pub async fn set_tenant_limits(&self, tenant_id: Uuid, limits: TenantLimits) -> Result<(), BankError> {
        let bad = limits.max_payout_minor.is_some_and(|v| v <= 0)
            || limits.daily_payout_limit_minor.is_some_and(|v| v <= 0)
            || limits.unverified_daily_limit_minor.is_some_and(|v| v < 0)
            || limits.api_rate_limit_per_min.is_some_and(|v| v <= 0);
        if bad {
            return Err(BankError::InvalidRequest);
        }
        let done = sqlx::query(
            "UPDATE tenants SET max_payout_minor = $1, daily_payout_limit_minor = $2, unverified_daily_limit_minor = $3, api_rate_limit_per_min = $4 WHERE id = $5",
        )
        .bind(limits.max_payout_minor)
        .bind(limits.daily_payout_limit_minor)
        .bind(limits.unverified_daily_limit_minor)
        .bind(limits.api_rate_limit_per_min)
        .bind(tenant_id)
        .execute(&self.pool)
        .await?;
        if done.rows_affected() == 0 {
            Err(BankError::ItemNotFound)
        } else {
            Ok(())
        }
    }

    /// The client-wide limits, for payouts.
    pub(super) async fn check_tenant_payout_limits(
        &self,
        conn: &mut sqlx::PgConnection,
        ctx: &TenantContext,
        amount: Cents,
        now: i64,
    ) -> Result<(), BankError> {
        // Serialise one client's payouts while we add up its day, so two at once cannot both fit.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("tenantlimit|{}|{}", ctx.tenant_id, ctx.mode.as_str()))
            .execute(&mut *conn)
            .await?;
        let limits = sqlx::query("SELECT max_payout_minor, daily_payout_limit_minor FROM tenants WHERE id = $1")
            .bind(ctx.tenant_id)
            .fetch_one(&mut *conn)
            .await?;
        let per_payout: Option<Cents> = limits.try_get("max_payout_minor")?;
        let daily: Option<Cents> = limits.try_get("daily_payout_limit_minor")?;
        if per_payout.is_some_and(|max| amount > max) {
            return Err(BankError::LimitExceeded);
        }
        if let Some(daily) = daily {
            let sent: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(amount_minor), 0)::bigint FROM payouts
                 WHERE tenant_id = $1 AND mode = $2 AND created_at >= $3 AND status <> 'failed'",
            )
            .bind(ctx.tenant_id)
            .bind(ctx.mode.as_str())
            .bind(now - 86_400)
            .fetch_one(&mut *conn)
            .await?;
            if sent + amount > daily {
                return Err(BankError::LimitExceeded);
            }
        }
        Ok(())
    }

    /// Tell the client about a change to one of its accounts (nothing for non-client accounts).
    async fn announce_account(&self, account: &Account, event_type: &str) -> Result<(), BankError> {
        let owner = sqlx::query("SELECT tenant_id, mode FROM users WHERE id = $1")
            .bind(account.user_id)
            .fetch_one(&self.pool)
            .await?;
        let tenant_id: Option<Uuid> = owner.try_get("tenant_id")?;
        let Some(tenant_id) = tenant_id else { return Ok(()) };
        let mut conn = self.pool.acquire().await?;
        webhooks::emit(&mut conn, tenant_id, owner.try_get::<String, _>("mode")? == "live", event_type, json!(account))
            .await?;
        let _ = now_secs();
        Ok(())
    }
}
