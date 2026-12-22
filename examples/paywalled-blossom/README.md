# Paywalled Blossom server (ngx_l402 example)

A complete, deployable example of ngx_l402 in front of a real service: a
[Blossom](https://github.com/hzrd149/blossom) blob server where nginx terminates
TLS and returns `402` + a Lightning invoice on **both blob downloads and uploads**.
Anyone can pay to store a blob — there is no pubkey whitelist — and every blob
**auto-expires 90 days** after upload, so the server is a rolling, self-cleaning
"latest copy" store: publishers re-upload (and re-pay) to keep their copy fresh.
Useful for any pay-per-blob storage where the operator wants uploads and egress
to pay for themselves.

```
internet ──▶ nginx-l402 (TLS :443 + paywall) ──▶ blossom (:3000)
                   │
                 redis
```

- **nginx-l402** — the module; terminates TLS itself (the official nginx image
  ships `http_ssl_module`), returns `402` + invoice on blob **downloads and
  uploads** (`/upload` + `/mirror`); HEAD/list pass through untouched. Both are
  **priced by size**. Downloads are **realm-scoped**: one payment unlocks, for a
  10-minute window, every blob that costs no more than the one paid for.
- **blossom** — stores blobs on local disk; anyone may upload after paying, and
  blobs auto-expire after 90 days (`requireAuth: false` + an `expiration` rule).
- **redis** — module state (pricing, rate limits).

- **certbot** — issues the Let's Encrypt cert (standalone, port 80) and
  auto-renews it; nginx waits for the cert, then reloads every 6h to pick up
  renewals. Nothing to run or schedule by hand.

Payment mode is **LNURL** — a Lightning address, so there is **no Lightning node
to run on the host**. Sats land in whatever wallet backs the address.

## Prerequisites

- A host with **Docker + Docker Compose**, ports **80 and 443** reachable from
  the internet.
- A **domain** whose **A record points at the host** (certbot needs it to issue
  the cert).
- A **Lightning address** (sats from every paid upload/download land here).

## Configure

| File | Edit |
|---|---|
| `.env` | `ROOT_KEY`, `LNURL_ADDRESS`, `DOMAIN`, `CERTBOT_EMAIL` (copy from `.env.example`) |
| `blossom-config.yml` | `publicDomain` + retention window (`expiration`); base on the upstream example |
| `docker-compose.yml` | image names, if the defaults are unavailable (see comments) |
| `nginx.conf.template` | price / token lifetime (optional; the domain is filled from `.env`) |

```bash
cp .env.example .env
openssl rand -hex 32          # paste into ROOT_KEY in .env
# fill in LNURL_ADDRESS, DOMAIN, CERTBOT_EMAIL in .env
# set publicDomain (+ tune the 90-day `expiration` rule) in blossom-config.yml
```

## Run

```bash
docker compose up -d
```

That's it — certbot obtains the cert before nginx starts, nginx renders the
domain into its config and serves `:443`, and renewals run automatically. Certs
last 90 days and certbot renews them in the background; nothing to schedule.
Watch progress with `docker compose logs -f`.

## Verify

```bash
# A valid-looking but nonexistent blob path → should 402 (paywall hit):
curl -i https://blossom.YOURDOMAIN/0000000000000000000000000000000000000000000000000000000000000000
#   expect: HTTP/2 402  + WWW-Authenticate: L402 ...
```

Then pay for an upload, store a couple of blobs, and `GET` them: the first read
`402`s at that blob's price, and after payment the bytes return. **The same token
then fetches every blob no bigger**, with no second payment, until the 10-minute
realm window expires. A bigger blob `402`s at its own price, so fetch the largest
first.

```bash
# Reuse the macaroon+preimage from the first paid read on a smaller blob:
curl -i -H "Authorization: L402 <macaroon>:<preimage>" \
  https://blossom.YOURDOMAIN/<another-sha256>
#   expect: HTTP/2 200
```

## Enable Cashu (optional)

To accept **Cashu ecash** alongside Lightning, fill the `CASHU_*` block in `.env`
(already in `.env.example` and wired into the `nginx-l402` service). The download
paywall then returns an `X-Cashu` NUT-24 payment request on its `402` **in addition
to** `WWW-Authenticate: L402`, and a client that speaks either can pay. No
`nginx.conf.template` change is needed: the existing `l402 on` location advertises
both once ecash is on.

The keys that matter:

- `CASHU_ECASH_SUPPORT=true` turns it on (empty keeps the server L402-only).
- `CASHU_WHITELISTED_MINTS` — comma-separated mints whose tokens you accept, and
  **required**: with no whitelist the server won't advertise a Cashu challenge,
  because accepting an arbitrary mint would let a forged mint pay. The example
  ships the Minibits (`https://mint.minibits.cash/Bitcoin`) and Coinos
  (`https://mint.coinos.io`) mints.
- `CASHU_WALLET_MNEMONIC` — the server's own ecash wallet seed (12 BIP39 words); it
  receives the tokens. Pin and back it up; it controls the funds.
- `CASHU_REDEEM_ON_LIGHTNING=true` melts received ecash to your configured
  Lightning backend (the LNURL address, in this example).

The wallet and replay state persist in the `cashu-data` volume. A custom
`command` like this one skips the image's entrypoint scripts, so it runs the
Cashu permissions script itself: root keeps the wallet phrase, nginx writes the
database. If you change the command, keep that script, or Cashu refuses the
phrase after the next restart.

Verify the challenge before pointing a client at it:

```bash
curl -si https://blossom.YOURDOMAIN/<64-hex> \
  | grep -iE "HTTP/|x-cashu|www-authenticate"
#   expect a 402 with BOTH an `x-cashu: creqA…` and a `www-authenticate: L402 …` line
```

**Testing with free ecash.** Point the whitelist at a test mint and turn melting
off (fake ecash can't be melted to real Lightning), so no real sats move:

```
CASHU_WHITELISTED_MINTS=https://testnut.cashu.space
CASHU_REDEEM_ON_LIGHTNING=false
```

## Paying uploads with X-Lightning

`/upload` and `/mirror` also put their invoice in an `X-Lightning` header
(`l402_x_lightning on`), so a client whose `Authorization` carries its BUD-02
upload auth can still pay with Lightning: it pays the invoice and re-sends the
upload with the preimage in `X-Lightning` (BUD-07). Blob downloads leave it
off: a BUD-07 client pays per request, so one that prefers `X-Lightning` would
pay for every blob instead of once per realm window.

```bash
curl -si -X PUT --data-binary x https://blossom.YOURDOMAIN/upload \
  | grep -iE "HTTP/|x-lightning"
#   expect a 402 with an `x-lightning: lnbc…` line
```

## Notes

- **blossom-server config** — base `blossom-config.yml` on the upstream example;
  it may need keys (database, dashboard) beyond the minimal file here. Confirm the
  `expiration` duration format and that `requireAuth: false` is supported by your
  blossom-server version — the schema evolves.
- **Macaroon scoping** — downloads use `l402_realm "blossom-read"`, so one payment
  covers every blob this location serves, up to the price paid, for the
  `l402_macaroon_timeout` window (10 min here) instead of one payment per blob. A
  client that needs N related blobs pays once. Note `l402_indefinite_access on` is
  **required** alongside a realm: it disables the single-use preimage check,
  without which the first request claims the preimage and the rest are rejected
  as replays.
- **Paid uploads** — `/upload` and `/mirror` are gated. A paying client
  (**payblob**) PUTs, gets `402`, and re-sends with payment, so a large blob
  crosses the wire **twice** (`PUT -> 402 -> re-PUT`). The `HEAD /upload`
  (BUD-06) preflight is exempt (`l402_exempt_methods HEAD`) and stays free:
  paying it would be wasted, since macaroons are method-bound and a HEAD token
  is rejected on the `PUT`. A BUD-02 upload auth rides `Authorization`, so its
  payment rides a header of its own: `X-Lightning` (see
  [above](#paying-uploads-with-x-lightning)) or `X-Cashu`. L402 also rides
  `Authorization`, so it only works when the upload carries no auth (this
  example's `requireAuth: false`). A
  `HEAD /<sha>` presence check is free for any client (`l402_exempt_methods HEAD`
  on the download location), so a publisher that only references already-stored
  blobs never PUTs: pay-upload them with payblob, then publish. Storage is a flat
  90 days regardless of amount — pricing
  *by* payment would need ngx_l402 to pass a TTL to the storage layer, which it
  can't today.
- **Pricing is by size.** 100 msat per MiB (~100 sats per GiB), 10 sats at least.
  An upload is priced by its `Content-Length`, a download by the size blossom
  gives for the blob (`l402_size_from`), however it was stored. A `/mirror` body
  is a URL, not the blob, so it costs what the largest blob it may store would:
  the rate × `upload.maxSize` (50 GiB in `blossom-config.yml`). Change the two
  together.
- **Invoice rate limit** — every unpaid `PUT` to `/upload` or `/mirror` mints an
  invoice, and with `X-Lightning` its macaroon waits in Redis for a day. So each
  route mints at most 60 a minute per client address, then answers `429` with
  `Retry-After`. A paying client needs one per upload and waits on each payment,
  so it stays well under. The limit keys on the connection's address: behind a
  CDN or load balancer, set
  [`set_real_ip_from`](../../docs/config-env-vars.md#rate-limiting-behind-a-proxy),
  or every client shares one bucket.
- **Browser clients** — BUD-01 wants `Access-Control-Allow-Origin: *` on every
  response. blossom adds it, but the module's own `402`, `400` and `429` never
  reach blossom, so nginx adds it on `/upload` and `/mirror` and exposes
  `WWW-Authenticate`, `X-Lightning`, `X-Cashu`, `X-Reason` and `Retry-After` to
  scripts. The CORS preflight (`OPTIONS`) can't pay, so it is exempt and blossom
  answers it.
- **Read and write realms don't cross** — a `blossom-read` token is rejected on the
  upload route: realms are matched exactly, and the method binding rules it out
  independently. Uploads stay per-blob on purpose (each one holds disk for 90 days);
  see `nginx.conf.template` for how to opt into a write realm instead.
- **Cashu** (optional) — see [Enable Cashu](#enable-cashu-optional) above; the
  `CASHU_*` env is already wired into `.env.example` and the `nginx-l402` service,
  defaulting to the Minibits and Coinos mints.

### Sizing the realm window

A realm token sells a **window of egress**, so the two knobs interact:

- **`l402_macaroon_timeout` must exceed your worst-case fetch.** At the ~20 MB/s
  ceiling below, 400 MB takes ~30s and 2.5 GB about 3 min — the 600s default covers
  both. Shortening the window to curb abuse backfires: the token expires mid-fetch
  and whatever is left starts `402`-ing. The token is checked as each download
  starts, so a single blob may take longer than the window.
- **Bound throughput instead.** `limit_conn blobconn 4` + `limit_rate 5m` caps a
  client at roughly 20 MB/s (`limit_rate` is per connection, and clients commonly
  fetch several blobs at once, so the connection cap is what actually binds).
- **Re-reads in the window are free.** A token opens any blob up to its price until
  it expires, so 10 minutes at 20 MB/s (~12 GB) rides on one payment. If that is
  worth more than 10 sats to you, raise `l402_amount_msat_default`.

## Cost

Disk holds the blobs; **egress bandwidth** is the variable cost, and is exactly
what the paywall recovers.
