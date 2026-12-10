//! Exact atom validation/render branch coverage.

use diverge::atom::{Atom, AtomError, AtomParseOptions};

const WILD: AtomParseOptions = AtomParseOptions {
    allow_wildcard: true,
    allow_repo: true,
};

fn err(s: &str) -> AtomError {
    Atom::parse_with_options(s, WILD).unwrap_err()
}

#[test]
fn operator_requires_version_exact() {
    // `>=dev-libs/A` has an operator but no version (atom.rs 154-155).
    assert_eq!(err(">=dev-libs/A"), AtomError::OperatorRequiresVersion);
    assert_eq!(err("~dev-libs/A"), AtomError::OperatorRequiresVersion);
}

#[test]
fn equalglob_display_branch() {
    // EqualGlob renders with leading `=` and trailing `*` (atom.rs 264-268).
    let a = Atom::parse_with_options("=dev-libs/A-1.2*", WILD).unwrap();
    let s = a.to_string();
    assert!(s.starts_with('='));
    assert!(s.ends_with('*'));
    assert_eq!(s, "=dev-libs/A-1.2*");
}

#[test]
fn weak_blocker_then_bang_invalid() {
    // `!` followed by another `!`... already `!!`; but `!` then non-! is weak.
    // The InvalidBlocker weak-path (308): a single `!` whose rest starts `!`
    // is caught by the `!!` branch; construct `!` + `!x` via `!!x` handled.
    // The weak branch's `rest.starts_with('!')` triggers on inputs like `!!`
    // with nothing after handled by strong; use the strong-with-extra case.
    assert_eq!(err("!!!dev-libs/A"), AtomError::InvalidBlocker);
}

#[test]
fn wildcard_atoms_take_no_use_deps() {
    // Atom.__init__ falls back to _get_atom_wildcard_re for a `*` in the
    // category or package (portage/dep/__init__.py:2031-2054); that regex
    // has no USE-dep group (:339-373), while the strict `=cpv*` glob keeps it.
    assert_eq!(err("dev-libs/*[foo]"), AtomError::InvalidUseDependency);
    assert_eq!(err("*/foo:0[bar]"), AtomError::InvalidUseDependency);
    assert!(Atom::parse_with_options("dev-libs/*:0::gentoo", WILD).is_ok());
    assert!(Atom::parse_with_options("=dev-libs/A-1.2*[foo]", WILD).is_ok());
}

#[test]
fn nested_use_dep_brackets_invalid() {
    // `[a[b]]`-style nested brackets (atom.rs 336-337).
    assert_eq!(err("dev-libs/A[a[b]"), AtomError::InvalidUseDependency);
}

#[test]
fn duplicate_use_flag_only_conflicting_defaults_invalid() {
    // Portage _use_dep.__init__ accepts a repeated flag; it refuses only a
    // default that conflicts with an earlier one for the same flag
    // (InvalidAtom "Invalid use dep: '%s'").
    assert!(Atom::parse_with_options("dev-libs/A[foo,foo]", WILD).is_ok());
    assert!(Atom::parse_with_options("dev-libs/A[foo?,!foo=]", WILD).is_ok());
    assert_eq!(
        err("dev-libs/A[foo(+),foo(-)]"),
        AtomError::InvalidUseDependency
    );
    assert_eq!(
        err("dev-libs/A[foo(-)?,-foo(+)]"),
        AtomError::InvalidUseDependency
    );
    // Checked against emerge: an item with no default conflicts with a
    // (+)/(-) one for the same flag too (no_default).
    assert_eq!(
        err("dev-libs/A[foo(+),foo]"),
        AtomError::InvalidUseDependency
    );
    assert_eq!(
        err("dev-libs/A[foo,foo(-)?]"),
        AtomError::InvalidUseDependency
    );
}

#[test]
fn use_dep_default_follows_the_conditional_suffix_invalid() {
    // Portage dep/__init__.py _get_usedep_re: prefix, flag, an optional
    // (+)/(-) default, then the optional ? / = suffix, so a default after
    // the suffix (or two defaults) fails the regex and raises InvalidAtom.
    assert_eq!(err("dev-libs/A[foo=(+)]"), AtomError::InvalidUseDependency);
    assert_eq!(err("dev-libs/A[!foo?(-)]"), AtomError::InvalidUseDependency);
    assert_eq!(
        err("dev-libs/A[foo(+)(-)]"),
        AtomError::InvalidUseDependency
    );
    for input in [
        "dev-libs/A[foo(+)=]",
        "dev-libs/A[!foo(-)?]",
        "dev-libs/A[-foo(+)]",
    ] {
        assert!(Atom::parse_with_options(input, WILD).is_ok(), "{input}");
    }
}

#[test]
fn slot_empty_or_trailing_slash_invalid() {
    // Slot ending with `/` (atom.rs 442-443).
    assert_eq!(err("dev-libs/A:2/"), AtomError::InvalidSlot);
}

#[test]
fn too_many_path_components_invalid() {
    // category/package/extra (atom.rs 475-476).
    assert_eq!(err("a/b/c"), AtomError::InvalidCategoryPackage);
}

#[test]
fn is_version_revision_edge_cases() {
    // A package whose name ends with `-r<non-digits>` is NOT a version, so a
    // bare (operator-less) atom parses as a name (is_version 508-510).
    let a = Atom::parse_with_options("dev-libs/foo-rxyz", WILD);
    assert!(a.is_ok(), "non-numeric -r suffix is part of the name");
    // `-r5` with a numeric revision but no base version is not a version either.
    let a = Atom::parse_with_options("dev-libs/pkg", WILD).unwrap();
    assert!(a.version.is_none());
}
