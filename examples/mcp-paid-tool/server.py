#!/usr/bin/env python3
"""
ngx-l402 MCP server — let an agent buy API calls over L402.

Exposes two tools to any MCP client (Claude Desktop, etc.):

    list_paid_routes()                  -> the gateway's capability manifest
    call_paid_api(path, method, body)   -> pays the L402 invoice and returns
                                           the response body

Payment is automatic, from a Lightning node you control (LND REST), so the
agent never sees a key or a balance — it just calls the tool and gets data.

Configure via environment variables (see .env.example):

    L402_GATEWAY       base URL of the ngx-l402 gateway (default http://localhost:8000)
    LND_REST_URL       LND REST endpoint used to pay invoices, e.g. https://127.0.0.1:8080
    LND_MACAROON_HEX   hex macaroon with send permission (xxd -ps -c2000 admin.macaroon)
    LND_NO_VERIFY      set to any value to skip TLS verification (self-signed regtest certs)
    L402_MAX_SATS      most that one call may cost, routing fee included, in sats (default 1000)

Dependencies:  pip install -r requirements.txt
"""

import base64
import os
import re

import requests
from mcp.server.fastmcp import FastMCP

GATEWAY = os.environ.get("L402_GATEWAY", "http://localhost:8000").rstrip("/")
LND_REST_URL = os.environ.get("LND_REST_URL")
# An error about a header holding a line break would show the model all of it.
LND_MACAROON_HEX = "".join(os.environ.get("LND_MACAROON_HEX", "").split())
LND_VERIFY_TLS = os.environ.get("LND_NO_VERIFY", "") == ""
MAX_SATS = int(os.environ.get("L402_MAX_SATS", "1000"))

_FIELD_RE = re.compile(r'(\w+)\s*=\s*"([^"]*)"')

mcp = FastMCP("ngx-l402")


def _parse_challenge(header_value):
    fields = dict(_FIELD_RE.findall(header_value or ""))
    macaroon = fields.get("macaroon") or fields.get("token")
    invoice = fields.get("invoice")
    if not macaroon or not invoice:
        raise ValueError(f"could not parse L402 challenge: {header_value!r}")
    return macaroon, invoice


# msat in one bitcoin, and in one milli-, micro-, nano- or picobitcoin.
_MSAT_PER = {"": 10**11, "m": 10**8, "u": 10**5, "n": 100, "p": 0.1}


def _invoice_sats(invoice):
    """What a BOLT11 invoice asks for, in sats: lnbc10u1... is 10 microbitcoin."""
    prefix = invoice.lower().rpartition("1")[0]
    amount = re.fullmatch(r"ln[a-z]+?(\d+)([munp]?)", prefix)
    if not amount:
        raise ValueError("the invoice does not say how much to pay")
    return int(amount[1]) * _MSAT_PER[amount[2]] / 1000


def _pay_invoice(invoice):
    if not (LND_REST_URL and LND_MACAROON_HEX):
        raise RuntimeError(
            "set LND_REST_URL and LND_MACAROON_HEX so the server can pay invoices"
        )
    price = _invoice_sats(invoice)
    if price > MAX_SATS:
        raise RuntimeError(
            f"not paid: the invoice asks for {price:,.0f} sats, more than L402_MAX_SATS={MAX_SATS}"
        )
    # LND's own default for the routing fee, kept within the cap.
    fee = min(price if price <= 1000 else price * 0.05, MAX_SATS - price)
    resp = requests.post(
        f"{LND_REST_URL.rstrip('/')}/v1/channels/transactions",
        headers={"Grpc-Metadata-macaroon": LND_MACAROON_HEX},
        json={"payment_request": invoice, "fee_limit": {"fixed_msat": str(int(fee * 1000))}},
        verify=LND_VERIFY_TLS,
        timeout=60,
    )
    resp.raise_for_status()
    body = resp.json()
    if body.get("payment_error"):
        raise RuntimeError(f"Lightning payment failed: {body['payment_error']}")
    return base64.b64decode(body["payment_preimage"]).hex()


@mcp.tool()
def list_paid_routes() -> str:
    """List the paid routes, prices, and payment backends this API advertises.

    Reads the gateway's /.well-known/l402-services capability manifest.
    """
    resp = requests.get(f"{GATEWAY}/.well-known/l402-services", timeout=15, allow_redirects=False)
    resp.raise_for_status()
    return resp.text


@mcp.tool()
def call_paid_api(path: str, method: str = "GET", body: str = "") -> str:
    """Buy a single call to a paid API route over Lightning and return the body.

    Args:
        path:   route to call, e.g. "/protected" or "/v1/chat/completions"
        method: HTTP method (GET, POST, ...)
        body:   request body for POST/PUT (sent as application/json)

    The L402 invoice is paid automatically from the configured Lightning node.
    """
    # "@other.example/" after the gateway's address would name another host.
    if not path.startswith("/"):
        return 'error: path must start with "/"'
    url = f"{GATEWAY}{path}"
    session = requests.Session()
    headers = {"Content-Type": "application/json"} if body else {}
    data = body or None

    # A redirect could lead to another host, and its invoice would be paid.
    resp = session.request(
        method, url, headers=headers, data=data, timeout=60, allow_redirects=False
    )
    # An `l402_mcp_legacy` location answers an older MCP client's unpaid call
    # with a `200` that still carries the L402 challenge, so the header, not
    # the status alone, says whether payment is due.
    challenged = resp.headers.get("WWW-Authenticate", "").startswith("L402")
    if resp.status_code == 200 and not challenged:
        return resp.text
    if resp.status_code not in (200, 402):
        return f"error: HTTP {resp.status_code}: {resp.headers.get('Location') or resp.text[:500]}"

    macaroon, invoice = _parse_challenge(resp.headers.get("WWW-Authenticate", ""))
    preimage = _pay_invoice(invoice)

    paid_headers = dict(headers)
    paid_headers["Authorization"] = f"L402 {macaroon}:{preimage}"
    resp = session.request(
        method, url, headers=paid_headers, data=data, timeout=60, allow_redirects=False
    )
    if resp.status_code != 200:
        return f"error after payment: HTTP {resp.status_code}: {resp.text[:500]}"
    return resp.text


if __name__ == "__main__":
    mcp.run()
