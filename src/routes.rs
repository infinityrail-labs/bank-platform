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

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::{
    async_trait,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, MatchedPath, Path, Query, Request, State},
    http::{header, request::Parts, HeaderMap, HeaderValue, StatusCode},
    middleware::{from_fn_with_state, map_response, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::audit::{self, AuditEntry};
use crate::auth::{Auth, LoginOutcome, LoginResult, User};
use crate::bank::{now_secs, Bank, HistoryPage};
use crate::cards::{CardOrder, CardReport, Cards, Discrepancy, ImportResult, Refund, SettlementLine, WebhookOutcome};
use crate::chain::{Anchor, Block, ChainStatus};
use crate::errors::BankError;
use crate::metrics::Metrics;
use crate::models::{Account, Cents, Transaction, TransferReceipt};
use crate::payments::{PaymentSession, Payments};
use crate::ratelimit::{bucket_for, RateLimiter};
use crate::receivables::Receivable;
use crate::review::{Resolution, ReviewItem};
use crate::security::{SecurityStatus, TwoFactorSetup};
use crate::upi;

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
    pub limiter: Arc<RateLimiter>,
    /// Read the client address from X-Forwarded-For (only when behind our own proxy).
    pub trust_proxy: bool,
    /// Browser apps (for example Flutter web) allowed to call the API from another address.
    /// Exact origins only, such as `https://app.example.com`. Empty means no browser app may.
    pub cors_origins: Arc<Vec<String>>,
}

/// Requests bigger than this are refused. Settlement imports are the largest legitimate body.
const MAX_BODY_BYTES: usize = 1024 * 1024;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/ready", get(ready))
        .route("/metrics", get(metrics_text))
        .route("/auth/register", post(register))
        .route("/auth/login", post(login))
        .route("/auth/logout", post(logout))
        .route("/auth/logout-all", post(logout_all))
        .route("/auth/login/2fa", post(login_two_factor))
        .route("/auth/security", get(security_status))
        .route("/auth/2fa/setup", post(two_factor_setup))
        .route("/auth/2fa/enable", post(two_factor_enable))
        .route("/auth/2fa/disable", post(two_factor_disable))
        .route("/auth/mpin", put(set_mpin))
        .route("/auth/mpin/verify", post(verify_mpin))
        .route("/me", get(me))
        .route("/accounts", post(open_account).get(list_accounts))
        .route("/accounts/:id", get(get_account))
        .route("/accounts/:id/deposit", post(deposit))
        .route("/accounts/:id/withdraw", post(withdraw))
        .route("/accounts/:id/transactions", get(history))
        .route("/rates", get(list_rates))
        .route("/rates/:code", put(set_rate))
        .route("/transfers", post(transfer))
        .route("/upi/sessions", post(create_session))
        .route("/upi/sessions/:id", get(get_session))
        .route("/upi/sessions/:id/qr", get(session_qr))
        .route("/upi/confirmations", post(confirm_payment))
        .route("/card/orders", post(create_card_order))
        .route("/card/orders/:id", get(get_card_order))
        .route("/card/webhook", post(card_webhook))
        .route("/admin/card-payments/:id/refund", post(refund_card_payment))
        .route("/admin/card-report", get(card_report))
        .route("/admin/review", get(review_items))
        .route("/admin/review/:kind/:id/resolve", post(resolve_review))
        .route("/admin/receivables", get(list_receivables))
        .route("/admin/receivables/:id/collect", post(collect_receivable))
        .route("/admin/receivables/:id/write-off", post(write_off_receivable))
        .route("/admin/disputes/:provider_id/contest", post(contest_dispute))
        .route("/admin/settlements/import", post(import_settlement))
        .route("/admin/settlements/discrepancies", get(settlement_discrepancies))
        .route("/admin/chain/anchor", post(record_anchor))
        .route("/admin/audit", get(audit_log))
        .route("/chain", get(chain_blocks))
        .route("/chain/verify", get(chain_verify))
        .route("/chain/anchors", get(list_anchors))
        .merge(crate::api_v1::routes())
        .merge(crate::ui::routes())
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(map_response(security_headers))
        .layer(from_fn_with_state(state.clone(), rate_limit))
        .layer(from_fn_with_state(state.clone(), observe))
        .layer(from_fn_with_state(state.clone(), cors))
        .with_state(state)
}

