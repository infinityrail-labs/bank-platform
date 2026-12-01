//! A tamper-evident ledger: a hash chain ("blockchain") of every transaction.
//!
//! Each block stores the SHA-256 hash of the block before it. Change or delete
//! any old transaction and its hash changes, which breaks every block after it,
//! so `verify` reports exactly where the history was altered. The database also
//! refuses UPDATE/DELETE on blocks (see the migration), as a second guard.
//!
//! What this is: a private, single-writer chain run by the bank itself, giving
//! tamper EVIDENCE. What it is not: a distributed network or a cryptocurrency.
//! To go further, publish the head hash (see `ChainStatus`) somewhere the bank
//! cannot edit, such as a public blockchain, a notary or a regulator's log.

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::models::Transaction;

/// The "previous hash" of the very first block.
pub const GENESIS_PREV_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Serialize)]
pub struct Block {
    pub index: u64,
    pub prev_hash: String,
    /// None only for the first (genesis) block.
    pub transaction: Option<Transaction>,
    pub hash: String,
}

#[derive(Debug, Serialize)]
pub struct ChainStatus {
    pub valid: bool,
    pub blocks: usize,
    /// Hash of the newest block. Publish this externally to anchor the history.
    pub head_hash: String,
    pub first_bad_block: Option<usize>,
    /// How many recorded anchors were checked against the chain, and the first one that did not match.
    pub anchors_checked: usize,
    pub first_bad_anchor: Option<i64>,
}

/// A head hash recorded at a moment in time. Copies kept OUTSIDE the bank (see
/// `GET /chain/anchors`) make it impossible to rewrite history unnoticed.
#[derive(Debug, Clone, Serialize)]
pub struct Anchor {
    pub id: i64,
    pub head_index: i64,
    pub head_hash: String,
    pub created_at: i64,
}

pub fn genesis() -> Block {
    build_block(0, GENESIS_PREV_HASH, None)
}

/// Make the block at `index` that follows a block whose hash is `prev_hash`.
pub fn build_block(index: u64, prev_hash: &str, transaction: Option<Transaction>) -> Block {
    let hash = hash_block(index, prev_hash, transaction.as_ref());
    Block { index, prev_hash: prev_hash.to_string(), transaction, hash }
}

fn hash_block(index: u64, prev_hash: &str, tx: Option<&Transaction>) -> String {
    let body = match tx {
        None => "genesis".to_string(),
        Some(t) => format!(
            "{}|{}|{}|{}|{}|{}|{}",
            t.id,
            t.account_id,
            t.kind.as_str(),
            t.currency,
            t.amount_minor,
            t.balance_after_minor,
            t.created_at
        ),
    };
    let input = format!("{index}|{prev_hash}|{body}");
    hex::encode(Sha256::digest(input.as_bytes()))
}

/// Checks blocks one at a time, so a huge chain can be verified page by page
/// without holding it all in memory.
pub struct Verifier {
    expected_index: u64,
    prev_hash: String,
    blocks: usize,
    first_bad: Option<usize>,
}

impl Verifier {
    pub fn new() -> Verifier {
        Verifier { expected_index: 0, prev_hash: GENESIS_PREV_HASH.to_string(), blocks: 0, first_bad: None }
    }

    /// Feed the next block, in order.
    pub fn feed(&mut self, block: &Block) {
        if self.first_bad.is_none() {
            let ok = block.index == self.expected_index
                && block.prev_hash == self.prev_hash
                && block.hash == hash_block(block.index, &block.prev_hash, block.transaction.as_ref());
            if !ok {
                self.first_bad = Some(self.blocks);
            }
        }
        self.blocks += 1;
        self.expected_index += 1;
        self.prev_hash = block.hash.clone();
    }

    pub fn finish(self) -> ChainStatus {
        ChainStatus {
            valid: self.first_bad.is_none(),
            blocks: self.blocks,
            head_hash: if self.blocks == 0 { String::new() } else { self.prev_hash },
            first_bad_block: self.first_bad,
            anchors_checked: 0,
            first_bad_anchor: None,
        }
    }
}

/// Re-check a whole chain held in memory.
#[cfg(test)]
pub fn verify(chain: &[Block]) -> ChainStatus {
    let mut verifier = Verifier::new();
    for block in chain {
        verifier.feed(block);
    }
    verifier.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::TransactionKind;
    use uuid::Uuid;

    fn tx(amount: i64) -> Transaction {
        Transaction {
            id: Uuid::new_v4(),
            account_id: Uuid::new_v4(),
            kind: TransactionKind::Deposit,
            currency: "INR".into(),
            amount_minor: amount,
            balance_after_minor: amount,
            created_at: 1,
        }
    }

    fn chain_of(n: usize) -> Vec<Block> {
        let mut chain = vec![genesis()];
        for i in 0..n {
            let last = chain.last().unwrap();
            let next = build_block(last.index + 1, &last.hash.clone(), Some(tx(100 + i as i64)));
            chain.push(next);
        }
        chain
    }

    #[test]
    fn untouched_chain_is_valid() {
        let status = verify(&chain_of(5));
        assert!(status.valid);
        assert_eq!(status.blocks, 6);
    }

    #[test]
    fn editing_an_old_amount_is_detected() {
        let mut chain = chain_of(5);
        chain[2].transaction.as_mut().unwrap().amount_minor = 1;
        assert_eq!(verify(&chain).first_bad_block, Some(2));
    }

    #[test]
    fn deleting_a_block_is_detected() {
        let mut chain = chain_of(5);
        chain.remove(3);
        assert!(!verify(&chain).valid);
    }

    #[test]
    fn rewriting_a_block_and_its_hash_still_breaks_the_next_link() {
        let mut chain = chain_of(5);
        let forged = build_block(2, &chain[1].hash.clone(), Some(tx(999)));
        chain[2] = forged;
        assert_eq!(verify(&chain).first_bad_block, Some(3));
    }
}
