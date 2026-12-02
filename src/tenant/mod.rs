//! The platform: client companies ("tenants") use the bank through an API.
//!
//! - A tenant has API keys. A key is either `test` (sandbox: the simulator rail, fake money)
//!   or `live`. The two modes are completely separate worlds: customers and accounts created
//!   with a test key cannot be seen with a live key, and the reverse.
//! - A tenant's end customers are rows in `users` that cannot log in. Every lookup is scoped
//!   by tenant AND mode, so one client can never read, spend or send money from another's accounts.
//! - Keys are shown once and stored only as a SHA-256 hash.
//!
//! payouts.rs and collections.rs hold the money-through-rails flows.

use std::sync::Arc;

use axum::http::HeaderMap;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::bank::{account_from_row, now_secs, Bank, HistoryPage, ACCOUNT_COLS};
use crate::errors::BankError;
use crate::models::{Account, Cents, TransferReceipt};
use crate::rails::{RailError, RailEvent, Rails, Router};
use crate::webhooks::{self, webhook_secret};

mod collections;
mod controls;
mod fees;
mod overview;
mod payouts;
mod routing;
#[cfg(test)]
mod tests;

pub use collections::{Collection, NewCollection};
pub use controls::{TenantLimits, TenantSettings};
pub use fees::{BillingLine, FeeQuote, FeeSchedule, TenantBilling};
pub use overview::Overview;
pub use payouts::{NewPayout, Payout};
pub use routing::RailStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Test,
    Live,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Test => "test",
            Mode::Live => "live",
        }
    }

    pub fn parse(text: &str) -> Option<Mode> {
        match text {
            "test" => Some(Mode::Test),
            "live" => Some(Mode::Live),
            _ => None,
        }
    }

    pub fn livemode(&self) -> bool {
        *self == Mode::Live
    }
}

/// Who is calling and in which world. Produced by `Platform::authenticate`.
#[derive(Debug, Clone)]
pub struct TenantContext {
    pub tenant_id: Uuid,
    pub mode: Mode,
    pub key_id: Uuid,
    /// This client's own cap on requests per minute per key, if the operator set one.
    pub rate_limit_per_min: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct Tenant {
    pub id: Uuid,
    pub name: String,
    pub status: String,
    pub webhook_url: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Serialize)]
