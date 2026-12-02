//! Who may send money out, and how much. Enforced inside the same database transaction that
//! moves the money, with the account row locked, so two simultaneous requests cannot both
//! slip under a limit.
//!
//! What counts as "outgoing" for the 24-hour totals: withdrawals, transfers out and payouts
//! (a payout that was reversed is taken off again). Fees, refunds, chargebacks and recoveries are
//! the bank's own actions on an account and are never blocked by a freeze or a limit.

use sqlx::{PgConnection, Row};

use crate::errors::BankError;
use crate::models::{Account, Cents};

const DAY_SECS: i64 = 24 * 3600;

/// Total sent out of this account in the last 24 hours.
pub async fn outflow_last_day(conn: &mut PgConnection, account_id: uuid::Uuid, now: i64) -> Result<Cents, BankError> {
    let total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(CASE WHEN kind IN ('withdrawal', 'transfer_out', 'payout') THEN amount_minor
                                  WHEN kind = 'payout_reversal' THEN -amount_minor
                                  ELSE 0 END), 0)::bigint
         FROM blocks WHERE account_id = $1 AND created_at >= $2",
    )
    .bind(account_id)
    .bind(now - DAY_SECS)
    .fetch_one(&mut *conn)
    .await?;
    Ok(total.max(0))
}

/// Total sent out of ALL of this customer's accounts of one currency in the last 24 hours. It counts every outgoing
/// movement, including transfers between the customer's own accounts: a cap should be hard to slip under by shuffling money.
pub async fn outflow_last_day_for_customer(
    conn: &mut PgConnection,
    user_id: uuid::Uuid,
    currency: &str,
    now: i64,
) -> Result<Cents, BankError> {
    let total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(CASE WHEN b.kind IN ('withdrawal', 'transfer_out', 'payout') THEN b.amount_minor
                                  WHEN b.kind = 'payout_reversal' THEN -b.amount_minor
                                  ELSE 0 END), 0)::bigint
         FROM blocks b JOIN accounts a ON a.id = b.account_id
         WHERE a.user_id = $1 AND a.currency = $2 AND b.created_at >= $3",
    )
    .bind(user_id)
    .bind(currency)
    .bind(now - DAY_SECS)
    .fetch_one(&mut *conn)
    .await?;
    Ok(total.max(0))
}

/// Can `amount` leave this account now? Call it with the account already locked.
pub async fn check_outflow_in(
    conn: &mut PgConnection,
    account: &Account,
    amount: Cents,
    now: i64,
) -> Result<(), BankError> {
    match account.status.as_str() {
        "active" => {}
        "frozen" => return Err(BankError::AccountFrozen),
        _ => return Err(BankError::AccountClosed),
    }
    if account.per_txn_limit_minor.is_some_and(|limit| amount > limit) {
        return Err(BankError::LimitExceeded);
    }
    let sent_today = outflow_last_day(conn, account.id, now).await?;
    if account.daily_limit_minor.is_some_and(|limit| sent_today + amount > limit) {
        return Err(BankError::LimitExceeded);
    }

    // One cap for the whole customer. We lock the customer's row first, so two accounts of the same customer
    // cannot each slip under the cap at the same moment. (Always accounts first, then the customer: one order, no deadlock.)
    let customer_cap: Option<Cents> =
        sqlx::query_scalar("SELECT daily_limit_minor FROM users WHERE id = $1 FOR UPDATE")
            .bind(account.user_id)
            .fetch_one(&mut *conn)
            .await?;
    if let Some(limit) = customer_cap {
        let sent = outflow_last_day_for_customer(conn, account.user_id, &account.currency, now).await?;
        if sent + amount > limit {
            return Err(BankError::LimitExceeded);
        }
    }

    // A client's customer who has not passed KYC gets the client's (usually low) cap.
    let row = sqlx::query(
        "SELECT u.kyc_status, t.unverified_daily_limit_minor AS cap
         FROM users u LEFT JOIN tenants t ON t.id = u.tenant_id WHERE u.id = $1",
    )
    .bind(account.user_id)
    .fetch_one(&mut *conn)
    .await?;
    let kyc: String = row.try_get("kyc_status")?;
    let cap: Option<Cents> = row.try_get("cap")?;
    if let Some(cap) = cap {
        if kyc != "verified" && sent_today + amount > cap {
            return Err(BankError::KycRequired);
        }
    }
    Ok(())
}
