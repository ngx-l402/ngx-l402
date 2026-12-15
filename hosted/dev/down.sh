#!/usr/bin/env bash
# Stops what hosted/dev/up.sh started. Keeps the DB; pass --reset to wipe it and the generated configs.
set -uo pipefail
DEV="$(cd "$(dirname "$0")" && pwd)"
RUN="$DEV/.run"
for p in backend ui; do
  [ -f "$RUN/$p.pid" ] && kill "$(cat "$RUN/$p.pid")" 2>/dev/null; rm -f "$RUN/$p.pid"
done
docker compose -f "$DEV/docker-compose.yml" down
if [ "${1:-}" = "--reset" ]; then
  ts=$(date +%s)
  mv "$RUN" "$RUN.old.$ts" 2>/dev/null
  mv "$DEV/conf.d" "$DEV/conf.d.old.$ts" 2>/dev/null
  echo "Moved DB and configs aside (*.old.*); delete them when you like."
fi
echo "Stopped."