pub struct ApiKeyInfo {
    pub id: Uuid,
    pub name: String,
    pub mode: String,
    /// The first characters of the key, enough to recognise it. Not secret.
    pub prefix: String,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct Customer {
    pub id: Uuid,
    pub external_ref: String,
    pub name: String,
    /// unverified, pending, verified or rejected
    pub kyc_status: String,
    /// Daily cap across all of this customer's accounts of one currency, in minor units. None = no cap.
    pub daily_limit_minor: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct EventRecord {
    pub id: Uuid,
    /// Strictly increasing. Pass the smallest one you have as `before` to read older events.
    pub seq: i64,
    #[serde(rename = "type")]
    pub event_type: String,
    pub status: String,
    pub attempts: i32,
    pub created_at: i64,
    pub payload: serde_json::Value,
}

#[derive(Clone)]
pub struct Platform {
    pool: PgPool,
    bank: Bank,
    master_key: Arc<Vec<u8>>,
    rails: Arc<Rails>,
    router: Arc<Router>,
    allow_http_webhooks: bool,
}

impl Platform {
    pub fn new(
        pool: PgPool,
        bank: Bank,
        master_key: Vec<u8>,
        rails: Arc<Rails>,
        allow_http_webhooks: bool,
    ) -> Platform {
        Platform {
            pool,
            bank,
            master_key: Arc::new(master_key),
            rails,
            router: Arc::new(Router::new()),
            allow_http_webhooks,
        }
    }

    pub fn master_key(&self) -> Arc<Vec<u8>> {
        self.master_key.clone()
    }

    // ---------- tenants (operator actions) ----------

    pub async fn create_tenant(&self, name: &str, webhook_url: Option<&str>) -> Result<Tenant, BankError> {
        let name = name.trim();
        if name.is_empty() || name.len() > 100 {
            return Err(BankError::InvalidRequest);
        }
        if let Some(url) = webhook_url {
            webhooks::validate_url(url, self.allow_http_webhooks)?;
        }
        let id = Uuid::new_v4();
        let now = now_secs() as i64;
        sqlx::query(
            "INSERT INTO tenants (id, name, status, webhook_url, created_at) VALUES ($1, $2, 'active', $3, $4)",
        )
        .bind(id)
        .bind(name)
        .bind(webhook_url)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(Tenant {
            id,
            name: name.to_string(),
            status: "active".into(),
            webhook_url: webhook_url.map(str::to_string),
            created_at: now,
        })
    }

    pub async fn list_tenants(&self) -> Result<Vec<Tenant>, BankError> {
        let rows = sqlx::query("SELECT id, name, status, webhook_url, created_at FROM tenants ORDER BY created_at, id")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(|r| tenant_from_row(r).map_err(BankError::from)).collect()
    }

    pub async fn set_tenant_status(&self, id: Uuid, status: &str) -> Result<(), BankError> {
        if status != "active" && status != "suspended" {
            return Err(BankError::InvalidAction);
        }
        let done = sqlx::query("UPDATE tenants SET status = $1 WHERE id = $2")
            .bind(status)
            .bind(id)
            .execute(&self.pool)
            .await?;
        if done.rows_affected() == 0 {
            Err(BankError::ItemNotFound)
        } else {
            Ok(())
        }
    }

    pub async fn set_webhook_url(&self, id: Uuid, url: Option<&str>) -> Result<(), BankError> {
        if let Some(url) = url {
            webhooks::validate_url(url, self.allow_http_webhooks)?;
        }
        let done = sqlx::query("UPDATE tenants SET webhook_url = $1 WHERE id = $2")
            .bind(url)
            .bind(id)
            .execute(&self.pool)
            .await?;
        if done.rows_affected() == 0 {
            Err(BankError::ItemNotFound)
        } else {
            Ok(())
        }
    }

    /// The tenant's webhook signing secret.
    pub async fn webhook_secret(&self, tenant_id: Uuid) -> Result<String, BankError> {
        let version: i32 = sqlx::query_scalar("SELECT webhook_secret_version FROM tenants WHERE id = $1")
            .bind(tenant_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::ItemNotFound)?;
        Ok(webhook_secret(&self.master_key, tenant_id, version))
    }

    /// Replace the signing secret. The old one stops working immediately.
    pub async fn rotate_webhook_secret(&self, tenant_id: Uuid) -> Result<String, BankError> {
        let version: i32 = sqlx::query_scalar(
            "UPDATE tenants SET webhook_secret_version = webhook_secret_version + 1 WHERE id = $1 RETURNING webhook_secret_version",
        )
        .bind(tenant_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        Ok(webhook_secret(&self.master_key, tenant_id, version))
    }

    // ---------- API keys ----------

    /// Returns the key's details AND the key itself. The key cannot be read again.
    pub async fn create_api_key(
        &self,
        tenant_id: Uuid,
        name: &str,
        mode: Mode,
    ) -> Result<(ApiKeyInfo, String), BankError> {
        let name = name.trim();
        if name.is_empty() || name.len() > 100 {
            return Err(BankError::InvalidRequest);
        }
        let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM tenants WHERE id = $1")
            .bind(tenant_id)
            .fetch_optional(&self.pool)
            .await?;
        exists.ok_or(BankError::ItemNotFound)?;

        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let key = format!("bk_{}_{}", mode.as_str(), hex::encode(bytes));
        let prefix: String = key.chars().take(12).collect();
        let (id, now) = (Uuid::new_v4(), now_secs() as i64);
        sqlx::query("INSERT INTO api_keys (id, tenant_id, name, mode, prefix, key_hash, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7)")
            .bind(id)
            .bind(tenant_id)
            .bind(name)
            .bind(mode.as_str())
            .bind(&prefix)
            .bind(key_hash(&key))
            .bind(now)
            .execute(&self.pool)
            .await?;
        let info = ApiKeyInfo {
            id,
            name: name.to_string(),
            mode: mode.as_str().into(),
            prefix,
            created_at: now,
            revoked_at: None,
            last_used_at: None,
        };
        Ok((info, key))
    }

    pub async fn list_api_keys(&self, tenant_id: Uuid) -> Result<Vec<ApiKeyInfo>, BankError> {
        let rows = sqlx::query("SELECT id, name, mode, prefix, created_at, revoked_at, last_used_at FROM api_keys WHERE tenant_id = $1 ORDER BY created_at, id")
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            out.push(ApiKeyInfo {
                id: r.try_get("id")?,
                name: r.try_get("name")?,
                mode: r.try_get("mode")?,
                prefix: r.try_get("prefix")?,
                created_at: r.try_get("created_at")?,
                revoked_at: r.try_get("revoked_at")?,
                last_used_at: r.try_get("last_used_at")?,
            });
        }
        Ok(out)
    }

    pub async fn revoke_api_key(&self, tenant_id: Uuid, key_id: Uuid) -> Result<(), BankError> {
        let done =
            sqlx::query("UPDATE api_keys SET revoked_at = $1 WHERE id = $2 AND tenant_id = $3 AND revoked_at IS NULL")
                .bind(now_secs() as i64)
                .bind(key_id)
                .bind(tenant_id)
                .execute(&self.pool)
                .await?;
        if done.rows_affected() == 0 {
            Err(BankError::ItemNotFound)
        } else {
            Ok(())
        }
    }

    /// Turn an API key into "who and which mode". Unknown, revoked and suspended all fail.
    pub async fn authenticate(&self, key: &str, now: i64) -> Result<TenantContext, BankError> {
        if !(key.starts_with("bk_test_") || key.starts_with("bk_live_")) || key.len() > 100 {
            return Err(BankError::Unauthenticated);
        }
        let row = sqlx::query(
            "SELECT k.id, k.tenant_id, k.mode, t.status, t.api_rate_limit_per_min
             FROM api_keys k JOIN tenants t ON t.id = k.tenant_id
             WHERE k.key_hash = $1 AND k.revoked_at IS NULL",
        )
        .bind(key_hash(key))
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::Unauthenticated)?;
        if row.try_get::<String, _>("status")? != "active" {
            return Err(BankError::TenantSuspended);
        }
        let key_id: Uuid = row.try_get("id")?;
        let mode = Mode::parse(&row.try_get::<String, _>("mode")?).ok_or(BankError::Internal)?;
        // Not on every request: at most once a minute per key.
        sqlx::query(
            "UPDATE api_keys SET last_used_at = $1 WHERE id = $2 AND (last_used_at IS NULL OR last_used_at < $1 - 60)",
        )
        .bind(now)
        .bind(key_id)
        .execute(&self.pool)
        .await?;
        let rate: Option<i32> = row.try_get("api_rate_limit_per_min")?;
        Ok(TenantContext {
            tenant_id: row.try_get("tenant_id")?,
            mode,
            key_id,
            rate_limit_per_min: rate.map(|r| r as u32),
        })
    }

    // ---------- customers and accounts ----------

    /// Create a customer, or return the one that already has this `external_ref`
    /// (so a client can safely retry).
    pub async fn create_customer(
        &self,
        ctx: &TenantContext,
        external_ref: &str,
        name: &str,
    ) -> Result<Customer, BankError> {
        let external_ref = external_ref.trim();
        let name = name.trim();
        let ref_ok =
            !external_ref.is_empty() && external_ref.len() <= 128 && !external_ref.chars().any(char::is_control);
        if !ref_ok || name.is_empty() || name.len() > 100 {
            return Err(BankError::InvalidRequest);
        }
        let id = Uuid::new_v4();
        // No usable password ("!"), and an address that cannot receive mail: this person cannot log in.
        sqlx::query(
            "INSERT INTO users (id, email, password_hash, created_at, tenant_id, mode, external_ref, display_name)
             VALUES ($1, $2, '!', $3, $4, $5, $6, $7)
             ON CONFLICT (tenant_id, mode, external_ref) WHERE tenant_id IS NOT NULL DO NOTHING",
        )
        .bind(id)
        .bind(format!("{id}@customers.invalid"))
        .bind(now_secs() as i64)
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .bind(external_ref)
        .bind(name)
        .execute(&self.pool)
        .await?;
        self.find_customer(ctx, external_ref).await?.ok_or(BankError::Internal)
    }

    pub async fn find_customer(&self, ctx: &TenantContext, external_ref: &str) -> Result<Option<Customer>, BankError> {
        let row = sqlx::query(
            "SELECT id, external_ref, display_name, kyc_status, daily_limit_minor FROM users WHERE tenant_id = $1 AND mode = $2 AND external_ref = $3",
        )
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .bind(external_ref)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| customer_from_row(&r)).transpose().map_err(BankError::from)
    }

