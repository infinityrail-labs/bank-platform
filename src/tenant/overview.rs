//! One call that feeds the operator dashboard's front page.

use std::collections::BTreeMap;

use serde::Serialize;
use sqlx::Row;

use super::Platform;
use crate::bank::now_secs;
use crate::errors::BankError;

#[derive(Debug, Serialize)]
pub struct Overview {
    pub tenants_active: i64,
    pub tenants_suspended: i64,
    /// Payouts created in the last 24 hours, by status.
    pub payouts_24h: BTreeMap<String, i64>,
    pub payouts_in_review: i64,
    pub collections_pending: i64,
    pub webhooks_pending: i64,
    pub webhooks_failed: i64,
    pub accounts_frozen: i64,
}

impl Platform {
    pub async fn overview(&self) -> Result<Overview, BankError> {
        let count = |sql: &'static str| {
            let pool = self.pool.clone();
            async move { sqlx::query_scalar::<_, i64>(sql).fetch_one(&pool).await }
        };
        let rows =
            sqlx::query("SELECT status, count(*)::bigint AS n FROM payouts WHERE created_at >= $1 GROUP BY status")
                .bind(now_secs() as i64 - 86_400)
                .fetch_all(&self.pool)
                .await?;
        let mut payouts_24h = BTreeMap::new();
        for r in &rows {
            payouts_24h.insert(r.try_get::<String, _>("status")?, r.try_get::<i64, _>("n")?);
        }
        Ok(Overview {
            tenants_active: count("SELECT count(*) FROM tenants WHERE status = 'active'").await?,
            tenants_suspended: count("SELECT count(*) FROM tenants WHERE status = 'suspended'").await?,
            payouts_24h,
            payouts_in_review: count("SELECT count(*) FROM payouts WHERE status = 'review'").await?,
            collections_pending: count("SELECT count(*) FROM collections WHERE status = 'pending'").await?,
            webhooks_pending: count("SELECT count(*) FROM webhook_events WHERE status = 'pending'").await?,
            webhooks_failed: count("SELECT count(*) FROM webhook_events WHERE status = 'failed'").await?,
            accounts_frozen: count("SELECT count(*) FROM accounts WHERE status = 'frozen'").await?,
        })
    }
}
