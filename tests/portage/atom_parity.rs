//! Reference:
//! - `research/portage/lib/portage/tests/dep/test_atom.py`
//! - `research/portage/lib/portage/tests/dep/test_isvalidatom.py`

use std::collections::BTreeSet;

use diverge::atom::{Atom, AtomParseOptions, Blocker, Operator, is_valid_atom};

#[test]
fn atom_parts_match_representative_portage_cases() {
    let cases = [
        (
            "=sys-apps/portage-2.1-r1:0[doc,a=,!b=,c?,!d?,-e]",
            Some(Operator::Equal),
            "sys-apps/portage",
            Some("2.1-r1"),
            Some("0"),
            Some("[doc,a=,!b=,c?,!d?,-e]"),
            None,
            false,
            false,
        ),
        (
            "=sys-apps/portage-2.1-r1*:0[doc]",
            Some(Operator::EqualGlob),
            "sys-apps/portage",
            Some("2.1-r1"),
            Some("0"),
            Some("[doc]"),
            None,
            false,
            false,
        ),
        (
            "sys-apps/portage:0[doc]",
            None,
            "sys-apps/portage",
            None,
            Some("0"),
            Some("[doc]"),
            None,
            false,
            false,
        ),
        ("*/*", None, "*/*", None, None, None, None, true, false),
        (
            "=*/*-*9999*:0::repo_name",
            Some(Operator::EqualGlob),
            "*/*",
            Some("*9999"),
            Some("0"),
            None,
            Some("repo_name"),
            true,
            true,
        ),
        (
            "sys-apps/portage:0::repo_name[doc]",
            None,
            "sys-apps/portage",
            None,
            Some("0"),
            Some("[doc]"),
            Some("repo_name"),
            false,
            true,
        ),
        (
            "dev-libs/A[a(+),b(-)=,!c(+)=,d(-)?,!e(+)?,-f(-)]",
            None,
            "dev-libs/A",
            None,
            None,
            Some("[a(+),b(-)=,!c(+)=,d(-)?,!e(+)?,-f(-)]"),
            None,
            true,
            true,
        ),
    ];

    for (input, operator, cp, version, slot, use_deps, repo, allow_wildcard, allow_repo) in cases {
        let atom = Atom::parse_with_options(
            input,
            AtomParseOptions {
                allow_wildcard,
                allow_repo,
            },
        )
        .unwrap_or_else(|err| panic!("{input} should parse: {err}"));
        assert_eq!(atom.operator, operator, "{input}.operator");
        assert_eq!(atom.cp(), cp, "{input}.cp");
        assert_eq!(atom.version.as_deref(), version, "{input}.version");
        assert_eq!(atom.slot(), slot, "{input}.slot");
        assert_eq!(atom.use_deps.as_deref(), use_deps, "{input}.use");
        assert_eq!(atom.repo.as_deref(), repo, "{input}.repo");
    }
}

#[test]
fn atom_rejects_representative_invalid_portage_cases() {
    for (input, allow_wildcard, allow_repo) in [
        ("cat/pkg\n", false, false),
        ("cat/Ҙ", false, false),
        ("cat/pkg:/slot", false, false),
        ("+cat/pkg", false, false),
        ("-cat/pkg", false, false),
        (".cat/pkg", false, false),
        ("cat/+pkg", false, false),
        ("cat/-pkg", false, false),
        ("cat/pkg[a!]", false, false),
        ("cat/pkg[!a]", false, false),
        ("cat/pkg[-a=]", false, false),
        ("cat/pkg[-a?]", false, false),
        ("sys-apps/portage[doc]:0", false, false),
        ("*/*", false, false),
        ("*/**", true, false),
        ("sys-apps/portage[doc]::repo_name", false, false),
        ("sys-apps/portage:0[doc]::repo_name", false, false),
        ("app-doc/php-docs-20071125", false, false),
        ("foo/bar-1", false, false),
    ] {
        assert!(
            Atom::parse_with_options(
                input,
                AtomParseOptions {
                    allow_wildcard,
                    allow_repo,
                },
            )
            .is_err(),
            "{input} should be rejected",
        );
    }
}

