# Environment Variables

All configuration is done via environment variables set in `nginx.service` (typically at `/lib/systemd/system/nginx.service`).

They are read once, when nginx starts. `nginx -s reload` keeps the old values, so restart nginx after changing one.

```ini
[Service]
...
Environment=VAR_NAME=value
```

---

## Lightning Client Type

| Variable | Required | Description |
|---|---|---|
| `LN_CLIENT_TYPE` | — | One of: `LND`, `CLN`, `LNURL`, `NWC`, `BOLT12`, `ECLAIR`; defaults to `LNURL`. For LNC, use `LND` with `LNC_PAIRING_PHRASE`. nginx refuses to start on any other value |

## Root Key

| Variable | Required | Description |
|---|---|---|
| `ROOT_KEY` | ✅ | Secret that signs macaroons, at least 32 characters (`openssl rand -hex 32`). nginx refuses to start without it, and changing it invalidates every token already issued |

---

## LND (Direct gRPC)

```bash
Environment=LN_CLIENT_TYPE=LND
Environment=LND_ADDRESS=your-lnd-ip.com
Environment=MACAROON_FILE_PATH=/path/to/macaroon
Environment=CERT_FILE_PATH=/path/to/cert
Environment=ROOT_KEY=your-root-key
```

nginx's worker user (`nginx` in the shipped config) must be able to read
`MACAROON_FILE_PATH` and `CERT_FILE_PATH`.

## LND via Lightning Node Connect (LNC)

```bash
Environment=LN_CLIENT_TYPE=LND
Environment=LNC_PAIRING_PHRASE=<10-word-mnemonic-from-litd>
Environment=LNC_MAILBOX_SERVER=mailbox.terminal.lightning.today:443
Environment=ROOT_KEY=your-root-key
```

## CLN (Core Lightning)

```bash
Environment=LN_CLIENT_TYPE=CLN
Environment=CLN_LIGHTNING_RPC_FILE_PATH=/path/to/lightning-rpc
Environment=ROOT_KEY=your-root-key
```

nginx's worker user must be able to reach the socket: share a group with CLN and
start it with `rpc-file-mode=0660`. Avoid `0666` outside a test setup — it lets
every local user control the node.

## LNURL

```bash
Environment=LN_CLIENT_TYPE=LNURL
Environment=LNURL_ADDRESS=username@your-lnurl-server.com
Environment=ROOT_KEY=your-root-key
```

The username must match the LUD-16 charset (`a-z 0-9 - _ .`); addresses like `user+tag@example.com` are rejected since l402_middleware 2.3.4.

## NWC (Nostr Wallet Connect)

NWC receives payments too: the wallet creates each invoice and is paid directly, no node needed.

```bash
Environment=LN_CLIENT_TYPE=NWC
Environment=NWC_URI=nostr+walletconnect://<pubkey>?relay=<relay_url>&secret=<secret>
Environment=ROOT_KEY=your-root-key
```

Grant the connection `make_invoice`, plus `lookup_invoice` for auto-detect. It never pays, so leave the spending permissions off. The wallet must return `payment_hash` in its `make_invoice` reply.

## BOLT12 (Reusable Offers)

```bash
Environment=LN_CLIENT_TYPE=BOLT12
Environment=BOLT12_OFFER=lno1...
Environment=CLN_LIGHTNING_RPC_FILE_PATH=/path/to/lightning-rpc
Environment=ROOT_KEY=your-root-key
```

> **How it works**: When a client requests a protected resource, the module
> connects to your **CLN node** via the Unix socket at `CLN_LIGHTNING_RPC_FILE_PATH`
> and calls `fetchinvoice` to get a new **BOLT12 invoice** for each request from
> the reusable offer. The node resolves the offer's embedded node ID and
> negotiates the payment parameters over the Lightning network automatically.
> `CLN_LIGHTNING_RPC_FILE_PATH` is therefore **required** alongside `BOLT12_OFFER`,
> with the same socket access as `CLN`.

