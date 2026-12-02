//! A simple per-client request limiter: "at most N requests per minute per bucket".
//!
//! This protects login and the public endpoints from floods and password guessing from one
//! address. It is per server instance (a fleet behind a load balancer should ALSO limit at
//! the proxy). Behind a proxy, set TRUST_PROXY=true so the client address is read from the
//! proxy's X-Forwarded-For header; leave it off when the server is directly exposed, because
//! then a client could forge that header.

use std::collections::HashMap;
use std::sync::Mutex;

const WINDOW_SECS: u64 = 60;
const MAX_TRACKED: usize = 50_000;

/// (client, bucket) -> (requests in this window, when the window started)
type Hits = HashMap<(String, &'static str), (u32, u64)>;

#[derive(Default)]
pub struct RateLimiter {
    hits: Mutex<Hits>,
}

impl RateLimiter {
    pub fn new() -> RateLimiter {
        RateLimiter::default()
    }

    /// Count one request. `Err(seconds)` says how long until this client may try again.
    pub fn check(&self, client: &str, bucket: &'static str, max: u32, now: u64) -> Result<(), u64> {
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        if hits.len() >= MAX_TRACKED {
            hits.retain(|_, (_, start)| now < *start + WINDOW_SECS);
        }
        let entry = hits.entry((client.to_string(), bucket)).or_insert((0, now));
        if now >= entry.1 + WINDOW_SECS {
            *entry = (0, now);
        }
        if entry.0 >= max {
            return Err(entry.1 + WINDOW_SECS - now);
        }
        entry.0 += 1;
        Ok(())
    }
}

/// Which bucket a path belongs to, and how many requests per minute it allows.
/// Health checks are not limited so load balancers never get locked out.
pub fn bucket_for(path: &str) -> Option<(&'static str, u32)> {
    match path {
        "/health" | "/ready" => None,
        "/auth/login" | "/auth/register" | "/auth/password-reset/request" | "/auth/password-reset/confirm" => {
            Some(("auth", 10))
        }
        // Signed messages from the bank / provider: generous, they retry in bursts.
        "/card/webhook" | "/upi/confirmations" => Some(("webhook", 600)),
        // Client servers and banks call from a few addresses; each API key has its own allowance too.
        p if p.starts_with("/v1/") => Some(("tenant_ip", 6_000)),
        p if p.starts_with("/rails/") => Some(("webhook", 600)),
        _ => Some(("api", 120)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_up_to_the_limit_then_says_how_long_to_wait() {
        let limiter = RateLimiter::new();
        for _ in 0..3 {
            assert!(limiter.check("1.2.3.4", "auth", 3, 1_000).is_ok());
        }
        assert_eq!(limiter.check("1.2.3.4", "auth", 3, 1_010), Err(50));
    }

    #[test]
    fn clients_and_buckets_are_counted_separately() {
        let limiter = RateLimiter::new();
        assert!(limiter.check("a", "auth", 1, 0).is_ok());
        assert!(limiter.check("a", "auth", 1, 0).is_err());
        assert!(limiter.check("b", "auth", 1, 0).is_ok());
        assert!(limiter.check("a", "api", 1, 0).is_ok());
    }

    #[test]
    fn the_window_resets() {
        let limiter = RateLimiter::new();
        assert!(limiter.check("a", "auth", 1, 100).is_ok());
        assert!(limiter.check("a", "auth", 1, 159).is_err());
        assert!(limiter.check("a", "auth", 1, 160).is_ok());
    }

    #[test]
    fn buckets_for_paths() {
        assert_eq!(bucket_for("/health"), None);
        assert_eq!(bucket_for("/auth/login"), Some(("auth", 10)));
        assert_eq!(bucket_for("/card/webhook").unwrap().0, "webhook");
        assert_eq!(bucket_for("/accounts").unwrap().0, "api");
        assert_eq!(bucket_for("/v1/payouts").unwrap().0, "tenant_ip");
        assert_eq!(bucket_for("/rails/somebank/callback").unwrap().0, "webhook");
    }
}
