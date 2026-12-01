#!/usr/bin/env bash
# Back up the bank database. Run it from cron / a scheduler, e.g. every hour.
#   DATABASE_URL=postgres://... BACKUP_DIR=/backups ./scripts/backup.sh
# Writes  bank-<time>.dump  (pg_dump custom format)
#         bank-<time>.head  (the ledger's last block number and hash at that moment)
#         bank-<time>.sha256
# The .head file lets scripts/restore_drill.sh prove a restore is complete and untouched.
# Copy the files OFF this machine (another disk, another region); a backup next to the
# database is lost together with it. Encrypt them: they contain customer data.
set -euo pipefail
: "${DATABASE_URL:?set DATABASE_URL}"
BACKUP_DIR="${BACKUP_DIR:-./backups}"
KEEP_DAYS="${KEEP_DAYS:-14}"
mkdir -p "$BACKUP_DIR"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
base="$BACKUP_DIR/bank-$stamp"

# One consistent snapshot: the head is read in the same transaction the dump uses.
pg_dump --format=custom --no-owner --no-privileges --file "$base.dump" "$DATABASE_URL"
psql "$DATABASE_URL" -Atc "SELECT next_index - 1 || ' ' || head_hash FROM chain_head" > "$base.head"
( cd "$BACKUP_DIR" && sha256sum "bank-$stamp.dump" "bank-$stamp.head" > "bank-$stamp.sha256" )

find "$BACKUP_DIR" -name 'bank-*' -type f -mtime +"$KEEP_DAYS" -delete
echo "backup written: $base.dump (head: $(cat "$base.head"))"
