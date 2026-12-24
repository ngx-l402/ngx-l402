//! nginx's 2026-12-09 security fixes landed in 1.30.9 (stable) and 1.31.11
//! (mainline); 1.28 and 1.29 are end of life and never got them.

/// The boot warning for an nginx `nginx_version` number (`1_030_009` is
/// 1.30.9) that predates those fixes, or `None` once it has them.
pub fn nginx_security_warning(version: u32) -> Option<String> {
    if version >= 1_031_011 || (1_030_009..1_031_000).contains(&version) {
        return None;
    }
    Some(format!(
        "nginx {}.{}.{} predates the 2026-12-09 security fixes, including one for \
         a worker crash that a TLS 1.3 client can trigger (CVE-2026-141128); upgrade \
         to 1.30.9+ or 1.31.11+ unless your build backports them",
        version / 1_000_000,
        version / 1000 % 1000,
        version % 1000
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_only_before_each_branchs_fix() {
        for v in [1_028_000, 1_029_008, 1_030_008, 1_031_000, 1_031_010] {
            assert!(nginx_security_warning(v).is_some(), "{v}");
        }
        for v in [1_030_009, 1_030_010, 1_031_011, 1_032_000] {
            assert!(nginx_security_warning(v).is_none(), "{v}");
        }
    }

    #[test]
    fn names_the_running_version() {
        let w = nginx_security_warning(1_028_000).unwrap();
        assert!(w.starts_with("nginx 1.28.0 predates"), "{w}");
    }
}
