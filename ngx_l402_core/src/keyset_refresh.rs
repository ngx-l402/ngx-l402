//! Resolving a token's proofs against the keysets we hold, and a per-mint
//! throttle for refetching a mint's keysets when a token names one we don't.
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

use cdk::nuts::{KeySet, KeySetInfo, Proofs, Token};

/// Minimum gap between two keyset refetches for the same mint.
pub const DEFAULT_KEYSET_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// The token's proofs, if each one is from a keyset in `keysets`.
///
/// `Token::proofs` looks only v01 keyset ids up in the list. It builds a v00
/// id from the token alone, so a proof from a v00 keyset we don't hold would
/// otherwise get through.
pub fn known_keyset_proofs(token: &Token, keysets: &[KeySet]) -> Result<Proofs, String> {
    let infos: Vec<KeySetInfo> = keysets
        .iter()
        .map(|k| KeySetInfo {
            id: k.id,
            unit: k.unit.clone(),
            active: k.active.unwrap_or(false),
            input_fee_ppk: k.input_fee_ppk,
            final_expiry: k.final_expiry,
        })
        .collect();
    let proofs = token.proofs(&infos).map_err(|e| e.to_string())?;
    match proofs
        .iter()
        .find(|p| !keysets.iter().any(|k| k.id == p.keyset_id))
    {
        Some(p) => Err(format!("Unknown keyset {}", p.keyset_id)),
        None => Ok(proofs),
    }
}

/// Whether a token naming a keyset we don't hold may trigger a refetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeysetRefresh {
    /// Refetch now, and call [`KeysetRefreshLimiter::mark_answered`] if the
    /// mint answers.
    Allowed,
    /// The keysets were refetched less than `min_interval` ago. Unless the
    /// mint answered that refetch, the keysets we hold may be stale and the
    /// token may still be good.
    Throttled { mint_answered: bool },
}

#[derive(Debug)]
struct Refetch {
    at: Instant,
    mint_answered: bool,
}

/// Remembers when each mint's keysets were last refetched, and whether the
/// mint answered.
#[derive(Debug)]
pub struct KeysetRefreshLimiter {
    last: HashMap<String, Refetch>,
    min_interval: Duration,
}

impl KeysetRefreshLimiter {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            last: HashMap::new(),
            min_interval,
        }
    }

    /// Allows a refetch for `key` (a mint, or mint and unit), and records it,
    /// unless one was allowed within `min_interval` of `now`.
    pub fn try_acquire(&mut self, key: &str, now: Instant) -> KeysetRefresh {
        match self.last.get(key) {
            Some(r) if now.saturating_duration_since(r.at) < self.min_interval => {
                KeysetRefresh::Throttled {
                    mint_answered: r.mint_answered,
                }
            }
            _ => {
                self.last.insert(
                    key.to_string(),
                    Refetch {
                        at: now,
                        mint_answered: false,
                    },
                );
                KeysetRefresh::Allowed
            }
        }
    }

    /// Records that the mint answered the refetch last allowed for `key`.
    pub fn mark_answered(&mut self, key: &str) {
        if let Some(r) = self.last.get_mut(key) {
            r.mint_answered = true;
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
    use std::collections::BTreeMap;
    use std::str::FromStr;

    use cdk::mint_url::MintUrl;
    use cdk::nuts::{CurrencyUnit, Id, Keys, Proof, SecretKey};
    use cdk::secret::Secret;
    use cdk::Amount;

    use super::KeysetRefresh::{Allowed, Throttled};
    use super::*;

    const MINT: &str = "https://mint.example";
    const UNANSWERED: KeysetRefresh = Throttled {
        mint_answered: false,
    };

    #[test]
    fn first_refresh_is_allowed() {
        let mut l = KeysetRefreshLimiter::default();
        assert_eq!(l.try_acquire(MINT, Instant::now()), Allowed);
    }

    #[test]
    fn second_refresh_within_interval_is_refused() {
        let mut l = KeysetRefreshLimiter::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert_eq!(l.try_acquire(MINT, t0), Allowed);
        assert_eq!(
            l.try_acquire(MINT, t0 + Duration::from_secs(59)),
            UNANSWERED
        );
    }

    #[test]
    fn refresh_allowed_again_after_interval() {
        let mut l = KeysetRefreshLimiter::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert_eq!(l.try_acquire(MINT, t0), Allowed);
        assert_eq!(l.try_acquire(MINT, t0 + Duration::from_secs(60)), Allowed);
    }

    #[test]
    fn refused_attempt_does_not_extend_the_window() {
        let mut l = KeysetRefreshLimiter::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert_eq!(l.try_acquire(MINT, t0), Allowed);
        assert_eq!(
            l.try_acquire(MINT, t0 + Duration::from_secs(30)),
            UNANSWERED
        );
        // Measured from t0, not from the refused attempt at t0+30.
        assert_eq!(l.try_acquire(MINT, t0 + Duration::from_secs(60)), Allowed);
    }

    #[test]
    fn mints_are_throttled_independently() {
        let mut l = KeysetRefreshLimiter::default();
        let t0 = Instant::now();
        assert_eq!(l.try_acquire(MINT, t0), Allowed);
        assert_eq!(l.try_acquire("https://other.mint", t0), Allowed);
        assert_eq!(l.try_acquire(MINT, t0), UNANSWERED);
    }

    #[test]
    fn throttled_says_whether_the_mint_answered() {
        let mut l = KeysetRefreshLimiter::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert_eq!(l.try_acquire(MINT, t0), Allowed);
        l.mark_answered(MINT);
        assert_eq!(
            l.try_acquire(MINT, t0 + Duration::from_secs(1)),
            Throttled {
                mint_answered: true
            }
        );
        // The next refetch starts unanswered again.
        assert_eq!(l.try_acquire(MINT, t0 + Duration::from_secs(60)), Allowed);
        assert_eq!(
            l.try_acquire(MINT, t0 + Duration::from_secs(61)),
            UNANSWERED
        );
    }

    const V00: &str = "00ad268c4d1f5826";
    const V01: &str = "01fc0ec0e59cd6fa01b7a88f8cd77fce81fd1e64bca67d752e984992b7a3c3a821";

    fn keyset(id: &str) -> KeySet {
        KeySet {
            id: Id::from_str(id).unwrap(),
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys: Keys::new(BTreeMap::new()),
            input_fee_ppk: 0,
            final_expiry: None,
        }
    }

    fn token(ids: &[&str]) -> Token {
        let proofs = ids
            .iter()
            .map(|id| {
                Proof::new(
                    Amount::from(1u64),
                    Id::from_str(id).unwrap(),
                    Secret::generate(),
                    SecretKey::generate().public_key(),
                )
            })
            .collect();
        Token::new(
            MintUrl::from_str(MINT).unwrap(),
            proofs,
            None,
            CurrencyUnit::Sat,
        )
    }

    #[test]
    fn proofs_from_held_keysets_resolve() {
        let proofs = known_keyset_proofs(&token(&[V00, V01]), &[keyset(V00), keyset(V01)]);
        assert_eq!(proofs.unwrap().len(), 2);
    }

    #[test]
    fn unknown_v00_keyset_is_refused() {
        // `Token::proofs` alone accepts this token; the membership check doesn't.
        assert_eq!(
            known_keyset_proofs(&token(&[V00]), &[keyset(V01)]).unwrap_err(),
            format!("Unknown keyset {V00}")
        );
    }

    #[test]
    fn unknown_v01_keyset_is_refused() {
        assert!(known_keyset_proofs(&token(&[V01]), &[keyset(V00)]).is_err());
    }
}
