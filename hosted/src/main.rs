//! ngx-l402-hosted: lets anyone put a Lightning paywall in front of their API
//! on a shared ngx_l402 gateway, without running nginx themselves.
//!
//! Payments never touch this service: each API's invoices are created by its
//! owner's own Lightning address (`l402_lnurl_addr`), so the gateway is
//! non-custodial. This service only stores settings and writes nginx config.

mod config;
mod db;
mod mcp;
mod nginx;
mod ratelimit;
mod validate;

use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use config::Config;
use db::{ApiRecord, Db, Kind, Status, ToolPrice};
use mcp::SecretCheck;
use nginx::Applier;
use rand::{Rng, RngCore};
use ratelimit::{client_key, Limiter, EVERYONE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tower_http::cors::{AllowOrigin, CorsLayer};
use validate::Invalid;

struct AppState {
    cfg: Config,
    db: Db,
    nginx: Applier,
    limiter: Limiter,
    /// Held while an API's record and nginx config change together.
    writes: tokio::sync::Mutex<()>,
}

type Shared = Arc<AppState>;

// ---------------------------------------------------------------- errors

enum ApiError {
    Bad(String),
    Unauthorized,
    Forbidden(String),
    NotFound,
    Conflict,
    TooMany,
    Unavailable(String),
    Internal,
}

impl From<Invalid> for ApiError {
    fn from(e: Invalid) -> Self {
        ApiError::Bad(e.0)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!("internal error: {e:#}");
        ApiError::Internal
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (code, msg) = match self {
            ApiError::Bad(m) => (StatusCode::BAD_REQUEST, m),
            ApiError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "Missing or wrong manage token.".into(),
            ),
            ApiError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            ApiError::NotFound => (StatusCode::NOT_FOUND, "No API with that id.".into()),
            ApiError::Conflict => (
                StatusCode::CONFLICT,
                "This API was changed at the same time. Reload the page and try again.".into(),
            ),
            ApiError::TooMany => (
                StatusCode::TOO_MANY_REQUESTS,
                "Too many requests. Try again later.".into(),
            ),
            ApiError::Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m),
            ApiError::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong on our side.".into(),
            ),
        };
        (code, Json(serde_json::json!({ "error": msg }))).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

// ---------------------------------------------------------------- helpers

const SLUG_ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";

fn new_slug() -> String {
    let mut rng = rand::thread_rng();
    (0..8)
        .map(|_| SLUG_ALPHABET[rng.gen_range(0..SLUG_ALPHABET.len())] as char)
        .collect()
}

fn random_b64(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}

fn client_ip(st: &AppState, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    if st.cfg.trust_proxy {
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
        {
            return ip;
        }
    }
    peer.ip()
}

fn rate_limit(st: &AppState, ip: IpAddr, bucket: &'static str, max: usize) -> ApiResult<()> {
    limit(st, client_key(ip).to_string(), bucket, max)
}

fn limit(st: &AppState, who: String, bucket: &'static str, max: usize) -> ApiResult<()> {
    if st
        .limiter
        .check(who, bucket, max, Duration::from_secs(3600))
    {
        Ok(())
    } else {
        Err(ApiError::TooMany)
    }
}

/// Run a change to the end even if the client hangs up, so the database and
/// the nginx config can't be left disagreeing.
async fn finish<T: Send + 'static>(
    change: impl std::future::Future<Output = ApiResult<T>> + Send + 'static,
) -> ApiResult<T> {
    tokio::spawn(change).await.unwrap_or_else(|e| {
        tracing::error!("change failed: {e}");
        Err(ApiError::Internal)
    })
}

/// Change one API. `change` gets the record as it is now, not as it was before
/// any slow checks, and nothing else can change it until this is done.
async fn commit(
    st: &Shared,
    slug: &str,
    change: impl FnOnce(&AppState, &mut ApiRecord) -> ApiResult<()> + Send + 'static,
) -> ApiResult<ApiRecord> {
    let (st, slug) = (st.clone(), slug.to_string());
    finish(async move {
        let _guard = st.writes.lock().await;
        let old = st.db.get(&slug)?.ok_or(ApiError::NotFound)?;
        let mut api = old.clone();
        change(&st, &mut api)?;
        if let Err(e) = st
            .nginx
            .apply(vec![(slug.clone(), nginx::render(&api, &st.cfg))])
            .await
        {
            tracing::error!(%slug, "change failed: {e}");
            return Err(ApiError::Unavailable(
                "The gateway couldn't apply that change. Nothing was changed.".into(),
            ));
        }
        if let Err(e) = st.db.update(&api) {
            let undo = vec![(slug.clone(), nginx::render(&old, &st.cfg))];
            if let Err(e) = st.nginx.apply(undo).await {
                tracing::error!(%slug, "undoing the change failed: {e}");
            }
            return Err(e.into());
        }
        api.updated_at = db::now();
        Ok(api)
    })
    .await
}

/// Delete one API: its location first, so it can't serve without a record.
async fn remove(st: &Shared, slug: &str) -> ApiResult<()> {
    let (st, slug) = (st.clone(), slug.to_string());
    finish(async move {
        let _guard = st.writes.lock().await;
        st.db.get(&slug)?.ok_or(ApiError::NotFound)?;
        if let Err(e) = st.nginx.apply(vec![(slug.clone(), None)]).await {
            tracing::error!(%slug, "delete failed: {e}");
            return Err(ApiError::Unavailable(
                "The gateway couldn't remove this API. Please try again.".into(),
            ));
        }
        st.db.delete(&slug)?;
        Ok(())
    })
    .await
}

