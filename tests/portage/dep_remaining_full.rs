//! Observable ports of the remaining `portage.tests.dep` files:
//! - `test_dnf_convert.py`
//! - `test_extended_atom_dict.py`
//! - `test_extract_affecting_use.py`
//! - `test_libc.py`
//! - `test_overlap_dnf.py`
//! - `test_soname_atom_pickle.py`
//! - `test_standalone.py`

use std::collections::{BTreeMap, BTreeSet};

use diverge::atom::{Atom, ExtendedAtomMap};
use diverge::dep::{
    Dep,
    SonameAtom,
    UseReduceOptions,
    cpvequal,
    dnf_convert,
    extract_affecting_use,
    is_libc_atom,
    overlap_dnf,
    strip_libc_deps,
    use_reduce_opconvert,
};

fn reduced(input: &str) -> Vec<Dep> {
    use_reduce_opconvert(input, &UseReduceOptions::default()).unwrap()
}

fn atom(input: &str) -> Atom {
    Atom::parse(input).unwrap()
}

#[test]
fn dnf_conversion_matches_all_upstream_cases() {
    // research/portage/lib/portage/tests/dep/test_dnf_convert.py
    for (input, expected) in [
        (
            "|| ( A B ) || ( C D )",
            "|| ( ( A C ) ( A D ) ( B C ) ( B D ) )",
        ),
        (
            "|| ( A B ) || ( B C )",
            "|| ( ( A B ) ( A C ) ( B B ) ( B C ) )",
        ),
        ("|| ( A ( B C D ) )", "|| ( A ( B C D ) )"),
        ("|| ( A ( B C D ) ) E", "|| ( ( E A ) ( E B C D ) )"),
        (
            "|| ( A ( B C ) ) || ( D E ) F",
            "|| ( ( F A D ) ( F A E ) ( F B C D ) ( F B C E ) )",
        ),
        (
            "|| ( A ( B C || ( D E ) ) ( F G ) H )",
            "|| ( A ( B C D ) ( B C E ) ( F G ) H )",
        ),
        (
            "|| ( A ( B C || ( D E ) ) F )",
            "|| ( A ( B C D ) ( B C E ) F )",
        ),
        (
            "|| ( A ( C || ( D E ) || ( F G ) ) H )",
            "|| ( A ( C D F ) ( C D G ) ( C E F ) ( C E G ) H )",
        ),
    ] {
        assert_eq!(dnf_convert(&reduced(input)).unwrap(), reduced(expected));
    }
}

#[test]
fn dnf_conversion_rejects_combinatorial_expansion() {
    let input = std::iter::repeat_n("|| ( A B )", 13)
        .collect::<Vec<_>>()
        .join(" ");
    let error = dnf_convert(&reduced(&input)).unwrap_err();
    assert!(error.to_string().contains("4096"), "{error}");
}

#[test]
fn extended_atom_map_merges_exact_and_wildcard_matches() {
    // research/portage/lib/portage/tests/dep/test_extended_atom_dict.py
    let mut values = ExtendedAtomMap::<String, String>::new();
    values.insert(
        "*/*",
        BTreeMap::from([("test1".to_string(), "x".to_string())]),
    );
    values.insert(
        "dev-libs/*",
        BTreeMap::from([("test2".to_string(), "y".to_string())]),
    );
    values
        .entry_or_default("sys-apps/portage")
        .insert("test3".to_string(), "z".to_string());

    assert_eq!(
        values.get("dev-libs/A"),
        Some(BTreeMap::from([
            ("test1".to_string(), "x".to_string()),
            ("test2".to_string(), "y".to_string()),
        ]))
    );
    assert_eq!(
        values.get("sys-apps/portage"),
        Some(BTreeMap::from([
            ("test1".to_string(), "x".to_string()),
            ("test3".to_string(), "z".to_string()),
        ]))
    );
    assert_eq!(
        values.get("dev-libs/*"),
        Some(BTreeMap::from([("test2".to_string(), "y".to_string())]))
    );
    assert_eq!(values.len(), 3);
    assert_eq!(values.get("no-match/pkg"), values.get("*/*"));
}

