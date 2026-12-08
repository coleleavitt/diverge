//! Bounded resolver ports from Portage's SONAME, backtracking, and complete-
//! graph suites.
//!
//! References:
//! - `research/portage/lib/portage/tests/resolver/soname/test_unsatisfiable.py`
//! - `research/portage/lib/portage/tests/resolver/test_backtracking.py`
//! - `research/portage/lib/portage/tests/resolver/test_complete_graph.py`

use std::collections::BTreeMap;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::dep::{SonameAtom, parse_soname_deps};
use diverge::depgraph::{ResolveFailure, ResolveParams, Resolver};

fn package(slot: &str, fields: &[(&str, &str)]) -> PackageMetadata {
    PackageMetadata {
        slot: Some(slot.to_string()),
        keywords: vec!["x86".to_string()],
        deps: fields
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect::<BTreeMap<_, _>>(),
        ..PackageMetadata::default()
    }
}

#[test]
fn soname_atoms_parse_and_match_package_providers() {
    let atoms = parse_soname_deps("x86_32: liba.so.1 libb.so.2 x86_64: libc.so.6")
        .expect("valid SONAME metadata");
    assert_eq!(
        atoms,
        vec![
            SonameAtom::new("x86_32", "liba.so.1"),
            SonameAtom::new("x86_32", "libb.so.2"),
            SonameAtom::new("x86_64", "libc.so.6"),
        ]
    );

    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/a-1",
        package("0", &[("PROVIDES", "x86_32: liba.so.1")]),
    );
    available.insert(
        "dev-libs/a-2",
        package("0", &[("PROVIDES", "x86_32: liba.so.2")]),
    );
    assert_eq!(
        available
            .match_soname(&SonameAtom::new("x86_32", "liba.so.1"))
            .expect("valid provider metadata"),
        ["dev-libs/a-1"]
    );
}

#[test]
fn soname_constraint_backtracks_to_the_matching_package_version() {
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/a-1",
        package("0", &[("PROVIDES", "x86_32: liba.so.1")]),
    );
    available.insert(
        "dev-libs/a-2",
        package("0", &[("PROVIDES", "x86_32: liba.so.2")]),
    );
    available.insert(
        "app-misc/consumer-1",
        package(
            "0",
            &[("RDEPEND", "dev-libs/a"), ("REQUIRES", "x86_32: liba.so.1")],
        ),
    );

    let outcome = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default().with_soname_deps(true),
    )
    .resolve(&["app-misc/consumer"]);

    assert_eq!(outcome.mergelist, ["dev-libs/a-1", "app-misc/consumer-1"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn soname_provider_can_be_selected_without_a_package_atom() {
    let mut available = PackageDb::new();
    available.insert(
        "sys-libs/runtime-1",
        package("0", &[("PROVIDES", "x86_64: libruntime.so.1")]),
    );
    available.insert(
        "app-misc/consumer-1",
        package("0", &[("REQUIRES", "x86_64: libruntime.so.1")]),
    );

    let outcome = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default().with_soname_deps(true),
    )
    .resolve(&["app-misc/consumer"]);

    assert_eq!(
        outcome.mergelist,
        ["sys-libs/runtime-1", "app-misc/consumer-1"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn soname_dependencies_can_be_explicitly_ignored() {
    let mut available = PackageDb::new();
    available.insert(
        "app-misc/consumer-1",
        package("0", &[("REQUIRES", "x86_64: libmissing.so.1")]),
    );

    let ignored = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/consumer"]);
    assert_eq!(ignored.mergelist, ["app-misc/consumer-1"]);
    assert_eq!(ignored.error, None);

    let checked = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default().with_soname_deps(true),
    )
    .resolve(&["app-misc/consumer"]);
    assert_eq!(
        checked.error,
        Some(ResolveFailure::Unsatisfied(
            "x86_64: libmissing.so.1".to_string()
        ))
    );
}

#[test]
fn soname_requirements_are_rechecked_after_later_provider_replacement() {
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/a-1",
        package("0", &[("PROVIDES", "x86_64: liba.so.1")]),
    );
    available.insert(
        "dev-libs/a-2",
        package("0", &[("PROVIDES", "x86_64: liba.so.2")]),
    );
    available.insert(
        "app-misc/old-consumer-1",
        package("0", &[("REQUIRES", "x86_64: liba.so.1")]),
    );
    available.insert(
        "app-misc/new-consumer-1",
        package("0", &[("REQUIRES", "x86_64: liba.so.2")]),
    );

    let mut installed = PackageDb::new();
    installed.insert(
        "dev-libs/a-1",
        package("0", &[("PROVIDES", "x86_64: liba.so.1")]),
    );

    for targets in [
        ["app-misc/old-consumer", "app-misc/new-consumer"],
        ["app-misc/new-consumer", "app-misc/old-consumer"],
    ] {
        let outcome = Resolver::new(
            &available,
            &installed,
            ResolveParams::default().with_soname_deps(true),
        )
        .resolve(&targets);

        // `_resolve` fails on the dev-libs/a:0 slot conflict both consumers
        // leave (`_package_tracker.slot_conflicts()`).
        assert_eq!(
            outcome.error,
            Some(ResolveFailure::SlotConflict),
            "target order must not leave a broken SONAME requirement"
        );
    }
}

#[test]
fn malformed_soname_metadata_fails_closed() {
    let mut available = PackageDb::new();
    available.insert(
        "sys-libs/bad-1",
        package("0", &[("PROVIDES", "libbad.so.1")]),
    );
    available.insert(
        "app-misc/consumer-1",
        package("0", &[("REQUIRES", "x86_64: libmissing.so.1")]),
    );

    let outcome = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default().with_soname_deps(true),
    )
    .resolve(&["app-misc/consumer"]);

    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::InvalidDependency(message))
            if message.contains("sys-libs/bad-1") && message.contains("PROVIDES")
    ));
}

