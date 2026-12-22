#!/usr/bin/env bash
# Checks `l402_x_lightning`: a 402 offers its invoice in BUD-07's X-Lightning
# header too, the preimage sent back there opens the request it was bought for
# once, one that paid less than the request costs gets a new 402, and any other
# proof that can't is refused with 400 and X-Reason. While the `redis` container
# is paused, a proof gets 503 and a 402 offers no X-Lightning, both within
# seconds, and the payment still opens the request once Redis is back. Run
# against a started nginx container whose image has the module and whose
# environment reaches Redis and the LND node that issues invoices; a second
# nginx is served from it on port 8004. <payer> is an LND node
# (`lncli -n regtest`) that can pay those invoices.
#
#   test-x-lightning.sh <container> <payer>
set -euo pipefail

container=$1
payer=$2
failures=0
# Seconds a request may take while Redis is stalled. A Redis call gives up after
# REDIS_TIMEOUT (500 ms), once for each idle connection it tries first, and a
# request makes at most two.
bound=3

# `user nginx` as in the image's own config: the workers of an instance started
# without it run as `nobody`, which can't read the LND cert and macaroon.
conf='user nginx;
pid /tmp/x-lightning.pid;
error_log /tmp/x-lightning.log notice;
load_module /etc/nginx/modules/libngx_l402_lib.so;
events {}
http {
    server {
        listen 8004;
        root /usr/share/nginx/html;
        location /xl {
            l402 on;
            l402_amount_msat_default 1000;
            l402_x_lightning on;
            try_files /index.html =404;
        }
        location /plain {
            l402 on;
            l402_amount_msat_default 1000;
            try_files /index.html =404;
        }
        location = /xl-upload {
            l402 on;
            l402_amount_msat_default 1000;
            l402_amount_msat_per_mib 10000;
            l402_x_lightning on;
            client_max_body_size 8m;
            # Past the paywall: stored.
            try_files /nonexistent @stored;
        }
        location @stored { return 201; }
        location /xl-unsized {
            l402 on;
            l402_amount_msat_default 1000;
            l402_amount_msat_per_mib 10000;
            # Nothing listens there, so no request here can be sized.
            l402_size_from http://127.0.0.1:9;
            l402_x_lightning on;
            try_files /index.html =404;
        }
    }
}'
printf '%s\n' "$conf" | docker exec -i "$container" sh -c 'cat > /tmp/x-lightning.conf'
# Cashu off: a second instance must not open the main instance's wallet.
docker exec -e CASHU_ECASH_SUPPORT=false "$container" nginx -c /tmp/x-lightning.conf
trap 'docker unpause redis 2>/dev/null || true
docker exec "$container" nginx -c /tmp/x-lightning.conf -s quit || true' EXIT

# get <path> <header>... — the status line and headers of a GET, then how long
# it took as `took: <seconds>`.
get() {
    local path=$1
    shift
    local args=()
    for h in "$@"; do args+=(-H "$h"); done
    # `${args[@]+...}`: bash before 4.4 treats an empty array as unset under `set -u`.
    docker run --rm --network "container:$container" curlimages/curl:8.11.1 \
        -s -o /dev/null -D - -w 'took: %{time_total}\n' --max-time 30 \
        ${args[@]+"${args[@]}"} "http://127.0.0.1:8004$path" | tr -d '\r' || true
}

# put <path> <bytes> <header>... — the same for a PUT of that many bytes.
put() {
    local path=$1 size=$2
    shift 2
    local args=()
    for h in "$@"; do args+=(-H "$h"); done
    head -c "$size" /dev/zero |
        docker run --rm -i --network "container:$container" curlimages/curl:8.11.1 \
            -s -o /dev/null -D - --max-time 30 -X PUT -H 'Expect:' --data-binary @- \
            ${args[@]+"${args[@]}"} "http://127.0.0.1:8004$path" | tr -d '\r' || true
}

# head_of <path> — the same for a HEAD.
head_of() {
    docker run --rm --network "container:$container" curlimages/curl:8.11.1 \
        -s -I --max-time 30 "http://127.0.0.1:8004$1" | tr -d '\r' || true
}

status() { awk '$1 ~ "^HTTP/" { print $2; exit }' <<<"$1"; }

# header <response> <name> — the value of that header, empty if absent.
header() { awk -v h="$2" 'tolower($1) == tolower(h) ":" { sub(/^[^:]*: */, ""); print; exit }' <<<"$1"; }

invoice_of() { grep -o 'invoice="[^"]*"' <<<"$1" | cut -d'"' -f2 || true; }

# fast <response> — `yes` if it came within $bound seconds, else how long it took.
fast() {
    awk -v t="$(header "$1" took)" -v b="$bound" 'BEGIN { print (t != "" && t < b) ? "yes" : t "s" }'
}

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

echo "Config:"
out=$(docker exec -e REDIS_URL= -e CASHU_ECASH_SUPPORT=false "$container" \
    nginx -t -c /tmp/x-lightning.conf 2>&1) || true
check "$(grep -c -e 'l402_x_lightning on needs REDIS_URL' -e 'test failed' <<<"$out" || true)" 2 \
    "nginx -t refuses l402_x_lightning without REDIS_URL"

