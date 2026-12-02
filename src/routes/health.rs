//! Liveness, readiness and the Prometheus metrics page.

use axum::{
    extract::State,
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};

use super::caller::admin;
use super::AppState;
use crate::errors::BankError;
use crate::operators::Need;

/// The endpoints of this area.
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/ready", get(ready))
        .route("/metrics", get(metrics_text))
}

/// Ready means: the database answers AND the chain was last found intact.
async fn ready(State(state): State<AppState>) -> Result<&'static str, BankError> {
    state.bank.ping().await?;
    if !state.metrics.chain_ok() {
        return Err(BankError::Internal);
    }
    Ok("ready")
}

async fn metrics_text(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, BankError> {
    admin(&state, &headers, Need::Read).await?;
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
