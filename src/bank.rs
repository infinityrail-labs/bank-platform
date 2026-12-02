//! The rules of the bank, stored in PostgreSQL. No HTTP in here.
//!
//! Safety, in plain words:
//!   - Every operation runs inside ONE database transaction: it fully happens
//!     or not at all. A crash halfway leaves nothing changed.
//!   - Rows we are about to change are locked (`FOR UPDATE`), so two requests
//!     can never both spend the same money.
//!   - Accounts are always locked in the same order (by id), so two transfers
//!     in opposite directions cannot deadlock each other.
//!   - Every change is also appended to the hash chain (chain.rs).
//!   - Each account belongs to one customer; other customers get "not found".

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::postgres::PgRow;
use sqlx::types::Json;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::chain::{self, Anchor, Block, ChainStatus, Verifier};
use crate::currency;
use crate::errors::BankError;
use crate::models::{Account, Cents, Transaction, TransactionKind, TransferReceipt};

#[derive(Clone)]
pub struct Bank {
    pool: PgPool,
}

pub(crate) const ACCOUNT_COLS: &str = "id, user_id, owner, currency, minor_unit_digits, balance_minor, status, frozen_reason, per_txn_limit_minor, daily_limit_minor";
const BLOCK_COLS: &str =
    "idx, prev_hash, hash, tx_id, account_id, kind, currency, amount_minor, balance_after_minor, created_at";

