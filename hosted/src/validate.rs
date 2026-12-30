//! Input validation.
//!
//! Everything here ends up inside nginx config or makes this server open a
//! connection, so the rules are strict allow-lists, not deny-lists:
//!
//! * upstream URLs must resolve only to public IPs (no SSRF into the VPS,
//!   its private network, or cloud metadata endpoints);
//! * every value written into nginx config is limited to characters that
//!   cannot break out of a directive (`;`, `{`, `"`, `$`, whitespace, ...).

use crate::config::Config;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use url::{Host, Url};

/// A user-facing validation error. The message is shown on the website.
#[derive(Debug)]
pub struct Invalid(pub String);

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn invalid<T>(msg: impl Into<String>) -> Result<T, Invalid> {
    Err(Invalid(msg.into()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
    pub scheme: String,
    /// ASCII hostname or IP literal (IPv6 without brackets).
    pub host: String,
    pub port: u16,
    /// Always starts with `/`. Ends with `/` for an API base URL; an MCP
    /// endpoint keeps its exact path.
    pub path: String,
}

impl Upstream {
    pub fn default_port(&self) -> bool {
        (self.scheme == "https" && self.port == 443) || (self.scheme == "http" && self.port == 80)
    }

    /// `host` or `host:port`, as it goes into the Host header.
    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.default_port() {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    pub fn url(&self) -> String {
        format!("{}://{}{}", self.scheme, self.authority(), self.path)
    }

    pub fn is_ip_literal(&self) -> bool {
        self.host.parse::<IpAddr>().is_ok()
    }
}

/// Characters allowed in an upstream path: unreserved + `/` + `%` escapes.
fn path_char_ok(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '.' | '_' | '~' | '%')
}

fn hostname_ok(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.contains('.')
        && !h.starts_with('.')
        && !h.ends_with('.')
        && h.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
        && h.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

/// Parse and normalise an API base URL (path always ends in `/`).
/// Does not touch the network.
pub fn parse_upstream(input: &str, cfg: &Config) -> Result<Upstream, Invalid> {
    parse(input, cfg, true)
}

/// Parse an MCP endpoint URL. Its path is kept exactly: many servers answer
/// only on `/mcp`, not `/mcp/`.
pub fn parse_mcp_upstream(input: &str, cfg: &Config) -> Result<Upstream, Invalid> {
    parse(input, cfg, false)
}

fn parse(input: &str, cfg: &Config, base_url: bool) -> Result<Upstream, Invalid> {
    let input = input.trim();
    if input.len() > 300 {
        return invalid("The API URL is too long (300 characters max).");
    }
    let url = match Url::parse(input) {
        Ok(u) => u,
        Err(_) => return invalid("Enter a full URL, like https://api.example.com/v1/"),
    };
    let scheme = url.scheme().to_string();
    if scheme != "https" && scheme != "http" {
        return invalid("The API URL must start with https:// or http://");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return invalid("Don't put a username or password in the API URL.");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return invalid("Use the base URL of your API without ?query or #fragment.");
    }
    let host = match url.host() {
        Some(Host::Domain(d)) => {
            let d = d.to_ascii_lowercase();
            if !hostname_ok(&d) {
                return invalid("That hostname doesn't look valid.");
            }
            d
        }
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => ip.to_string(),
        None => return invalid("The API URL needs a hostname."),
    };
    if cfg
        .blocked_hosts
        .iter()
        .any(|b| !b.is_empty() && (host == *b || host.ends_with(&format!(".{b}"))))
    {
        return invalid("That host can't be used as an upstream.");
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !may_connect(&ip, cfg) {
            return invalid("The API must be reachable on a public IP address.");
        }
        // nginx can't check a certificate against an IP address.
        if scheme == "https" {
            return invalid("Use a hostname, not an IP address, in an https:// URL.");
        }
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let mut path = url.path().to_string();
    if !path.chars().all(path_char_ok) || path.contains("//") || path.split('/').any(|s| s == "..")
    {
        return invalid("The URL path can only contain letters, digits, and - . _ ~ / %");
    }
    if base_url && !path.ends_with('/') {
        path.push('/');
    }
    Ok(Upstream {
        scheme,
        host,
        port,
        path,
    })
}

/// True for a public address that isn't blocked, `::ffff:1.2.3.4` being 1.2.3.4.
fn may_connect(ip: &IpAddr, cfg: &Config) -> bool {
    is_public_ip(ip) && !cfg.blocked_ips.contains(&ip.to_canonical())
}

/// True only for globally routable unicast addresses.
pub fn is_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(&v4);
            }
            is_public_v6(v6)
        }
    }
}

