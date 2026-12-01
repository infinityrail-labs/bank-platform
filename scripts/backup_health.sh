#!/usr/bin/env bash
# Container healthcheck: healthy while the last good backup is younger than 2 backup intervals.
set -euo pipefail
f="${BACKUP_DIR:-/backups}/.last_success"
[ -s "$f" ] || exit 1
age=$(( $(date +%s) - $(cat "$f") ))
[ "$age" -lt $(( 2 * ${BACKUP_INTERVAL_SECS:-3600} + 600 )) ]