impl Bank {
    /// Connects the bank to the database and makes sure the chain has its first block.
    pub async fn new(pool: PgPool) -> Result<Bank, BankError> {
        let genesis = chain::genesis();
        let mut tx = pool.begin().await?;
        sqlx::query("INSERT INTO blocks (idx, prev_hash, hash) VALUES (0, $1, $2) ON CONFLICT DO NOTHING")
            .bind(&genesis.prev_hash)
            .bind(&genesis.hash)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO chain_head (next_index, head_hash) VALUES (1, $1) ON CONFLICT DO NOTHING")
            .bind(&genesis.hash)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Bank { pool })
    }

    /// Wrap a pool WITHOUT touching the database (used by the read-only `verify` command).
    pub fn open(pool: PgPool) -> Bank {
        Bank { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn ping(&self) -> Result<(), BankError> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    // ---------- accounts ----------

    pub async fn open_account(&self, user_id: Uuid, owner: &str, currency_code: &str) -> Result<Account, BankError> {
        let owner = owner.trim();
        if owner.is_empty() || owner.len() > 100 {
            return Err(BankError::EmptyOwner);
        }
        let (code, digits) = currency::validate(currency_code)?;
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO accounts (id, user_id, owner, currency, minor_unit_digits, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(id)
        .bind(user_id)
        .bind(owner)
        .bind(&code)
        .bind(digits as i32)
        .bind(now_secs() as i64)
        .execute(&self.pool)
        .await?;
        Ok(Account {
            id,
            user_id,
            owner: owner.to_string(),
            currency: code,
            minor_unit_digits: digits,
            balance_minor: 0,
            status: "active".into(),
            frozen_reason: None,
            per_txn_limit_minor: None,
            daily_limit_minor: None,
        })
    }

    /// An account, but only if it belongs to `user_id`.
    /// Someone else's account looks exactly like a missing one.
    pub async fn get_account_for(&self, user_id: Uuid, id: Uuid) -> Result<Account, BankError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACCOUNT_COLS} FROM accounts WHERE id = $1 AND user_id = $2"
        )))
        .bind(id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::AccountNotFound)?;
        Ok(account_from_row(&row)?)
    }

    pub async fn list_accounts(&self, user_id: Uuid) -> Result<Vec<Account>, BankError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACCOUNT_COLS} FROM accounts WHERE user_id = $1 ORDER BY created_at, id"
        )))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| account_from_row(r).map_err(BankError::from)).collect()
    }

    // ---------- account controls ----------

    /// Freeze (money may come in, nothing may go out) or unfreeze. `by` is "tenant" or "operator":
    /// what the operator froze, only the operator can unfreeze.
    pub async fn set_account_frozen(
        &self,
        id: Uuid,
        frozen: bool,
        reason: Option<&str>,
        by: &str,
    ) -> Result<Account, BankError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT status, frozen_by FROM accounts WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(BankError::AccountNotFound)?;
        let status: String = row.try_get("status")?;
        let frozen_by: Option<String> = row.try_get("frozen_by")?;
        if status == "closed" {
            return Err(BankError::AccountClosed);
        }
        if frozen {
            if status == "active" {
                sqlx::query("UPDATE accounts SET status = 'frozen', frozen_reason = $1, frozen_by = $2 WHERE id = $3")
                    .bind(reason.map(|r| r.chars().take(200).collect::<String>()))
                    .bind(by)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        } else if status == "frozen" {
            if frozen_by.as_deref() == Some("operator") && by != "operator" {
                return Err(BankError::FrozenByOperator);
            }
            sqlx::query("UPDATE accounts SET status = 'active', frozen_reason = NULL, frozen_by = NULL WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE id = $1")))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(account_from_row(&row)?)
    }

    /// Set (or clear, with None) the single-payment and 24-hour limits on outgoing money.
    pub async fn set_account_limits(
        &self,
        id: Uuid,
        per_txn: Option<Cents>,
        daily: Option<Cents>,
    ) -> Result<Account, BankError> {
        if per_txn.is_some_and(|v| v <= 0) || daily.is_some_and(|v| v <= 0) {
            return Err(BankError::InvalidAmount);
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE accounts SET per_txn_limit_minor = $1, daily_limit_minor = $2 WHERE id = $3 RETURNING {ACCOUNT_COLS}"
        )))
        .bind(per_txn)
        .bind(daily)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(BankError::AccountNotFound)?;
        Ok(account_from_row(&row)?)
    }

    /// Close an account for good. Needs a zero balance and nothing in flight.
    pub async fn close_account(&self, id: Uuid) -> Result<Account, BankError> {
        let mut tx = self.pool.begin().await?;
        let account = lock_accounts(&mut tx, &[id]).await?.into_iter().next().ok_or(BankError::AccountNotFound)?;
        let in_flight: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM payouts WHERE account_id = $1 AND status IN ('pending', 'processing', 'review')",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if account.balance_minor != 0 || in_flight > 0 {
            return Err(BankError::AccountNotEmpty);
        }
        sqlx::query("UPDATE accounts SET status = 'closed' WHERE id = $1").bind(id).execute(&mut *tx).await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE id = $1")))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(account_from_row(&row)?)
    }

    // ---------- money ----------

    /// Add money to an account. Not offered to customers: it is used by admins
    /// and by confirmed UPI payments (payments.rs).
    pub async fn deposit(&self, id: Uuid, amount: Cents) -> Result<Transaction, BankError> {
        let mut tx = self.pool.begin().await?;
        let record = deposit_in(&mut tx, id, amount).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Take money out of the customer's own account.
    pub async fn withdraw(&self, user_id: Uuid, id: Uuid, amount: Cents) -> Result<Transaction, BankError> {
        check_amount(amount)?;
        let mut tx = self.pool.begin().await?;
        let account = lock_accounts(&mut tx, &[id])
            .await?
            .into_iter()
            .find(|a| a.id == id && a.user_id == user_id)
            .ok_or(BankError::AccountNotFound)?;
        crate::controls::check_outflow_in(&mut tx, &account, amount, now_secs() as i64).await?;
        if account.balance_minor < amount {
            return Err(BankError::InsufficientFunds);
        }
        let new_balance = account.balance_minor - amount;
        set_balance(&mut tx, id, new_balance).await?;
        let record = append(&mut tx, id, TransactionKind::Withdrawal, &account.currency, amount, new_balance).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Move money from one of the customer's accounts to any account.
    ///
    /// In plain words, like a careful cashier:
    ///   1. Look at the request: is the amount sensible, are the two accounts different?
    ///   2. Have we seen this exact request before (same `idempotency_key`)? Then give back the old receipt and do
    ///      nothing, so a customer who taps "Send" twice only pays once.
    ///   3. Lock both accounts so nobody else can touch them for a moment.
    ///   4. Check everything: does the sender own it, is it allowed to send, does it have enough money?
    ///   5. If the two accounts use different currencies, convert the amount.
    ///   6. Take the money from one account, add it to the other, write it in the ledger, keep the receipt.
    ///
    /// Either all of this happens, or none of it does. If anything fails, nothing changes.
    ///
    /// `amount` is in the SENDER's currency, as a whole number of the smallest unit (paise, cents).
    pub async fn transfer(
        &self,
        user_id: Uuid,
        from: Uuid,
        to: Uuid,
        amount: Cents,
        idempotency_key: Option<String>,
    ) -> Result<TransferReceipt, BankError> {
        // 1. Is the request sensible?
        check_amount(amount)?;
        if from == to {
            return Err(BankError::SameAccount);
        }
        if let Some(key) = &idempotency_key {
            if key.is_empty() || key.len() > 128 {
                return Err(BankError::InvalidRequest);
            }
        }
        // Everything below happens inside ONE database transaction: all or nothing.
        let mut tx = self.pool.begin().await?;

        // 2. Seen this request before? Then answer with the old receipt.
        if let Some(key) = &idempotency_key {
            // Two requests with the same key wait for each other here, so a
            // retry can never run at the same time as the original.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("{user_id}|{key}"))
                .execute(&mut *tx)
                .await?;
            let earlier = sqlx::query(
                "SELECT from_account, to_account, amount_minor, receipt
                 FROM transfers WHERE user_id = $1 AND idempotency_key = $2",
            )
            .bind(user_id)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = earlier {
                let same_request = row.try_get::<Uuid, _>("from_account")? == from
                    && row.try_get::<Uuid, _>("to_account")? == to
                    && row.try_get::<i64, _>("amount_minor")? == amount;
                if !same_request {
                    return Err(BankError::IdempotencyConflict);
                }
                let Json(receipt): Json<TransferReceipt> = row.try_get("receipt")?;
                return Ok(receipt);
            }
        }

        // 3 and 4. Lock both accounts (always in the same order, so two transfers cannot get stuck waiting on
        // each other) and CHECK everything.
        let accounts = lock_accounts(&mut tx, &[from, to]).await?;
        let sender = accounts
            .iter()
            .find(|a| a.id == from && a.user_id == user_id)
            .cloned()
            .ok_or(BankError::AccountNotFound)?;
        let receiver = accounts.iter().find(|a| a.id == to).cloned().ok_or(BankError::AccountNotFound)?;
        crate::controls::check_outflow_in(&mut tx, &sender, amount, now_secs() as i64).await?;
        if receiver.status == "closed" {
            return Err(BankError::AccountClosed);
        }
        if sender.balance_minor < amount {
            return Err(BankError::InsufficientFunds);
        }
        // 5. Same currency: the receiver gets the same amount. Different currency: convert it.
        let credited = if sender.currency == receiver.currency {
            amount
        } else {
            let from_rate = rate_for(&mut tx, &sender.currency).await?;
            let to_rate = rate_for(&mut tx, &receiver.currency).await?;
            currency::convert(amount, sender.minor_unit_digits, receiver.minor_unit_digits, from_rate, to_rate)?
        };
        if credited <= 0 {
            // Too small to be worth even 1 minor unit of the receiver's currency.
            return Err(BankError::InvalidAmount);
        }
        let new_to = receiver.balance_minor.checked_add(credited).ok_or(BankError::Overflow)?;
        let new_from = sender.balance_minor - amount;

        // 6. CHANGE the balances and write the ledger. Any failure here rolls the whole transaction back.
        set_balance(&mut tx, from, new_from).await?;
        set_balance(&mut tx, to, new_to).await?;
        append(&mut tx, from, TransactionKind::TransferOut, &sender.currency, amount, new_from).await?;
        append(&mut tx, to, TransactionKind::TransferIn, &receiver.currency, credited, new_to).await?;

        let receipt = TransferReceipt {
            from_currency: sender.currency,
            to_currency: receiver.currency,
            debited_minor: amount,
            credited_minor: credited,
            from_balance_minor: new_from,
            to_balance_minor: new_to,
        };
        if let Some(key) = &idempotency_key {
            sqlx::query(
                "INSERT INTO transfers (user_id, idempotency_key, from_account, to_account, amount_minor, receipt, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(user_id)
            .bind(key)
            .bind(from)
            .bind(to)
            .bind(amount)
            .bind(Json(&receipt))
            .bind(now_secs() as i64)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(receipt)
    }

    /// The statement for one of the customer's accounts, newest first, one page at a time.
    /// Pass the previous page's `next_before` as `before` to get the next (older) page.
    pub async fn history_page(
        &self,
        user_id: Uuid,
        id: Uuid,
        limit: i64,
        before: Option<i64>,
    ) -> Result<HistoryPage, BankError> {
        self.get_account_for(user_id, id).await?;
        let limit = limit.clamp(1, 200);
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {BLOCK_COLS} FROM blocks
             WHERE account_id = $1 AND tx_id IS NOT NULL AND ($2::bigint IS NULL OR idx < $2)
             ORDER BY idx DESC LIMIT $3"
        )))
        .bind(id)
        .bind(before)
        .bind(limit + 1)
        .fetch_all(&self.pool)
        .await?;
        let mut transactions = Vec::new();
        let mut next_before = None;
        for (n, row) in rows.iter().enumerate() {
            if n as i64 == limit {
                // One row more than asked for: there is an older page.
                next_before = transactions_last_index(&rows[n - 1])?;
                break;
            }
            if let Some(t) = block_from_row(row)?.transaction {
                transactions.push(t);
            }
        }
        Ok(HistoryPage { transactions, next_before })
    }

    // ---------- exchange rates ----------

    /// Set how many units of `code` equal 1 USD, e.g. ("INR", "83.12").
    /// Rates should come from a trusted source and be updated regularly.
    pub async fn set_rate(&self, code: &str, per_usd: &str) -> Result<(), BankError> {
        let (code, _) = currency::validate(code)?;
        if code == "USD" {
            return Err(BankError::InvalidRate); // USD is the fixed base
        }
        let micro = i64::try_from(currency::parse_rate(per_usd)?).map_err(|_| BankError::InvalidRate)?;
        sqlx::query(
            "INSERT INTO exchange_rates (code, per_usd_micro) VALUES ($1, $2)
             ON CONFLICT (code) DO UPDATE SET per_usd_micro = EXCLUDED.per_usd_micro",
        )
        .bind(code)
        .bind(micro)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// All known rates, per 1 USD, as readable decimals.
    pub async fn rates(&self) -> Result<BTreeMap<String, String>, BankError> {
        let rows = sqlx::query("SELECT code, per_usd_micro FROM exchange_rates").fetch_all(&self.pool).await?;
        let mut out = BTreeMap::new();
        for row in &rows {
            let micro: i64 = row.try_get("per_usd_micro")?;
            out.insert(row.try_get::<String, _>("code")?, currency::format_rate(micro as u64));
        }
        Ok(out)
    }

    // ---------- hash chain ----------

    /// Blocks after index `after` (use -1 for the start), oldest first, at most `limit`.
    pub async fn blocks_page(&self, after: i64, limit: i64) -> Result<Vec<Block>, BankError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {BLOCK_COLS} FROM blocks WHERE idx > $1 ORDER BY idx LIMIT $2"
        )))
        .bind(after)
        .bind(limit.clamp(1, 5_000))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| block_from_row(r).map_err(BankError::from)).collect()
    }

    /// Re-check the whole chain, page by page, and every recorded anchor.
    pub async fn verify_chain(&self) -> Result<ChainStatus, BankError> {
        let mut verifier = Verifier::new();
        let mut after = -1i64;
        loop {
            let page = self.blocks_page(after, 5_000).await?;
            let Some(last) = page.last() else { break };
            after = last.index as i64;
            for block in &page {
                verifier.feed(block);
            }
        }
        let mut status = verifier.finish();

        // Each anchor says "block N had hash H". A rewritten chain cannot keep that true.
        let anchors = sqlx::query("SELECT id, head_index, head_hash FROM chain_anchors ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        for anchor in &anchors {
            let actual: Option<String> = sqlx::query_scalar("SELECT hash FROM blocks WHERE idx = $1")
                .bind(anchor.try_get::<i64, _>("head_index")?)
                .fetch_optional(&self.pool)
                .await?;
            if actual.as_deref() != Some(anchor.try_get::<String, _>("head_hash")?.as_str()) {
                status.first_bad_anchor = Some(anchor.try_get("id")?);
                status.valid = false;
                break;
            }
            status.anchors_checked += 1;
        }
        Ok(status)
    }

    /// Record the current head hash. Publish the result somewhere outside the bank.
    pub async fn record_anchor(&self) -> Result<Anchor, BankError> {
        let row =
            sqlx::query("SELECT next_index, head_hash FROM chain_head WHERE singleton").fetch_one(&self.pool).await?;
        let head_index = row.try_get::<i64, _>("next_index")? - 1;
        let head_hash: String = row.try_get("head_hash")?;
        let created_at = now_secs() as i64;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO chain_anchors (head_index, head_hash, created_at) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(head_index)
        .bind(&head_hash)
        .bind(created_at)
        .fetch_one(&self.pool)
        .await?;
        Ok(Anchor { id, head_index, head_hash, created_at })
    }

    /// The most recent anchors, newest first.
    pub async fn anchors(&self, limit: i64) -> Result<Vec<Anchor>, BankError> {
        let rows =
            sqlx::query("SELECT id, head_index, head_hash, created_at FROM chain_anchors ORDER BY id DESC LIMIT $1")
                .bind(limit.clamp(1, 1_000))
                .fetch_all(&self.pool)
                .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            out.push(Anchor {
                id: r.try_get("id")?,
                head_index: r.try_get("head_index")?,
                head_hash: r.try_get("head_hash")?,
                created_at: r.try_get("created_at")?,
            });
        }
        Ok(out)
    }
}

