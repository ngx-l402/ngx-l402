# Cashu eCash

The module supports [Cashu](https://cashu.space) eCash tokens as an alternative payment method to Lightning invoices.

---

## Paying with a Token

Clients send the token in the `X-Cashu` header, per [NUT-24](https://github.com/cashubtc/nuts/blob/main/24.md):

```bash
curl -i https://your-gateway/protected -H "X-Cashu: cashuB..."
```

The token must come from a mint in `CASHU_WHITELISTED_MINTS` and cover the route's price.

`Authorization: Cashu <token>` is also accepted and wins if both are sent. It predates
NUT-24 support here; new clients should use `X-Cashu`. An `Authorization` header of
another scheme, such as a Blossom client's BUD-02 `Nostr` upload auth, is the
upstream's: the `X-Cashu` token beside it still pays.

### Refused tokens

A refused `X-Cashu` token gets `400` with an `X-Reason`, as
[BUD-07](https://github.com/hzrd149/blossom/blob/master/buds/07.md#error-handling)
asks of a failed payment proof:

| `X-Reason` | Cause |
|---|---|
| `malformed token` | Can't be decoded |
| `invalid token` | Names a keyset the mint doesn't have, or in P2PK mode carries a NUT-12 DLEQ proof that is missing or wrong |
| `token already spent` | Already used here, or in P2PK mode no longer unspent at the mint |
| `mint not accepted` | Not from a mint in `CASHU_WHITELISTED_MINTS` |
| `unit not accepted` | Not in `sat` or `msat` |
| `amount too low` | Below the price once the mint's input fee is taken out |
| `lock not accepted` | In P2PK mode: not P2PK-locked to the gateway's key, or locked with a locktime |

`Authorization: Cashu` keeps the answers of the L402 scheme it sits beside: `401`
for a malformed, invalid or spent token, `400` for the rest, and no `X-Reason`.
A `500` is the gateway's failure and has no reason:
[don't discard the token](index.md#response-codes).

---

## Standard Mode vs P2PK Mode

| | Standard Mode | P2PK Mode |
|---|---|---|
| **How it works** | Calls `wallet.receive()` → contacts mint to swap tokens | Verifies token locked to proxy's public key locally |
| **Speed** | Slower (blocks on mint API call per request) | Fast (milliseconds — no mint call!) |
| **Best for** | Low-traffic or simple setups | High-traffic production deployments |
| **Extra requirement** | None | `CASHU_WHITELISTED_MINTS` is required |

---

## Standard Mode Setup

```bash
Environment=CASHU_ECASH_SUPPORT=true
Environment=CASHU_DB_PATH=/var/lib/nginx/cashu_tokens.db
# BIP39 wallet mnemonic (NUT-13 backup phrase); unset = auto-generated on first run
Environment=CASHU_WALLET_MNEMONIC="word1 word2 ... word12"

# Whitelist accepted mints (comma-separated). Optional, but see the note below.
Environment=CASHU_WHITELISTED_MINTS=https://mint1.example.com,https://mint2.example.com

# Optional: Auto-redeem to Lightning
Environment=CASHU_REDEEM_ON_LIGHTNING=true
Environment=CASHU_REDEMPTION_INTERVAL_SECS=3600
```

Standard mode also answers a 402 with an `X-Cashu` payment request, stating the
amount, unit and accepted mints. It carries no NUT-10 lock — that is what P2PK
mode adds — but wallets need it to construct a payable token.

> **Set `CASHU_WHITELISTED_MINTS`.** The mint list *is* the `m` field of the
> payment request, so leaving it unset means there is nothing to advertise, no
> challenge is sent, and NUT-24 wallets cannot pay at all — on any deployment.
> Where callers are untrusted it does a second job: without it, someone can
> present tokens from a mint they run themselves and pass the paywall for free.

> **⚠️ Security**: `CASHU_WALLET_MNEMONIC` is the BIP39 phrase that derives the wallet seed (NUT-13) — the only backup of your wallet. Anyone with it can steal your tokens, and losing it loses the funds. It's a 12/24-word phrase (not a hex secret); leave it unset to auto-generate and persist one on first run, and never commit it to Git. On startup the module records a seed fingerprint next to the DB and refuses to start if a later mnemonic doesn't match — delete `wallet.fingerprint` to switch wallets intentionally.

---

## P2PK Mode Setup (High Performance)

```bash
Environment=CASHU_P2PK_MODE=true
Environment=CASHU_P2PK_PRIVATE_KEY=<your-private-key-hex>
# CASHU_WHITELISTED_MINTS is REQUIRED in P2PK mode
Environment=CASHU_WHITELISTED_MINTS=https://mint1.example.com
```

> **⚠️ Security**: `CASHU_P2PK_PRIVATE_KEY` is equally critical. Anyone with this key can spend tokens locked to your public key. Generate with `openssl rand -hex 32`.

**How P2PK mode works per request:**

1. Proxy derives a public key from `CASHU_P2PK_PRIVATE_KEY` and sends it to clients via the `X-Cashu` header (NUT-24)
2. Client creates P2PK-locked tokens to that public key
3. Proxy verifies tokens are locked to its public key (NUT-11) — local check, no network call
4. Proxy unlocks proofs with private key (local cryptographic operation)
5. Unlocked proofs are stored directly in CDK database via `wallet.receive_proofs()`
6. Background redemption task finds proofs via `wallet.get_unspent_proofs()` and redeems to Lightning via `wallet.melt()`

---

## Redemption Fee Configuration

With `CASHU_REDEEM_ON_LIGHTNING=true`, one worker periodically melts received tokens to your Lightning backend. In LNURL mode that needs `LNURL_ADDRESS` or `l402_lnurl_addr`; with neither, nginx warns at startup and the ecash accumulates unredeemed.

```bash
# Minimum balance to attempt melting (default: 10 sats)
Environment=CASHU_MELT_MIN_BALANCE_SATS=10

# Percentage to reserve for fees (default: 1%)
Environment=CASHU_MELT_FEE_RESERVE_PERCENT=1

# Minimum fee reserve when percentage is small (default: 4 sats)
Environment=CASHU_MELT_MIN_FEE_RESERVE_SATS=4

# Maximum proofs per melt operation (default: 0 = unlimited)
# Use this if your mint has a per-melt proof limit (e.g. mint.coinos.io = 1000)
Environment=CASHU_MAX_PROOFS_PER_MELT=1000
```

**Fee calculation**: `fee_reserve = max(total_amount × percent/100, min_fee_sats)`

**Example 1** — Large balance (500 sats) with 1% fee reserve:
- Percentage fee: `500 × 1% = 5 sats`
- Minimum fee: `4 sats`
- Used reserve: `max(5, 4) = 5 sats`
- Redeemable: `500 - 5 = 495 sats`

**Example 2** — Small balance (50 sats) with 1% fee reserve:
- Percentage fee: `50 × 1% = 0.5 sats`
- Minimum fee: `4 sats`
- Used reserve: `max(0.5, 4) = 4 sats` ← Minimum kicks in!
- Redeemable: `50 - 4 = 46 sats`

**Example 3** — Proof count limiting when exceeding mint limit (`CASHU_MAX_PROOFS_PER_MELT=1000`):
- **Scenario**: 1282 proofs worth 13,588 sats total
- **Check**: `1282 proofs > 1000 limit` → Limiting triggered
- **Action**: Select first 1000 proofs worth ~10,600 sats
- **Invoice**: Generate invoice for 10,600 sats
- **Remaining**: 282 proofs (~2,988 sats) stay for next cycle
- **Next cycle**: `282 proofs < 1000 limit` → all remaining proofs melted

> Actual melt quote fees are verified against the reserve; warnings appear if the reserve was insufficient.

> The wallet database doesn't keep spent proofs: after each redemption cycle, spent proofs are removed along with their Redis mappings. This needs `CASHU_REDEEM_ON_LIGHTNING=true` and `REDIS_URL`; without either, spent proofs stay in the database as before.

> **Note on `CASHU_WHITELISTED_MINTS`**: If not configured, all mints are accepted in standard mode. **In P2PK mode, whitelisted mints are REQUIRED** for security and the payment request (NUT-24).

---

## SQLite Database Setup

```bash
# One-time setup — persists across restarts
sudo mkdir -p /var/lib/nginx
sudo chown root:nginx /var/lib/nginx
sudo chmod 1770 /var/lib/nginx
```

The `cdk-sqlite` crate automatically creates the database file and tables. Database location: `/var/lib/nginx/cashu_tokens.db`

> [!NOTE]
> This directory holds the token database and, when the mnemonic is
> auto-generated, `wallet.mnemonic` (mode `0600`). Root owns it and nginx writes
> through the group; the sticky bit (the `1` in `1770`) lets nginx delete or
> rename only its own files, so it can't remove or replace the phrase. The module
> refuses a phrase file it doesn't own, and the Docker image sets all this up on
> every start. Include both files in your encrypted backups.
