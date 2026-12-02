//! Receivables: money a customer owes the bank.
//!
//! They appear when the bank has already paid out money it can no longer take back from
//! the customer's balance: a LOST chargeback, or a refund made in the provider's dashboard
//! on money the customer already spent. We immediately collect whatever the balance has;
//! the rest stays `open` and is collected later (by an admin, or by the optional automatic
//! recovery in worker.rs). An admin can also write a receivable off, with a note.

use serde::Serialize;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::bank::{debit_in, now_secs, Bank};
use crate::errors::BankError;
use crate::models::{Cents, TransactionKind};

#[derive(Debug, Clone, Serialize)]
pub struct Receivable {
    pub id: Uuid,
    pub account_id: Uuid,
    pub amount_minor: Cents,
    pub collected_minor: Cents,
    pub status: String,
    pub source: String,
    pub reason: String,
    pub note: Option<String>,
}

const COLS: &str = "id, account_id, amount_minor, collected_minor, status, source, reason, note";

fn from_row(r: &sqlx::postgres::PgRow) -> Result<Receivable, sqlx::Error> {
    Ok(Receivable {
        id: r.try_get("id")?,
        account_id: r.try_get("account_id")?,
        amount_minor: r.try_get("amount_minor")?,
        collected_minor: r.try_get("collected_minor")?,
        status: r.try_get("status")?,
        source: r.try_get("source")?,
        reason: r.try_get("reason")?,
        note: r.try_get("note")?,
    })
}

/// Record that the customer owes `amount`, then collect whatever their balance allows right now.
pub async fn create_and_sweep(
    conn: &mut PgConnection,
    account_id: Uuid,
    amount: Cents,
    source: &str,
    reason: &str,
) -> Result<Uuid, BankError> {
    let id = Uuid::new_v4();
    let now = now_secs() as i64;
    sqlx::query(
        "INSERT INTO receivables (id, account_id, amount_minor, status, source, reason, created_at, updated_at)
         VALUES ($1, $2, $3, 'open', $4, $5, $6, $6)",
    )
    .bind(id)
    .bind(account_id)
    .bind(amount)
    .bind(source)
    .bind(reason)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    collect_in(conn, id).await?;
    Ok(id)
}

/// Collect as much of one receivable as the account's balance allows. Returns the amount taken.
pub async fn collect_in(conn: &mut PgConnection, id: Uuid) -> Result<Cents, BankError> {
    let row = sqlx::query(
        "SELECT account_id, amount_minor, collected_minor, status FROM receivables WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(BankError::ItemNotFound)?;
    let status: String = row.try_get("status")?;
    if status != "open" {
        return Err(BankError::AlreadyResolved);
    }
    let account_id: Uuid = row.try_get("account_id")?;
    let amount: Cents = row.try_get("amount_minor")?;
    let collected: Cents = row.try_get("collected_minor")?;
    let balance: Cents = sqlx::query_scalar("SELECT balance_minor FROM accounts WHERE id = $1 FOR UPDATE")
        .bind(account_id)
        .fetch_one(&mut *conn)
        .await?;

    let take = balance.min(amount - collected);
    if take <= 0 {
        return Ok(0);
    }
    debit_in(conn, account_id, take, TransactionKind::Recovery).await?;
    let now_collected = collected + take;
    sqlx::query("UPDATE receivables SET collected_minor = $1, status = $2, updated_at = $3 WHERE id = $4")
        .bind(now_collected)
        .bind(if now_collected == amount { "collected" } else { "open" })
        .bind(now_secs() as i64)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(take)
}

impl Bank {
    pub async fn receivables(&self, only_open: bool) -> Result<Vec<Receivable>, BankError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM receivables WHERE ($1 = false OR status = 'open') ORDER BY created_at, id"
        )))
        .bind(only_open)
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(|r| from_row(r).map_err(BankError::from)).collect()
    }

    /// Collect what the customer's balance allows, now.
    pub async fn collect_receivable(&self, id: Uuid) -> Result<Receivable, BankError> {
        let mut tx = self.pool().begin().await?;
        collect_in(&mut tx, id).await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {COLS} FROM receivables WHERE id = $1")))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(from_row(&row)?)
    }

    /// Give up on the rest of a receivable (the bank takes the loss). The note is required.
    pub async fn write_off_receivable(&self, id: Uuid, note: &str) -> Result<Receivable, BankError> {
        if note.trim().is_empty() {
            return Err(BankError::InvalidRequest);
        }
        let mut tx = self.pool().begin().await?;
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM receivables WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        match status.as_deref() {
            None => return Err(BankError::ItemNotFound),
            Some("open") => {}
            Some(_) => return Err(BankError::AlreadyResolved),
        }
        sqlx::query("UPDATE receivables SET status = 'written_off', note = $1, updated_at = $2 WHERE id = $3")
            .bind(note.trim())
            .bind(now_secs() as i64)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {COLS} FROM receivables WHERE id = $1")))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(from_row(&row)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::insert_user;
    use sqlx::PgPool;

    async fn setup(pool: PgPool) -> (Bank, Uuid, Uuid) {
        let bank = Bank::new(pool.clone()).await.unwrap();
        let user = insert_user(&pool).await;
        let acct = bank.open_account(user, "Asha", "INR").await.unwrap().id;
        (bank, user, acct)
    }

    async fn owe(bank: &Bank, acct: Uuid, amount: Cents) -> Uuid {
        let mut tx = bank.pool().begin().await.unwrap();
        let id = create_and_sweep(&mut tx, acct, amount, "dispute", "test").await.unwrap();
        tx.commit().await.unwrap();
        id
    }

    #[sqlx::test]
    async fn takes_what_the_balance_has_and_the_rest_later(pool: PgPool) {
        let (bank, user, acct) = setup(pool).await;
        bank.deposit(acct, 3_000).await.unwrap();
        let id = owe(&bank, acct, 10_000).await;
        assert_eq!(bank.get_account_for(user, acct).await.unwrap().balance_minor, 0);
        let r = &bank.receivables(true).await.unwrap()[0];
        assert_eq!((r.id, r.collected_minor, r.status.as_str()), (id, 3_000, "open"));

        bank.deposit(acct, 20_000).await.unwrap();
        let r = bank.collect_receivable(id).await.unwrap();
        assert_eq!((r.collected_minor, r.status.as_str()), (10_000, "collected"));
        assert_eq!(bank.get_account_for(user, acct).await.unwrap().balance_minor, 13_000);
        assert!(bank.receivables(true).await.unwrap().is_empty());
        assert!(bank.verify_chain().await.unwrap().valid);
    }

    #[sqlx::test]
    async fn a_resolved_receivable_cannot_be_collected_or_written_off_again(pool: PgPool) {
        let (bank, _, acct) = setup(pool).await;
        let id = owe(&bank, acct, 500).await;
        assert_eq!(bank.write_off_receivable(id, "  ").await.unwrap_err(), BankError::InvalidRequest);
        let r = bank.write_off_receivable(id, "customer unreachable").await.unwrap();
        assert_eq!(r.status, "written_off");
        assert_eq!(bank.collect_receivable(id).await.unwrap_err(), BankError::AlreadyResolved);
        assert_eq!(bank.write_off_receivable(id, "again").await.unwrap_err(), BankError::AlreadyResolved);
        assert_eq!(bank.collect_receivable(Uuid::new_v4()).await.unwrap_err(), BankError::ItemNotFound);
    }
}