/// One page of an account statement.
#[derive(Debug, serde::Serialize)]
pub struct HistoryPage {
    /// Newest first.
    pub transactions: Vec<Transaction>,
    /// Pass as `before` to fetch the next, older page. None on the last page.
    pub next_before: Option<i64>,
}

fn transactions_last_index(row: &PgRow) -> Result<Option<i64>, sqlx::Error> {
    Ok(Some(row.try_get::<i64, _>("idx")?))
}

// ---------- helpers that run inside a database transaction ----------

/// Deposit inside a transaction the caller controls (used by confirmed payments).
pub async fn deposit_in(conn: &mut PgConnection, id: Uuid, amount: Cents) -> Result<Transaction, BankError> {
    credit_in(conn, id, amount, TransactionKind::Deposit).await
}

/// Add money to an account, recording it as `kind`, inside the caller's transaction.
pub async fn credit_in(
    conn: &mut PgConnection,
    id: Uuid,
    amount: Cents,
    kind: TransactionKind,
) -> Result<Transaction, BankError> {
    check_amount(amount)?;
    let account = lock_accounts(conn, &[id]).await?.into_iter().next().ok_or(BankError::AccountNotFound)?;
    if account.status == "closed" {
        return Err(BankError::AccountClosed);
    }
    let new_balance = account.balance_minor.checked_add(amount).ok_or(BankError::Overflow)?;
    set_balance(conn, id, new_balance).await?;
    append(conn, id, kind, &account.currency, amount, new_balance).await
}