fn is_public_v4(ip: &Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || o[0] == 0                                   // 0.0.0.0/8
        || (o[0] == 100 && (o[1] & 0xc0) == 64)        // 100.64.0.0/10 carrier-grade NAT
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)     // 192.0.0.0/24 protocol assignments
        || (o[0] == 198 && (o[1] & 0xfe) == 18)        // 198.18.0.0/15 benchmarking
        || o[0] >= 240                                 // 240.0.0.0/4 reserved
        || o == [168, 63, 129, 16]) // the host of an Azure VM
}

fn is_public_v6(ip: &Ipv6Addr) -> bool {
    let s = ip.segments();
    // Only global unicast 2000::/3, minus ranges that tunnel to or
    // stand in for something else.
    (s[0] & 0xe000) == 0x2000
        && !(s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        && !(s[0] == 0x2001 && s[1] == 0x0000) // Teredo
        && s[0] != 0x2002 // 6to4
}

#[derive(Debug)]
pub enum ResolveError {
    /// The name points (at least partly) at a private or blocked address.
    NotPublic,
    /// DNS failed or timed out. Possibly transient.
    Failed(String),
}

/// Resolve `host` to all its addresses, requiring every one to be public.
/// A name that points partly at 127.0.0.1 is treated as hostile, not as
/// "use the good one".
pub async fn resolve_all_public(
    host: &str,
    port: u16,
    cfg: &Config,
) -> Result<Vec<IpAddr>, ResolveError> {
    // An IP address "resolves" to itself, and is checked like the others.
    let lookup = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host.to_string(), port)),
    )
    .await;
    let mut addrs: Vec<IpAddr> = match lookup {
        Ok(Ok(it)) => it.map(|sa| sa.ip()).collect(),
        Ok(Err(_)) => {
            return Err(ResolveError::Failed(format!(
                "Couldn't resolve {host}. Is the domain right?"
            )))
        }
        Err(_) => return Err(ResolveError::Failed(format!("Timed out resolving {host}."))),
    };
    if addrs.is_empty() {
        return Err(ResolveError::Failed(format!("{host} has no DNS records.")));
    }
    if addrs.iter().any(|ip| !may_connect(ip, cfg)) {
        return Err(ResolveError::NotPublic);
    }
    // IPv4 first: not every VPS has working IPv6 egress.
    addrs.sort_by_key(|ip| !ip.is_ipv4());
    addrs.dedup();
    Ok(addrs)
}

/// Resolve `host` and pick one public IP to pin, preferring IPv4.
pub async fn resolve_public(host: &str, port: u16, cfg: &Config) -> Result<IpAddr, Invalid> {
    match resolve_all_public(host, port, cfg).await {
        Ok(addrs) => Ok(addrs[0]),
        Err(ResolveError::NotPublic) => {
            invalid(format!("{host} resolves to a private or blocked address."))
        }
        Err(ResolveError::Failed(msg)) => invalid(msg),
    }
}

pub fn validate_name(name: &str) -> Result<String, Invalid> {
    let name = name.trim();
    if name.chars().count() > 60 {
        return invalid("Keep the name under 60 characters.");
    }
    if name.chars().any(|c| c.is_control()) {
        return invalid("The name contains unsupported characters.");
    }
    Ok(name.to_string())
}

pub fn validate_price(price: i64, cfg: &Config) -> Result<i64, Invalid> {
    if price < cfg.min_price_sats || price > cfg.max_price_sats {
        return invalid(format!(
            "Price must be between {} and {} sats per request.",
            cfg.min_price_sats, cfg.max_price_sats
        ));
    }
    Ok(price)
}

