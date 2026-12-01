#!/usr/bin/env bash
# PROVE that a backup can be restored. Run it regularly (weekly) and after every backup change.
#   ADMIN_DATABASE_URL=postgres://user:pw@host/postgres ./scripts/restore_drill.sh backups/bank-XXXX.dump
# It restores the dump into a scratch database, runs the bank's own read-only integrity check
# (`bank_backend verify`), checks the last block matches the .head file written at backup time,
# then drops the scratch database. It never touches the live database.
set -euo pipefail
dump="${1:?usage: restore_drill.sh <backup.dump>}"
: "${ADMIN_DATABASE_URL:?set ADMIN_DATABASE_URL (a user that can create databases)}"
BANK_BIN="${BANK_BIN:-bank_backend}"
head_file="${dump%.dump}.head"
scratch="bank_restore_drill_$$"

( cd "$(dirname "$dump")" && sha256sum --check --quiet "$(basename "${dump%.dump}").sha256" )
echo "checksums ok"

psql "$ADMIN_DATABASE_URL" -qc "CREATE DATABASE $scratch"
trap 'psql "$ADMIN_DATABASE_URL" -qc "DROP DATABASE IF EXISTS $scratch" >/dev/null' EXIT
scratch_url="${ADMIN_DATABASE_URL%/*}/$scratch"

pg_restore --no-owner --no-privileges --dbname "$scratch_url" "$dump"
result="$(DATABASE_URL="$scratch_url" "$BANK_BIN" verify)"
echo "ledger check: $result"

expected="$(cat "$head_file")"
actual="$(psql "$scratch_url" -Atc "SELECT next_index - 1 || ' ' || head_hash FROM chain_head")"
if [ "$expected" != "$actual" ]; then
  echo "DRILL FAILED: restored ledger head '$actual' differs from the backup's '$expected'" >&2
  exit 1
fi
echo "DRILL PASSED: backup restores, ledger intact, head $actual"
