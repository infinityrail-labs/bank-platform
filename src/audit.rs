//! The audit log: a permanent record of everything an administrator does.
//!
//! Rules: an entry is written BEFORE the action runs (so an action can never happen
//! unrecorded), the table is append-only (the database refuses UPDATE and DELETE), and
//! entries never contain secrets, only who (a short fingerprint of the admin token),
//! what, which item, and the reason given.

use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

use crate::bank::now_secs;
use crate::errors::BankError;

/// Who is acting. The admin token itself is never stored, only the first 8 hex characters
/// of its hash, enough to tell tokens apart after a rotation.
pub fn actor_for(token: &str) -> String {
    format!("admin:{}", &hex::encode(Sha256::digest(token.as_bytes()))[..8])
}

pub async fn record(
    pool: &PgPool,
    actor: &str,
    action: &str,
    target: &str,
    detail: serde_json::Value,
) -> Result<(), BankError> {
    sqlx::query("INSERT INTO admin_audit (at, actor, action, target, detail) VALUES ($1, $2, $3, $4, $5)")
        .bind(now_secs() as i64)
        .bind(actor)
        .bind(action)
        .bind(target)
        .bind(&detail)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    pub at: i64,
    pub actor: String,
    pub action: String,
    pub target: Option<String>,
    pub detail: serde_json::Value,
}

/// The newest entries first.
pub async fn recent(pool: &PgPool, limit: i64) -> Result<Vec<AuditEntry>, BankError> {
    let rows = sqlx::query("SELECT id, at, actor, action, target, detail FROM admin_audit ORDER BY id DESC LIMIT $1")
        .bind(limit.clamp(1, 500))
        .fetch_all(pool)
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(AuditEntry {
            id: r.try_get("id")?,
            at: r.try_get("at")?,
            actor: r.try_get("actor")?,
            action: r.try_get("action")?,
            target: r.try_get("target")?,
            detail: r.try_get("detail")?,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_actor_name_never_contains_the_token() {
        let actor = actor_for("super-secret-admin-token-1234567890");
        assert_eq!(actor.len(), "admin:".len() + 8);
        assert!(!actor.contains("secret"));
        assert_eq!(actor, actor_for("super-secret-admin-token-1234567890"));
        assert_ne!(actor, actor_for("another-token"));
    }

    #[sqlx::test]
    async fn entries_are_kept_newest_first_and_cannot_be_changed(pool: PgPool) {
        record(&pool, "admin:aaaaaaaa", "refund", "payment-1", serde_json::json!({"amount": 5})).await.unwrap();
        record(&pool, "admin:aaaaaaaa", "write_off", "receivable-9", serde_json::json!({"note": "gone"}))
            .await
            .unwrap();
        let entries = recent(&pool, 10).await.unwrap();
        assert_eq!(entries.iter().map(|e| e.action.as_str()).collect::<Vec<_>>(), vec!["write_off", "refund"]);
        assert_eq!(entries[1].detail["amount"], 5);
        assert!(sqlx::query("UPDATE admin_audit SET actor = 'someone else'").execute(&pool).await.is_err());
        assert!(sqlx::query("DELETE FROM admin_audit").execute(&pool).await.is_err());
    }
}
