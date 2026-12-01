//! Picking the bank for a payment, and moving on to the next one only when that is SAFE.
//! See rails/router.rs for the rules and rails/mod.rs for the meaning of each answer.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;
use sqlx::Row;

use super::{Mode, Platform};
use crate::bank::now_secs;
use crate::errors::BankError;
use crate::models::Cents;
use crate::rails::{CollectionRequest, PayoutRequest, Rail, RailAck, RailError, RailKind, RouteRule};

#[derive(Debug, Serialize)]
pub struct RailStatus {
    pub rail: &'static str,
    pub adapter: &'static str,
    pub enabled: bool,
    pub priority: i32,
    pub min_minor: Cents,
    pub max_minor: Option<Cents>,
    pub cost_fixed_minor: Cents,
    pub cost_bps: i32,
    /// True while the bank is being left alone after repeated failures.
    pub circuit_open: bool,
}

impl Platform {
    /// The banks to try for this payment, best first. Test mode always gets the simulator.
    /// Fails BEFORE any money moves when there is no usable bank.
    pub(super) async fn route(
        &self,
        mode: Mode,
        kind: RailKind,
        amount: Cents,
    ) -> Result<Vec<Arc<dyn Rail>>, BankError> {
        if mode == Mode::Test {
            return Ok(vec![self.rails.sandbox()]);
        }
        let adapters = self.rails.live_adapters(kind);
        if adapters.is_empty() {
            return Err(BankError::RailNotConfigured);
        }
        let ordered = self.router.order(&adapters, &self.route_rules(kind).await?, amount, now_secs());
        if ordered.is_empty() {
            Err(BankError::RailUnavailable)
        } else {
            Ok(ordered)
        }
    }

    async fn route_rules(&self, kind: RailKind) -> Result<HashMap<String, RouteRule>, BankError> {
        let rows = sqlx::query("SELECT adapter, priority, enabled, min_minor, max_minor, cost_fixed_minor, cost_bps FROM rail_routes WHERE rail = $1")
            .bind(kind.as_str())
            .fetch_all(&self.pool)
            .await?;
        let mut rules = HashMap::new();
        for r in &rows {
            rules.insert(
                r.try_get::<String, _>("adapter")?,
                RouteRule {
                    priority: r.try_get("priority")?,
                    enabled: r.try_get("enabled")?,
                    min_minor: r.try_get("min_minor")?,
                    max_minor: r.try_get("max_minor")?,
                    cost_fixed_minor: r.try_get("cost_fixed_minor")?,
                    cost_bps: r.try_get("cost_bps")?,
                },
            );
        }
        Ok(rules)
    }

    /// Send a payout, failing over ONLY after `NotSent`. Returns the answer and which bank gave it.
    pub(super) async fn payout_via(
        &self,
        banks: &[Arc<dyn Rail>],
        request: &PayoutRequest,
    ) -> (Result<RailAck, RailError>, Option<&'static str>) {
        let mut last_reason = String::from("no bank available");
        for bank in banks {
            match bank.submit_payout(request).await {
                Ok(ack) => {
                    self.router.record_success(bank.name());
                    return (Ok(ack), Some(bank.name()));
                }
                Err(RailError::NotSent(reason)) => {
                    self.router.record_failure(bank.name(), now_secs());
                    tracing::warn!(bank = bank.name(), %reason, "bank could not be reached, trying the next one");
                    last_reason = reason;
                }
                Err(RailError::Unavailable(reason)) => {
                    // It may have been sent. A second bank could pay the beneficiary twice: stop here.
                    self.router.record_failure(bank.name(), now_secs());
                    return (Err(RailError::Unavailable(reason)), Some(bank.name()));
                }
                Err(refused) => return (Err(refused), Some(bank.name())),
            }
        }
        (Err(RailError::Rejected(format!("no bank connection was available ({last_reason}); nothing was sent"))), None)
    }

    /// The same, for a collect request.
    pub(super) async fn collection_via(
        &self,
        banks: &[Arc<dyn Rail>],
        request: &CollectionRequest,
    ) -> (Result<RailAck, RailError>, Option<&'static str>) {
        let mut last_reason = String::from("no bank available");
        for bank in banks {
            match bank.request_collection(request).await {
                Ok(ack) => {
                    self.router.record_success(bank.name());
                    return (Ok(ack), Some(bank.name()));
                }
                Err(RailError::NotSent(reason)) => {
                    self.router.record_failure(bank.name(), now_secs());
                    last_reason = reason;
                }
                Err(RailError::Unavailable(reason)) => {
                    self.router.record_failure(bank.name(), now_secs());
                    return (Err(RailError::Unavailable(reason)), Some(bank.name()));
                }
                Err(refused) => return (Err(refused), Some(bank.name())),
            }
        }
        (Err(RailError::Rejected(format!("no bank connection was available ({last_reason}); nothing was sent"))), None)
    }

    // ---------- operator: see and tune the routes ----------

    pub async fn rail_status(&self) -> Result<Vec<RailStatus>, BankError> {
        let mut out = Vec::new();
        for kind in [RailKind::Upi, RailKind::Imps, RailKind::Neft, RailKind::Rtgs] {
            let rules = self.route_rules(kind).await?;
            for adapter in self.rails.live_adapters(kind) {
                let rule = rules.get(adapter.name()).cloned().unwrap_or_default();
                out.push(RailStatus {
                    rail: kind.as_str(),
                    adapter: adapter.name(),
                    enabled: rule.enabled,
                    priority: rule.priority,
                    min_minor: rule.min_minor,
                    max_minor: rule.max_minor,
                    cost_fixed_minor: rule.cost_fixed_minor,
                    cost_bps: rule.cost_bps,
                    circuit_open: self.router.is_open(adapter.name(), now_secs()),
                });
            }
        }
        Ok(out)
    }

    /// Create or change how one bank is used for one rail. The bank must be connected.
    pub async fn set_route_rule(&self, kind: RailKind, adapter: &str, rule: RouteRule) -> Result<(), BankError> {
        if !self.rails.live_adapters(kind).iter().any(|a| a.name() == adapter) {
            return Err(BankError::ItemNotFound);
        }
        let range_ok = rule.min_minor >= 0 && rule.max_minor.is_none_or(|m| m >= rule.min_minor);
        if !range_ok || rule.cost_fixed_minor < 0 || !(0..=10_000).contains(&rule.cost_bps) {
            return Err(BankError::InvalidRequest);
        }
        sqlx::query(
            "INSERT INTO rail_routes (rail, adapter, priority, enabled, min_minor, max_minor, cost_fixed_minor, cost_bps)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (rail, adapter) DO UPDATE SET priority = EXCLUDED.priority, enabled = EXCLUDED.enabled,
               min_minor = EXCLUDED.min_minor, max_minor = EXCLUDED.max_minor,
               cost_fixed_minor = EXCLUDED.cost_fixed_minor, cost_bps = EXCLUDED.cost_bps",
        )
        .bind(kind.as_str())
        .bind(adapter)
        .bind(rule.priority)
        .bind(rule.enabled)
        .bind(rule.min_minor)
        .bind(rule.max_minor)
        .bind(rule.cost_fixed_minor)
        .bind(rule.cost_bps)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
