//! Prices that grow with the bytes a request moves, and the `AmountMsat`
//! caveat that keeps a token bought for a cheap request from opening a dear
//! one.

/// The caveat key recording what a token was bought for.
pub const AMOUNT_CAVEAT: &str = "AmountMsat";

const MIB: u128 = 1 << 20;

/// `bytes` at `per_mib_msat` per MiB, rounded up and at least `floor_msat`.
pub fn size_price_msat(bytes: u64, per_mib_msat: i64, floor_msat: i64) -> i64 {
    let per_mib = u128::try_from(per_mib_msat).unwrap_or(0);
    // u64 × i64 fits in u128, so only the result can overflow.
    let price = (u128::from(bytes) * per_mib).div_ceil(MIB);
    i64::try_from(price).unwrap_or(i64::MAX).max(floor_msat)
}

/// The caveat minted on a token bought at `msat`.
pub fn amount_caveat(msat: i64) -> String {
    format!("{AMOUNT_CAVEAT} = {msat}")
}

/// Whether a token whose first-party caveats are `predicates` was bought for
/// at least `price_msat`.
///
/// A holder can add caveats but never remove one, so the smallest
/// `AmountMsat` is what was paid, and one that doesn't parse pays nothing. A
/// token with none was minted before amounts were bound, at the location's
/// flat price, `unbound_msat`.
pub fn token_covers<I>(predicates: I, price_msat: i64, unbound_msat: i64) -> bool
where
    I: IntoIterator,
    I::Item: AsRef<[u8]>,
{
    let prefix = format!("{AMOUNT_CAVEAT} = ");
    let paid = predicates
        .into_iter()
        .filter_map(|p| {
            p.as_ref().strip_prefix(prefix.as_bytes()).map(|v| {
                std::str::from_utf8(v)
                    .ok()
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0)
            })
        })
        .min();
    paid.unwrap_or(unbound_msat) >= price_msat
}

/// Checks an `l402_size_from` value and drops a trailing `/`, since the
/// request path, which starts with one, is appended to it.
pub fn parse_size_from(value: &str) -> Result<String, String> {
    let rest = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"));
    match rest {
        Some(rest)
            if !rest.is_empty()
                && !rest.starts_with('/')
                && !rest.contains(['?', '#'])
                && !rest.contains(char::is_whitespace) =>
        {
            Ok(value.trim_end_matches('/').to_string())
        }
        _ => Err(format!(
            "\"{value}\" must be an http:// or https:// URL with a host and no query"
        )),
    }
}

/// The URL asked for the size of `path`, or `None` if `path` holds a byte that
/// a URL path can't hold unencoded.
///
/// `proxy_pass http://upstream$uri` sends the decoded path as it is, so the
/// upstream would take such a byte for something else: `/big?x` is served as
/// `/big`, while the size of a file named `big?x` is what would be priced.
/// Brackets pass, though a strict URL encodes them too: no upstream takes them
/// for something else, and downloads get names like `report[1].pdf`. Letters
/// outside ASCII don't: Python reads `é` as `Ã©`, and Node answers `400`.
///
/// A rewrite can also leave a path that names another host, such as
/// `@other.example/x`, or one with `..`, which the HTTP client resolves and
/// `proxy_pass` doesn't. Both are `None` too.
pub fn size_url(base: &str, path: &[u8]) -> Option<String> {
    let path = std::str::from_utf8(path).ok()?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/[]".contains(&b);
    let as_sent = path.starts_with('/') && !path.split('/').any(|s| matches!(s, "." | ".."));
    (as_sent && path.bytes().all(plain)).then(|| format!("{base}{path}"))
}