## Eclair

```bash
Environment=LN_CLIENT_TYPE=ECLAIR
Environment=ECLAIR_ADDRESS=http://127.0.0.1:8282
Environment=ECLAIR_PASSWORD=eclairpass   # REQUIRED — no default; module disables auto-detect if unset
Environment=ROOT_KEY=your-root-key
```

> **⚠️ Security**: `ECLAIR_PASSWORD` is **required** and has no default value.
> If it is not set the Eclair payment-detector is disabled at startup and an
> error is logged. Never use a well-known or placeholder password in production.

---

## Redis (Dynamic Pricing & Replay Protection)

> **Strongly recommended in production.** Without Redis, replay protection uses
> in-process caching only — it is lost on restart and does not work across
> multiple nginx workers. Multi-worker deployments **require** Redis.

> **Not configuring Redis and Redis being down are different.** Leaving
> `REDIS_URL` unset is a choice, and the module degrades to the per-worker cache
> above. A `REDIS_URL` that is set but unreachable is an outage, and so is a
> Redis that takes more than half a second to connect or answer: Lightning
> credentials are refused with **503** and P2PK Cashu tokens with **500** until
> Redis returns, since an attacker who can take Redis down would otherwise reuse
> a single payment without limit. Standard-mode Cashu tokens are still accepted:
> the mint swap already rejects a spent token.

```bash
Environment=REDIS_URL=redis://127.0.0.1:6379

# Connection pool size (default: 4)
Environment=REDIS_POOL_SIZE=4

# TTL for spent Lightning preimages (default: 86400 = 24 hours)
Environment=L402_PREIMAGE_TTL_SECONDS=86400

# TTL for spent Cashu tokens (default: 86400 = 24 hours)
Environment=L402_CASHU_TOKEN_TTL_SECONDS=86400
```

### Setting TTL to "infinite" (permanent replay protection)

A preimage marker already never expires on routes with `l402_macaroon_timeout 0`,
and otherwise outlives the macaroon. Cashu markers always expire after
`L402_CASHU_TOKEN_TTL_SECONDS`. For permanent protection, set a very large value:

```bash
# ~68 years — effectively permanent
Environment=L402_PREIMAGE_TTL_SECONDS=2147483647
Environment=L402_CASHU_TOKEN_TTL_SECONDS=2147483647
```

> **Trade-off**: Permanent keys accumulate in Redis indefinitely. For a busy
> API with many unique tokens this will grow Redis memory over time. Size each
> key at ~100 bytes; 1 million spent tokens ≈ 100 MB.
>
> **Do not set `0`**: Redis rejects `EX 0`, so every P2PK Cashu token is refused
> with `500`, and auto-detect stops caching settled preimages.

---

## Cashu eCash

```bash
Environment=CASHU_ECASH_SUPPORT=true
Environment=CASHU_DB_PATH=/var/lib/nginx/cashu_tokens.db
# BIP39 wallet mnemonic (the Cashu/NUT-13 backup phrase). Leave unset to have one
# generated and saved next to the DB on first run (check the logs for the phrase).
Environment=CASHU_WALLET_MNEMONIC="word1 word2 ... word12"
# Optional: where to persist a generated mnemonic (defaults beside the DB file)
# Environment=CASHU_WALLET_MNEMONIC_FILE=/var/lib/nginx/wallet.mnemonic

# Optional: Whitelist specific mints (comma-separated)
# In standard mode: if not set, all mints are accepted
# In P2PK mode: REQUIRED for security and NUT-24 payment request
Environment=CASHU_WHITELISTED_MINTS=https://mint1.example.com,https://mint2.example.com

# Optional: Auto-redeem Cashu tokens to Lightning
Environment=CASHU_REDEEM_ON_LIGHTNING=true
Environment=CASHU_REDEMPTION_INTERVAL_SECS=3600  # default: 1 hour
```

