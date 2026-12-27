#![no_main]

//! `redact_redis_url` prepares connection strings for the log, so whatever it
//! is given must come back without a credential: everything between `://` and
//! the last `@` collapses to `***`.

use libfuzzer_sys::fuzz_target;

/// The part of a URL the redaction replaces: after `://`, up to the last `@`.
fn userinfo(s: &str) -> Option<&str> {
    s.split_once("://")
        .and_then(|(_, rest)| rest.rsplit_once('@'))
        .map(|(user, _)| user)
}

fuzz_target!(|url: &str| {
    let out = ngx_l402_core::redact_redis_url(url);
    if userinfo(url).is_some() {
        assert_eq!(
            userinfo(&out),
            Some("***"),
            "`{out}` still carries userinfo from `{url}`"
        );
        // Only the userinfo goes: scheme and host are the operator's to read.
        assert_eq!(
            out.split_once("://").map(|(scheme, _)| scheme),
            url.split_once("://").map(|(scheme, _)| scheme),
            "`{out}` changed the scheme of `{url}`"
        );
        assert_eq!(
            out.rsplit_once('@').map(|(_, host)| host),
            url.rsplit_once('@').map(|(_, host)| host),
            "`{out}` changed the host of `{url}`"
        );
    }
});
