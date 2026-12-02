//! The client-facing API (`/v1`) and the operator endpoints that create clients.
//!
//! A client company calls `/v1` from ITS servers with an API key:
//!     Authorization: Bearer bk_test_...   (sandbox: fake money, simulated bank)
//!     Authorization: Bearer bk_live_...   (real: needs real rail adapters)
//!
//! Client (key required):
//!   GET  /v1/me                              who this key is
//!   GET  /v1/webhook-secret                  the secret that signs our webhooks to you
//!   POST /v1/customers                       {"external_ref": "your-id-for-them", "name": "Asha Rao"}   (safe to repeat)
//!   GET  /v1/customers/:id,  GET /v1/customers?external_ref=...
//!   POST /v1/customers/:id/accounts          {"currency": "INR", "label": "Wallet"}
//!   GET  /v1/customers/:id/accounts
//!   GET  /v1/accounts/:id,   GET /v1/accounts/:id/transactions?limit=&before=
//!   POST /v1/transfers                       {"from", "to", "amount_minor"}        between YOUR accounts only
//!   POST /v1/payouts                         Idempotency-Key header required
//!                                            {"account_id", "amount_minor", "rail": "upi|imps|neft|rtgs", "destination": {...}}
//!   GET  /v1/payouts/:id,    GET /v1/payouts?limit=
//!   POST /v1/collections                     Idempotency-Key header required
//!                                            {"account_id", "amount_minor", "payer_vpa"}
//!   GET  /v1/collections/:id
//!   GET  /v1/events?limit=&before=<seq>      everything that happened, newest first, for catching up
//!   Test mode only:
//!   POST /v1/sandbox/accounts/:id/fund       {"amount_minor": 100000}
//!   POST /v1/sandbox/payouts/:id/settle|fail
//!   POST /v1/sandbox/collections/:id/succeed|fail
//!
//!   GET  /v1/customers?limit=&before=        list (when no external_ref is given)
//!   POST /v1/customers/:id/kyc               {"status": "unverified|pending|verified|rejected"}
//!   GET  /v1/accounts?limit=&before=         all your accounts
//!   POST /v1/accounts/:id/freeze             {"reason": "..."}   money can come in but not go out
//!   POST /v1/accounts/:id/unfreeze           (not if the operator froze it)
//!   PUT  /v1/accounts/:id/limits             {"per_txn_limit_minor": 5000000, "daily_limit_minor": 20000000}  (null clears)
//!   POST /v1/accounts/:id/close              zero balance and nothing in flight
//!   GET  /v1/collections?limit=
//!   GET  /v1/fees,  GET /v1/fees/quote?rail=upi&amount_minor=100000,  GET /v1/billing?from=&to=
//!
//! From a real bank (the adapter checks the bank's signature):
//!   POST /rails/:name/callback
//!
//! Operator (ADMIN_TOKEN, audited):
//!   POST /admin/tenants                      {"name", "webhook_url"}
//!   GET  /admin/tenants
//!   GET  /admin/tenants/:id                  one client's settings (limits, fee mode, webhook URL)
//!   POST /admin/tenants/:id/status           {"status": "active|suspended"}
//!   PUT  /admin/tenants/:id/webhook-url      {"url": "https://..." | null}
//!   POST /admin/tenants/:id/api-keys         {"name", "mode": "test|live"}   (the key is shown ONCE)
//!   GET  /admin/tenants/:id/api-keys
//!   DELETE /admin/tenants/:id/api-keys/:key_id
//!   POST /admin/tenants/:id/webhook-secret/rotate
//!   PUT  /admin/tenants/:id/limits           {"max_payout_minor", "daily_payout_limit_minor", "unverified_daily_limit_minor", "api_rate_limit_per_min"}
//!   GET|PUT /admin/tenants/:id/fees          {"mode": "none|deduct|invoice", "rules": {"upi": {"fixed_minor": 200, "bps": 25}, ...}}
//!   GET  /admin/billing?from=&to=            all clients' live fees, to invoice
//!   POST /admin/accounts/:id/freeze|unfreeze {"reason": "..."}   any account
//!   GET  /admin/rails                        banks per rail, their rules and health
//!   PUT  /admin/rails/routes                 {"rail", "adapter", "priority", "enabled", "min_minor", "max_minor", "cost_fixed_minor", "cost_bps"}
//!   GET  /admin/overview                     numbers for the operator dashboard

