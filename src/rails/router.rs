//! Choosing between several banks for the same rail.
//!
//! Order of preference: the bank that costs us least for this amount, then the lower `priority`
//! number, then the name (so the order is always the same). A bank is skipped when it is
//! disabled, when the amount is outside its range, or when its circuit is open: after 3 failures
//! in a row we leave it alone for 30 seconds instead of making every payment wait on a dead bank.
//!
//! Failover (trying the next bank) happens only after `NotSent`; see the notes in mod.rs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::Rail;
use crate::models::Cents;

const FAILURES_TO_OPEN: u32 = 3;
const OPEN_SECS: u64 = 30;

/// How one bank is used for one rail. Stored in the `rail_routes` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRule {
    pub priority: i32,
    pub enabled: bool,
    pub min_minor: Cents,
    pub max_minor: Option<Cents>,
    /// What this bank charges US, so the cheapest can be chosen.
    pub cost_fixed_minor: Cents,
    pub cost_bps: i32,
}

impl Default for RouteRule {
    /// A bank with no rule is enabled, unlimited and priority 100.
    fn default() -> Self {
        RouteRule { priority: 100, enabled: true, min_minor: 0, max_minor: None, cost_fixed_minor: 0, cost_bps: 0 }
    }
}

impl RouteRule {
    fn cost(&self, amount: Cents) -> i128 {
        self.cost_fixed_minor as i128 + (amount as i128 * self.cost_bps as i128 + 5_000) / 10_000
    }

    fn accepts(&self, amount: Cents) -> bool {
        self.enabled && amount >= self.min_minor && self.max_minor.is_none_or(|max| amount <= max)
    }
}

#[derive(Default)]
struct Health {
    failures: u32,
    open_until: u64,
}

#[derive(Default)]
pub struct Router {
    health: Mutex<HashMap<String, Health>>,
}

impl Router {
    pub fn new() -> Router {
        Router::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Health>> {
        self.health.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_open(&self, name: &str, now: u64) -> bool {
        self.lock().get(name).is_some_and(|h| h.open_until > now)
    }

    pub fn record_success(&self, name: &str) {
        self.lock().remove(name);
    }

    /// The bank did not answer properly (could not be reached, or gave no clear answer).
    pub fn record_failure(&self, name: &str, now: u64) {
        let mut health = self.lock();
        let entry = health.entry(name.to_string()).or_default();
        entry.failures += 1;
        if entry.failures >= FAILURES_TO_OPEN {
            entry.open_until = now + OPEN_SECS;
            entry.failures = 0;
        }
    }

    /// The banks to try, in order, for a payment of `amount`.
    pub fn order(
        &self,
        adapters: &[Arc<dyn Rail>],
        rules: &HashMap<String, RouteRule>,
        amount: Cents,
        now: u64,
    ) -> Vec<Arc<dyn Rail>> {
        let rule_of = |a: &Arc<dyn Rail>| rules.get(a.name()).cloned().unwrap_or_default();
        let mut usable: Vec<_> =
            adapters.iter().filter(|a| rule_of(a).accepts(amount) && !self.is_open(a.name(), now)).cloned().collect();
        usable.sort_by_key(|a| {
            let rule = rule_of(a);
            (rule.cost(amount), rule.priority, a.name())
        });
        usable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rails::{CollectionRequest, PayoutRequest, RailAck, RailError, RailEvent};
    use async_trait::async_trait;
    use axum::http::HeaderMap;

    struct Named(&'static str);

    #[async_trait]
    impl Rail for Named {
        fn name(&self) -> &'static str {
            self.0
        }
        async fn submit_payout(&self, _: &PayoutRequest) -> Result<RailAck, RailError> {
            Err(RailError::Unavailable("unused".into()))
        }
        async fn request_collection(&self, _: &CollectionRequest) -> Result<RailAck, RailError> {
            Err(RailError::Unavailable("unused".into()))
        }
        fn parse_callback(&self, _: &HeaderMap, _: &[u8]) -> Result<RailEvent, RailError> {
            Err(RailError::Rejected("unused".into()))
        }
    }

    fn banks() -> Vec<Arc<dyn Rail>> {
        vec![Arc::new(Named("alpha")), Arc::new(Named("beta")), Arc::new(Named("gamma"))]
    }

    fn names(list: Vec<Arc<dyn Rail>>) -> Vec<&'static str> {
        list.iter().map(|a| a.name()).collect()
    }

    fn rule(priority: i32, fixed: Cents, bps: i32) -> RouteRule {
        RouteRule { priority, cost_fixed_minor: fixed, cost_bps: bps, ..RouteRule::default() }
    }

    #[test]
    fn the_cheapest_bank_goes_first_then_priority_then_name() {
        let router = Router::new();
        let rules = HashMap::from([
            ("alpha".into(), rule(1, 500, 0)),
            ("beta".into(), rule(2, 100, 0)),
            ("gamma".into(), rule(3, 100, 0)),
        ]);
        assert_eq!(names(router.order(&banks(), &rules, 10_000, 0)), vec!["beta", "gamma", "alpha"]);
        // With no rules at all every bank ties and the order is by name.
        assert_eq!(names(router.order(&banks(), &HashMap::new(), 10_000, 0)), vec!["alpha", "beta", "gamma"]);
    }

    #[test]
    fn percentage_costs_change_the_order_with_the_amount() {
        let router = Router::new();
        // alpha: flat 50. beta: 1% (cheaper for small payments, dearer for big ones).
        let rules = HashMap::from([("alpha".into(), rule(1, 50, 0)), ("beta".into(), rule(1, 0, 100))]);
        assert_eq!(router.order(&banks(), &rules, 1_000, 0)[0].name(), "gamma"); // free, no rule
        let two = &banks()[..2];
        assert_eq!(router.order(two, &rules, 1_000, 0)[0].name(), "beta"); // 10 < 50
        assert_eq!(router.order(two, &rules, 100_000, 0)[0].name(), "alpha"); // 1000 > 50
    }

    #[test]
    fn disabled_banks_and_amounts_outside_the_range_are_skipped() {
        let router = Router::new();
        let rules = HashMap::from([
            ("alpha".into(), RouteRule { enabled: false, ..RouteRule::default() }),
            ("beta".into(), RouteRule { max_minor: Some(5_000), ..RouteRule::default() }),
            ("gamma".into(), RouteRule { min_minor: 1_000, ..RouteRule::default() }),
        ]);
        assert_eq!(names(router.order(&banks(), &rules, 2_000, 0)), vec!["beta", "gamma"]);
        assert_eq!(names(router.order(&banks(), &rules, 9_000, 0)), vec!["gamma"]);
        assert_eq!(names(router.order(&banks(), &rules, 500, 0)), vec!["beta"]);
    }

    #[test]
    fn a_bank_that_keeps_failing_is_left_alone_for_a_while() {
        let router = Router::new();
        for _ in 0..2 {
            router.record_failure("alpha", 100);
        }
        assert_eq!(router.order(&banks(), &HashMap::new(), 1_000, 100).len(), 3, "two failures: still in use");
        router.record_failure("alpha", 100);
        assert!(router.is_open("alpha", 120));
        assert_eq!(names(router.order(&banks(), &HashMap::new(), 1_000, 120)), vec!["beta", "gamma"]);
        assert!(!router.is_open("alpha", 130), "tried again after 30 seconds");
        // A success clears the count, so failures must be consecutive to matter.
        router.record_failure("beta", 0);
        router.record_failure("beta", 0);
        router.record_success("beta");
        router.record_failure("beta", 0);
        assert!(!router.is_open("beta", 1));
    }
}
