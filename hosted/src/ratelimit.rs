//! Small in-memory sliding-window limiter, keyed by client network and bucket.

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
    hits: Mutex<HashMap<(IpAddr, &'static str), VecDeque<Instant>>>,
}

impl Limiter {
    pub fn new() -> Self {
        Limiter {
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Record a hit and return false if `ip` already used `max` hits in `window`.
    pub fn check(&self, ip: IpAddr, bucket: &'static str, max: usize, window: Duration) -> bool {
        let now = Instant::now();
        let mut map = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let q = map.entry((ip, bucket)).or_default();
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

    #[test]
    fn ipv6_clients_count_per_64() {
        let key = |s: &str| client_key(s.parse().unwrap());
        assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff::9"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_ne!(key("1.1.1.1"), key("1.1.1.2"));
        assert_eq!(key("::ffff:1.1.1.1"), key("1.1.1.1"));
        assert_ne!(key("::1"), EVERYONE);
    }

    #[test]
    fn limits_per_ip_and_bucket() {
        let l = Limiter::new();
        let a: IpAddr = "1.1.1.1".parse().unwrap();
        let b: IpAddr = "2.2.2.2".parse().unwrap();
        let w = Duration::from_secs(60);
        assert!(l.check(a, "x", 2, w));
        assert!(l.check(a, "x", 2, w));
        assert!(!l.check(a, "x", 2, w));
        assert!(l.check(b, "x", 2, w));
        assert!(l.check(a, "y", 2, w));
    }
}
