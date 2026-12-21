//! `.well-known/l402-services` capability manifest.
//!
//! Renders a machine-readable JSON description of every L402-protected
//! location in the running configuration, so agents (and humans) can
//! discover an instance's pricing, accepted payment backends, and route
//! semantics without out-of-band configuration.
//!
//! Decoupled from `ModuleConfig` on purpose: the caller in `lib.rs` walks
//! the per-location configs (which it owns), builds a vector of
//! [`RouteSnapshot`], and hands it here for rendering. Keeps this module
//! free of nginx-FFI internals and trivially unit-testable.

use ngx_l402_core::McpToolPrice;
use serde_json::{json, Value};
use std::env;
use std::sync::OnceLock;

/// Cached snapshot of env-driven manifest fields. Populated by
/// [`init_env_snapshot`] from the master process (where env vars are
/// readable) and read at render time from any worker — nginx clears env
/// vars on `fork()` so workers can't query them directly.
#[derive(Debug, Default)]
struct EnvSnapshot {
    service_name: Option<String>,
    service_description: Option<String>,
    service_operator: Option<String>,
    service_contact: Option<String>,
    ln_client_type: String,
    lnurl_address: Option<String>,
    cashu_enabled: bool,
    cashu_mints: Vec<String>,
    cashu_p2pk: bool,
}

static ENV_SNAPSHOT: OnceLock<EnvSnapshot> = OnceLock::new();

/// Cache env-driven manifest fields once, at module init in the master
/// process. Safe to call multiple times — second and later calls are
/// no-ops via [`OnceLock`].
pub fn init_env_snapshot() {
    let _ = ENV_SNAPSHOT.set(EnvSnapshot {
        service_name: env::var("L402_SERVICE_NAME").ok().filter(|s| !s.is_empty()),
        service_description: env::var("L402_SERVICE_DESCRIPTION")
            .ok()
            .filter(|s| !s.is_empty()),
        service_operator: env::var("L402_SERVICE_OPERATOR")
            .ok()
            .filter(|s| !s.is_empty()),
        service_contact: env::var("L402_SERVICE_CONTACT")
            .ok()
            .filter(|s| !s.is_empty()),
        ln_client_type: env::var("LN_CLIENT_TYPE")
            .unwrap_or_else(|_| "LNURL".to_string())
            .to_uppercase(),
        lnurl_address: env::var("LNURL_ADDRESS").ok().filter(|s| !s.is_empty()),
        cashu_enabled: env::var("CASHU_ECASH_SUPPORT")
            .map(|v| v.trim().eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        cashu_mints: env::var("CASHU_WHITELISTED_MINTS")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        cashu_p2pk: env::var("CASHU_P2PK_MODE")
            .map(|v| v.trim().eq_ignore_ascii_case("true"))
            .unwrap_or(false),
    });
}

fn env_snapshot() -> &'static EnvSnapshot {
    // Lazy fallback: if init_env_snapshot was never called (shouldn't
    // happen in production, but keeps unit-test-style usage sane),
    // populate from whatever env is visible right now.
    ENV_SNAPSHOT.get_or_init(EnvSnapshot::default)
}

/// Cashu support flag from the master-process env snapshot — workers
/// cannot read the environment themselves. Shared with the
/// `l402_info_endpoint` handler.
pub fn cashu_enabled() -> bool {
    env_snapshot().cashu_enabled
}

/// The MCP side of an `l402_mcp on;` route.
#[derive(Clone, Debug)]
pub struct McpSnapshot {
    /// The MCP methods that cost money here (`l402_mcp_charge`).
    pub charged_methods: Vec<String>,
    /// The `l402_mcp_tool` lines, in config order.
    pub tools: Vec<(String, McpToolPrice)>,
}

/// Snapshot of a single l402-protected location, taken at manifest-render
/// time (after all `merge_loc_conf` passes have completed).
#[derive(Clone, Debug)]
pub struct RouteSnapshot {
    pub path: String,
    pub price_msat: i64,
    /// `l402_amount_msat_per_mib`, when the price grows with size;
    /// `price_msat` is then the least it costs.
    pub price_msat_per_mib: Option<i64>,
    pub macaroon_timeout: i64,
    pub lnurl_addr: Option<String>,
    /// `l402_realm` name, when the route is realm-scoped. Decides whether the
    /// macaroon carries `Realm = <name>` or `RequestPath = <path>`.
    pub realm: Option<String>,
    /// `(max_requests, window_secs)` from `l402_invoice_rate_limit`.
    pub rate_limit: Option<(u32, u64)>,
    pub auto_detect_payment: bool,
    /// Set on an `l402_mcp on;` route: what it charges for, tool by tool.
    pub mcp: Option<McpSnapshot>,
    /// True when the operator marked this route with `l402_manifest_hide;` —
    /// exclude from the rendered manifest.
    pub hidden: bool,
}

/// Render the full manifest as a pretty-printed JSON string.
///
/// `routes` is the post-merge snapshot of every location with `l402 on;`.
/// Hidden routes are filtered out here so callers don't have to remember.
pub fn render(routes: &[RouteSnapshot]) -> String {
    let visible: Vec<&RouteSnapshot> = routes.iter().filter(|r| !r.hidden).collect();

    let manifest = json!({
        "version": "1",
        "service": service_block(),
        "payment_methods": payment_methods_block(),
        "routes": visible.iter().map(|r| route_block(r)).collect::<Vec<_>>(),
    });

    // `to_string_pretty` is infallible for `serde_json::Value`; the result
    // is JSON we built, not user input.
    serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| "{}".to_string())
}

