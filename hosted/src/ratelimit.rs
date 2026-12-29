//! Small in-memory sliding-window limiter, keyed by client network, or by API,
//! and bucket.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The address to count a client under. One IPv6 customer usually gets a whole
/// /64, so every address in it is the same client.
pub fn client_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

/// Counts every client together, for service-wide limits. Never a client's own
/// key: those end in 64 zero bits.
pub const EVERYONE: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);

pub struct Limiter {
    hits: Mutex<HashMap<(String, &'static str), VecDeque<Instant>>>,
}

impl Limiter {
    pub fn new() -> Self {
        Limiter {
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Record a hit and return false if `who` already used `max` hits in `window`.
    pub fn check(&self, who: String, bucket: &'static str, max: usize, window: Duration) -> bool {
        let now = Instant::now();
        let mut map = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let q = map.entry((who, bucket)).or_default();
        while q.front().is_some_and(|t| now.duration_since(*t) > window) {
            q.pop_front();
        }
        if q.len() >= max {
            return false;
        }
        q.push_back(now);
        true
    }

    /// Drop entries with no recent hits so the map doesn't grow forever.
    pub fn prune(&self, window: Duration) {
        let now = Instant::now();
        let mut map = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) <= window));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ApiRecord, Db, Kind, Status};
    use crate::*;

    #[test]
    fn ipv6_clients_count_per_64() {
        let key = |s: &str| client_key(s.parse().unwrap());
        assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff::9"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_ne!(key("1.1.1.1"), key("1.1.1.2"));
        assert_eq!(key("::ffff:1.1.1.1"), key("1.1.1.1"));
        assert_ne!(key("::1"), EVERYONE);
    }

    /// Every change reloads the nginx that all APIs share.
    #[tokio::test]
    async fn changes_to_one_api_are_limited_over_all_addresses() {
        std::env::set_var("GATEWAY_BASE_URL", "https://gw.example.org");
        let mut cfg = Config::from_env().unwrap();
        cfg.nginx_include_dir =
            std::env::temp_dir().join(format!("l402-limit-{}", std::process::id()));
        cfg.nginx_dry_run = true;
        cfg.writes_per_ip_per_hour = 2;
        let st = Arc::new(AppState {
            db: Db::open(std::path::Path::new(":memory:")).unwrap(),
            nginx: Applier::new(&cfg).unwrap(),
            limiter: Limiter::new(),
            writes: tokio::sync::Mutex::new(()),
            cfg,
        });
        let api = ApiRecord {
            slug: "abcd2345".into(),
            name: "Weather".into(),
            upstream_url: "http://1.1.1.1/".into(),
            pinned_ip: "1.1.1.1".into(),
            price_sats: 10,
            lightning_address: "alice@1.1.1.1".into(),
            origin_secret: "f00d".into(),
            manage_token_hash: hash_token("token"),
            status: Status::Active,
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
        let mut changed = 0;
        for n in 0..5 {
            let mut headers = HeaderMap::new();
            // Someone without the token can't use up the owner's changes.
            let token = if n == 0 {
                "Bearer wrong"
            } else {
                "Bearer token"
            };
            headers.insert("authorization", HeaderValue::from_static(token));
            let req = UpdateReq {
                name: Some(format!("Weather {n}")),
                upstream_url: None,
                price_sats: None,
                lightning_address: None,
                paused: None,
                tools: None,
                rediscover: false,
            };
            let result = update_api(
                State(st.clone()),
                ConnectInfo(SocketAddr::from(([1, 2, 3, n], 5))),
                Path(api.slug.clone()),
                headers,
                Json(req),
            );
            changed += u8::from(result.await.is_ok());
        }
        let _ = std::fs::remove_dir_all(&st.cfg.nginx_include_dir);
        assert_eq!(changed, 2);
    }

    #[test]
    fn limits_per_client_and_bucket() {
        let l = Limiter::new();
        let check = |who: &str, bucket| l.check(who.into(), bucket, 2, Duration::from_secs(60));
        assert!(check("1.1.1.1", "x"));
        assert!(check("1.1.1.1", "x"));
        assert!(!check("1.1.1.1", "x"));
        assert!(check("2.2.2.2", "x"));
        assert!(check("1.1.1.1", "y"));
    }
}