> **⚠️ Security**: `CASHU_WALLET_MNEMONIC` is the BIP39 phrase that derives the wallet seed (NUT-13). It is the only backup of your wallet — anyone with it can steal your tokens, and losing it loses the funds!
> - 12 or 24 English words; restorable in any NUT-13 wallet (nutshell, cashu-ts, cdk-cli)
> - If unset, one is generated and saved beside the DB on first run — **back it up**
> - On startup the module records a fingerprint of the seed next to the DB and refuses to start if a later mnemonic doesn't match (so a changed/typo'd phrase can't silently orphan a funded wallet); delete the `wallet.fingerprint` file to switch wallets intentionally
> - Never commit it to Git; keep it in a secrets manager
> - A phrase or fingerprint *file* is trusted only if the user nginx's master runs as owns it and no one else can write it; anything else is refused. Keep its directory root-owned and sticky (`chown root:nginx`, `chmod 1770`), as the Docker image does: nginx then writes the database but can't delete, rename or replace the phrase. The module warns at startup when another user could delete or rename one. `CASHU_WALLET_MNEMONIC_FILE` may be a symlink, as Kubernetes secret mounts are; the default `wallet.mnemonic` and the fingerprint may not

### Redemption Fee Handling

```bash
# Minimum balance to attempt melting (default: 10 sats)
Environment=CASHU_MELT_MIN_BALANCE_SATS=10

# Percentage to reserve for fees (default: 1%)
Environment=CASHU_MELT_FEE_RESERVE_PERCENT=1

# Minimum fee reserve when percentage is small (default: 4 sats)
Environment=CASHU_MELT_MIN_FEE_RESERVE_SATS=4

# Maximum proofs per melt operation (default: 0 = unlimited)
# Logic: if proof_count > limit, select first N proofs, rest remain for next cycle
# Use case: prevent hitting mint proof limits (e.g. mint.coinos.io has 1000 proof limit)
Environment=CASHU_MAX_PROOFS_PER_MELT=1000
```

### P2PK Mode (High Performance)

```bash
Environment=CASHU_P2PK_MODE=true
Environment=CASHU_P2PK_PRIVATE_KEY=<your-private-key-hex>
# Public key is derived automatically from the private key
# CASHU_WHITELISTED_MINTS is REQUIRED in P2PK mode
Environment=CASHU_REQUIRE_DLEQ=true   # default: true — keep it on
```

> **⚠️ Security**: `CASHU_P2PK_PRIVATE_KEY` is equally critical. Anyone with this key can spend tokens locked to your public key!
> - Generate with: `openssl rand -hex 32`
> - Never commit to Git or share publicly
> - Keep it secure alongside `CASHU_WALLET_MNEMONIC`

> **🔒 NUT-12 DLEQ (`CASHU_REQUIRE_DLEQ`)**: In P2PK mode, tokens are verified
> on a fast path that **skips the mint swap** for lower latency. DLEQ proofs
> (NUT-12) are what let us confirm offline — using only cached mint keysets —
> that each proof was actually signed by the whitelisted mint. With this check
> off, a forger could submit correctly-shaped, mint-whitelisted proofs that the
> mint never signed and get free service (the operator only finds out at
> redemption time, when the melt fails).
> - **Default `true`**: a proof with no DLEQ data is rejected. Modern Cashu
>   wallets include DLEQ by default, so this is safe.
> - Set `CASHU_REQUIRE_DLEQ=false` only as a temporary safety valve if a
>   real-world wallet ships DLEQ-less tokens. This is **insecure** and re-opens
>   the forged-proof window above.
> - The standard (non-P2PK) mode is unaffected: its mint swap already validates
>   proofs authoritatively.

See [Cashu eCash](./cashu.md) for a full explanation of Standard vs P2PK mode and redemption fee examples.

---

## LND via SOCKS5 / Tor proxy

