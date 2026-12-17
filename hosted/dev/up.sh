#!/usr/bin/env bash
# Brings up the hosted-onboarding stack locally:
#   gateway  nginx + ngx_l402 in Docker      http://localhost:8090
#   backend  ngx-l402-hosted (cargo)         http://localhost:8787
#   UI       monetize/ page (python3)        http://localhost:8001/monetize/
# The page is in the website repo: SITE_DIR=path/to/ngx-l402.org hosted/dev/up.sh
# Logs and the SQLite DB live in hosted/dev/.run/. Stop with hosted/dev/down.sh.
set -euo pipefail

DEV="$(cd "$(dirname "$0")" && pwd)"
HOSTED="$(dirname "$DEV")"
ROOT="$(dirname "$HOSTED")"
RUN="$DEV/.run"
GW_PORT=8090 API_PORT=8787 UI_PORT=8001
# By default, a checkout of the website next to this repo.
SITE_DIR="${SITE_DIR:-$ROOT/../ngx-l402.org}"
mkdir -p "$RUN" "$DEV/conf.d"

for t in docker cargo python3 curl; do
  command -v "$t" >/dev/null || { echo "missing: $t" >&2; exit 1; }
done
docker info >/dev/null 2>&1 || { echo "Docker isn't running. Start Docker Desktop and retry." >&2; exit 1; }

stop_pid() { [ -f "$1" ] && kill "$(cat "$1")" 2>/dev/null || true; rm -f "$1"; }
stop_pid "$RUN/backend.pid"; stop_pid "$RUN/ui.pid"

# Builds the image only if it's missing. After changing the module, run: REBUILD=1 hosted/dev/up.sh
echo "==> gateway: starting (first run builds the module image, a few minutes)"
if [ "${REBUILD:-}" = 1 ]; then
  docker compose -f "$DEV/docker-compose.yml" up -d --build
else
  docker compose -f "$DEV/docker-compose.yml" up -d
fi
for i in $(seq 1 30); do curl -fs "http://localhost:$GW_PORT/" >/dev/null && break; sleep 1; done
curl -fs "http://localhost:$GW_PORT/" >/dev/null || { echo "gateway didn't come up:"; docker logs --tail 40 l402-gateway-dev; exit 1; }

echo "==> backend: cargo build"
(cd "$HOSTED" && cargo build)

echo "==> backend: starting on :$API_PORT"
env \
  BIND_ADDR="127.0.0.1:$API_PORT" \
  DATABASE_PATH="$RUN/hosted.db" \
  NGINX_INCLUDE_DIR="$DEV/conf.d" \
  NGINX_TEST_CMD="docker exec l402-gateway-dev nginx -t -q" \
  NGINX_RELOAD_CMD="docker exec l402-gateway-dev nginx -s reload" \
  GATEWAY_BASE_URL="http://localhost:$GW_PORT" \
  MANAGE_BASE_URL="http://localhost:$UI_PORT/monetize/" \
  ALLOWED_ORIGINS="http://localhost:$UI_PORT,http://127.0.0.1:$UI_PORT" \
  ADMIN_TOKEN="${ADMIN_TOKEN:-local-dev-admin-token-0123456789}" \
  TRUST_PROXY=false \
  SIGNUPS_PER_IP_PER_HOUR=100 WRITES_PER_IP_PER_HOUR=500 CHECKS_PER_IP_PER_HOUR=1000 \
  RUST_LOG="${RUST_LOG:-ngx_l402_hosted=debug}" \
  nohup "$HOSTED/target/debug/ngx-l402-hosted" > "$RUN/backend.log" 2>&1 &
echo $! > "$RUN/backend.pid"
for i in $(seq 1 20); do curl -fs "http://localhost:$API_PORT/healthz" >/dev/null && break; sleep 0.5; done
curl -fs "http://localhost:$API_PORT/healthz" >/dev/null || { echo "backend didn't come up:"; tail -40 "$RUN/backend.log"; exit 1; }

if [ -f "$SITE_DIR/monetize/index.html" ]; then
  echo "==> UI: serving $SITE_DIR on :$UI_PORT"
  nohup python3 -m http.server "$UI_PORT" --bind 127.0.0.1 --directory "$SITE_DIR" > "$RUN/ui.log" 2>&1 &
  echo $! > "$RUN/ui.pid"
  sleep 1
  UI="http://localhost:$UI_PORT/monetize/?api=http://localhost:$API_PORT&gw=http://localhost:$GW_PORT"
else
  UI="not started: set SITE_DIR to a checkout of ngx-l402/ngx-l402.org"
fi

cat <<MSG

Stack is up.
  UI:       $UI
  Backend:  http://localhost:$API_PORT/healthz      (log: hosted/dev/.run/backend.log)
  Gateway:  http://localhost:$GW_PORT/              (log: docker logs -f l402-gateway-dev)
  Admin:    curl -H "Authorization: Bearer \$ADMIN_TOKEN" localhost:$API_PORT/api/admin/apis

Upstreams must resolve to public IPs (SSRF guard), e.g. https://httpbin.org/get.
Use a real Lightning address (e.g. you@getalby.com, you@walletofsatoshi.com).
Stop: hosted/dev/down.sh
MSG
