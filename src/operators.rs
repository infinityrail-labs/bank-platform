//! Named bank staff (operators) with roles.
//!
//! In plain words: Hari used to share ONE key to the whole back office. Now each clerk can have their own key and a
//! job title that limits what the key opens:
//!
//! | Role | Can |
//! |---|---|
//! | `viewer`  | look at things: overview, review queue, audit log, chain check, tenants, rails |
//! | `support` | everything a viewer can, plus freeze and unfreeze accounts |
//! | `finance` | everything a viewer can, plus money decisions: refunds, review resolutions, receivables, settlements, disputes |
//! | `admin`   | everything, including creating clients and keys, deposits, exchange rates, rails routes and managing operators |
//!
//! The environment's `ADMIN_TOKEN` still works and is always `admin` (keep it as the owner's break-glass key).
//! An operator's token looks like `op_` + 64 hex characters, is shown once, and only its SHA-256 hash is stored.
//! Switching an operator off takes effect on their very next request. Every audit entry names the operator.
//!
//! Honest limits: roles are enforced on the server for every admin endpoint, but there is no two-person approval
//! yet (one `finance` operator can approve a refund alone), and the tokens are long-lived bearer tokens, not logins
//! with a second factor.

use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::auth::new_token;
use crate::bank::now_secs;
use crate::errors::{is_unique_violation, BankError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Support,
    Finance,
    Admin,
}

impl Role {
    pub fn parse(text: &str) -> Option<Role> {
        match text {
            "viewer" => Some(Role::Viewer),
            "support" => Some(Role::Support),
            "finance" => Some(Role::Finance),
            "admin" => Some(Role::Admin),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Support => "support",
            Role::Finance => "finance",
            Role::Admin => "admin",
        }
    }
}

/// What an endpoint asks of the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Any operator may look.
    Read,
    /// Freeze and unfreeze accounts.
    Support,
    /// Move or decide about money.
    Finance,
    /// Set the platform up: clients, keys, deposits, rates, routes, operators.
    Admin,
}

impl Need {
    pub fn allows(self, role: Role) -> bool {
        role == Role::Admin
            || match self {
                Need::Read => true,
                Need::Support => role == Role::Support,
                Need::Finance => role == Role::Finance,
                Need::Admin => false,
            }
    }
}

#[derive(Debug, Serialize)]
pub struct Operator {
    pub id: Uuid,
    pub name: String,
    pub role: Role,
    pub created_at: i64,
    pub disabled_at: Option<i64>,
}

/// Who a valid operator token belongs to.
pub struct Caller {
    pub id: Uuid,
    pub name: String,
    pub role: Role,
}

fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 40
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '.' || c == '_' || c == '-')
}

/// Make an operator. Returns them and their token, which is shown ONCE and never stored.
pub async fn create(pool: &PgPool, name: &str, role: Role) -> Result<(Operator, String), BankError> {
    let name = name.trim();
    if !valid_name(name) {
        return Err(BankError::InvalidRequest);
    }
    let token = format!("op_{}", new_token());
    let (id, now) = (Uuid::new_v4(), now_secs() as i64);
    let inserted =
        sqlx::query("INSERT INTO operators (id, name, role, token_hash, created_at) VALUES ($1, $2, $3, $4, $5)")
            .bind(id)
            .bind(name)
            .bind(role.as_str())
            .bind(token_hash(&token))
            .bind(now)
            .execute(pool)
            .await;
    match inserted {
        Ok(_) => Ok((Operator { id, name: name.to_string(), role, created_at: now, disabled_at: None }, token)),
        Err(e) if is_unique_violation(&e) => Err(BankError::Internal),
        Err(e) => Err(e.into()),
    }
}

pub async fn list(pool: &PgPool) -> Result<Vec<Operator>, BankError> {
    let rows = sqlx::query("SELECT id, name, role, created_at, disabled_at FROM operators ORDER BY created_at, id")
        .fetch_all(pool)
        .await?;
    rows.iter()
        .map(|r| {
            Ok(Operator {
                id: r.try_get("id")?,
                name: r.try_get("name")?,
                role: Role::parse(&r.try_get::<String, _>("role")?).ok_or(BankError::Internal)?,
                created_at: r.try_get("created_at")?,
                disabled_at: r.try_get("disabled_at")?,
            })
        })
        .collect()
}

/// Switch an operator off. Their token stops working on the next request. Switching off twice is fine.
pub async fn disable(pool: &PgPool, id: Uuid) -> Result<(), BankError> {
    let done = sqlx::query("UPDATE operators SET disabled_at = COALESCE(disabled_at, $2) WHERE id = $1")
        .bind(id)
        .bind(now_secs() as i64)
        .execute(pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(BankError::ItemNotFound);
    }
    Ok(())
}

/// The operator a token belongs to, if it is a valid, not-switched-off operator token.
pub async fn authenticate(pool: &PgPool, token: &str) -> Result<Option<Caller>, BankError> {
    if !token.starts_with("op_") {
        return Ok(None);
    }
    let row = sqlx::query("SELECT id, name, role FROM operators WHERE token_hash = $1 AND disabled_at IS NULL")
        .bind(token_hash(token))
        .fetch_optional(pool)
        .await?;
    Ok(match row {
        Some(r) => Some(Caller {
            id: r.try_get("id")?,
            name: r.try_get("name")?,
            role: Role::parse(&r.try_get::<String, _>("role")?).ok_or(BankError::Internal)?,
        }),
        None => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_role_table_says_exactly_who_may_do_what() {
        let table = [
            // (need, viewer, support, finance, admin)
            (Need::Read, true, true, true, true),
            (Need::Support, false, true, false, true),
            (Need::Finance, false, false, true, true),
            (Need::Admin, false, false, false, true),
        ];
        for (need, viewer, support, finance, admin) in table {
            assert_eq!(need.allows(Role::Viewer), viewer, "{need:?} viewer");
            assert_eq!(need.allows(Role::Support), support, "{need:?} support");
            assert_eq!(need.allows(Role::Finance), finance, "{need:?} finance");
            assert_eq!(need.allows(Role::Admin), admin, "{need:?} admin");
        }
    }

    #[test]
    fn names_are_plain_and_short() {
        assert!(valid_name("Hari Kumar"));
        assert!(valid_name("night-shift_2"));
        for bad in ["", "   ", "a<script>", "x".repeat(41).as_str(), "line\nbreak", "semi;colon"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn roles_round_trip_as_text() {
        for r in [Role::Viewer, Role::Support, Role::Finance, Role::Admin] {
            assert_eq!(Role::parse(r.as_str()), Some(r));
        }
        assert_eq!(Role::parse("root"), None);
        assert_eq!(Role::parse(""), None);
    }
}
