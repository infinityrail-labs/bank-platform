//! Background jobs that run while the server is up:
//!   - every 5 s: deliver queued webhooks to client companies (webhooks.rs).
//!   - every 60 s: close UPI collect requests nobody answered in time.
//!   - every ANCHOR_INTERVAL_SECS (default 3600): record a chain anchor and re-verify the
//!     whole chain. A failure turns `/ready` red, sets `bank_chain_valid 0` and logs at ERROR.
//!   - if AUTO_RECOVERY=true, every RECOVERY_INTERVAL_SECS (default 300): collect open
//!     receivables from customer balances. Off by default: taking money from customers
//!     automatically is a policy decision for the bank and its lawyers.

use std::sync::Arc;
use std::time::Duration;

use crate::bank::Bank;
use crate::metrics::Metrics;
use crate::tenant::Platform;
use crate::webhooks::Webhooks;

pub struct WorkerConfig {
    pub anchor_every: Duration,
    pub recovery_every: Option<Duration>,
    /// The client platform and its webhook sender, when the platform is enabled.
    pub platform: Option<(Platform, Webhooks)>,
}

pub fn spawn(bank: Bank, metrics: Arc<Metrics>, config: WorkerConfig) {
    tokio::spawn(async move {
        let mut anchor_timer = tokio::time::interval(config.anchor_every);
        let mut recovery_timer = tokio::time::interval(config.recovery_every.unwrap_or(Duration::from_secs(3600)));
        recovery_timer.tick().await; // skip the immediate first tick
        let mut webhook_timer = tokio::time::interval(Duration::from_secs(5));
        let mut expiry_timer = tokio::time::interval(Duration::from_secs(60));
        let platform = config.platform;
        loop {
            tokio::select! {
                _ = anchor_timer.tick() => { anchor_and_verify(&bank, &metrics).await; }
                _ = recovery_timer.tick(), if config.recovery_every.is_some() => { recover_all(&bank).await; }
                _ = webhook_timer.tick(), if platform.is_some() => {
                    if let Some((_, webhooks)) = &platform {
                        if let Err(e) = webhooks.dispatch_due(crate::bank::now_secs() as i64).await {
                            tracing::error!("webhook delivery run failed: {e}");
                        }
                    }
                }
                _ = expiry_timer.tick(), if platform.is_some() => {
                    if let Some((platform, _)) = &platform {
                        match platform.expire_collections(crate::bank::now_secs() as i64).await {
                            Ok(n) if n > 0 => tracing::info!(expired = n, "collect requests expired"),
                            Ok(_) => {}
                            Err(e) => tracing::error!("expiring collections failed: {e}"),
                        }
                    }
                }
            }
        }
    });
}

/// Record an anchor, then verify everything. Returns whether the chain is valid.
pub async fn anchor_and_verify(bank: &Bank, metrics: &Metrics) -> bool {
    match bank.record_anchor().await {
        Ok(anchor) => {
            tracing::info!(head_index = anchor.head_index, head_hash = %anchor.head_hash, "chain anchor recorded")
        }
        Err(e) => tracing::error!("could not record a chain anchor: {e}"),
    }
    match bank.verify_chain().await {
        Ok(status) => {
            metrics.set_chain_ok(status.valid);
            if !status.valid {
                tracing::error!(
                    first_bad_block = ?status.first_bad_block,
                    first_bad_anchor = ?status.first_bad_anchor,
                    "CHAIN VERIFICATION FAILED: the ledger history may have been altered"
                );
            }
            status.valid
        }
        Err(e) => {
            tracing::error!("chain verification could not run: {e}");
            false
        }
    }
}

/// Collect every open receivable as far as customer balances allow.
pub async fn recover_all(bank: &Bank) {
    let open = match bank.receivables(true).await {
        Ok(list) => list,
        Err(e) => {
            tracing::error!("recovery could not list receivables: {e}");
            return;
        }
    };
    for receivable in open {
        match bank.collect_receivable(receivable.id).await {
            Ok(r) if r.collected_minor > receivable.collected_minor => {
                tracing::info!(receivable = %r.id, collected = r.collected_minor - receivable.collected_minor, "recovered");
            }
            Ok(_) => {}
            Err(e) => tracing::error!(receivable = %receivable.id, "recovery failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::insert_user;
    use sqlx::PgPool;

    #[sqlx::test]
    async fn a_healthy_chain_passes_and_an_altered_one_raises_the_alarm(pool: PgPool) {
        let bank = Bank::new(pool.clone()).await.unwrap();
        let user = insert_user(&pool).await;
        let acct = bank.open_account(user, "Asha", "INR").await.unwrap().id;
        bank.deposit(acct, 500).await.unwrap();
        let metrics = Metrics::new();

        assert!(anchor_and_verify(&bank, &metrics).await);
        assert!(metrics.chain_ok());
        assert_eq!(bank.anchors(10).await.unwrap().len(), 1);

        sqlx::query("ALTER TABLE blocks DISABLE TRIGGER blocks_append_only").execute(&pool).await.unwrap();
        sqlx::query("UPDATE blocks SET amount_minor = 1 WHERE idx = 1").execute(&pool).await.unwrap();
        assert!(!anchor_and_verify(&bank, &metrics).await);
        assert!(!metrics.chain_ok());
    }

    #[sqlx::test]
    async fn recovery_collects_what_customers_can_pay(pool: PgPool) {
        let bank = Bank::new(pool.clone()).await.unwrap();
        let user = insert_user(&pool).await;
        let acct = bank.open_account(user, "Asha", "INR").await.unwrap().id;
        let mut tx = bank.pool().begin().await.unwrap();
        crate::receivables::create_and_sweep(&mut tx, acct, 1_000, "dispute", "test").await.unwrap();
        tx.commit().await.unwrap();

        bank.deposit(acct, 400).await.unwrap();
        recover_all(&bank).await;
        assert_eq!(bank.receivables(true).await.unwrap()[0].collected_minor, 400);
        bank.deposit(acct, 5_000).await.unwrap();
        recover_all(&bank).await;
        assert!(bank.receivables(true).await.unwrap().is_empty());
        assert_eq!(bank.get_account_for(user, acct).await.unwrap().balance_minor, 4_400);
    }
}
