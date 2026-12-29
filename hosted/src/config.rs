//! Runtime configuration, read once from environment variables.

use std::env;
use std::net::IpAddr;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    /// Address the API listens on. Put nginx in front of it for TLS.
    pub bind_addr: String,
    /// SQLite database file.
    pub database_path: PathBuf,
    /// Directory nginx includes inside the gateway `server {}` block.
    /// One `<slug>.conf` file per monetised API lives here.
    pub nginx_include_dir: PathBuf,
    /// Command that validates nginx config. Run through `sh -c`.
    pub nginx_test_cmd: String,
    /// Command that reloads nginx. Run through `sh -c`.
    pub nginx_reload_cmd: String,
    /// Skip running the test/reload commands (local development only).
    pub nginx_dry_run: bool,
    /// Public base URL of the gateway, e.g. `https://gw.ngx-l402.org`.
    pub gateway_base_url: String,
    /// Page that manages an API, e.g. `https://ngx-l402.org/monetize/`.
    pub manage_base_url: String,
    /// Browser origins allowed to call this API (comma separated).
    pub allowed_origins: Vec<String>,
    /// Bearer token for `/api/admin/*`. Admin routes are off when unset.
    pub admin_token: Option<String>,
    pub min_price_sats: i64,
    pub max_price_sats: i64,
    /// Most APIs that can be live at once. As many again can be waiting for
    /// their server check.
    pub max_apis: i64,
    /// New APIs one client IP may create per hour.
    pub signups_per_ip_per_hour: usize,
    /// Write requests (edit, pause, delete) one client IP may make per hour, and
    /// one API's owner from anywhere.
    pub writes_per_ip_per_hour: usize,
    /// Live form checks (API URL, Lightning address) one client IP may make per
    /// hour, and checks of one API's server.
    pub checks_per_ip_per_hour: usize,
    /// The same two limits for all clients together.
    pub signups_per_hour: usize,
    pub checks_per_hour: usize,
    /// An API that never passes its server check is deleted after this long.
    pub unverified_ttl_days: i64,
    /// Read the client IP from `X-Real-IP` (set it in the nginx in front).
    pub trust_proxy: bool,
    /// `l402_invoice_rate_limit` written into every gateway location.
    pub invoice_rate_limit: String,
    /// `l402_macaroon_timeout` written into every gateway location (seconds).
    pub macaroon_timeout: i64,
    /// `client_max_body_size` for proxied requests.
    pub max_body_size: String,
    /// CA certificates nginx checks `https://` upstreams against. The path is
    /// read by nginx, so for nginx in Docker it is a path in the container.
    pub upstream_ca_file: String,
    /// Hostnames that may never be used as an upstream (the gateway itself, etc.).
    pub blocked_hosts: Vec<String>,
    /// IPs that may never be used as an upstream (this VPS's public IPs).
    pub blocked_ips: Vec<IpAddr>,
    /// How often upstream DNS is re-checked, in seconds.
    pub recheck_interval_secs: u64,
}

fn var(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_string())
}

fn list(name: &str, default: &str) -> Vec<String> {
    var(name, default)
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn num<T: std::str::FromStr>(name: &str, default: T) -> anyhow::Result<T> {
    match env::var(name) {
        Ok(v) => v
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("{name} must be a number, got {v:?}")),
        Err(_) => Ok(default),
    }
}