fn service_block() -> Value {
    // Service-level metadata is opt-in via env vars. Operators who don't
    // set them get an empty object — the manifest is still valid JSON.
    let snap = env_snapshot();
    let mut block = serde_json::Map::new();
    if let Some(name) = &snap.service_name {
        block.insert("name".to_string(), json!(name));
    }
    if let Some(desc) = &snap.service_description {
        block.insert("description".to_string(), json!(desc));
    }
    if let Some(operator) = &snap.service_operator {
        block.insert("operator".to_string(), json!(operator));
    }
    if let Some(contact) = &snap.service_contact {
        block.insert("contact".to_string(), json!(contact));
    }
    Value::Object(block)
}

fn payment_methods_block() -> Value {
    let snap = env_snapshot();
    let mut methods: Vec<Value> = Vec::new();

    let mut lightning = serde_json::Map::new();
    lightning.insert("type".to_string(), json!("lightning"));
    lightning.insert("backend".to_string(), json!(snap.ln_client_type));
    if snap.ln_client_type.eq_ignore_ascii_case("LNURL") {
        if let Some(addr) = &snap.lnurl_address {
            lightning.insert("address".to_string(), json!(addr));
        }
    }
    methods.push(Value::Object(lightning));

    if snap.cashu_enabled {
        let mut cashu = serde_json::Map::new();
        cashu.insert("type".to_string(), json!("cashu"));
        if !snap.cashu_mints.is_empty() {
            cashu.insert("mints".to_string(), json!(snap.cashu_mints));
        }
        // Both modes challenge in X-Cashu; only P2PK adds a lock to it.
        cashu.insert("challenge_header".to_string(), json!("X-Cashu"));
        if snap.cashu_p2pk {
            cashu.insert("p2pk_supported".to_string(), json!(true));
        }
        methods.push(Value::Object(cashu));
    }

    Value::Array(methods)
}

fn route_block(r: &RouteSnapshot) -> Value {
    let mut block = serde_json::Map::new();
    block.insert("path".to_string(), json!(r.path));

    // Price: `static`, or `per_mib` when it grows with size. Dynamic pricing
    // (Redis-backed) is per-key, not knowable at manifest-render time without
    // a redis round-trip per route — out of scope for v1 of the manifest.
    let mut price = serde_json::Map::new();
    match r.price_msat_per_mib {
        Some(rate) => {
            price.insert("type".to_string(), json!("per_mib"));
            price.insert("amount_msat_per_mib".to_string(), json!(rate));
        }
        None => {
            price.insert("type".to_string(), json!("static"));
        }
    }
    price.insert("amount_msat".to_string(), json!(r.price_msat));
    block.insert("price".to_string(), Value::Object(price));

    // Caveats the macaroon will carry, so agents can pre-validate their L402
    // client logic. The scope is either the exact path or the realm name; the
    // method is bound to whatever the request used, so it is a placeholder.
    let scope = match &r.realm {
        Some(realm) => format!("Realm = {}", realm),
        None => format!("RequestPath = {}", r.path),
    };
    let mut caveats = vec![scope, "RequestMethod = <METHOD>".to_string()];
    // Where one token can meet more than one price, it records what it paid.
    if r.realm.is_some() || r.price_msat_per_mib.is_some() {
        caveats.push("AmountMsat = <MSAT>".to_string());
    }
    if r.mcp.is_some() {
        // A token for an MCP call also names what it was bought for.
        caveats.push("McpTool = <NAME>".to_string());
        caveats.push("McpMethod = <MCP_METHOD>".to_string());
    }
    block.insert("caveats_required".to_string(), json!(caveats));

    if let Some(mcp) = &r.mcp {
        block.insert("mcp".to_string(), mcp_block(mcp));
    }

    if r.macaroon_timeout > 0 {
        block.insert(
            "macaroon_timeout_secs".to_string(),
            json!(r.macaroon_timeout),
        );
    }

    if let Some(addr) = &r.lnurl_addr {
        // Per-route LNURL override (multi-tenant config). Top-level
        // `payment_methods` reflects the server default; this overrides it.
        block.insert("lnurl_addr".to_string(), json!(addr));
    }

    if let Some((max_requests, window_secs)) = r.rate_limit {
        block.insert(
            "rate_limit".to_string(),
            json!({
                "max_requests": max_requests,
                "window_secs": window_secs,
            }),
        );
    }

    if r.auto_detect_payment {
        block.insert("auto_detect_payment".to_string(), json!(true));
    }

    Value::Object(block)
}

/// The `mcp` block of a route: which methods are charged and what each listed
/// tool costs. A tool that isn't listed costs the route's `price`; one listed
/// `free` is spelled as a price type, never as an amount of zero.
fn mcp_block(mcp: &McpSnapshot) -> Value {
    let tools: Vec<Value> = mcp
        .tools
        .iter()
        .map(|(name, price)| {
            let price = match price {
                McpToolPrice::Free => json!({ "type": "free" }),
                McpToolPrice::Msat(msat) => json!({ "type": "static", "amount_msat": msat }),
            };
            json!({ "name": name, "price": price })
        })
        .collect();
    json!({
        "charged_methods": mcp.charged_methods,
        "tools": tools,
    })
}