/// Take money from an account (refund, chargeback hold), recorded as `kind`, inside
/// the caller's transaction. Fails with `InsufficientFunds` BEFORE changing anything,
/// so the caller may carry on with the same transaction after that error.
pub async fn debit_in(
    conn: &mut PgConnection,
    id: Uuid,
    amount: Cents,
    kind: TransactionKind,
) -> Result<Transaction, BankError> {
    check_amount(amount)?;
    let account = lock_accounts(conn, &[id]).await?.into_iter().next().ok_or(BankError::AccountNotFound)?;
    if account.balance_minor < amount {
        return Err(BankError::InsufficientFunds);
    }
    let new_balance = account.balance_minor - amount;
    set_balance(conn, id, new_balance).await?;
    append(conn, id, kind, &account.currency, amount, new_balance).await
}

/// Lock these accounts and read them. Always in id order, so no deadlocks.
pub(crate) async fn lock_accounts(conn: &mut PgConnection, ids: &[Uuid]) -> Result<Vec<Account>, BankError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ACCOUNT_COLS} FROM accounts WHERE id = ANY($1) ORDER BY id FOR UPDATE"
    )))
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(|r| account_from_row(r).map_err(BankError::from)).collect()
}

async fn set_balance(conn: &mut PgConnection, id: Uuid, balance: Cents) -> Result<(), BankError> {
    sqlx::query("UPDATE accounts SET balance_minor = $1 WHERE id = $2")
        .bind(balance)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn rate_for(conn: &mut PgConnection, code: &str) -> Result<u64, BankError> {
    let micro: Option<i64> = sqlx::query_scalar("SELECT per_usd_micro FROM exchange_rates WHERE code = $1")
        .bind(code)
        .fetch_optional(&mut *conn)
        .await?;
    micro.map(|m| m as u64).ok_or(BankError::RateUnavailable)
}

/// Append one transaction to the hash chain. The chain head row is locked while
/// we do it, so blocks are added strictly one at a time.
async fn append(
    conn: &mut PgConnection,
    account_id: Uuid,
    kind: TransactionKind,
    currency: &str,
    amount: Cents,
    balance_after: Cents,
) -> Result<Transaction, BankError> {
    let head = sqlx::query("SELECT next_index, head_hash FROM chain_head WHERE singleton FOR UPDATE")
        .fetch_one(&mut *conn)
        .await?;
    let next_index: i64 = head.try_get("next_index")?;
    let prev_hash: String = head.try_get("head_hash")?;

    let transaction = Transaction {
        id: Uuid::new_v4(),
        account_id,
        kind,
        currency: currency.to_string(),
        amount_minor: amount,
        balance_after_minor: balance_after,
        created_at: now_secs(),
    };
    let block = chain::build_block(next_index as u64, &prev_hash, Some(transaction.clone()));

    sqlx::query(
        "INSERT INTO blocks (idx, prev_hash, hash, tx_id, account_id, kind, currency, amount_minor, balance_after_minor, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(next_index)
    .bind(&block.prev_hash)
    .bind(&block.hash)
    .bind(transaction.id)
    .bind(account_id)
    .bind(kind.as_str())
    .bind(currency)
    .bind(amount)
    .bind(balance_after)
    .bind(transaction.created_at as i64)
    .execute(&mut *conn)
    .await?;
    sqlx::query("UPDATE chain_head SET next_index = $1, head_hash = $2 WHERE singleton")
        .bind(next_index + 1)
        .bind(&block.hash)
        .execute(&mut *conn)
        .await?;
    Ok(transaction)
}

pub(crate) fn account_from_row(r: &PgRow) -> Result<Account, sqlx::Error> {
    Ok(Account {
        id: r.try_get("id")?,
        user_id: r.try_get("user_id")?,
        owner: r.try_get("owner")?,
        currency: r.try_get("currency")?,
        minor_unit_digits: r.try_get::<i32, _>("minor_unit_digits")? as u32,
        balance_minor: r.try_get("balance_minor")?,
        status: r.try_get("status")?,
        frozen_reason: r.try_get("frozen_reason")?,
        per_txn_limit_minor: r.try_get("per_txn_limit_minor")?,
        daily_limit_minor: r.try_get("daily_limit_minor")?,
    })
}

fn block_from_row(r: &PgRow) -> Result<Block, sqlx::Error> {
    let tx_id: Option<Uuid> = r.try_get("tx_id")?;
    let transaction = match tx_id {
        None => None,
        Some(id) => {
            let kind: String = r.try_get("kind")?;
            Some(Transaction {
                id,
                account_id: r.try_get("account_id")?,
                kind: TransactionKind::parse(&kind)
                    .ok_or_else(|| sqlx::Error::Decode("unknown transaction kind".into()))?,
                currency: r.try_get("currency")?,
                amount_minor: r.try_get("amount_minor")?,
                balance_after_minor: r.try_get("balance_after_minor")?,
                created_at: r.try_get::<i64, _>("created_at")? as u64,
            })
        }
    };
    Ok(Block {
        index: r.try_get::<i64, _>("idx")? as u64,
        prev_hash: r.try_get("prev_hash")?,
        transaction,
        hash: r.try_get("hash")?,
    })
}

/// Current time, seconds since 1970-01-01 UTC.
pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn check_amount(amount: Cents) -> Result<(), BankError> {
    if amount <= 0 {
        Err(BankError::InvalidAmount)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::insert_user;

    /// A bank plus two USD accounts owned by two different customers.
    async fn setup(pool: PgPool) -> (Bank, Uuid, Uuid, Uuid, Uuid) {
        let bank = Bank::new(pool.clone()).await.unwrap();
        let (u1, u2) = (insert_user(&pool).await, insert_user(&pool).await);
        let a = bank.open_account(u1, "Asha", "USD").await.unwrap().id;
        let b = bank.open_account(u2, "Ben", "USD").await.unwrap().id;
        (bank, u1, a, u2, b)
    }

    async fn balance(bank: &Bank, user: Uuid, id: Uuid) -> Cents {
        bank.get_account_for(user, id).await.unwrap().balance_minor
    }

    #[sqlx::test]
    async fn deposit_and_withdraw_change_balance(pool: PgPool) {
        let (bank, u1, a, _, _) = setup(pool).await;
        bank.deposit(a, 1000).await.unwrap();
        bank.withdraw(u1, a, 250).await.unwrap();
        assert_eq!(balance(&bank, u1, a).await, 750);
    }

    #[sqlx::test]
    async fn cannot_overdraw(pool: PgPool) {
        let (bank, u1, a, _, _) = setup(pool).await;
        bank.deposit(a, 100).await.unwrap();
        assert_eq!(bank.withdraw(u1, a, 101).await.unwrap_err(), BankError::InsufficientFunds);
        assert_eq!(balance(&bank, u1, a).await, 100);
    }

    #[sqlx::test]
    async fn rejects_zero_and_negative_amounts(pool: PgPool) {
        let (bank, _, a, _, _) = setup(pool).await;
        assert_eq!(bank.deposit(a, 0).await.unwrap_err(), BankError::InvalidAmount);
        assert_eq!(bank.deposit(a, -5).await.unwrap_err(), BankError::InvalidAmount);
    }

    #[sqlx::test]
    async fn transfer_moves_money(pool: PgPool) {
        let (bank, u1, a, u2, b) = setup(pool).await;
        bank.deposit(a, 500).await.unwrap();
        bank.transfer(u1, a, b, 200, None).await.unwrap();
        assert_eq!(balance(&bank, u1, a).await, 300);
        assert_eq!(balance(&bank, u2, b).await, 200);
    }

    #[sqlx::test]
    async fn failed_transfer_changes_nothing(pool: PgPool) {
        let (bank, u1, a, u2, b) = setup(pool).await;
        bank.deposit(a, 100).await.unwrap();
        assert!(bank.transfer(u1, a, b, 999, None).await.is_err());
        assert_eq!(balance(&bank, u1, a).await, 100);
        assert_eq!(balance(&bank, u2, b).await, 0);
    }

    #[sqlx::test]
    async fn same_idempotency_key_moves_money_only_once(pool: PgPool) {
        let (bank, u1, a, u2, b) = setup(pool).await;
        bank.deposit(a, 500).await.unwrap();
        let first = bank.transfer(u1, a, b, 100, Some("pay-1".into())).await.unwrap();
        let second = bank.transfer(u1, a, b, 100, Some("pay-1".into())).await.unwrap();
        assert_eq!(first.credited_minor, second.credited_minor);
        assert_eq!(balance(&bank, u2, b).await, 100);
    }

    #[sqlx::test]
    async fn idempotency_key_reused_for_a_different_request_is_refused(pool: PgPool) {
        let (bank, u1, a, _, b) = setup(pool).await;
        bank.deposit(a, 500).await.unwrap();
        bank.transfer(u1, a, b, 100, Some("k".into())).await.unwrap();
        assert_eq!(bank.transfer(u1, a, b, 200, Some("k".into())).await.unwrap_err(), BankError::IdempotencyConflict);
    }

    #[sqlx::test]
    async fn history_lists_transactions_newest_first(pool: PgPool) {
        let (bank, u1, a, _, b) = setup(pool).await;
        bank.deposit(a, 500).await.unwrap();
        bank.transfer(u1, a, b, 100, None).await.unwrap();
        let page = bank.history_page(u1, a, 50, None).await.unwrap();
        let kinds: Vec<_> = page.transactions.iter().map(|t| t.kind).collect();
        assert_eq!(kinds, vec![TransactionKind::TransferOut, TransactionKind::Deposit]); // newest first
        assert_eq!(page.next_before, None);
    }

    #[sqlx::test]
    async fn customers_cannot_touch_each_others_accounts(pool: PgPool) {
        let (bank, u1, a, u2, b) = setup(pool).await;
        bank.deposit(b, 500).await.unwrap();
        // u1 tries to read, withdraw from, list history of, and send money out of u2's account.
        assert_eq!(bank.get_account_for(u1, b).await.unwrap_err(), BankError::AccountNotFound);
        assert_eq!(bank.withdraw(u1, b, 1).await.unwrap_err(), BankError::AccountNotFound);
        assert_eq!(bank.history_page(u1, b, 50, None).await.unwrap_err(), BankError::AccountNotFound);
        assert_eq!(bank.transfer(u1, b, a, 1, None).await.unwrap_err(), BankError::AccountNotFound);
        assert_eq!(balance(&bank, u2, b).await, 500);
    }

    #[sqlx::test]
    async fn accounts_have_their_own_currency(pool: PgPool) {
        let (bank, u1, ..) = setup(pool).await;
        let inr = bank.open_account(u1, "Asha", "inr").await.unwrap();
        let jpy = bank.open_account(u1, "Kenji", "JPY").await.unwrap();
        assert_eq!((inr.currency.as_str(), inr.minor_unit_digits), ("INR", 2));
        assert_eq!((jpy.currency.as_str(), jpy.minor_unit_digits), ("JPY", 0));
        assert_eq!(bank.open_account(u1, "X", "ABC").await.unwrap_err(), BankError::UnsupportedCurrency);
    }

    #[sqlx::test]
    async fn cross_currency_transfer_converts_usd_to_inr(pool: PgPool) {
        let (bank, u1, usd, u2, _) = setup(pool).await;
        let inr = bank.open_account(u2, "Asha", "INR").await.unwrap().id;
        bank.set_rate("INR", "83").await.unwrap();
        bank.deposit(usd, 10_000).await.unwrap(); // 100.00 USD
        let receipt = bank.transfer(u1, usd, inr, 10_000, None).await.unwrap();
        assert_eq!(receipt.debited_minor, 10_000);
        assert_eq!(receipt.credited_minor, 830_000); // 8300.00 INR
        assert_eq!(balance(&bank, u2, inr).await, 830_000);
    }

    #[sqlx::test]
    async fn cross_currency_without_rate_fails_and_changes_nothing(pool: PgPool) {
        let (bank, u1, usd, u2, _) = setup(pool).await;
        let eur = bank.open_account(u2, "Eva", "EUR").await.unwrap().id;
        bank.deposit(usd, 500).await.unwrap();
        assert_eq!(bank.transfer(u1, usd, eur, 500, None).await.unwrap_err(), BankError::RateUnavailable);
        assert_eq!(balance(&bank, u1, usd).await, 500);
        assert_eq!(balance(&bank, u2, eur).await, 0);
    }

    #[sqlx::test]
    async fn dust_amount_that_converts_to_zero_is_rejected(pool: PgPool) {
        let (bank, u1, usd, u2, _) = setup(pool).await;
        let jpy = bank.open_account(u2, "Kenji", "JPY").await.unwrap().id;
        bank.set_rate("JPY", "0.5").await.unwrap();
        bank.deposit(usd, 100).await.unwrap();
        // 0.01 USD at 0.5 JPY/USD is 0.005 JPY, which rounds to zero yen.
        assert_eq!(bank.transfer(u1, usd, jpy, 1, None).await.unwrap_err(), BankError::InvalidAmount);
        assert_eq!(balance(&bank, u1, usd).await, 100);
    }

    #[sqlx::test]
    async fn usd_rate_cannot_be_changed(pool: PgPool) {
        let (bank, ..) = setup(pool).await;
        assert_eq!(bank.set_rate("USD", "2").await.unwrap_err(), BankError::InvalidRate);
    }

    #[sqlx::test]
    async fn chain_is_valid_and_grows_with_every_transaction(pool: PgPool) {
        let (bank, u1, a, _, b) = setup(pool).await;
        assert_eq!(bank.verify_chain().await.unwrap().blocks, 1); // genesis only
        bank.deposit(a, 500).await.unwrap();
        bank.transfer(u1, a, b, 100, None).await.unwrap(); // two transactions
        let status = bank.verify_chain().await.unwrap();
        assert!(status.valid);
        assert_eq!(status.blocks, 4);
    }

    #[sqlx::test]
    async fn database_refuses_to_edit_history(pool: PgPool) {
        let (bank, _, a, _, _) = setup(pool.clone()).await;
        bank.deposit(a, 500).await.unwrap();
        let attempt = sqlx::query("UPDATE blocks SET amount_minor = 999999 WHERE idx = 1").execute(&pool).await;
        assert!(attempt.is_err());
        let attempt = sqlx::query("DELETE FROM blocks WHERE idx = 1").execute(&pool).await;
        assert!(attempt.is_err());
    }

    #[sqlx::test]
    async fn tampering_by_someone_with_full_database_access_is_still_detected(pool: PgPool) {
        let (bank, _, a, _, _) = setup(pool.clone()).await;
        bank.deposit(a, 500).await.unwrap();
        bank.deposit(a, 700).await.unwrap();
        // An attacker with admin rights switches the guard off and edits an old amount.
        sqlx::query("ALTER TABLE blocks DISABLE TRIGGER blocks_append_only").execute(&pool).await.unwrap();
        sqlx::query("UPDATE blocks SET amount_minor = 999999 WHERE idx = 1").execute(&pool).await.unwrap();
        let status = bank.verify_chain().await.unwrap();
        assert!(!status.valid);
        assert_eq!(status.first_bad_block, Some(1));
    }

    #[sqlx::test]
    async fn many_simultaneous_withdrawals_never_overspend(pool: PgPool) {
        let (bank, u1, a, _, _) = setup(pool).await;
        bank.deposit(a, 100).await.unwrap();
        let handles: Vec<_> = (0..20)
            .map(|_| {
                let bank = bank.clone();
                tokio::spawn(async move { bank.withdraw(u1, a, 10).await })
            })
            .collect();
        let mut succeeded = 0;
        for h in handles {
            if h.await.unwrap().is_ok() {
                succeeded += 1;
            }
        }
        assert_eq!(succeeded, 10);
        assert_eq!(balance(&bank, u1, a).await, 0);
        assert!(bank.verify_chain().await.unwrap().valid);
    }

    #[sqlx::test]
    async fn history_is_paged_and_the_pages_join_up(pool: PgPool) {
        let (bank, u1, a, _, _) = setup(pool).await;
        for i in 1..=7 {
            bank.deposit(a, i * 100).await.unwrap();
        }
        let first = bank.history_page(u1, a, 3, None).await.unwrap();
        assert_eq!(first.transactions.iter().map(|t| t.amount_minor).collect::<Vec<_>>(), vec![700, 600, 500]);
        let second = bank.history_page(u1, a, 3, first.next_before).await.unwrap();
        assert_eq!(second.transactions.iter().map(|t| t.amount_minor).collect::<Vec<_>>(), vec![400, 300, 200]);
        let last = bank.history_page(u1, a, 3, second.next_before).await.unwrap();
        assert_eq!(last.transactions.iter().map(|t| t.amount_minor).collect::<Vec<_>>(), vec![100]);
        assert_eq!(last.next_before, None);
        // A page that ends exactly at the oldest item has no "next".
        let exact = bank.history_page(u1, a, 7, None).await.unwrap();
        assert_eq!((exact.transactions.len(), exact.next_before), (7, None));
    }

    #[sqlx::test]
    async fn anchors_catch_a_chain_that_was_rewritten_with_matching_hashes(pool: PgPool) {
        let (bank, _, a, _, _) = setup(pool.clone()).await;
        bank.deposit(a, 500).await.unwrap();
        let anchor = bank.record_anchor().await.unwrap();
        assert_eq!(anchor.head_index, 1);
        bank.deposit(a, 700).await.unwrap();
        let status = bank.verify_chain().await.unwrap();
        assert!(status.valid);
        assert_eq!(status.anchors_checked, 1);

        // An insider with full database rights rebuilds block 1 AND recomputes every later hash,
        // so the chain is internally consistent again. The anchor still disagrees.
        sqlx::query("ALTER TABLE blocks DISABLE TRIGGER blocks_append_only").execute(&pool).await.unwrap();
        let mut blocks = bank.blocks_page(-1, 100).await.unwrap();
        blocks[1].transaction.as_mut().unwrap().amount_minor = 1;
        let mut prev = blocks[0].hash.clone();
        for b in blocks.iter_mut().skip(1) {
            let rebuilt = chain::build_block(b.index, &prev, b.transaction.clone());
            prev = rebuilt.hash.clone();
            sqlx::query("UPDATE blocks SET prev_hash = $1, hash = $2, amount_minor = $3 WHERE idx = $4")
                .bind(&rebuilt.prev_hash)
                .bind(&rebuilt.hash)
                .bind(b.transaction.as_ref().unwrap().amount_minor)
                .bind(b.index as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        let status = bank.verify_chain().await.unwrap();
        assert_eq!(status.first_bad_block, None); // internally consistent...
        assert_eq!(status.first_bad_anchor, Some(anchor.id)); // ...but it no longer matches what was published
        assert!(!status.valid);
    }

    #[sqlx::test]
    async fn the_chain_is_read_in_pages(pool: PgPool) {
        let (bank, _, a, _, _) = setup(pool).await;
        for _ in 0..5 {
            bank.deposit(a, 100).await.unwrap();
        }
        let first = bank.blocks_page(-1, 2).await.unwrap();
        assert_eq!(first.iter().map(|b| b.index).collect::<Vec<_>>(), vec![0, 1]);
        let next = bank.blocks_page(1, 2).await.unwrap();
        assert_eq!(next.iter().map(|b| b.index).collect::<Vec<_>>(), vec![2, 3]);
        assert_eq!(bank.anchors(10).await.unwrap().len(), 0);
    }
}
