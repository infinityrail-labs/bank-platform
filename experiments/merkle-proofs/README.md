# Experiment: Merkle inclusion proofs over ledger blocks

**Status:** finished as an experiment. Not used by the bank service. Date: 2026-12-02.

## Question
Can a customer be given a SHORT proof that one transaction is part of the ledger, without receiving or re-checking the
whole chain, using only a hash function?

## Method
A Merkle tree in the shape of RFC 6962 (Certificate Transparency): leaf hash = SHA-256(0x00 || data), inner hash =
SHA-256(0x01 || left || right); the list splits at the largest power of two. `prove` makes the audit path, `verify`
checks a leaf against a root. The only ingredient is SHA-256 (FIPS 180-4). The crate has one dependency (`sha2`) and
its own lock file, and nothing in `src/` imports it.

## What we measured (`cargo run --release`, one laptop, one thread)
| Blocks | Build tree once | Proof size | Verify one proof | Re-check a linear chain |
|---:|---:|---:|---:|---:|
| 1,000 | 0.1 ms | 330 bytes | 1.0 us | 0.1 ms |
| 10,000 | 1.1 ms | 462 bytes | 1.4 us | 0.9 ms |
| 100,000 | 10.6 ms | 561 bytes | 1.7 us | 8.7 ms |
| 1,000,000 | 107.9 ms | 660 bytes | 2.0 us | 87.5 ms |

"Re-check a linear chain" means hashing every block once from the start, which is what the bank's ledger verification
does today. It is a cost estimate for the hashing alone, not a measurement of the bank's own code (which also reads
the database).

## Result
- A proof grows with log2(N): 660 bytes for a million blocks. Verifying it takes about 2 microseconds, about 40,000
  times less work than re-hashing a million blocks.
- Building the whole tree is **linear** and costs about as much as one full chain re-check. A real service would build
  it incrementally (an append-only tree, as in RFC 6962) rather than from scratch each time. We did not try that.
- Tampering is detected in every case the tests try: an edited block, a flipped bit or direction in the proof, a
  shortened proof, a made-up leaf. Every leaf of every tree size from 1 to 130 proves and verifies.

## What this does NOT show
- It does **not** make the bank quantum-safe. A Merkle root proves "this leaf is in the tree that has this root"; it
  says nothing about WHO published the root. To trust a root you still need a signature or a copy kept somewhere safe
  (see idea 1 in `docs/EXPERIMENTS.md`, signed anchors).
- On quantum computers: SHA-256 is expected to keep about 128 bits of security against Grover's algorithm, so a
  hash-only structure like this is among the least exposed parts. That is a statement about the hash, not a claim
  that the bank is "quantum-safe".
- The existing ledger format is untouched. Putting a tree root into the ledger or the anchors would be a format
  change: it needs a version marker, a migration plan and a security review (ground rule 3 and 6).

## What would stop us / what promotion needs
Promotion needs a design note for an incremental (append-only) tree, a customer-facing proof format, tests against
the real block data, and review. We would stop if the incremental version cost more than the benefit for real
customers, who today rarely ask for such a proof.

## Run it
```bash
cd experiments/merkle-proofs
cargo test
cargo run --release
```
