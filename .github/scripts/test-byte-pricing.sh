#!/usr/bin/env bash
# Checks pricing by size: a download is priced by the size its upstream gives,
# an upload by its body, and a token opens only what costs no more than it paid.
# Run against a started nginx container whose image has the module; a second
# nginx is served from it on port 8006. <payer> must be an LND node
# (`lncli -n regtest`) that can pay the invoices <container> issues.
#
#   test-byte-pricing.sh <container> <payer>
set -euo pipefail

container=$1
payer=$2
failures=0
B=http://127.0.0.1:8006

# Sizes come from this same server, and the worker waiting for one can't also
# serve it: hence two workers, and the HEAD left free.
conf='user nginx;
worker_processes 2;
pid /tmp/bytes.pid;
error_log /tmp/bytes.log notice;
load_module /etc/nginx/modules/libngx_l402_lib.so;
events {}
http {
    server {
        listen 8006;
        root /tmp/bytes;
        location /blob/ {
            l402 on;
            l402_amount_msat_default 1000;
            l402_amount_msat_per_mib 10000;
            l402_size_from http://127.0.0.1:8006;
            l402_realm bytes;
            l402_indefinite_access on;
            l402_macaroon_timeout 300;
            l402_exempt_methods HEAD;
        }
        location /trial/ {
            l402 on;
            l402_dry_run on;
            l402_amount_msat_default 1000;
            l402_amount_msat_per_mib 10000;
            l402_size_from http://127.0.0.1:8006;
            alias /tmp/bytes/blob/;
        }
        location = /upload {
            l402 on;
            l402_amount_msat_default 1000;
            l402_amount_msat_per_mib 10000;
            client_max_body_size 8m;
            # Past the paywall: stored.
            try_files /nonexistent @stored;
        }
        location @stored { return 201; }
        location = /manifest { l402_manifest; }
        location = /metrics { l402_metrics; }
    }
}'
docker exec "$container" sh -c 'mkdir -p /tmp/bytes/blob &&
    head -c 1024 /dev/zero > /tmp/bytes/blob/small &&
    head -c 3145728 /dev/zero > /tmp/bytes/blob/big &&
    cp /tmp/bytes/blob/big "/tmp/bytes/blob/big[1]"'
printf '%s\n' "$conf" | docker exec -i "$container" sh -c 'cat > /tmp/bytes.conf'
docker exec redis redis-cli flushall >/dev/null
# Cashu off: a second instance must not open the main instance's wallet.
docker exec -e CASHU_ECASH_SUPPORT=false "$container" nginx -c /tmp/bytes.conf
trap 'docker exec "$container" nginx -c /tmp/bytes.conf -s quit || true' EXIT

curl_in() {
    docker run --rm --network "container:$container" curlimages/curl:8.11.1 \
        -s --max-time 30 "$@" || true
}

status_of() { curl_in -o /dev/null -w '%{http_code}' "$@"; }

requests_total() { curl_in "$B/metrics" | awk '$1 == "l402_requests_total" { print $2 }'; }

# request <curl args>... — prints "<status> <macaroon> <invoice>", the last two
# from a 402's challenge, else "-".
request() {
    local out mac inv
    out=$(curl_in -o /dev/null -D - -w '%{http_code}' "$@")
    mac=$(grep -i '^www-authenticate: L402' <<<"$out" | grep -o 'macaroon="[^"]*"' | cut -d'"' -f2 || true)
    inv=$(grep -i '^www-authenticate: L402' <<<"$out" | grep -o 'invoice="[^"]*"' | cut -d'"' -f2 || true)
    echo "$(tail -n 1 <<<"$out") ${mac:--} ${inv:--}"
}

# upload <bytes> <curl args>... — `request` for a PUT of that many bytes.
upload() {
    local size=$1
    shift
    local out mac inv
    out=$(head -c "$size" /dev/zero |
        docker run --rm -i --network "container:$container" curlimages/curl:8.11.1 \
            -s --max-time 30 -X PUT -H 'Expect:' --data-binary @- \
            -o /dev/null -D - -w '%{http_code}' "$@" "$B/upload" || true)
    mac=$(grep -i '^www-authenticate: L402' <<<"$out" | grep -o 'macaroon="[^"]*"' | cut -d'"' -f2 || true)
    inv=$(grep -i '^www-authenticate: L402' <<<"$out" | grep -o 'invoice="[^"]*"' | cut -d'"' -f2 || true)
    echo "$(tail -n 1 <<<"$out") ${mac:--} ${inv:--}"
}

msat() { docker exec "$payer" lncli -n regtest decodepayreq "$1" 2>/dev/null | jq -r '.num_msat' || true; }

check() {
    if [ "$1" = "$2" ]; then
        echo "  ✓ $3"
    else
        echo "  ✗ $3: got '$1', want '$2'"
        failures=$((failures + 1))
    fi
}