#[test]
fn affecting_use_matches_all_upstream_success_cases() {
    // research/portage/lib/portage/tests/dep/test_extract_affecting_use.py
    for (dep, target, expected) in [
        ("a? ( A ) !b? ( B ) !c? ( C ) d? ( D )", "A", &["a"][..]),
        ("a? ( A ) !b? ( B ) !c? ( C ) d? ( D )", "B", &["b"]),
        ("a? ( A ) !b? ( B ) !c? ( C ) d? ( D )", "C", &["c"]),
        ("a? ( A ) !b? ( B ) !c? ( C ) d? ( D )", "D", &["d"]),
        ("a? ( b? ( AB ) )", "AB", &["a", "b"]),
        ("a? ( b? ( c? ( ABC ) ) )", "ABC", &["a", "b", "c"]),
        ("a? ( A b? ( c? ( ABC ) AB ) )", "A", &["a"]),
        ("a? ( A b? ( c? ( ABC ) AB ) )", "AB", &["a", "b"]),
        ("a? ( A b? ( c? ( ABC ) AB ) )", "ABC", &["a", "b", "c"]),
        ("a? ( A b? ( c? ( ABC ) AB ) ) X", "X", &[]),
        ("X a? ( A b? ( c? ( ABC ) AB ) )", "X", &[]),
        ("ab? ( || ( A B ) )", "A", &["ab"]),
        ("!ab? ( || ( A B ) )", "B", &["ab"]),
        ("ab? ( || ( A || ( b? ( || ( B C ) ) ) ) )", "A", &["ab"]),
        (
            "ab? ( || ( A || ( b? ( || ( B C ) ) ) ) )",
            "B",
            &["ab", "b"],
        ),
        (
            "ab? ( || ( A || ( b? ( || ( B C ) ) ) ) )",
            "C",
            &["ab", "b"],
        ),
        (
            "( ab? ( || ( ( A ) || ( b? ( ( ( || ( B ( C ) ) ) ) ) ) ) ) )",
            "A",
            &["ab"],
        ),
        (
            "( ab? ( || ( ( A ) || ( b? ( ( ( || ( B ( C ) ) ) ) ) ) ) ) )",
            "B",
            &["ab", "b"],
        ),
        (
            "( ab? ( || ( ( A ) || ( b? ( ( ( || ( B ( C ) ) ) ) ) ) ) ) )",
            "C",
            &["ab", "b"],
        ),
        ("a? ( A )", "B", &[]),
        ("a? ( || ( A B ) )", "B", &["a"]),
        (
            "a? ( >=dev-lang/php-5.2[pcre(+)] )",
            ">=dev-lang/php-5.2[pcre(+)]",
            &["a"],
        ),
    ] {
        assert_eq!(
            extract_affecting_use(dep, target, Some("0")).unwrap(),
            expected.iter().map(|flag| flag.to_string()).collect()
        );
    }
}

#[test]
fn affecting_use_rejects_all_upstream_malformed_cases() {
    for dep in [
        "? ( A )",
        "!? ( A )",
        "( A",
        "A )",
        "||( A B )",
        "|| (A B )",
        "|| ( A B)",
        "|| ( A B",
        "|| A B )",
        "|| A B",
        "|| ( A B ) )",
        "|| || B C",
        "|| ( A B || )",
        "a? A",
        "( || ( || || ( A ) foo? ( B ) ) )",
        "( || ( || bar? ( A ) foo? ( B ) ) )",
    ] {
        assert!(extract_affecting_use(dep, "A", Some("0")).is_err(), "{dep}");
    }
}

#[test]
fn libc_dependencies_are_removed_by_package_key() {
    // research/portage/lib/portage/tests/dep/test_libc.py
    let simple = vec![atom("=sys-libs/glibc-2.38")];
    for (input, expected) in [
        (
            vec![atom("=sys-libs/glibc-2.38"), atom("=app-misc/foo-1.2.3")],
            vec![atom("=app-misc/foo-1.2.3")],
        ),
        (vec![atom("=sys-libs/glibc-2.38")], vec![]),
        (
            vec![atom("=app-misc/foo-1.2.3"), atom("=app-misc/bar-1.2.3")],
            vec![atom("=app-misc/foo-1.2.3"), atom("=app-misc/bar-1.2.3")],
        ),
    ] {
        let mut input = input;
        strip_libc_deps(&mut input, &simple);
        assert_eq!(input, expected);
    }

    let complex = vec![atom("=sys-libs/glibc-2.38*[p]")];
    for (input, expected) in [
        (
            vec![atom("=sys-libs/glibc-2.38[x]"), atom("=app-misc/foo-1.2.3")],
            vec![atom("=app-misc/foo-1.2.3")],
        ),
        (vec![atom("=sys-libs/glibc-2.38[p]")], vec![]),
        (
            vec![atom("=app-misc/foo-1.2.3"), atom("=app-misc/bar-1.2.3")],
            vec![atom("=app-misc/foo-1.2.3"), atom("=app-misc/bar-1.2.3")],
        ),
    ] {
        let mut input = input;
        assert_eq!(
            is_libc_atom(&input[0], &complex),
            input[0].cp() == "sys-libs/glibc"
        );
        strip_libc_deps(&mut input, &complex);
        assert_eq!(input, expected);
    }

    let mut non_realized = vec![atom(">=sys-libs/glibc-2.38-r7")];
    strip_libc_deps(&mut non_realized, &[atom("sys-libs/glibc:2.2=")]);
    assert!(non_realized.is_empty());
}