/// Component regexes of Portage's atom parser (portage/dep/__init__.py
/// `_get_atom_re`, `_get_slot_dep_re`, `_get_usedep_re`, `_repo_name`, and
/// portage/versions.py `_vr` / `_pkg['dots_disallowed_in_PN']`), parsed like
/// `Atom(s, allow_repo=True, allow_wildcard=False)`. Each verdict was checked
/// against emerge's own Atom.
#[test]
fn atom_component_syntax_follows_portage_regexes() {
    let options = AtomParseOptions {
        allow_wildcard: false,
        allow_repo: true,
    };
    for input in [
        "app-misc/top::alpha.beta",
        "app-misc/top::-alpha",
        "app-misc/top:-3",
        "app-misc/top:.3",
        "app-misc/top:+3",
        "app-misc/top:3/-4",
        "app-misc/top:3*",
        "app-misc/top[_zz]",
        "app-misc/top[--zz]",
        "app-misc/top[+zz]",
        "app-misc/top[@zz]",
        "=app-misc/top-3.*",
        "~app-misc/top-3*",
        ">=app-misc/top-3.0zz",
        "=app-misc/top-3_zz",
        "=app-misc/top-3.0.",
        "=app-misc/top-3-r1a",
        "app-misc/to.p",
        "=app-misc/to.p-3",
    ] {
        assert!(!is_valid_atom(input, options), "{input} should be rejected");
    }
    for input in [
        "app-misc/top::_alpha",
        "app-misc/top::9alpha",
        "app-misc/top:_3",
        "app-misc/top:3+.-_",
        "app-misc/top:3/_4.+=",
        "app-misc/top[9zz,zz@,yy+]",
        "a.b/top",
        "=app-misc/top-3-r1*",
        "<app-misc/top-3_rc1-r3",
        "=app-misc/top-3.2.1b_alpha2_p",
        "=app-misc/top-3x",
    ] {
        assert!(is_valid_atom(input, options), "{input} should parse");
    }
}

#[test]
fn isvalidatom_representative_cases_match_portage() {
    for (input, expected, allow_wildcard, allow_repo) in [
        ("sys-apps/portage", true, false, false),
        ("=sys-apps/portage-2.1", true, false, false),
        ("=sys-apps/portage-2.1*", true, false, false),
        (">=sys-apps/portage-2.1", true, false, false),
        ("~sys-apps/portage-2.1", true, false, false),
        ("sys-apps/portage:foo", true, false, false),
        ("sys-apps/portage-2.1:foo", false, false, false),
        (
            "=sys-apps/portage-2.2*:foo[bar,-baz,doc?,!build?]",
            true,
            false,
            false,
        ),
        ("=sys-apps/portage-2.2*:foo[!doc]", false, false, false),
        ("portage", false, false, false),
        ("=portage-2.1*", false, false, false),
        ("null/portage", true, false, false),
        (">=null/portage-2.1", true, false, false),
        (">=null/portage", false, false, false),
        ("~null/portage-2.1", true, false, false),
        ("games-strategy/ufo2000", true, false, false),
        ("app-text/7plus", true, false, false),
        ("foo/666", true, false, false),
        ("sys-apps/portage::repo_123-name", true, false, true),
        ("sys-apps/portage::repo_123-name", false, false, false),
        ("*/portage-2.1", false, true, false),
        ("*/portage", true, true, false),
    ] {
        assert_eq!(
            is_valid_atom(
                input,
                AtomParseOptions {
                    allow_wildcard,
                    allow_repo,
                },
            ),
            expected,
            "isvalidatom({input})",
        );
    }
}

#[test]
fn slot_abi_parts_match_portage_cases() {
    for (input, slot, sub_slot, slot_operator) in [
        ("virtual/ffmpeg:0/53", Some("0"), Some("53"), None),
        ("virtual/ffmpeg:0/53=", Some("0"), Some("53"), Some("=")),
        ("virtual/ffmpeg:=", None, None, Some("=")),
        ("virtual/ffmpeg:0=", Some("0"), None, Some("=")),
        ("virtual/ffmpeg:*", None, None, Some("*")),
        ("virtual/ffmpeg:0", Some("0"), None, None),
        ("virtual/ffmpeg", None, None, None),
    ] {
        let atom = Atom::parse(input).unwrap();
        assert_eq!(atom.slot(), slot, "{input}.slot");
        assert_eq!(atom.sub_slot(), sub_slot, "{input}.sub_slot");
        assert_eq!(atom.slot_operator(), slot_operator, "{input}.slot_operator");
    }
}