/// The size in a `HEAD` answer. A missing resource is 0 bytes, so it costs the
/// floor; anything but a success with a `Content-Length` can't be priced.
pub fn size_from_head(status: u16, content_length: Option<&str>) -> Result<u64, String> {
    match status {
        404 => Ok(0),
        200..=299 => content_length
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| format!("{status} without a usable Content-Length")),
        _ => Err(format!("answered {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_price_rounds_up_per_mib() {
        assert_eq!(size_price_msat(3 << 20, 10_000, 1), 30_000);
        // 1 KiB at 10 sat/MiB is 9.77 msat.
        assert_eq!(size_price_msat(1024, 10_000, 1), 10);
        assert_eq!(size_price_msat(1, 1, 0), 1);
        assert_eq!(size_price_msat(0, 10_000, 0), 0);
    }

    #[test]
    fn size_price_never_drops_below_the_floor() {
        assert_eq!(size_price_msat(1024, 10_000, 1_000), 1_000);
        assert_eq!(size_price_msat(0, 10_000, 1_000), 1_000);
    }

    #[test]
    fn size_price_saturates() {
        assert_eq!(size_price_msat(u64::MAX, i64::MAX, 1), i64::MAX);
        assert_eq!(size_price_msat(1 << 40, -5, 7), 7);
    }

    #[test]
    fn amount_caveat_matches_what_token_covers_reads() {
        assert_eq!(amount_caveat(30_000), "AmountMsat = 30000");
        assert!(token_covers([amount_caveat(30_000)], 30_000, 0));
    }

    #[test]
    fn token_covers_what_it_paid_and_less() {
        let caveats = ["Realm = r", "AmountMsat = 30000", "RequestMethod = GET"];
        assert!(token_covers(caveats, 1_000, 0));
        assert!(token_covers(caveats, 30_000, 0));
        assert!(!token_covers(caveats, 30_001, 0));
    }

    #[test]
    fn token_covers_takes_the_smallest_amount() {
        // An added caveat can only narrow a token, never widen it.
        let caveats = ["AmountMsat = 1000", "AmountMsat = 900000"];
        assert!(!token_covers(caveats, 2_000, 0));
        assert!(token_covers(caveats, 1_000, 0));
    }

    #[test]
    fn token_without_an_amount_paid_the_flat_price() {
        let caveats = ["Realm = r", "RequestMethod = GET"];
        assert!(token_covers(caveats, 10_000, 10_000));
        assert!(!token_covers(caveats, 10_001, 10_000));
    }

    #[test]
    fn token_with_an_unreadable_amount_paid_nothing() {
        for bad in ["AmountMsat = lots", "AmountMsat = ", "AmountMsat = -5"] {
            assert!(!token_covers([bad], 1, 1_000_000), "{bad}");
        }
        assert!(!token_covers([&b"AmountMsat = \xff"[..]], 1, 1_000_000));
        // Other spellings aren't the minted caveat, and the verifier lets
        // them through as unknown, so they change nothing.
        assert!(token_covers(["AmountMsat=1", "amountmsat = 1"], 500, 500));
    }

    #[test]
    fn size_from_accepts_http_urls() {
        assert_eq!(
            parse_size_from("http://blossom:3000").as_deref(),
            Ok("http://blossom:3000")
        );
        assert_eq!(
            parse_size_from("https://store.example/blobs/").as_deref(),
            Ok("https://store.example/blobs")
        );
    }

    #[test]
    fn size_from_refuses_other_values() {
        for bad in [
            "",
            "blossom:3000",
            "ftp://blossom",
            "http://",
            "http:///path",
            "http://blossom:3000/?x=1",
            "http://blossom#frag",
            "http://blos som",
        ] {
            assert!(parse_size_from(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn size_url_is_the_base_and_the_path() {
        for path in [
            "/",
            "/blobs/v1.2_big-file~.bin",
            "/a;b=c/d,(e)+@f:$g&h!*'i",
            "/report[1].pdf",
            "/.hidden/a..b",
        ] {
            assert_eq!(
                size_url("http://store:3000", path.as_bytes()),
                Some(format!("http://store:3000{path}"))
            );
        }
    }

    /// Sent unencoded, each of these reaches another path than the one priced,
    /// or another request altogether.
    #[test]
    fn size_url_refuses_what_a_url_path_cannot_hold() {
        for bad in [
            "/big?x",
            "/big#x",
            "/%62ig",
            "/big HTTP/1.0",
            "/big\r\nX: y",
            "/\\big",
            "/big\0",
            "/bíg",
            // Would be asked of another host, or for another path.
            "@other.example/big",
            ".other.example/big",
            "",
            "/blobs/../big",
            "/blobs/./big",
            "/blobs/..",
        ] {
            assert_eq!(size_url("http://b", bad.as_bytes()), None, "{bad:?}");
        }
        assert_eq!(size_url("http://b", &[b'/', 0xff]), None);
    }

    #[test]
    fn size_from_head_reads_content_length() {
        assert_eq!(size_from_head(200, Some("3145728")), Ok(3_145_728));
        assert_eq!(size_from_head(200, Some("0")), Ok(0));
        assert_eq!(size_from_head(404, None), Ok(0));
    }

    #[test]
    fn size_from_head_refuses_what_it_cannot_price() {
        assert!(size_from_head(200, None).is_err());
        assert!(size_from_head(200, Some("")).is_err());
        assert!(size_from_head(200, Some("+5")).is_err());
        assert!(size_from_head(200, Some("1, 2")).is_err());
        assert!(size_from_head(200, Some("99999999999999999999999")).is_err());
        for status in [301, 302, 401, 403, 500, 503] {
            assert!(size_from_head(status, Some("1")).is_err(), "{status}");
        }
    }
}
