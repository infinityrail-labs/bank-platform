//! The data the bank stores. No logic here.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Money is ALWAYS a whole number of MINOR units of the account's currency:
/// cents (USD), paise (INR), yen (JPY, no minor unit), fils (KWD, 3 digits).
/// Never use floating point for money: 0.1 + 0.2 != 0.3.
pub type Cents = i64;

#[derive(Debug, Clone, Serialize)]
pub struct Account {
    pub id: Uuid,
    /// The customer who owns this account. Not sent in API responses.
    #[serde(skip)]
    pub user_id: Uuid,
    pub owner: String,
    /// ISO 4217 code, e.g. "INR", "USD", "JPY".
    pub currency: String,
    /// How many digits the minor unit has (USD 2, JPY 0, KWD 3).
    pub minor_unit_digits: u32,
    pub balance_minor: Cents,
    /// active, frozen (money can come in but not go out) or closed.
    pub status: String,
    pub frozen_reason: Option<String>,
    /// Largest single payment out, if limited.
    pub per_txn_limit_minor: Option<Cents>,
    /// Largest total out in any 24 hours, if limited.
    pub daily_limit_minor: Option<Cents>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransactionKind {
    Deposit,
    Withdrawal,
    TransferIn,
    TransferOut,
    /// Money sent back to a customer's card.
    Refund,
    /// A refund that did not go through, put back.
    RefundReversal,
    /// Amount held or taken because the cardholder's bank disputed a payment.
    Chargeback,
    /// A dispute we won: the held amount is given back.
    ChargebackReversal,
    /// Money taken back from a customer who owed the bank (see receivables).
    Recovery,
    /// Money sent out through a rail (UPI, IMPS, NEFT, RTGS).
    Payout,
    /// A payout the rail refused, put back.
    PayoutReversal,
    /// Money received through a rail (UPI collect).
    Collection,
    /// A fee taken from a client's account.
    Fee,
    /// The platform's income from a fee (on the platform's own fee account).
    FeeIncome,
    /// A fee given back (the payout it belonged to failed).
    FeeReversal,
    /// The platform's income reversed.
    FeeIncomeReversal,
}

impl TransactionKind {
    pub fn parse(text: &str) -> Option<TransactionKind> {
        match text {
            "deposit" => Some(TransactionKind::Deposit),
            "withdrawal" => Some(TransactionKind::Withdrawal),
            "transfer_in" => Some(TransactionKind::TransferIn),
            "transfer_out" => Some(TransactionKind::TransferOut),
            "refund" => Some(TransactionKind::Refund),
            "refund_reversal" => Some(TransactionKind::RefundReversal),
            "chargeback" => Some(TransactionKind::Chargeback),
            "chargeback_reversal" => Some(TransactionKind::ChargebackReversal),
            "recovery" => Some(TransactionKind::Recovery),
            "payout" => Some(TransactionKind::Payout),
            "payout_reversal" => Some(TransactionKind::PayoutReversal),
            "collection" => Some(TransactionKind::Collection),
            "fee" => Some(TransactionKind::Fee),
            "fee_income" => Some(TransactionKind::FeeIncome),
            "fee_reversal" => Some(TransactionKind::FeeReversal),
            "fee_income_reversal" => Some(TransactionKind::FeeIncomeReversal),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            TransactionKind::Deposit => "deposit",
            TransactionKind::Withdrawal => "withdrawal",
            TransactionKind::TransferIn => "transfer_in",
            TransactionKind::TransferOut => "transfer_out",
            TransactionKind::Refund => "refund",
            TransactionKind::RefundReversal => "refund_reversal",
            TransactionKind::Chargeback => "chargeback",
            TransactionKind::ChargebackReversal => "chargeback_reversal",
            TransactionKind::Recovery => "recovery",
            TransactionKind::Payout => "payout",
            TransactionKind::PayoutReversal => "payout_reversal",
            TransactionKind::Collection => "collection",
            TransactionKind::Fee => "fee",
            TransactionKind::FeeIncome => "fee_income",
            TransactionKind::FeeReversal => "fee_reversal",
            TransactionKind::FeeIncomeReversal => "fee_income_reversal",
        }
    }
}

/// One line of the statement. Transactions are only ever added, never edited
/// or deleted - that is what makes a ledger auditable.
#[derive(Debug, Clone, Serialize)]
pub struct Transaction {
    pub id: Uuid,
    pub account_id: Uuid,
    pub kind: TransactionKind,
    pub currency: String,
    pub amount_minor: Cents,
    pub balance_after_minor: Cents,
    /// Seconds since 1970-01-01 UTC.
    pub created_at: u64,
}

/// What a transfer returns (and what we remember for repeated requests).
/// For a cross-currency transfer, `debited` and `credited` differ.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferReceipt {
    pub from_currency: String,
    pub to_currency: String,
    pub debited_minor: Cents,
    pub credited_minor: Cents,
    pub from_balance_minor: Cents,
    pub to_balance_minor: Cents,
}