fn flag(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

/// `30r/m`: a number per second, minute or hour.
fn rate_ok(s: &str) -> bool {
    ["r/s", "r/m", "r/h"]
        .iter()
        .find_map(|unit| s.strip_suffix(unit))
        .is_some_and(|n| n.parse::<u32>().is_ok_and(|n| n > 0) && !n.starts_with('+'))
}

/// `10m`: an nginx size, in bytes or with a k, m or g suffix.
fn size_ok(s: &str) -> bool {
    let n = s.strip_suffix(['k', 'K', 'm', 'M', 'g', 'G']).unwrap_or(s);
    n.parse::<u32>().is_ok() && !n.starts_with('+')
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let gateway_base_url = var("GATEWAY_BASE_URL", "https://gw.ngx-l402.org")
            .trim_end_matches('/')
            .to_string();
        let gateway_host = url::Url::parse(&gateway_base_url)
            .map_err(|e| anyhow::anyhow!("GATEWAY_BASE_URL is not a URL: {e}"))?
            .host_str()
            .unwrap_or_default()
            .to_ascii_lowercase();

        let mut blocked_hosts = list("BLOCKED_UPSTREAM_HOSTS", "");
        blocked_hosts.push(gateway_host);
        let blocked_hosts = blocked_hosts
            .into_iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();

        let blocked_ips = list("BLOCKED_UPSTREAM_IPS", "")
            .into_iter()
            .map(|s| {
                s.parse::<IpAddr>()
                    .map_err(|_| anyhow::anyhow!("BLOCKED_UPSTREAM_IPS: {s:?} is not an IP"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let admin_token = env::var("ADMIN_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty());
        if let Some(t) = &admin_token {
            if t.len() < 24 {
                anyhow::bail!("ADMIN_TOKEN must be at least 24 characters");
            }
        }

        let cfg = Config {
            bind_addr: var("BIND_ADDR", "127.0.0.1:8787"),
            database_path: var("DATABASE_PATH", "./hosted.db").into(),
            nginx_include_dir: var("NGINX_INCLUDE_DIR", "/etc/nginx/l402-hosted").into(),
            nginx_test_cmd: var("NGINX_TEST_CMD", "nginx -t"),
            nginx_reload_cmd: var("NGINX_RELOAD_CMD", "nginx -s reload"),
            nginx_dry_run: flag("NGINX_DRY_RUN", false),
            gateway_base_url,
            manage_base_url: var("MANAGE_BASE_URL", "https://ngx-l402.org/monetize/"),
            allowed_origins: list("ALLOWED_ORIGINS", "https://ngx-l402.org"),
            admin_token,
            min_price_sats: num("MIN_PRICE_SATS", 1)?,
            max_price_sats: num("MAX_PRICE_SATS", 100_000)?,
            max_apis: num("MAX_APIS", 500)?,
            signups_per_ip_per_hour: num("SIGNUPS_PER_IP_PER_HOUR", 5)?,
            writes_per_ip_per_hour: num("WRITES_PER_IP_PER_HOUR", 60)?,
            checks_per_ip_per_hour: num("CHECKS_PER_IP_PER_HOUR", 120)?,
            signups_per_hour: num("SIGNUPS_PER_HOUR", 200)?,
            checks_per_hour: num("CHECKS_PER_HOUR", 5000)?,
            unverified_ttl_days: num("UNVERIFIED_TTL_DAYS", 7)?,
            trust_proxy: flag("TRUST_PROXY", true),
            invoice_rate_limit: var("INVOICE_RATE_LIMIT", "30r/m"),
            macaroon_timeout: num("MACAROON_TIMEOUT", 3600)?,
            max_body_size: var("MAX_BODY_SIZE", "10m"),
            upstream_ca_file: var("UPSTREAM_CA_FILE", "/etc/ssl/certs/ca-certificates.crt"),
            blocked_hosts,
            blocked_ips,
            recheck_interval_secs: num("RECHECK_INTERVAL_SECS", 900)?,
        };

        if cfg.min_price_sats < 1 || cfg.max_price_sats < cfg.min_price_sats {
            anyhow::bail!("MIN_PRICE_SATS must be >= 1 and <= MAX_PRICE_SATS");
        }
        if !(1..=36_500).contains(&cfg.unverified_ttl_days) {
            anyhow::bail!("UNVERIFIED_TTL_DAYS must be between 1 and 36500");
        }
        // These go straight into nginx config, so keep them to a safe shape.
        let ca_ok = cfg.upstream_ca_file.starts_with('/')
            && cfg
                .upstream_ca_file
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'));
        if !ca_ok {
            anyhow::bail!("UPSTREAM_CA_FILE must be an absolute path (letters, digits, / . _ -)");
        }
        if !rate_ok(&cfg.invoice_rate_limit) {
            anyhow::bail!("INVOICE_RATE_LIMIT must look like 30r/m (r/s, r/m or r/h)");
        }
        if !size_ok(&cfg.max_body_size) {
            anyhow::bail!("MAX_BODY_SIZE must look like 10m (a number, then k, m or g)");
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nginx_value_shapes() {
        for good in ["30r/m", "1r/s", "500r/h"] {
            assert!(rate_ok(good), "{good}");
        }
        for bad in ["", "r/m", "30", "30r/d", "0r/m", "+3r/m", "3r/m;", " 3r/m"] {
            assert!(!rate_ok(bad), "{bad:?}");
        }
        for good in ["10m", "512k", "1G", "1048576"] {
            assert!(size_ok(good), "{good}");
        }
        for bad in ["", "m", "10mb", "10 m", "-1", "+1m"] {
            assert!(!size_ok(bad), "{bad:?}");
        }
    }
}
