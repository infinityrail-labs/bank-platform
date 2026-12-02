//! Customer login: register, log in, check a token, log out.
//!
//! - Passwords are stored only as Argon2id hashes (slow on purpose, salted).
//! - Login gives a random 256-bit token. We store only its SHA-256 hash, so a
//!   database leak does not hand out working tokens.
//! - Wrong passwords are throttled: 5 failures per email per 15 minutes.
//! - An unknown email takes as long as a wrong password (no user enumeration by timing).

use std::collections::HashMap;
use std::sync::Mutex;

use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use rand_core::{OsRng, RngCore};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::errors::{is_unique_violation, BankError};

const SESSION_SECS: u64 = 12 * 60 * 60;
const MAX_FAILURES: u32 = 5;
const FAILURE_WINDOW_SECS: u64 = 15 * 60;
const MAX_TRACKED_EMAILS: usize = 10_000;

#[derive(Debug, Serialize)]
pub struct User {
    pub id: Uuid,
    pub email: String,
}

/// What a correct password leads to: a session, or (when two-factor is on) a short-lived challenge.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum LoginOutcome {
    Session(LoginResult),
    Mfa { mfa_required: bool, mfa_token: String },
}

#[derive(Debug, Serialize)]
pub struct LoginResult {
    pub token: String,
    pub expires_at: u64,
}

pub struct Auth {
    pub(crate) pool: PgPool,
    /// A real hash we verify against when the email is unknown, to take equal time.
    dummy_hash: String,
    /// email -> (failures, time of first failure in the window). Per server instance.
    failures: Mutex<HashMap<String, (u32, u64)>>,
    /// Locks two-factor secrets before they reach the database. None = stored as plain text (development).
    pub(crate) secrets: Option<crate::secretbox::SecretBox>,
}

impl Auth {
    pub fn new(pool: PgPool) -> Result<Auth, BankError> {
        Ok(Auth {
            pool,
            dummy_hash: hash_password("not-a-real-password")?,
            failures: Mutex::new(HashMap::new()),
            secrets: None,
        })
    }

    /// Turn on locking of two-factor secrets (see `secretbox.rs`).
    pub fn with_secret_box(mut self, secrets: crate::secretbox::SecretBox) -> Auth {
        self.secrets = Some(secrets);
        self
    }

    pub async fn register(&self, email: &str, password: &str, now: u64) -> Result<User, BankError> {
        let email = normalize_email(email)?;
        let length = password.chars().count();
        if !(12..=128).contains(&length) {
            return Err(BankError::WeakPassword);
        }
        let password = password.to_string();
        let hash =
            tokio::task::spawn_blocking(move || hash_password(&password)).await.map_err(|_| BankError::Internal)??;

        let id = Uuid::new_v4();
        let inserted = sqlx::query("INSERT INTO users (id, email, password_hash, created_at) VALUES ($1, $2, $3, $4)")
            .bind(id)
            .bind(&email)
            .bind(&hash)
            .bind(now as i64)
            .execute(&self.pool)
            .await;
        match inserted {
            Ok(_) => Ok(User { id, email }),
            Err(e) if is_unique_violation(&e) => Err(BankError::EmailTaken),
            Err(e) => Err(e.into()),
        }
    }

    #[cfg(test)]
    /// Password login for people without two-factor. With two-factor on this fails with `MfaRequired`:
    /// use [`Auth::login_step`] and [`Auth::login_two_factor`].
    pub async fn login(&self, email: &str, password: &str, now: u64) -> Result<LoginResult, BankError> {
        match self.login_step(email, password, now).await? {
            LoginOutcome::Session(r) => Ok(r),
            LoginOutcome::Mfa { .. } => Err(BankError::MfaRequired),
        }
    }

    /// Check the password. If two-factor is on, hand back a 5-minute challenge instead of a session.
    ///
    /// In plain words:
    ///   1. Too many wrong passwords recently for this email? Refuse for a while.
    ///   2. Find the person. If the email is unknown we still do the same slow password check, so nobody can tell
    ///      "no such email" from "wrong password" by how long we take.
    ///   3. Wrong password: remember the failure and say "wrong email or password".
    ///   4. Right password, two-factor ON: do NOT log in yet. Hand back a short-lived ticket; the app must now send
    ///      the 6-digit code with that ticket.
    ///   5. Right password, two-factor OFF: log in (give a session token).
    pub async fn login_step(&self, email: &str, password: &str, now: u64) -> Result<LoginOutcome, BankError> {
        let email = normalize_email(email).map_err(|_| BankError::InvalidCredentials)?;
        self.check_not_locked(&email, now)?;

        let row =
            sqlx::query("SELECT id, password_hash, totp_enabled FROM users WHERE email = $1 AND tenant_id IS NULL")
                .bind(&email)
                .fetch_optional(&self.pool)
                .await?;
        let (user_id, hash, two_factor) = match &row {
            Some(r) => (
                Some(r.try_get::<Uuid, _>("id")?),
                r.try_get::<String, _>("password_hash")?,
                r.try_get::<bool, _>("totp_enabled")?,
            ),
            None => (None, self.dummy_hash.clone(), false),
        };
        let password = password.to_string();
        let password_ok = tokio::task::spawn_blocking(move || verify_password(&password, &hash))
            .await
            .map_err(|_| BankError::Internal)?;

        let Some(user_id) = user_id.filter(|_| password_ok) else {
            self.record_failure(&email, now);
            return Err(BankError::InvalidCredentials);
        };
        self.clear_failures(&email);

        if two_factor {
            return self.start_challenge(user_id, now).await;
        }
        Ok(LoginOutcome::Session(self.start_session(user_id, now).await?))
    }

