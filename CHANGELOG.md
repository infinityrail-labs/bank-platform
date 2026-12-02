# Changelog

All notable changes to this repository are written here. The format follows [Keep a Changelog](https://keepachangelog.com), and versions follow [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Forgot-password: a 6-digit emailed code (10 minutes, 5 tries), `NOTIFY_URL` gateway hook for email and SMS, ending all sessions on reset.
- Kubernetes manifests (`deploy/kubernetes`), a k6 load test (`loadtest`), Dependabot, a release workflow with an SBOM.

## [0.1.0] - 2026-12-02

First public release. Rust service: ledger with a hash chain, UPI / IMPS / NEFT / RTGS rails (sandbox only), signed webhooks, two-factor and MPIN, operator console and client portal. No real bank is connected.
