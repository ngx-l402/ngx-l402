//! Renders one nginx `location` per API and applies changes safely:
//! write files → `nginx -t` → reload, rolling the files back if either step fails,
//! so a bad change can never take the other APIs on the gateway down.

use crate::config::Config;
use crate::db::{ApiRecord, Kind, Status};
use crate::mcp::tool_name_ok;
use crate::validate::{parse_mcp_upstream, parse_upstream, Upstream};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::Mutex;

fn header_banner(slug: &str) -> String {
    format!("# Managed by ngx-l402-hosted. Do not edit: changes are overwritten.\n# api: {slug}\n")
}

/// Re-parse a stored upstream with the rules for its kind.
pub fn upstream_of(api: &ApiRecord, cfg: &Config) -> Option<Upstream> {
    match api.kind {
        Kind::Http => parse_upstream(&api.upstream_url, cfg).ok(),
        Kind::Mcp => parse_mcp_upstream(&api.upstream_url, cfg).ok(),
    }
}

/// The public path of an API on the gateway.
pub fn public_path(api: &ApiRecord) -> String {
    match api.kind {
        Kind::Http => format!("/{}/", api.slug),
        Kind::Mcp => format!("/{}/mcp", api.slug),
    }
}

/// The gateway `location` for one API, or `None` if it should not exist.
pub fn render(api: &ApiRecord, cfg: &Config) -> Option<String> {
    let slug = &api.slug;
    match api.status {
        Status::Disabled => None,
        Status::Paused => Some(format!(
            "{banner}location ^~ /{slug}/ {{\n    default_type application/json;\n    \
             return 503 '{{\"error\":\"This API is paused by its owner.\"}}';\n}}\n",
            banner = header_banner(slug)
        )),
        // Nothing is forwarded or charged for until the owner has shown that
        // they run the upstream.
        Status::Active if !api.verified => Some(format!(
            "{banner}location ^~ /{slug}/ {{\n    default_type application/json;\n    \
             return 503 '{{\"error\":\"This API is not live yet: its owner has not finished setting it up.\"}}';\n}}\n",
            banner = header_banner(slug)
        )),
        Status::Active => {
            // Re-parse instead of trusting the stored string: everything that
            // reaches the config file goes through the same allow-list.
            let up = upstream_of(api, cfg)?;
            let ip: IpAddr = api.pinned_ip.parse().ok()?;
            if api.tools.iter().any(|t| !tool_name_ok(&t.name)) {
                return None;
            }
            Some(render_active(api, &up, ip, cfg))
        }
    }
}

/// `l402_mcp_tool` lines, one per priced or free tool.
fn tool_lines(api: &ApiRecord, indent: &str) -> String {
    let mut out = String::new();
    for t in &api.tools {
        match t.price_sats {
            Some(p) => {
                let _ = writeln!(out, "{indent}l402_mcp_tool  {} {};", t.name, p * 1000);
            }
            None => {
                let _ = writeln!(out, "{indent}l402_mcp_tool  {} free;", t.name);
            }
        }
    }
    out
}

/// Every MCP revision before 2026-07-28.
const BODY_PRICED_VERSIONS: &str = "2024-11-05|2025-03-26|2025-06-18|2025-11-25";

/// Refuse MCP versions we can't price safely. The module prices 2026-07-28 and
/// later from `Mcp-Method`/`Mcp-Name`, so on an upstream that ignores them a
/// client could name a free tool and run another. An upstream that checks them
/// was only seen to do so for 2026-07-28. This lists what is allowed, so there
/// is no later date to slip past. No header at all is fine: that is the first
/// `initialize`, priced from the body. An honest client never sends a newer
/// version than the one its server negotiated.
fn version_guard(api: &ApiRecord, indent: &str) -> String {
    let newest = if api.headers_enforced {
        "|2026-07-28"
    } else {
        ""
    };
    format!(
        "{i}# Only MCP versions this upstream can be priced safely on.\n\
         {i}if ($http_mcp_protocol_version !~ \"^({BODY_PRICED_VERSIONS}{newest})?$\") {{\n\
         {i}    return 400 '{{\"jsonrpc\":\"2.0\",\"error\":{{\"code\":-32022,\"message\":\"Unsupported protocol version\"}}}}';\n\
         {i}}}\n",
        i = indent
    )
}

