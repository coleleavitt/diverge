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

/// `ver_regexp` is a `str` pattern without `re.ASCII`, so `\d` matches every
/// Unicode decimal digit (category Nd) and vercmp's `int()` reads its value;
/// `[a-z]` stays ASCII and the `ljust` zero check looks for an ASCII "0".
/// Upstream: research/portage/lib/portage/versions.py (vercmp, ver_regexp).
#[test]
fn unicode_decimal_digits_follow_python_re_and_int() {
    // Arabic-Indic digits: `int("٣") == 3`, `int("١") == 1`.
    assert_eq!(vercmp_checked("1.\u{663}", "1.3"), Some(Ordering::Equal));
    assert_eq!(vercmp_checked("\u{661}", "2"), Some(Ordering::Less));
    assert_eq!(
        vercmp_checked("1_p\u{665}", "1_p4"),
        Some(Ordering::Greater)
    );
    assert_eq!(vercmp_checked("1-r\u{967}", "1-r1"), Some(Ordering::Equal));
    // Fullwidth and mathematical digits are Nd too; Kawi (Unicode 15.0) is
    // in the legacy Python's database.
    assert_eq!(vercmp_checked("\u{FF12}", "1"), Some(Ordering::Greater));
    assert_eq!(vercmp_checked("1.\u{1D7CE}", "1.0"), Some(Ordering::Equal));
    assert_eq!(vercmp_checked("1.\u{11F50}", "1.0"), Some(Ordering::Equal));
    // ljust pads by characters: "\u{660}1".ljust(2) vs "01" -> 1 == 1.
    assert_eq!(
        vercmp_checked("1.\u{661}\u{660}", "1.01"),
        Some(Ordering::Greater)
    );
    // Not Nd: superscript two (No), Garay (Unicode 16.0), a non-ASCII letter.
    assert_eq!(vercmp_checked("1\u{B2}", "1"), None);
    assert_eq!(vercmp_checked("1.\u{10D40}", "1.0"), None);
    assert_eq!(vercmp_checked("1\u{E9}", "1"), None);
    // Atoms keep the ASCII rule: the legacy atom regex rejects these digits.
    assert!(!is_version("1.\u{663}"));
}
