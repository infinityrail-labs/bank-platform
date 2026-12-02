//! Numbers for monitoring, in the Prometheus text format (`GET /metrics`, admin token).
//! Alert on: `bank_chain_valid == 0`, a rising `bank_review_items_open`, open receivables,
//! and a jump in 5xx responses. `bank_http_request_duration_seconds` is a histogram of how long requests take
//! (all routes together, to keep the number of series small), for latency targets (see `ops/slo.yml`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// Upper edges of the latency buckets, in seconds. A request counts in every bucket at or above its time.
const LATENCY_BUCKETS: [f64; 10] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0];

#[derive(Default)]
struct Latency {
    /// Cumulative counts per bucket, then the total count last (the "+Inf" bucket).
    buckets: [u64; LATENCY_BUCKETS.len() + 1],
    sum_seconds: f64,
}

pub struct Metrics {
    latency: Mutex<Latency>,
    requests: Mutex<BTreeMap<(String, u16), u64>>,
    events: Mutex<BTreeMap<String, u64>>,
    chain_ok: AtomicBool,
}

impl Metrics {
    pub fn new() -> Metrics {
        Metrics {
            latency: Mutex::new(Latency::default()),
            requests: Mutex::new(BTreeMap::new()),
            events: Mutex::new(BTreeMap::new()),
            chain_ok: AtomicBool::new(true),
        }
    }

    pub fn request(&self, route: &str, status: u16) {
        *self.requests.lock().unwrap_or_else(|e| e.into_inner()).entry((route.to_string(), status)).or_insert(0) += 1;
    }

    /// Record how long one request took.
    pub fn latency(&self, seconds: f64) {
        let mut l = self.latency.lock().unwrap_or_else(|e| e.into_inner());
        for (i, edge) in LATENCY_BUCKETS.iter().enumerate() {
            if seconds <= *edge {
                l.buckets[i] += 1;
            }
        }
        let last = l.buckets.len() - 1;
        l.buckets[last] += 1;
        l.sum_seconds += seconds;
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
        out.push_str("# TYPE bank_http_request_duration_seconds histogram\n");
        {
            let l = self.latency.lock().unwrap_or_else(|e| e.into_inner());
            for (i, edge) in LATENCY_BUCKETS.iter().enumerate() {
                out.push_str(&format!("bank_http_request_duration_seconds_bucket{{le=\"{edge}\"}} {}\n", l.buckets[i]));
            }
            let total = l.buckets[l.buckets.len() - 1];
            out.push_str(&format!("bank_http_request_duration_seconds_bucket{{le=\"+Inf\"}} {total}\n"));
            out.push_str(&format!("bank_http_request_duration_seconds_sum {}\n", l.sum_seconds));
            out.push_str(&format!("bank_http_request_duration_seconds_count {total}\n"));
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
    fn latency_is_a_cumulative_histogram() {
        let m = Metrics::new();
        m.latency(0.004); // fits every bucket
        m.latency(0.2); // fits 0.25 and up
        m.latency(9.0); // only the total
        let text = m.render(&[]);
        assert!(text.contains("bank_http_request_duration_seconds_bucket{le=\"0.005\"} 1"));
        assert!(text.contains("bank_http_request_duration_seconds_bucket{le=\"0.1\"} 1"));
        assert!(text.contains("bank_http_request_duration_seconds_bucket{le=\"0.25\"} 2"));
        assert!(text.contains("bank_http_request_duration_seconds_bucket{le=\"5\"} 2"));
        assert!(text.contains("bank_http_request_duration_seconds_bucket{le=\"+Inf\"} 3"));
        assert!(text.contains("bank_http_request_duration_seconds_count 3"));
        assert!(text.contains("bank_http_request_duration_seconds_sum 9.204"));
    }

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