/// Rewrites redirects from the upstream so its real address never reaches
/// a client. `proxy_redirect default` would miss them: `proxy_pass` targets
/// the pinned IP, while the upstream's redirects name its hostname.
fn redirects(api: &ApiRecord, up: &Upstream) -> String {
    let public = public_path(api);
    let path = up.path.replace('.', "\\.");
    let host = if up.host.contains(':') {
        format!("\\[{}\\]", up.host)
    } else {
        up.host.replace('.', "\\.")
    };
    // The upstream itself, with either scheme or none, and any port: servers
    // behind a proxy often name the ones they see.
    let own = format!("~*^(?:https?:)?//{host}(?::[0-9]+)?");
    let mut rules = Vec::new();
    if api.kind == Kind::Http {
        rules.push(format!("{own}{path}(.*)$ {public}$1"));
        // `Location: /v1/items` without a host. `//host/items` does name one.
        rules.push(format!("~^(?!//){path}(.*)$ {public}$1"));
    }
    // Anything else on the same host: send it to the API's root.
    rules.push(format!("{own}/ /{}/", api.slug));
    rules
        .iter()
        .map(|r| format!("    proxy_redirect             {r};\n"))
        .collect()
}

fn render_active(api: &ApiRecord, up: &Upstream, ip: IpAddr, cfg: &Config) -> String {
    let slug = &api.slug;
    let msat = api.price_sats * 1000;
    let ip_host = match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    // Connect to the IP we validated, not to whatever the name resolves to
    // at reload time: DNS can't later redirect the gateway to a private address,
    // and one API's dead domain can't make `nginx -t` fail for everyone.
    let target = format!("{}://{}:{}{}", up.scheme, ip_host, up.port, up.path);
    let tls = if up.scheme == "https" && !up.is_ip_literal() {
        format!(
            "    # Make sure it's really the upstream before sending it the secret.\n    \
             proxy_ssl_server_name on;\n    \
             proxy_ssl_name {};\n    \
             proxy_ssl_verify on;\n    \
             proxy_ssl_verify_depth 4;\n    \
             proxy_ssl_trusted_certificate {};\n    \
             # APIs at one address would share a session, and with it the name it is for.\n    \
             proxy_ssl_session_reuse off;\n",
            up.host, cfg.upstream_ca_file
        )
    } else {
        String::new()
    };
    let (location, kind_block, allow_methods, expose_headers) = match api.kind {
        Kind::Http => (
            format!("location ^~ /{slug}/"),
            format!(
                "    client_max_body_size       {};\n    proxy_read_timeout         60s;\n",
                cfg.max_body_size
            ),
            "GET, HEAD, POST, PUT, PATCH, DELETE",
            "WWW-Authenticate, X-Cashu",
        ),
        Kind::Mcp => {
            let guard = version_guard(api, "    ");
            (
                format!("location = /{slug}/mcp"),
                format!(
                    "    l402_mcp                   on;\n    \
                     l402_mcp_upstream_validates on;\n    \
                     l402_mcp_legacy            on;\n\
                     {tools}{guard}\n    \
                     # Older clients are priced from the body, which must stay in memory.\n    \
                     client_max_body_size       1m;\n    \
                     client_body_buffer_size    1m;\n    \
                     # Streamed responses and long tool calls.\n    \
                     proxy_buffering            off;\n    \
                     proxy_cache                off;\n    \
                     proxy_read_timeout         300s;\n    \
                     proxy_set_header Connection          \"\";\n",
                    tools = tool_lines(api, "    "),
                ),
                "GET, POST, DELETE",
                "WWW-Authenticate, X-Cashu, Mcp-Session-Id",
            )
        }
    };
    format!(
        r#"{banner}# upstream: {upstream}
# default price: {price} sats per request, paid to {ln}
{location} {{
    default_type               application/json;
    l402                       on;
    l402_amount_msat_default   {msat};
    l402_lnurl_addr            "{ln}";
    l402_macaroon_timeout      {timeout};
    l402_invoice_rate_limit    {rate};
    l402_log_format            json;

    # Browser clients need to read the 402 challenge. The upstream's own CORS
    # headers are dropped so the browser never sees two of each.
    proxy_hide_header Access-Control-Allow-Origin;
    proxy_hide_header Access-Control-Allow-Headers;
    proxy_hide_header Access-Control-Allow-Methods;
    proxy_hide_header Access-Control-Expose-Headers;
    proxy_hide_header Access-Control-Allow-Credentials;
    add_header Access-Control-Allow-Origin   $http_origin always;
    # Whatever the preflight asks for; nginx sends no header when it asks for none.
    add_header Access-Control-Allow-Headers  $http_access_control_request_headers always;
    add_header Access-Control-Allow-Methods  "{allow_methods}" always;
    add_header Access-Control-Expose-Headers "{expose_headers}" always;
    if ($request_method = OPTIONS) {{ return 204; }}
{kind_block}
    proxy_http_version         1.1;
    proxy_connect_timeout      5s;
    # Slow readers would fill the disk.
    proxy_max_temp_file_size   0;
    proxy_set_header Host                  "{authority}";
    # The payment proof is for the gateway, not for the upstream.
    proxy_set_header Authorization         "";
    proxy_set_header X-Cashu               "";
    # Every API shares the gateway's domain, so one's cookies would reach them all.
    proxy_set_header Cookie                "";
    proxy_hide_header Set-Cookie;
    # With these an upstream could undo that, and buffer what should be streamed.
    proxy_ignore_headers X-Accel-Redirect X-Accel-Buffering;
    # Pages share the domain too. Sandboxed, each is a site of its own, without
    # storage or service workers. The rest would count for the whole domain.
    add_header Content-Security-Policy "sandbox allow-scripts allow-forms allow-popups allow-popups-to-escape-sandbox allow-modals allow-downloads" always;
    proxy_hide_header Service-Worker-Allowed;
    proxy_hide_header Clear-Site-Data;
    proxy_hide_header NEL;
    # Lets the upstream reject requests that didn't come through the paywall.
    proxy_set_header X-L402-Gateway-Secret "{secret}";
    proxy_set_header X-Forwarded-For       $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto     $scheme;
    proxy_hide_header X-Powered-By;
{redirects}{tls}    proxy_pass {target};
}}
"#,
        banner = header_banner(slug),
        upstream = up.url(),
        price = api.price_sats,
        ln = api.lightning_address,
        timeout = cfg.macaroon_timeout,
        rate = cfg.invoice_rate_limit,
        authority = up.authority(),
        secret = api.origin_secret,
        redirects = redirects(api, up),
    )
}

