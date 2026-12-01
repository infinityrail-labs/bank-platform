//! Who is calling: customer login, operator token, and shortcuts for optional services.

use axum::{
    async_trait,
    extract::FromRequestParts,
    http::{header, request::Parts, HeaderMap},
};
use uuid::Uuid;

use super::AppState;
use crate::audit::{self};
use crate::bank::now_secs;
use crate::cards::Cards;
use crate::errors::BankError;
use crate::payments::Payments;
use crate::upi;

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
    pub(crate) token: String,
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

pub(super) fn payments(state: &AppState) -> Result<&Payments, BankError> {
    state.payments.as_ref().ok_or(BankError::UpiNotConfigured)
}

pub(super) fn cards(state: &AppState) -> Result<&Cards, BankError> {
    state.cards.as_ref().ok_or(BankError::CardsNotConfigured)
}
