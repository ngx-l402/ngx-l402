#![no_main]

//! `redact_redis_url` prepares connection strings for the log, so whatever it
//! is given must come back without a credential: hidden whole, or with `***`
//! in place of the userinfo and the query and the rest of the URL unchanged.

use libfuzzer_sys::fuzz_target;
use url::{Position, Url};

fuzz_target!(|url: &str| {
    let out = ngx_l402_core::redact_redis_url(url);
    if out == "***" {
        return;
    }
    let before = Url::parse(url).expect("only a URL that parses may be shown");
    let after = Url::parse(&out).expect("a redacted URL must still parse");
    assert!(
        matches!(after.username(), "" | "***") && after.password().is_none(),
        "`{out}` still carries userinfo from `{url}`"
    );
    assert!(
        matches!(after.query(), None | Some("***")),
        "`{out}` still carries the query of `{url}`"
    );
    assert!(
        !after[Position::AfterPort..].contains('@'),
        "`{out}` may hold a piece of a password that `{url}` cut short"
    );
    // The operator reads scheme, host and port to see which server it is.
    assert_eq!(
        (after.scheme(), after.host_str(), after.port()),
        (before.scheme(), before.host_str(), before.port()),
        "`{out}` points at another server than `{url}`"
    );
});
