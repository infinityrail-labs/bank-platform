# Experiments: ground rules (including post-quantum ideas)

**Status: one experiment is done (idea 3, `experiments/merkle-proofs/`); ideas 1, 2 and 4 are not started.** This page says *how* we experiment without risking the real system, and records what we know today so an experiment starts from facts. Nothing here is used by the bank service.

## Ground rules
1. **Separate place.** An experiment lives in its own folder `experiments/<name>/` (with its own README and tests) or on its own branch. Production code under `src/` never imports it.
2. **No real or customer data.** Experiments use test mode and fake data only.
3. **The existing ledger is untouched.** No experiment changes how existing blocks are hashed in `chain.rs`. A real change to the ledger format needs a version marker and a migration plan, reviewed like any security change.
4. **Write it down.** Each experiment has a README: the question, the method, how we measure, the result (including failures), and the date. Honest negative results are welcome.
5. **Name the exact thing.** Anything called "quantum-safe" must name the algorithm and the standard, and say what it does **not** protect.
6. **Promotion is a normal pull request**: a design note, tests, and a security review. An experiment is not production just because it works on a laptop.

## What we have today (facts)
| Part | What it uses | Quantum note |
|---|---|---|
| The ledger | a chain of SHA-256 hashes; **no digital signatures** on blocks | hashes are only mildly affected (see below) |
| Webhooks and confirmations | HMAC-SHA256 with a shared secret | symmetric, not the weak point |
| Passwords and the MPIN | Argon2id | not the weak point |
| Sessions | random 256-bit tokens, stored as SHA-256 fingerprints | not the weak point |
| The front door (TLS) | today's standard TLS from Caddy | public-key part is what a future quantum computer could break |

## Quantum computers in plain words
- A large enough quantum computer (none exists today at that scale) could break the **public-key** cryptography used for TLS and digital signatures (RSA, elliptic curves) using **Shor's algorithm**.
- **Hash functions and shared-secret keys** are far less affected. **Grover's algorithm** only gives a square-root speed-up, so SHA-256 keeps about 128 bits of security against it. That is why our hash chain is not the urgent worry.
- **"Harvest now, decrypt later":** someone can record encrypted traffic today and decrypt it years later. This matters for secrets that must stay secret for a long time.
- In **August 2024** NIST published the first post-quantum standards: **FIPS 203** (ML-KEM, key exchange), **FIPS 204** (ML-DSA, signatures) and **FIPS 205** (SLH-DSA, hash-based signatures).

## About the words "quantum blockchain"
That is not a standard term, so the first job of any experiment is to **say which question it asks**:
- **(a) A ledger that stays safe against quantum attackers** (quantum-resistant). This is practical to experiment with today: ideas 1 to 3 below.
- **(b) A ledger run over a quantum network** (quantum communication). This is research-stage with no production tools. For now: reading only.

## Candidate experiments (ideas, not commitments)
1. **Signed anchors.** Anchors are the ledger's head fingerprint, published outside the bank. Sign them with a post-quantum signature (SLH-DSA or ML-DSA) so an outsider can prove *who* published each one. Where: an offline step beside `scripts/publish_anchors.py`.
2. **Hybrid key exchange at the front door.** Try a hybrid classical plus ML-KEM key exchange on the TLS proxy when it supports it, and measure the cost. Where: `Caddyfile` experiments only.
3. **(DONE, see `experiments/merkle-proofs/README.md`)** **Merkle tree over blocks.** Add a tree of hashes so a customer can be given a short proof that one transaction is in the ledger, without the whole chain. Compare its cost to the linear chain. Where: a separate crate in `experiments/`.
4. **Reading list.** Quantum networks and quantum key distribution, with honest notes on what exists and what does not.

## How to start one
Copy the checklist into `experiments/<name>/README.md`: *Question. Method. What we measure. What would make us stop. Result. Date.* Then open a pull request that adds only that folder.
