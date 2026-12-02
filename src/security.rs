//! Extra sign-in and payment safety for customers: two-factor codes and the MPIN.
//!
//! - **Two-factor (TOTP, RFC 6238):** the app gives a secret; an authenticator app turns it into a 6-digit code every
//!   30 seconds. After the password, sign-in needs a code. Each code works once. Ten one-time recovery codes cover a
//!   lost phone (stored hashed).
//! - **MPIN:** a 6-digit PIN. Once set, sending money (and withdrawing) needs it. It is stored as an Argon2id hash.
//!   Five wrong tries lock it for 30 minutes (kept in the database, so restarting the server does not reset it).
//!
//! A 6-digit PIN is weak on its own; the lockout is what protects it. TOTP secrets are stored as text in the
//! database (not encrypted at the column level): protect the database and its backups accordingly.

use hmac::{Hmac, KeyInit, Mac};
use rand_core::{OsRng, RngCore};
use serde::Serialize;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{hash_password, new_token, token_hash, verify_password, Auth, LoginOutcome, LoginResult};
use crate::errors::BankError;

const STEP_SECS: u64 = 30;
const CHALLENGE_SECS: u64 = 5 * 60;
const CHALLENGE_MAX_FAILURES: i32 = 5;
const MPIN_MAX_FAILURES: i32 = 5;
const MPIN_LOCK_SECS: u64 = 30 * 60;
const RECOVERY_CODES: usize = 10;
const ISSUER: &str = "InfinityRail";

#[derive(Debug, Serialize)]
pub struct TwoFactorSetup {
    /// Base32 secret to type into an authenticator app.
    pub secret: String,
    /// The same, as an `otpauth://` link (show it as a QR code).
    pub otpauth_uri: String,
}

#[derive(Debug, Serialize)]
pub struct SecurityStatus {
    pub two_factor_enabled: bool,
    pub mpin_set: bool,
    pub recovery_codes_left: i64,
}

// ---------- the one-time-code maths (pure, tested against RFC 6238) ----------

