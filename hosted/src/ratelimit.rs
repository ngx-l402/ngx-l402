//! Small in-memory sliding-window limiter, keyed by client IP and bucket.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