use axum::{
    body::Bytes,
    extract::{FromRequestParts, Path, Query, State},
    http::{request::Parts, HeaderMap, StatusCode},
    routing::{delete, get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::bank::{now_secs, HistoryPage};
use crate::errors::BankError;
use crate::models::{Account, Cents, TransferReceipt};
use crate::operators::Need;
use crate::rails::{RailKind, RouteRule};
use crate::routes::{admin, audited, bearer, AppState};
use crate::tenant::{
    ApiKeyInfo, BillingLine, Collection, Customer, EventRecord, FeeQuote, FeeSchedule, Mode, NewCollection, NewPayout,
    Overview, Payout, Platform, RailStatus, Tenant, TenantBilling, TenantContext, TenantLimits, TenantSettings,
};

/// One key may make this many requests a minute.
const KEY_REQUESTS_PER_MINUTE: u32 = 1_200;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/me", get(me))
        .route("/v1/webhook-secret", get(webhook_secret))
        .route("/v1/customers", post(create_customer).get(find_or_list_customers))
        .route("/v1/customers/{id}/kyc", post(set_kyc))
        .route("/v1/customers/{id}/limits", put(set_customer_limit))
        .route("/v1/accounts", get(list_all_accounts))
        .route("/v1/accounts/{id}/freeze", post(freeze_account))
        .route("/v1/accounts/{id}/unfreeze", post(unfreeze_account))
        .route("/v1/accounts/{id}/limits", put(set_limits))
        .route("/v1/accounts/{id}/close", post(close_account))
        .route("/v1/fees", get(my_fees))
        .route("/v1/fees/quote", get(quote_fee))
        .route("/v1/billing", get(billing))
        .route("/v1/customers/{id}", get(get_customer))
        .route("/v1/customers/{id}/accounts", post(create_account).get(list_accounts))
        .route("/v1/accounts/{id}", get(get_account))
        .route("/v1/accounts/{id}/transactions", get(transactions))
        .route("/v1/transfers", post(transfer))
        .route("/v1/payouts", post(create_payout).get(list_payouts))
        .route("/v1/payouts/{id}", get(get_payout))
        .route("/v1/collections", post(create_collection).get(list_collections))
        .route("/v1/collections/{id}", get(get_collection))
        .route("/v1/events", get(events))
        .route("/v1/sandbox/accounts/{id}/fund", post(sandbox_fund))
        .route("/v1/sandbox/payouts/{id}/{outcome}", post(sandbox_payout))
        .route("/v1/sandbox/collections/{id}/{outcome}", post(sandbox_collection))
        .route("/rails/{name}/callback", post(rail_callback))
        .route("/admin/tenants", post(create_tenant).get(list_tenants))
        .route("/admin/tenants/{id}", get(get_tenant))
        .route("/admin/tenants/{id}/status", post(set_status))
        .route("/admin/tenants/{id}/webhook-url", put(set_webhook_url))
        .route("/admin/tenants/{id}/api-keys", post(create_key).get(list_keys))
        .route("/admin/tenants/{id}/api-keys/{key_id}", delete(revoke_key))
        .route("/admin/tenants/{id}/webhook-secret/rotate", post(rotate_secret))
        .route("/admin/tenants/{id}/limits", put(set_tenant_limits))
        .route("/admin/tenants/{id}/fees", get(get_tenant_fees).put(set_tenant_fees))
        .route("/admin/billing", get(operator_billing))
        .route("/admin/accounts/{id}/freeze", post(operator_freeze))
        .route("/admin/accounts/{id}/unfreeze", post(operator_unfreeze))
        .route("/admin/rails", get(rails))
        .route("/admin/rails/routes", put(set_route))
        .route("/admin/overview", get(overview))
}

fn platform(state: &AppState) -> Result<&Platform, BankError> {
    state.platform.as_ref().ok_or(BankError::PlatformDisabled)
}

/// A client's API key, checked. Add `TenantAuth(ctx): TenantAuth` to a handler to require one.
pub struct TenantAuth(pub TenantContext);

impl FromRequestParts<AppState> for TenantAuth {
    type Rejection = BankError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, BankError> {
        let platform = platform(state)?;
        let now = now_secs();
        let ctx = platform.authenticate(bearer(&parts.headers), now as i64).await?;
        // Each key has its own allowance, so one busy client cannot crowd out the others.
        state
            .limiter
            .check(
                &ctx.key_id.to_string(),
                "tenant_key",
                ctx.rate_limit_per_min.unwrap_or(KEY_REQUESTS_PER_MINUTE),
                now,
            )
            .map_err(|_| BankError::RateLimited)?;
        Ok(TenantAuth(ctx))
    }
}

fn idempotency_key(headers: &HeaderMap) -> &str {
    headers.get("idempotency-key").and_then(|v| v.to_str().ok()).unwrap_or("")
}

// ---------- request bodies and query strings ----------

#[derive(Deserialize)]
struct NewCustomerBody {
    external_ref: String,
    name: String,
}

#[derive(Deserialize)]
struct NewAccountBody {
    currency: String,
    label: Option<String>,
}

#[derive(Deserialize)]
struct TransferBody {
    from: Uuid,
    to: Uuid,
    amount_minor: Cents,
    idempotency_key: Option<String>,
}

#[derive(Deserialize)]
struct AmountBody {
    amount_minor: Cents,
}

#[derive(Deserialize)]
struct PageQuery {
    limit: Option<i64>,
    before: Option<i64>,
}

#[derive(Deserialize)]
struct CustomersQuery {
    external_ref: Option<String>,
    limit: Option<i64>,
    before: Option<i64>,
}

#[derive(Deserialize)]
struct KycBody {
    status: String,
}

#[derive(Deserialize)]
struct ReasonBody {
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize)]
struct LimitsBody {
    per_txn_limit_minor: Option<Cents>,
    daily_limit_minor: Option<Cents>,
}

