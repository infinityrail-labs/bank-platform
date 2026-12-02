//! Measures it: how long a proof takes to build and check, how big it is, and how that compares with re-checking a
//! linear hash chain (what the bank's ledger does today). Run:  cargo run --release
use std::time::Instant;

use merkle_proofs::{leaf_hash, proof_bytes, prove, root, verify, Hash};
use sha2::{Digest, Sha256};

fn main() {
    println!("Merkle inclusion proofs vs re-checking a linear hash chain (one laptop, one thread, SHA-256)");
    println!(
        "{:>10} {:>14} {:>12} {:>16} {:>20}",
        "blocks", "build tree (ms)", "proof bytes", "verify proof (us)", "re-check chain (ms)"
    );
    for n in [1_000usize, 10_000, 100_000, 1_000_000] {
        let leaves: Vec<Hash> = (0..n)
            .map(|i| leaf_hash(format!("block {i}").as_bytes()))
            .collect();

        let t = Instant::now();
        let r = root(&leaves);
        let build = t.elapsed().as_secs_f64() * 1e3;

        // A proof for a leaf in the middle (the deepest tree path is similar everywhere).
        let index = n / 2;
        let path = prove(&leaves, index).unwrap();
        let t = Instant::now();
        let mut ok = true;
        for _ in 0..1_000 {
            ok &= verify(&leaves[index], &path, &r);
        }
        let verify_us = t.elapsed().as_secs_f64() * 1e6 / 1_000.0;
        assert!(ok);

        // What a linear chain needs: hash every block once, from the start.
        let t = Instant::now();
        let mut running: Hash = [0u8; 32];
        for leaf in &leaves {
            let mut h = Sha256::new();
            h.update(running);
            h.update(leaf);
            running = h.finalize().into();
        }
        let chain = t.elapsed().as_secs_f64() * 1e3;
        std::hint::black_box(running);

        println!(
            "{n:>10} {build:>14.1} {:>12} {verify_us:>16.2} {chain:>20.1}",
            proof_bytes(&path)
        );
    }
}
