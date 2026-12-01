//! Numbers for monitoring, in the Prometheus text format (`GET /metrics`, admin token).
//! Alert on: `bank_chain_valid == 0`, a rising `bank_review_items_open`, open receivables,
//! and a jump in 5xx responses.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub struct Metrics {
    requests: Mutex<BTreeMap<(String, u16), u64>>,
    events: Mutex<BTreeMap<String, u64>>,
    chain_ok: AtomicBool,
}

impl Metrics {
    pub fn new() -> Metrics {
        Metrics {
            requests: Mutex::new(BTreeMap::new()),
            events: Mutex::new(BTreeMap::new()),
            chain_ok: AtomicBool::new(true),
        }
    }

    pub fn request(&self, route: &str, status: u16) {
        *self.requests.lock().unwrap_or_else(|e| e.into_inner()).entry((route.to_string(), status)).or_insert(0) += 1;
    }

    /// Count something that happened, e.g. "card_webhook_credited".
    pub fn event(&self, name: &str) {
        *self.events.lock().unwrap_or_else(|e| e.into_inner()).entry(name.to_string()).or_insert(0) += 1;
    }

    pub fn set_chain_ok(&self, ok: bool) {
        self.chain_ok.store(ok, Ordering::Relaxed);
    }

    pub fn chain_ok(&self) -> bool {
        self.chain_ok.load(Ordering::Relaxed)
    }

    /// `gauges` are values read from the database at scrape time.
    pub fn render(&self, gauges: &[(&str, f64)]) -> String {
        let mut out = String::new();
        out.push_str("# TYPE bank_http_requests_total counter\n");
        for ((route, status), n) in self.requests.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            out.push_str(&format!("bank_http_requests_total{{route=\"{route}\",status=\"{status}\"}} {n}\n"));
        }
        out.push_str("# TYPE bank_events_total counter\n");
        for (name, n) in self.events.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            out.push_str(&format!("bank_events_total{{event=\"{name}\"}} {n}\n"));
        }
        out.push_str(&format!("# TYPE bank_chain_valid gauge\nbank_chain_valid {}\n", u8::from(self.chain_ok())));
        for (name, value) in gauges {
            out.push_str(&format!("# TYPE {name} gauge\n{name} {value}\n"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_counters_and_gauges() {
        let m = Metrics::new();
        m.request("/accounts/:id", 200);
        m.request("/accounts/:id", 200);
        m.request("/accounts/:id", 404);
        m.event("card_webhook_credited");
        let text = m.render(&[("bank_review_items_open", 2.0)]);
        assert!(text.contains("bank_http_requests_total{route=\"/accounts/:id\",status=\"200\"} 2"));
        assert!(text.contains("bank_http_requests_total{route=\"/accounts/:id\",status=\"404\"} 1"));
        assert!(text.contains("bank_events_total{event=\"card_webhook_credited\"} 1"));
        assert!(text.contains("bank_chain_valid 1"));
        assert!(text.contains("bank_review_items_open 2"));
        m.set_chain_ok(false);
        assert!(m.render(&[]).contains("bank_chain_valid 0"));
    }
}
