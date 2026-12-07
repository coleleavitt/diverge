//! Resolver backtracking ports from upstream Portage.
//!
//! References:
//! - `research/portage/lib/portage/tests/resolver/test_circular_choices.py`
//! - `research/portage/lib/portage/tests/resolver/test_or_downgrade_installed.py`
//! - `research/portage/lib/portage/tests/resolver/test_or_upgrade_installed.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_conflict_update.py`
//! - `research/portage/lib/portage/tests/resolver/test_solve_non_slot_operator_slot_conflicts.py`

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg, pkg_slot};

fn pkg_use(iuse: &[&str], enabled: &[&str], deps: &[(&str, &str)]) -> PackageMetadata {
    let mut metadata = pkg(deps);
    metadata.iuse = iuse.iter().map(|flag| (*flag).to_string()).collect();
    metadata.use_enabled = enabled.iter().map(|flag| (*flag).to_string()).collect();
    metadata
}

#[test]
fn circular_or_choice_uses_the_non_circular_provider() {
    let available = db(&[
        (
            "dev-lang/gwydion-dylan-2.4.0",
            pkg(&[(
                "DEPEND",
                "|| ( dev-lang/gwydion-dylan dev-lang/gwydion-dylan-bin )",
            )]),
        ),
        ("dev-lang/gwydion-dylan-bin-2.4.0", pkg(&[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["dev-lang/gwydion-dylan"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-lang/gwydion-dylan-bin-2.4.0",
            "dev-lang/gwydion-dylan-2.4.0",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn indirect_circular_or_choice_uses_the_binary_provider() {
    let available = db(&[
        (
            "dev-python/pypy-7.3.0",
            pkg_slot(
                "0/73",
                &[(
                    "DEPEND",
                    "|| ( dev-python/pypy-exe dev-python/pypy-exe-bin )",
                )],
            ),
        ),
        (
            "dev-python/pypy-exe-7.3.0",
            pkg_use(
                &["low-memory"],
                &[],
                &[("BDEPEND", "!low-memory? ( dev-python/pypy )")],
            ),
        ),
        ("dev-python/pypy-exe-bin-7.3.0", pkg_slot("7.3.0", &[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["dev-python/pypy"]);

    assert_eq!(
        outcome.mergelist,
        ["dev-python/pypy-exe-bin-7.3.0", "dev-python/pypy-7.3.0"]
    );
    assert_eq!(outcome.error, None);
}

fn glibc_or_fixture() -> (PackageDb, PackageDb) {
    let available = db(&[
        (
            "net-misc/foo-1",
            pkg(&[("RDEPEND", "|| ( sys-libs/glibc[rpc(-)] net-libs/libtirpc )")]),
        ),
        ("net-libs/libtirpc-1", pkg(&[])),
        ("sys-libs/glibc-2.26", pkg_use(&[], &[], &[])),
        ("sys-libs/glibc-2.24", pkg_use(&["rpc"], &["rpc"], &[])),
    ]);
    let installed = db(&[("sys-libs/glibc-2.26", pkg_use(&[], &[], &[]))]);
    (available, installed)
}

#[test]
fn or_choice_avoids_downgrading_an_unmasked_installed_package() {
    let (available, installed) = glibc_or_fixture();

    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["net-misc/foo"]);

    assert_eq!(outcome.mergelist, ["net-libs/libtirpc-1", "net-misc/foo-1"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn or_choice_allows_downgrading_a_masked_installed_package() {
    let (available, installed) = glibc_or_fixture();
    let params = ResolveParams::default().with_masks([">=sys-libs/glibc-2.26"]);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["net-misc/foo"]);

    assert_eq!(outcome.mergelist, ["sys-libs/glibc-2.24", "net-misc/foo-1"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn or_choice_retries_when_a_target_upgrade_invalidates_the_installed_branch() {
    let (available, _) = glibc_or_fixture();
    let installed = db(&[("sys-libs/glibc-2.24", pkg_use(&["rpc"], &["rpc"], &[]))]);
    let params = ResolveParams::default().with_update(true).with_deep(true);

    let outcome =
        Resolver::new(&available, &installed, params).resolve(&["net-misc/foo", "sys-libs/glibc"]);

    assert_eq!(
        outcome.mergelist,
        [
            "net-libs/libtirpc-1",
            "sys-libs/glibc-2.26",
            "net-misc/foo-1",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn slot_conflict_reconsiders_the_parent_version() {
    let available = db(&[
        (
            "app-misc/parent-1",
            pkg(&[("RDEPEND", "=dev-libs/provider-1")]),
        ),
        (
            "app-misc/parent-2",
            pkg(&[("RDEPEND", "=dev-libs/provider-2")]),
        ),
        (
            "app-misc/constraint-1",
            pkg(&[("RDEPEND", "=dev-libs/provider-1")]),
        ),
        ("dev-libs/provider-1", pkg(&[])),
        ("dev-libs/provider-2", pkg(&[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/constraint", "app-misc/parent"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/provider-1",
            "app-misc/constraint-1",
            "app-misc/parent-1",
        ]
    );
    assert_eq!(outcome.error, None);

    // Ready packages keep the arguments' order (`_serialize_tasks` lists
    // `digraph.leaf_nodes` in insertion order), checked against emerge.
    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/parent", "app-misc/constraint"]);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/provider-1",
            "app-misc/parent-1",
            "app-misc/constraint-1",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn slot_conflict_update_rebuilds_the_slot_operator_parent() {
    let available = db(&[
        (
            "dev-cpp/libcmis-0.3.1",
            pkg(&[("RDEPEND", "dev-libs/boost:=")]),
        ),
        (
            "dev-libs/boost-1.53.0",
            pkg_slot("0/1.53", &[("RDEPEND", "=dev-util/boost-build-1.53.0")]),
        ),
        (
            "dev-libs/boost-1.52.0",
            pkg_slot("0/1.52", &[("RDEPEND", "=dev-util/boost-build-1.52.0")]),
        ),
        ("dev-util/boost-build-1.53.0", pkg(&[])),
        ("dev-util/boost-build-1.52.0", pkg(&[])),
    ]);
    let installed = db(&[
        (
            "dev-cpp/libcmis-0.3.1",
            pkg(&[("RDEPEND", "dev-libs/boost:0/1.52=")]),
        ),
        (
            "dev-libs/boost-1.52.0",
            pkg_slot("0/1.52", &[("RDEPEND", "=dev-util/boost-build-1.52.0")]),
        ),
        ("dev-util/boost-build-1.52.0", pkg(&[])),
    ]);
    let params = ResolveParams::default().with_update(true).with_deep(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/boost"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-util/boost-build-1.53.0",
            "dev-libs/boost-1.53.0",
            "dev-cpp/libcmis-0.3.1",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn non_slot_operator_conflict_keeps_the_world_parent_update() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg_slot("0/1", &[("PDEPEND", "app-misc/B")]),
        ),
        (
            "app-misc/A-2",
            pkg_slot("0/2", &[("PDEPEND", "app-misc/B")]),
        ),
        ("app-misc/B-0", pkg(&[("RDEPEND", "app-misc/A:=")])),
    ]);
    let installed = db(&[
        (
            "app-misc/A-1",
            pkg_slot("0/1", &[("PDEPEND", "app-misc/B")]),
        ),
        ("app-misc/B-0", pkg(&[("RDEPEND", "app-misc/A:0/1=")])),
    ]);
    let params = ResolveParams::default().with_update(true).with_deep(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);

    assert_eq!(outcome.mergelist, ["app-misc/A-2", "app-misc/B-0"]);
    assert_eq!(outcome.error, None);
}
