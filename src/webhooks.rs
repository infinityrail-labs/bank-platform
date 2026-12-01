//! Webhooks: telling a client company that something happened.
//!
//! How it stays reliable (the "outbox" pattern):
//!   1. The event row is written in the SAME database transaction as the change itself,
//!      so a change can never happen without its event, and an event never exists for a
//!      change that rolled back.
//!   2. A background job (worker.rs) delivers pending events, signed, and retries failures
//!      with growing delays (30 s, 1 min, 2 min ... up to 6 h) for 12 attempts.
//!   3. Clients that miss events can read them again with `GET /v1/events`.
//!
//! How a client checks a message is really from us: every delivery carries
//!   X-Bank-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "<t>.<raw body>">
//! computed with the client's webhook secret. Reject messages whose `t` is more than 5 minutes
//! old (replay protection). Each tenant's secret is derived from the platform master key,
//! never stored, and can be rotated.
//!
//! Safety: only public https URLs are accepted, every address the name resolves to is
//! checked at delivery time, and redirects are never followed, so a client cannot aim our
//! server at our own internal network.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::bank::now_secs;
use crate::errors::BankError;
use crate::upi;

const MAX_ATTEMPTS: i32 = 12;
const BATCH: i64 = 50;
/// While a delivery is being attempted, other workers leave the event alone for this long.
const LEASE_SECS: i64 = 60;
#[allow(dead_code)] // used by verify_signature_header
pub const SIGNATURE_TOLERANCE_SECS: i64 = 300;

/// The signing secret for one tenant. Derived, not stored.
pub fn webhook_secret(master_key: &[u8], tenant_id: Uuid, version: i32) -> String {
    upi::sign(master_key, format!("webhook:{tenant_id}:{version}").as_bytes())
}

/// The value of the `X-Bank-Signature` header.
pub fn signature_header(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut signed = format!("{timestamp}.").into_bytes();
    signed.extend_from_slice(body);
    format!("t={timestamp},v1={}", upi::sign(secret.as_bytes(), &signed))
}

/// What a client does on receipt: check the signature and that the message is fresh.
/// (The server never receives its own webhooks; this is the reference for the SDKs and the tests.)
#[allow(dead_code)]
pub fn verify_signature_header(secret: &str, header: &str, body: &[u8], now: i64) -> bool {
    let mut timestamp = None;
    let mut signature = None;
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) => timestamp = v.parse::<i64>().ok(),
            Some(("v1", v)) => signature = Some(v),
            _ => {}
        }
    }
    let (Some(timestamp), Some(signature)) = (timestamp, signature) else { return false };
    if (now - timestamp).abs() > SIGNATURE_TOLERANCE_SECS {
        return false;
    }
    let mut signed = format!("{timestamp}.").into_bytes();
    signed.extend_from_slice(body);
    upi::verify_signature(secret.as_bytes(), &signed, signature)
}

/// True for addresses on the public internet. Private, loopback, link-local (this includes the
/// cloud metadata address 169.254.169.254), shared and reserved ranges are NOT public.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1])) // carrier-grade NAT
                || o[0] >= 240) // reserved
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(mapped));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00 // unique local
                || (first & 0xffc0) == 0xfe80) // link local
        }
    }
}

/// Is this an address we are willing to send webhooks to?
pub fn validate_url(url: &str, allow_http: bool) -> Result<(), BankError> {
    let parsed = reqwest::Url::parse(url).map_err(|_| BankError::InvalidWebhookUrl)?;
    let scheme_ok = parsed.scheme() == "https" || (allow_http && parsed.scheme() == "http");
    let host = parsed.host_str().ok_or(BankError::InvalidWebhookUrl)?.to_lowercase();
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let host_ok = if let Ok(ip) = bare.parse::<IpAddr>() {
        allow_http || is_public_ip(ip)
    } else {
        allow_http
            || !(bare == "localhost"
                || bare.ends_with(".localhost")
                || bare.ends_with(".local")
                || bare.ends_with(".internal")
                || !bare.contains('.'))
    };
    let clean = parsed.username().is_empty() && parsed.password().is_none() && url.len() <= 2_000;
    if scheme_ok && host_ok && clean {
        Ok(())
    } else {
        Err(BankError::InvalidWebhookUrl)
    }
}

