//! Layers around every request: security headers, request metrics, browser access (CORS), rate limits.

use std::net::SocketAddr;
use std::time::Instant;

use axum::{
    extract::{ConnectInfo, MatchedPath, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use uuid::Uuid;

use super::AppState;
use crate::bank::now_secs;
use crate::errors::BankError;
use crate::ratelimit::bucket_for;

/// Money data must never be cached or guessed as another content type.
pub(super) async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

/// Gives every request an id, times it, counts it, and writes one log line.
/// Nothing from headers or bodies is logged, so no password, token or card detail can leak.
pub(super) async fn observe(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = request.method().clone();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "unmatched".to_string());
    let request_id = Uuid::new_v4().to_string();

    let mut response = next.run(request).await;

    let status = response.status().as_u16();
    state.metrics.request(&route, status);
    state.metrics.latency(started.elapsed().as_secs_f64());
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    tracing::info!(
        request_id = %request_id,
        method = %method,
        route = %route,
        status,
        latency_ms = started.elapsed().as_millis() as u64,
        "request"
    );
    response
}

/// Is this browser origin on the allow-list? Exact matches only: never a wildcard, never a pattern.
pub(crate) fn origin_allowed(allowed: &[String], origin: &str) -> bool {
    !origin.is_empty() && allowed.iter().any(|a| a == origin)
}

/// Lets approved browser apps call the API from their own address (CORS).
/// Our login uses a bearer token in a header, never a cookie, so an approved origin cannot ride on
/// anyone's browser session. Unlisted origins get no permission headers, so the browser blocks them.
/// This runs outermost, so a preflight question is answered before login or rate limits.
pub(super) async fn cors(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|o| origin_allowed(&state.cors_origins, o))
        .map(str::to_string);

    let is_preflight = request.method() == axum::http::Method::OPTIONS
        && request.headers().contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    if is_preflight {
        let mut response = StatusCode::NO_CONTENT.into_response();
        if let Some(origin) = origin.as_deref().and_then(|o| HeaderValue::from_str(o).ok()) {
            let h = response.headers_mut();
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"));
            h.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("authorization, content-type, idempotency-key"),
            );
            h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
            h.insert(header::VARY, HeaderValue::from_static("Origin"));
        }
        return response;
    }

    let mut response = next.run(request).await;
    if let Some(origin) = origin.as_deref().and_then(|o| HeaderValue::from_str(o).ok()) {
        let h = response.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        h.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static("x-request-id, retry-after"));
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    response
}

/// Per-client request limits (see ratelimit.rs).
pub(super) async fn rate_limit(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if let Some((bucket, max)) = bucket_for(request.uri().path()) {
        let client = client_address(&state, request.headers(), peer);
        if let Err(retry_after) = state.limiter.check(&client, bucket, max, now_secs()) {
            let mut response = BankError::RateLimited.into_response();
            if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
            return response;
        }
    }
    next.run(request).await
}

/// Who is calling. Behind our own proxy the LAST X-Forwarded-For entry is the one the proxy added.
fn client_address(state: &AppState, headers: &HeaderMap, peer: SocketAddr) -> String {
    if state.trust_proxy {
        if let Some(last) =
            headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()).and_then(|v| v.rsplit(',').next())
        {
            let last = last.trim();
            if !last.is_empty() {
                return last.to_string();
            }
        }
    }
    peer.ip().to_string()
}

#[cfg(test)]
mod cors_tests {
    use super::origin_allowed;

    #[test]
    fn only_exact_listed_origins_are_allowed() {
        let allowed = vec!["https://app.example.com".to_string(), "http://localhost:8099".to_string()];
        assert!(origin_allowed(&allowed, "https://app.example.com"));
        assert!(origin_allowed(&allowed, "http://localhost:8099"));
        for bad in [
            "",
            "*",
            "null",
            "https://evil.example.com",
            "https://app.example.com.evil.com",
            "http://app.example.com",
            "https://app.example.com/",
            "https://APP.example.com",
        ] {
            assert!(!origin_allowed(&allowed, bad), "{bad}");
        }
        assert!(!origin_allowed(&[], "https://app.example.com"), "an empty list allows nobody");
    }
}