```bash
# [Optional] Route LND gRPC through a SOCKS5 proxy
Environment=SOCKS5_PROXY=socks5://127.0.0.1:9050
```

---

## Capability Manifest Metadata

These optional variables populate the `service` block in `/.well-known/l402-services`.
All are omitted from the manifest JSON when unset.

```bash
Environment=L402_SERVICE_NAME=My API
Environment=L402_SERVICE_DESCRIPTION=Premium data, paid per request.
Environment=L402_SERVICE_OPERATOR=npub1...   # Nostr pubkey, DID, or free-form
Environment=L402_SERVICE_CONTACT=ops@example.com
```

See [Capability Manifest](./manifest.md) for the full manifest spec.

---

## Logging

```bash
Environment=RUST_LOG=info
# For module-specific debug logs:
Environment=RUST_LOG=ngx_l402_lib=debug,info

# Log per-request performance timing at debug level (only `true` enables it)
Environment=L402_PERF_LOG=true
```

---

## Nginx Location Directives

These are set inside `location {}` blocks in `nginx.conf` (not environment variables).

| Directive | Type | Default | Description |
|---|---|---|---|
| `l402` | boolean¹ | `off` | Enable L402 protection for this location; nested locations inherit it, and `l402 off` in one of them leaves it free |
| `l402_amount_msat_default` | integer | — | Price in millisatoshis (overridden by Redis dynamic pricing). Must be positive: `nginx -t` refuses `0`, a negative value or anything that isn't a number. Cashu payment requests carry a whole number of sats, so a sub-sat price is advertised rounded **up** while Lightning is charged exactly; the module warns at startup when the two diverge |
| `l402_amount_msat_per_mib` | integer | — | Price per MiB of the request, rounded up, never below the location's price; see [Pricing by size](#pricing-by-size) |
| `l402_size_from` | `http://` or `https://` URL | — | Size a request by what `HEAD <url><path>` answers instead of by its body; needs `l402_amount_msat_per_mib` |
| `l402_macaroon_timeout` | integer (seconds) | `0` (disabled) | Macaroon validity window; `0` = no expiry |
| `l402_lnurl_addr` | string | — | Per-location LNURL address for multi-tenant setups |
| `l402_tenant_ref` | tenant name | — | Pay this location's revenue to a tenant defined with `l402_tenant`; see [config-multi-tenant.md](config-multi-tenant.md#named-tenants) |
| `l402_invoice_rate_limit` | `<N>r/s`, `<N>r/m`, `<N>r/h`, or `<N>` (per minute) | disabled | Max invoice generation rate per IP per `location` |
| `l402_auto_detect_payment` | boolean¹ | `off` | Server-side payment detection — queries the Lightning node instead of requiring the client to supply the preimage; nested locations inherit it, and `off` in one of them turns it back off |
| `l402_indefinite_access` | boolean¹ | `off` | Skip the single-use preimage replay check — a single payment stays valid for the macaroon lifetime |
| `l402_realm` | string | — | Bind the macaroon to a named protection space instead of the exact request path, so one payment authorizes every location sharing the name |
| `l402_exempt_methods` | one or more HTTP methods | — | Methods served without payment, e.g. `HEAD`; nested locations inherit it |
| `l402_dry_run` | `on` or `off` | `off` | Log and count what would be blocked, without blocking — see [dry-run.md](dry-run.md) |
| `l402_metrics` | no arguments | — | Serve Prometheus counters from this location; the shipped `nginx.conf` allows only localhost — see [dry-run.md](dry-run.md#prometheus-metrics) |
| `l402_manifest` | no arguments | — | Serve the JSON manifest of this server's paid routes, normally at `/.well-known/l402-services` — see [manifest.md](manifest.md) |
| `l402_manifest_hide` | no arguments | — | Leave this location out of the manifest |
| `l402_info_endpoint` | no arguments | — | Serve a JSON runtime-introspection document (active backend, Redis/Cashu status, post-merge per-location config) from this location — restrict access yourself, see [info.md](info.md) |
| `l402_log_format` | `json` or `text` | `text` | Emit one structured JSON line per L402 access event (verify, challenge, challenge error, rate-limited) — see [logging.md](logging.md) |
| `l402_payment_html` | boolean¹ | `on` | Serve the browser payment page with a `402`. Turn it `off` for API and agent routes to return the challenge headers with an empty body |
| `l402_x_lightning` | `on` or `off` | `off` | Also offer the `402`'s invoice in a BUD-07 `X-Lightning` header, and take its preimage back there; needs `REDIS_URL` — see [lightning.md](lightning.md#bud-07-x-lightning) |

> ¹ **Boolean directives** accept: `on` / `off` / `true` / `false` / `1` / `0` / `yes` / `no` (case-insensitive).

### `http`-level directives

| Directive | Form | Description |
|---|---|---|
| `l402_tenant` | `<name> lnurl=<address>` | Define a named tenant for locations to reference with `l402_tenant_ref`; see [config-multi-tenant.md](config-multi-tenant.md#named-tenants) |

### API routes: skipping the payment page

A `402` normally carries a full HTML page — QR code, copy button, Cashu tab —
for a human paying in a browser. An API client or AI agent reads
`WWW-Authenticate` and discards the body, so on those routes the page is wasted
bytes on every unpaid request.

```nginx
location /v1/ {
    l402                      on;
    l402_amount_msat_default  10000;
    l402_payment_html         off;   # headers only

    proxy_pass http://upstream;
}
```

With it `off` the response is still a `402` and still carries
`WWW-Authenticate` (and `X-Cashu` when Cashu is enabled) — only the body is
dropped. Nothing about the payment flow changes; clients that already parse the
header behave identically.

It inherits into nested locations and follows the usual child-wins rule, so an
inner location can turn the page back `on` under an outer `off`.

### Rate limiting behind a proxy

`l402_invoice_rate_limit` buckets by the **connection's** source address. It
deliberately ignores `X-Real-IP` and `X-Forwarded-For`, because a client can set
those itself — keying on one would let anyone mint a fresh bucket per request
and bypass the limit entirely.

If nginx sits behind a load balancer or CDN, every request arrives from the
proxy's address and would share a single bucket. Configure nginx's own realip
module so the real client address is substituted before the L402 access phase
runs:

```nginx
set_real_ip_from  10.0.0.0/8;      # your proxy's range — and only your proxy's
real_ip_header    X-Real-IP;       # or X-Forwarded-For
```

Listing the trusted ranges is what makes the header safe to believe, and it
keeps that decision with the operator, who knows the topology.

If a rate-limited request arrives carrying an `X-Real-IP` (or an
`X-Forwarded-For` whose leftmost entry) that does not match the connection
address, the module logs this once per worker so the misconfiguration is visible
before users start hitting limits they shouldn't:

```
l402_invoice_rate_limit is bucketing by connection address 10.0.0.7, but this
request carried X-Real-IP: 203.0.113.5. If 10.0.0.7 is your proxy, configure
`set_real_ip_from 10.0.0.7;` with `real_ip_header X-Real-IP;` — otherwise every
client behind it shares one bucket. If nothing proxies to you, a client set that
header itself and this is safe to ignore; the header is never trusted directly,
which is why you are seeing this. Logged once per worker.
```

On a server with no proxy in front of it anyone can trigger that line by sending
the header, and it names their address rather than a proxy's — so treat it as a
prompt to check your topology, not as a `set_real_ip_from` value to paste. If
you are not behind a proxy, ignore it: the rate limit is already keyed correctly.

### Realm-scoped access

By default a macaroon is bound to the exact path it was minted for: paying for
`/a` gives you `/a` and nothing else. `l402_realm` replaces that binding with a
named protection space, so one payment covers every location that names it.

```nginx
location /library/preview {
    l402                      on;
    l402_amount_msat_default  10000;
    l402_macaroon_timeout     300;
    l402_realm                "library";
    l402_indefinite_access    on;

    try_files $uri $uri/index.html =404;
}

location /library/full {
    l402                      on;
    l402_amount_msat_default  10000;
    l402_macaroon_timeout     300;
    l402_realm                "library";
    l402_indefinite_access    on;

    try_files $uri $uri/index.html =404;
}
```

Three things to know before using it:

- **`l402_indefinite_access on` is required.** The client presents the same
  preimage on every path in the realm, and the single-use replay check would
  reject the second request. The module rejects the combination at config-parse
  time, so nginx will not start without it.
- **A token opens only what it paid for.** It records its price
  (`AmountMsat`), and a path in the realm priced higher answers `402` with a
  challenge for its own price.
- **The name is the whole boundary.** Anything naming that realm is reachable
  with one payment, so prefer specific names (`library-2026`) over generic ones
  (`api`), and set `l402_macaroon_timeout` to bound how long access lasts.

The HTTP method is still bound in realm mode: a `GET` token will not satisfy a
`POST`.

See [Realms](./realm.md) for the full treatment — inheritance, nested realms,
and what stays bound.

### Pricing by size

`l402_amount_msat_per_mib` charges for each MiB a request moves, rounded up to
the msat. The location's price, `l402_amount_msat_default` or its Redis price,
is the floor.

An upload is sized by its `Content-Length`; a request without one gets `411`.
The token records what it paid (`AmountMsat`), so a token bought for a small
body gets `402` on a bigger one and still pays for the body it was bought for.

```nginx
location = /upload {
    l402                      on;
    l402_amount_msat_default  10000;   # the floor
    l402_amount_msat_per_mib  100;
    proxy_pass                http://store:3000;
}
```

A download has no body, so `l402_size_from` asks the upstream: the size is the
`Content-Length` of `HEAD <url><path>`, with the request's normalized path
(`$uri`). A `404` costs the floor. Another status, no `Content-Length`, or no
answer within 5 seconds is a `503`. A path that needs percent-encoding, such as
one with a `?`, a space or an accented letter in it, is a `400`: nginx sends
`$uri` decoded, so the upstream could read another path. So is one that a
`rewrite` left without its leading `/` or with a `..`.

Proxy that same `$uri`, so the size is the size of what is served:

```nginx
upstream blob_store { server store:3000; }

location /blobs/ {
    l402                      on;
    l402_amount_msat_default  10000;
    l402_amount_msat_per_mib  100;
    l402_size_from            http://store:3000;
    l402_realm                "blobs";
    l402_indefinite_access    on;
    l402_macaroon_timeout     600;
    proxy_pass                http://blob_store$uri;
}
```

In a realm, a token opens every path priced at or below what it paid, so a
client fetching several files saves by buying the largest first.

Size only a body that is what the request buys. A Blossom `/mirror` body is a
URL, so price that flat.

### Example: auto-detect enabled location

```nginx
location /protected {
    l402                         on;
    l402_amount_msat_default     10000;
    l402_macaroon_timeout        0;
    l402_auto_detect_payment     on;

    try_files /index.html =404;
}
```

### Example: subscription-style (indefinite) access

```nginx
location /subscriber-only {
    l402                         on;
    l402_amount_msat_default     100000;
    l402_macaroon_timeout        2592000;  # 30 days
    l402_indefinite_access       on;       # single payment stays valid until macaroon expires

    try_files /index.html =404;
}
```

> **Warning**: `l402_indefinite_access on` should always be paired with a non-zero
> `l402_macaroon_timeout`. Without an expiry, the macaroon never expires and the
> same preimage grants access forever.

> **Backends that support auto-detect**: `LND`, `CLN`, `BOLT12`, `ECLAIR`, and
> `NWC` where the wallet implements the optional NIP-47 `lookup_invoice`.
> `LND` over LNC and `LNURL` do **not** support server-side lookup.