/// A standalone config the owner can run on their own nginx + ngx_l402.
/// This is the "take your config with you" export: no lock-in.
pub fn render_selfhost(api: &ApiRecord, cfg: &Config) -> String {
    let up = upstream_of(api, cfg)
        .map(|u| u.url())
        .unwrap_or_else(|| api.upstream_url.clone());
    let (location, mcp) = match api.kind {
        Kind::Http => ("location /".to_string(), String::new()),
        Kind::Mcp => (
            "location = /mcp".to_string(),
            format!(
                "            l402_mcp                   on;\n            \
                 l402_mcp_upstream_validates on;\n            \
                 l402_mcp_legacy            on;\n            \
                 client_body_buffer_size    1m;\n            \
                 proxy_buffering            off;\n            \
                 proxy_read_timeout         300s;\n{}{}",
                tool_lines(api, "            "),
                version_guard(api, "            ")
            ),
        ),
    };
    format!(
        r#"# Self-hosted ngx_l402 config for "{name}"
# Exported from {gateway}{path}
#
# 1. Run nginx with the ngx_l402 module, e.g. the Docker image:
#      docker run -d -p 8000:8000 \
#        -e LN_CLIENT_TYPE=LNURL -e LNURL_ADDRESS={ln} \
#        -e ROOT_KEY=$(openssl rand -hex 32) \
#        -v $PWD/nginx.conf:/etc/nginx/nginx.conf:ro \
#        ghcr.io/ngx-l402/ngx-l402:latest
# 2. Docs: https://ngx-l402.org/docs/

load_module /etc/nginx/modules/libngx_l402_lib.so;

events {{ worker_connections 1024; }}

http {{
    server {{
        listen 8000;

        {location} {{
            l402                       on;
            l402_amount_msat_default   {msat};   # {price} sats per request
            l402_lnurl_addr            "{ln}";
            l402_macaroon_timeout      {timeout};
            l402_invoice_rate_limit    {rate};
{mcp}
            proxy_http_version 1.1;
            proxy_set_header Authorization "";
            proxy_set_header X-Cashu       "";
            # Your server refuses requests without this.
            proxy_set_header X-L402-Gateway-Secret "{secret}";
            proxy_ssl_server_name on;
            proxy_ssl_verify on;
            proxy_ssl_verify_depth 4;
            proxy_ssl_trusted_certificate /etc/ssl/certs/ca-certificates.crt;
            proxy_pass {upstream};
        }}
    }}
}}
"#,
        name = api.name.replace(['\n', '\r', '"'], " "),
        gateway = cfg.gateway_base_url,
        path = public_path(api),
        ln = api.lightning_address,
        msat = api.price_sats * 1000,
        price = api.price_sats,
        timeout = cfg.macaroon_timeout,
        rate = cfg.invoice_rate_limit,
        upstream = up,
        secret = api.origin_secret,
    )
}