/// Queue an event for a tenant. Call it INSIDE the transaction that makes the change.
pub async fn emit(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    livemode: bool,
    event_type: &str,
    object: serde_json::Value,
) -> Result<Uuid, BankError> {
    let id = Uuid::new_v4();
    let now = now_secs() as i64;
    let payload = json!({
        "id": id,
        "type": event_type,
        "livemode": livemode,
        "created_at": now,
        "data": { "object": object },
    });
    sqlx::query(
        "INSERT INTO webhook_events (id, tenant_id, livemode, event_type, payload, status, next_attempt_at, created_at)
         SELECT $1::uuid, $2::uuid, $3::boolean, $4::text, $5::jsonb,
                CASE WHEN webhook_url IS NULL THEN 'skipped' ELSE 'pending' END, $6::bigint, $6::bigint
         FROM tenants WHERE id = $2::uuid",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(livemode)
    .bind(event_type)
    .bind(&payload)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// How long to wait before the next try, after `attempts` failures so far.
pub fn backoff_secs(attempts: i32) -> i64 {
    (30i64 << attempts.clamp(0, 10)).min(6 * 3600)
}

#[derive(Clone)]
pub struct Webhooks {
    pool: PgPool,
    http: reqwest::Client,
    master_key: Arc<Vec<u8>>,
    allow_http: bool,
}

impl Webhooks {
    /// `allow_http` is for development only: it permits http and private addresses.
    pub fn new(pool: PgPool, master_key: Arc<Vec<u8>>, allow_http: bool) -> Result<Webhooks, BankError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("bank-backend-webhooks/1")
            .build()
            .map_err(|_| BankError::Internal)?;
        Ok(Webhooks { pool, http, master_key, allow_http })
    }

    /// Deliver every event that is due. Returns how many were attempted.
    pub async fn dispatch_due(&self, now: i64) -> Result<usize, BankError> {
        // Claim a batch by pushing its next attempt into the future (a lease). The HTTP calls
        // then happen with NO database transaction open. A crash just means a retry later.
        let claimed = sqlx::query(
            "UPDATE webhook_events SET next_attempt_at = $2
             WHERE id IN (SELECT id FROM webhook_events
                          WHERE status = 'pending' AND next_attempt_at <= $1
                          ORDER BY next_attempt_at, seq LIMIT $3 FOR UPDATE SKIP LOCKED)
             RETURNING id, tenant_id, payload, attempts",
        )
        .bind(now)
        .bind(now + LEASE_SECS)
        .bind(BATCH)
        .fetch_all(&self.pool)
        .await?;

        for row in &claimed {
            let id: Uuid = row.try_get("id")?;
            let tenant_id: Uuid = row.try_get("tenant_id")?;
            let payload: serde_json::Value = row.try_get("payload")?;
            let attempts: i32 = row.try_get("attempts")?;
            let outcome = self.deliver(tenant_id, id, &payload, now).await;
            self.record_result(id, attempts, outcome, now).await?;
        }
        Ok(claimed.len())
    }

    /// Err(reason) means "try again later". Ok(false) means the client no longer has a URL.
    async fn deliver(
        &self,
        tenant_id: Uuid,
        event_id: Uuid,
        payload: &serde_json::Value,
        now: i64,
    ) -> Result<bool, String> {
        let tenant = sqlx::query("SELECT webhook_url, webhook_secret_version FROM tenants WHERE id = $1")
            .bind(tenant_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| format!("database: {e}"))?;
        let Some(tenant) = tenant else { return Ok(false) };
        let url: Option<String> = tenant.try_get("webhook_url").map_err(|e| e.to_string())?;
        let version: i32 = tenant.try_get("webhook_secret_version").map_err(|e| e.to_string())?;
        let Some(url) = url else { return Ok(false) };

        validate_url(&url, self.allow_http).map_err(|e| e.to_string())?;
        if !self.allow_http {
            self.check_resolves_publicly(&url).await?;
        }

        let body = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
        let secret = webhook_secret(&self.master_key, tenant_id, version);
        let response = self
            .http
            .post(&url)
            .header("content-type", "application/json")
            .header("x-bank-event-id", event_id.to_string())
            .header("x-bank-signature", signature_header(&secret, now, &body))
            .body(body)
            .send()
            .await
            .map_err(|e| format!("request failed: {}", e.without_url()))?;
        if response.status().is_success() {
            Ok(true)
        } else {
            Err(format!("client answered HTTP {}", response.status().as_u16()))
        }
    }

    /// Every address the host name points to must be public.
    async fn check_resolves_publicly(&self, url: &str) -> Result<(), String> {
        let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
        let host = parsed.host_str().ok_or("no host")?.to_string();
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addrs =
            tokio::net::lookup_host((host.as_str(), port)).await.map_err(|e| format!("cannot resolve host: {e}"))?;
        let mut any = false;
        for addr in addrs {
            any = true;
            if !is_public_ip(addr.ip()) {
                return Err("the webhook host resolves to a non-public address".into());
            }
        }
        if any {
            Ok(())
        } else {
            Err("the webhook host does not resolve".into())
        }
    }

    async fn record_result(
        &self,
        id: Uuid,
        attempts: i32,
        outcome: Result<bool, String>,
        now: i64,
    ) -> Result<(), BankError> {
        match outcome {
            Ok(true) => {
                sqlx::query("UPDATE webhook_events SET status = 'delivered', attempts = $1, delivered_at = $2, last_error = NULL WHERE id = $3")
                    .bind(attempts + 1)
                    .bind(now)
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
            }
            Ok(false) => {
                sqlx::query("UPDATE webhook_events SET status = 'skipped' WHERE id = $1")
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
            }
            Err(reason) => {
                let attempts = attempts + 1;
                let give_up = attempts >= MAX_ATTEMPTS;
                tracing::warn!(event = %id, attempts, give_up, reason = %reason, "webhook delivery failed");
                sqlx::query("UPDATE webhook_events SET status = $1, attempts = $2, next_attempt_at = $3, last_error = $4 WHERE id = $5")
                    .bind(if give_up { "failed" } else { "pending" })
                    .bind(attempts)
                    .bind(now + backoff_secs(attempts - 1))
                    .bind(reason.chars().take(200).collect::<String>())
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn secrets_are_stable_distinct_and_rotatable() {
        let key = b"0123456789abcdef0123456789abcdef";
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(webhook_secret(key, a, 1), webhook_secret(key, a, 1));
        assert_ne!(webhook_secret(key, a, 1), webhook_secret(key, b, 1));
        assert_ne!(webhook_secret(key, a, 1), webhook_secret(key, a, 2));
        assert_ne!(webhook_secret(key, a, 1), webhook_secret(b"another master key, also 32 chars!!", a, 1));
    }

    #[test]
    fn signatures_check_body_secret_and_age() {
        let header = signature_header("whsec", 1_000, b"{\"a\":1}");
        assert!(verify_signature_header("whsec", &header, b"{\"a\":1}", 1_000));
        assert!(verify_signature_header("whsec", &header, b"{\"a\":1}", 1_299));
        assert!(!verify_signature_header("whsec", &header, b"{\"a\":1}", 1_301)); // too old: replay
        assert!(!verify_signature_header("whsec", &header, b"{\"a\":2}", 1_000)); // body changed
        assert!(!verify_signature_header("other", &header, b"{\"a\":1}", 1_000));
        assert!(!verify_signature_header("whsec", "garbage", b"{\"a\":1}", 1_000));
        assert!(!verify_signature_header("whsec", "t=1000", b"{\"a\":1}", 1_000));
    }

    #[test]
    fn only_public_addresses_count_as_public() {
        for bad in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "250.1.1.1",
        ] {
            assert!(!is_public_ip(bad.parse().unwrap()), "{bad}");
        }
        for good in ["8.8.8.8", "1.1.1.1", "203.0.113.5", "100.63.0.1"] {
            assert!(is_public_ip(good.parse().unwrap()), "{good}");
        }
        assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_public_ip("fd00::1".parse().unwrap()));
        assert!(!is_public_ip("fe80::1".parse().unwrap()));
        assert!(!is_public_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("::ffff:10.0.0.1".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 4, 4))));
    }

    #[test]
    fn webhook_urls_must_be_public_https() {
        assert!(validate_url("https://hooks.client.com/bank", false).is_ok());
        for bad in [
            "http://hooks.client.com/x",
            "https://localhost/x",
            "https://127.0.0.1/x",
            "https://10.0.0.5/x",
            "https://169.254.169.254/latest",
            "https://[::1]/x",
            "https://intranet/x",
            "https://db.internal/x",
            "https://user:pw@hooks.client.com/x",
            "ftp://hooks.client.com/x",
            "not a url",
            "https://printer.local/x",
        ] {
            assert_eq!(validate_url(bad, false), Err(BankError::InvalidWebhookUrl), "{bad}");
        }
        // Development mode relaxes the rules.
        assert!(validate_url("http://127.0.0.1:9000/hook", true).is_ok());
    }

    #[test]
    fn retries_back_off_up_to_six_hours() {
        assert_eq!(backoff_secs(0), 30);
        assert_eq!(backoff_secs(1), 60);
        assert_eq!(backoff_secs(5), 960);
        assert_eq!(backoff_secs(11), 6 * 3600);
        assert_eq!(backoff_secs(50), 6 * 3600);
    }
}
