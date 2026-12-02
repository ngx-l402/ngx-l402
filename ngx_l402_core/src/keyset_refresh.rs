//! Per-mint throttle for refetching a mint's keysets when a token names one
//! we don't know.
//!
//! After a restart the wallet reads a mint's keysets from its database and
//! trusts them for the cache TTL. If the mint has rotated keysets since they
//! were saved, a token from the new keyset can't be resolved (issue #211), so
//! the gateway refetches from the mint and tries once more.
//!
//! Anyone can send a token naming a made-up keyset, so the refetch is limited
//! to once per `min_interval` per mint. Without it a stream of bogus tokens
//! would become a stream of requests to the mint.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Minimum gap between two keyset refetches for the same mint.
pub const DEFAULT_KEYSET_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// Remembers when each mint's keysets were last refetched.
#[derive(Debug)]
pub struct KeysetRefreshLimiter {
    last: HashMap<String, Instant>,
    min_interval: Duration,
}

impl KeysetRefreshLimiter {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            last: HashMap::new(),
            min_interval,
        }
    }

    /// Returns `true` and records the attempt if `key` (a mint, or mint and
    /// unit) hasn't been refetched within `min_interval` of `now`. Returns
    /// `false` otherwise; the caller then treats the token as unresolvable.
    pub fn try_acquire(&mut self, key: &str, now: Instant) -> bool {
        match self.last.get(key) {
            Some(&prev) if now.saturating_duration_since(prev) < self.min_interval => false,
            _ => {
                self.last.insert(key.to_string(), now);
                true
            }
        }
    }
}

impl Default for KeysetRefreshLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_KEYSET_REFRESH_INTERVAL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINT: &str = "https://mint.example";

    #[test]
    fn first_refresh_is_allowed() {
        let mut l = KeysetRefreshLimiter::default();
        assert!(l.try_acquire(MINT, Instant::now()));
    }

    #[test]
    fn second_refresh_within_interval_is_refused() {
        let mut l = KeysetRefreshLimiter::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(l.try_acquire(MINT, t0));
        assert!(!l.try_acquire(MINT, t0 + Duration::from_secs(59)));
    }

    #[test]
    fn refresh_allowed_again_after_interval() {
        let mut l = KeysetRefreshLimiter::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(l.try_acquire(MINT, t0));
        assert!(l.try_acquire(MINT, t0 + Duration::from_secs(60)));
    }

    #[test]
    fn refused_attempt_does_not_extend_the_window() {
        let mut l = KeysetRefreshLimiter::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(l.try_acquire(MINT, t0));
        assert!(!l.try_acquire(MINT, t0 + Duration::from_secs(30)));
        // Measured from t0, not from the refused attempt at t0+30.
        assert!(l.try_acquire(MINT, t0 + Duration::from_secs(60)));
    }

    #[test]
    fn mints_are_throttled_independently() {
        let mut l = KeysetRefreshLimiter::default();
        let t0 = Instant::now();
        assert!(l.try_acquire(MINT, t0));
        assert!(l.try_acquire("https://other.mint", t0));
        assert!(!l.try_acquire(MINT, t0));
    }
}
