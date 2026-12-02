# Changelog

All notable changes to this repository are written here. The format follows [Keep a Changelog](https://keepachangelog.com), and versions follow [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- `experiments/merkle-proofs`: an isolated experiment on short inclusion proofs (RFC 6962 style Merkle tree, SHA-256 only). 660-byte proofs for a million blocks, verified in about 2 microseconds. Not used by the service and not a quantum-safety claim; see its README.
- **PDF account statements**: `GET /accounts/{id}/statement.pdf` (customer sign-in, latest transactions up to 200, newest first). Dependency-free PDF writer (`src/pdf.rs`), checked with a real PDF reader. It is a copy of the ledger, not a certified bank statement. The app has no download button yet.
- **Operator accounts with roles** (`viewer`, `support`, `finance`, `admin`, migration 0010): each clerk gets their own token, the audit log names them, a role limits every admin endpoint, and a switched-off operator is refused at once. The owner `ADMIN_TOKEN` keeps working as the `admin` role. New endpoints: `POST/GET /admin/operators`, `POST /admin/operators/{id}/disable`, `GET /admin/me`. 227 tests plus a live run with every role.
- **Per-customer daily cap** across all of a customer's accounts of one currency (`PUT /v1/customers/{id}/limits`, migration 0009), checked in the money transaction with the customer row locked. Includes a race test.
- `docs/THREAT_MODEL.md`: threats, what the code does, honest gaps, questions for an independent reviewer.
- CI also runs the tests on PostgreSQL 19 (the app passes 214+ tests on 17, 18 and 19).
- `argon2` 0.6, with tests that hashes made by another library and by the old parameters still verify.
- Central logs: Loki and Promtail in the `ops` profile (31 days, label `level`), and a Loki data source in Grafana. Checked end to end with a test container.
- A request-latency histogram (`bank_http_request_duration_seconds`) and service level objectives with error-budget alerts (`ops/slo.yml`); Alertmanager routing examples for PagerDuty and email, and an inhibit rule so a down service does not also page for everything else.
- `tools/notify-gateway`: a tested reference email gateway for `NOTIFY_URL`.

- **Key rotation** for locked two-factor secrets: stored text now records a key id (`enc2:`), `SECRET_ENCRYPTION_KEY_PREVIOUS` keeps old keys for unlocking, and `bank_backend rotate-secrets` re-locks everything. Older `enc1:` text still opens.
- Two-factor secrets are locked in the database with AES-256-GCM when `SECRET_ENCRYPTION_KEY` is set (`src/secretbox.rs`). Existing plain secrets keep working and are upgraded on first use.

### Changed
- Upgraded to **axum 0.8** and **sqlx 0.9**, and `sha2`, `hmac` and `sha1` together. Path parameters are now written `{id}` (the Prometheus `route` label changes from `/accounts/:id` to `/accounts/{id}`: update any dashboard that matched the old text). The 23 queries that build SQL text from column lists were each audited (only compile-time constants are inserted; every user value is a bound parameter) and marked with `AssertSqlSafe`.
- The `rsa` advisory exception was dropped from `.cargo/audit.toml`: it is no longer in the dependency tree.

### Added
- Forgot-password: a 6-digit emailed code (10 minutes, 5 tries), `NOTIFY_URL` gateway hook for email and SMS, ending all sessions on reset.
- Kubernetes manifests (`deploy/kubernetes`), a k6 load test (`loadtest`), Dependabot, a release workflow with an SBOM.

## [0.1.0] - 2026-12-02

First public release. Rust service: ledger with a hash chain, UPI / IMPS / NEFT / RTGS rails (sandbox only), signed webhooks, two-factor and MPIN, operator console and client portal. No real bank is connected.