/// Refuse when `verified` (or waiting) APIs already fill the beta.
fn room_for(st: &AppState, verified: bool) -> ApiResult<()> {
    if st.db.count(verified)? >= st.cfg.max_apis {
        return Err(ApiError::Unavailable(
            "The hosted beta is full right now. Try again later.".into(),
        ));
    }
    Ok(())
}

fn not_disabled(api: &ApiRecord) -> ApiResult<()> {
    if api.status != Status::Disabled {
        return Ok(());
    }
    Err(ApiError::Forbidden(format!(
        "This API was disabled: {}",
        api.status_reason
            .as_deref()
            .unwrap_or("contact the ngx-l402 team")
    )))
}

/// A limit for all clients together, so many addresses don't add up to more.
fn rate_limit_everyone(st: &AppState, bucket: &'static str, max: usize) -> ApiResult<()> {
    rate_limit(st, EVERYONE, bucket, max)
}

/// The same for one API. Only after `authorize`, or anyone could use it up.
fn rate_limit_api(
    st: &AppState,
    api: &ApiRecord,
    bucket: &'static str,
    max: usize,
) -> ApiResult<()> {
    limit(st, api.slug.clone(), bucket, max)
}

/// Load an API and check its manage token.
fn authorize(st: &AppState, slug: &str, headers: &HeaderMap) -> ApiResult<ApiRecord> {
    let token = bearer(headers).ok_or(ApiError::Unauthorized)?;
    let api = st.db.get(slug)?.ok_or(ApiError::NotFound)?;
    if !ct_eq(&hash_token(token), &api.manage_token_hash) {
        return Err(ApiError::Unauthorized);
    }
    Ok(api)
}

fn admin(st: &AppState, headers: &HeaderMap) -> ApiResult<()> {
    let Some(expected) = &st.cfg.admin_token else {
        return Err(ApiError::NotFound);
    };
    match bearer(headers) {
        Some(t) if ct_eq(t, expected) => Ok(()),
        _ => Err(ApiError::Unauthorized),
    }
}

/// Make one request to the upstream through the IP we will pin, so the owner
/// finds out now (not from their users) if the gateway can't reach it.
/// Any HTTP response counts as reachable, even a 404.
async fn probe_upstream(up: &validate::Upstream, ip: IpAddr) -> Result<(), Invalid> {
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(6))
        .user_agent("ngx-l402-hosted/0.1 (reachability check)");
    if !up.is_ip_literal() {
        b = b.resolve(&up.host, SocketAddr::new(ip, up.port));
    }
    let client = b
        .build()
        .map_err(|_| Invalid("Internal error building HTTP client.".into()))?;
    match client.get(up.url()).send().await {
        Ok(_) => Ok(()),
        Err(e) if e.is_timeout() => Err(Invalid(format!(
            "Timed out connecting to {}.",
            up.authority()
        ))),
        Err(_) => Err(Invalid(format!(
            "Couldn't connect to {}. Check the URL and that the API is publicly reachable.",
            up.authority()
        ))),
    }
}

/// Check the tool prices an owner sent. Prices follow the same limits as the
/// default price; `None` means free.
fn validate_tools(tools: &[ToolPrice], cfg: &Config) -> ApiResult<Vec<ToolPrice>> {
    if tools.len() > mcp::MAX_TOOLS {
        return Err(ApiError::Bad(format!(
            "Price at most {} tools; the rest cost the default price.",
            mcp::MAX_TOOLS
        )));
    }
    let mut out: Vec<ToolPrice> = Vec::with_capacity(tools.len());
    for t in tools {
        if !mcp::tool_name_ok(&t.name) {
            return Err(ApiError::Bad(format!(
                "The tool name {:?} can't be priced on its own: use letters, digits, _ - and . only.",
                t.name.chars().take(40).collect::<String>()
            )));
        }
        if out.iter().any(|o| o.name == t.name) {
            return Err(ApiError::Bad(format!(
                "The tool {} is listed twice.",
                t.name
            )));
        }
        let price = match t.price_sats {
            Some(p) => Some(validate::validate_price(p, cfg)?),
            None => None,
        };
        out.push(ToolPrice {
            name: t.name.clone(),
            price_sats: price,
        });
    }
    Ok(out)
}

/// Every price an API can charge: its default and each tool's own.
fn all_prices(default: i64, tools: &[ToolPrice]) -> Vec<i64> {
    let mut p: Vec<i64> = tools.iter().filter_map(|t| t.price_sats).collect();
    p.push(default);
    p
}

/// Check the Lightning address can receive every price. Returns the normalised address.
async fn check_ln_all(st: &AppState, addr: &str, prices: &[i64]) -> ApiResult<String> {
    let info = validate::lookup_lightning_address(addr, &st.cfg).await?;
    for p in prices {
        validate::check_price_fits(&info, *p)?;
    }
    Ok(info.address)
}