    /// The client's customers, newest first. Pass the smallest `created_at` you have as `before`.
    pub async fn list_customers(
        &self,
        ctx: &TenantContext,
        limit: i64,
        before: Option<i64>,
    ) -> Result<Vec<Customer>, BankError> {
        let rows = sqlx::query(
            "SELECT id, external_ref, display_name, kyc_status, daily_limit_minor FROM users
             WHERE tenant_id = $1 AND mode = $2 AND ($3::bigint IS NULL OR created_at < $3)
             ORDER BY created_at DESC, id LIMIT $4",
        )
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .bind(before)
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| customer_from_row(r).map_err(BankError::from)).collect()
    }

    /// All of the client's accounts, newest first.
    pub async fn list_accounts(
        &self,
        ctx: &TenantContext,
        limit: i64,
        before: Option<i64>,
    ) -> Result<Vec<Account>, BankError> {
        let cols = ACCOUNT_COLS.split(", ").map(|c| format!("a.{c}")).collect::<Vec<_>>().join(", ");
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {cols} FROM accounts a JOIN users u ON u.id = a.user_id
             WHERE u.tenant_id = $1 AND u.mode = $2 AND ($3::bigint IS NULL OR a.created_at < $3)
             ORDER BY a.created_at DESC, a.id LIMIT $4"
        )))
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .bind(before)
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| account_from_row(r).map_err(BankError::from)).collect()
    }

    pub async fn get_customer(&self, ctx: &TenantContext, id: Uuid) -> Result<Customer, BankError> {
        let row = sqlx::query(
            "SELECT id, external_ref, display_name, kyc_status, daily_limit_minor FROM users WHERE id = $1 AND tenant_id = $2 AND mode = $3",
        )
        .bind(id)
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::ItemNotFound)?;
        Ok(customer_from_row(&row)?)
    }

    pub async fn create_account(
        &self,
        ctx: &TenantContext,
        customer_id: Uuid,
        currency: &str,
        label: Option<&str>,
    ) -> Result<Account, BankError> {
        let customer = self.get_customer(ctx, customer_id).await?;
        let label = label.map(str::trim).filter(|l| !l.is_empty()).unwrap_or(&customer.name);
        self.bank.open_account(customer_id, label, currency).await
    }

    pub async fn list_customer_accounts(
        &self,
        ctx: &TenantContext,
        customer_id: Uuid,
    ) -> Result<Vec<Account>, BankError> {
        self.get_customer(ctx, customer_id).await?;
        self.bank.list_accounts(customer_id).await
    }

    /// An account, but only one that belongs to THIS tenant in THIS mode.
    /// Anyone else's account looks exactly like a missing one.
    pub async fn account_in_scope(&self, ctx: &TenantContext, id: Uuid) -> Result<Account, BankError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM accounts a JOIN users u ON u.id = a.user_id
             WHERE a.id = $1 AND u.tenant_id = $2 AND u.mode = $3",
            ACCOUNT_COLS.split(", ").map(|c| format!("a.{c}")).collect::<Vec<_>>().join(", ")
        )))
        .bind(id)
        .bind(ctx.tenant_id)
        .bind(ctx.mode.as_str())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::AccountNotFound)?;
        Ok(account_from_row(&row)?)
    }

    pub async fn history(
        &self,
        ctx: &TenantContext,
        account_id: Uuid,
        limit: i64,
        before: Option<i64>,
    ) -> Result<HistoryPage, BankError> {
        let account = self.account_in_scope(ctx, account_id).await?;
        self.bank.history_page(account.user_id, account_id, limit, before).await
    }

    /// Move money between two accounts of the SAME tenant (and mode). Never across tenants.
    pub async fn transfer(
        &self,
        ctx: &TenantContext,
        from: Uuid,
        to: Uuid,
        amount: Cents,
        idempotency_key: Option<String>,
    ) -> Result<TransferReceipt, BankError> {
        let sender = self.account_in_scope(ctx, from).await?;
        self.account_in_scope(ctx, to).await?;
        let receipt = self.bank.transfer(sender.user_id, from, to, amount, idempotency_key).await?;
        // The synchronous answer is the confirmation; this event is for the client's other systems.
        let mut conn = self.pool.acquire().await?;
        let object = serde_json::json!({ "from": from, "to": to, "receipt": receipt });
        webhooks::emit(&mut conn, ctx.tenant_id, ctx.mode.livemode(), "transfer.completed", object).await?;
        Ok(receipt)
    }

    /// Test mode only: put pretend money into an account.
    pub async fn sandbox_fund(&self, ctx: &TenantContext, account_id: Uuid, amount: Cents) -> Result<(), BankError> {
        if ctx.mode != Mode::Test {
            return Err(BankError::SandboxOnly);
        }
        self.account_in_scope(ctx, account_id).await?;
        self.bank.deposit(account_id, amount).await?;
        Ok(())
    }

    // ---------- events ----------

    /// The tenant's events, newest first. For catching up after downtime.
    pub async fn events(
        &self,
        ctx: &TenantContext,
        limit: i64,
        before: Option<i64>,
    ) -> Result<Vec<EventRecord>, BankError> {
        let rows = sqlx::query(
            "SELECT id, seq, event_type, status, attempts, created_at, payload FROM webhook_events
             WHERE tenant_id = $1 AND livemode = $2 AND ($3::bigint IS NULL OR seq < $3)
             ORDER BY seq DESC LIMIT $4",
        )
        .bind(ctx.tenant_id)
        .bind(ctx.mode.livemode())
        .bind(before)
        .bind(limit.clamp(1, 200))
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            out.push(EventRecord {
                id: r.try_get("id")?,
                seq: r.try_get("seq")?,
                event_type: r.try_get("event_type")?,
                status: r.try_get("status")?,
                attempts: r.try_get("attempts")?,
                created_at: r.try_get("created_at")?,
                payload: r.try_get("payload")?,
            });
        }
        Ok(out)
    }

    // ---------- messages from a real rail ----------

    /// A bank's callback. The adapter proves it is genuine or refuses it.
    pub async fn handle_rail_callback(
        &self,
        rail_name: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<(), BankError> {
        let adapter = self.rails.live_by_name(rail_name).ok_or(BankError::ItemNotFound)?;
        let event = adapter.parse_callback(headers, body).map_err(|e| match e {
            RailError::Rejected(_) => BankError::BadSignature,
            RailError::Unavailable(_) | RailError::NotSent(_) => BankError::InvalidRequest,
        })?;
        self.apply_rail_event(event).await
    }

    /// Apply a rail message to the payout or collection it is about. Safe to apply twice.
    pub async fn apply_rail_event(&self, event: RailEvent) -> Result<(), BankError> {
        match event {
            RailEvent::PayoutSettled { payout_id, reference } => {
                self.mark_payout_settled(payout_id, Some(&reference)).await
            }
            RailEvent::PayoutFailed { payout_id, reason } => self.mark_payout_failed(payout_id, &reason).await,
            RailEvent::CollectionSucceeded { collection_id, reference } => {
                self.mark_collection_succeeded(collection_id, Some(&reference)).await
            }
            RailEvent::CollectionFailed { collection_id, reason } => {
                self.mark_collection_failed(collection_id, &reason).await
            }
        }
    }
}

fn key_hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// 1 to 128 characters.
pub(crate) fn check_idempotency_key(key: &str) -> Result<(), BankError> {
    if key.is_empty() || key.len() > 128 || key.chars().any(char::is_control) {
        Err(BankError::IdempotencyKeyRequired)
    } else {
        Ok(())
    }
}

fn tenant_from_row(r: &sqlx::postgres::PgRow) -> Result<Tenant, sqlx::Error> {
    Ok(Tenant {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        status: r.try_get("status")?,
        webhook_url: r.try_get("webhook_url")?,
        created_at: r.try_get("created_at")?,
    })
}

fn customer_from_row(r: &sqlx::postgres::PgRow) -> Result<Customer, sqlx::Error> {
    Ok(Customer {
        id: r.try_get("id")?,
        external_ref: r.try_get("external_ref")?,
        name: r.try_get("display_name")?,
        kyc_status: r.try_get("kyc_status")?,
        daily_limit_minor: r.try_get("daily_limit_minor")?,
    })
}
