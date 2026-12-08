//! Portage's parsing edge cases the port copies exactly (T148 sweep).
//!
//! References:
//! - `portage/dep/__init__.py` `_get_atom_re` (`_cp` takes an optional
//!   `-<version>` after the lazy package name) and `Atom.__init__`'s
//!   build-id branch (`allow_build_id`) and `=cpv*` check.
//! - `portage/dep/__init__.py` `match_from_list` ("=" compares build ids).
//! - `portage/versions.py` `vercmp` (zero-padded dotted components).

use std::cmp::Ordering;

use diverge::atom::{Atom, AtomParseOptions};
use diverge::matching::{Candidate, match_from_list};
use diverge::version::vercmp_checked;

const OPTIONS: AtomParseOptions = AtomParseOptions {
    allow_wildcard: false,
    allow_repo: true,
};

fn parse(input: &str) -> Option<Atom> {
    Atom::parse_with_options(input, OPTIONS).ok()
}

#[test]
fn build_id_atoms_split_after_the_shortest_package_name() {
    // _cp = cat/_pkg(-_vr)?: the lazy name stops at "top", the optional
    // group takes "-3" and Atom.__init__ moves "-4" into build_id.
    let atom = parse("=app-misc/top-3-4").expect("valid");
    assert_eq!(atom.cp(), "app-misc/top");
    assert_eq!(atom.cpv(), "app-misc/top-3");
    assert_eq!(atom.portage_version(), Some("3"));
    assert_eq!(atom.build_id.as_deref(), Some("4"));
    assert_eq!(atom.to_string(), "=app-misc/top-3-4");

    let revision = parse("~app-misc/top-3_rc2-r5-7").expect("valid");
    assert_eq!(revision.cp(), "app-misc/top");
    assert_eq!(revision.portage_version(), Some("3_rc2-r5"));
    assert_eq!(revision.build_id.as_deref(), Some("7"));

    // Three trailing version-like parts: the name must grow to "top-3", and
    // Atom.version is what follows "cp-" in the cpv (Portage 3.0.83).
    let nested = parse("=app-misc/top-3-4-5").expect("valid");
    assert_eq!(nested.cp(), "app-misc/top-3");
    assert_eq!(nested.cpv(), "app-misc/top-3-4");
    assert_eq!(nested.portage_version(), Some("4"));

    // Without a second version the plain split still holds.
    let plain = parse(">=app-misc/top-3.1-r2").expect("valid");
    assert_eq!(plain.cp(), "app-misc/top");
    assert_eq!(plain.portage_version(), Some("3.1-r2"));
    assert_eq!(plain.build_id, None);
}

#[test]
fn build_id_atoms_portage_rejects() {
    // A build id is int() of plain digits with no leading zero.
    assert!(parse("=app-misc/top-3-4b").is_none());
    assert!(parse("=app-misc/top-3-04").is_none());
    assert!(parse("=app-misc/top-3-4.1").is_none());
    assert!(parse("=app-misc/top-3-0").is_some());
    // The =cpv* branch raises InvalidAtom when the optional group matched.
    assert!(parse("=app-misc/top-3-4*").is_none());
    assert!(parse("=app-misc/top-3*").is_some());
}

#[test]
fn equal_build_id_atoms_never_match_packages_without_one() {
    let pool = vec![Candidate::new("app-misc/top-3")];
    let exact = parse("=app-misc/top-3-4").expect("valid");
    assert!(match_from_list(&exact, &pool).is_empty());
    // Other operators ignore the build id and compare the version only.
    let ranged = parse(">=app-misc/top-3-4").expect("valid");
    assert_eq!(match_from_list(&ranged, &pool).len(), 1);
}

#[test]
fn vercmp_pads_zero_led_components_like_portage() {
    // vercmp ljust-pads both components when either starts with "0".
    assert_eq!(vercmp_checked("2.030", "2.03"), Some(Ordering::Equal));
    assert_eq!(vercmp_checked("2.0300", "2.030"), Some(Ordering::Equal));
    assert_eq!(vercmp_checked("05", "5"), Some(Ordering::Equal));
    assert_eq!(vercmp_checked("2.04b", "2.040"), Some(Ordering::Greater));
    assert_eq!(vercmp_checked("2.2", "2.02"), Some(Ordering::Greater));
    // A missing dotted component is -1 and comes before the letter's ord.
    assert_eq!(vercmp_checked("4b", "4.0"), Some(Ordering::Less));
    assert_eq!(vercmp_checked("4.1b", "4.1"), Some(Ordering::Greater));
}
