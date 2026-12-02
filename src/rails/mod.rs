//! Rails: the roads money travels on outside this system (UPI, IMPS, NEFT, RTGS).
//!
//! This software does NOT connect to NPCI or to the card networks. A licensed bank (or its
//! payment provider) does. To use a real rail you write one small adapter for that bank:
//! implement the `Rail` trait below, register it, and nothing else in the platform changes.
//! The built-in `Simulator` plays the bank, so client companies can integrate and test
//! today. See docs/RAILS.md for the step by step guide to writing an adapter.
//!
//! What an adapter promises:
//!
//! - `submit_payout` and `request_collection` return quickly with one of these answers:
//!   `Settled` (done already), `Accepted` (the bank has it, the final result comes later as a
//!   callback), `Rejected` (the bank definitely said NO, so we put the money back) or
//!   `Unavailable` (no clear answer, e.g. a timeout; the payment may or may not have happened,
//!   so the money stays held for a person to decide).
//! - When several banks serve the same rail, the platform picks the cheapest healthy one and moves on
//!   to the next ONLY after `NotSent`. After `Rejected` it stops (another bank would refuse too), and
//!   after `Unavailable` it stops (the first bank may have sent it; a second payment could pay twice).
//! - `parse_callback` checks the bank's signature on an incoming message and turns it into a
//!   `RailEvent`. An adapter that cannot prove a message is genuine must refuse it.

// The adapter surface (request/event types, registration) is what partner-bank adapters and the
// tests use. A build with no live adapter registered does not touch all of it.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::errors::BankError;
use crate::models::Cents;
use crate::upi::validate_vpa;

pub mod router;
pub mod simulator;
pub use router::{RouteRule, Router};
pub use simulator::Simulator;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RailKind {
    Upi,
    Imps,
    Neft,
    Rtgs,
}

impl RailKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            RailKind::Upi => "upi",
            RailKind::Imps => "imps",
            RailKind::Neft => "neft",
            RailKind::Rtgs => "rtgs",
        }
    }

    /// (smallest, largest) amount in paise. These follow the public scheme limits and your
    /// partner bank may set tighter ones: change them here to match your agreement.
    pub fn limits(&self) -> (Cents, Cents) {
        match self {
            RailKind::Upi => (100, 10_000_000),             // Rs 1 to Rs 1,00,000
            RailKind::Imps => (100, 50_000_000),            // Rs 1 to Rs 5,00,000
            RailKind::Neft => (100, 10_000_000_000),        // Rs 1 to Rs 10 crore
            RailKind::Rtgs => (20_000_000, 10_000_000_000), // Rs 2,00,000 minimum
        }
    }
}

/// Where a payout goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Destination {
    Vpa { vpa: String },
    BankAccount { account_number: String, ifsc: String, name: String },
}

/// Check that a payout is sensible for its rail BEFORE any money moves.
pub fn validate_payout(
    rail: RailKind,
    amount: Cents,
    currency: &str,
    destination: &Destination,
) -> Result<(), BankError> {
    if currency != "INR" {
        return Err(BankError::InvalidRail); // these rails move rupees only
    }
    let (min, max) = rail.limits();
    if amount < min || amount > max {
        return Err(BankError::InvalidRail);
    }
    match (rail, destination) {
        (RailKind::Upi, Destination::Vpa { vpa }) => validate_vpa(vpa).map_err(|_| BankError::InvalidDestination),
        (RailKind::Imps | RailKind::Neft | RailKind::Rtgs, Destination::BankAccount { account_number, ifsc, name }) => {
            let account_ok =
                (9..=18).contains(&account_number.len()) && account_number.chars().all(|c| c.is_ascii_digit());
            // IFSC: 4 letters, a zero, then 6 letters or digits.
            let b = ifsc.as_bytes();
            let ifsc_ok = b.len() == 11
                && b[..4].iter().all(u8::is_ascii_uppercase)
                && b[4] == b'0'
                && b[5..].iter().all(u8::is_ascii_alphanumeric);
            let name_ok = !name.trim().is_empty() && name.len() <= 100;
            if account_ok && ifsc_ok && name_ok {
                Ok(())
            } else {
                Err(BankError::InvalidDestination)
            }
        }
        _ => Err(BankError::InvalidDestination),
    }
}

pub struct PayoutRequest {
    pub payout_id: Uuid,
    pub rail: RailKind,
    pub amount_minor: Cents,
    pub destination: Destination,
}

pub struct CollectionRequest {
    pub collection_id: Uuid,
    pub amount_minor: Cents,
    pub payer_vpa: String,
}

/// The rail's immediate answer.
#[derive(Debug, PartialEq, Eq)]
pub enum RailAck {
    Settled { reference: String },
    Accepted { reference: String },
}

#[derive(Debug, PartialEq, Eq)]
pub enum RailError {
    /// The rail definitely refused (for example the beneficiary does not exist). Another bank would
    /// refuse too, so the platform does NOT try one.
    Rejected(String),
    /// The request provably never left us: the connection could not be opened, or the adapter's own
    /// circuit breaker is open. Safe to try another bank. Say this ONLY when you are certain nothing was sent.
    NotSent(String),
    /// No clear answer. The payment may or may not have happened.
    Unavailable(String),
}

/// A message from the rail about something that was in flight.
#[derive(Debug, PartialEq, Eq)]
pub enum RailEvent {
    PayoutSettled { payout_id: Uuid, reference: String },
    PayoutFailed { payout_id: Uuid, reason: String },
    CollectionSucceeded { collection_id: Uuid, reference: String },
    CollectionFailed { collection_id: Uuid, reason: String },
}

