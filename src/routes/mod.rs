//! The HTTP endpoints. Each handler: read the request, call the bank, return JSON.
//!
//! Public:
//!   GET  /health, GET /ready            process is up / can reach the database and the chain is valid
//!   POST /auth/register                 {"email", "password"}            (password 12+ chars)
//!   POST /auth/login                    {"email", "password"} -> {"token", "expires_at"}
//!   GET  /rates                         exchange rates, units per 1 USD
//!   GET  /chain/anchors?limit=          published head hashes: keep copies outside the bank!
//!   GET  /upi/sessions/:id              payment status (the id is an unguessable link)
//!   GET  /upi/sessions/:id/qr           the QR code as SVG
//!
//! Customer (header `Authorization: Bearer <login token>`):
//!   POST /auth/logout, GET /me
//!   POST /accounts                      {"owner": "Asha", "currency": "INR"}
//!   GET  /accounts                      my accounts
//!   GET  /accounts/:id                  (only my own accounts, others look "not found")
//!   POST /accounts/:id/withdraw         {"amount_minor": 250}
//!   GET  /accounts/:id/transactions?limit=50&before=<next_before>    newest first, paged
//!   POST /transfers                     {"from": id, "to": id, "amount_minor": 100, "idempotency_key": "..."}
//!   POST /upi/sessions                  {"account_id": id, "amount_minor": 49900}
//!   POST /card/orders                   {"account_id": id, "amount_minor": 49900}
//!   GET  /card/orders/:id               status of my card order
//!
//! Signed by the bank / payment provider:
//!   POST /upi/confirmations             header X-Signature (HMAC-SHA256 of the body)
//!   POST /card/webhook                  header X-Razorpay-Signature
//!
//! Admin only (header `Authorization: Bearer <ADMIN_TOKEN>`, every action is written to the audit log):
//!   POST /accounts/:id/deposit          {"amount_minor": 1000}
//!   PUT  /rates/:code                   {"per_usd": "83.12"}
//!   POST /admin/card-payments/:id/refund      {"amount_minor": 5000}  (omit for a full refund)
//!   GET  /admin/card-report                   totals per currency
//!   GET  /admin/review                        everything waiting for a person (payouts the bank never answered, too)
//!   POST /admin/review/:kind/:id/resolve      {"action": "...", "account_id": "...", "note": "..."}   (payout: confirm_settled or mark_failed)
//!   GET  /admin/receivables?open=true         money customers owe the bank
//!   POST /admin/receivables/:id/collect       take what the balance allows
//!   POST /admin/receivables/:id/write-off     {"note": "why"}
//!   POST /admin/disputes/:provider_id/contest {"summary": "...", "submit": true}
//!   POST /admin/settlements/import            [ {settlement line}, ... ]
//!   GET  /admin/settlements/discrepancies?unsettled_after_days=3
//!   POST /admin/chain/anchor                  record a head hash now
//!   GET  /chain?after=&limit=, GET /chain/verify
//!   GET  /admin/audit?limit=                  the audit log
//!   GET  /metrics                             Prometheus text

mod accounts;
mod admin;
mod auth;
mod caller;
mod cards;
mod chain;
mod health;
mod middleware;
mod upi;

pub(crate) use caller::{admin, audited, bearer};

use std::sync::Arc;

use axum::{
    extract::DefaultBodyLimit,
    middleware::{from_fn_with_state, map_response},
    Router,
};

use crate::auth::Auth;
use crate::bank::Bank;
use crate::cards::Cards;
use crate::metrics::Metrics;
use crate::payments::Payments;
use crate::ratelimit::RateLimiter;

/// Everything the handlers need. Cheap to clone.
#[derive(Clone)]
pub struct AppState {
    pub bank: Bank,
    pub auth: Arc<Auth>,
    /// None when UPI_VPA is not set.
    pub payments: Option<Payments>,
    /// None when the card provider keys are not set.
    pub cards: Option<Cards>,
    /// None when PLATFORM_MASTER_KEY is not set (the client API is off).
    pub platform: Option<crate::tenant::Platform>,
    /// Shared with the bank / payment provider. None disables UPI confirmations.
    pub confirmation_secret: Option<Arc<Vec<u8>>>,
    /// None disables the admin endpoints.
    pub admin_token: Option<Arc<String>>,
    pub metrics: Arc<Metrics>,
    /// Sends emails / SMS through the company you choose (NOTIFY_URL).
    pub notifier: Arc<crate::notify::Notifier>,
    pub limiter: Arc<RateLimiter>,
    /// Read the client address from X-Forwarded-For (only when behind our own proxy).
    pub trust_proxy: bool,
    /// Browser apps (for example Flutter web) allowed to call the API from another address.
    /// Exact origins only, such as `https://app.example.com`. Empty means no browser app may.
    pub cors_origins: Arc<Vec<String>>,
}

/// Requests bigger than this are refused. Settlement imports are the largest legitimate body.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Every endpoint, grouped by area (each area is its own file next to this one).
pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(health::routes())
        .merge(auth::routes())
        .merge(accounts::routes())
        .merge(upi::routes())
        .merge(cards::routes())
        .merge(admin::routes())
        .merge(chain::routes())
        .merge(crate::api_v1::routes())
        .merge(crate::ui::routes())
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(map_response(middleware::security_headers))
        .layer(from_fn_with_state(state.clone(), middleware::rate_limit))
        .layer(from_fn_with_state(state.clone(), middleware::observe))
        .layer(from_fn_with_state(state.clone(), middleware::cors))
        .with_state(state)
}
