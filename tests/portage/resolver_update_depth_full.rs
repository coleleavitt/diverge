//! Resolver update/depth ports from upstream Portage.
//!
//! References:
//! - `research/portage/lib/portage/tests/resolver/test_depth.py`
//! - `research/portage/lib/portage/tests/resolver/test_update.py`
//! - `research/portage/lib/portage/tests/resolver/test_unnecessary_slot_upgrade.py`
//! - `research/portage/lib/portage/tests/resolver/test_circular_choices_rust.py`

use diverge::dbapi::PackageDb;
use diverge::depgraph::{ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg, pkg_slot};

fn depth_fixture() -> (PackageDb, PackageDb) {
    let available = db(&[
        ("dev-libs/A-2", pkg(&[("RDEPEND", "dev-libs/B")])),
        ("dev-libs/B-2", pkg(&[("RDEPEND", "dev-libs/C")])),
        ("dev-libs/C-2", pkg(&[])),
    ]);
    let installed = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/C")])),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    (available, installed)
}

#[test]
fn numeric_depth_limits_installed_dependency_updates() {
    let (available, installed) = depth_fixture();
    for (depth, expected) in [
        (0, vec!["dev-libs/A-2"]),
        (1, vec!["dev-libs/B-2", "dev-libs/A-2"]),
        (2, vec!["dev-libs/C-2", "dev-libs/B-2", "dev-libs/A-2"]),
    ] {
        let params = ResolveParams::default().with_update(true).with_depth(depth);
        let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/A"]);
        assert_eq!(outcome.error, None, "depth {depth}");
        assert_eq!(outcome.mergelist, expected, "depth {depth}");
    }

    let params = ResolveParams::default().with_update(true).with_deep(true);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/A"]);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/C-2", "dev-libs/B-2", "dev-libs/A-2"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn a_shallower_second_path_reexpands_selected_dependencies() {
    let available = db(&[
        (
            "app-misc/root-1",
            pkg(&[("RDEPEND", "app-misc/indirect app-misc/shared")]),
        ),
        (
            "app-misc/indirect-1",
            pkg(&[("RDEPEND", "app-misc/shared")]),
        ),
        ("app-misc/shared-1", pkg(&[("RDEPEND", "dev-libs/leaf")])),
        ("dev-libs/leaf-2", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/leaf-1", pkg(&[]))]);
    let params = ResolveParams::default().with_update(true).with_depth(2);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/root"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/leaf-2",
            "app-misc/shared-1",
            "app-misc/indirect-1",
            "app-misc/root-1",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn deep_without_update_traverses_but_keeps_installed_dependencies() {
    let (available, installed) = depth_fixture();
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_depth(2),
    )
    .resolve(&["dev-libs/A"]);

    assert_eq!(outcome.mergelist, ["dev-libs/A-2"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn selective_deep_keeps_an_unchanged_installed_graph() {
    let (available, installed) = depth_fixture();
    let params = ResolveParams::default()
        .with_selective(true)
        .with_deep(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/A"]);

    assert!(outcome.mergelist.is_empty());
    assert_eq!(outcome.error, None);
}

#[test]
fn emptytree_rebuilds_the_complete_dependency_tree() {
    let (available, installed) = depth_fixture();
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_emptytree(true),
    )
    .resolve(&["dev-libs/A"]);

    assert_eq!(
        outcome.mergelist,
        ["dev-libs/C-2", "dev-libs/B-2", "dev-libs/A-2"]
    );
    assert_eq!(outcome.error, None);
}

fn virtual_depth_fixture() -> (PackageDb, PackageDb) {
    let available = db(&[
        (
            "dev-java/ant-core-1.8",
            pkg(&[("DEPEND", ">=virtual/jdk-1.4")]),
        ),
        (
            "virtual/jdk-1.5.0-r1",
            pkg_slot("1.5", &[("RDEPEND", "dev-java/gcj-jdk")]),
        ),
        ("dev-java/gcj-jdk-4.5-r1", pkg(&[])),
    ]);
    let installed = db(&[
        (
            "virtual/jdk-1.5.0",
            pkg_slot("1.5", &[("RDEPEND", "dev-java/gcj-jdk")]),
        ),
        ("dev-java/gcj-jdk-4.5", pkg(&[])),
    ]);
    (available, installed)
}

#[test]
fn virtuals_and_their_provider_share_one_traversal_depth() {
    let (available, installed) = virtual_depth_fixture();
    let params = ResolveParams::default().with_update(true).with_depth(1);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-java/ant-core"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-java/gcj-jdk-4.5-r1",
            "virtual/jdk-1.5.0-r1",
            "dev-java/ant-core-1.8",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn depth_zero_does_not_update_a_transitive_virtual() {
    let (available, installed) = virtual_depth_fixture();
    let params = ResolveParams::default().with_update(true).with_depth(0);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-java/ant-core"]);

    assert_eq!(outcome.mergelist, ["dev-java/ant-core-1.8"]);
    assert_eq!(outcome.error, None);
}

fn missing_virtual_provider_fixture() -> (PackageDb, PackageDb) {
    let available = db(&[
        ("sys-fs/udev-164", pkg(&[("RDEPEND", "virtual/libusb:0")])),
        (
            "virtual/libusb-0",
            pkg_slot("0", &[("RDEPEND", "dev-libs/libusb")]),
        ),
        ("dev-libs/libusb-0.1.13", pkg(&[])),
    ]);
    let installed = db(&[(
        "virtual/libusb-0",
        pkg_slot("0", &[("RDEPEND", "dev-libs/libusb")]),
    )]);
    (available, installed)
}

#[test]
fn a_new_target_follows_an_installed_virtual_even_at_depth_zero() {
    let (available, installed) = missing_virtual_provider_fixture();
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_depth(0),
    )
    .resolve(&["sys-fs/udev"]);

    assert_eq!(
        outcome.mergelist,
        ["dev-libs/libusb-0.1.13", "sys-fs/udev-164"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn a_selective_virtual_target_respects_depth_zero() {
    let (available, installed) = missing_virtual_provider_fixture();
    let params = ResolveParams::default().with_selective(true).with_depth(0);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["virtual/libusb:0"]);

    assert!(outcome.mergelist.is_empty());
    assert_eq!(outcome.error, None);
}

#[test]
fn nodeps_overrides_depth_and_emptytree() {
    let (available, installed) = missing_virtual_provider_fixture();
    for mut params in [
        ResolveParams::default().with_deep(true),
        ResolveParams::default().with_emptytree(true),
    ] {
        params.dep_keys.clear();
        let outcome = Resolver::new(&available, &installed, params).resolve(&["sys-fs/udev"]);
        assert_eq!(outcome.mergelist, ["sys-fs/udev-164"]);
        assert_eq!(outcome.error, None);
    }
}

#[test]
fn emptytree_includes_the_virtual_package_and_provider() {
    let (available, installed) = missing_virtual_provider_fixture();
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_emptytree(true),
    )
    .resolve(&["sys-fs/udev"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/libusb-0.1.13",
            "virtual/libusb-0",
            "sys-fs/udev-164",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn update_refreshes_all_installed_slots_in_stable_order() {
    let available = db(&[
        ("virtual/jre-1.5.0-r1", pkg_slot("1.5", &[])),
        ("virtual/jre-1.6.0-r1", pkg_slot("1.6", &[])),
    ]);
    let installed = db(&[
        ("virtual/jre-1.5.0", pkg_slot("1.5", &[])),
        ("virtual/jre-1.6.0", pkg_slot("1.6", &[])),
    ]);
    let params = ResolveParams::default().with_update(true);

    let outcome = Resolver::new(&available, &installed, params.clone())
        .resolve(&["virtual/jre:1.5", "virtual/jre:1.6"]);
    assert_eq!(
        outcome.mergelist,
        ["virtual/jre-1.5.0-r1", "virtual/jre-1.6.0-r1"]
    );
    assert_eq!(outcome.error, None);

    // The argument's best match comes first, then the other installed slot
    // (the digraph insertion order emerge serializes ready packages in).
    let outcome = Resolver::new(&available, &installed, params.clone()).resolve(&["virtual/jre"]);
    assert_eq!(
        outcome.mergelist,
        ["virtual/jre-1.6.0-r1", "virtual/jre-1.5.0-r1"]
    );
    assert_eq!(outcome.error, None);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["virtual/jre:1.5"]);
    assert_eq!(outcome.mergelist, ["virtual/jre-1.5.0-r1"]);
    assert_eq!(outcome.error, None);
}

fn update_if_installed_fixture() -> (PackageDb, PackageDb) {
    let installed = db(&[
        ("dev-lang/ghc-4", pkg(&[])),
        ("dev-libs/larryware-3", pkg(&[])),
        ("dev-libs/larryware-ng-3", pkg(&[])),
        ("virtual/libc-1", pkg(&[])),
    ]);
    let available = db(&[
        ("app-misc/cowsay-10", pkg(&[])),
        ("dev-lang/ghc-4", pkg(&[])),
        ("dev-lang/ghc-5", pkg(&[])),
        ("dev-libs/larryware-3", pkg(&[])),
        ("dev-libs/larryware-4", pkg(&[])),
        ("dev-libs/larryware-ng-3", pkg(&[])),
        (
            "dev-libs/larryware-ng-4",
            pkg(&[("RDEPEND", ">=net-libs/moo-1")]),
        ),
        ("net-libs/moo-1", pkg(&[])),
        ("virtual/libc-1", pkg(&[])),
    ]);
    (available, installed)
}

#[test]
fn update_if_installed_only_updates_requested_installed_targets() {
    let (available, installed) = update_if_installed_fixture();
    let params = ResolveParams::default().with_update_if_installed(true);
    let cases: &[(&[&str], &[&str])] = &[
        (&["dev-lang/ghc"], &["dev-lang/ghc-5"]),
        (&["dev-lang/ghc", "virtual/libc"], &["dev-lang/ghc-5"]),
        (&["virtual/libc"], &[]),
        (&["app-misc/cowsay"], &[]),
        (
            &["app-misc/cowsay", "dev-libs/larryware"],
            &["dev-libs/larryware-4"],
        ),
        (
            &["dev-libs/larryware-ng"],
            &["net-libs/moo-1", "dev-libs/larryware-ng-4"],
        ),
    ];

    for (targets, expected) in cases {
        let outcome = Resolver::new(&available, &installed, params.clone()).resolve(targets);
        assert_eq!(outcome.error, None, "targets {targets:?}");
        assert_eq!(outcome.mergelist, *expected, "targets {targets:?}");
    }

    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_update(true),
    )
    .resolve(&["app-misc/cowsay"]);
    assert_eq!(outcome.mergelist, ["app-misc/cowsay-10"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn repeated_slot_choices_use_one_deterministic_provider() {
    let available = db(&[
        (
            "app-misc/a-1",
            pkg(&[(
                "RDEPEND",
                "|| ( dev-lang/python:3.10 dev-lang/python:3.9 ) || ( dev-lang/python:3.10 dev-lang/python:3.9 )",
            )]),
        ),
        ("dev-lang/python-3.9", pkg_slot("3.9", &[])),
        ("dev-lang/python-3.10", pkg_slot("3.10", &[])),
    ]);
    let installed = db(&[("dev-lang/python-3.9", pkg_slot("3.9", &[]))]);

    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/a"]);

    assert_eq!(outcome.mergelist, ["dev-lang/python-3.10", "app-misc/a-1"]);
    assert_eq!(outcome.error, None);
}

fn circular_rust_fixture() -> (PackageDb, PackageDb) {
    let available = db(&[
        (
            "dev-lang/rust-1.47.0-r2",
            pkg_slot(
                "stable/1.47",
                &[(
                    "BDEPEND",
                    "|| ( =dev-lang/rust-1.46* =dev-lang/rust-bin-1.46* =dev-lang/rust-1.47* =dev-lang/rust-bin-1.47* )",
                )],
            ),
        ),
        (
            "dev-lang/rust-1.46.0",
            pkg_slot(
                "stable/1.46",
                &[(
                    "BDEPEND",
                    "|| ( =dev-lang/rust-1.45* =dev-lang/rust-bin-1.45* =dev-lang/rust-1.46* =dev-lang/rust-bin-1.46* )",
                )],
            ),
        ),
        ("dev-lang/rust-bin-1.47.0", pkg(&[])),
        ("dev-lang/rust-bin-1.46.0", pkg(&[])),
    ]);
    let installed = db(&[(
        "dev-lang/rust-1.46.0",
        pkg_slot(
            "stable/1.46",
            &[(
                "BDEPEND",
                "|| ( =dev-lang/rust-1.45* =dev-lang/rust-bin-1.45* =dev-lang/rust-1.46* =dev-lang/rust-bin-1.46* )",
            )],
        ),
    )]);
    (available, installed)
}

#[test]
fn circular_rust_choices_are_stable_with_and_without_update() {
    let (available, installed) = circular_rust_fixture();
    let cases = [
        (
            "=dev-lang/rust-1.46*",
            ResolveParams::default(),
            vec!["dev-lang/rust-1.46.0"],
        ),
        (
            "=dev-lang/rust-1.46*",
            ResolveParams::default().with_update(true),
            vec![],
        ),
        (
            "=dev-lang/rust-1.46*",
            ResolveParams::default().with_update(true).with_deep(true),
            vec![],
        ),
        (
            "dev-lang/rust",
            ResolveParams::default(),
            vec!["dev-lang/rust-1.47.0-r2"],
        ),
        (
            "dev-lang/rust",
            ResolveParams::default().with_update(true),
            vec!["dev-lang/rust-1.47.0-r2"],
        ),
        (
            "dev-lang/rust",
            ResolveParams::default().with_update(true).with_deep(true),
            vec!["dev-lang/rust-1.47.0-r2"],
        ),
    ];

    for (target, params, expected) in cases {
        let outcome = Resolver::new(&available, &installed, params).resolve(&[target]);
        assert_eq!(outcome.error, None, "target {target}");
        assert_eq!(outcome.mergelist, expected, "target {target}");
    }
}