/// Parse, resolve and check an upstream of the given kind. For MCP, also
/// read its tools and whether it checks MCP headers. `secret` is for a server
/// that may already require it.
async fn check_upstream_of(
    st: &AppState,
    kind: Kind,
    url: &str,
    secret: Option<&str>,
) -> ApiResult<(validate::Upstream, IpAddr, Option<mcp::McpInfo>)> {
    let up = match kind {
        Kind::Http => validate::parse_upstream(url, &st.cfg)?,
        Kind::Mcp => validate::parse_mcp_upstream(url, &st.cfg)?,
    };
    let pinned = validate::resolve_public(&up.host, up.port, &st.cfg).await?;
    match kind {
        Kind::Http => {
            probe_upstream(&up, pinned).await?;
            Ok((up, pinned, None))
        }
        Kind::Mcp => match mcp::discover(&up, pinned, secret).await? {
            Some(info) => Ok((up, pinned, Some(info))),
            None => Err(ApiError::Bad(
                "That URL answered, but not as an MCP server. Use the URL MCP clients connect to (often ending in /mcp), or choose “HTTP API”.".into(),
            )),
        },
    }
}

// ---------------------------------------------------------------- views

#[derive(Serialize)]
struct ApiView {
    id: String,
    name: String,
    gateway_url: String,
    upstream_url: String,
    price_sats: i64,
    lightning_address: String,
    /// Upstream can require this header to block requests that skip the paywall.
    origin_secret: String,
    status: Status,
    status_reason: Option<String>,
    kind: Kind,
    /// MCP only: tools with their own price (`null` = free).
    tools: Vec<ToolPrice>,
    /// MCP only: the server rejects requests whose MCP headers disagree with the body.
    headers_enforced: bool,
    /// The owner has shown they run the upstream. Until then the paid URL answers 503.
    verified: bool,
    created_at: i64,
    updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_ip: Option<String>,
}

fn view(st: &AppState, a: &ApiRecord, include_ip: bool) -> ApiView {
    ApiView {
        id: a.slug.clone(),
        name: a.name.clone(),
        gateway_url: format!("{}{}", st.cfg.gateway_base_url, nginx::public_path(a)),
        upstream_url: a.upstream_url.clone(),
        price_sats: a.price_sats,
        lightning_address: a.lightning_address.clone(),
        origin_secret: a.origin_secret.clone(),
        status: a.status.clone(),
        status_reason: a.status_reason.clone(),
        kind: a.kind,
        tools: a.tools.clone(),
        headers_enforced: a.headers_enforced,
        verified: a.verified,
        created_at: a.created_at,
        updated_at: a.updated_at,
        created_ip: include_ip.then(|| a.created_ip.clone()),
    }
}

// ---------------------------------------------------------------- handlers

async fn health() -> &'static str {
    "ok"
}

async fn public_config(State(st): State<Shared>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "gateway_base_url": st.cfg.gateway_base_url,
        "min_price_sats": st.cfg.min_price_sats,
        "max_price_sats": st.cfg.max_price_sats,
    }))
}

#[derive(Deserialize)]
struct CreateReq {
    upstream_url: String,
    price_sats: i64,
    lightning_address: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    accept_terms: bool,
    #[serde(default)]
    kind: Kind,
    /// MCP only: tools with their own price.
    #[serde(default)]
    tools: Vec<ToolPrice>,
}

#[derive(Serialize)]
struct CreateResp {
    #[serde(flatten)]
    api: ApiView,
    /// Shown once. Only its hash is stored.
    manage_token: String,
    manage_url: String,
}

async fn create(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<CreateReq>,
) -> ApiResult<(StatusCode, Json<CreateResp>)> {
    let ip = client_ip(&st, &headers, peer);
    rate_limit(&st, ip, "signup", st.cfg.signups_per_ip_per_hour)?;
    if !req.accept_terms {
        return Err(ApiError::Bad("Please accept the beta terms.".into()));
    }
    rate_limit_everyone(&st, "signup", st.cfg.signups_per_hour)?;
    room_for(&st, true)?;
    room_for(&st, false)?;

    let name = validate::validate_name(&req.name)?;
    let price = validate::validate_price(req.price_sats, &st.cfg)?;
    let tools = match req.kind {
        Kind::Http => vec![],
        Kind::Mcp => validate_tools(&req.tools, &st.cfg)?,
    };
    let ln = check_ln_all(&st, &req.lightning_address, &all_prices(price, &tools)).await?;
    let (up, pinned, info) = check_upstream_of(&st, req.kind, &req.upstream_url, None).await?;

    let token = random_b64(32);
    let now = db::now();
    let mut api = ApiRecord {
        slug: new_slug(),
        name: if !name.is_empty() {
            name
        } else {
            info.as_ref()
                .map(|i| i.server_name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| up.host.clone())
        },
        upstream_url: up.url(),
        pinned_ip: pinned.to_string(),
        price_sats: price,
        lightning_address: ln,
        origin_secret: random_hex(24),
        manage_token_hash: hash_token(&token),
        status: Status::Active,
        status_reason: None,
        created_ip: ip.to_string(),
        created_at: now,
        updated_at: now,
        kind: req.kind,
        tools,
        headers_enforced: info.as_ref().is_some_and(|i| i.headers_enforced),
        // The secret was only just made, so no server can know it yet.
        verified: false,
    };

    let shared = st.clone();
    let api = finish(async move {
        let st = shared;
        let _guard = st.writes.lock().await;
        room_for(&st, false)?;
        while st.db.get(&api.slug)?.is_some() {
            api.slug = new_slug();
        }
        st.db.insert(&api)?;
        let location = vec![(api.slug.clone(), nginx::render(&api, &st.cfg))];
        if let Err(e) = st.nginx.apply(location).await {
            let _ = st.db.delete(&api.slug);
            tracing::error!(slug = %api.slug, "create failed: {e}");
            return Err(ApiError::Unavailable(
                "The gateway couldn't load this API. Nothing was saved; please try again.".into(),
            ));
        }
        Ok(api)
    })
    .await?;
    tracing::info!(slug = %api.slug, upstream = %api.upstream_url, price, %ip, "api created");

    let manage_url = format!("{}#manage={}.{}", st.cfg.manage_base_url, api.slug, token);
    Ok((
        StatusCode::CREATED,
        Json(CreateResp {
            api: view(&st, &api, false),
            manage_token: token,
            manage_url,
        }),
    ))
}