#[test]
fn overlap_dnf_matches_all_upstream_and_duplicate_cases() {
    // research/portage/lib/portage/tests/dep/test_overlap_dnf.py
    for (input, expected) in [
        (
            "|| ( cat/A cat/B ) cat/E || ( cat/C cat/D )",
            "|| ( cat/A cat/B ) cat/E || ( cat/C cat/D )",
        ),
        (
            "|| ( cat/A cat/B ) cat/D || ( cat/B cat/C )",
            "cat/D || ( ( cat/A cat/B ) ( cat/A cat/C ) ( cat/B cat/B ) ( cat/B cat/C ) )",
        ),
        (
            "|| ( cat/A cat/B ) || ( cat/C cat/D ) || ( ( cat/B cat/E ) cat/F )",
            "|| ( ( cat/A cat/B cat/E ) ( cat/A cat/F ) ( cat/B cat/B cat/E ) ( cat/B cat/F ) ) || ( cat/C cat/D )",
        ),
        (
            "|| ( cat/A cat/B ) || ( cat/A cat/B )",
            "|| ( cat/A cat/B )",
        ),
        (
            "|| ( cat/A cat/B ) cat/E || ( cat/C cat/D ) || ( cat/A cat/B )",
            "cat/E || ( cat/A cat/B ) || ( cat/C cat/D )",
        ),
        (
            "|| ( cat/A cat/B ) cat/D || ( cat/B cat/C ) || ( cat/A cat/B )",
            "cat/D || ( ( cat/A cat/B ) ( cat/A cat/C ) ( cat/B cat/B ) ( cat/B cat/C ) )",
        ),
        (
            "|| ( cat/A cat/B ) || ( cat/C cat/D ) || ( ( cat/B cat/E ) cat/F ) || ( cat/A cat/B )",
            "|| ( ( cat/A cat/B cat/E ) ( cat/A cat/F ) ( cat/B cat/B cat/E ) ( cat/B cat/F ) ) || ( cat/C cat/D )",
        ),
    ] {
        assert_eq!(overlap_dnf(&reduced(input)).unwrap(), reduced(expected));
    }
}

#[test]
fn soname_atoms_round_trip_through_python_compatible_pickle_tuples() {
    // Source: research/portage/lib/portage/tests/dep/test_soname_atom_pickle.py
    // Python's custom-class and ForkExecutor pickling remain Python-only. The
    // interoperable Rust boundary is the same immutable two-string value.
    let original = BTreeSet::from([SonameAtom::new("x86_64", "libc.so.6")]);
    let encoded = original
        .iter()
        .map(SonameAtom::to_portable_pickle)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        serde_pickle::value_from_slice(&encoded[0], serde_pickle::DeOptions::new()).unwrap(),
        serde_pickle::Value::Tuple(vec![
            serde_pickle::Value::String("x86_64".to_string()),
            serde_pickle::Value::String("libc.so.6".to_string()),
        ])
    );
    let decoded = encoded
        .iter()
        .map(|value| SonameAtom::from_portable_pickle(value))
        .collect::<Result<BTreeSet<_>, _>>()
        .unwrap();
    assert_eq!(decoded, original);
    assert!(SonameAtom::from_portable_pickle(b"not a pickle").is_err());
    assert!(SonameAtom::from_portable_pickle(&vec![0; 16 * 1024 + 1]).is_err());
}

#[test]
fn cpvequal_matches_all_upstream_standalone_cases() {
    // research/portage/lib/portage/tests/dep/test_standalone.py
    for (left, right, expected) in [
        ("sys-apps/portage-2.1", "sys-apps/portage-2.1", true),
        ("sys-apps/portage-2.1", "sys-apps/portage-2.0", false),
        ("sys-apps/portage-2.1", "sys-apps/portage-2.1-r1", false),
        ("sys-apps/portage-2.1-r1", "sys-apps/portage-2.1", false),
        ("sys-apps/portage-2.1_alpha3", "sys-apps/portage-2.1", false),
        (
            "sys-apps/portage-2.1_alpha3_p6",
            "sys-apps/portage-2.1_alpha3",
            false,
        ),
        ("sys-apps/portage-2.1", "sys-apps/X-2.1", false),
        ("sys-apps/portage-2.1", "portage-2.1", false),
    ] {
        assert_eq!(cpvequal(left, right).unwrap(), expected);
    }
    for invalid in ["sys-apps/portage", "sys-apps/portage-2.1-6"] {
        assert!(cpvequal(invalid, invalid).is_err(), "{invalid}");
    }
}
