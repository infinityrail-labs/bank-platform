//! Things a person must look at, in one shape, whatever part of the bank they came from.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::models::Cents;

/// One payment, refund, dispute or bank confirmation that a person must resolve.
#[derive(Debug, Serialize)]
pub struct ReviewItem {
    /// "payment", "refund", "dispute" or "upi_confirmation".
    pub kind: &'static str,
    pub id: Uuid,
    pub provider_id: Option<String>,
    pub amount_minor: Cents,
    pub currency: String,
    /// Why it is here, in plain words.
    pub reason: String,
}

/// What an administrator decides about a review item.
#[derive(Debug, Deserialize)]
pub struct Resolution {
    /// The decision, e.g. "credit", "reject", "confirm_processed", "mark_failed", "retry_hold", "dismiss".
    pub action: String,
    /// Needed only by "credit" on a UPI confirmation: the INR account to credit.
    pub account_id: Option<Uuid>,
    /// Why. Kept in the audit log.
    pub note: Option<String>,
}