async fn get_api(
    State(st): State<Shared>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<ApiView>> {
    let api = authorize(&st, &slug, &headers)?;
    Ok(Json(view(&st, &api, false)))
}

#[derive(Deserialize)]
struct UpdateReq {
    name: Option<String>,
    upstream_url: Option<String>,
    price_sats: Option<i64>,
    lightning_address: Option<String>,
    paused: Option<bool>,
    /// MCP only: replaces the whole list of tool prices.
    tools: Option<Vec<ToolPrice>>,
    /// MCP only: read the server's tools and header check again.
    #[serde(default)]
    rediscover: bool,
}

async fn update_api(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    Json(req): Json<UpdateReq>,
) -> ApiResult<Json<ApiView>> {
    let ip = client_ip(&st, &headers, peer);
    rate_limit(&st, ip, "write", st.cfg.writes_per_ip_per_hour)?;
    let old = authorize(&st, &slug, &headers)?;
    rate_limit_api(&st, &old, "write", st.cfg.writes_per_ip_per_hour)?;
    not_disabled(&old)?;

    // Checks that use the network come first, against the record as it is now.
    let mut new = old.clone();
    if let Some(n) = &req.name {
        let n = validate::validate_name(n)?;
        if !n.is_empty() {
            new.name = n;
        }
    }
    if let Some(p) = req.price_sats {
        new.price_sats = validate::validate_price(p, &st.cfg)?;
    }
    if let Some(t) = &req.tools {
        if new.kind != Kind::Mcp {
            return Err(ApiError::Bad(
                "Tool prices only apply to MCP servers.".into(),
            ));
        }
        new.tools = validate_tools(t, &st.cfg)?;
    }
    let new_url = req.upstream_url.as_deref().unwrap_or(&old.upstream_url);
    let checked = new_url != old.upstream_url || (req.rediscover && new.kind == Kind::Mcp);
    if checked {
        let (up, pinned, info) =
            check_upstream_of(&st, new.kind, new_url, Some(&old.origin_secret)).await?;
        if up.url() != old.upstream_url {
            // Another server: it has to show the secret check too. If it
            // already has one, the endpoint stays live.
            new.verified = secret_check(&up, pinned, &old).await? == SecretCheck::Enforced;
        } else {
            check_move(&old, &up, pinned).await?;
        }
        new.upstream_url = up.url();
        new.pinned_ip = pinned.to_string();
        if let Some(i) = info {
            new.headers_enforced = i.headers_enforced;
        }
    }
    let ln_input = req
        .lightning_address
        .as_deref()
        .unwrap_or(&old.lightning_address);
    // Paused APIs aren't re-checked, so the wallet and the server may have moved.
    let resumed = req.paused == Some(false) && old.status == Status::Paused;
    if req.lightning_address.is_some()
        || resumed
        || all_prices(new.price_sats, &new.tools) != all_prices(old.price_sats, &old.tools)
    {
        // A new price can fall outside the wallet's min/max, so re-check either way.
        new.lightning_address =
            check_ln_all(&st, ln_input, &all_prices(new.price_sats, &new.tools)).await?;
    }
    if resumed && !checked {
        let up = nginx::upstream_of(&old, &st.cfg).ok_or(ApiError::Internal)?;
        let pinned = validate::resolve_public(&up.host, up.port, &st.cfg).await?;
        check_move(&old, &up, pinned).await?;
        new.pinned_ip = pinned.to_string();
    }

    let api = commit(&st, &slug, move |st, api| {
        // An admin may have disabled it during the checks.
        not_disabled(api)?;
        let settings = |a: &ApiRecord| {
            (
                a.upstream_url.clone(),
                a.lightning_address.clone(),
                a.price_sats,
                a.tools.clone(),
                a.verified,
            )
        };
        // The checks above were for these settings together.
        if settings(api) != settings(&old) {
            return Err(ApiError::Conflict);
        }
        if new.upstream_url != old.upstream_url {
            if new.verified != api.verified {
                room_for(st, new.verified)?;
            }
            api.verified = new.verified;
        }
        if req.name.is_some() {
            api.name = new.name;
        }
        api.upstream_url = new.upstream_url;
        api.lightning_address = new.lightning_address;
        api.price_sats = new.price_sats;
        api.tools = new.tools;
        if new.pinned_ip != old.pinned_ip {
            api.pinned_ip = new.pinned_ip;
        }
        if checked {
            api.headers_enforced = new.headers_enforced;
        }
        if let Some(p) = req.paused {
            api.status = if p { Status::Paused } else { Status::Active };
        }
        Ok(())
    })
    .await?;
    tracing::info!(%slug, %ip, "api updated");
    Ok(Json(view(&st, &api, false)))
}

async fn delete_api(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    let ip = client_ip(&st, &headers, peer);
    rate_limit(&st, ip, "write", st.cfg.writes_per_ip_per_hour)?;
    authorize(&st, &slug, &headers)?;
    remove(&st, &slug).await?;
    tracing::info!(%slug, %ip, "api deleted");
    Ok(StatusCode::NO_CONTENT)
}

async fn export_api(
    State(st): State<Shared>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let api = authorize(&st, &slug, &headers)?;
    let body = nginx::render_selfhost(&api, &st.cfg);
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"nginx.conf\""),
            ),
        ],
        body,
    )
        .into_response())
}

