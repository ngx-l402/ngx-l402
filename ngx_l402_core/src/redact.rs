//! Redaction of secrets from connection strings for safe logging.

use url::{Position, Url};

/// Redact the credentials of a Redis URL so it can be logged: the userinfo, and
/// the query, where a unix socket's URL has its password (`?pass=`).
///
/// Parsed rather than cut at '@' or '?', since a password can hold either. One
/// that doesn't parse is hidden whole, and so is one with an '@' or a fragment
/// other than `#insecure` after the host: an unencoded '/', '?' or '#' in a
/// password ends the host there, so what comes before and after can each hold a
/// piece of it.
pub fn redact_redis_url(url: &str) -> String {
    let hidden = "***".to_string();
    let Ok(mut parsed) = Url::parse(url) else {
        return hidden;
    };
    if parsed[Position::AfterPort..].contains('@')
        || parsed.fragment().is_some_and(|f| f != "insecure")
    {
        return hidden;
    }
    if parsed.query().is_some() {
        parsed.set_query(Some("***"));
    }
    let has_userinfo = !parsed.username().is_empty() || parsed.password().is_some();
    if has_userinfo && (parsed.set_password(None).is_err() || parsed.set_username("***").is_err()) {
        return hidden;
    }
    parsed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_userinfo() {
        assert_eq!(
            redact_redis_url("redis://user:s3cret@host:6379/0"),
            "redis://***@host:6379/0"
        );
    }

    #[test]
    fn redacts_password_only_userinfo() {
        assert_eq!(redact_redis_url("rediss://:pw@host"), "rediss://***@host");
    }

    #[test]
    fn leaves_credential_less_url_unchanged() {
        assert_eq!(redact_redis_url("redis://host:6379"), "redis://host:6379");
    }

    /// The redacted output must never contain the secret or the username.
    #[test]
    fn output_never_contains_the_secret() {
        let out = redact_redis_url("redis://admin:topsecret@host");
        assert!(!out.contains("topsecret"));
        assert!(!out.contains("admin"));
    }

    #[test]
    fn redacts_a_unix_socket_password() {
        for (url, want) in [
            (
                "redis+unix:///run/redis.sock?db=1&user=app&pass=topsecret",
                "redis+unix:///run/redis.sock?***",
            ),
            (
                "unix:///run/redis.sock?pass=top?secret",
                "unix:///run/redis.sock?***",
            ),
            (
                "unix:/run/redis.sock?pass=topsecret",
                "unix:/run/redis.sock?***",
            ),
            ("unix:///run/redis.sock", "unix:///run/redis.sock"),
        ] {
            assert_eq!(redact_redis_url(url), want);
        }
    }

    /// Nothing of a URL that doesn't parse can be told apart from a password.
    #[test]
    fn hides_an_invalid_url() {
        assert_eq!(redact_redis_url("redis://user:p?ss@host"), "***");
        assert_eq!(redact_redis_url("/run/redis.sock?pass=topsecret"), "***");
    }

    #[test]
    fn hides_a_cut_password() {
        for url in [
            "redis://user:12/psecret@host",
            "redis://user:12?psecret@host",
            "unix:///run/redis.sock?pass=to@psecret",
            "redis://host:6379/#user:topsecret@host",
            "unix:///run/redis.sock?pass=to#psecret",
            "redis://:to#psecret@host",
        ] {
            assert_eq!(redact_redis_url(url), "***", "{url}");
        }
        assert_eq!(
            redact_redis_url("rediss://:pw@host/#insecure"),
            "rediss://***@host/#insecure"
        );
    }

    /// An unencoded '@' inside the password must not leak the suffix.
    #[test]
    fn redacts_password_containing_at_sign() {
        let out = redact_redis_url("redis://user:p@ssw0rd@host:6379/0");
        assert_eq!(out, "redis://***@host:6379/0");
        assert!(!out.contains("ssw0rd"), "password suffix leaked: {}", out);
    }
}
