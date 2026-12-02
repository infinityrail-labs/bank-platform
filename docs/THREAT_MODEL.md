# Threat model (a starting point for a security review)

> **What this is:** a plain list of what could go wrong, what the code does about it today, and what it does **not**.
> It is written by the developers to help an independent reviewer start faster. **It is not an audit and not a
> certification.** No independent review has been done. No real bank is connected and live mode moves no money.

## What we protect (assets)
1. **Customers' money records**: balances and the ledger (hash chain, append-only).
2. **Credentials**: passwords, session tokens, MPINs, two-factor secrets and recovery codes, client API keys, the admin token.
3. **Customer data**: emails, account ids, transaction history.
4. **Integrity of payouts**: money must not leave except through a validated, authorised, recorded path.

## Who could attack (actors)
| Actor | Can | Cannot (by design) |
|---|---|---|
| Anonymous internet user | reach public endpoints, try passwords, send junk | see any account, use any non-public endpoint |
| A customer (Ramu) | use his own accounts | read another customer's accounts; create money |
| A client company (Somu) with a leaked or malicious API key | use the tenant API in its own tenant and mode | cross tenants; use live mode with a test key; touch customer-app endpoints |
| A bank clerk (Hari) with an operator token | what their role allows (everything, for the owner `ADMIN_TOKEN`) | act without leaving an audit record written first |
| Someone who steals a database copy or backup | read tables | log in with stored hashes; read two-factor secrets (when `SECRET_ENCRYPTION_KEY` is set and kept apart) |
| Someone who controls a webhook URL a client registered | receive signed events | make the server call private addresses (see SSRF below) |

## Threats and what exists today
| # | Threat | What the code does | Where | Honest gap |
|---|---|---|---|---|
| 1 | Password guessing | Argon2id hashes; 5 wrong tries per email per 15 minutes locks that email; per-address rate limits; unknown emails take as long as wrong passwords | `auth.rs`, `ratelimit.rs` | Counters live **in memory per server copy**: several copies each count separately. A proxy limit is also needed |
| 2 | Stolen database | Sessions and API keys stored only as SHA-256 hashes; passwords as Argon2id; two-factor secrets locked with AES-256-GCM (key rotatable) | `auth.rs`, `tenant/mod.rs`, `secretbox.rs` | The encryption key is held by the application, not a hardware module. Backups are not encrypted by our scripts (`OFFSITE_COMMAND` is yours) |
| 3 | Stolen session token | 12-hour sessions; sign out everywhere; password reset ends all sessions | `auth.rs`, `reset.rs` | No device binding; tokens sit in the device's secure storage |
| 4 | Second factor bypass | TOTP code works once; 5 wrong codes kill the ticket; recovery codes work once; a reset never turns two-factor off | `security.rs`, `reset.rs` | No SMS or hardware keys; recovery codes are the only fallback |
| 5 | Stolen unlocked phone moves money | MPIN checked **by the server** on transfers and withdrawals; 5 wrong tries lock it for 30 minutes in the database; fingerprint unlock only opens the app | `security.rs`, `app_state.dart` | A 6-digit PIN is weak on its own; lockout is the protection. Payouts by a company do not use the MPIN (they use API keys and limits) |
| 6 | Double spend by retrying | One database transaction per money move; idempotency keys; accounts locked in a fixed order | `bank.rs` | Idempotency keys are the caller's responsibility to keep unique |
| 7 | History rewritten | Ledger table refuses UPDATE and DELETE; each block holds the previous block's hash; anchors can be copied outside; the server refuses to start on a broken chain | `chain.rs`, migrations | The chain proves tampering happened, it does not prevent a database owner from rebuilding everything and every anchor. Publish anchors off-site (`scripts/publish_anchors.py`) |
| 8 | Staff abuse | Admin actions are written to an append-only audit log **before** they run. Named operators have their own tokens and one of four roles (viewer, support, finance, admin), enforced on every admin endpoint; the log names the operator; a switched-off operator is refused at once | `audit.rs`, `operators.rs`, `routes/caller.rs` | The owner `ADMIN_TOKEN` is still a shared all-powerful key. **No two-person approval.** Operator tokens are long-lived bearer tokens with no second factor. Roles were checked with unit tests and a live run, not by an outside reviewer |
| 9 | Client key misuse | Per-key rate limits; limits and fees per tenant; test and live are separate worlds; freeze and KYC caps | `tenant/`, `controls.rs`, `rails/mod.rs` | Per-account limits only: no per-customer total |
| 10 | Server-side request forgery through webhooks | Webhook URLs must be https and resolve to public addresses (private, loopback, link-local and cloud-metadata ranges refused); redirects are not followed | `webhooks.rs` | Checked when the request is made; protection against DNS rebinding (a name that changes its answer between the check and the call) has not been specifically tested |
| 11 | Webhook forgery | Events are signed; the receiver checks the signature (SDKs do it in constant time) | `webhooks.rs`, `bank-sdks` | Clients must actually verify |
| 12 | Browser attacks on the consoles | Strict Content-Security-Policy (no inline script or style); no external scripts or fonts; CORS is an exact allow-list; security headers | `ui.rs`, `middleware.rs` | The admin token is typed into a web page: treat the console like a vault and limit it by network |
| 13 | User enumeration | Same answers for unknown emails on login and password reset | `auth.rs`, `reset.rs` | Registration reveals "email taken" |
| 14 | Secrets in logs | Bodies, headers, passwords and tokens are never logged; request ids tie lines together | `middleware.rs` | With `NOTIFY_URL` unset, password-reset codes are written to the log (the server warns). Never run production that way |
| 15 | Dependency vulnerabilities | `cargo audit` in CI; Dependabot; secret scanning; SBOM per release | CI, `.cargo/audit.toml` | One accepted advisory (libsqlite3-sys, not compiled in), re-check on upgrades |
| 16 | Denial of service | Body size limit, per-address and per-key limits, timeouts on database statements | `routes/mod.rs`, `main.rs` | No load balancer or WAF in front by default; per-copy limits |
| 17 | Container escape or abuse | Non-root, read-only file system, no capabilities, no privilege escalation, network policy | Dockerfile, compose, `deploy/kubernetes` | Not tested by anyone outside the team |

## Out of scope today (so a reviewer knows)
- The real bank connection, its network, its message formats and its own security: **does not exist yet**.
- Card data: not stored (the provider's checkout is used); PCI scope has not been assessed.
- Physical and cloud account security, key custody, staff vetting, incident response drills.
- The Flutter app on real devices (rooted phones, backups of app data, screenshots, certificate pinning: **not done**).

## Questions we would like an independent reviewer to answer
1. Can any sequence of API calls create, destroy or redirect money without a ledger block and an audit record?
2. Can a client key, a customer session or a reset code be used across tenants, modes or customers?
3. Are the rate limits and lockouts enough when several server copies run?
4. Are named operator tokens with four roles acceptable for a pilot, and what is the minimum before real operators use it (two-person approval? a login with a second factor?)?
5. Does the webhook address check hold up against DNS tricks?
6. Are the AES-GCM use (nonce, associated data, key ids) and the Argon2 parameters sound?
7. What would you test first in the Flutter app on a real device?

## How to report a problem
See `SECURITY.md`. Do not open a public issue for a vulnerability.
