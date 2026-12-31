#!/usr/bin/env bash
# Checks the paywall against software written by others. Three L402 clients must
# get the page by paying for it: Alby's lightning-tools, Lightning Labs' L402sdk
# and Lightning Enable, which has a plugin for the Hermes agent. The 33 attacks
# of agent-security-harness, which never pay, must not get it. Run against a
# started nginx container whose image has the module and whose environment
# reaches the LND node that issues invoices; a second nginx is served from it on
# port 8008. <payer> is an LND container (regtest) that can pay those invoices.
#
#   test-clients.sh <container> <payer>
set -euo pipefail

container=$1
payer=$2
failures=0

# `user nginx` as in the image's own config: the workers of an instance started
# without it run as `nobody`, which can't read the LND cert and macaroon.
conf='user nginx;
pid /tmp/clients.pid;
error_log /tmp/clients.log notice;
load_module /etc/nginx/modules/libngx_l402_lib.so;
events {}
http {
    access_log off;
    server {
        listen 8008;
        root /tmp/clients;
        location / {
            l402 on;
            l402_amount_msat_default 1000;
            try_files /page =404;
        }
    }
    # The REST API of the payer without TLS: L402sdk refuses the certificate
    # that LND makes for itself.
    server {
        listen 8009;
        location / {
            proxy_pass https://'$payer':8080;
        }
    }
}'
printf '%s\n' "$conf" | docker exec -i "$container" \
    sh -c 'mkdir -p /tmp/clients && echo "the paid page" > /tmp/clients/page && cat > /tmp/clients.conf'
# Cashu off: a second instance must not open the main instance's wallet.
docker exec -e CASHU_ECASH_SUPPORT=false "$container" nginx -c /tmp/clients.conf
trap 'docker exec "$container" nginx -c /tmp/clients.conf -s quit || true' EXIT
macaroon=$(docker exec "$payer" cat /root/.lnd/data/chain/bitcoin/regtest/admin.macaroon | od -An -v -tx1 | tr -d ' \n')

# run <image> <command>: runs it beside the paywall and passes stdin on.
run() {
    # A failure here leaves the output empty, and the check that uses it says so.
    docker run --rm -i --network "container:$container" -e MACAROON="$macaroon" \
        "$1" timeout 300 sh -c "$2" || true
}

check() {
    if [ "$1" = "$2" ]; then
        echo "  ✓ $3"
    else
        echo "  ✗ $3: got '$1', want '$2'"
        failures=$((failures + 1))
    fi
}

echo "Clients:"
# npm can't install in the container's root directory, where it starts.
page=$(run node:22-alpine 'cd /tmp && npm install --loglevel=error --no-audit --no-fund @getalby/lightning-tools@10.0.0 </dev/null >&2 &&
    node --input-type=module -' <<'EOF'
import { fetch402 } from "@getalby/lightning-tools/402";

const wallet = {
  async payInvoice({ invoice }) {
    const response = await fetch("http://127.0.0.1:8009/v1/channels/transactions", {
      method: "POST",
      headers: { "Grpc-Metadata-macaroon": process.env.MACAROON },
      body: JSON.stringify({ payment_request: invoice }),
    });
    const { payment_preimage } = await response.json();
    return { preimage: Buffer.from(payment_preimage, "base64").toString("hex") };
  },
};
const response = await fetch402("http://127.0.0.1:8008/", {}, { wallet });
console.log(await response.text());
EOF
)
check "$page" "the paid page" "Alby's lightning-tools pays and gets the page"

page=$(run python:3.12-slim 'pip install -qq l402sdk==0.2.1 && python -' <<'EOF'
import os
from l402 import L402Client

client = L402Client.with_lnd_rest("http://127.0.0.1:8009", os.environ["MACAROON"])
print(client.get("http://127.0.0.1:8008/").text())
EOF
)
check "$page" "the paid page" "L402sdk pays and gets the page"

page=$(run python:3.12-slim 'pip install -qq lightning-enable-mcp==2.7.1 && python -' <<'EOF'
import asyncio, os
from lightning_enable_mcp.l402_client import L402Client
from lightning_enable_mcp.lnd_wallet import LndWallet
from lightning_enable_mcp.ssrf_transport import build_ssrf_safe_async_transport

async def main():
    wallet = LndWallet("http://127.0.0.1:8009", os.environ["MACAROON"])
    await wallet.connect()
    client = L402Client(wallet)
    # By itself it refuses to fetch from a private address.
    client._http_client._transport = build_ssrf_safe_async_transport(is_blocked=lambda ip: False)
    page, _, _ = await client.fetch("http://127.0.0.1:8008/")
    print(page)

asyncio.run(main())
EOF
)
check "$page" "the paid page" "Lightning Enable pays and gets the page"

echo "Attacks:"
report=$(run python:3.12-slim 'pip install -qq agent-security-harness==4.36.1
    python -m protocol_tests.l402_harness --url http://127.0.0.1:8008 --report /tmp/report.json >&2
    cat /tmp/report.json' </dev/null)
# L4-030 can't pass anywhere: it includes a header with a line break in it, which
# Python's HTTP client refuses to send.
check "$(jq -r '[.results[] | select(.passed | not) | .test_id] | join(" ")' <<<"$report")" "L4-030" \
    "none of the 33 attacks works"
check "$(docker exec "$container" grep -c 'exited on signal' /tmp/clients.log || true)" 0 "no nginx worker crashed"

if [ "$failures" -ne 0 ]; then
    echo "$failures client check(s) failed. The second nginx's log, then the container's:"
    docker exec "$container" cat /tmp/clients.log || true
    docker logs "$container" || true
    exit 1
fi
echo "✅ All client checks passed"
