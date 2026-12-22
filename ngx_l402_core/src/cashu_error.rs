/// Why a Cashu token was not accepted. The variant decides the status and, for
/// a token refused as the payer's, BUD-07's `X-Reason`.
#[derive(Debug)]
pub enum CashuError {
    /// Can't be decoded or read.
    Malformed(String),
    /// Reads, but isn't shown to be the mint's: a keyset the mint doesn't have,
    /// or a NUT-12 DLEQ proof missing or wrong.
    Invalid(String),
    /// Taken here already, or no longer unspent at the mint.
    Spent(String),
    /// From a mint outside the list.
    MintNotAccepted(String),
    /// In no unit, or one other than sat and msat.
    UnitNotAccepted(String),
    /// Worth less than the price once the mint takes its input fee.
    AmountTooLow(String),
    /// Not locked to our key for good, in P2PK mode.
    LockNotAccepted(String),
    /// Ours. Never 4xx: the swap may already have consumed the token, and
    /// calling it invalid invites the payer to discard money that was spent.
    Internal(String),
}

impl CashuError {
    /// 401 for a token bad on its face or spent, as on the L402 path; 400 for
    /// the cases NUT-24 answers 400.
    pub fn http_status(&self) -> isize {
        match self {
            Self::Malformed(_) | Self::Invalid(_) | Self::Spent(_) => 401,
            Self::MintNotAccepted(_)
            | Self::UnitNotAccepted(_)
            | Self::AmountTooLow(_)
            | Self::LockNotAccepted(_) => 400,
            Self::Internal(_) => 500,
        }
    }

    /// The `X-Reason` BUD-07 asks for with a refused payment proof. Ours is no
    /// refusal, so it has none.
    pub fn reason(&self) -> Option<&'static str> {
        Some(match self {
            Self::Malformed(_) => "malformed token",
            Self::Invalid(_) => "invalid token",
            Self::Spent(_) => "token already spent",
            Self::MintNotAccepted(_) => "mint not accepted",
            Self::UnitNotAccepted(_) => "unit not accepted",
            Self::AmountTooLow(_) => "amount too low",
            Self::LockNotAccepted(_) => "lock not accepted",
            Self::Internal(_) => return None,
        })
    }
}

impl std::fmt::Display for CashuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(m)
            | Self::Invalid(m)
            | Self::Spent(m)
            | Self::MintNotAccepted(m)
            | Self::UnitNotAccepted(m)
            | Self::AmountTooLow(m)
            | Self::LockNotAccepted(m)
            | Self::Internal(m) => f.write_str(m),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The statuses are what `Authorization: Cashu` clients already get; the
    /// reasons go out as a header value, so they stay printable ASCII.
    #[test]
    fn each_refusal_has_its_status_and_reason() {
        let msg = || "identical text".to_string();
        for (e, status, reason) in [
            (CashuError::Malformed(msg()), 401, "malformed token"),
            (CashuError::Invalid(msg()), 401, "invalid token"),
            (CashuError::Spent(msg()), 401, "token already spent"),
            (CashuError::MintNotAccepted(msg()), 400, "mint not accepted"),
            (CashuError::UnitNotAccepted(msg()), 400, "unit not accepted"),
            (CashuError::AmountTooLow(msg()), 400, "amount too low"),
            (CashuError::LockNotAccepted(msg()), 400, "lock not accepted"),
        ] {
            assert_eq!(
                (e.http_status(), e.reason()),
                (status, Some(reason)),
                "{e:?}"
            );
            assert!(reason.bytes().all(|b| b == b' ' || b.is_ascii_graphic()));
        }
    }

    /// The distinction that matters: our failures must not tell a payer their
    /// token was bad, because the swap may already have consumed it.
    #[test]
    fn internal_is_500_without_a_reason() {
        let e = CashuError::Internal("mint receive failed: disk full".into());
        assert_eq!(e.http_status(), 500);
        assert_eq!(e.reason(), None);
    }

    #[test]
    fn display_yields_the_message_without_the_variant() {
        let e = CashuError::AmountTooLow("Insufficient amount: 1000 < 1500".into());
        assert_eq!(e.to_string(), "Insufficient amount: 1000 < 1500");
    }
}