// ---- live form checks (same rules as create, nothing is saved)

#[derive(Deserialize)]
struct CheckUpstreamReq {
    upstream_url: String,
}

#[derive(Serialize)]
struct CheckUpstreamResp {
    ok: bool,
    /// `mcp` when the URL answered as an MCP server, else `http`.
    kind: Kind,
    upstream_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp: Option<mcp::McpInfo>,
}

async fn check_upstream(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<CheckUpstreamReq>,
) -> ApiResult<Json<CheckUpstreamResp>> {
    let ip = client_ip(&st, &headers, peer);
    rate_limit(&st, ip, "check", st.cfg.checks_per_ip_per_hour)?;
    rate_limit_everyone(&st, "check", st.cfg.checks_per_hour)?;
    // Try MCP first: the exact URL, then fall back to a plain reachability check.
    let mcp_up = validate::parse_mcp_upstream(&req.upstream_url, &st.cfg)?;
    let pinned = validate::resolve_public(&mcp_up.host, mcp_up.port, &st.cfg).await?;
    if let Some(info) = mcp::discover(&mcp_up, pinned, None).await? {
        return Ok(Json(CheckUpstreamResp {
            ok: true,
            kind: Kind::Mcp,
            upstream_url: mcp_up.url(),
            mcp: Some(info),
        }));
    }
    let up = validate::parse_upstream(&req.upstream_url, &st.cfg)?;
    probe_upstream(&up, pinned).await?;
    Ok(Json(CheckUpstreamResp {
        ok: true,
        kind: Kind::Http,
        upstream_url: up.url(),
        mcp: None,
    }))
}

/// Can this upstream tell the API's gateway secret from none, or a wrong one?
async fn secret_check(
    up: &validate::Upstream,
    ip: IpAddr,
    api: &ApiRecord,
) -> ApiResult<SecretCheck> {
    let is_mcp = api.kind == Kind::Mcp;
    Ok(mcp::check_secret(up, ip, is_mcp, &api.origin_secret, &random_hex(24)).await?)
}

/// Whether an API may follow its domain to another address. Over https the
/// certificate shows that the new server belongs to the domain. Over http it
/// can be anybody's, so for an API that is live it has to pass the check too.
async fn check_move(api: &ApiRecord, up: &validate::Upstream, to: IpAddr) -> ApiResult<()> {
    if !api.verified
        || up.scheme == "https"
        || api.pinned_ip == to.to_string()
        || secret_check(up, to, api).await? == SecretCheck::Enforced
    {
        return Ok(());
    }
    Err(ApiError::Bad(format!(
        "{} points to another server now, which failed the check for your gateway secret. Set the secret up there, then try again.",
        up.host
    )))
}

#[derive(Serialize)]
struct VerifyResp {
    result: SecretCheck,
    api: ApiView,
}

