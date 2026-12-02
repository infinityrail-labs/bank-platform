# Deploying the bank service

> **Honest status:** these files get the *software* running and watched. They do not make it a bank. No real bank
> is connected, and the legal and licensing work is separate (see "Is it production ready?" in the README).

## Three ways to run it

| Where | How | Good for |
|---|---|---|
| Your laptop | `scripts/gen-secrets.sh && cp .env.example .env && docker compose up -d --build` | Trying it, demos |
| One server | The same compose file. Caddy gives you TLS. Add `--profile ops` for Prometheus, Grafana, backups | A small pilot |
| Kubernetes | `kubectl apply -f deploy/kubernetes/` after creating the secret below | Several copies, rolling updates |

## Kubernetes in five steps

1. **Database.** Use a managed PostgreSQL 17 with automatic failover, nightly snapshots and point-in-time recovery.
   Do not run the database inside the cluster for real money. Put its address in `database_url`.
2. **Secrets.** Create them once (never commit them):
   ```bash
   kubectl -n bank create secret generic bank-secrets \
     --from-literal=database_url='postgres://...' \
     --from-literal=admin_token="$(openssl rand -hex 32)" \
     --from-literal=confirmation_secret="$(openssl rand -hex 32)" \
     --from-literal=platform_master_key="$(openssl rand -hex 32)" \
     --from-literal=secret_encryption_key="$(openssl rand -hex 32)" \
     --from-literal=notify_url='https://your-message-gateway.example/send' \
     --from-literal=notify_token='...'
   ```
   Better still: sync them from your cloud's secret manager (KMS-backed) instead of typing them.
3. **Image.** Push a tag like `v0.2.0`. The `Release` workflow builds the image and an SBOM. Pin that tag in
   `deploy/kubernetes/app.yaml` instead of `latest`.
4. **Apply.** `kubectl apply -f deploy/kubernetes/`. Three copies run, never fewer than two during an update
   (`maxUnavailable: 0`, a PodDisruptionBudget), and the autoscaler adds copies above 70% CPU.
5. **Front door.** Put an ingress with TLS in front and keep the `/admin` paths limited to your office address,
   as the `Caddyfile` does. Set `TRUST_PROXY=true` only behind your own proxy.

Database changes run automatically when a copy starts, and they only add things, so a rolling update is safe.

## Rotating the two-factor encryption key
Rotate on a schedule, and at once if the key may have leaked. Nobody is signed out and nobody re-enrols.
1. Make a new key: `openssl rand -hex 32`.
2. Set `SECRET_ENCRYPTION_KEY` to the **new** key and `SECRET_ENCRYPTION_KEY_PREVIOUS` to the **old** one. Restart.
   The log line "two-factor secrets are locked with this key" shows the key id now in use (an id, never the key).
   Old secrets still open, and each is re-locked with the new key the next time its owner signs in.
3. Run `bank_backend rotate-secrets` (same environment). It re-locks the rest and prints
   `re-locked: N, already current: M, failed: 0`. It exits non-zero if any secret could not be opened.
4. Only when `failed` is 0, remove `SECRET_ENCRYPTION_KEY_PREVIOUS`. Delete the old key from your key manager **after**
   any backup that was locked with it has expired, or you will not be able to open that backup's secrets.

## Staging

Run a second copy of everything with its own database and its own secrets, and release to it first. Use the
sandbox rails there. Run the load test and the restore drill against staging, never against production.

## Messages (password-reset emails, later SMS)

Set `NOTIFY_URL` to an endpoint you control. For each message we `POST` `{"channel","to","subject","text"}` with an
optional bearer token. That endpoint can call any email or SMS company. With no `NOTIFY_URL` the codes are written
to the server log, which is only acceptable on your laptop.

### A ready-made gateway for email
`tools/notify-gateway/gateway.py` is a small reference service (Python standard library only, 8 tests) that receives the
JSON above and sends it as an email through your SMTP account. Run it on a private network with `GATEWAY_TOKEN` set,
point `NOTIFY_URL` at it and put the same token in `NOTIFY_TOKEN`. It handles only the `email` channel; SMS needs a
provider and its own gateway behind the same JSON shape. For real volume use your mail company's API instead.

## Watching it

`docker compose --profile ops up -d` starts Prometheus, Alertmanager and Grafana with these alerts: ledger
integrity failed, service down, high 5xx rate, review queue too long, payouts waiting for a person, webhooks
failing. There are also **service level objectives** in `ops/slo.yml`: 99.9% of requests are not server errors, and 95% finish
in under half a second, with a fast-burn alert on the error budget and a slow-requests warning (it uses the new
`bank_http_request_duration_seconds` histogram). The targets are starting points: agree them with your clients.
**Central logs:** the same `--profile ops` starts Loki and Promtail. Promtail reads the containers' log files (read-only;
it never touches the Docker socket) and ships them to Loki, which keeps 31 days on local disk. In Grafana open
Explore, pick Loki, and try `{job="docker", level="ERROR"}` or `{job="docker"} | json | request_id="..."` (every
response carries an `x-request-id`). Only the app's own fields are indexed as labels; the app never logs bodies, headers,
passwords or tokens. One copy on local disk is a pilot setup: for real money use object storage, several copies, and
access control on who may read logs.
Still your job: connect Alertmanager to a person who can wake up (`ops/alertmanager.yml` has PagerDuty and email
examples to copy; until then alerts go to a plain webhook that may reach nobody), and collect the JSON logs in one place.

## Load testing

```bash
docker run --rm -i --network host -e BASE=http://localhost:8080 -e ADMIN_TOKEN=... grafana/k6 run - < loadtest/k6.js
```

It hammers transfers between two accounts, which is the hardest case for the database. The thresholds in the script
(under 1% errors, 95% under 500 ms) fail the run if missed. Results from a laptop are a smoke test, not a capacity
plan: measure on hardware like production.

## Disaster recovery

`scripts/restore_drill.sh` proves a backup restores and the ledger verifies. For real money also turn on
point-in-time recovery and a copy in a second region at your database provider, and practise the restore on a
schedule. A backup you have never restored is a hope, not a backup.