/// Split and syntax-check a Lightning address (LUD-16). Returns (user, domain).
pub fn parse_lightning_address(addr: &str) -> Result<(String, String), Invalid> {
    let addr = addr.trim().to_ascii_lowercase();
    let Some((user, domain)) = addr.split_once('@') else {
        return invalid("A Lightning address looks like you@walletofsatoshi.com");
    };
    let user_ok = !user.is_empty()
        && user.len() <= 64
        && user.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.' | '+')
        });
    if !user_ok || !hostname_ok(domain) {
        return invalid("That Lightning address doesn't look valid.");
    }
    Ok((user.to_string(), domain.to_string()))
}

#[derive(serde::Deserialize)]
struct PayRequest {
    tag: Option<String>,
    callback: Option<String>,
    #[serde(rename = "minSendable")]
    min_sendable: Option<i64>,
    #[serde(rename = "maxSendable")]
    max_sendable: Option<i64>,
    status: Option<String>,
    reason: Option<String>,
}

/// What a Lightning address accepts, from its LUD-16 payRequest.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LnInfo {
    pub address: String,
    pub min_sats: Option<i64>,
    pub max_sats: Option<i64>,
}

/// A payRequest can carry an avatar of up to about 136 KB (LUD-06).
const MAX_PAY_REQUEST: usize = 256 * 1024;

/// Read a response body, or `None` if it is larger than `max`: the server at
/// the other end is untrusted and could stream forever.
pub async fn read_capped(mut resp: reqwest::Response, max: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        out.extend_from_slice(&chunk);
        if out.len() > max {
            return None;
        }
    }
    Some(out)
}

/// Look up a Lightning address and check it accepts Lightning payments.
pub async fn lookup_lightning_address(addr: &str, cfg: &Config) -> Result<LnInfo, Invalid> {
    let (user, domain) = parse_lightning_address(addr)?;
    // Same SSRF rule as upstreams: we are about to make a request there.
    // Connect to the address we checked: a second lookup could answer differently.
    let ip = resolve_public(&domain, 443, cfg).await?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(6))
        .user_agent("ngx-l402-hosted/0.1")
        .resolve(&domain, SocketAddr::new(ip, 443))
        .build()
        .map_err(|_| Invalid("Internal error building HTTP client.".into()))?;
    let url = format!("https://{domain}/.well-known/lnurlp/{user}");
    let resp = match http.get(&url).send().await {
        Ok(r) => r,
        Err(_) => {
            return invalid(format!(
                "Couldn't reach {domain} to check the Lightning address."
            ))
        }
    };
    if !resp.status().is_success() {
        return invalid(format!(
            "{domain} doesn't know the Lightning address {user}@{domain}."
        ));
    }
    let body = read_capped(resp, MAX_PAY_REQUEST).await;
    let Some(pr) = body.and_then(|b| serde_json::from_slice::<PayRequest>(&b).ok()) else {
        return invalid("The wallet's response wasn't a valid Lightning address reply.");
    };
    if pr.status.as_deref() == Some("ERROR") {
        let why = pr.reason.unwrap_or_else(|| "unknown error".into());
        return invalid(format!("The wallet rejected the Lightning address: {why}"));
    }
    if pr.tag.as_deref() != Some("payRequest") {
        return invalid("That address doesn't accept Lightning payments (no payRequest).");
    }
    check_callback(pr.callback.as_deref().unwrap_or_default(), cfg).await?;
    Ok(LnInfo {
        address: format!("{user}@{domain}"),
        min_sats: pr.min_sendable.map(|m| (m + 999) / 1000),
        max_sats: pr.max_sendable.map(|m| m / 1000),
    })
}

/// The gateway asks this URL for every invoice, so it must be as public as the
/// address itself. A wallet can still tell the gateway another one later.
async fn check_callback(callback: &str, cfg: &Config) -> Result<(), Invalid> {
    let Some(url) = Url::parse(callback).ok().filter(|u| u.scheme() == "https") else {
        return invalid("The wallet's reply has no https:// address to get invoices from.");
    };
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or(443);
    resolve_public(host.trim_matches(['[', ']']), port, cfg).await?;
    Ok(())
}