/// Check that the upstream enforces the gateway secret, and put the API live
/// the first time it does. That proves the owner runs the server and closes
/// the side door in one step. A later failed check doesn't take it offline.
async fn verify(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<VerifyResp>> {
    let ip = client_ip(&st, &headers, peer);
    rate_limit(&st, ip, "check", st.cfg.checks_per_ip_per_hour)?;
    let checked = authorize(&st, &slug, &headers)?;
    rate_limit_api(&st, &checked, "check", st.cfg.checks_per_ip_per_hour)?;
    let up = nginx::upstream_of(&checked, &st.cfg).ok_or(ApiError::Internal)?;
    let pinned: IpAddr = checked.pinned_ip.parse().map_err(|_| ApiError::Internal)?;
    let result = secret_check(&up, pinned, &checked).await?;

    let api = if result == SecretCheck::Enforced && !checked.verified {
        let api = commit(&st, &slug, move |st, api| {
            // Only if it still points at the server we checked.
            if !api.verified
                && api.upstream_url == checked.upstream_url
                && api.pinned_ip == checked.pinned_ip
            {
                room_for(st, true)?;
                api.verified = true;
            }
            Ok(())
        })
        .await?;
        tracing::info!(%slug, %ip, live = api.verified, "upstream passed its check");
        api
    } else {
        authorize(&st, &slug, &headers)?
    };
    Ok(Json(VerifyResp {
        result,
        api: view(&st, &api, false),
    }))
}

/// The tools an owner's MCP server lists right now. Unlike
/// `/api/check/upstream`, this works once the server requires the secret.
async fn read_tools(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<mcp::McpInfo>> {
    let ip = client_ip(&st, &headers, peer);
    rate_limit(&st, ip, "check", st.cfg.checks_per_ip_per_hour)?;
    let api = authorize(&st, &slug, &headers)?;
    rate_limit_api(&st, &api, "check", st.cfg.checks_per_ip_per_hour)?;
    let up = nginx::upstream_of(&api, &st.cfg).ok_or(ApiError::Internal)?;
    let pinned: IpAddr = api.pinned_ip.parse().map_err(|_| ApiError::Internal)?;
    mcp::discover(&up, pinned, Some(&api.origin_secret))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::Bad("Your server didn't answer as an MCP server.".into()))
}

#[derive(Deserialize)]
struct CheckLnReq {
    lightning_address: String,
    price_sats: Option<i64>,
}

async fn check_lightning(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<CheckLnReq>,
) -> ApiResult<Json<validate::LnInfo>> {
    let ip = client_ip(&st, &headers, peer);
    rate_limit(&st, ip, "check", st.cfg.checks_per_ip_per_hour)?;
    rate_limit_everyone(&st, "check", st.cfg.checks_per_hour)?;
    let info = validate::lookup_lightning_address(&req.lightning_address, &st.cfg).await?;
    if let Some(p) = req.price_sats {
        validate::check_price_fits(&info, p)?;
    }
    Ok(Json(info))
}

// ---- admin

async fn admin_list(State(st): State<Shared>, headers: HeaderMap) -> ApiResult<Json<Vec<ApiView>>> {
    admin(&st, &headers)?;
    Ok(Json(
        st.db.all()?.iter().map(|a| view(&st, a, true)).collect(),
    ))
}

#[derive(Deserialize, Default)]
struct DisableReq {
    #[serde(default)]
    reason: String,
}

async fn admin_disable(
    State(st): State<Shared>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    body: Option<Json<DisableReq>>,
) -> ApiResult<Json<ApiView>> {
    admin(&st, &headers)?;
    let reason = body.map(|b| b.0.reason).unwrap_or_default();
    let api = commit(&st, &slug, move |_, api| {
        api.status = Status::Disabled;
        api.status_reason = Some(if reason.trim().is_empty() {
            "disabled by admin".into()
        } else {
            reason
        });
        Ok(())
    })
    .await?;
    tracing::warn!(%slug, "api disabled by admin");
    Ok(Json(view(&st, &api, true)))
}

async fn admin_enable(
    State(st): State<Shared>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<ApiView>> {
    admin(&st, &headers)?;
    let old = st.db.get(&slug)?.ok_or(ApiError::NotFound)?;
    let up = nginx::upstream_of(&old, &st.cfg).ok_or(ApiError::Internal)?;
    let pinned = validate::resolve_public(&up.host, up.port, &st.cfg).await?;
    check_move(&old, &up, pinned).await?;
    let prices = all_prices(old.price_sats, &old.tools);
    check_ln_all(&st, &old.lightning_address, &prices).await?;
    let api = commit(&st, &slug, move |st, api| {
        if api.upstream_url != old.upstream_url
            || api.lightning_address != old.lightning_address
            || api.verified != old.verified
        {
            return Err(ApiError::Conflict);
        }
        // Disabled APIs don't count toward the beta cap.
        if api.status == Status::Disabled {
            room_for(st, api.verified)?;
        }
        api.pinned_ip = pinned.to_string();
        api.status = Status::Active;
        api.status_reason = None;
        Ok(())
    })
    .await?;
    tracing::info!(%slug, "api re-enabled by admin");
    Ok(Json(view(&st, &api, true)))
}

async fn admin_delete(
    State(st): State<Shared>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    admin(&st, &headers)?;
    remove(&st, &slug).await?;
    tracing::warn!(%slug, "api deleted by admin");
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- background

/// Make the include directory match the database exactly.
async fn sync_all(st: &AppState) -> anyhow::Result<()> {
    let apis = st.db.all()?;
    let mut changes: Vec<(String, Option<String>)> = apis
        .iter()
        .map(|a| (a.slug.clone(), nginx::render(a, &st.cfg)))
        .collect();
    for slug in st.nginx.existing_slugs().await {
        if !apis.iter().any(|a| a.slug == slug) {
            changes.push((slug, None));
        }
    }
    st.nginx
        .apply(changes)
        .await
        .map_err(|e| anyhow::anyhow!(e.0))
}

/// Periodically re-resolve every active upstream, and its Lightning address. If
/// a name now points at a private address, take that API offline; if the
/// upstream's IPs moved, re-pin.
async fn recheck_upstreams(st: &AppState) {
    let Ok(apis) = st.db.all() else { return };
    let mut found = Vec::new();
    // Side by side: a server can take minutes to fail its check.
    let mut moves = tokio::task::JoinSet::new();
    for api in apis.into_iter().filter(|a| a.status == Status::Active) {
        let Some(up) = nginx::upstream_of(&api, &st.cfg) else {
            continue;
        };
        // Not pinned: the module looks the wallet up again for each invoice.
        if let Ok((_, wallet)) = validate::parse_lightning_address(&api.lightning_address) {
            let lookup = validate::resolve_all_public(&wallet, 443, &st.cfg).await;
            if matches!(lookup, Err(validate::ResolveError::NotPublic)) {
                found.push((api, Err("Lightning address")));
                continue;
            }
        }
        match validate::resolve_all_public(&up.host, up.port, &st.cfg).await {
            Ok(addrs) => {
                let pinned: Option<IpAddr> = api.pinned_ip.parse().ok();
                if !pinned.is_some_and(|p| addrs.contains(&p)) {
                    moves.spawn(async move {
                        let ok = check_move(&api, &up, addrs[0]).await.is_ok();
                        (api, addrs[0], ok)
                    });
                }
            }
            Err(validate::ResolveError::NotPublic) => found.push((api, Err("API"))),
            // Transient DNS trouble: keep serving the IP we already validated.
            Err(validate::ResolveError::Failed(_)) => {}
        }
    }
    while let Some(checked) = moves.join_next().await {
        match checked {
            Ok((api, ip, true)) => found.push((api, Ok(ip))),
            Ok((api, ip, false)) => {
                tracing::warn!(slug = %api.slug, new = %ip, "upstream IP changed, but the server there fails the secret check; keeping the old one");
            }
            Err(e) => tracing::error!("checking a moved upstream failed: {e}"),
        }
    }
    if found.is_empty() {
        return;
    }

    // The checks took a while: leave alone any API that changed meanwhile.
    let _guard = st.writes.lock().await;
    let mut changes = Vec::new();
    let mut updated = Vec::new();
    for (seen, result) in found {
        let Ok(Some(mut api)) = st.db.get(&seen.slug) else {
            continue;
        };
        if api.status != Status::Active
            || api.upstream_url != seen.upstream_url
            || api.pinned_ip != seen.pinned_ip
            || api.lightning_address != seen.lightning_address
            || api.verified != seen.verified
        {
            continue;
        }
        match result {
            Ok(ip) => {
                tracing::info!(slug = %api.slug, new = %ip, "upstream IP changed, re-pinning");
                api.pinned_ip = ip.to_string();
            }
            Err(whose) => {
                let reason = format!("The {whose}'s domain now points to a private address.");
                tracing::warn!(slug = %api.slug, "disabling: {reason}");
                api.status = Status::Disabled;
                api.status_reason = Some(reason);
            }
        }
        changes.push((api.slug.clone(), nginx::render(&api, &st.cfg)));
        updated.push(api);
    }
    match st.nginx.apply(changes).await {
        Ok(()) => {
            for api in &updated {
                if let Err(e) = st.db.update(api) {
                    tracing::error!(slug = %api.slug, "saving recheck result failed: {e}");
                }
            }
        }
        Err(e) => tracing::error!("applying recheck changes failed: {e}"),
    }
}

/// Delete APIs that never passed their server check, so abandoned and
/// throwaway signups don't use up the beta.
async fn expire_unverified(st: &AppState) {
    let _guard = st.writes.lock().await;
    let before = db::now() - st.cfg.unverified_ttl_days * 86_400;
    let slugs = match st.db.stale_unverified(before) {
        Ok(s) if !s.is_empty() => s,
        Ok(_) => return,
        Err(e) => return tracing::error!("finding expired APIs failed: {e:#}"),
    };
    let gone = slugs.iter().map(|s| (s.clone(), None)).collect();
    if let Err(e) = st.nginx.apply(gone).await {
        return tracing::error!("removing expired APIs failed: {e}");
    }
    for slug in &slugs {
        match st.db.delete(slug) {
            Ok(()) => tracing::info!(%slug, "unverified api expired"),
            Err(e) => tracing::error!(%slug, "deleting expired API failed: {e:#}"),
        }
    }
}

// ---------------------------------------------------------------- main

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ngx_l402_hosted=info,tower_http=warn".into()),
        )
        .init();

    let cfg = Config::from_env()?;
    let st = Arc::new(AppState {
        db: Db::open(&cfg.database_path)?,
        nginx: Applier::new(&cfg)?,
        limiter: Limiter::new(),
        writes: tokio::sync::Mutex::new(()),
        cfg,
    });

    // An empty database next to live endpoints is a lost or misplaced file, and
    // the sync would delete them all.
    if st.db.all()?.is_empty() && !st.nginx.existing_slugs().await.is_empty() {
        anyhow::bail!(
            "{} is empty, but {} has endpoints. Restore the database, or empty that directory to start over.",
            st.cfg.database_path.display(),
            st.cfg.nginx_include_dir.display()
        );
    }
    if let Err(e) = sync_all(&st).await {
        tracing::error!("initial nginx sync failed (will keep running): {e:#}");
    }

    let bg = st.clone();
    tokio::spawn(async move {
        let mut tick =
            tokio::time::interval(Duration::from_secs(bg.cfg.recheck_interval_secs.max(60)));
        tick.tick().await; // first tick is immediate; sync_all just ran
        loop {
            tick.tick().await;
            recheck_upstreams(&bg).await;
            expire_unverified(&bg).await;
            bg.limiter.prune(Duration::from_secs(3600));
        }
    });

    let origins: Vec<HeaderValue> = st
        .cfg
        .allowed_origins
        .iter()
        .filter_map(|o| o.parse().ok())
        .collect();
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::PATCH, Method::DELETE])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
        .max_age(Duration::from_secs(3600));

    let app = Router::new()
        .route("/healthz", get(health))
        .route("/api/config", get(public_config))
        .route("/api/apis", post(create))
        .route("/api/check/upstream", post(check_upstream))
        .route("/api/check/lightning-address", post(check_lightning))
        .route(
            "/api/apis/{slug}",
            get(get_api).patch(update_api).delete(delete_api),
        )
        .route("/api/apis/{slug}/nginx.conf", get(export_api))
        .route("/api/apis/{slug}/verify", post(verify))
        .route("/api/apis/{slug}/tools", post(read_tools))
        .route("/api/admin/apis", get(admin_list))
        .route(
            "/api/admin/apis/{slug}",
            axum::routing::delete(admin_delete),
        )
        .route("/api/admin/apis/{slug}/disable", post(admin_disable))
        .route("/api/admin/apis/{slug}/enable", post(admin_enable))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(cors)
        .with_state(st.clone());

    let listener = tokio::net::TcpListener::bind(&st.cfg.bind_addr).await?;
    tracing::info!("listening on {}", st.cfg.bind_addr);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A service with these APIs. Their hosts are addresses, so the tests need
    /// no DNS.
    fn service(name: &str, apis: &[(&str, &str, Status)]) -> Shared {
        std::env::set_var("GATEWAY_BASE_URL", "https://gw.example.org");
        let mut cfg = Config::from_env().unwrap();
        cfg.nginx_include_dir =
            std::env::temp_dir().join(format!("l402-{name}-{}", std::process::id()));
        cfg.nginx_dry_run = true;
        cfg.admin_token = Some("token".into());
        let st = AppState {
            db: Db::open(std::path::Path::new(":memory:")).unwrap(),
            nginx: Applier::new(&cfg).unwrap(),
            limiter: Limiter::new(),
            writes: tokio::sync::Mutex::new(()),
            cfg,
        };
        for (slug, lightning_address, status) in apis {
            let api = ApiRecord {
                slug: slug.to_string(),
                name: "Weather".into(),
                upstream_url: "http://1.1.1.1/".into(),
                pinned_ip: "1.1.1.1".into(),
                price_sats: 10,
                lightning_address: lightning_address.to_string(),
                origin_secret: "f00d".into(),
                manage_token_hash: hash_token("token"),
                status: status.clone(),
                status_reason: None,
                created_ip: "1.2.3.4".into(),
                created_at: 0,
                updated_at: 0,
                kind: Kind::Http,
                tools: vec![],
                headers_enforced: false,
                verified: true,
            };
            st.db.insert(&api).unwrap();
        }
        Arc::new(st)
    }

    fn status(st: &AppState, slug: &str) -> Status {
        st.db.get(slug).unwrap().unwrap().status
    }

    #[tokio::test]
    async fn recheck_covers_the_lightning_address() {
        let st = service(
            "recheck",
            &[
                ("moved234", "alice@127.0.0.1", Status::Active),
                ("stayed23", "alice@8.8.8.8", Status::Active),
            ],
        );
        recheck_upstreams(&st).await;
        let _ = std::fs::remove_dir_all(&st.cfg.nginx_include_dir);
        assert_eq!(status(&st, "moved234"), Status::Disabled);
        assert_eq!(status(&st, "stayed23"), Status::Active);
    }

    /// Its owner can point a domain at a server they don't run.
    #[tokio::test]
    async fn a_live_api_only_moves_to_a_server_that_checks_the_secret() {
        let app = Router::new().fallback(|uri: axum::http::Uri, h: HeaderMap| async move {
            let secret = h.get("x-l402-gateway-secret").is_some_and(|v| v == "f00d");
            match uri.path() == "/open" || secret {
                true => StatusCode::OK,
                false => StatusCode::UNAUTHORIZED,
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let st = service("moves", &[("moved234", "alice@8.8.8.8", Status::Active)]);
        let _ = std::fs::remove_dir_all(&st.cfg.nginx_include_dir);
        let mut api = st.db.get("moved234").unwrap().unwrap();
        let mut up = validate::Upstream {
            scheme: "http".into(),
            host: "127.0.0.1".into(),
            port: addr.port(),
            path: "/closed".into(),
        };
        assert!(check_move(&api, &up, addr.ip()).await.is_ok());
        up.path = "/open".into();
        assert!(check_move(&api, &up, addr.ip()).await.is_err());
        api.verified = false;
        assert!(check_move(&api, &up, addr.ip()).await.is_ok());
    }

    /// The recheck skips an API that isn't live, so its wallet can have moved.
    #[tokio::test]
    async fn going_live_again_covers_the_lightning_address() {
        let st = service(
            "resume",
            &[
                ("paused23", "alice@127.0.0.1", Status::Paused),
                ("disabled", "alice@127.0.0.1", Status::Disabled),
            ],
        );
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer token"));
        let resume = UpdateReq {
            name: None,
            upstream_url: None,
            price_sats: None,
            lightning_address: None,
            paused: Some(false),
            tools: None,
            rediscover: false,
        };
        let resumed = update_api(
            State(st.clone()),
            ConnectInfo(SocketAddr::from(([1, 2, 3, 4], 5))),
            Path("paused23".into()),
            headers.clone(),
            Json(resume),
        );
        assert!(resumed.await.is_err());
        let enabled = admin_enable(State(st.clone()), Path("disabled".into()), headers);
        assert!(enabled.await.is_err());
        let _ = std::fs::remove_dir_all(&st.cfg.nginx_include_dir);
        assert_eq!(status(&st, "paused23"), Status::Paused);
        assert_eq!(status(&st, "disabled"), Status::Disabled);
    }
}
