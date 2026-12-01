#!/usr/bin/env bash
# Create the secret files docker-compose.yml reads (./secrets/*). Safe to re-run: existing files are kept.
# Afterwards, ADD the Razorpay values yourself (razorpay_key_id, razorpay_key_secret) if you take cards.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p secrets && chmod 700 secrets
make() { [ -s "secrets/$1" ] || { umask 077; openssl rand -hex 32 > "secrets/$1"; echo "created secrets/$1"; }; }
make db_password
make admin_token
make confirmation_secret
make platform_master_key   # signs client webhooks; losing or changing it changes EVERY client's webhook secret
make razorpay_webhook_secret
[ -s secrets/razorpay_key_id ] || { : > secrets/razorpay_key_id; echo "empty secrets/razorpay_key_id: fill in (test key first)"; }
[ -s secrets/razorpay_key_secret ] || { : > secrets/razorpay_key_secret; echo "empty secrets/razorpay_key_secret: fill in"; }
make grafana_password
[ -s secrets/alert_webhook_url ] || { printf 'https://example.invalid/replace-me' > secrets/alert_webhook_url; echo "placeholder secrets/alert_webhook_url: put your Slack/Teams/PagerDuty webhook URL there"; }
# The app reads the whole connection string from a file.
printf 'postgres://bank:%s@db/bank' "$(cat secrets/db_password)" > secrets/database_url
# The restore drill needs a user that can create databases (here the database owner).
printf 'postgres://bank:%s@db/postgres' "$(cat secrets/db_password)" > secrets/admin_database_url
chmod 600 secrets/*
echo "Put the razorpay_webhook_secret value into the Razorpay dashboard webhook settings."