// ---------- middleware ----------

/// Money data must never be cached or guessed as another content type.
async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

/// Gives every request an id, times it, counts it, and writes one log line.
/// Nothing from headers or bodies is logged, so no password, token or card detail can leak.
async fn observe(State(state): State<AppState>, request: Request, next: Next) -> Response {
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
async fn cors(State(state): State<AppState>, request: Request, next: Next) -> Response {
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
async fn rate_limit(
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

// ---------- who is calling ----------

/// Pull the bearer token out of the Authorization header.
pub(crate) fn bearer(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
}

/// A logged-in customer. Add `user: AuthUser` to a handler to require login.
pub struct AuthUser {
    pub id: Uuid,
    token: String,
}

#[async_trait]
impl FromRequestParts<AppState> for AuthUser {
    type Rejection = BankError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, BankError> {
        let token = bearer(&parts.headers).to_string();
        let id = state.auth.authenticate(&token, now_secs()).await?;
        Ok(AuthUser { id, token })
    }
}

/// Only requests carrying the admin token get through. Returns who is acting, for the audit log.
pub(crate) fn admin(state: &AppState, headers: &HeaderMap) -> Result<String, BankError> {
    let expected = state.admin_token.as_ref().ok_or(BankError::AdminDisabled)?;
    let given = bearer(headers);
    if upi::constant_time_eq(given.as_bytes(), expected.as_bytes()) {
        Ok(audit::actor_for(given))
    } else {
        Err(BankError::Unauthorized)
    }
}

/// Write the audit entry BEFORE the action, so nothing an admin does can go unrecorded.
pub(crate) async fn audited(
    state: &AppState,
    actor: &str,
    action: &str,
    target: &str,
    detail: serde_json::Value,
) -> Result<(), BankError> {
    audit::record(state.bank.pool(), actor, action, target, detail).await
}

fn payments(state: &AppState) -> Result<&Payments, BankError> {
    state.payments.as_ref().ok_or(BankError::UpiNotConfigured)
}

fn cards(state: &AppState) -> Result<&Cards, BankError> {
    state.cards.as_ref().ok_or(BankError::CardsNotConfigured)
}

// ---------- request bodies ----------

#[derive(Deserialize)]
struct CredentialsBody {
    email: String,
    password: String,
}

#[derive(Deserialize)]
struct OpenAccountBody {
    owner: String,
    /// ISO 4217 code such as "INR", "USD", "EUR", "JPY".
    currency: String,
}

#[derive(Deserialize)]
struct AmountBody {
    amount_minor: Cents,
}

#[derive(Deserialize)]
struct RateBody {
    /// Units of this currency per 1 USD, as text so no precision is lost: "83.12".
    per_usd: String,
}

#[derive(Deserialize)]
struct TransferBody {
    from: Uuid,
    to: Uuid,
    amount_minor: Cents,
    idempotency_key: Option<String>,
    /// Needed when the customer has set an MPIN.
    mpin: Option<String>,
}

#[derive(Deserialize)]
struct WithdrawBody {
    amount_minor: Cents,
    /// Needed when the customer has set an MPIN.
    mpin: Option<String>,
}

#[derive(Deserialize)]
struct NewSessionBody {
    account_id: Uuid,
    amount_minor: Cents,
}

#[derive(Deserialize)]
struct ConfirmBody {
    session_id: Uuid,
    utr: String,
    amount_minor: Cents,
}

#[derive(Deserialize)]
struct RefundBody {
    /// Leave out to refund everything still refundable.
    amount_minor: Option<Cents>,
}

#[derive(Deserialize)]
struct NoteBody {
    note: String,
}

#[derive(Deserialize)]
struct ContestBody {
    summary: String,
    #[serde(default)]
    submit: bool,
}

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<i64>,
    before: Option<i64>,
}

#[derive(Deserialize)]
struct ChainQuery {
    after: Option<i64>,
    limit: Option<i64>,
}

#[derive(Deserialize)]
struct LimitQuery {
    limit: Option<i64>,
}

#[derive(Deserialize)]
struct OpenQuery {
    open: Option<bool>,
}

#[derive(Deserialize)]
struct DiscrepancyQuery {
    unsettled_after_days: Option<i64>,
}

// ---------- health and monitoring ----------

/// Ready means: the database answers AND the chain was last found intact.
async fn ready(State(state): State<AppState>) -> Result<&'static str, BankError> {
    state.bank.ping().await?;
    if !state.metrics.chain_ok() {
        return Err(BankError::Internal);
    }
    Ok("ready")
}

async fn metrics_text(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, BankError> {
    admin(&state, &headers)?;
    let mut review_open = 0.0;
    if let Some(c) = &state.cards {
        review_open += c.review_items().await?.len() as f64;
    }
    if let Some(p) = &state.payments {
        review_open += p.unmatched_items().await?.len() as f64;
    }
    if let Some(p) = &state.platform {
        review_open += p.review_payouts().await?.len() as f64;
    }
    let owed: f64 =
        state.bank.receivables(true).await?.iter().map(|r| (r.amount_minor - r.collected_minor) as f64).sum();
    let mut gauges = vec![("bank_review_items_open", review_open), ("bank_receivables_open_minor", owed)];
    if let Some(platform) = &state.platform {
        let o = platform.overview().await?;
        gauges.extend([
            ("bank_payouts_review", o.payouts_in_review as f64),
            ("bank_collections_pending", o.collections_pending as f64),
            ("bank_webhooks_pending", o.webhooks_pending as f64),
            ("bank_webhooks_failed", o.webhooks_failed as f64),
            ("bank_accounts_frozen", o.accounts_frozen as f64),
            ("bank_tenants_suspended", o.tenants_suspended as f64),
        ]);
    }
    let text = state.metrics.render(&gauges);
    Ok(([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text).into_response())
}

// ---------- login ----------

async fn register(
    State(state): State<AppState>,
    Json(body): Json<CredentialsBody>,
) -> Result<(StatusCode, Json<User>), BankError> {
    let user = state.auth.register(&body.email, &body.password, now_secs()).await?;
    Ok((StatusCode::CREATED, Json(user)))
}

async fn login(
    State(state): State<AppState>,
    Json(body): Json<CredentialsBody>,
) -> Result<Json<LoginOutcome>, BankError> {
    Ok(Json(state.auth.login_step(&body.email, &body.password, now_secs()).await?))
}

#[derive(Deserialize)]
struct TwoFactorLoginBody {
    mfa_token: String,
    code: String,
}

async fn login_two_factor(
    State(state): State<AppState>,
    Json(body): Json<TwoFactorLoginBody>,
) -> Result<Json<LoginResult>, BankError> {
    Ok(Json(state.auth.login_two_factor(&body.mfa_token, &body.code, now_secs()).await?))
}

async fn logout_all(State(state): State<AppState>, user: AuthUser) -> Result<StatusCode, BankError> {
    state.auth.logout_all(user.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn security_status(State(state): State<AppState>, user: AuthUser) -> Result<Json<SecurityStatus>, BankError> {
    Ok(Json(state.auth.security_status(user.id).await?))
}

async fn two_factor_setup(State(state): State<AppState>, user: AuthUser) -> Result<Json<TwoFactorSetup>, BankError> {
    Ok(Json(state.auth.two_factor_setup(user.id).await?))
}

#[derive(Deserialize)]
struct CodeBody {
    code: String,
}

async fn two_factor_enable(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<CodeBody>,
) -> Result<Json<serde_json::Value>, BankError> {
    let codes = state.auth.two_factor_enable(user.id, &body.code, now_secs()).await?;
    Ok(Json(json!({ "recovery_codes": codes })))
}

#[derive(Deserialize)]
struct DisableBody {
    password: String,
    code: String,
}

async fn two_factor_disable(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<DisableBody>,
) -> Result<StatusCode, BankError> {
    state.auth.two_factor_disable(user.id, &body.password, &body.code, now_secs()).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct SetMpinBody {
    password: String,
    mpin: String,
}

async fn set_mpin(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<SetMpinBody>,
) -> Result<StatusCode, BankError> {
    state.auth.set_mpin(user.id, &body.password, &body.mpin).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct MpinBody {
    mpin: String,
}

/// Checks the MPIN (to unlock the app). Wrong tries count towards the lockout.
async fn verify_mpin(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<MpinBody>,
) -> Result<StatusCode, BankError> {
    state.auth.verify_mpin(user.id, &body.mpin, now_secs()).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn logout(State(state): State<AppState>, user: AuthUser) -> Result<StatusCode, BankError> {
    state.auth.logout(&user.token).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn me(State(state): State<AppState>, user: AuthUser) -> Result<Json<User>, BankError> {
    Ok(Json(state.auth.user(user.id).await?))
}

// ---------- accounts and money ----------

async fn open_account(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<OpenAccountBody>,
) -> Result<(StatusCode, Json<Account>), BankError> {
    let account = state.bank.open_account(user.id, &body.owner, &body.currency).await?;
    Ok((StatusCode::CREATED, Json(account)))
}

async fn list_accounts(State(state): State<AppState>, user: AuthUser) -> Result<Json<Vec<Account>>, BankError> {
    Ok(Json(state.bank.list_accounts(user.id).await?))
}

async fn get_account(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Account>, BankError> {
    Ok(Json(state.bank.get_account_for(user.id, id).await?))
}

/// Admin only: customers cannot create money for themselves.
async fn deposit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<AmountBody>,
) -> Result<Json<Transaction>, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "deposit", &id.to_string(), json!({ "amount_minor": body.amount_minor })).await?;
    Ok(Json(state.bank.deposit(id, body.amount_minor).await?))
}

async fn withdraw(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<WithdrawBody>,
) -> Result<Json<Transaction>, BankError> {
    state.auth.require_mpin(user.id, body.mpin.as_deref(), now_secs()).await?;
    Ok(Json(state.bank.withdraw(user.id, id, body.amount_minor).await?))
}

async fn history(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
    Query(q): Query<HistoryQuery>,
) -> Result<Json<HistoryPage>, BankError> {
    Ok(Json(state.bank.history_page(user.id, id, q.limit.unwrap_or(50), q.before).await?))
}

async fn transfer(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<TransferBody>,
) -> Result<Json<TransferReceipt>, BankError> {
    state.auth.require_mpin(user.id, body.mpin.as_deref(), now_secs()).await?;
    let receipt = state.bank.transfer(user.id, body.from, body.to, body.amount_minor, body.idempotency_key).await?;
    Ok(Json(receipt))
}

async fn list_rates(State(state): State<AppState>) -> Result<Json<BTreeMap<String, String>>, BankError> {
    Ok(Json(state.bank.rates().await?))
}

async fn set_rate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(code): Path<String>,
    Json(body): Json<RateBody>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "set_rate", &code, json!({ "per_usd": body.per_usd })).await?;
    state.bank.set_rate(&code, &body.per_usd).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------- UPI ----------

async fn create_session(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<NewSessionBody>,
) -> Result<(StatusCode, Json<PaymentSession>), BankError> {
    let session = payments(&state)?.create(user.id, body.account_id, body.amount_minor, now_secs()).await?;
    Ok((StatusCode::CREATED, Json(session)))
}

async fn get_session(State(state): State<AppState>, Path(id): Path<Uuid>) -> Result<Json<PaymentSession>, BankError> {
    Ok(Json(payments(&state)?.get(id, now_secs()).await?))
}

async fn session_qr(State(state): State<AppState>, Path(id): Path<Uuid>) -> Result<Response, BankError> {
    let session = payments(&state)?.get(id, now_secs()).await?;
    let svg = upi::qr_svg(&session.upi_uri)?;
    Ok(([(header::CONTENT_TYPE, "image/svg+xml")], svg).into_response())
}

/// The bank / payment provider calls this. We read the RAW body so the signature covers
/// exactly the bytes that were sent. A signed confirmation we cannot match to a session is
/// SAVED for an administrator (answer 202), never dropped: the money really arrived.
async fn confirm_payment(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), BankError> {
    let secret = state.confirmation_secret.as_ref().ok_or(BankError::ConfirmationsDisabled)?;
    let signature = headers.get("x-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !upi::verify_signature(secret, &body, signature) {
        return Err(BankError::BadSignature);
    }
    let c: ConfirmBody = serde_json::from_slice(&body).map_err(|_| BankError::InvalidRequest)?;
    let payments = payments(&state)?;
    match payments.confirm(c.session_id, &c.utr, c.amount_minor, now_secs()).await {
        Ok(session) => {
            state.metrics.event("upi_confirmation_credited");
            Ok((StatusCode::OK, Json(json!(session))))
        }
        Err(
            reason @ (BankError::SessionNotFound
            | BankError::AmountMismatch
            | BankError::DuplicateUtr
            | BankError::SessionNotPending),
        ) => {
            payments.record_unmatched(c.session_id, &c.utr, c.amount_minor, &reason.to_string()).await?;
            state.metrics.event("upi_confirmation_unmatched");
            tracing::warn!(utr = %c.utr, reason = %reason, "UPI confirmation saved for review");
            Ok((StatusCode::ACCEPTED, Json(json!({ "status": "recorded_for_review", "reason": reason.to_string() }))))
        }
        Err(other) => Err(other),
    }
}

// ---------- cards ----------

async fn create_card_order(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<NewSessionBody>,
) -> Result<(StatusCode, Json<CardOrder>), BankError> {
    let order = cards(&state)?.create_order(user.id, body.account_id, body.amount_minor).await?;
    Ok((StatusCode::CREATED, Json(order)))
}

async fn get_card_order(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<CardOrder>, BankError> {
    Ok(Json(cards(&state)?.get_order(user.id, id).await?))
}

/// The card provider calls this. Raw body, so the signature covers the exact bytes sent.
async fn card_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<WebhookOutcome>, BankError> {
    let signature = headers.get("x-razorpay-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    let outcome = cards(&state)?.handle_webhook(&body, signature).await?;
    state.metrics.event(&format!("card_webhook_{outcome:?}").to_lowercase());
    Ok(Json(outcome))
}

// ---------- admin: money going back, owed money, review ----------

async fn refund_card_payment(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<RefundBody>,
) -> Result<(StatusCode, Json<Refund>), BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "refund", &id.to_string(), json!({ "amount_minor": body.amount_minor })).await?;
    let refund = cards(&state)?.refund(id, body.amount_minor).await?;
    Ok((StatusCode::CREATED, Json(refund)))
}

async fn card_report(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<CardReport>, BankError> {
    admin(&state, &headers)?;
    Ok(Json(cards(&state)?.report().await?))
}

/// Card items and unmatched UPI confirmations in one list.
async fn review_items(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Vec<ReviewItem>>, BankError> {
    admin(&state, &headers)?;
    let mut items = Vec::new();
    if let Some(c) = &state.cards {
        items.extend(c.review_items().await?);
    }
    if let Some(p) = &state.payments {
        items.extend(p.unmatched_items().await?);
    }
    if let Some(p) = &state.platform {
        items.extend(p.review_payouts().await?);
    }
    Ok(Json(items))
}

async fn resolve_review(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, Uuid)>,
    Json(body): Json<Resolution>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers)?;
    audited(
        &state,
        &actor,
        "resolve_review",
        &format!("{kind}/{id}"),
        json!({ "action": body.action, "account_id": body.account_id, "note": body.note }),
    )
    .await?;
    match kind.as_str() {
        "upi_confirmation" => payments(&state)?.resolve_unmatched(id, &body.action, body.account_id).await?,
        "payout" => {
            state.platform.as_ref().ok_or(BankError::PlatformDisabled)?.resolve_payout_review(id, &body.action).await?
        }
        _ => cards(&state)?.resolve_review(&kind, id, &body.action).await?,
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn list_receivables(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<OpenQuery>,
) -> Result<Json<Vec<Receivable>>, BankError> {
    admin(&state, &headers)?;
    Ok(Json(state.bank.receivables(q.open.unwrap_or(true)).await?))
}

async fn collect_receivable(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Receivable>, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "collect_receivable", &id.to_string(), json!({})).await?;
    Ok(Json(state.bank.collect_receivable(id).await?))
}

async fn write_off_receivable(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<NoteBody>,
) -> Result<Json<Receivable>, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "write_off_receivable", &id.to_string(), json!({ "note": body.note })).await?;
    Ok(Json(state.bank.write_off_receivable(id, &body.note).await?))
}

async fn contest_dispute(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(provider_id): Path<String>,
    Json(body): Json<ContestBody>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "contest_dispute", &provider_id, json!({ "submit": body.submit, "summary": body.summary }))
        .await?;
    cards(&state)?.contest_dispute(&provider_id, &body.summary, body.submit).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn import_settlement(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(lines): Json<Vec<SettlementLine>>,
) -> Result<Json<ImportResult>, BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "import_settlement", "settlement", json!({ "lines": lines.len() })).await?;
    Ok(Json(cards(&state)?.import_settlement(&lines).await?))
}

async fn settlement_discrepancies(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DiscrepancyQuery>,
) -> Result<Json<Vec<Discrepancy>>, BankError> {
    admin(&state, &headers)?;
    let days = q.unsettled_after_days.unwrap_or(3).clamp(0, 365);
    Ok(Json(cards(&state)?.discrepancies(days * 86_400).await?))
}

async fn audit_log(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LimitQuery>,
) -> Result<Json<Vec<AuditEntry>>, BankError> {
    admin(&state, &headers)?;
    Ok(Json(audit::recent(state.bank.pool(), q.limit.unwrap_or(100)).await?))
}

// ---------- hash chain ----------

async fn chain_blocks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ChainQuery>,
) -> Result<Json<Vec<Block>>, BankError> {
    admin(&state, &headers)?;
    Ok(Json(state.bank.blocks_page(q.after.unwrap_or(-1), q.limit.unwrap_or(1_000)).await?))
}

async fn chain_verify(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<ChainStatus>, BankError> {
    admin(&state, &headers)?;
    let status = state.bank.verify_chain().await?;
    state.metrics.set_chain_ok(status.valid);
    Ok(Json(status))
}

async fn record_anchor(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<Anchor>), BankError> {
    let actor = admin(&state, &headers)?;
    audited(&state, &actor, "record_anchor", "chain", json!({})).await?;
    Ok((StatusCode::CREATED, Json(state.bank.record_anchor().await?)))
}

/// Public on purpose: auditors and partners keep copies of these hashes outside the bank.
async fn list_anchors(
    State(state): State<AppState>,
    Query(q): Query<LimitQuery>,
) -> Result<Json<Vec<Anchor>>, BankError> {
    Ok(Json(state.bank.anchors(q.limit.unwrap_or(100)).await?))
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
