//! Portage's `vercmp` answers `None` for strings that do not match
//! `ver_regexp`, compares identical strings equal before parsing, and lets
//! `$` accept one trailing newline.
//! Upstream: research/portage/lib/portage/versions.py (vercmp, ver_regexp),
//! research/portage/lib/portage/tests/versions/test_vercmp.py (testVerNotEqual
//! / invalid versions).

use std::cmp::Ordering;

use diverge::version::{is_version, vercmp_checked};

#[test]
fn invalid_versions_compare_to_none() {
    for bad in [
        "1.0ab",
        "1.0_foo",
        "1.0B",
        "1..0",
        ".1",
        "1.0-r",
        "1.0_rc1_",
        "1.0-r1-r2",
        "a1",
        "",
    ] {
        assert!(!is_version(bad), "{bad:?} must not be a version");
        assert_eq!(vercmp_checked("1.0", bad), None, "{bad:?}");
        assert_eq!(vercmp_checked(bad, "1.0"), None, "{bad:?}");
    }
}

#[test]
fn valid_versions_still_compare() {
    for good in [
        "1",
        "1.0a",
        "1.0_rc1_p2",
        "1.0_pre-r3",
        "0001.2_alpha",
        "1_p",
    ] {
        assert!(is_version(good), "{good:?} must be a version");
    }
    assert_eq!(vercmp_checked("1.0", "1.0_rc1"), Some(Ordering::Greater));
    assert_eq!(vercmp_checked("1.0", "1.0\n"), Some(Ordering::Equal));
    assert_eq!(vercmp_checked("x", "x"), Some(Ordering::Equal));
    assert_eq!(vercmp_checked("x", "y"), None);
}
