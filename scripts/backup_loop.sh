#!/usr/bin/env bash
# Runs inside the `backup` container: back up on a schedule, copy off-site, prove restores work.
#
#   BACKUP_INTERVAL_SECS   how often to back up                     (default 3600)
#   DRILL_INTERVAL_SECS    how often to run the restore drill        (default 604800 = weekly)
#   OFFSITE_COMMAND        run after each backup; $BACKUP_FILE is the new dump, e.g.
#                          'rclone copy "$BACKUP_FILE" remote:bank-backups/ && rclone copy "${BACKUP_FILE%.dump}.head" remote:bank-backups/'
#                          Without this the backups live only next to the database: NOT a real backup.
#   DATABASE_URL, ADMIN_DATABASE_URL (for the drill), BACKUP_DIR, KEEP_DAYS: see backup.sh / restore_drill.sh
#   ONCE=1                 do one backup and one drill, then exit (for testing)
#
# The container is "healthy" only while the last good backup is recent (see the healthcheck below),
# so a stopped or failing backup shows up in `docker compose ps` and in any container monitor.
set -uo pipefail
BACKUP_DIR="${BACKUP_DIR:-/backups}"
INTERVAL="${BACKUP_INTERVAL_SECS:-3600}"
DRILL_EVERY="${DRILL_INTERVAL_SECS:-604800}"
mkdir -p "$BACKUP_DIR"
last_drill=0
stop=0
trap 'stop=1' TERM INT

log() { echo "$(date -u +%FT%TZ) backup: $*"; }

while [ "$stop" = 0 ]; do
  if BACKUP_DIR="$BACKUP_DIR" "$(dirname "$0")/backup.sh"; then
    newest="$(ls -1t "$BACKUP_DIR"/bank-*.dump | head -1)"
    ok=1
    if [ -n "${OFFSITE_COMMAND:-}" ]; then
      if ! BACKUP_FILE="$newest" bash -c "$OFFSITE_COMMAND"; then
        log "OFF-SITE COPY FAILED for $newest"; ok=0
      fi
    else
      log "warning: OFFSITE_COMMAND is not set; this backup is only as safe as this machine"
    fi
    [ "$ok" = 1 ] && date +%s > "$BACKUP_DIR/.last_success"

    now="$(date +%s)"
    if [ -n "${ADMIN_DATABASE_URL:-}" ] && [ $((now - last_drill)) -ge "$DRILL_EVERY" ]; then
      if "$(dirname "$0")/restore_drill.sh" "$newest"; then
        date +%s > "$BACKUP_DIR/.last_drill"; last_drill="$now"
      else
        log "RESTORE DRILL FAILED for $newest: this backup may be unusable"
      fi
    fi
  else
    log "BACKUP FAILED"
  fi
  [ "${ONCE:-0}" = 1 ] && break
  # Sleep in small steps so a stop request is honoured quickly.
  for _ in $(seq 1 "$INTERVAL"); do [ "$stop" = 1 ] && break; sleep 1; done
done
log "stopping"
