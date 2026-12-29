//! `ngx_l402_core` — pure, dependency-light logic extracted from the main
//! `ngx_l402` nginx module so it can be unit-tested with plain `cargo test`.
//!
//! The main crate is a `cdylib` that links nginx via `nginx-sys`; a test binary
//! built from it can't resolve nginx's runtime-provided symbols, so it can't
//! host runnable unit tests. The custody-critical pure pieces live here
//! instead, where `cargo test -p ngx_l402_core`
//! runs in seconds with no nginx and no Docker. A silent change to any of these
//! can strand user funds, so each is pinned by tests in its own module.

mod byte_price;
mod cashu_error;
mod dleq;
mod escaping;
mod fast_exit;
mod fee;
mod info;
mod keyset_refresh;
mod l402_header;
mod mcp;
mod nginx_version;
mod p2pk;
mod payment_page;
mod proof_mapping;
mod rate_limit;
mod redact;
mod replay_cache;
mod tenant;
mod wallet_seed;
mod x_lightning;

pub use byte_price::{
    amount_caveat, parse_size_from, size_from_head, size_price_msat, size_url, token_covers,
};
pub use cashu_error::CashuError;
pub use dleq::{parse_require_dleq, verify_proof_dleq_offline, DleqCheck};
pub use escaping::{escape_json, html_escape};
pub use fast_exit::install_fast_exit;
pub use fee::{fee_reserve_msat, melt_reserve_msat, sat_to_msat, MSAT_PER_SAT};
pub use info::{render as render_info, GlobalInfo, LocationInfo};
pub use keyset_refresh::{
    known_keyset_proofs, KeysetRefresh, KeysetRefreshLimiter, DEFAULT_KEYSET_REFRESH_INTERVAL,
};
pub use l402_header::{
    is_l402_scheme, is_payment_scheme, parse_l402_header_value, payment_hash_from_identifier,
};
pub use mcp::{
    classify as classify_mcp_request, classify_body as classify_mcp_body, decode_mcp_name,
    json_content_type as mcp_json_content_type, jsonrpc_error_body, jsonrpc_error_response,
    mcp_tool_price_key, source as mcp_source, McpDecision, McpHeaders, McpSource, McpToolPrice,
    JSONRPC_INVALID_REQUEST, MCP_CHARGEABLE_METHODS, MCP_HEADER_MISMATCH, MCP_MIN_HEADER_VERSION,
    MCP_PAYMENT_REQUIRED, MCP_UNSUPPORTED_PROTOCOL_VERSION,
};
pub use nginx_version::nginx_security_warning;
pub use p2pk::{parse_p2pk_secret_key, verify_permanent_p2pk_lock, InvalidP2pkKey};
pub use payment_page::render_payment_page;
pub use proof_mapping::proof_mapping_key;
pub use rate_limit::{invoice_rate_limit_key, parse_rate_limit};
pub use redact::redact_redis_url;
pub use replay_cache::{ReplayCache, DEFAULT_REPLAY_CACHE_CAP};
pub use tenant::{parse_tenant, Tenant, TenantError, TenantRegistry};
pub use wallet_seed::{
    derive_wallet_seed, generate_mnemonic, is_valid_mnemonic, wallet_fingerprint, InvalidMnemonic,
    WALLET_SEED_LEN,
};
pub use x_lightning::{
    macaroon_record_key, macaroon_record_key_for, macaroon_record_ttl, parse_preimage,
};