#[test]
fn blockers_and_intersects_match_representative_portage_cases() {
    assert_eq!(
        Atom::parse("!dev-libs/A").unwrap().blocker,
        Some(Blocker::Weak)
    );
    assert_eq!(
        Atom::parse("!!dev-libs/A").unwrap().blocker,
        Some(Blocker::Strong),
    );

    for (left, right, expected) in [
        ("dev-libs/A", "dev-libs/A", true),
        ("dev-libs/A", "dev-libs/B", false),
        ("dev-libs/A", "sci-libs/A", false),
        ("=dev-libs/A-1", "=dev-libs/A-1-r1", false),
        ("=dev-libs/A-1:1", "=dev-libs/A-1", true),
        ("=dev-libs/A-1:1", "=dev-libs/A-1:1", true),
        ("=dev-libs/A-1:1", "=dev-libs/A-1:2", false),
    ] {
        let left = Atom::parse(left).unwrap();
        let right = Atom::parse(right).unwrap();
        assert_eq!(left.intersects(&right), expected);
    }
}

/// An atom, the other package's USE and IUSE, the parent's USE, and the
/// violated atom.
type ViolatedCase<'a> = (
    &'a str,
    &'a [&'a str],
    &'a [&'a str],
    Option<&'a [&'a str]>,
    &'a str,
);

