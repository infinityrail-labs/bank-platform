//! Who is calling: customer login, operator token, and shortcuts for optional services.

use axum::{
    extract::FromRequestParts,
    http::{header, request::Parts, HeaderMap},
};
use uuid::Uuid;

use super::AppState;
use crate::audit::{self};
use crate::bank::now_secs;
use crate::cards::Cards;
use crate::errors::BankError;
use crate::operators::{self, Need};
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

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = BankError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, BankError> {
        let token = bearer(&parts.headers).to_string();
        let id = state.auth.authenticate(&token, now_secs()).await?;
        Ok(AuthUser { id, token })
    }
}

/// Only operators get through, and only if their role allows `need`. Returns who is acting, for the audit log.
///
/// Two kinds of key work: the environment's `ADMIN_TOKEN` (always the `admin` role, the owner's break-glass key) and a
/// named operator's own token (see `operators.rs`). A real operator token whose role is too weak gets 403; anything
/// else gets 401, so a wrong token and a wrong role are told apart without revealing which tokens exist.
pub(crate) async fn admin(state: &AppState, headers: &HeaderMap, need: Need) -> Result<String, BankError> {
    let expected = state.admin_token.as_ref().ok_or(BankError::AdminDisabled)?;
    let given = bearer(headers);
    if upi::constant_time_eq(given.as_bytes(), expected.as_bytes()) {
        return Ok(audit::actor_for(given)); // the owner key: every role's powers
    }
    match operators::authenticate(state.bank.pool(), given).await? {
        Some(caller) if need.allows(caller.role) => {
            Ok(format!("operator:{}:{}", caller.name, &caller.id.to_string()[..8]))
        }
        Some(_) => Err(BankError::InsufficientRole),
        None => Err(BankError::Unauthorized),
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::{header, HeaderMap, HeaderValue};
    use sqlx::PgPool;

    use super::*;
    use crate::auth::Auth;
    use crate::bank::Bank;
    use crate::metrics::Metrics;
    use crate::notify::Notifier;
    use crate::operators::Role;
    use crate::ratelimit::RateLimiter;

    const OWNER: &str = "ownerownerownerownerownerownerowner1";

    async fn state(pool: PgPool, admin_token: Option<&str>) -> AppState {
        AppState {
            bank: Bank::new(pool.clone()).await.unwrap(),
            auth: Arc::new(Auth::new(pool).unwrap()),
            payments: None,
            cards: None,
            platform: None,
            confirmation_secret: None,
            admin_token: admin_token.map(|t| Arc::new(t.to_string())),
            metrics: Arc::new(Metrics::new()),
            notifier: Arc::new(Notifier::new(None, None)),
            limiter: Arc::new(RateLimiter::new()),
            trust_proxy: false,
            cors_origins: Arc::new(vec![]),
        }
    }

    fn with_token(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
        h
    }

    async fn operator(state: &AppState, name: &str, role: Role) -> (uuid::Uuid, String) {
        let (op, token) = operators::create(state.bank.pool(), name, role).await.unwrap();
        (op.id, token)
    }

    #[sqlx::test]
    async fn the_owner_token_can_do_everything_and_is_named_admin(pool: PgPool) {
        let s = state(pool, Some(OWNER)).await;
        for need in [Need::Read, Need::Support, Need::Finance, Need::Admin] {
            let who = admin(&s, &with_token(OWNER), need).await.unwrap();
            assert!(who.starts_with("admin:"), "{who}");
        }
    }

    #[sqlx::test]
    async fn each_role_opens_only_its_own_doors(pool: PgPool) {
        let s = state(pool, Some(OWNER)).await;
        let (_, viewer) = operator(&s, "Vera Viewer", Role::Viewer).await;
        let (_, support) = operator(&s, "Sam Support", Role::Support).await;
        let (_, finance) = operator(&s, "Fay Finance", Role::Finance).await;
        let (_, boss) = operator(&s, "Ada Admin", Role::Admin).await;
        let allowed = |token: &str| {
            let headers = with_token(token);
            let s = &s;
            async move {
                let mut got = vec![];
                for need in [Need::Read, Need::Support, Need::Finance, Need::Admin] {
                    got.push(admin(s, &headers, need).await.is_ok());
                }
                got
            }
        };
        assert_eq!(allowed(&viewer).await, [true, false, false, false]);
        assert_eq!(allowed(&support).await, [true, true, false, false]);
        assert_eq!(allowed(&finance).await, [true, false, true, false]);
        assert_eq!(allowed(&boss).await, [true, true, true, true]);
        // Too weak is a 403-type error, not "unknown token".
        assert_eq!(admin(&s, &with_token(&viewer), Need::Finance).await.unwrap_err(), BankError::InsufficientRole);
    }

    #[sqlx::test]
    async fn the_audit_name_says_who_acted(pool: PgPool) {
        let s = state(pool, Some(OWNER)).await;
        let (id, token) = operator(&s, "Hari Kumar", Role::Finance).await;
        let who = admin(&s, &with_token(&token), Need::Finance).await.unwrap();
        assert_eq!(who, format!("operator:Hari Kumar:{}", &id.to_string()[..8]));
    }

    #[sqlx::test]
    async fn unknown_tokens_and_switched_off_operators_are_refused(pool: PgPool) {
        let s = state(pool, Some(OWNER)).await;
        let (id, token) = operator(&s, "Leaver", Role::Admin).await;
        assert!(admin(&s, &with_token(&token), Need::Admin).await.is_ok());
        operators::disable(s.bank.pool(), id).await.unwrap();
        operators::disable(s.bank.pool(), id).await.unwrap(); // twice is fine
        assert_eq!(
            admin(&s, &with_token(&token), Need::Read).await.unwrap_err(),
            BankError::Unauthorized,
            "switched off"
        );
        for bad in ["", "op_", "op_nonsense", "nope"] {
            assert_eq!(admin(&s, &with_token(bad), Need::Read).await.unwrap_err(), BankError::Unauthorized, "{bad:?}");
        }
        assert_eq!(operators::disable(s.bank.pool(), uuid::Uuid::new_v4()).await.unwrap_err(), BankError::ItemNotFound);
    }

    #[sqlx::test]
    async fn operator_tokens_are_stored_only_as_hashes_and_never_listed(pool: PgPool) {
        let s = state(pool, Some(OWNER)).await;
        let (_, token) = operator(&s, "Secret Sam", Role::Support).await;
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT token_hash FROM operators").fetch_all(s.bank.pool()).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert!(!stored[0].contains(&token) && stored[0].len() == 64);
        let listed = serde_json::to_string(&operators::list(s.bank.pool()).await.unwrap()).unwrap();
        assert!(!listed.contains(&token) && !listed.contains("token"), "{listed}");
    }

    #[sqlx::test]
    async fn without_an_owner_token_the_admin_area_is_off_even_for_operators(pool: PgPool) {
        let s = state(pool, None).await;
        let (_, token) = operator(&s, "Ada Admin", Role::Admin).await;
        assert_eq!(admin(&s, &with_token(&token), Need::Read).await.unwrap_err(), BankError::AdminDisabled);
    }
}