#[async_trait]
pub trait Rail: Send + Sync {
    /// Short unique name, used in the callback URL: POST /rails/<name>/callback
    fn name(&self) -> &'static str;
    async fn submit_payout(&self, request: &PayoutRequest) -> Result<RailAck, RailError>;
    async fn request_collection(&self, request: &CollectionRequest) -> Result<RailAck, RailError>;
    /// Verify the bank's signature and decode the message. Refuse anything you cannot prove genuine.
    fn parse_callback(&self, headers: &HeaderMap, body: &[u8]) -> Result<RailEvent, RailError>;
}

/// Which adapter handles which rail, per mode.
pub struct Rails {
    sandbox: Arc<dyn Rail>,
    live: HashMap<RailKind, Vec<Arc<dyn Rail>>>,
}

impl Rails {
    /// Starts with only the simulator. Test mode always uses it; live mode has NO rails until
    /// you register real adapters, so nothing can pretend to move real money.
    pub fn new() -> Rails {
        Rails { sandbox: Arc::new(Simulator::new()), live: HashMap::new() }
    }

    /// Connect a bank to a rail. Register several for the same rail to route between them;
    /// their names must differ.
    pub fn register_live(&mut self, kind: RailKind, adapter: Arc<dyn Rail>) {
        self.live.entry(kind).or_default().push(adapter);
    }

    pub fn sandbox(&self) -> Arc<dyn Rail> {
        self.sandbox.clone()
    }

    /// Every live bank connected to this rail (empty if none).
    pub fn live_adapters(&self, kind: RailKind) -> Vec<Arc<dyn Rail>> {
        self.live.get(&kind).cloned().unwrap_or_default()
    }

    /// A registered live adapter, found by name (for inbound callbacks).
    pub fn live_by_name(&self, name: &str) -> Option<Arc<dyn Rail>> {
        self.live.values().flatten().find(|a| a.name() == name).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bank(number: &str, ifsc: &str) -> Destination {
        Destination::BankAccount { account_number: number.into(), ifsc: ifsc.into(), name: "Asha Rao".into() }
    }
    fn vpa(v: &str) -> Destination {
        Destination::Vpa { vpa: v.into() }
    }

    #[test]
    fn upi_needs_a_vpa_and_a_sane_amount() {
        assert!(validate_payout(RailKind::Upi, 50_000, "INR", &vpa("asha@okbank")).is_ok());
        assert_eq!(validate_payout(RailKind::Upi, 50, "INR", &vpa("asha@okbank")), Err(BankError::InvalidRail));
        assert_eq!(validate_payout(RailKind::Upi, 10_000_001, "INR", &vpa("asha@okbank")), Err(BankError::InvalidRail));
        assert_eq!(validate_payout(RailKind::Upi, 50_000, "USD", &vpa("asha@okbank")), Err(BankError::InvalidRail));
        assert_eq!(
            validate_payout(RailKind::Upi, 50_000, "INR", &vpa("not a vpa")),
            Err(BankError::InvalidDestination)
        );
        assert_eq!(
            validate_payout(RailKind::Upi, 50_000, "INR", &bank("123456789", "HDFC0001234")),
            Err(BankError::InvalidDestination)
        );
    }

    #[test]
    fn bank_rails_need_a_valid_account_and_ifsc() {
        assert!(validate_payout(RailKind::Imps, 1_000_000, "INR", &bank("123456789012", "HDFC0001234")).is_ok());
        for (number, ifsc) in [
            ("123", "HDFC0001234"),
            ("12345678901234567890", "HDFC0001234"),
            ("12345678a", "HDFC0001234"),
            ("123456789", "hdfc0001234"),
            ("123456789", "HDFC1001234"),
            ("123456789", "HDFC000123"),
        ] {
            assert_eq!(
                validate_payout(RailKind::Imps, 1_000_000, "INR", &bank(number, ifsc)),
                Err(BankError::InvalidDestination),
                "{number} {ifsc}"
            );
        }
        assert_eq!(validate_payout(RailKind::Imps, 1_000_000, "INR", &vpa("a@b")), Err(BankError::InvalidDestination));
    }

    #[test]
    fn each_rail_has_its_own_limits() {
        let dest = bank("123456789012", "HDFC0001234");
        assert!(validate_payout(RailKind::Imps, 50_000_000, "INR", &dest).is_ok());
        assert_eq!(validate_payout(RailKind::Imps, 50_000_001, "INR", &dest), Err(BankError::InvalidRail));
        assert!(validate_payout(RailKind::Neft, 60_000_000, "INR", &dest).is_ok());
        assert_eq!(validate_payout(RailKind::Rtgs, 19_999_999, "INR", &dest), Err(BankError::InvalidRail));
        assert!(validate_payout(RailKind::Rtgs, 20_000_000, "INR", &dest).is_ok());
    }

    #[test]
    fn destinations_deserialize_from_plain_json() {
        let a: Destination = serde_json::from_str(r#"{"vpa":"asha@okbank"}"#).unwrap();
        assert_eq!(a, vpa("asha@okbank"));
        let b: Destination =
            serde_json::from_str(r#"{"account_number":"123456789012","ifsc":"HDFC0001234","name":"Asha Rao"}"#)
                .unwrap();
        assert_eq!(b, bank("123456789012", "HDFC0001234"));
        assert!(serde_json::from_str::<Destination>(r#"{"nothing":1}"#).is_err());
    }

    #[test]
    fn test_mode_uses_the_simulator_and_live_mode_has_nothing_until_registered() {
        let rails = Rails::new();
        assert_eq!(rails.sandbox().name(), "simulator");
        assert!(rails.live_adapters(RailKind::Upi).is_empty());
        assert!(rails.live_by_name("simulator").is_none());
    }
}