    pub(crate) async fn start_session(&self, user_id: Uuid, now: u64) -> Result<LoginResult, BankError> {
        // Tidy up expired sessions, then start a new one.
        sqlx::query("DELETE FROM auth_sessions WHERE expires_at < $1").bind(now as i64).execute(&self.pool).await?;
        let token = new_token();
        let expires_at = now + SESSION_SECS;
        sqlx::query("INSERT INTO auth_sessions (token_hash, user_id, created_at, expires_at) VALUES ($1, $2, $3, $4)")
            .bind(token_hash(&token))
            .bind(user_id)
            .bind(now as i64)
            .bind(expires_at as i64)
            .execute(&self.pool)
            .await?;
        Ok(LoginResult { token, expires_at })
    }

    /// Sign out everywhere: every session of this person ends.
    pub async fn logout_all(&self, user_id: Uuid) -> Result<(), BankError> {
        sqlx::query("DELETE FROM auth_sessions WHERE user_id = $1").bind(user_id).execute(&self.pool).await?;
        Ok(())
    }

    /// Who does this token belong to? Fails if it is unknown or expired.
    pub async fn authenticate(&self, token: &str, now: u64) -> Result<Uuid, BankError> {
        sqlx::query_scalar("SELECT user_id FROM auth_sessions WHERE token_hash = $1 AND expires_at > $2")
            .bind(token_hash(token))
            .bind(now as i64)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::Unauthenticated)
    }

    pub async fn logout(&self, token: &str) -> Result<(), BankError> {
        sqlx::query("DELETE FROM auth_sessions WHERE token_hash = $1")
            .bind(token_hash(token))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn user(&self, id: Uuid) -> Result<User, BankError> {
        let email: String = sqlx::query_scalar("SELECT email FROM users WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::Unauthenticated)?;
        Ok(User { id, email })
    }

    // ---------- brute-force throttle ----------

    fn failures(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u32, u64)>> {
        self.failures.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn check_not_locked(&self, email: &str, now: u64) -> Result<(), BankError> {
        match self.failures().get(email) {
            Some(&(count, since)) if count >= MAX_FAILURES && now < since + FAILURE_WINDOW_SECS => {
                Err(BankError::TooManyAttempts)
            }
            _ => Ok(()),
        }
    }

    fn record_failure(&self, email: &str, now: u64) {
        let mut map = self.failures();
        if map.len() >= MAX_TRACKED_EMAILS {
            map.retain(|_, (_, since)| now < *since + FAILURE_WINDOW_SECS);
        }
        let entry = map.entry(email.to_string()).or_insert((0, now));
        if now >= entry.1 + FAILURE_WINDOW_SECS {
            *entry = (0, now); // old window ended, start fresh
        }
        entry.0 += 1;
    }

    pub(crate) fn clear_failures(&self, email: &str) {
        self.failures().remove(email);
    }
}

pub(crate) fn normalize_email(email: &str) -> Result<String, BankError> {
    let email = email.trim().to_lowercase();
    let valid = match email.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !domain.contains('@')
        }
        None => false,
    };
    let clean = email.chars().all(|c| !c.is_whitespace() && !c.is_control());
    if valid && clean && email.len() <= 254 {
        Ok(email)
    } else {
        Err(BankError::InvalidEmail)
    }
}

pub(crate) fn hash_password(password: &str) -> Result<String, BankError> {
    // password-hash 0.6 makes a fresh random salt itself.
    Argon2::default().hash_password(password.as_bytes()).map(|h| h.to_string()).map_err(|_| BankError::Internal)
}

pub(crate) fn verify_password(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok(),
        Err(_) => false,
    }
}

