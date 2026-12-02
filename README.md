# bank_backend (Rust + PostgreSQL)

Banking software you can hand to other companies. A client company (a "tenant") integrates in an
afternoon through a small API: customers, accounts, transfers, **payouts and collections over UPI / IMPS /
NEFT / RTGS**, and signed webhooks, with a **sandbox** that simulates the bank. A licensed partner bank's
real connection plugs in later through one small **rail adapter**, without changing the client's code.
Underneath: a multi-currency ledger, a tamper-evident hash chain, refunds / chargebacks / reconciliation,
an admin audit log, monitoring, backups and a restore drill.

200 automated tests (plus the SDK tests in Python, JavaScript and Dart) run against a real PostgreSQL database; `cargo clippy -D warnings` and
`cargo fmt --check` pass. See **[Is it production ready?](#is-it-production-ready)** before using real money.

## Read the files in this order
| File | What it holds |
|---|---|
| `migrations/*.sql` | The database tables and the rules the database enforces itself. |
| `src/models.rs`, `src/currency.rs`, `src/errors.rs` | The data, world currencies and exchange math, every failure and its HTTP status. |
| `src/chain.rs` | The hash chain ("blockchain") of every transaction, paged verifier, anchors. |
| `src/bank.rs` | Deposits, withdrawals, transfers as locked database transactions; statements; chain access. |
| `src/auth.rs`, `src/security.rs` | Register / login / logout (Argon2 passwords, hashed tokens, lockout), plus two-factor codes, recovery codes and the MPIN. |
| `src/reset.rs`, `src/notify.rs` | Forgot-password by emailed code (10 minutes, 5 tries), and the one exit that sends messages through your gateway (`NOTIFY_URL`). |
| `src/upi.rs`, `src/payments.rs` | UPI links, QR codes, signed confirmations, late and unmatched payments. |
| `src/cards.rs` + `src/cards/` | Cards via the provider's checkout: `refunds`, `disputes`, `report`, `resolve` (review items), `settlement` (reconciliation). |
| `src/receivables.rs` | Money customers owe the bank (lost disputes), collected from balances. |
| `src/review.rs`, `src/audit.rs` | The "needs a person" list, and the append-only admin audit log. |
| `src/ratelimit.rs`, `src/metrics.rs`, `src/worker.rs` | Flood protection, Prometheus metrics, background anchor/verify/recovery jobs. |
| `src/tenant/` | The platform: client companies, API keys (test/live), customers, payouts, collections, with tests. |
| `src/rails/` | The bank connection interface (`Rail`), validation and limits per rail, and the bank simulator. |
| `src/controls.rs` | Who may send money out: frozen accounts, per-payment and 24-hour limits, KYC caps. |
| `src/tenant/fees.rs`, `controls.rs`, `routing.rs` | Per-client fees and billing, freeze/limits/KYC/close, choosing and failing over between banks. |
| `src/ui.rs`, `ui/` | The operator console (`/dashboard`) and the client portal (`/portal`), plain HTML/JS compiled into the program. |
| `src/webhooks.rs` | Reliable signed webhooks to clients (outbox, retries, SSRF protection). |
| `src/api_v1.rs` | The client API (`/v1`) and the operator endpoints that onboard clients. |
| `src/routes/` | The direct-customer and admin endpoints, one file per area (`auth`, `accounts`, `upi`, `cards`, `admin`, `chain`, `health`); the full list is at the top of `routes/mod.rs`. |
| `src/main.rs` | Settings, startup checks, commands (`verify`, `healthcheck`). |
| `openapi.yaml`, `docs/INTEGRATION.md`, `docs/CUSTOMER_SECURITY.md`, `docs/RAILS.md`, `docs/EXPERIMENTS.md` (ground rules for experiments such as post-quantum ideas) | The API contract (checked against the routes), the client libraries (Python, JavaScript, Dart) live in the **bank-sdks** repo, the client quick start, the guide for connecting real banks. |
| `ops/`, `scripts/backup_loop.sh`, `scripts/publish_anchors.py` | Prometheus alerts, Grafana dashboard, scheduled backups with off-site copy and restore drill, the off-site ledger-anchor watcher. |
| `scripts/`, `docker-compose.yml`, `Caddyfile`, `.github/workflows/ci.yml`, `docs/RUNBOOK.md` | Backups and restore drill, secrets, TLS proxy, CI, what to do when things go wrong. |

## For client companies
Start at **docs/INTEGRATION.md** (first call in 2 minutes, magic test values to trigger every outcome, webhooks, going live)
and `openapi.yaml` (generate a client in any language). Highlights:
- **Isolation**: every lookup is scoped by client AND mode; one client can never read, spend or send money from another's accounts. Test and live are separate worlds.
- **Safe retries**: `Idempotency-Key` on payouts and collections; the same key never pays twice (tested with 8 simultaneous retries).
- **Honest uncertainty**: if the bank does not answer, the money stays held and the payout goes to `review`; it is never guessed either way.
- **Webhooks**: written in the same transaction as the change, signed, retried for about two days, readable again via `GET /v1/events`; clients cannot aim them at our internal network.
- **Keys**: shown once, stored as hashes, revocable, per-key rate limit, a client can be suspended instantly.

## Run
**Docker (TLS, secrets in files, database not exposed):**
```bash
scripts/gen-secrets.sh          # random secrets into ./secrets (add your Razorpay keys there)
cp .env.example .env            # DOMAIN, ADMIN_ALLOWED_CIDRS, UPI_VPA ...
docker compose up -d --build
```
**From source:** `export DATABASE_URL=postgres://...; cargo run` (migrations apply automatically; `cargo test` needs a Postgres it can create databases in).
Set `PLATFORM_MASTER_KEY` (32+ chars) to turn the client API on; `scripts/gen-secrets.sh` creates it. Onboard a client with `POST /admin/tenants` and `POST /admin/tenants/:id/api-keys` (see docs/RUNBOOK.md).
Set `CORS_ALLOWED_ORIGINS` (exact addresses, comma-separated) so a browser app such as Flutter web may call the API; unlisted sites get no permission.
Any secret can be given as `NAME_FILE=/path` instead of `NAME`. Settings are listed at the top of `src/main.rs`.

## What it protects against
- **Money safety**: integer minor units; every operation is one database transaction with row locks taken in a fixed order (no double spend, no deadlock; tested with simultaneous requests); the database itself refuses negative balances, reused bank references and edits to history.
- **Customers**: Argon2id passwords, 12 h tokens stored hashed, lockout after 5 wrong passwords, per-IP rate limits, customers see only their own accounts and cannot create money.
- **Cards**: card numbers never reach this server (provider-hosted checkout, lightest PCI scope). Only a signed webhook credits money; amount/currency mismatches are NOT credited; retries and duplicates are harmless.
- **UPI**: only a signed bank confirmation credits; late payments are credited and flagged; unmatched confirmations are saved for a person, never lost.
- **Refunds / chargebacks**: the account is debited before the provider is asked; unclear provider answers keep the money held for review; a dispute holds the money, a lost one that cannot be fully taken becomes a receivable.
- **Tampering**: the hash chain detects edits; hourly anchors catch even a fully rebuilt chain once copies are kept outside the bank (`GET /chain/anchors`); the server refuses to start on a ledger that fails its check; `/ready` goes red if the background check fails.
- **Admins**: every action is written to an append-only audit log BEFORE it runs; admin endpoints can be restricted to your office/VPN at the proxy.
- **Operations**: JSON logs with a request id and no secrets or bodies, Prometheus metrics, 15 s statement timeout, read-only container with dropped privileges, health checks, backups with an automated restore drill.

## Is it production ready?
**The software is feature-complete for a first release and hardened. Taking real customers' money still needs things no code change can provide.**

Built, tested, and exercised for real (not just unit-tested): client API with test/live isolation; payouts and collections through rails with safe retries; **account controls** (freeze, limits, KYC caps, close); **per-client limits, fees and billing**; **routing across several banks** with cost ordering, safe failover and a circuit breaker; signed webhooks; **operator console and client portal** (checked in a browser); **SDKs for Python, JavaScript and Dart** (each run against a live server); OpenAPI spec checked against the routes; **monitoring** (alert rules, Grafana dashboard), **scheduled backups with off-site copy and automatic restore drill**, and the **off-site anchor watcher** that catches rewritten history.

Still required, outside this repository:
1. **A licensed partner bank and its adapter.** UPI, IMPS/NEFT/RTGS and cards are controlled by licensed institutions. Until a real adapter exists and is certified with a bank (docs/RAILS.md), live mode refuses to move money and ONLY the sandbox works. Which licences you need depends on your business model; take legal advice (RBI/NPCI, KYC/AML, data protection).
2. **Real-bank behaviour is unknown.** Everything was proven against the simulator and fake banks (including failover between several). The first real bank will expose differences (timeouts, status codes, message formats); the answers an adapter returns (`Rejected` / `NotSent` / `Unavailable`) are the critical part.
3. **Things written but not run here**: the Prometheus rules and Alertmanager config were checked as YAML and for completeness but not with `promtool`; the Grafana dashboard JSON was not loaded into Grafana; the Dockerfile (now three pinned Debian-bookworm stages) and the TLS Caddy setup were validated with `docker compose config` but the images were not rebuilt after these changes (this machine's disk is full) and TLS needs a real domain.
4. **An independent security review and penetration test.**
5. **People and policy**: who watches the alerts and the Review queue, the off-site storage account for backups and anchors, the automatic-recovery policy, one shared admin token (a single audit identity), pricing and limits per client.

Not built (next slices): **card issuing** (virtual/physical cards, authorisation holds, network messages; needs a card-issuing sponsor bank and PCI certification), **multi-user operator accounts with roles** (the console uses one admin token), **double-entry accounting** (fees are recorded and visible on a platform fee account but there is no general ledger), per-customer (not just per-account) limits, and more languages (generate them from `openapi.yaml`).

Known limits by design: every money move briefly locks the chain head, so writes run one at a time (fine for thousands per minute, not for huge scale); the routing circuit breaker and rate limits are per server instance; transfer events are sent after the transfer commits rather than inside it; webhook host names are checked at delivery time (strong, but an egress proxy is the complete defence against DNS rebinding).

## Learn the code
The **developer handbook** (written so a newcomer can follow it: layers, every module, the database in plain words, a glossary, recipes for changing things, and live code statistics) is in the **bank-docs** repo: `developer/README.md`. Tutorials for customers, companies and bank staff are in its `guides/` folder.

## Related repositories
| Repo | What it is |
|---|---|
| **bank-platform** (this one) | The Rust service, database migrations, `openapi.yaml` (the API contract), the operator and client web consoles in `ui/` (served by the service itself), `ops/` monitoring, `scripts/` backups, docs. |
| **bank-sdks** | Python, JavaScript and Dart clients for companies integrating the API. |
| **bank-docs** | Pictures, demo videos, tutorials and the developer handbook. |
| **bank-app** | The customer app in Flutter (Android, iOS, web, Windows, macOS, Linux). It talks to this service over HTTPS. |

`ui/`, `ops/` and `scripts/` stay here on purpose: the service embeds `ui/` at build time, and `docker compose`
mounts `ops/` and `scripts/`.

## License
MIT. See [LICENSE](LICENSE). The software is provided as is, without warranty. **No real bank is connected**: live mode moves no money, and real payments need a licensed partner bank.

## Contributing and security
See [CONTRIBUTING.md](CONTRIBUTING.md) to help, and [SECURITY.md](SECURITY.md) to report a vulnerability privately. License: [MIT](LICENSE).