#[derive(Deserialize)]
struct QuoteQuery {
    rail: String,
    amount_minor: Cents,
}

#[derive(Deserialize)]
struct PeriodQuery {
    from: Option<i64>,
    to: Option<i64>,
}

#[derive(Deserialize)]
struct RouteBody {
    rail: RailKind,
    adapter: String,
    #[serde(default = "default_priority")]
    priority: i32,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    min_minor: Cents,
    max_minor: Option<Cents>,
    #[serde(default)]
    cost_fixed_minor: Cents,
    #[serde(default)]
    cost_bps: i32,
}

fn default_priority() -> i32 {
    100
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct NewTenantBody {
    name: String,
    webhook_url: Option<String>,
}

#[derive(Deserialize)]
struct StatusBody {
    status: String,
}

#[derive(Deserialize)]
struct WebhookUrlBody {
    url: Option<String>,
}

#[derive(Deserialize)]
struct NewKeyBody {
    name: String,
    mode: Mode,
}

// ---------- client endpoints ----------

async fn me(State(state): State<AppState>, TenantAuth(ctx): TenantAuth) -> Result<Json<serde_json::Value>, BankError> {
    let settings: TenantSettings = platform(&state)?.tenant_settings(ctx.tenant_id).await?;
    Ok(Json(
        json!({ "tenant_id": ctx.tenant_id, "key_id": ctx.key_id, "livemode": ctx.mode.livemode(), "settings": settings }),
    ))
}

async fn webhook_secret(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
) -> Result<Json<serde_json::Value>, BankError> {
    Ok(Json(json!({ "secret": platform(&state)?.webhook_secret(ctx.tenant_id).await? })))
}

async fn create_customer(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Json(body): Json<NewCustomerBody>,
) -> Result<(StatusCode, Json<Customer>), BankError> {
    let customer = platform(&state)?.create_customer(&ctx, &body.external_ref, &body.name).await?;
    Ok((StatusCode::CREATED, Json(customer)))
}

/// With `external_ref`: that one customer. Without: your customers, newest first.
async fn find_or_list_customers(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Query(q): Query<CustomersQuery>,
) -> Result<Json<serde_json::Value>, BankError> {
    let platform = platform(&state)?;
    match q.external_ref {
        Some(reference) => {
            let customer = platform.find_customer(&ctx, &reference).await?.ok_or(BankError::ItemNotFound)?;
            Ok(Json(json!(customer)))
        }
        None => Ok(Json(json!(platform.list_customers(&ctx, q.limit.unwrap_or(50), q.before).await?))),
    }
}

async fn get_customer(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Customer>, BankError> {
    Ok(Json(platform(&state)?.get_customer(&ctx, id).await?))
}

async fn create_account(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
    Json(body): Json<NewAccountBody>,
) -> Result<(StatusCode, Json<Account>), BankError> {
    let account = platform(&state)?.create_account(&ctx, id, &body.currency, body.label.as_deref()).await?;
    Ok((StatusCode::CREATED, Json(account)))
}

async fn list_accounts(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<Account>>, BankError> {
    Ok(Json(platform(&state)?.list_customer_accounts(&ctx, id).await?))
}

async fn get_account(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Account>, BankError> {
    Ok(Json(platform(&state)?.account_in_scope(&ctx, id).await?))
}

async fn transactions(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
    Query(q): Query<PageQuery>,
) -> Result<Json<HistoryPage>, BankError> {
    Ok(Json(platform(&state)?.history(&ctx, id, q.limit.unwrap_or(50), q.before).await?))
}

async fn transfer(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    headers: HeaderMap,
    Json(body): Json<TransferBody>,
) -> Result<Json<TransferReceipt>, BankError> {
    let header_key = Some(idempotency_key(&headers)).filter(|k| !k.is_empty()).map(str::to_string);
    let key = body.idempotency_key.or(header_key);
    Ok(Json(platform(&state)?.transfer(&ctx, body.from, body.to, body.amount_minor, key).await?))
}

async fn create_payout(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    headers: HeaderMap,
    Json(body): Json<NewPayout>,
) -> Result<(StatusCode, Json<Payout>), BankError> {
    let payout = platform(&state)?.create_payout(&ctx, idempotency_key(&headers), body).await?;
    state.metrics.event(&format!("payout_{}", payout.status));
    Ok((StatusCode::CREATED, Json(payout)))
}

async fn get_payout(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Payout>, BankError> {
    Ok(Json(platform(&state)?.get_payout(&ctx, id).await?))
}

async fn list_payouts(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Query(q): Query<PageQuery>,
) -> Result<Json<Vec<Payout>>, BankError> {
    Ok(Json(platform(&state)?.list_payouts(&ctx, q.limit.unwrap_or(50)).await?))
}

async fn create_collection(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    headers: HeaderMap,
    Json(body): Json<NewCollection>,
) -> Result<(StatusCode, Json<Collection>), BankError> {
    let collection = platform(&state)?.create_collection(&ctx, idempotency_key(&headers), body).await?;
    Ok((StatusCode::CREATED, Json(collection)))
}

async fn get_collection(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Collection>, BankError> {
    Ok(Json(platform(&state)?.get_collection(&ctx, id).await?))
}

async fn events(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Query(q): Query<PageQuery>,
) -> Result<Json<Vec<EventRecord>>, BankError> {
    Ok(Json(platform(&state)?.events(&ctx, q.limit.unwrap_or(50), q.before).await?))
}

// ---------- account controls, fees, lists ----------

async fn set_kyc(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
    Json(body): Json<KycBody>,
) -> Result<Json<Customer>, BankError> {
    Ok(Json(platform(&state)?.set_kyc_status(&ctx, id, &body.status).await?))
}

#[derive(Deserialize)]
struct CustomerLimitBody {
    /// A positive amount in minor units, or null to remove the cap.
    daily_limit_minor: Option<Cents>,
}

async fn set_customer_limit(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
    Json(body): Json<CustomerLimitBody>,
) -> Result<Json<Customer>, BankError> {
    Ok(Json(platform(&state)?.set_customer_limit(&ctx, id, body.daily_limit_minor).await?))
}

async fn list_all_accounts(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Query(q): Query<PageQuery>,
) -> Result<Json<Vec<Account>>, BankError> {
    Ok(Json(platform(&state)?.list_accounts(&ctx, q.limit.unwrap_or(50), q.before).await?))
}

async fn freeze_account(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
    Json(body): Json<ReasonBody>,
) -> Result<Json<Account>, BankError> {
    Ok(Json(platform(&state)?.freeze_account(&ctx, id, &body.reason).await?))
}

async fn unfreeze_account(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Account>, BankError> {
    Ok(Json(platform(&state)?.unfreeze_account(&ctx, id).await?))
}

async fn set_limits(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
    Json(body): Json<LimitsBody>,
) -> Result<Json<Account>, BankError> {
    Ok(Json(platform(&state)?.set_limits(&ctx, id, body.per_txn_limit_minor, body.daily_limit_minor).await?))
}

async fn close_account(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Account>, BankError> {
    Ok(Json(platform(&state)?.close_account(&ctx, id).await?))
}

async fn list_collections(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Query(q): Query<PageQuery>,
) -> Result<Json<Vec<Collection>>, BankError> {
    Ok(Json(platform(&state)?.list_collections(&ctx, q.limit.unwrap_or(50)).await?))
}

async fn my_fees(State(state): State<AppState>, TenantAuth(ctx): TenantAuth) -> Result<Json<FeeSchedule>, BankError> {
    Ok(Json(platform(&state)?.fee_schedule(ctx.tenant_id).await?))
}

async fn quote_fee(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Query(q): Query<QuoteQuery>,
) -> Result<Json<FeeQuote>, BankError> {
    Ok(Json(platform(&state)?.quote_fee(&ctx, &q.rail, q.amount_minor).await?))
}

/// The last 30 days unless `from` and `to` (unix seconds) are given.
fn period(q: &PeriodQuery) -> (i64, i64) {
    let now = now_secs() as i64;
    (q.from.unwrap_or(now - 30 * 86_400), q.to.unwrap_or(now + 1))
}

async fn billing(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Query(q): Query<PeriodQuery>,
) -> Result<Json<Vec<BillingLine>>, BankError> {
    let (from, to) = period(&q);
    Ok(Json(platform(&state)?.billing(&ctx, from, to).await?))
}

// ---------- sandbox ----------

async fn sandbox_fund(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path(id): Path<Uuid>,
    Json(body): Json<AmountBody>,
) -> Result<StatusCode, BankError> {
    platform(&state)?.sandbox_fund(&ctx, id, body.amount_minor).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn sandbox_payout(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path((id, outcome)): Path<(Uuid, String)>,
) -> Result<Json<Payout>, BankError> {
    let success = match outcome.as_str() {
        "settle" => true,
        "fail" => false,
        _ => return Err(BankError::InvalidAction),
    };
    Ok(Json(platform(&state)?.sandbox_settle_payout(&ctx, id, success).await?))
}

async fn sandbox_collection(
    State(state): State<AppState>,
    TenantAuth(ctx): TenantAuth,
    Path((id, outcome)): Path<(Uuid, String)>,
) -> Result<Json<Collection>, BankError> {
    let success = match outcome.as_str() {
        "succeed" => true,
        "fail" => false,
        _ => return Err(BankError::InvalidAction),
    };
    Ok(Json(platform(&state)?.sandbox_resolve_collection(&ctx, id, success).await?))
}

/// A bank calls this. The adapter for that bank proves the message is genuine or it is refused.
async fn rail_callback(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, BankError> {
    platform(&state)?.handle_rail_callback(&name, &headers, &body).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------- operator endpoints ----------

async fn create_tenant(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<NewTenantBody>,
) -> Result<(StatusCode, Json<Tenant>), BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "create_tenant", &body.name, json!({ "webhook_url": body.webhook_url })).await?;
    let tenant = platform(&state)?.create_tenant(&body.name, body.webhook_url.as_deref()).await?;
    Ok((StatusCode::CREATED, Json(tenant)))
}

async fn list_tenants(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Vec<Tenant>>, BankError> {
    admin(&state, &headers, Need::Read).await?;
    Ok(Json(platform(&state)?.list_tenants().await?))
}

async fn set_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<StatusBody>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "set_tenant_status", &id.to_string(), json!({ "status": body.status })).await?;
    platform(&state)?.set_tenant_status(id, &body.status).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_webhook_url(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<WebhookUrlBody>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "set_webhook_url", &id.to_string(), json!({ "url": body.url })).await?;
    platform(&state)?.set_webhook_url(id, body.url.as_deref()).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn create_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<NewKeyBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "create_api_key", &id.to_string(), json!({ "name": body.name, "mode": body.mode })).await?;
    let (info, key) = platform(&state)?.create_api_key(id, &body.name, body.mode).await?;
    // The key appears in this one response and nowhere else, not even in the audit log.
    Ok((StatusCode::CREATED, Json(json!({ "key": key, "info": info }))))
}

async fn list_keys(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<ApiKeyInfo>>, BankError> {
    admin(&state, &headers, Need::Read).await?;
    Ok(Json(platform(&state)?.list_api_keys(id).await?))
}

async fn revoke_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, key_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "revoke_api_key", &key_id.to_string(), json!({ "tenant": id })).await?;
    platform(&state)?.revoke_api_key(id, key_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rotate_secret(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "rotate_webhook_secret", &id.to_string(), json!({})).await?;
    Ok(Json(json!({ "secret": platform(&state)?.rotate_webhook_secret(id).await? })))
}

async fn set_tenant_limits(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<TenantLimits>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "set_tenant_limits", &id.to_string(), json!({ "limits": format!("{body:?}") })).await?;
    platform(&state)?.set_tenant_limits(id, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_tenant_fees(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<FeeSchedule>, BankError> {
    admin(&state, &headers, Need::Read).await?;
    Ok(Json(platform(&state)?.fee_schedule(id).await?))
}

async fn set_tenant_fees(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<FeeSchedule>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(&state, &actor, "set_tenant_fees", &id.to_string(), json!({ "mode": body.mode, "rules": body.rules }))
        .await?;
    platform(&state)?.set_fee_schedule(id, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn operator_billing(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PeriodQuery>,
) -> Result<Json<Vec<TenantBilling>>, BankError> {
    admin(&state, &headers, Need::Read).await?;
    let (from, to) = period(&q);
    Ok(Json(platform(&state)?.operator_billing(from, to).await?))
}

async fn operator_freeze(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ReasonBody>,
) -> Result<Json<Account>, BankError> {
    let actor = admin(&state, &headers, Need::Support).await?;
    audited(&state, &actor, "freeze_account", &id.to_string(), json!({ "reason": body.reason })).await?;
    Ok(Json(platform(&state)?.operator_set_frozen(id, true, Some(&body.reason)).await?))
}

async fn operator_unfreeze(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Account>, BankError> {
    let actor = admin(&state, &headers, Need::Support).await?;
    audited(&state, &actor, "unfreeze_account", &id.to_string(), json!({})).await?;
    Ok(Json(platform(&state)?.operator_set_frozen(id, false, None).await?))
}

async fn rails(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Vec<RailStatus>>, BankError> {
    admin(&state, &headers, Need::Read).await?;
    Ok(Json(platform(&state)?.rail_status().await?))
}

async fn set_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RouteBody>,
) -> Result<StatusCode, BankError> {
    let actor = admin(&state, &headers, Need::Admin).await?;
    audited(
        &state,
        &actor,
        "set_route",
        &format!("{}/{}", body.rail.as_str(), body.adapter),
        json!({ "priority": body.priority, "enabled": body.enabled }),
    )
    .await?;
    let rule = RouteRule {
        priority: body.priority,
        enabled: body.enabled,
        min_minor: body.min_minor,
        max_minor: body.max_minor,
        cost_fixed_minor: body.cost_fixed_minor,
        cost_bps: body.cost_bps,
    };
    platform(&state)?.set_route_rule(body.rail, &body.adapter, rule).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn overview(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Overview>, BankError> {
    admin(&state, &headers, Need::Read).await?;
    Ok(Json(platform(&state)?.overview().await?))
}

async fn get_tenant(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<TenantSettings>, BankError> {
    admin(&state, &headers, Need::Read).await?;
    Ok(Json(platform(&state)?.tenant_settings(id).await?))
}