# pay <invoice> — pays it from the payer node and prints the preimage.
pay() {
    local hash preimage=""
    # A failure here leaves the preimage empty, and the checks that use it say so.
    hash=$(docker exec "$payer" lncli -n regtest decodepayreq "$1" | jq -r '.payment_hash') || true
    docker exec "$payer" lncli -n regtest payinvoice -f "$1" >/dev/null 2>&1 || true
    for _ in $(seq 1 30); do
        preimage=$(docker exec "$payer" lncli -n regtest listpayments |
            jq -r --arg h "$hash" '.payments[] | select(.payment_hash == $h and .status == "SUCCEEDED") | .payment_preimage') || true
        [ -n "$preimage" ] && break
        sleep 1
    done
    echo "$preimage"
}

echo "Downloads, priced by the size upstream:"
read -r status mac inv < <(request "$B/blob/small")
check "$status" 402 "an unpaid download is challenged"
check "$(msat "$inv")" 1000 "a 1 KiB file costs the floor"
small="L402 $mac:$(pay "$inv")"
check "$(status_of -H "Authorization: $small" "$B/blob/small")" 200 "its token opens it"
read -r status mac inv < <(request -H "Authorization: $small" "$B/blob/big")
check "$status" 402 "it does not open a dearer file in the realm"
check "$(msat "$inv")" 30000 "the 3 MiB file costs 3 x 10000 msat"
big="L402 $mac:$(pay "$inv")"
check "$(status_of -H "Authorization: $big" "$B/blob/big")" 200 "the dearer token opens it"
check "$(status_of -H "Authorization: $big" "$B/blob/small")" 200 "and the cheaper file"
read -r status mac inv < <(request --globoff "$B/blob/big[1]")
check "$(msat "$inv")" 30000 "brackets in a file name change nothing"
read -r status mac inv < <(request "$B/blob/missing")
check "$(msat "$inv")" 1000 "a file upstream doesn't have costs the floor"
# Proxied as $uri, this is a request for /blob/big.
before=$(requests_total)
check "$(status_of "$B/blob/big%3Fx")" 400 "a path the upstream would read as another is refused"
check "$(($(requests_total) - before))" 1 "counted"
check "$(curl_in -o /dev/null -D - "$B/trial/big%3Fx" | grep -ci '^x-l402-dry-run: 1')" 1 \
    "and reported by a dry run"

echo "Uploads, priced by the body:"
read -r status mac inv < <(upload 1024)
check "$status" 402 "an unpaid upload is challenged"
check "$(msat "$inv")" 1000 "a 1 KiB body costs the floor"
small="L402 $mac:$(pay "$inv")"
read -r status mac inv < <(upload 3145728 -H "Authorization: $small")
check "$status" 402 "its token does not pay for a 3 MiB body"
check "$(msat "$inv")" 30000 "which is priced by its size"
read -r status _ _ < <(upload 1024 -H "Authorization: $small")
check "$status" 201 "it still pays for the body it was bought for"
read -r status _ _ < <(upload 1024 -H "Authorization: $small")
check "$status" 401 "once"
status=$(head -c 1024 /dev/zero |
    docker run --rm -i --network "container:$container" curlimages/curl:8.11.1 \
        -s --max-time 30 -X PUT -H 'Expect:' -H 'Transfer-Encoding: chunked' \
        --data-binary @- -o /dev/null -w '%{http_code}' "$B/upload" || true)
check "$status" 411 "a body of undeclared length is refused"

echo "Manifest:"
blob=$(curl_in "$B/manifest" | jq -c '.routes[] | select(.path == "/blob/")' || true)
check "$(jq -r '.price.type' <<<"$blob")" per_mib "the download route is priced per MiB"
check "$(jq -r '.price.amount_msat_per_mib' <<<"$blob")" 10000 "at the configured rate"
check "$(jq -r 'any(.caveats_required[]; . == "AmountMsat = <MSAT>")' <<<"$blob")" true \
    "its token records what it paid"

echo "Configuration:"
# conf_ok <directives> — "yes" if nginx -t accepts a location with them.
conf_ok() {
    printf 'load_module /etc/nginx/modules/libngx_l402_lib.so;
events {}
http { server { listen 8007; location /x { l402 on; l402_amount_msat_default 1000; %s } } }\n' "$1" |
        docker exec -i "$container" sh -c 'cat > /tmp/bytes-conf.conf'
    if docker exec -e CASHU_ECASH_SUPPORT=false "$container" nginx -t -c /tmp/bytes-conf.conf >/dev/null 2>&1; then
        echo yes
    else
        echo no
    fi
}
check "$(conf_ok 'l402_amount_msat_per_mib 10; l402_size_from http://127.0.0.1:8006;')" yes \
    "a rate with a size source is accepted"
check "$(conf_ok 'l402_size_from http://127.0.0.1:8006;')" no \
    "l402_size_from without l402_amount_msat_per_mib is refused"
check "$(conf_ok 'l402_amount_msat_per_mib 0;')" no "a rate that isn't positive is refused"
check "$(conf_ok 'l402_amount_msat_per_mib 10; l402_size_from 127.0.0.1:8006;')" no \
    "a size source that isn't an http URL is refused"

if [ "$failures" -ne 0 ]; then
    docker exec "$container" cat /tmp/bytes.log || true
    echo "$failures byte-pricing check(s) failed"
    exit 1
fi
echo "✅ Byte-pricing checks passed"