/// `Atom.violated_conditionals` (test_atom.py `test_violated_conditionals`,
/// the cases with a parent USE or no conditionals): the USE dependency items
/// a package with `other_use` and the given IUSE does not satisfy, as the
/// slot conflict handler reads them.
#[test]
fn violated_conditionals_match_portage() {
    let cases: &[ViolatedCase] = &[
        ("dev-libs/A", &["foo"], &["foo"], None, "dev-libs/A"),
        ("dev-libs/A[foo]", &[], &["foo"], None, "dev-libs/A[foo]"),
        ("dev-libs/A[foo]", &["foo"], &["foo"], None, "dev-libs/A"),
        (
            "dev-libs/A[foo]",
            &[],
            &["foo"],
            Some(&[][..]),
            "dev-libs/A[foo]",
        ),
        (
            "dev-libs/A[foo]",
            &["foo"],
            &["foo"],
            Some(&[][..]),
            "dev-libs/A",
        ),
        (
            "dev-libs/A:0[foo]",
            &["foo"],
            &["foo"],
            Some(&[][..]),
            "dev-libs/A:0",
        ),
        (
            "dev-libs/A[foo,-bar]",
            &[],
            &["foo", "bar"],
            None,
            "dev-libs/A[foo]",
        ),
        (
            "dev-libs/A[-foo,bar]",
            &[],
            &["foo", "bar"],
            None,
            "dev-libs/A[bar]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &[],
            &["a", "b", "c", "d", "e", "f"],
            Some(&[][..]),
            "dev-libs/A[a,!c=]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["a"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&[][..]),
            "dev-libs/A[!c=]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["b"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&[][..]),
            "dev-libs/A[a,b=,!c=]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["c"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&[][..]),
            "dev-libs/A[a]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["d"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&[][..]),
            "dev-libs/A[a,!c=]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["e"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&[][..]),
            "dev-libs/A[a,!c=,!e?]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["f"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&[][..]),
            "dev-libs/A[a,!c=,-f]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["a"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["a"][..]),
            "dev-libs/A[!c=]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["b"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["b"][..]),
            "dev-libs/A[a,!c=]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["c"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["c"][..]),
            "dev-libs/A[a,!c=]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["d"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["d"][..]),
            "dev-libs/A[a,!c=]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["e"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["e"][..]),
            "dev-libs/A[a,!c=]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["f"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["f"][..]),
            "dev-libs/A[a,!c=,-f]",
        ),
        (
            "dev-libs/A[a(+),b(-)=,!c(+)=,d(-)?,!e(+)?,-f(-)]",
            &["a"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["a"][..]),
            "dev-libs/A[!c(+)=]",
        ),
        (
            "dev-libs/A[a(-),b(+)=,!c(-)=,d(+)?,!e(-)?,-f(+)]",
            &["b"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["b"][..]),
            "dev-libs/A[a(-),!c(-)=]",
        ),
        (
            "dev-libs/A[a(+),b(-)=,!c(+)=,d(-)?,!e(+)?,-f(-)]",
            &["c"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["c"][..]),
            "dev-libs/A[a(+),!c(+)=]",
        ),
        (
            "dev-libs/A[a(-),b(+)=,!c(-)=,d(+)?,!e(-)?,-f(+)]",
            &["d"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["d"][..]),
            "dev-libs/A[a(-),!c(-)=]",
        ),
        (
            "dev-libs/A[a(+),b(-)=,!c(+)=,d(-)?,!e(+)?,-f(-)]",
            &["e"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["e"][..]),
            "dev-libs/A[a(+),!c(+)=]",
        ),
        (
            "dev-libs/A[a(-),b(+)=,!c(-)=,d(+)?,!e(-)?,-f(+)]",
            &["f"],
            &["a", "b", "c", "d", "e", "f"],
            Some(&["f"][..]),
            "dev-libs/A[a(-),!c(-)=,-f(+)]",
        ),
        (
            "dev-libs/A[a(+),b(+)=,!c(+)=,d(-)?,!e(+)?,-f(-)]",
            &["a"],
            &["a"],
            Some(&["a"][..]),
            "dev-libs/A[b(+)=,!e(+)?]",
        ),
        (
            "dev-libs/A[a(-),b(+)=,!c(-)=,d(+)?,!e(-)?,-f(+)]",
            &["b"],
            &["b"],
            Some(&["b"][..]),
            "dev-libs/A[a(-),!c(-)=,-f(+)]",
        ),
        (
            "dev-libs/A[a(+),b(-)=,!c(+)=,d(-)?,!e(+)?,-f(-)]",
            &["c"],
            &["c"],
            Some(&["c"][..]),
            "dev-libs/A[!c(+)=,!e(+)?]",
        ),
        (
            "dev-libs/A[a(-),b(+)=,!c(-)=,d(+)?,!e(-)?,-f(+)]",
            &["d"],
            &["d"],
            Some(&["d"][..]),
            "dev-libs/A[a(-),b(+)=,!c(-)=,-f(+)]",
        ),
        (
            "dev-libs/A[a(+),b(-)=,!c(+)=,d(-)?,!e(+)?,-f(-)]",
            &["e"],
            &["e"],
            Some(&["e"][..]),
            "dev-libs/A",
        ),
        (
            "dev-libs/A[a(-),b(+)=,!c(-)=,d(+)?,!e(-)?,-f(+)]",
            &["f"],
            &["f"],
            Some(&["f"][..]),
            "dev-libs/A[a(-),b(+)=,!c(-)=,-f(+)]",
        ),
        (
            "dev-libs/B[x?]",
            &[],
            &["x"],
            Some(&["x"][..]),
            "dev-libs/B[x?]",
        ),
        (
            "dev-libs/B[x(+)?]",
            &[],
            &[],
            Some(&["x"][..]),
            "dev-libs/B",
        ),
        (
            "dev-libs/B[x(-)?]",
            &[],
            &[],
            Some(&["x"][..]),
            "dev-libs/B[x(-)?]",
        ),
        (
            "dev-libs/C[x=]",
            &[],
            &["x"],
            Some(&["x"][..]),
            "dev-libs/C[x=]",
        ),
        (
            "dev-libs/C[x(+)=]",
            &[],
            &[],
            Some(&["x"][..]),
            "dev-libs/C",
        ),
        (
            "dev-libs/C[x(-)=]",
            &[],
            &[],
            Some(&["x"][..]),
            "dev-libs/C[x(-)=]",
        ),
        (
            "dev-libs/D[!x=]",
            &[],
            &["x"],
            Some(&["x"][..]),
            "dev-libs/D",
        ),
        (
            "dev-libs/D[!x(+)=]",
            &[],
            &[],
            Some(&["x"][..]),
            "dev-libs/D[!x(+)=]",
        ),
        (
            "dev-libs/D[!x(-)=]",
            &[],
            &[],
            Some(&["x"][..]),
            "dev-libs/D",
        ),
        ("dev-libs/B[x]", &[], &[], Some(&[][..]), "dev-libs/B[x]"),
        ("dev-libs/B[-x]", &[], &[], Some(&[][..]), "dev-libs/B[-x]"),
        ("dev-libs/B[x?]", &[], &[], Some(&[][..]), "dev-libs/B[x?]"),
        ("dev-libs/B[x=]", &[], &[], Some(&[][..]), "dev-libs/B[x=]"),
        (
            "dev-libs/B[!x=]",
            &[],
            &[],
            Some(&["x"][..]),
            "dev-libs/B[!x=]",
        ),
        (
            "dev-libs/B[!x?]",
            &[],
            &[],
            Some(&["x"][..]),
            "dev-libs/B[!x?]",
        ),
    ];
    for (atom, other_use, iuse, parent_use, expected) in cases {
        let parsed = Atom::parse(atom).unwrap();
        let other: BTreeSet<String> = other_use.iter().map(ToString::to_string).collect();
        let parent: Option<BTreeSet<String>> =
            parent_use.map(|flags| flags.iter().map(ToString::to_string).collect());
        let violated = match parsed.use_dep() {
            Some(use_dep) => parsed.with_use_dep(&use_dep.violated_conditionals(
                &other,
                |flag| iuse.contains(&flag),
                parent.as_ref(),
            )),
            None => parsed.clone(),
        };
        assert_eq!(
            violated.to_string(),
            *expected,
            "{atom} {other_use:?} {parent_use:?}"
        );
    }
}

