//! Parsing of the L402 `WWW-Authenticate` header value, of the scheme a
//! request's `Authorization` header carries, and of a macaroon's identifier.

/// Whether an `Authorization` value carries an L402 credential. A request
/// authenticating for something else, such as a Blossom client's BUD-02
/// `Nostr <event>` upload auth, carries no L402 credential rather than a broken
/// one, and so belongs on the challenge path, not the rejection path. The
/// scheme is case-insensitive (RFC 9110).
pub fn is_l402_scheme(auth: &str) -> bool {
    auth.trim_start()
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("L402 "))
}

/// Whether an `Authorization` value carries a payment this module checks: an
/// L402 credential or a Cashu token. Any other scheme authenticates the client
/// to the upstream, so its payment rides in a header of its own beside it.
pub fn is_payment_scheme(auth: &str) -> bool {
    is_l402_scheme(auth) || auth.starts_with("Cashu ")
}

/// Extract the raw macaroon (base64) and invoice (bolt11) strings from a
/// `WWW-Authenticate` header value of the form:
///   `L402 macaroon="<b64>", invoice="<bolt11>"`
pub fn parse_l402_header_value(header: &str) -> Option<(String, String)> {
    let mac = header
        .split("macaroon=\"")
        .nth(1)?
        .split('"')
        .next()?
        .to_string();
    let inv = header
        .split("invoice=\"")
        .nth(1)?
        .split('"')
        .next()?
        .to_string();
    Some((mac, inv))
}

/// The payment hash in the identifier of an L402 macaroon.
///
/// The [L402 spec] puts a version and a random token id around it. Macaroons
/// minted by l402_middleware before 2.4.0 have only the hash there, and those
/// stay valid.
///
/// [L402 spec]: https://github.com/lightninglabs/L402/blob/master/macaroon-spec.md
pub fn payment_hash_from_identifier(identifier: &[u8]) -> Option<&[u8]> {
    match identifier {
        [0, 0, rest @ ..] if rest.len() == 64 => rest.get(..32),
        hash if hash.len() == 32 => Some(hash),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_well_formed_header() {
        let (mac, inv) =
            parse_l402_header_value(r#"L402 macaroon="AbCd123==", invoice="lnbc100n1pabc""#)
                .expect("well-formed header");
        assert_eq!(mac, "AbCd123==");
        assert_eq!(inv, "lnbc100n1pabc");
    }

    #[test]
    fn missing_macaroon_returns_none() {
        assert!(parse_l402_header_value(r#"L402 invoice="lnbc100n1pabc""#).is_none());
    }

    #[test]
    fn missing_invoice_returns_none() {
        assert!(parse_l402_header_value(r#"L402 macaroon="abc""#).is_none());
    }

    #[test]
    fn empty_header_returns_none() {
        assert!(parse_l402_header_value("").is_none());
    }

    #[test]
    fn an_l402_credential_is_recognized_whatever_its_case() {
        for auth in ["L402 abc", "l402 abc", "L402 mac:preimage", " L402 abc"] {
            assert!(is_l402_scheme(auth), "{auth}");
        }
    }

    /// A client authenticating for something else is not presenting a failed
    /// L402 credential, so it must reach the challenge rather than a 401.
    #[test]
    fn another_scheme_is_not_an_l402_credential() {
        for auth in [
            "Nostr eyJpZCI6IjEyMyJ9",
            "Bearer abc",
            "Basic dXNlcjpwYXNz",
            "Cashu cashuBo2Ft",
            "L402",
            "",
            "é402 abc",
        ] {
            assert!(!is_l402_scheme(auth), "{auth}");
        }
    }

    #[test]
    fn l402_and_cashu_are_payment_schemes() {
        for auth in ["L402 mac:preimage", "l402 mac", "Cashu cashuBo2Ft"] {
            assert!(is_payment_scheme(auth), "{auth}");
        }
    }

    /// A BUD-02 upload auth is the upstream's; the payment beside it must
    /// still be read.
    #[test]
    fn another_scheme_is_not_a_payment() {
        for auth in [
            "Nostr eyJpZCI6IjEyMyJ9",
            "Bearer abc",
            "Basic dXNlcjpwYXNz",
            "Cashu",
            "",
        ] {
            assert!(!is_payment_scheme(auth), "{auth}");
        }
    }

    /// The first quoted value after each key is taken; extra fields don't break it.
    #[test]
    fn ignores_trailing_fields() {
        let (mac, inv) =
            parse_l402_header_value(r#"L402 macaroon="m1", invoice="i1", extra="x""#).unwrap();
        assert_eq!(mac, "m1");
        assert_eq!(inv, "i1");
    }

    #[test]
    fn the_payment_hash_is_found_in_old_and_new_identifiers() {
        // The zeros in front are the hash's own here, not the spec's version.
        let mut hash = [7; 32];
        hash[..2].fill(0);
        let token_id = [9; 32];
        let spec = [&[0, 0], &hash[..], &token_id].concat();
        assert_eq!(payment_hash_from_identifier(&spec), Some(&hash[..]));
        assert_eq!(payment_hash_from_identifier(&hash), Some(&hash[..]));
    }

    #[test]
    fn another_identifier_has_no_payment_hash() {
        let later_version = [&[0, 1], &[7; 64][..]].concat();
        for identifier in [&later_version[..], &later_version[1..], &[0; 34], &[]] {
            assert_eq!(payment_hash_from_identifier(identifier), None);
        }
    }
}
