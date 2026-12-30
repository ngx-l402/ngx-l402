//! BUD-07 `X-Lightning`: a 402's invoice, paid by a client that proves it with
//! the bare preimage instead of an L402 credential. The macaroon minted with
//! the invoice waits in Redis, under the invoice's payment hash, for that
//! preimage to come back.

use sha2::{Digest, Sha256};

/// Redis key of the macaroon minted with the invoice of this payment hash.
pub fn macaroon_record_key(payment_hash: &[u8]) -> String {
    format!("l402:macaroon:{}", hex::encode(payment_hash))
}

/// Redis key a preimage redeems: its invoice's payment hash is its SHA-256.
pub fn macaroon_record_key_for(preimage: &[u8; 32]) -> String {
    macaroon_record_key(&Sha256::digest(preimage))
}

/// The preimage an `X-Lightning` proof carries: 64 hex digits, either case.
pub fn parse_preimage(proof: &str) -> Option<[u8; 32]> {
    let mut preimage = [0u8; 32];
    hex::decode_to_slice(proof.trim(), &mut preimage).ok()?;
    Some(preimage)
}

/// How long a record waits for its preimage, in seconds. A macaroon with a
/// lifetime is refused once it ends, so its record goes with it. One without
/// gets a day at most: anyone can have a record stored without paying, so it
/// can't stay for as long as a spent preimage may have to (`preimage_ttl`).
pub fn macaroon_record_ttl(macaroon_timeout: i64, preimage_ttl: u64) -> u64 {
    if macaroon_timeout > 0 {
        macaroon_timeout as u64
    } else {
        preimage_ttl.min(86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_preimage_in_either_case() {
        let lower = "ab".repeat(32);
        let mixed = format!("{}{}", "AB".repeat(16), "ab".repeat(16));
        for proof in [
            lower.clone(),
            lower.to_uppercase(),
            mixed,
            format!(" {lower}\t"),
        ] {
            assert_eq!(parse_preimage(&proof), Some([0xab; 32]), "{proof}");
        }
    }

    #[test]
    fn refuses_anything_but_32_bytes_of_hex() {
        for proof in [
            String::new(),
            "0".repeat(62),
            "0".repeat(63),
            "0".repeat(66),
            "g".repeat(64),
            format!("L402 mac:{}", "0".repeat(64)),
        ] {
            assert_eq!(parse_preimage(&proof), None, "{proof}");
        }
    }

    #[test]
    fn a_preimage_finds_the_record_of_its_payment_hash() {
        let preimage = [0u8; 32];
        // SHA-256 of 32 zero bytes.
        let payment_hash =
            hex::decode("66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925")
                .expect("valid hex");
        assert_eq!(
            macaroon_record_key_for(&preimage),
            macaroon_record_key(&payment_hash)
        );
        assert_eq!(
            macaroon_record_key(&payment_hash),
            "l402:macaroon:66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925"
        );
    }

    #[test]
    fn a_record_lives_as_long_as_its_macaroon() {
        assert_eq!(macaroon_record_ttl(600, 86_400), 600);
        assert_eq!(macaroon_record_ttl(172_800, 86_400), 172_800);
    }

    #[test]
    fn a_record_of_a_macaroon_without_expiry_gets_a_day_at_most() {
        assert_eq!(macaroon_record_ttl(0, 600), 600);
        assert_eq!(macaroon_record_ttl(0, 2_147_483_647), 86_400);
    }
}
