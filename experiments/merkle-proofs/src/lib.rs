//! A Merkle tree over ledger blocks, with short inclusion proofs.
//!
//! The question: can we give a customer a SHORT proof that one transaction is in the ledger, without sending the whole
//! chain? A Merkle tree does that with about log2(N) hashes. This follows the shape of RFC 6962 (Certificate
//! Transparency): a leaf hash is `SHA-256(0x00 || data)` and an inner hash is `SHA-256(0x01 || left || right)`. The two
//! prefixes make a leaf and an inner node impossible to confuse (the "second preimage" trick), and an odd node at a level
//! is promoted unchanged, as in RFC 6962's tree-head definition (the largest power of two splits the list).
//!
//! What it is NOT: it is not a signature, it does not by itself make anything "quantum-safe", and it does not change the
//! bank's existing hash chain. Its only cryptographic ingredient is SHA-256, which a quantum computer is only
//! expected to weaken (Grover's algorithm: about 128 bits of security left), not break.

use sha2::{Digest, Sha256};

pub type Hash = [u8; 32];

pub fn leaf_hash(data: &[u8]) -> Hash {
    let mut h = Sha256::new();
    h.update([0x00]);
    h.update(data);
    h.finalize().into()
}

fn node_hash(left: &Hash, right: &Hash) -> Hash {
    let mut h = Sha256::new();
    h.update([0x01]);
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// The largest power of two strictly less than `n` (n >= 2).
fn split(n: usize) -> usize {
    let mut k = 1;
    while k * 2 < n {
        k *= 2;
    }
    k
}

/// The root hash of the leaf hashes `leaves` (RFC 6962 "Merkle Tree Hash"). The root of no leaves is SHA-256 of nothing.
pub fn root(leaves: &[Hash]) -> Hash {
    match leaves.len() {
        0 => Sha256::digest([]).into(),
        1 => leaves[0],
        n => {
            let k = split(n);
            node_hash(&root(&leaves[..k]), &root(&leaves[k..]))
        }
    }
}

/// One step of a proof: the sibling hash, and which side it is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub sibling: Hash,
    pub sibling_is_left: bool,
}

/// The audit path for leaf `index` (RFC 6962 "Merkle audit path"), from the leaf upwards.
pub fn prove(leaves: &[Hash], index: usize) -> Option<Vec<Step>> {
    if index >= leaves.len() {
        return None;
    }
    if leaves.len() == 1 {
        return Some(vec![]);
    }
    let k = split(leaves.len());
    let (mut path, sibling, sibling_is_left) = if index < k {
        (prove(&leaves[..k], index)?, root(&leaves[k..]), false)
    } else {
        (prove(&leaves[k..], index - k)?, root(&leaves[..k]), true)
    };
    path.push(Step {
        sibling,
        sibling_is_left,
    });
    Some(path)
}

/// Does `leaf` (already hashed) together with `path` produce exactly `expected_root`?
pub fn verify(leaf: &Hash, path: &[Step], expected_root: &Hash) -> bool {
    let mut current = *leaf;
    for step in path {
        current = if step.sibling_is_left {
            node_hash(&step.sibling, &current)
        } else {
            node_hash(&current, &step.sibling)
        };
    }
    &current == expected_root
}

/// The size of a proof when sent: 32 bytes per step (plus one direction bit each, which we count as a byte).
pub fn proof_bytes(path: &[Step]) -> usize {
    path.len() * 33
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaves(n: usize) -> Vec<Hash> {
        (0..n)
            .map(|i| leaf_hash(format!("block {i}").as_bytes()))
            .collect()
    }

    #[test]
    fn every_leaf_of_every_tree_size_up_to_130_proves_and_verifies() {
        for n in 1..=130 {
            let l = leaves(n);
            let r = root(&l);
            for i in 0..n {
                let path = prove(&l, i).unwrap();
                assert!(verify(&l[i], &path, &r), "n={n} i={i}");
            }
        }
    }

    #[test]
    fn a_proof_for_a_leaf_that_is_not_there_or_not_that_leaf_fails() {
        let l = leaves(37);
        let r = root(&l);
        let path = prove(&l, 12).unwrap();
        assert!(
            !verify(&leaf_hash(b"block 13"), &path, &r),
            "a different leaf"
        );
        assert!(!verify(&leaf_hash(b"forged"), &path, &r), "a made-up leaf");
        assert!(prove(&l, 37).is_none(), "index out of range");
    }

    #[test]
    fn changing_any_block_or_any_proof_step_is_detected() {
        let l = leaves(50);
        let r = root(&l);
        let mut tampered = l.clone();
        tampered[20] = leaf_hash(b"block 20, edited");
        assert_ne!(root(&tampered), r, "an edited block changes the root");

        let mut path = prove(&l, 7).unwrap();
        path[2].sibling[0] ^= 1;
        assert!(!verify(&l[7], &path, &r), "a flipped bit in the proof");
        let mut path = prove(&l, 7).unwrap();
        path[1].sibling_is_left = !path[1].sibling_is_left;
        assert!(!verify(&l[7], &path, &r), "a flipped direction");
        let mut path = prove(&l, 7).unwrap();
        path.pop();
        assert!(!verify(&l[7], &path, &r), "a shortened proof");
    }

    #[test]
    fn a_leaf_cannot_pretend_to_be_an_inner_node() {
        // Without the 0x00 / 0x01 prefixes, the two children's bytes could be passed off as one "leaf".
        let l = leaves(2);
        let r = root(&l);
        let fake_leaf_data = [l[0].as_slice(), l[1].as_slice()].concat();
        assert_ne!(leaf_hash(&fake_leaf_data), r);
    }

    #[test]
    fn known_answers_so_the_format_cannot_drift() {
        // SHA-256 of the empty input, and the RFC 6962 hash of a single empty leaf.
        assert_eq!(
            hex::encode(root(&[])),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex::encode(leaf_hash(b"")),
            "6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d"
        );
    }

    #[test]
    fn proofs_are_logarithmic() {
        let l = leaves(1_000);
        let path = prove(&l, 500).unwrap();
        assert!(
            path.len() <= 10,
            "1000 leaves need at most ceil(log2 1000) = 10 steps, got {}",
            path.len()
        );
    }
}