/// Applies config changes one batch at a time.
pub struct Applier {
    lock: Mutex<()>,
    dir: PathBuf,
    test_cmd: String,
    reload_cmd: String,
    dry_run: bool,
}

#[derive(Debug)]
pub struct ApplyError(pub String);

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Applier {
    pub fn new(cfg: &Config) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&cfg.nginx_include_dir)?;
        Ok(Applier {
            lock: Mutex::new(()),
            dir: cfg.nginx_include_dir.clone(),
            test_cmd: cfg.nginx_test_cmd.clone(),
            reload_cmd: cfg.nginx_reload_cmd.clone(),
            dry_run: cfg.nginx_dry_run,
        })
    }

    fn path_for(&self, slug: &str) -> PathBuf {
        self.dir.join(format!("{slug}.conf"))
    }

    /// Set each `(slug, content)`: `Some` writes the file, `None` removes it.
    /// All-or-nothing: on failure every file is restored and nginx is not reloaded.
    pub async fn apply(&self, changes: Vec<(String, Option<String>)>) -> Result<(), ApplyError> {
        if changes.is_empty() {
            return Ok(());
        }
        let _guard = self.lock.lock().await;

        let mut previous = Vec::new();
        for (slug, content) in &changes {
            let path = self.path_for(slug);
            let old = tokio::fs::read_to_string(&path).await.ok();
            if old.as_deref() == content.as_deref() {
                continue;
            }
            if let Err(e) = write_or_remove(&path, content.as_deref()).await {
                self.restore(&previous).await;
                return Err(ApplyError(format!("writing {}: {e}", path.display())));
            }
            previous.push((path, old));
        }
        if previous.is_empty() {
            return Ok(()); // nothing actually changed
        }
        if self.dry_run {
            tracing::info!(
                files = previous.len(),
                "dry run: skipping nginx test/reload"
            );
            return Ok(());
        }
        if let Err(e) = run(&self.test_cmd).await {
            self.restore(&previous).await;
            tracing::error!("nginx -t failed, changes rolled back: {e}");
            return Err(ApplyError(format!("nginx rejected the config: {e}")));
        }
        if let Err(e) = run(&self.reload_cmd).await {
            self.restore(&previous).await;
            tracing::error!("nginx reload failed, changes rolled back: {e}");
            return Err(ApplyError(format!("nginx reload failed: {e}")));
        }
        Ok(())
    }

    async fn restore(&self, previous: &[(PathBuf, Option<String>)]) {
        for (path, old) in previous.iter().rev() {
            if let Err(e) = write_or_remove(path, old.as_deref()).await {
                tracing::error!("rollback of {} failed: {e}", path.display());
            }
        }
    }

    /// Slugs that currently have a file on disk. Only files this service wrote:
    /// the directory may hold someone else's config too.
    pub async fn existing_slugs(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(mut rd) = tokio::fs::read_dir(&self.dir).await {
            while let Ok(Some(e)) = rd.next_entry().await {
                if let Some(name) = e.file_name().to_str() {
                    let Some(slug) = name.strip_suffix(".conf") else {
                        continue;
                    };
                    let ours = tokio::fs::read_to_string(e.path())
                        .await
                        .is_ok_and(|c| c.starts_with(&header_banner(slug)));
                    if ours {
                        out.push(slug.to_string());
                    }
                }
            }
        }
        out
    }
}