echo "Challenge:"
resp=$(get /xl)
invoice=$(invoice_of "$resp")
check "$(status "$resp")" 402 "an unpaid GET is challenged"
check "${invoice:+found}" found "the challenge has an invoice"
check "$(header "$resp" x-lightning)" "$invoice" "X-Lightning carries the WWW-Authenticate invoice"
hash=$(docker exec "$payer" lncli -n regtest decodepayreq "$invoice" | jq -r '.payment_hash') || true
ttl=$(docker exec redis redis-cli ttl "l402:macaroon:$hash") || true
ttl=${ttl//[^0-9-]/}
ttl=${ttl:-0}
# l402_macaroon_timeout defaults to 0, so the record lives L402_PREIMAGE_TTL_SECONDS.
check "$((ttl > 0 && ttl <= 86400))" 1 "its macaroon waits in Redis, with an expiry (TTL ${ttl}s)"
resp=$(head_of /xl)
check "$(status "$resp")" 402 "an unpaid HEAD is challenged"
check "$(header "$resp" x-lightning)" "" "a HEAD 402 offers no X-Lightning"
resp=$(get /plain)
check "$(status "$resp") $(header "$resp" x-lightning)" "402 " "a location without l402_x_lightning offers none"

echo "Redeeming:"
preimage=$(pay "$invoice")
check "${preimage:+paid}" paid "the invoice is paid"
resp=$(get /plain "X-Lightning: $preimage")
check "$(status "$resp")" 402 "a location without l402_x_lightning ignores the preimage"
resp=$(get /xl "X-Lightning: $preimage")
check "$(status "$resp")" 200 "the preimage in X-Lightning opens the request"
resp=$(get /xl "X-Lightning: $preimage")
check "$(status "$resp") $(header "$resp" x-reason)" "400 payment already used" \
    "the same preimage is refused the second time"

echo "Beside BUD-02 auth, bound to its path:"
nostr='Authorization: Nostr eyJraW5kIjoyNDI0Mn0'
resp=$(get /xl/a "$nostr")
preimage=$(pay "$(invoice_of "$resp")")
check "${preimage:+paid}" paid "a challenge for /xl/a is paid"
resp=$(get /xl/b "$nostr" "X-Lightning: $preimage")
check "$(status "$resp") $(header "$resp" x-reason)" "400 payment not valid for this request" \
    "that payment is refused at /xl/b"
resp=$(get /xl/a "$nostr" "X-Lightning: $preimage")
check "$(status "$resp")" 200 "it opens /xl/a beside an Authorization of another scheme"

echo "Priced by size:"
resp=$(put /xl-upload 1024 "$nostr")
preimage=$(pay "$(header "$resp" x-lightning)")
check "${preimage:+paid}" paid "the X-Lightning invoice of a 1 KiB upload is paid"
resp=$(put /xl-upload 3145728 "$nostr" "X-Lightning: $preimage")
invoice=$(invoice_of "$resp")
check "$(status "$resp") ${invoice:+invoiced}" "402 invoiced" "it doesn't pay for a 3 MiB body: a new 402"
check "$(header "$resp" x-lightning)" "$invoice" "which offers its own invoice in X-Lightning"
resp=$(put /xl-upload 1024 "$nostr" "X-Lightning: $preimage")
check "$(status "$resp")" 201 "it still pays for the body it was bought for"
resp=$(get /xl-unsized)
check "$(status "$resp")" 503 "a request that can't be sized gets 503"
resp=$(get /xl-unsized "X-Lightning: not-a-preimage")
check "$(status "$resp") $(header "$resp" x-reason)" "400 invalid preimage" \
    "a refused proof there still gets its 400"

echo "Bad proofs:"
resp=$(get /xl "X-Lightning: not-a-preimage")
check "$(status "$resp") $(header "$resp" x-reason)" "400 invalid preimage" "a malformed preimage"
resp=$(get /xl "X-Lightning: $(printf '%064d' 0)")
check "$(status "$resp") $(header "$resp" x-reason)" "400 unknown or expired invoice" \
    "a preimage of no invoice issued here"

echo "Redis stalled:"
preimage=$(pay "$(header "$(get /xl)" x-lightning)")
check "${preimage:+paid}" paid "an X-Lightning invoice is paid while Redis answers"
# docker pause freezes Redis, but its kernel still accepts connections and takes
# in what is sent: connected, never answered.
docker pause redis >/dev/null
proof=$(get /xl "X-Lightning: $preimage")
challenge=$(get /xl)
docker unpause redis >/dev/null
check "$(status "$proof")" 503 "its proof gets 503"
check "$(fast "$proof")" yes "within ${bound}s"
check "$(status "$challenge") $(header "$challenge" x-lightning)" "402 " "a 402 offers no X-Lightning"
check "$(fast "$challenge")" yes "within ${bound}s"
resp=$(get /xl "X-Lightning: $preimage")
check "$(status "$resp")" 200 "with Redis back, the proof opens the request"

if [ "$failures" -ne 0 ]; then
    echo "$failures X-Lightning check(s) failed. The second nginx's log, then the container's:"
    docker exec "$container" cat /tmp/x-lightning.log || true
    docker logs "$container" || true
    exit 1
fi
echo "✅ All X-Lightning checks passed"
