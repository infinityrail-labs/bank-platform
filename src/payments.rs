//! UPI payment sessions, stored in PostgreSQL.
//!
//! Flow:
//!   1. A customer asks for a session ("collect 499.00 INR into my account").
//!   2. We return a `upi://pay` link and QR code. The payer pays in any UPI app.
//!   3. The bank (or a licensed payment provider) sends us a SIGNED confirmation
//!      with the bank reference number (UTR). Only then do we credit the account.
//!
//! Safety rules, all enforced in `confirm` inside ONE database transaction:
//!   - the amount must match the session exactly,
//!   - the session must still be pending (a payment that arrives AFTER the five minutes are up
//!     is still credited, because the customer really paid; it is flagged `paid_late`),
//!   - each UTR can be used once (the database enforces it with a UNIQUE index),
//!   - the same confirmation sent again is accepted harmlessly (idempotent).
//!
//! No money is ever lost in limbo: a validly signed confirmation that cannot be matched
//! (wrong amount, unknown session, bank reference already used) is saved in
//! `unmatched_confirmations` for an administrator to credit or dismiss.

use serde::Serialize;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::bank::{deposit_in, now_secs, Bank};
use crate::errors::{is_unique_violation, BankError};
use crate::models::Cents;
use crate::review::ReviewItem;
use crate::upi;

/// How long a payer has to pay.
const SESSION_LIFETIME_SECS: u64 = 5 * 60;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Pending,
    Paid,
    Expired,
}

#[derive(Debug, Clone, Serialize)]
pub struct PaymentSession {
    pub id: Uuid,
    /// The account that is credited when payment is confirmed.
    pub account_id: Uuid,
    pub amount_minor: Cents,
    pub currency: String,
    pub status: SessionStatus,
    pub upi_uri: String,
    pub created_at: u64,
    pub expires_at: u64,
    /// Bank reference number, set once paid.
    pub utr: Option<String>,
    /// True when the payment arrived after the session's deadline.
    pub paid_late: bool,
}

impl PaymentSession {
    /// Pending sessions past their deadline are shown as expired.
    fn shown_as_of(mut self, now: u64) -> PaymentSession {
        if self.status == SessionStatus::Pending && now >= self.expires_at {
            self.status = SessionStatus::Expired;
        }
        self
    }
}

const SESSION_COLS: &str =
    "id, account_id, amount_minor, currency, status, upi_uri, created_at, expires_at, utr, paid_late";

fn session_from_row(r: &PgRow) -> Result<PaymentSession, sqlx::Error> {
    let status: String = r.try_get("status")?;
    Ok(PaymentSession {
        id: r.try_get("id")?,
        account_id: r.try_get("account_id")?,
        amount_minor: r.try_get("amount_minor")?,
        currency: r.try_get("currency")?,
        status: match status.as_str() {
            "pending" => SessionStatus::Pending,
            "paid" => SessionStatus::Paid,
            _ => return Err(sqlx::Error::Decode("unknown payment status".into())),
        },
        upi_uri: r.try_get("upi_uri")?,
        created_at: r.try_get::<i64, _>("created_at")? as u64,
        expires_at: r.try_get::<i64, _>("expires_at")? as u64,
        utr: r.try_get("utr")?,
        paid_late: r.try_get("paid_late")?,
    })
}

#[derive(Clone)]
pub struct Payments {
    pool: PgPool,
    bank: Bank,
    vpa: String,
    merchant_name: String,
}

impl Payments {
    pub fn new(pool: PgPool, bank: Bank, vpa: &str, merchant_name: &str) -> Result<Self, BankError> {
        upi::validate_vpa(vpa)?;
        Ok(Payments { pool, bank, vpa: vpa.to_string(), merchant_name: merchant_name.to_string() })
    }

    /// Start a payment into one of the customer's own INR accounts.
    pub async fn create(
        &self,
        user_id: Uuid,
        account_id: Uuid,
        amount: Cents,
        now: u64,
    ) -> Result<PaymentSession, BankError> {
        if amount <= 0 {
            return Err(BankError::InvalidAmount);
        }
        let account = self.bank.get_account_for(user_id, account_id).await?;
        if account.currency != "INR" {
            return Err(BankError::UpiRequiresInr);
        }
        let id = Uuid::new_v4();
        let session = PaymentSession {
            id,
            account_id,
            amount_minor: amount,
            currency: "INR".to_string(),
            status: SessionStatus::Pending,
            upi_uri: upi::build_uri(&self.vpa, &self.merchant_name, amount, "Payment", &id.to_string()),
            created_at: now,
            expires_at: now + SESSION_LIFETIME_SECS,
            utr: None,
            paid_late: false,
        };
        sqlx::query(
            "INSERT INTO payment_sessions (id, account_id, amount_minor, currency, status, upi_uri, created_at, expires_at)
             VALUES ($1, $2, $3, 'INR', 'pending', $4, $5, $6)",
        )
        .bind(id)
        .bind(account_id)
        .bind(amount)
        .bind(&session.upi_uri)
        .bind(now as i64)
        .bind(session.expires_at as i64)
        .execute(&self.pool)
        .await?;
        Ok(session)
    }