/// Fail if `price_sats` is outside what the wallet accepts.
pub fn check_price_fits(info: &LnInfo, price_sats: i64) -> Result<(), Invalid> {
    if let Some(min) = info.min_sats {
        if price_sats < min {
            return invalid(format!(
                "This wallet only accepts payments of at least {min} sats. Raise the price or use another wallet."
            ));
        }
    }
    if let Some(max) = info.max_sats {
        if price_sats > max {
            return invalid(format!(
                "This wallet accepts at most {max} sats per payment. Lower the price."
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        std::env::set_var("GATEWAY_BASE_URL", "https://gw.example.org");
        Config::from_env().unwrap()
    }

    #[test]
    fn normalises_upstream() {
        let u = parse_upstream("https://API.Example.com/v1", &cfg()).unwrap();
        assert_eq!(u.host, "api.example.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path, "/v1/");
        assert_eq!(u.url(), "https://api.example.com/v1/");
        let u = parse_upstream("http://example.com:8080", &cfg()).unwrap();
        assert_eq!(u.authority(), "example.com:8080");
        assert_eq!(u.path, "/");
        // Spaces are percent-encoded by the URL parser, which is safe in nginx.
        assert_eq!(
            parse_upstream("https://example.com/a b", &cfg())
                .unwrap()
                .path,
            "/a%20b/"
        );
    }

    #[test]
    fn rejects_dangerous_upstreams() {
        let c = cfg();
        for bad in [
            "ftp://example.com/",
            "https://user:pw@example.com/",
            "https://127.0.0.1/",
            "http://10.0.0.5/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://[fd00::1]/",
            "https://localhost/",
            "https://example.com/a;b",
            "https://example.com/$host",
            "https://example.com/?x=1",
            "https://gw.example.org/",
            "https://sub.gw.example.org/",
        ] {
            assert!(parse_upstream(bad, &c).is_err(), "should reject {bad}");
        }
    }

    #[tokio::test]
    async fn blocked_and_private_addresses_are_refused_in_every_form() {
        let mut c = cfg();
        c.blocked_ips = vec!["8.8.8.8".parse().unwrap()];
        assert!(resolve_public("1.1.1.1", 443, &c).await.is_ok());
        for ip in ["8.8.8.8", "::ffff:8.8.8.8", "127.0.0.1", "169.254.169.254"] {
            assert!(resolve_public(ip, 443, &c).await.is_err(), "{ip}");
        }
        assert!(parse_upstream("http://[::ffff:8.8.8.8]:8080/", &c).is_err());
        // A Lightning address can name an IP address too.
        assert!(lookup_lightning_address("alice@127.0.0.1", &c)
            .await
            .is_err_and(|e| e.0.contains("private or blocked")));
    }

    #[tokio::test]
    async fn wallets_must_give_out_invoices_on_a_public_https_address() {
        let mut c = cfg();
        c.blocked_ips = vec!["8.8.8.8".parse().unwrap()];
        // Addresses instead of names, so the test needs no DNS.
        for (callback, allowed) in [
            ("https://1.1.1.1/lnurlp/alice", true),
            ("https://1.1.1.1:8443/lnurlp/alice?id=1", true),
            ("https://[2606:4700:4700::1111]/lnurlp/alice", true),
            ("http://1.1.1.1/lnurlp/alice", false),
            ("https://10.0.0.5/lnurlp/alice", false),
            ("https://[::1]/lnurlp/alice", false),
            ("https://8.8.8.8/lnurlp/alice", false),
            ("https://169.254.169.254/latest/meta-data/", false),
            ("", false),
        ] {
            let got = check_callback(callback, &c).await;
            assert_eq!(got.is_ok(), allowed, "{callback}");
        }
    }

    #[test]
    fn public_ip_rules() {
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public_ip(&ip.parse().unwrap()), "{ip} is public");
        }
        for ip in [
            "0.0.0.0",
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "168.63.129.16",
            "100.64.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fe80::1",
            "fc00::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "2002::1",
        ] {
            assert!(!is_public_ip(&ip.parse().unwrap()), "{ip} is not public");
        }
    }

    #[test]
    fn lightning_address_syntax() {
        assert_eq!(
            parse_lightning_address(" Alice@GetAlby.com ").unwrap(),
            ("alice".into(), "getalby.com".into())
        );
        for bad in [
            "alice",
            "@getalby.com",
            "alice@",
            "al ice@getalby.com",
            "a\"b@x.com",
            "alice@localhost",
        ] {
            assert!(parse_lightning_address(bad).is_err(), "should reject {bad}");
        }
    }
}