/// `Atom.evaluate_conditionals` (test_atom.py `test_evaluate_conditionals`).
#[test]
fn evaluate_conditionals_match_portage() {
    let cases: &[(&str, &[&str], &str)] = &[
        ("dev-libs/A[foo]", &[], "dev-libs/A[foo]"),
        ("dev-libs/A[foo]", &["foo"], "dev-libs/A[foo]"),
        ("dev-libs/A:0[foo=]", &["foo"], "dev-libs/A:0[foo]"),
        ("dev-libs/A[foo,-bar]", &[], "dev-libs/A[foo,-bar]"),
        ("dev-libs/A[-foo,bar]", &[], "dev-libs/A[-foo,bar]"),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &[],
            "dev-libs/A[a,-b,c,-e,-f]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["a"],
            "dev-libs/A[a,-b,c,-e,-f]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["b"],
            "dev-libs/A[a,b,c,-e,-f]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["c"],
            "dev-libs/A[a,-b,-c,-e,-f]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["d"],
            "dev-libs/A[a,-b,c,d,-e,-f]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["e"],
            "dev-libs/A[a,-b,c,-f]",
        ),
        (
            "dev-libs/A[a,b=,!c=,d?,!e?,-f]",
            &["f"],
            "dev-libs/A[a,-b,c,-e,-f]",
        ),
        (
            "dev-libs/A[a(-),b(+)=,!c(-)=,d(+)?,!e(-)?,-f(+)]",
            &["d"],
            "dev-libs/A[a(-),-b(+),c(-),d(+),-e(-),-f(+)]",
        ),
        (
            "dev-libs/A[a(+),b(-)=,!c(+)=,d(-)?,!e(+)?,-f(-)]",
            &["f"],
            "dev-libs/A[a(+),-b(-),c(+),-e(+),-f(-)]",
        ),
    ];
    for (atom, use_enabled, expected) in cases {
        let parsed = Atom::parse(atom).unwrap();
        let enabled: BTreeSet<String> = use_enabled.iter().map(ToString::to_string).collect();
        let evaluated =
            parsed.with_use_dep(&parsed.use_dep().unwrap().evaluate_conditionals(&enabled));
        assert_eq!(evaluated.to_string(), *expected, "{atom} {use_enabled:?}");
    }
}