/// 256 random bits from the operating system, as hex.
pub(crate) fn new_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub(crate) fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;
    const PASSWORD: &str = "correct horse battery";

    #[test]
    fn emails_are_cleaned_and_checked() {
        assert_eq!(normalize_email("  Asha@Example.COM ").unwrap(), "asha@example.com");
        for bad in ["", "asha", "asha@", "@example.com", "a@b", "a@@b.com", "a b@c.com", "a@.com", "a@b."] {
            assert_eq!(normalize_email(bad).unwrap_err(), BankError::InvalidEmail, "{bad}");
        }
    }

    #[test]
    fn passwords_hash_and_verify() {
        let hash = hash_password(PASSWORD).unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password(PASSWORD, &hash));
        assert!(!verify_password("wrong password!!", &hash));
        assert!(!verify_password(PASSWORD, "garbage"));
    }

    /// Password and MPIN hashes saved before the argon2 upgrade must keep working, or everyone is locked out.
    /// These two were made by a DIFFERENT implementation (the Python argon2-cffi library): once with its own
    /// parameters, once with the parameters this server used before the upgrade.
    #[test]
    fn hashes_made_before_the_upgrade_still_verify() {
        const OTHER_LIBRARY: &str =
            "$argon2id$v=19$m=65536,t=3,p=4$cpMyUTmECw5UCplopBKh3Q$g5Ma8EULLgvc7I6GtE24uwMArS7DsqT37Gy8hqmLBtg";
        const OLD_SERVER_PARAMETERS: &str =
            "$argon2id$v=19$m=19456,t=2,p=1$qPBIFv82dI0qQQgxCaBgTw$fWvZ8CvArQsjwOO7mg6/aMls6kRBu4wBOveL78d59nA";
        for stored in [OTHER_LIBRARY, OLD_SERVER_PARAMETERS] {
            assert!(verify_password(PASSWORD, stored), "{stored}");
            assert!(!verify_password("not the password", stored));
        }
    }

    #[test]
    fn new_hashes_use_argon2id_with_a_fresh_salt_each_time() {
        let (a, b) = (hash_password(PASSWORD).unwrap(), hash_password(PASSWORD).unwrap());
        assert!(a.starts_with("$argon2id$v=19$"));
        assert_ne!(a, b, "a new random salt every time");
        assert!(verify_password(PASSWORD, &a) && verify_password(PASSWORD, &b));
    }

    #[test]
    fn tokens_are_long_and_different() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }

    #[sqlx::test]
    async fn register_login_authenticate_logout(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        let user = auth.register("Asha@Example.com", PASSWORD, NOW).await.unwrap();
        assert_eq!(user.email, "asha@example.com");

        let login = auth.login("asha@example.com", PASSWORD, NOW).await.unwrap();
        assert_eq!(auth.authenticate(&login.token, NOW + 10).await.unwrap(), user.id);

        auth.logout(&login.token).await.unwrap();
        assert_eq!(auth.authenticate(&login.token, NOW + 10).await.unwrap_err(), BankError::Unauthenticated);
    }

    #[sqlx::test]
    async fn token_expires(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        auth.register("a@example.com", PASSWORD, NOW).await.unwrap();
        let login = auth.login("a@example.com", PASSWORD, NOW).await.unwrap();
        assert!(auth.authenticate(&login.token, login.expires_at - 1).await.is_ok());
        assert_eq!(auth.authenticate(&login.token, login.expires_at).await.unwrap_err(), BankError::Unauthenticated);
    }

    #[sqlx::test]
    async fn unknown_tokens_are_refused(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        assert_eq!(auth.authenticate("nope", NOW).await.unwrap_err(), BankError::Unauthenticated);
    }

    #[sqlx::test]
    async fn weak_password_and_duplicate_email_are_refused(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        assert_eq!(auth.register("a@example.com", "short", NOW).await.unwrap_err(), BankError::WeakPassword);
        auth.register("a@example.com", PASSWORD, NOW).await.unwrap();
        assert_eq!(auth.register("A@example.com", PASSWORD, NOW).await.unwrap_err(), BankError::EmailTaken);
    }

    #[sqlx::test]
    async fn wrong_password_and_unknown_email_look_the_same(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        auth.register("a@example.com", PASSWORD, NOW).await.unwrap();
        assert_eq!(
            auth.login("a@example.com", "wrong password!!", NOW).await.unwrap_err(),
            BankError::InvalidCredentials
        );
        assert_eq!(auth.login("nobody@example.com", PASSWORD, NOW).await.unwrap_err(), BankError::InvalidCredentials);
    }

    #[sqlx::test]
    async fn repeated_failures_lock_the_email_for_a_while(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        auth.register("a@example.com", PASSWORD, NOW).await.unwrap();
        for _ in 0..MAX_FAILURES {
            assert_eq!(
                auth.login("a@example.com", "wrong password!!", NOW).await.unwrap_err(),
                BankError::InvalidCredentials
            );
        }
        // Even the right password is refused during the lockout...
        assert_eq!(auth.login("a@example.com", PASSWORD, NOW + 60).await.unwrap_err(), BankError::TooManyAttempts);
        // ...and works again once the window has passed.
        assert!(auth.login("a@example.com", PASSWORD, NOW + FAILURE_WINDOW_SECS + 1).await.is_ok());
    }
}
