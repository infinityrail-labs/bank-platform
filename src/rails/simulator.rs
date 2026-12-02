//! A pretend bank, used for ALL test-mode traffic.
//!
//! It never talks to anything. How it answers is decided by the destination, so a client
//! developer can trigger every outcome without any setup:
//!
//! UPI payouts and collections (by the VPA):
//!     anything@fail      refused
//!     anything@pending   accepted, stays `processing` until you settle it with the sandbox endpoints
//!     anything@timeout   no answer (the unclear case)
//!     anything@down      the bank could not be reached, nothing was sent (safe to try another bank)
//!     anything else      succeeds immediately
//!
//! Bank-account payouts (by the account number):
//!     starts with 000    refused
//!     starts with 111    accepted, stays `processing` until you settle it with the sandbox endpoints
//!     starts with 999    no answer (the unclear case)
//!     starts with 888    the bank could not be reached, nothing was sent
//!     anything else      succeeds immediately

use async_trait::async_trait;
use axum::http::HeaderMap;
use uuid::Uuid;

use super::{CollectionRequest, Destination, PayoutRequest, Rail, RailAck, RailError, RailEvent};

pub struct Simulator;

impl Simulator {
    pub fn new() -> Simulator {
        Simulator
    }
}

fn reference() -> String {
    format!("SIM{}", &Uuid::new_v4().simple().to_string()[..12])
}

/// What the magic value in a VPA or account number asks for.
enum Behaviour {
    Settle,
    Pend,
    Refuse,
    NoAnswer,
    Down,
}

fn behaviour_for_vpa(vpa: &str) -> Behaviour {
    match vpa.rsplit('@').next() {
        Some("fail") => Behaviour::Refuse,
        Some("pending") => Behaviour::Pend,
        Some("timeout") => Behaviour::NoAnswer,
        Some("down") => Behaviour::Down,
        _ => Behaviour::Settle,
    }
}

fn behaviour_for_account(number: &str) -> Behaviour {
    if number.starts_with("000") {
        Behaviour::Refuse
    } else if number.starts_with("111") {
        Behaviour::Pend
    } else if number.starts_with("999") {
        Behaviour::NoAnswer
    } else if number.starts_with("888") {
        Behaviour::Down
    } else {
        Behaviour::Settle
    }
}

fn answer(behaviour: Behaviour) -> Result<RailAck, RailError> {
    match behaviour {
        Behaviour::Settle => Ok(RailAck::Settled { reference: reference() }),
        Behaviour::Pend => Ok(RailAck::Accepted { reference: reference() }),
        Behaviour::Refuse => Err(RailError::Rejected("simulated refusal".into())),
        Behaviour::NoAnswer => Err(RailError::Unavailable("simulated timeout".into())),
        Behaviour::Down => Err(RailError::NotSent("simulated outage, nothing was sent".into())),
    }
}

#[async_trait]
impl Rail for Simulator {
    fn name(&self) -> &'static str {
        "simulator"
    }

    async fn submit_payout(&self, request: &PayoutRequest) -> Result<RailAck, RailError> {
        answer(match &request.destination {
            Destination::Vpa { vpa } => behaviour_for_vpa(vpa),
            Destination::BankAccount { account_number, .. } => behaviour_for_account(account_number),
        })
    }

    async fn request_collection(&self, request: &CollectionRequest) -> Result<RailAck, RailError> {
        answer(behaviour_for_vpa(&request.payer_vpa))
    }

    /// The simulator has no callbacks: in test mode you drive results with the sandbox endpoints.
    fn parse_callback(&self, _headers: &HeaderMap, _body: &[u8]) -> Result<RailEvent, RailError> {
        Err(RailError::Rejected("the simulator does not send callbacks".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::RailKind;
    use super::*;

    async fn payout_to(destination: Destination) -> Result<RailAck, RailError> {
        let kind = if matches!(destination, Destination::Vpa { .. }) { RailKind::Upi } else { RailKind::Imps };
        Simulator::new()
            .submit_payout(&PayoutRequest { payout_id: Uuid::new_v4(), rail: kind, amount_minor: 100, destination })
            .await
    }

    fn vpa(v: &str) -> Destination {
        Destination::Vpa { vpa: v.into() }
    }
    fn acct(n: &str) -> Destination {
        Destination::BankAccount { account_number: n.into(), ifsc: "SIMF0000001".into(), name: "A".into() }
    }

    #[tokio::test]
    async fn magic_vpas_choose_the_outcome() {
        assert!(matches!(payout_to(vpa("a@okbank")).await, Ok(RailAck::Settled { .. })));
        assert!(matches!(payout_to(vpa("a@pending")).await, Ok(RailAck::Accepted { .. })));
        assert!(matches!(payout_to(vpa("a@fail")).await, Err(RailError::Rejected(_))));
        assert!(matches!(payout_to(vpa("a@timeout")).await, Err(RailError::Unavailable(_))));
        assert!(matches!(payout_to(vpa("a@down")).await, Err(RailError::NotSent(_))));
    }

    #[tokio::test]
    async fn magic_account_numbers_choose_the_outcome() {
        assert!(matches!(payout_to(acct("123456789")).await, Ok(RailAck::Settled { .. })));
        assert!(matches!(payout_to(acct("111456789")).await, Ok(RailAck::Accepted { .. })));
        assert!(matches!(payout_to(acct("000456789")).await, Err(RailError::Rejected(_))));
        assert!(matches!(payout_to(acct("999456789")).await, Err(RailError::Unavailable(_))));
    }

    #[tokio::test]
    async fn collections_follow_the_payer_vpa() {
        let ask = |v: &str| CollectionRequest { collection_id: Uuid::new_v4(), amount_minor: 100, payer_vpa: v.into() };
        assert!(matches!(Simulator::new().request_collection(&ask("p@okbank")).await, Ok(RailAck::Settled { .. })));
        assert!(matches!(Simulator::new().request_collection(&ask("p@fail")).await, Err(RailError::Rejected(_))));
    }
}