    pub async fn get(&self, id: Uuid, now: u64) -> Result<PaymentSession, BankError> {
        let row =
            sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {SESSION_COLS} FROM payment_sessions WHERE id = $1")))
                .bind(id)
                .fetch_optional(&self.pool)
                .await?
                .ok_or(BankError::SessionNotFound)?;
        Ok(session_from_row(&row)?.shown_as_of(now))
    }

    /// Called when a TRUSTED, signature-checked confirmation arrives.
    pub async fn confirm(&self, id: Uuid, utr: &str, amount: Cents, now: u64) -> Result<PaymentSession, BankError> {
        // A UPI bank reference (RRN) is 12 digits.
        if utr.len() != 12 || !utr.chars().all(|c| c.is_ascii_digit()) {
            return Err(BankError::InvalidUtr);
        }
        let mut tx = self.pool.begin().await?;

        // Lock the session so two confirmations cannot run at once.
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SESSION_COLS} FROM payment_sessions WHERE id = $1 FOR UPDATE"
        )))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(BankError::SessionNotFound)?;
        let session = session_from_row(&row)?;

        // Same confirmation delivered again: answer the same, change nothing.
        if session.status == SessionStatus::Paid && session.utr.as_deref() == Some(utr) {
            return Ok(session);
        }
        if session.status != SessionStatus::Pending {
            return Err(BankError::SessionNotPending);
        }
        let late = now >= session.expires_at;
        if amount != session.amount_minor {
            return Err(BankError::AmountMismatch);
        }

        // Is this bank reference already used by another session?
        let used: Option<Uuid> = sqlx::query_scalar("SELECT id FROM payment_sessions WHERE utr = $1")
            .bind(utr)
            .fetch_optional(&mut *tx)
            .await?;
        if used.is_some() {
            return Err(BankError::DuplicateUtr);
        }

        // Credit the account and mark the session paid, together or not at all.
        deposit_in(&mut tx, session.account_id, amount).await?;
        let marked = sqlx::query("UPDATE payment_sessions SET status = 'paid', utr = $1, paid_late = $2 WHERE id = $3")
            .bind(utr)
            .bind(late)
            .bind(id)
            .execute(&mut *tx)
            .await;
        match marked {
            Ok(_) => {}
            // Lost a race with another session using the same UTR.
            Err(e) if is_unique_violation(&e) => return Err(BankError::DuplicateUtr),
            Err(e) => return Err(e.into()),
        }
        tx.commit().await?;

        let mut paid = session;
        paid.status = SessionStatus::Paid;
        paid.utr = Some(utr.to_string());
        paid.paid_late = late;
        Ok(paid)
    }

    /// Save a signed confirmation we could not match to a session, so the money is never lost.
    pub async fn record_unmatched(
        &self,
        session_id: Uuid,
        utr: &str,
        amount: Cents,
        reason: &str,
    ) -> Result<(), BankError> {
        if amount <= 0 {
            return Err(BankError::InvalidAmount);
        }
        let now = now_secs() as i64;
        sqlx::query(
            "INSERT INTO unmatched_confirmations (id, session_id, utr, amount_minor, reason, status, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, 'open', $6, $6) ON CONFLICT (utr) DO NOTHING",
        )
        .bind(Uuid::new_v4())
        .bind(session_id)
        .bind(utr)
        .bind(amount)
        .bind(reason)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Confirmations waiting for a person.
    pub async fn unmatched_items(&self) -> Result<Vec<ReviewItem>, BankError> {
        let rows = sqlx::query(
            "SELECT id, utr, amount_minor, reason FROM unmatched_confirmations WHERE status = 'open' ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(ReviewItem {
                kind: "upi_confirmation",
                id: row.try_get("id")?,
                provider_id: Some(row.try_get("utr")?),
                amount_minor: row.try_get("amount_minor")?,
                currency: "INR".into(),
                reason: row.try_get("reason")?,
            });
        }
        Ok(out)
    }

    /// `credit` needs the INR account that should receive the money; `dismiss` just closes it.
    pub async fn resolve_unmatched(&self, id: Uuid, action: &str, account_id: Option<Uuid>) -> Result<(), BankError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT status, amount_minor FROM unmatched_confirmations WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(BankError::ItemNotFound)?;
        if row.try_get::<String, _>("status")? != "open" {
            return Err(BankError::AlreadyResolved);
        }
        let now = now_secs() as i64;
        match action {
            "credit" => {
                let account_id = account_id.ok_or(BankError::InvalidAction)?;
                let currency: String = sqlx::query_scalar("SELECT currency FROM accounts WHERE id = $1")
                    .bind(account_id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or(BankError::AccountNotFound)?;
                if currency != "INR" {
                    return Err(BankError::UpiRequiresInr);
                }
                deposit_in(&mut tx, account_id, row.try_get("amount_minor")?).await?;
                sqlx::query("UPDATE unmatched_confirmations SET status = 'credited', resolved_account = $1, updated_at = $2 WHERE id = $3")
                    .bind(account_id)
                    .bind(now)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            "dismiss" => {
                sqlx::query("UPDATE unmatched_confirmations SET status = 'dismissed', updated_at = $1 WHERE id = $2")
                    .bind(now)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            _ => return Err(BankError::InvalidAction),
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::insert_user;

    const NOW: u64 = 1_000_000;
    const UTR: &str = "412345678901";

    /// A bank, UPI payments, a customer, and an INR account.
    async fn setup(pool: PgPool) -> (Bank, Payments, Uuid, Uuid) {
        let bank = Bank::new(pool.clone()).await.unwrap();
        let user = insert_user(&pool).await;
        let account = bank.open_account(user, "Shop", "INR").await.unwrap().id;
        let payments = Payments::new(pool, bank.clone(), "shop@okbank", "Design Wear").unwrap();
        (bank, payments, user, account)
    }

    async fn balance(bank: &Bank, user: Uuid, id: Uuid) -> Cents {
        bank.get_account_for(user, id).await.unwrap().balance_minor
    }

    #[sqlx::test]
    async fn confirmed_payment_credits_the_account(pool: PgPool) {
        let (bank, payments, user, acct) = setup(pool).await;
        let s = payments.create(user, acct, 49_900, NOW).await.unwrap();
        assert!(s.upi_uri.starts_with("upi://pay?pa=shop@okbank"));
        let paid = payments.confirm(s.id, UTR, 49_900, NOW + 30).await.unwrap();
        assert_eq!(paid.status, SessionStatus::Paid);
        assert_eq!(balance(&bank, user, acct).await, 49_900);
        assert!(bank.verify_chain().await.unwrap().valid);
    }

    #[sqlx::test]
    async fn wrong_amount_is_rejected_and_credits_nothing(pool: PgPool) {
        let (bank, payments, user, acct) = setup(pool).await;
        let s = payments.create(user, acct, 49_900, NOW).await.unwrap();
        assert_eq!(payments.confirm(s.id, UTR, 100, NOW).await.unwrap_err(), BankError::AmountMismatch);
        assert_eq!(balance(&bank, user, acct).await, 0);
    }

    #[sqlx::test]
    async fn same_confirmation_twice_credits_once(pool: PgPool) {
        let (bank, payments, user, acct) = setup(pool).await;
        let s = payments.create(user, acct, 1_000, NOW).await.unwrap();
        payments.confirm(s.id, UTR, 1_000, NOW).await.unwrap();
        payments.confirm(s.id, UTR, 1_000, NOW + 1).await.unwrap();
        assert_eq!(balance(&bank, user, acct).await, 1_000);
    }

    #[sqlx::test]
    async fn one_utr_cannot_pay_two_sessions(pool: PgPool) {
        let (bank, payments, user, acct) = setup(pool).await;
        let s1 = payments.create(user, acct, 1_000, NOW).await.unwrap();
        let s2 = payments.create(user, acct, 1_000, NOW).await.unwrap();
        payments.confirm(s1.id, UTR, 1_000, NOW).await.unwrap();
        assert_eq!(payments.confirm(s2.id, UTR, 1_000, NOW).await.unwrap_err(), BankError::DuplicateUtr);
        assert_eq!(balance(&bank, user, acct).await, 1_000);
    }

    #[sqlx::test]
    async fn simultaneous_confirmations_with_one_utr_credit_once(pool: PgPool) {
        let (bank, payments, user, acct) = setup(pool).await;
        let s1 = payments.create(user, acct, 1_000, NOW).await.unwrap();
        let s2 = payments.create(user, acct, 1_000, NOW).await.unwrap();
        let (p1, p2) = (payments.clone(), payments.clone());
        let (r1, r2) = tokio::join!(
            tokio::spawn(async move { p1.confirm(s1.id, UTR, 1_000, NOW).await }),
            tokio::spawn(async move { p2.confirm(s2.id, UTR, 1_000, NOW).await }),
        );
        let oks = [r1.unwrap().is_ok(), r2.unwrap().is_ok()];
        assert_eq!(oks.iter().filter(|ok| **ok).count(), 1);
        assert_eq!(balance(&bank, user, acct).await, 1_000);
    }

    #[sqlx::test]
    async fn paid_session_cannot_be_paid_again_with_another_utr(pool: PgPool) {
        let (bank, payments, user, acct) = setup(pool).await;
        let s = payments.create(user, acct, 1_000, NOW).await.unwrap();
        payments.confirm(s.id, UTR, 1_000, NOW).await.unwrap();
        assert_eq!(payments.confirm(s.id, "999999999999", 1_000, NOW).await.unwrap_err(), BankError::SessionNotPending);
        assert_eq!(balance(&bank, user, acct).await, 1_000);
    }

    #[sqlx::test]
    async fn a_late_payment_is_still_credited_and_flagged(pool: PgPool) {
        let (bank, payments, user, acct) = setup(pool).await;
        let s = payments.create(user, acct, 1_000, NOW).await.unwrap();
        let late = NOW + SESSION_LIFETIME_SECS;
        assert_eq!(payments.get(s.id, late).await.unwrap().status, SessionStatus::Expired);
        let paid = payments.confirm(s.id, UTR, 1_000, late).await.unwrap();
        assert_eq!((paid.status, paid.paid_late), (SessionStatus::Paid, true));
        assert_eq!(balance(&bank, user, acct).await, 1_000);
        // On time is not late.
        let s2 = payments.create(user, acct, 500, NOW).await.unwrap();
        assert!(!payments.confirm(s2.id, "999999999999", 500, NOW + 1).await.unwrap().paid_late);
    }

    #[sqlx::test]
    async fn unmatched_confirmations_are_kept_and_can_be_credited_or_dismissed(pool: PgPool) {
        let (bank, payments, user, acct) = setup(pool).await;
        let s = payments.create(user, acct, 49_900, NOW).await.unwrap();
        // The customer paid 50,000 instead of 49,900: refused, but saved.
        assert_eq!(payments.confirm(s.id, UTR, 50_000, NOW).await.unwrap_err(), BankError::AmountMismatch);
        payments.record_unmatched(s.id, UTR, 50_000, "amount does not match").await.unwrap();
        payments.record_unmatched(s.id, UTR, 50_000, "delivered twice").await.unwrap(); // harmless
        payments.record_unmatched(Uuid::new_v4(), "555555555555", 700, "unknown session").await.unwrap();
        let items = payments.unmatched_items().await.unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(balance(&bank, user, acct).await, 0);

        let big = items.iter().find(|i| i.amount_minor == 50_000).unwrap().id;
        let small = items.iter().find(|i| i.amount_minor == 700).unwrap().id;
        assert_eq!(payments.resolve_unmatched(big, "credit", None).await.unwrap_err(), BankError::InvalidAction);
        let usd = bank.open_account(user, "Ben", "USD").await.unwrap().id;
        assert_eq!(payments.resolve_unmatched(big, "credit", Some(usd)).await.unwrap_err(), BankError::UpiRequiresInr);
        payments.resolve_unmatched(big, "credit", Some(acct)).await.unwrap();
        payments.resolve_unmatched(small, "dismiss", None).await.unwrap();
        assert_eq!(balance(&bank, user, acct).await, 50_000);
        assert_eq!(
            payments.resolve_unmatched(big, "credit", Some(acct)).await.unwrap_err(),
            BankError::AlreadyResolved
        );
        assert!(payments.unmatched_items().await.unwrap().is_empty());
    }

    #[sqlx::test]
    async fn bad_utr_is_rejected(pool: PgPool) {
        let (_, payments, user, acct) = setup(pool).await;
        let s = payments.create(user, acct, 1_000, NOW).await.unwrap();
        for bad in ["", "123", "abcdefghijkl", "1234567890123"] {
            assert_eq!(payments.confirm(s.id, bad, 1_000, NOW).await.unwrap_err(), BankError::InvalidUtr);
        }
    }

    #[sqlx::test]
    async fn only_inr_accounts_can_use_upi(pool: PgPool) {
        let (bank, payments, user, _) = setup(pool).await;
        let usd = bank.open_account(user, "Ben", "USD").await.unwrap().id;
        assert_eq!(payments.create(user, usd, 1_000, NOW).await.unwrap_err(), BankError::UpiRequiresInr);
    }

    #[sqlx::test]
    async fn customers_can_only_collect_into_their_own_accounts(pool: PgPool) {
        let (_, payments, _, acct) = setup(pool.clone()).await;
        let stranger = insert_user(&pool).await;
        assert_eq!(payments.create(stranger, acct, 1_000, NOW).await.unwrap_err(), BankError::AccountNotFound);
    }

    #[sqlx::test]
    async fn rejects_a_bad_merchant_vpa(pool: PgPool) {
        let bank = Bank::new(pool.clone()).await.unwrap();
        assert!(Payments::new(pool, bank, "not a vpa", "X").is_err());
    }
}