#[test]
fn backtracking_pin_is_scoped_to_the_conflicting_slot() {
    // Slot dependencies need EAPI 1 (Portage Atom.__init__ eapi check);
    // the EAPI 0 default would mask every package that uses them.
    let package = |slot: &str, fields: &[(&str, &str)]| PackageMetadata {
        eapi: Some("1".to_string()),
        ..package(slot, fields)
    };
    let mut available = PackageDb::new();
    available.insert("dev-libs/a-1", package("0", &[]));
    available.insert("dev-libs/a-2", package("0", &[]));
    available.insert("dev-libs/a-10", package("1", &[]));
    available.insert("app-misc/b-1", package("0", &[("RDEPEND", "dev-libs/a:0")]));
    available.insert(
        "app-misc/c-1",
        package("0", &[("RDEPEND", "=dev-libs/a-1:0")]),
    );
    available.insert("app-misc/d-1", package("0", &[("RDEPEND", "dev-libs/a:1")]));

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/b", "app-misc/c", "app-misc/d"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/a-1",
            "dev-libs/a-10",
            "app-misc/b-1",
            "app-misc/c-1",
            "app-misc/d-1",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn complete_graph_rejects_installed_reverse_dependency_breakage() {
    let mut available = PackageDb::new();
    available.insert("sys-libs/x-3", package("0", &[]));

    let mut installed = PackageDb::new();
    installed.insert("sys-libs/x-1", package("0", &[]));
    installed.insert(
        "sys-apps/consumer-1",
        package("0", &[("RDEPEND", "<sys-libs/x-2")]),
    );

    let unchecked = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&[">=sys-libs/x-3"]);
    assert_eq!(unchecked.mergelist, ["sys-libs/x-3"]);
    assert_eq!(unchecked.error, None);

    let checked = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_complete_graph(true),
    )
    .resolve(&[">=sys-libs/x-3"]);
    assert_eq!(
        checked.error,
        Some(ResolveFailure::CompleteGraphBreakage {
            dependent: "sys-apps/consumer-1".to_string(),
            dependency: "<sys-libs/x-2".to_string(),
        })
    );
}

#[test]
fn complete_graph_ignores_preexisting_unsatisfied_installed_dependencies() {
    let mut available = PackageDb::new();
    available.insert("sys-libs/x-3", package("0", &[]));

    let mut installed = PackageDb::new();
    installed.insert("sys-libs/x-1", package("0", &[]));
    installed.insert(
        "sys-apps/consumer-1",
        package("0", &[("RDEPEND", "sys-libs/already-missing")]),
    );

    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_complete_graph(true),
    )
    .resolve(&[">=sys-libs/x-3"]);

    assert_eq!(outcome.mergelist, ["sys-libs/x-3"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn complete_graph_detects_reverse_use_dependency_breakage() {
    let mut available = PackageDb::new();
    let mut selected_x = package("2", &[]);
    selected_x.iuse = vec!["icu".to_string()];
    available.insert("dev-libs/x-1", selected_x);

    let mut installed = PackageDb::new();
    let mut installed_x = package("2", &[]);
    installed_x.iuse = vec!["icu".to_string()];
    installed.insert("dev-libs/x-1", installed_x);
    installed.insert(
        "sys-apps/consumer-1",
        package("0", &[("RDEPEND", "dev-libs/x:2[-icu]")]),
    );

    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_use(["icu"])
            .with_complete_graph(true),
    )
    .resolve(&["dev-libs/x"]);

    assert_eq!(
        outcome.error,
        Some(ResolveFailure::CompleteGraphBreakage {
            dependent: "sys-apps/consumer-1".to_string(),
            dependency: "dev-libs/x:2[-icu]".to_string(),
        })
    );
}

#[test]
fn complete_graph_accepts_a_selected_reverse_dependent_rebuild() {
    let mut available = PackageDb::new();
    available.insert("sys-libs/x-3", package("0", &[]));
    available.insert(
        "sys-apps/consumer-2",
        package("0", &[("RDEPEND", ">=sys-libs/x-3")]),
    );

    let mut installed = PackageDb::new();
    installed.insert("sys-libs/x-1", package("0", &[]));
    installed.insert(
        "sys-apps/consumer-1",
        package("0", &[("RDEPEND", "<sys-libs/x-2")]),
    );

    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_complete_graph(true),
    )
    .resolve(&[">=sys-libs/x-3", "sys-apps/consumer"]);

    assert_eq!(outcome.mergelist, ["sys-libs/x-3", "sys-apps/consumer-2"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn complete_graph_checks_installed_soname_reverse_dependencies() {
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/a-2",
        package("0", &[("PROVIDES", "x86_64: liba.so.2")]),
    );

    let mut installed = PackageDb::new();
    installed.insert(
        "dev-libs/a-1",
        package("0", &[("PROVIDES", "x86_64: liba.so.1")]),
    );
    installed.insert(
        "app-misc/consumer-1",
        package("0", &[("REQUIRES", "x86_64: liba.so.1")]),
    );

    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_soname_deps(true)
            .with_complete_graph(true),
    )
    .resolve(&["dev-libs/a"]);

    assert_eq!(
        outcome.error,
        Some(ResolveFailure::CompleteGraphBreakage {
            dependent: "app-misc/consumer-1".to_string(),
            dependency: "x86_64: liba.so.1".to_string(),
        })
    );
}
