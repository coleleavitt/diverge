//! Slot-conflict and slot-change resolver parity ports.
//!
//! References:
//! - `research/portage/lib/portage/tests/resolver/test_regular_slot_change_without_revbump.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_abi_downgrade.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_change_without_revbump.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_collisions.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_conflict_blocked_prune.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_conflict_force_rebuild.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_conflict_mask_update.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_conflict_rebuild.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_conflict_unsatisfied_deep_deps.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_conflict_update_virt.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_autounmask.py`

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{ResolveFailure, ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg, pkg_slot, playground_resolve};

fn unstable(mut metadata: PackageMetadata) -> PackageMetadata {
    metadata.keywords = vec!["~x86".to_string()];
    metadata
}

#[test]
fn regular_slot_change_without_revbump_replaces_the_installed_provider() {
    let available = db(&[
        ("dev-libs/boost-1.52.0", pkg_slot("0", &[])),
        (
            "app-office/libreoffice-4.0.0.2",
            pkg(&[("RDEPEND", ">=dev-libs/boost-1.46:=")]),
        ),
    ]);
    let installed = db(&[("dev-libs/boost-1.52.0", pkg_slot("1.52", &[]))]);

    let outcome = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["app-office/libreoffice"]);

    assert_eq!(
        outcome.mergelist,
        ["dev-libs/boost-1.52.0", "app-office/libreoffice-4.0.0.2"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn slot_abi_downgrade_rebuilds_the_recorded_consumer() {
    let available = db(&[
        ("dev-libs/icu-4.8", pkg_slot("0/48", &[])),
        (
            "dev-libs/libxml2-2.7.8",
            pkg(&[("RDEPEND", "dev-libs/icu:=")]),
        ),
    ]);
    let installed = db(&[
        ("dev-libs/icu-49", pkg_slot("0/49", &[])),
        (
            "dev-libs/libxml2-2.7.8",
            pkg(&[("RDEPEND", "dev-libs/icu:0/49=")]),
        ),
    ]);

    let outcome =
    // test_slot_abi_downgrade.py's world: `_complete_graph` reaches the consumer.
        Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_protected_atoms(["dev-libs/libxml2"]).with_argument_atoms([diverge::atom::Atom::parse("dev-libs/icu").unwrap()]),
    ).resolve(&["dev-libs/icu"]);

    assert_eq!(
        outcome.mergelist,
        ["dev-libs/icu-4.8", "dev-libs/libxml2-2.7.8"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn selecting_an_independent_slot_does_not_rebuild_other_slot_consumers() {
    let available = db(&[
        ("dev-libs/glib-1.2.10", pkg_slot("1", &[])),
        ("dev-libs/glib-2.30.2", pkg_slot("2/2.30", &[])),
        (
            "dev-libs/dbus-glib-0.98",
            pkg(&[("RDEPEND", "dev-libs/glib:1=")]),
        ),
    ]);
    let installed = db(&[
        ("dev-libs/glib-1.2.10", pkg_slot("1", &[])),
        (
            "dev-libs/dbus-glib-0.98",
            pkg(&[("RDEPEND", "dev-libs/glib:1/1=")]),
        ),
    ]);

    let outcome = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["=dev-libs/glib-2.30.2"]);

    assert_eq!(outcome.mergelist, ["dev-libs/glib-2.30.2"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn same_cpv_subslot_change_rebuilds_the_target_parent() {
    let available = db(&[
        ("app-arch/libarchive-3.1.1", pkg_slot("0/13", &[])),
        (
            "kde-base/ark-4.10.0",
            pkg(&[("RDEPEND", "app-arch/libarchive:=")]),
        ),
    ]);
    let installed = db(&[
        ("app-arch/libarchive-3.1.1", pkg_slot("0", &[])),
        (
            "kde-base/ark-4.10.0",
            pkg(&[("RDEPEND", "app-arch/libarchive:0/0=")]),
        ),
    ]);

    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["kde-base/ark"]);

    assert_eq!(
        outcome.mergelist,
        ["app-arch/libarchive-3.1.1", "kde-base/ark-4.10.0"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn incompatible_same_slot_constraints_fail_deterministically() {
    let available = db(&[
        ("app-misc/Z-1", pkg(&[])),
        ("app-misc/Z-2", pkg(&[])),
        ("app-misc/X-1", pkg(&[("RDEPEND", "=app-misc/Z-2")])),
        ("app-misc/Y-1", pkg(&[("RDEPEND", "=app-misc/Z-1")])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/X", "app-misc/Y"]);

    // `_resolve` fails on the unsolved slot conflict
    // (`_package_tracker.slot_conflicts()`); `_show_slot_collision_notice`
    // names app-misc/Z:0 from the outcome's conflict graph.
    assert_eq!(outcome.error, Some(ResolveFailure::SlotConflict));
}

#[test]
fn blocked_downgrade_prunes_only_the_invalid_rebuild_branch() {
    let available = db(&[
        (
            "x11-base/xwayland-23.1.1",
            pkg(&[("RDEPEND", "dev-libs/openssl:=")]),
        ),
        (
            "dev-util/rustup-1.25.2",
            unstable(pkg(&[("RDEPEND", "dev-libs/openssl:0=")])),
        ),
        ("dev-libs/openssl-1.1.1u", pkg_slot("0/1.1", &[])),
        ("dev-libs/openssl-3.1.1", unstable(pkg_slot("0/3", &[]))),
    ]);
    let installed = db(&[
        (
            "x11-base/xwayland-23.1.1",
            pkg(&[("RDEPEND", "dev-libs/openssl:0/3=")]),
        ),
        (
            "dev-util/rustup-1.25.2",
            unstable(pkg(&[("RDEPEND", "dev-libs/openssl:0/3=")])),
        ),
        ("dev-libs/openssl-3.1.1", unstable(pkg_slot("0/3", &[]))),
    ]);
    // test_slot_conflict_blocked_prune.py resolves @world through
    // `_backtrack_depgraph`: the trigger-reinstalls restart (1), then the
    // openssl slot conflict's `_feedback_slot_conflict` node masking
    // openssl-1.1.1u (2), as emerge 3.0.83 does (backtrack: 2/20).
    let outcome = playground_resolve(
        available,
        installed,
        &["x11-base/xwayland", "dev-util/rustup"],
        &["--update", "--deep", "@world"],
    );

    assert_eq!(outcome.mergelist, ["x11-base/xwayland-23.1.1"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn recorded_slot_operator_consumers_are_all_forced_rebuilds() {
    let available = db(&[
        ("app-misc/A-1", pkg_slot("0/1", &[])),
        ("app-misc/A-2", pkg_slot("0/2", &[])),
        ("app-misc/B-0", pkg(&[("RDEPEND", "app-misc/A:=")])),
        ("app-misc/C-0", pkg(&[("RDEPEND", "app-misc/A")])),
    ]);
    let installed = db(&[
        ("app-misc/A-1", pkg_slot("0/1", &[])),
        ("app-misc/B-0", pkg(&[("RDEPEND", "app-misc/A:0/1=")])),
        ("app-misc/C-0", pkg(&[("RDEPEND", "app-misc/A:0/1=")])),
    ]);

    let outcome =
    // test_slot_conflict_force_rebuild.py's world: `_complete_graph` reaches the consumers.
        Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_protected_atoms(["app-misc/B", "app-misc/C"]).with_argument_atoms([diverge::atom::Atom::parse("app-misc/A").unwrap()]),
    ).resolve(&["app-misc/A"]);

    assert_eq!(
        outcome.mergelist,
        ["app-misc/A-2", "app-misc/B-0", "app-misc/C-0"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn forced_rebuild_stays_in_the_installed_consumer_slot() {
    let available = db(&[
        ("dev-libs/provider-1", pkg_slot("0/1", &[])),
        ("dev-libs/provider-2", pkg_slot("0/2", &[])),
        (
            "app-misc/consumer-1",
            pkg_slot("1", &[("RDEPEND", "dev-libs/provider:=")]),
        ),
        (
            "app-misc/consumer-2",
            pkg_slot("2", &[("RDEPEND", "dev-libs/provider:=")]),
        ),
    ]);
    let installed = db(&[
        ("dev-libs/provider-1", pkg_slot("0/1", &[])),
        (
            "app-misc/consumer-1",
            pkg_slot("1", &[("RDEPEND", "dev-libs/provider:0/1=")]),
        ),
    ]);

    // In @world, so `_complete_graph` reaches the installed consumer (without it emerge 3.0.83 merges provider-2 alone).
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_protected_atoms(["app-misc/consumer"])
            .with_argument_atoms([diverge::atom::Atom::parse("dev-libs/provider").unwrap()]),
    )
    .resolve(&["dev-libs/provider"]);

    assert_eq!(
        outcome.mergelist,
        ["dev-libs/provider-2", "app-misc/consumer-1"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn slot_conflict_retries_the_highest_parent_before_masking_the_provider() {
    let available = db(&[
        (
            "dev-libs/A-1",
            pkg(&[("DEPEND", "=dev-libs/C-1 dev-libs/B")]),
        ),
        ("dev-libs/B-1", pkg(&[("DEPEND", "=dev-libs/C-1")])),
        ("dev-libs/B-2", pkg(&[("DEPEND", "=dev-libs/C-2")])),
        ("dev-libs/C-1", pkg(&[])),
        ("dev-libs/C-2", pkg(&[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["dev-libs/A"]);

    assert_eq!(
        outcome.mergelist,
        ["dev-libs/C-1", "dev-libs/B-1", "dev-libs/A-1"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn changed_child_rebuilds_parent_even_when_its_ebuild_dropped_slot_operator() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("DEPEND", "app-misc/B"), ("RDEPEND", "app-misc/B")]),
        ),
        ("app-misc/B-1", pkg_slot("0/1", &[])),
        ("app-misc/B-2", pkg_slot("0/2", &[])),
    ]);
    let installed = db(&[
        (
            "app-misc/A-1",
            pkg(&[
                ("DEPEND", "app-misc/B:0/1="),
                ("RDEPEND", "app-misc/B:0/1="),
            ]),
        ),
        ("app-misc/B-1", pkg_slot("0/1", &[])),
    ]);

    let outcome =
    // In @world, so `_complete_graph` reaches the installed parent.
        Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_protected_atoms(["app-misc/A"]).with_argument_atoms([diverge::atom::Atom::parse("app-misc/B").unwrap()]),
    ).resolve(&["app-misc/B"]);

    assert_eq!(outcome.mergelist, ["app-misc/B-2", "app-misc/A-1"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn complete_graph_ignores_unrelated_preexisting_deep_breakage() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[])),
        ("dev-libs/A-2", unstable(pkg(&[]))),
        ("dev-libs/B-1", pkg(&[("DEPEND", "dev-libs/A")])),
        ("dev-libs/C-1", pkg(&[("DEPEND", ">=dev-libs/A-2")])),
        ("dev-libs/D-1", pkg(&[("DEPEND", "dev-libs/A")])),
    ]);
    let installed = db(&[(
        "dev-libs/broken-1",
        pkg(&[("RDEPEND", "dev-libs/A dev-libs/initially-unsatisfied")]),
    )]);
    let params = ResolveParams::default()
        .with_autounmask(true)
        .with_complete_graph(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&[
        "dev-libs/B",
        "dev-libs/C",
        "dev-libs/D",
    ]);

    assert_eq!(outcome.error, Some(ResolveFailure::AutounmaskRequired));
    assert_eq!(outcome.unstable_keywords, ["dev-libs/A-2"]);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/A-2",
            "dev-libs/B-1",
            "dev-libs/C-1",
            "dev-libs/D-1",
        ]
    );
}

#[test]
fn virtual_subslot_update_rebuilds_the_bound_consumer() {
    let available = db(&[
        ("dev-db/mysql-connector-c-6.1.11-r2", pkg_slot("0/18", &[])),
        ("dev-db/mysql-connector-c-8.0.17-r3", pkg_slot("0/21", &[])),
        (
            "virtual/libmysqlclient-18-r1",
            pkg_slot("0/18", &[("RDEPEND", "dev-db/mysql-connector-c:0/18")]),
        ),
        (
            "virtual/libmysqlclient-21",
            pkg_slot("0/21", &[("RDEPEND", "dev-db/mysql-connector-c:0/21")]),
        ),
        (
            "dev-perl/DBD-mysql-4.44.0",
            pkg(&[("RDEPEND", "virtual/libmysqlclient:=")]),
        ),
    ]);
    let installed = db(&[
        ("dev-db/mysql-connector-c-6.1.11-r2", pkg_slot("0/18", &[])),
        (
            "virtual/libmysqlclient-18-r1",
            pkg_slot("0/18", &[("RDEPEND", "dev-db/mysql-connector-c:0/18")]),
        ),
        (
            "dev-perl/DBD-mysql-4.44.0",
            pkg(&[("RDEPEND", "virtual/libmysqlclient:0/18=")]),
        ),
    ]);
    let params = ResolveParams::default().with_update(true).with_deep(true);

    let outcome = Resolver::new(&available, &installed, params)
        .resolve(&["dev-db/mysql-connector-c", "dev-perl/DBD-mysql"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-db/mysql-connector-c-8.0.17-r3",
            "virtual/libmysqlclient-21",
            "dev-perl/DBD-mysql-4.44.0",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn slot_operator_rebuild_reports_unstable_parent_for_autounmask() {
    let available = db(&[
        ("dev-libs/icu-49", pkg_slot("0/49", &[])),
        ("dev-libs/icu-4.8", pkg_slot("0/48", &[])),
        (
            "dev-libs/libxml2-2.7.8",
            unstable(pkg(&[("RDEPEND", "dev-libs/icu:=")])),
        ),
    ]);
    let installed = db(&[
        ("dev-libs/icu-4.8", pkg_slot("0/48", &[])),
        (
            "dev-libs/libxml2-2.7.8",
            pkg(&[("RDEPEND", "dev-libs/icu:0/48=")]),
        ),
    ]);
    let params = ResolveParams::default().with_autounmask(true);

    // test_slot_operator_autounmask.py's world.
    let outcome = Resolver::new(
        &available,
        &installed,
        params
            .with_protected_atoms(["dev-libs/libxml2"])
            .with_argument_atoms([diverge::atom::Atom::parse("dev-libs/icu").unwrap()]),
    )
    .resolve(&["dev-libs/icu"]);

    assert_eq!(outcome.error, Some(ResolveFailure::AutounmaskRequired));
    assert_eq!(outcome.unstable_keywords, ["dev-libs/libxml2-2.7.8"]);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/icu-49", "dev-libs/libxml2-2.7.8"]
    );
}

#[test]
fn selected_blocker_rejects_a_conflicting_slot_candidate() {
    let available = db(&[
        (
            "app-misc/consumer-1",
            pkg(&[("RDEPEND", "!<dev-libs/provider-2")]),
        ),
        ("dev-libs/provider-1", pkg(&[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/consumer", "dev-libs/provider"]);

    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
}