async fn write_or_remove(path: &PathBuf, content: Option<&str>) -> std::io::Result<()> {
    match content {
        Some(c) => {
            // Write to a dot-file first so nginx never sees a half-written
            // file: the `*.conf` include glob doesn't match it.
            let tmp = path.with_file_name(format!(
                ".{}.tmp",
                path.file_name().and_then(|n| n.to_str()).unwrap_or("api")
            ));
            tokio::fs::write(&tmp, c).await?;
            tokio::fs::rename(&tmp, path).await
        }
        None => match tokio::fs::remove_file(path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

async fn run(cmd: &str) -> Result<(), String> {
    let fut = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .output();
    let out = match tokio::time::timeout(Duration::from_secs(30), fut).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("couldn't run `{cmd}`: {e}")),
        Err(_) => return Err(format!("`{cmd}` timed out")),
    };
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(3).collect();
        Err(tail.into_iter().rev().collect::<Vec<_>>().join(" | "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        std::env::set_var("GATEWAY_BASE_URL", "https://gw.example.org");
        Config::from_env().unwrap()
    }

    fn api(status: Status) -> ApiRecord {
        ApiRecord {
            slug: "abcd2345".into(),
            name: "Weather".into(),
            upstream_url: "https://api.example.com/v1/".into(),
            pinned_ip: "93.184.216.34".into(),
            price_sats: 10,
            lightning_address: "alice@getalby.com".into(),
            origin_secret: "f00d".into(),
            manage_token_hash: String::new(),
            status,
            status_reason: None,
            created_ip: "1.2.3.4".into(),
            created_at: 0,
            updated_at: 0,
            kind: Kind::Http,
            tools: vec![],
            headers_enforced: false,
            verified: true,
        }
    }

    fn mcp_api(enforced: bool) -> ApiRecord {
        let mut a = api(Status::Active);
        a.kind = Kind::Mcp;
        a.upstream_url = "https://mcp.example.com/mcp".into();
        a.headers_enforced = enforced;
        a.tools = vec![
            crate::db::ToolPrice {
                name: "summarize".into(),
                price_sats: Some(50),
            },
            crate::db::ToolPrice {
                name: "ping".into(),
                price_sats: None,
            },
        ];
        a
    }

    #[test]
    fn mcp_location_prices_each_tool() {
        let out = render(&mcp_api(true), &cfg()).unwrap();
        assert!(out.contains("location = /abcd2345/mcp {"));
        assert!(out.contains("l402_mcp                   on;"));
        assert!(out.contains("l402_mcp_legacy            on;"));
        assert!(out.contains("l402_mcp_tool  summarize 50000;"));
        assert!(out.contains("l402_mcp_tool  ping free;"));
        assert!(out.contains("proxy_pass https://93.184.216.34:443/mcp;"));
        assert!(out.contains("proxy_buffering            off;"));
        // Seen to check its headers for 2026-07-28, and for nothing later.
        assert!(out.contains("|2025-11-25|2026-07-28)?$"));
    }

    #[test]
    fn mcp_without_header_checks_refuses_new_clients() {
        let out = render(&mcp_api(false), &cfg()).unwrap();
        assert!(out.contains(
            "if ($http_mcp_protocol_version !~ \"^(2024-11-05|2025-03-26|2025-06-18|2025-11-25)?$\")"
        ));
        // Self-hosting the same server needs the same guard.
        assert!(render_selfhost(&mcp_api(false), &cfg()).contains("$http_mcp_protocol_version !~"));
    }

    #[test]
    fn unverified_api_is_not_forwarded() {
        for mut a in [api(Status::Active), mcp_api(true)] {
            a.verified = false;
            let out = render(&a, &cfg()).unwrap();
            assert!(out.contains("return 503"));
            assert!(!out.contains("proxy_pass"));
            assert!(!out.contains("l402 "));
        }
    }

    #[test]
    fn bad_tool_name_is_not_rendered() {
        let mut a = mcp_api(true);
        a.tools[0].name = "a;b".into();
        assert!(render(&a, &cfg()).is_none());
    }

    #[test]
    fn redirects_are_rewritten() {
        let rules = |upstream: &str| -> Vec<String> {
            let mut a = api(Status::Active);
            a.upstream_url = upstream.into();
            let out = render(&a, &cfg()).unwrap();
            out.lines()
                .filter_map(|l| l.trim().strip_prefix("proxy_redirect "))
                .map(|r| r.trim().into())
                .collect()
        };
        assert_eq!(
            rules("https://api.example.com/v1.0/"),
            [
                r"~*^(?:https?:)?//api\.example\.com(?::[0-9]+)?/v1\.0/(.*)$ /abcd2345/$1;",
                r"~^(?!//)/v1\.0/(.*)$ /abcd2345/$1;",
                r"~*^(?:https?:)?//api\.example\.com(?::[0-9]+)?/ /abcd2345/;",
            ]
        );
        assert_eq!(
            rules("http://[2606:4700::1111]:8080/")[0],
            r"~*^(?:https?:)?//\[2606:4700::1111\](?::[0-9]+)?/(.*)$ /abcd2345/$1;"
        );
    }

    #[test]
    fn active_location_pins_ip_and_keeps_host() {
        let out = render(&api(Status::Active), &cfg()).unwrap();
        assert!(out.contains("location ^~ /abcd2345/ {"));
        assert!(out.contains("l402_amount_msat_default   10000;"));
        assert!(out.contains("l402_lnurl_addr            \"alice@getalby.com\";"));
        assert!(out.contains("proxy_pass https://93.184.216.34:443/v1/;"));
        assert!(out.contains("proxy_set_header Host                  \"api.example.com\";"));
        assert!(out.contains("proxy_ssl_name api.example.com;"));
        assert!(out.contains("proxy_ssl_verify on;"));
        assert!(out.contains("proxy_ssl_trusted_certificate /etc/ssl/certs/ca-certificates.crt;"));
        assert!(out.contains("X-L402-Gateway-Secret \"f00d\""));
    }

    #[test]
    fn apis_do_not_disturb_each_other() {
        for api in [api(Status::Active), mcp_api(true)] {
            let out = render(&api, &cfg()).unwrap();
            for line in [
                "proxy_max_temp_file_size   0;",
                "proxy_ignore_headers X-Accel-Redirect X-Accel-Buffering;",
                "add_header Content-Security-Policy \"sandbox allow-scripts ",
                "proxy_ssl_session_reuse off;",
            ] {
                assert!(out.contains(line), "{line}");
            }
        }
    }

    #[test]
    fn cookies_do_not_cross_apis() {
        for api in [api(Status::Active), mcp_api(true)] {
            let out = render(&api, &cfg()).unwrap();
            assert!(out.contains("proxy_hide_header Set-Cookie;"));
            assert!(out.lines().any(|l| l.split_whitespace().eq([
                "proxy_set_header",
                "Cookie",
                "\"\";"
            ])));
        }
    }

    #[tokio::test]
    async fn only_our_own_files_count_as_apis() {
        let dir = std::env::temp_dir().join(format!("l402-hosted-{}", std::process::id()));
        let mut c = cfg();
        c.nginx_include_dir = dir.clone();
        c.nginx_dry_run = true;
        let applier = Applier::new(&c).unwrap();
        let ours = render(&api(Status::Active), &c);
        applier
            .apply(vec![("abcd2345".into(), ours)])
            .await
            .unwrap();
        std::fs::write(dir.join("default.conf"), "server {}").unwrap();
        let found = applier.existing_slugs().await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, ["abcd2345"]);
    }

    #[test]
    fn paused_and_disabled() {
        assert!(render(&api(Status::Paused), &cfg())
            .unwrap()
            .contains("return 503"));
        assert!(render(&api(Status::Disabled), &cfg()).is_none());
    }

    #[test]
    fn tampered_record_is_not_rendered() {
        let mut a = api(Status::Active);
        a.upstream_url = "https://api.example.com/x;}".into();
        assert!(render(&a, &cfg()).is_none());
    }

    #[test]
    fn selfhost_export_uses_hostname() {
        let out = render_selfhost(&api(Status::Active), &cfg());
        assert!(out.contains("proxy_pass https://api.example.com/v1/;"));
        assert!(out.contains("LNURL_ADDRESS=alice@getalby.com"));
        assert!(out.contains("X-L402-Gateway-Secret \"f00d\""));
        assert!(out.contains("proxy_ssl_verify on;"));
    }
}
