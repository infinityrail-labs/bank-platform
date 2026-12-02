//! Forgot-password, in plain words.
//!
//! Ramu forgets his password. He asks for a reset with his email. We email him a 6-digit code that works
//! for 10 minutes and allows 5 wrong tries. He sends the code with a new password. If it matches:
//!   - the password changes,
//!   - every old session ends (so a thief who had the old password is signed out),
//!   - two-factor and MPIN stay as they were (a reset must never switch off a second lock).
//!
//! The "ask" step always answers the same way, whether or not the email exists, so nobody can use it to find out
//! who has an account. Asking again within a minute is quietly ignored (no email flood).

use argon2::password_hash::rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{hash_password, normalize_email, Auth};
use crate::errors::BankError;

const CODE_LIFETIME_SECS: u64 = 10 * 60;
const COOLDOWN_SECS: u64 = 60;
const MAX_WRONG_TRIES: i32 = 5;

/// A 6-digit code from the operating system's random numbers.
fn new_code() -> String {
    format!("{:06}", OsRng.next_u32() % 1_000_000)
}

fn code_hash(user_id: Uuid, code: &str) -> String {
    hex::encode(Sha256::digest(format!("{user_id}:{code}").as_bytes()))
}

impl Auth {
    /// Start a reset. Returns the code to email, or `None` when there is nothing to send (unknown email, or asked
    /// again too soon). The caller must answer the same way in both cases.
    pub async fn request_password_reset(&self, email: &str, now: u64) -> Result<Option<(String, String)>, BankError> {
        let Ok(email) = normalize_email(email) else { return Ok(None) };
        let user: Option<Uuid> = sqlx::query_scalar("SELECT id FROM users WHERE email = $1 AND tenant_id IS NULL")
            .bind(&email)
            .fetch_optional(&self.pool)
            .await?;
        let Some(user_id) = user else { return Ok(None) };

        let recent: Option<i64> = sqlx::query_scalar("SELECT requested_at FROM password_resets WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?;
        if recent.is_some_and(|at| now < at as u64 + COOLDOWN_SECS) {
            return Ok(None);
        }

        let code = new_code();
        sqlx::query(
            "INSERT INTO password_resets (user_id, code_hash, requested_at, expires_at, failures)
             VALUES ($1, $2, $3, $4, 0)
             ON CONFLICT (user_id) DO UPDATE
             SET code_hash = $2, requested_at = $3, expires_at = $4, failures = 0",
        )
        .bind(user_id)
        .bind(code_hash(user_id, &code))
        .bind(now as i64)
        .bind((now + CODE_LIFETIME_SECS) as i64)
        .execute(&self.pool)
        .await?;
        Ok(Some((email, code)))
    }

    /// Finish a reset with the emailed code and a new password.
    pub async fn confirm_password_reset(
        &self,
        email: &str,
        code: &str,
        new_password: &str,
        now: u64,
    ) -> Result<(), BankError> {
        let length = new_password.chars().count();
        if !(12..=128).contains(&length) {
            return Err(BankError::WeakPassword);
        }
        let email = normalize_email(email).map_err(|_| BankError::InvalidCode)?;
        let row = sqlx::query(
            "SELECT u.id, r.code_hash, r.expires_at, r.failures FROM users u
             JOIN password_resets r ON r.user_id = u.id WHERE u.email = $1 AND u.tenant_id IS NULL",
        )
        .bind(&email)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Err(BankError::InvalidCode) };
        let user_id: Uuid = row.try_get("id")?;
        let stored: String = row.try_get("code_hash")?;
        let expires_at: i64 = row.try_get("expires_at")?;
        let failures: i32 = row.try_get("failures")?;

        if now >= expires_at as u64 || failures >= MAX_WRONG_TRIES {
            sqlx::query("DELETE FROM password_resets WHERE user_id = $1").bind(user_id).execute(&self.pool).await?;
            return Err(BankError::InvalidCode);
        }
        if code_hash(user_id, code.trim()) != stored {
            sqlx::query("UPDATE password_resets SET failures = failures + 1 WHERE user_id = $1")
                .bind(user_id)
                .execute(&self.pool)
                .await?;
            return Err(BankError::InvalidCode);
        }

        let password = new_password.to_string();
        let hash =
            tokio::task::spawn_blocking(move || hash_password(&password)).await.map_err(|_| BankError::Internal)??;
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE users SET password_hash = $2 WHERE id = $1")
            .bind(user_id)
            .bind(&hash)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM password_resets WHERE user_id = $1").bind(user_id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM auth_sessions WHERE user_id = $1").bind(user_id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM mfa_challenges WHERE user_id = $1").bind(user_id).execute(&mut *tx).await?;
        tx.commit().await?;
        self.clear_failures(&email);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::LoginOutcome;
    use sqlx::PgPool;

    const NOW: u64 = 1_000_000;
    const OLD: &str = "correct horse battery";
    const NEW: &str = "a brand new passphrase";

    #[test]
    fn codes_are_six_digits() {
        for _ in 0..50 {
            let c = new_code();
            assert_eq!(c.len(), 6);
            assert!(c.chars().all(|ch| ch.is_ascii_digit()));
        }
    }

    #[sqlx::test]
    async fn a_reset_changes_the_password_and_ends_old_sessions(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        auth.register("ramu@example.com", OLD, NOW).await.unwrap();
        let old_session = auth.login("ramu@example.com", OLD, NOW).await.unwrap();

        let (_, code) = auth.request_password_reset("Ramu@Example.com", NOW + 5).await.unwrap().unwrap();
        auth.confirm_password_reset("ramu@example.com", &code, NEW, NOW + 30).await.unwrap();

        assert_eq!(auth.authenticate(&old_session.token, NOW + 31).await.unwrap_err(), BankError::Unauthenticated);
        assert_eq!(auth.login("ramu@example.com", OLD, NOW + 40).await.unwrap_err(), BankError::InvalidCredentials);
        assert!(matches!(auth.login_step("ramu@example.com", NEW, NOW + 41).await.unwrap(), LoginOutcome::Session(_)));
        // The code works once.
        assert_eq!(
            auth.confirm_password_reset("ramu@example.com", &code, "yet another passphrase", NOW + 50)
                .await
                .unwrap_err(),
            BankError::InvalidCode
        );
    }

    #[sqlx::test]
    async fn unknown_emails_send_nothing_and_asking_again_too_soon_is_ignored(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        auth.register("ramu@example.com", OLD, NOW).await.unwrap();
        assert!(auth.request_password_reset("nobody@example.com", NOW).await.unwrap().is_none());
        assert!(auth.request_password_reset("not an email", NOW).await.unwrap().is_none());
        assert!(auth.request_password_reset("ramu@example.com", NOW).await.unwrap().is_some());
        assert!(auth.request_password_reset("ramu@example.com", NOW + 10).await.unwrap().is_none(), "cooldown");
        assert!(auth.request_password_reset("ramu@example.com", NOW + 61).await.unwrap().is_some());
    }

    #[sqlx::test]
    async fn wrong_codes_lock_the_code_and_old_codes_expire(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        auth.register("ramu@example.com", OLD, NOW).await.unwrap();
        let (_, code) = auth.request_password_reset("ramu@example.com", NOW).await.unwrap().unwrap();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for _ in 0..5 {
            assert_eq!(
                auth.confirm_password_reset("ramu@example.com", wrong, NEW, NOW + 1).await.unwrap_err(),
                BankError::InvalidCode
            );
        }
        // Five wrong tries burn the code: even the right one no longer works.
        assert_eq!(
            auth.confirm_password_reset("ramu@example.com", &code, NEW, NOW + 2).await.unwrap_err(),
            BankError::InvalidCode
        );
        // A fresh code that is too old also fails.
        let (_, code) = auth.request_password_reset("ramu@example.com", NOW + 100).await.unwrap().unwrap();
        assert_eq!(
            auth.confirm_password_reset("ramu@example.com", &code, NEW, NOW + 100 + 601).await.unwrap_err(),
            BankError::InvalidCode
        );
        // The password never changed.
        assert!(auth.login("ramu@example.com", OLD, NOW + 800).await.is_ok());
    }

    #[sqlx::test]
    async fn a_weak_new_password_is_refused_before_the_code_is_spent(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        auth.register("ramu@example.com", OLD, NOW).await.unwrap();
        let (_, code) = auth.request_password_reset("ramu@example.com", NOW).await.unwrap().unwrap();
        assert_eq!(
            auth.confirm_password_reset("ramu@example.com", &code, "short", NOW + 1).await.unwrap_err(),
            BankError::WeakPassword
        );
        auth.confirm_password_reset("ramu@example.com", &code, NEW, NOW + 2).await.unwrap();
    }
}
