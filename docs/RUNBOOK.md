# Runbook: what to do when something is wrong

Everything an administrator does is recorded in the audit log (`GET /admin/audit`) BEFORE it happens.

## Operators and roles (who may do what)
Give each clerk their own key instead of sharing `ADMIN_TOKEN`. Only an `admin` (or the owner's `ADMIN_TOKEN`) can do this.
```bash
# create: the token is in the answer ONCE (copy it now; only its hash is stored)
curl -X POST $BASE/admin/operators -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  -d '{"name":"Hari Kumar","role":"finance"}'
curl $BASE/admin/operators      -H "Authorization: Bearer $ADMIN_TOKEN"        # list (never shows tokens)
curl -X POST $BASE/admin/operators/<id>/disable -H "Authorization: Bearer $ADMIN_TOKEN"   # takes effect at once
curl $BASE/admin/me             -H "Authorization: Bearer <an operator token>"  # who am I, what role
```
| Role | May |
|---|---|
| `viewer` | look: overview, review queue, audit log, ledger check, clients, rails, metrics |
| `support` | viewer, plus freeze and unfreeze accounts |
| `finance` | viewer, plus money decisions: card refunds, review resolutions, receivables, disputes, settlements |
| `admin` | everything, including clients and keys, deposits, exchange rates, rails routes and managing operators |
A role that is too weak gets `403`; an unknown or switched-off key gets `401`. The audit log names the operator
(`operator:Hari Kumar:1a2b3c4d`). Keep `ADMIN_TOKEN` in a safe place as the owner's break-glass key, and rotate it when
someone who knew it leaves. There is **no** two-person approval yet: one `finance` operator can approve a refund alone.

## Find what happened to one request
Every response has an `x-request-id` header and every log line for that request carries the same id. With the `ops` profile running, open Grafana > Explore > Loki and search `{job="docker"} | json | request_id="<the id>"`. Without it: `docker compose logs app | grep <the id>`.

## Alerts to set up (from `GET /metrics`)
| Alert | Meaning | First action |
|---|---|---|
| `bank_chain_valid == 0`, or `/ready` returns 500 | The ledger failed its integrity check. | See "Ledger integrity failure". Treat as a security incident. |
| `bank_review_items_open > 0` for more than a few hours | Money needs a person's decision. | `GET /admin/review`, resolve each item. |
| `bank_receivables_open_minor` rising | Customers owe the bank more and more. | `GET /admin/receivables`; collect, or write off with a note. |
| 5xx responses rising | A fault. | Check logs (JSON, one line per request, with `request_id`). |
| No `card_webhook_*` events while payments happen | Provider cannot reach us, or our webhook secret is wrong. | Check the provider dashboard's webhook delivery log. |

## Review items (`GET /admin/review`) and how to resolve them
`POST /admin/review/<kind>/<id>/resolve {"action": ..., "note": "why"}`
- **payment** (provider reported a different amount): `credit` (credit what the provider really took) or `reject` (do not credit; refund the customer at the provider).
- **refund** (outcome unclear): `confirm_processed` (the refund happened) or `mark_failed` (it did not; money goes back to the customer).
- **dispute** (could not hold the money): `retry_hold` (once the customer has funds) or `dismiss`.
- **upi_confirmation** (a bank payment we could not match): `credit` with `account_id` (an INR account) or `dismiss`.

## Client companies (the platform)
- **Onboard**: `POST /admin/tenants`, then `POST /admin/tenants/:id/api-keys` (test first, live later). Hand the key over through a secure channel: it is shown once.
- **Suspend** a client instantly: `POST /admin/tenants/:id/status {"status":"suspended"}`. Their keys stop working at once.
- **Leaked key**: `DELETE /admin/tenants/:id/api-keys/:key_id`, issue a new one.
- **Webhook secret leaked**: `POST /admin/tenants/:id/webhook-secret/rotate`; tell the client to fetch the new one (`GET /v1/webhook-secret`).
- **A payout in `review`** (the bank never gave a clear answer): ask the bank whether it was sent, then `POST /admin/review/payout/:id/resolve {"action":"confirm_settled"}` or `{"action":"mark_failed"}` (money returns to the account). Never guess.
- **Client says webhooks do not arrive**: `GET /v1/events` shows each event's `status` and `attempts`; `failed` means 12 tries were exhausted (they can still read it from the API).
- Alert on `payout_review` events in `/metrics` (`bank_events_total{event="payout_review"}`).

## The operator console (`/dashboard`)
Sign in with the admin token. Tabs: Overview (health at a glance, verify the ledger), Clients (onboard, keys, limits, fees, suspend), Review (what needs a person), Owed (receivables), Banks (routes and health), Billing (live fees to invoice), Accounts (freeze/unfreeze), Audit, Ledger (anchors).
Keep `/dashboard` reachable only from your office or VPN (the Caddyfile does this with `ADMIN_ALLOWED_CIDRS`).

## Freezing, limits and KYC
- **Freeze an account now** (fraud, court order): `POST /admin/accounts/:id/freeze {"reason": "..."}` or the Accounts tab. Money can still arrive; nothing leaves. Only the operator can undo what the operator froze.
- **Client-wide limits** and the cap for customers without KYC: Clients tab, Limits. Per-client API rate: same place.
- **Suspend a whole client**: Clients tab, Suspend. Their keys stop working at once.

## Pricing a client
Clients tab, Fees: mode (`none`, `deduct`, `invoice`) and per-rail fixed/percent/min/max. Saving replaces the schedule. `deduct` fees are credited to the platform's own "Platform fees" account per currency (visible in the ledger); `invoice` fees are totalled in the Billing tab for your invoice run. Test-mode fees are never billed.

## Banks and routing
Banks tab / `GET /admin/rails`. A bank showing `circuit_open` has failed 3 times in a row and is being skipped for 30 seconds. To take a bank out on purpose, save its route with Enabled = no. If every bank for a rail is off or open, clients get `503` and nothing moves.

## Monitoring (docker compose --profile ops up -d)
Prometheus scrapes `/metrics`, Alertmanager sends alerts to the URL in `secrets/alert_webhook_url`, Grafana (127.0.0.1:3000) shows the "Bank overview" dashboard. The alert rules are in `ops/alerts.yml`; each says what to do first. Critical: ledger integrity, backend down, 5xx rate, review queue over 10. Warning: anything waiting for a person, payouts in review, webhooks given up, webhook backlog, owed money.

## Backups, off-site copies, anchors
- The `backup` service (ops profile) backs up every `BACKUP_INTERVAL_SECS` (default hourly), runs `OFFSITE_COMMAND` to copy each dump AWAY from the machine, and runs the restore drill weekly. It is `unhealthy` in `docker compose ps` while the last good (and copied) backup is more than ~2 intervals old. **Set `OFFSITE_COMMAND`**: without it the backup is only as safe as the server.
- Run `scripts/publish_anchors.py` DAILY from a machine your operators do not control (see the script's header). It saves the bank's ledger anchors and exits 2 with a loud ALARM if the bank's anchors ever disagree with its copy: that means history was rewritten. Exit code 2 should page someone.

## Money customers owe (`/admin/receivables`)
Created when a dispute is lost or a provider refund hits spent money. Whatever the balance has is taken at once.
`collect` takes more as the customer's balance grows; `write-off` (note required) accepts the loss.
`AUTO_RECOVERY=true` does the collecting automatically; decide that policy with your lawyers first.

## Disputes
When a dispute opens, send evidence before the provider's deadline:
`POST /admin/disputes/<provider dispute id>/contest {"summary": "...", "submit": true}`.

## Reconciliation (weekly, at least)
1. Download the provider's settlement report, convert it to the import format (see `SettlementLine` in `src/cards/settlement.rs`).
2. `POST /admin/settlements/import`, then `GET /admin/settlements/discrepancies`.
3. Every discrepancy needs an explanation. `unsettled` after the provider's normal settlement delay is a missing payout: raise it with the provider.

## Ledger integrity failure
1. Do NOT restart repeatedly: the server refuses to start on a bad ledger (by design).
2. Compare `GET /chain/anchors` with your OFF-SITE copies of the anchors. Mismatch = history was rewritten.
3. `GET /chain/verify` (admin) says which block or anchor fails.
4. Restore the latest good backup into a new database (`scripts/restore_drill.sh` shows how), compare, investigate who had database access, rotate every secret.

## Backups and the restore drill
- `scripts/backup.sh` hourly; copy the files off the machine, encrypted.
- `scripts/restore_drill.sh <dump>` weekly. A backup that was never restored is not a backup.

## Rotating secrets
Replace the file in `./secrets/`, then `docker compose up -d`. Rotate the webhook secret in the provider dashboard at the same moment.

## Anchors
The server records a head hash every hour (`ANCHOR_INTERVAL_SECS`). A scheduled job OUTSIDE the bank should fetch `GET /chain/anchors` daily and store the result somewhere the bank's operators cannot edit (a different cloud account, a notary, a public blockchain).