const B32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for &b in bytes {
        buffer = (buffer << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            out.push(B32[((buffer >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(B32[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

pub fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for c in text.chars().filter(|c| !c.is_whitespace() && *c != '=') {
        let v = B32.iter().position(|&x| x as char == c.to_ascii_uppercase())? as u32;
        buffer = (buffer << 5) | v;
        bits += 5;
        if bits >= 8 {
            out.push((buffer >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

/// The code for one 30-second step.
pub fn totp_code(secret: &[u8], step: u64, digits: u32) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(secret).expect("any key length works");
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = (hash[19] & 0x0f) as usize;
    let bin = ((hash[offset] as u32 & 0x7f) << 24)
        | ((hash[offset + 1] as u32) << 16)
        | ((hash[offset + 2] as u32) << 8)
        | hash[offset + 3] as u32;
    format!("{:0width$}", bin % 10u32.pow(digits), width = digits as usize)
}

/// Which step (if any) a typed code matches, allowing one step either side for clock drift.
pub fn match_step(secret: &[u8], code: &str, now: u64) -> Option<u64> {
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let step = now / STEP_SECS;
    [step.saturating_sub(1), step, step + 1].into_iter().find(|&s| constant_eq(&totp_code(secret, s, 6), code))
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn percent(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn new_recovery_code() -> String {
    let mut bytes = [0u8; 10];
    OsRng.fill_bytes(&mut bytes);
    let h = hex::encode(bytes);
    format!("{}-{}", &h[..10], &h[10..])
}

fn code_hash(code: &str) -> String {
    hex::encode(Sha256::digest(code.trim().to_lowercase().as_bytes()))
}

/// 6 digits, and not an easy guess.
pub fn mpin_is_acceptable(mpin: &str) -> bool {
    if mpin.len() != 6 || !mpin.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let d: Vec<i32> = mpin.bytes().map(|b| (b - b'0') as i32).collect();
    let same = d.iter().all(|&x| x == d[0]);
    let up = d.windows(2).all(|w| w[1] - w[0] == 1);
    let down = d.windows(2).all(|w| w[0] - w[1] == 1);
    let pairs = d[0] == d[2] && d[2] == d[4] && d[1] == d[3] && d[3] == d[5]; // 121212
    !(same || up || down || pairs)
}

impl Auth {
    pub async fn security_status(&self, user_id: Uuid) -> Result<SecurityStatus, BankError> {
        let row = sqlx::query("SELECT totp_enabled, mpin_hash IS NOT NULL AS mpin_set FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::Unauthenticated)?;
        let left: i64 =
            sqlx::query_scalar("SELECT count(*) FROM recovery_codes WHERE user_id = $1 AND used_at IS NULL")
                .bind(user_id)
                .fetch_one(&self.pool)
                .await?;
        Ok(SecurityStatus {
            two_factor_enabled: row.try_get("totp_enabled")?,
            mpin_set: row.try_get("mpin_set")?,
            recovery_codes_left: left,
        })
    }

    // ---------- two-factor ----------

    /// What goes into the `totp_secret` column: locked text when a key is set, otherwise the plain secret.
    fn lock_secret(&self, user_id: Uuid, plain: &str) -> String {
        match &self.secrets {
            Some(b) => b.seal(user_id.as_bytes(), plain),
            None => plain.to_string(),
        }
    }

    /// The reverse. Older plain secrets still work (so turning the key on does not lock anyone out), but a locked
    /// secret without the key, or with the wrong one, is an internal error: it must never be guessed around.
    fn unlock_secret(&self, user_id: Uuid, stored: &str) -> Result<String, BankError> {
        if !crate::secretbox::is_locked(stored) {
            return Ok(stored.to_string());
        }
        match &self.secrets {
            Some(b) => b.open(user_id.as_bytes(), stored).ok_or_else(|| {
                tracing::error!(
                    "a two-factor secret could not be unlocked: wrong SECRET_ENCRYPTION_KEY, or damaged data"
                );
                BankError::Internal
            }),
            None => {
                tracing::error!("a two-factor secret is locked but SECRET_ENCRYPTION_KEY is not set");
                Err(BankError::Internal)
            }
        }
    }

    /// Once a key is set, quietly lock any plain secret, and re-lock any secret that an old key or the old format
    /// locked, the next time it is used. Failure here changes nothing (the old text still opens).
    async fn refresh_secret(&self, user_id: Uuid, stored: &str, plain: &str) {
        let Some(secrets) = &self.secrets else { return };
        if secrets.is_current(stored) {
            return;
        }
        let _ = sqlx::query("UPDATE users SET totp_secret = $3 WHERE id = $1 AND totp_secret = $2")
            .bind(user_id)
            .bind(stored)
            .bind(self.lock_secret(user_id, plain))
            .execute(&self.pool)
            .await;
    }

    /// Re-lock EVERY two-factor secret with the current key (used by `bank_backend rotate-secrets`). Returns how many
    /// were re-locked, how many were already current, and how many could not be opened (wrong or missing old key).
    pub async fn rotate_two_factor_secrets(&self) -> Result<(u64, u64, u64), BankError> {
        let Some(secrets) = &self.secrets else { return Err(BankError::Internal) };
        let rows = sqlx::query("SELECT id, totp_secret FROM users WHERE totp_secret IS NOT NULL")
            .fetch_all(&self.pool)
            .await?;
        let (mut rotated, mut current, mut failed) = (0u64, 0u64, 0u64);
        for row in rows {
            let id: Uuid = row.try_get("id")?;
            let stored: String = row.try_get("totp_secret")?;
            if secrets.is_current(&stored) {
                current += 1;
                continue;
            }
            match self.unlock_secret(id, &stored) {
                Ok(plain) => {
                    let moved = sqlx::query("UPDATE users SET totp_secret = $3 WHERE id = $1 AND totp_secret = $2")
                        .bind(id)
                        .bind(&stored)
                        .bind(self.lock_secret(id, &plain))
                        .execute(&self.pool)
                        .await?;
                    rotated += moved.rows_affected();
                }
                Err(_) => failed += 1,
            }
        }
        Ok((rotated, current, failed))
    }

    /// Step 1: make a secret. Nothing changes for sign-in until the first code is confirmed.
    pub async fn two_factor_setup(&self, user_id: Uuid) -> Result<TwoFactorSetup, BankError> {
        let row = sqlx::query("SELECT email, totp_enabled FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::Unauthenticated)?;
        if row.try_get::<bool, _>("totp_enabled")? {
            return Err(BankError::TwoFactorAlreadyOn);
        }
        let email: String = row.try_get("email")?;
        let mut bytes = [0u8; 20];
        OsRng.fill_bytes(&mut bytes);
        let secret = base32_encode(&bytes);
        sqlx::query("UPDATE users SET totp_secret = $2 WHERE id = $1")
            .bind(user_id)
            .bind(self.lock_secret(user_id, &secret))
            .execute(&self.pool)
            .await?;
        let otpauth_uri = format!(
            "otpauth://totp/{ISSUER}:{}?secret={secret}&issuer={ISSUER}&algorithm=SHA1&digits=6&period=30",
            percent(&email)
        );
        Ok(TwoFactorSetup { secret, otpauth_uri })
    }

    /// Step 2: prove the app works by typing a code. Returns the recovery codes (shown once).
    pub async fn two_factor_enable(&self, user_id: Uuid, code: &str, now: u64) -> Result<Vec<String>, BankError> {
        let row = sqlx::query("SELECT totp_secret, totp_enabled FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::Unauthenticated)?;
        if row.try_get::<bool, _>("totp_enabled")? {
            return Err(BankError::TwoFactorAlreadyOn);
        }
        let stored: String = row.try_get::<Option<String>, _>("totp_secret")?.ok_or(BankError::TwoFactorNotSetUp)?;
        let secret = self.unlock_secret(user_id, &stored)?;
        let bytes = base32_decode(&secret).ok_or(BankError::Internal)?;
        let step = match_step(&bytes, code, now).ok_or(BankError::InvalidCode)?;

        let codes: Vec<String> = (0..RECOVERY_CODES).map(|_| new_recovery_code()).collect();
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE users SET totp_enabled = true, totp_last_step = $2 WHERE id = $1")
            .bind(user_id)
            .bind(step as i64)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM recovery_codes WHERE user_id = $1").bind(user_id).execute(&mut *tx).await?;
        for c in &codes {
            sqlx::query("INSERT INTO recovery_codes (user_id, code_hash) VALUES ($1, $2)")
                .bind(user_id)
                .bind(code_hash(c))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(codes)
    }

    /// Turning it off needs the password AND a current code (or a recovery code).
    pub async fn two_factor_disable(
        &self,
        user_id: Uuid,
        password: &str,
        code: &str,
        now: u64,
    ) -> Result<(), BankError> {
        self.check_password(user_id, password).await?;
        if !self.check_second_factor(user_id, code, now).await? {
            return Err(BankError::InvalidCode);
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE users SET totp_enabled = false, totp_secret = NULL, totp_last_step = 0 WHERE id = $1")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM recovery_codes WHERE user_id = $1").bind(user_id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn start_challenge(&self, user_id: Uuid, now: u64) -> Result<LoginOutcome, BankError> {
        sqlx::query("DELETE FROM mfa_challenges WHERE expires_at < $1").bind(now as i64).execute(&self.pool).await?;
        let token = new_token();
        sqlx::query("INSERT INTO mfa_challenges (token_hash, user_id, expires_at) VALUES ($1, $2, $3)")
            .bind(token_hash(&token))
            .bind(user_id)
            .bind((now + CHALLENGE_SECS) as i64)
            .execute(&self.pool)
            .await?;
        Ok(LoginOutcome::Mfa { mfa_required: true, mfa_token: token })
    }

    /// Finish a sign-in that needed a code. Five wrong codes kill the challenge (sign in again with the password).
    pub async fn login_two_factor(&self, mfa_token: &str, code: &str, now: u64) -> Result<LoginResult, BankError> {
        let hash = token_hash(mfa_token);
        let row = sqlx::query("SELECT user_id, failures FROM mfa_challenges WHERE token_hash = $1 AND expires_at > $2")
            .bind(&hash)
            .bind(now as i64)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::InvalidCode)?;
        let user_id: Uuid = row.try_get("user_id")?;
        let failures: i32 = row.try_get("failures")?;
        if failures >= CHALLENGE_MAX_FAILURES {
            return Err(BankError::TooManyAttempts);
        }
        if !self.check_second_factor(user_id, code, now).await? {
            let failed: i32 = sqlx::query_scalar(
                "UPDATE mfa_challenges SET failures = failures + 1 WHERE token_hash = $1 RETURNING failures",
            )
            .bind(&hash)
            .fetch_one(&self.pool)
            .await?;
            if failed >= CHALLENGE_MAX_FAILURES {
                sqlx::query("DELETE FROM mfa_challenges WHERE token_hash = $1").bind(&hash).execute(&self.pool).await?;
                return Err(BankError::TooManyAttempts);
            }
            return Err(BankError::InvalidCode);
        }
        sqlx::query("DELETE FROM mfa_challenges WHERE token_hash = $1").bind(&hash).execute(&self.pool).await?;
        self.start_session(user_id, now).await
    }

    /// A current authenticator code (each works once) or an unused recovery code.
    async fn check_second_factor(&self, user_id: Uuid, code: &str, now: u64) -> Result<bool, BankError> {
        let secret: Option<String> = sqlx::query_scalar("SELECT totp_secret FROM users WHERE id = $1 AND totp_enabled")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .flatten();
        let Some(stored) = secret else { return Ok(false) };
        let secret = self.unlock_secret(user_id, &stored)?;
        self.refresh_secret(user_id, &stored, &secret).await;
        let bytes = base32_decode(&secret).ok_or(BankError::Internal)?;
        if let Some(step) = match_step(&bytes, code, now) {
            // Accept a step only if it is newer than the last one used.
            let moved = sqlx::query("UPDATE users SET totp_last_step = $2 WHERE id = $1 AND totp_last_step < $2")
                .bind(user_id)
                .bind(step as i64)
                .execute(&self.pool)
                .await?;
            return Ok(moved.rows_affected() == 1);
        }
        let used = sqlx::query(
            "UPDATE recovery_codes SET used_at = $3 WHERE user_id = $1 AND code_hash = $2 AND used_at IS NULL",
        )
        .bind(user_id)
        .bind(code_hash(code))
        .bind(now as i64)
        .execute(&self.pool)
        .await?;
        Ok(used.rows_affected() == 1)
    }

    async fn check_password(&self, user_id: Uuid, password: &str) -> Result<(), BankError> {
        let hash: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::Unauthenticated)?;
        let password = password.to_string();
        let ok = tokio::task::spawn_blocking(move || verify_password(&password, &hash))
            .await
            .map_err(|_| BankError::Internal)?;
        if ok {
            Ok(())
        } else {
            Err(BankError::InvalidCredentials)
        }
    }

    // ---------- MPIN ----------

    /// Set or change the MPIN. Needs the account password.
    pub async fn set_mpin(&self, user_id: Uuid, password: &str, mpin: &str) -> Result<(), BankError> {
        self.check_password(user_id, password).await?;
        if !mpin_is_acceptable(mpin) {
            return Err(BankError::WeakMpin);
        }
        let mpin = mpin.to_string();
        let hash =
            tokio::task::spawn_blocking(move || hash_password(&mpin)).await.map_err(|_| BankError::Internal)??;
        sqlx::query("UPDATE users SET mpin_hash = $2, mpin_failures = 0, mpin_locked_until = 0 WHERE id = $1")
            .bind(user_id)
            .bind(hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Check an MPIN, counting wrong tries. Used to unlock the app and (via [`Auth::require_mpin`]) to send money.
    pub async fn verify_mpin(&self, user_id: Uuid, mpin: &str, now: u64) -> Result<(), BankError> {
        let row = sqlx::query("SELECT mpin_hash, mpin_failures, mpin_locked_until FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::Unauthenticated)?;
        let Some(hash) = row.try_get::<Option<String>, _>("mpin_hash")? else { return Err(BankError::MpinRequired) };
        if (row.try_get::<i64, _>("mpin_locked_until")? as u64) > now {
            return Err(BankError::MpinLocked);
        }
        let mpin = mpin.to_string();
        let ok = tokio::task::spawn_blocking(move || verify_password(&mpin, &hash))
            .await
            .map_err(|_| BankError::Internal)?;
        if ok {
            sqlx::query("UPDATE users SET mpin_failures = 0 WHERE id = $1").bind(user_id).execute(&self.pool).await?;
            return Ok(());
        }
        let failures: i32 = sqlx::query_scalar(
            "UPDATE users SET mpin_failures = mpin_failures + 1 WHERE id = $1 RETURNING mpin_failures",
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await?;
        if failures >= MPIN_MAX_FAILURES {
            sqlx::query("UPDATE users SET mpin_failures = 0, mpin_locked_until = $2 WHERE id = $1")
                .bind(user_id)
                .bind((now + MPIN_LOCK_SECS) as i64)
                .execute(&self.pool)
                .await?;
            return Err(BankError::MpinLocked);
        }
        Err(BankError::WrongMpin)
    }

    /// For actions that move money: fine if no MPIN is set, otherwise the right one must be sent.
    pub async fn require_mpin(&self, user_id: Uuid, mpin: Option<&str>, now: u64) -> Result<(), BankError> {
        let set: bool = sqlx::query_scalar("SELECT mpin_hash IS NOT NULL FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(BankError::Unauthenticated)?;
        if !set {
            return Ok(());
        }
        match mpin {
            Some(m) => self.verify_mpin(user_id, m, now).await,
            None => Err(BankError::MpinRequired),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::PgPool;

    const NOW: u64 = 1_700_000_000;
    const PASSWORD: &str = "correct horse battery";

    #[test]
    fn matches_the_rfc_6238_test_vectors() {
        // RFC 6238 appendix B, SHA-1, secret "12345678901234567890", 8 digits.
        let secret = b"12345678901234567890";
        for (time, expected) in [
            (59u64, "94287082"),
            (1111111109, "07081804"),
            (1111111111, "14050471"),
            (1234567890, "89005924"),
            (2000000000, "69279037"),
        ] {
            assert_eq!(totp_code(secret, time / 30, 8), expected, "t={time}");
        }
    }

    #[test]
    fn base32_round_trips() {
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32_decode("MZXW6YTBOI").unwrap(), b"foobar");
        assert_eq!(base32_decode("mzxw 6ytb oi").unwrap(), b"foobar", "case and spaces are forgiven");
        assert!(base32_decode("not base32!").is_none());
        let bytes: Vec<u8> = (0..20).collect();
        assert_eq!(base32_decode(&base32_encode(&bytes)).unwrap(), bytes);
    }

    #[test]
    fn codes_allow_one_step_of_clock_drift_and_nothing_else() {
        let secret = b"12345678901234567890";
        let step = NOW / 30;
        for s in [step - 1, step, step + 1] {
            assert_eq!(match_step(secret, &totp_code(secret, s, 6), NOW), Some(s));
        }
        assert_eq!(match_step(secret, &totp_code(secret, step + 2, 6), NOW), None);
        assert_eq!(match_step(secret, &totp_code(secret, step - 2, 6), NOW), None);
        for bad in ["", "12345", "1234567", "12345a", "      "] {
            assert_eq!(match_step(secret, bad, NOW), None, "{bad:?}");
        }
    }

    #[test]
    fn easy_mpins_are_refused() {
        for bad in ["123456", "654321", "000000", "111111", "121212", "12345", "1234567", "12a456", ""] {
            assert!(!mpin_is_acceptable(bad), "{bad}");
        }
        for good in ["482915", "100234", "908172"] {
            assert!(mpin_is_acceptable(good), "{good}");
        }
    }

    async fn user(auth: &Auth) -> Uuid {
        auth.register("a@example.com", PASSWORD, NOW).await.unwrap().id
    }

    async fn current_code(auth: &Auth, id: Uuid, now: u64) -> String {
        let secret: String = sqlx::query_scalar("SELECT totp_secret FROM users WHERE id = $1")
            .bind(id)
            .fetch_one(&auth.pool)
            .await
            .unwrap();
        totp_code(&base32_decode(&secret).unwrap(), now / 30, 6)
    }

    #[sqlx::test]
    async fn two_factor_full_flow_setup_login_and_one_time_codes(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        let id = user(&auth).await;
        let setup = auth.two_factor_setup(id).await.unwrap();
        assert!(setup.otpauth_uri.starts_with("otpauth://totp/InfinityRail:a%40example.com?secret="));
        assert_eq!(auth.two_factor_enable(id, "000000", NOW).await.unwrap_err(), BankError::InvalidCode);
        assert!(!auth.security_status(id).await.unwrap().two_factor_enabled, "a wrong code changes nothing");

        let codes = auth.two_factor_enable(id, &current_code(&auth, id, NOW).await, NOW).await.unwrap();
        assert_eq!(codes.len(), 10);
        assert!(auth.security_status(id).await.unwrap().two_factor_enabled);
        assert_eq!(auth.two_factor_setup(id).await.unwrap_err(), BankError::TwoFactorAlreadyOn);

        // Password alone no longer gives a session.
        assert_eq!(auth.login("a@example.com", PASSWORD, NOW + 100).await.unwrap_err(), BankError::MfaRequired);
        let LoginOutcome::Mfa { mfa_token, .. } = auth.login_step("a@example.com", PASSWORD, NOW + 100).await.unwrap()
        else {
            panic!("expected a challenge")
        };

        // The code used to enable it is in the past step, so it cannot be replayed to sign in.
        let replay = current_code(&auth, id, NOW).await;
        assert_eq!(auth.login_two_factor(&mfa_token, &replay, NOW + 5).await.unwrap_err(), BankError::InvalidCode);
        let fresh = current_code(&auth, id, NOW + 100).await;
        let session = auth.login_two_factor(&mfa_token, &fresh, NOW + 100).await.unwrap();
        assert_eq!(auth.authenticate(&session.token, NOW + 101).await.unwrap(), id);
        // The challenge is single-use, and so is the code.
        assert_eq!(auth.login_two_factor(&mfa_token, &fresh, NOW + 101).await.unwrap_err(), BankError::InvalidCode);
        let LoginOutcome::Mfa { mfa_token: second, .. } =
            auth.login_step("a@example.com", PASSWORD, NOW + 101).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(
            auth.login_two_factor(&second, &fresh, NOW + 101).await.unwrap_err(),
            BankError::InvalidCode,
            "same 30-second code twice"
        );
    }

    const TEST_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    async fn stored_secret(auth: &Auth, id: Uuid) -> String {
        sqlx::query_scalar("SELECT totp_secret FROM users WHERE id = $1").bind(id).fetch_one(&auth.pool).await.unwrap()
    }

    #[sqlx::test]
    async fn two_factor_secrets_are_locked_in_the_database_and_still_work(pool: PgPool) {
        let auth = Auth::new(pool).unwrap().with_secret_box(crate::secretbox::SecretBox::from_hex(TEST_KEY).unwrap());
        let id = user(&auth).await;
        let setup = auth.two_factor_setup(id).await.unwrap();
        let in_db = stored_secret(&auth, id).await;
        assert!(in_db.starts_with("enc2:"), "the column holds locked text");
        assert!(!in_db.contains(&setup.secret), "the real secret is not in the database");

        // The person's authenticator app knows the real secret, so it makes the right code.
        let code = totp_code(&base32_decode(&setup.secret).unwrap(), NOW / 30, 6);
        auth.two_factor_enable(id, &code, NOW).await.unwrap();
        let LoginOutcome::Mfa { mfa_token, .. } = auth.login_step("a@example.com", PASSWORD, NOW + 100).await.unwrap()
        else {
            panic!("expected a challenge")
        };
        let fresh = totp_code(&base32_decode(&setup.secret).unwrap(), (NOW + 100) / 30, 6);
        let session = auth.login_two_factor(&mfa_token, &fresh, NOW + 100).await.unwrap();
        assert_eq!(auth.authenticate(&session.token, NOW + 101).await.unwrap(), id);
    }

    #[sqlx::test]
    async fn turning_the_key_on_does_not_lock_out_existing_people_and_upgrades_their_secret(pool: PgPool) {
        // Two-factor set up BEFORE a key existed: the secret is plain text.
        let plain_auth = Auth::new(pool.clone()).unwrap();
        let id = user(&plain_auth).await;
        let setup = plain_auth.two_factor_setup(id).await.unwrap();
        let code = totp_code(&base32_decode(&setup.secret).unwrap(), NOW / 30, 6);
        plain_auth.two_factor_enable(id, &code, NOW).await.unwrap();
        assert_eq!(stored_secret(&plain_auth, id).await, setup.secret);

        // Now the key is turned on. The person still signs in, and the secret is locked as a side effect.
        let auth = Auth::new(pool).unwrap().with_secret_box(crate::secretbox::SecretBox::from_hex(TEST_KEY).unwrap());
        let LoginOutcome::Mfa { mfa_token, .. } = auth.login_step("a@example.com", PASSWORD, NOW + 100).await.unwrap()
        else {
            panic!("expected a challenge")
        };
        let fresh = totp_code(&base32_decode(&setup.secret).unwrap(), (NOW + 100) / 30, 6);
        auth.login_two_factor(&mfa_token, &fresh, NOW + 100).await.unwrap();
        assert!(stored_secret(&auth, id).await.starts_with("enc2:"), "upgraded after use");
    }

    #[sqlx::test]
    async fn rotating_the_key_relocks_every_secret_and_nobody_is_locked_out(pool: PgPool) {
        use crate::secretbox::SecretBox;
        let old_key = TEST_KEY;
        let new_key = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";
        let old = Auth::new(pool.clone()).unwrap().with_secret_box(SecretBox::from_hex(old_key).unwrap());
        let id = user(&old).await;
        let setup = old.two_factor_setup(id).await.unwrap();
        let code = totp_code(&base32_decode(&setup.secret).unwrap(), NOW / 30, 6);
        old.two_factor_enable(id, &code, NOW).await.unwrap();
        let before = stored_secret(&old, id).await;

        // New key current, old key kept only to unlock. Sign-in still works.
        let rotating =
            Auth::new(pool.clone()).unwrap().with_secret_box(SecretBox::with_previous(new_key, &[old_key]).unwrap());
        let LoginOutcome::Mfa { mfa_token, .. } =
            rotating.login_step("a@example.com", PASSWORD, NOW + 100).await.unwrap()
        else {
            panic!()
        };
        let fresh = totp_code(&base32_decode(&setup.secret).unwrap(), (NOW + 100) / 30, 6);
        rotating.login_two_factor(&mfa_token, &fresh, NOW + 100).await.unwrap();
        let after_use = stored_secret(&rotating, id).await;
        assert_ne!(before, after_use, "re-locked with the new key as a side effect of signing in");

        // The bulk command finds nothing left to do, and the old key can now be dropped.
        assert_eq!(rotating.rotate_two_factor_secrets().await.unwrap(), (0, 1, 0));
        let finished = Auth::new(pool.clone()).unwrap().with_secret_box(SecretBox::from_hex(new_key).unwrap());
        let LoginOutcome::Mfa { mfa_token, .. } =
            finished.login_step("a@example.com", PASSWORD, NOW + 200).await.unwrap()
        else {
            panic!()
        };
        let again = totp_code(&base32_decode(&setup.secret).unwrap(), (NOW + 200) / 30, 6);
        finished.login_two_factor(&mfa_token, &again, NOW + 200).await.unwrap();
    }

    #[sqlx::test]
    async fn the_rotate_command_relocks_secrets_that_were_not_used_and_counts_the_unopenable(pool: PgPool) {
        use crate::secretbox::SecretBox;
        let old_key = TEST_KEY;
        let new_key = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";
        let old = Auth::new(pool.clone()).unwrap().with_secret_box(SecretBox::from_hex(old_key).unwrap());
        let id = user(&old).await;
        old.two_factor_setup(id).await.unwrap(); // a locked secret nobody has signed in with since

        let rotating =
            Auth::new(pool.clone()).unwrap().with_secret_box(SecretBox::with_previous(new_key, &[old_key]).unwrap());
        assert_eq!(rotating.rotate_two_factor_secrets().await.unwrap(), (1, 0, 0));
        assert_eq!(
            rotating.rotate_two_factor_secrets().await.unwrap(),
            (0, 1, 0),
            "running it twice does nothing more"
        );

        // A box that has neither key reports the secret as unopenable instead of touching it.
        let stranger =
            Auth::new(pool).unwrap().with_secret_box(SecretBox::from_hex(&TEST_KEY.replace('0', "2")).unwrap());
        assert_eq!(stranger.rotate_two_factor_secrets().await.unwrap(), (0, 0, 1));
    }

    #[sqlx::test]
    async fn a_locked_secret_is_never_guessed_without_the_right_key(pool: PgPool) {
        let auth =
            Auth::new(pool.clone()).unwrap().with_secret_box(crate::secretbox::SecretBox::from_hex(TEST_KEY).unwrap());
        let id = user(&auth).await;
        let setup = auth.two_factor_setup(id).await.unwrap();
        let code = totp_code(&base32_decode(&setup.secret).unwrap(), NOW / 30, 6);
        auth.two_factor_enable(id, &code, NOW).await.unwrap();

        // No key at all, or a different key: sign-in fails with an internal error rather than accepting anything.
        for wrong in [
            Auth::new(pool.clone()).unwrap(),
            Auth::new(pool.clone())
                .unwrap()
                .with_secret_box(crate::secretbox::SecretBox::from_hex(&TEST_KEY.replace('0', "2")).unwrap()),
        ] {
            let LoginOutcome::Mfa { mfa_token, .. } =
                wrong.login_step("a@example.com", PASSWORD, NOW + 100).await.unwrap()
            else {
                panic!()
            };
            let fresh = totp_code(&base32_decode(&setup.secret).unwrap(), (NOW + 100) / 30, 6);
            assert_eq!(wrong.login_two_factor(&mfa_token, &fresh, NOW + 100).await.unwrap_err(), BankError::Internal);
        }
    }

    #[sqlx::test]
    async fn recovery_codes_work_once_and_a_challenge_expires_or_locks(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        let id = user(&auth).await;
        auth.two_factor_setup(id).await.unwrap();
        let codes = auth.two_factor_enable(id, &current_code(&auth, id, NOW).await, NOW).await.unwrap();

        let LoginOutcome::Mfa { mfa_token, .. } = auth.login_step("a@example.com", PASSWORD, NOW + 100).await.unwrap()
        else {
            panic!()
        };
        assert!(auth.login_two_factor(&mfa_token, &codes[0], NOW + 100).await.is_ok());
        let LoginOutcome::Mfa { mfa_token, .. } = auth.login_step("a@example.com", PASSWORD, NOW + 101).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(
            auth.login_two_factor(&mfa_token, &codes[0], NOW + 101).await.unwrap_err(),
            BankError::InvalidCode,
            "used already"
        );
        assert_eq!(auth.security_status(id).await.unwrap().recovery_codes_left, 9);

        // Five wrong codes end the challenge, even if the sixth would have been right.
        for _ in 0..3 {
            assert_eq!(
                auth.login_two_factor(&mfa_token, "111111", NOW + 102).await.unwrap_err(),
                BankError::InvalidCode
            );
        }
        assert_eq!(
            auth.login_two_factor(&mfa_token, "111111", NOW + 102).await.unwrap_err(),
            BankError::TooManyAttempts
        );
        assert_eq!(auth.login_two_factor(&mfa_token, &codes[1], NOW + 102).await.unwrap_err(), BankError::InvalidCode);

        // A challenge also expires after 5 minutes.
        let LoginOutcome::Mfa { mfa_token, .. } = auth.login_step("a@example.com", PASSWORD, NOW + 200).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(
            auth.login_two_factor(&mfa_token, &codes[2], NOW + 200 + CHALLENGE_SECS).await.unwrap_err(),
            BankError::InvalidCode
        );
    }

    #[sqlx::test]
    async fn turning_two_factor_off_needs_password_and_a_code(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        let id = user(&auth).await;
        auth.two_factor_setup(id).await.unwrap();
        auth.two_factor_enable(id, &current_code(&auth, id, NOW).await, NOW).await.unwrap();
        let later = NOW + 300;
        let code = current_code(&auth, id, later).await;
        assert_eq!(
            auth.two_factor_disable(id, "wrong password!!", &code, later).await.unwrap_err(),
            BankError::InvalidCredentials
        );
        assert_eq!(auth.two_factor_disable(id, PASSWORD, "000000", later).await.unwrap_err(), BankError::InvalidCode);
        auth.two_factor_disable(id, PASSWORD, &code, later).await.unwrap();
        assert!(!auth.security_status(id).await.unwrap().two_factor_enabled);
        assert!(auth.login("a@example.com", PASSWORD, later + 1).await.is_ok());
    }

    #[sqlx::test]
    async fn mpin_is_optional_then_required_then_locks_after_five_wrong_tries(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        let id = user(&auth).await;
        assert!(auth.require_mpin(id, None, NOW).await.is_ok(), "no MPIN set: nothing to ask");
        assert_eq!(auth.set_mpin(id, "wrong password!!", "482915").await.unwrap_err(), BankError::InvalidCredentials);
        assert_eq!(auth.set_mpin(id, PASSWORD, "123456").await.unwrap_err(), BankError::WeakMpin);
        auth.set_mpin(id, PASSWORD, "482915").await.unwrap();
        assert!(auth.security_status(id).await.unwrap().mpin_set);

        assert_eq!(auth.require_mpin(id, None, NOW).await.unwrap_err(), BankError::MpinRequired);
        assert!(auth.require_mpin(id, Some("482915"), NOW).await.is_ok());
        for _ in 0..4 {
            assert_eq!(auth.require_mpin(id, Some("000111"), NOW).await.unwrap_err(), BankError::WrongMpin);
        }
        assert_eq!(auth.require_mpin(id, Some("000111"), NOW).await.unwrap_err(), BankError::MpinLocked);
        assert_eq!(
            auth.require_mpin(id, Some("482915"), NOW + 60).await.unwrap_err(),
            BankError::MpinLocked,
            "even the right one"
        );
        assert!(auth.require_mpin(id, Some("482915"), NOW + MPIN_LOCK_SECS + 1).await.is_ok());
        // A right MPIN resets the count.
        auth.require_mpin(id, Some("111222"), NOW + MPIN_LOCK_SECS + 2).await.unwrap_err();
        auth.require_mpin(id, Some("482915"), NOW + MPIN_LOCK_SECS + 3).await.unwrap();
        for _ in 0..4 {
            auth.require_mpin(id, Some("111222"), NOW + MPIN_LOCK_SECS + 4).await.unwrap_err();
        }
        assert_eq!(auth.require_mpin(id, Some("482915"), NOW + MPIN_LOCK_SECS + 5).await, Ok(()));
    }

    #[sqlx::test]
    async fn logout_all_ends_every_session(pool: PgPool) {
        let auth = Auth::new(pool).unwrap();
        let id = user(&auth).await;
        let a = auth.login("a@example.com", PASSWORD, NOW).await.unwrap();
        let b = auth.login("a@example.com", PASSWORD, NOW).await.unwrap();
        auth.logout_all(id).await.unwrap();
        for t in [a.token, b.token] {
            assert_eq!(auth.authenticate(&t, NOW + 1).await.unwrap_err(), BankError::Unauthenticated);
        }
    }
}
