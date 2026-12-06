//! Resolver autounmask and backtracking ports from upstream Portage.
//!
//! References:
//! - `research/portage/lib/portage/tests/resolver/test_aggressive_backtrack_downgrade.py`
//! - `research/portage/lib/portage/tests/resolver/test_autounmask_binpkg_use.py`
//! - `research/portage/lib/portage/tests/resolver/test_autounmask_multilib_use.py`
//! - `research/portage/lib/portage/tests/resolver/test_autounmask_parent.py`
//! - `research/portage/lib/portage/tests/resolver/test_autounmask_use_backtrack.py`
//! - `research/portage/lib/portage/tests/resolver/test_autounmask_use_breakage.py`
//! - `research/portage/lib/portage/tests/resolver/test_autounmask_use_slot_conflict.py`

use std::collections::{BTreeMap, BTreeSet};

use diverge::dbapi::PackageDb;
use diverge::depgraph::{
    BinaryPackageCandidate,
    BinarySelectionMode,
    BinarySelectionPolicy,
    ResolveParams,
    Resolver,
};

use crate::resolver_fixture::{db, pkg, pkg_slot};

fn pkg_slot_use(
    slot: &str,
    iuse: &[&str],
    enabled: &[&str],
    deps: &[(&str, &str)],
) -> diverge::dbapi::PackageMetadata {
    let mut metadata = pkg_slot(slot, deps);
    metadata.iuse = iuse.iter().map(|flag| (*flag).to_string()).collect();
    metadata.use_enabled = enabled.iter().map(|flag| (*flag).to_string()).collect();
    metadata
}

fn with_eapi(
    mut metadata: diverge::dbapi::PackageMetadata,
    eapi: &str,
) -> diverge::dbapi::PackageMetadata {
    metadata.eapi = Some(eapi.to_string());
    metadata
}

#[test]
fn aggressive_backtracking_does_not_downgrade_firefox() {
    let available = db(&[
        (
            "www-client/firefox-69.0",
            pkg(&[(
                "RDEPEND",
                "=media-libs/libvpx-1.7*:0=[postproc] media-video/ffmpeg",
            )]),
        ),
        ("www-client/firefox-60.9.0", pkg(&[("RDEPEND", "")])),
        (
            "media-libs/libvpx-1.8.0",
            pkg_slot_use("0/6", &["postproc"], &[], &[]),
        ),
        (
            "media-libs/libvpx-1.7.0",
            pkg_slot_use("0/5", &["postproc"], &["postproc"], &[]),
        ),
        (
            "media-libs/libvpx-1.6.0",
            pkg_slot_use("0/4", &["postproc"], &[], &[]),
        ),
        (
            "media-video/ffmpeg-4.2",
            pkg(&[("RDEPEND", "media-libs/libvpx:=")]),
        ),
    ]);
    let installed = db(&[
        (
            "www-client/firefox-69.0",
            pkg(&[(
                "RDEPEND",
                "=media-libs/libvpx-1.7*:0/5=[postproc] media-video/ffmpeg",
            )]),
        ),
        (
            "media-libs/libvpx-1.7.0",
            pkg_slot_use("0/5", &["postproc"], &["postproc"], &[]),
        ),
        (
            "media-video/ffmpeg-4.2",
            pkg(&[("RDEPEND", "media-libs/libvpx:0/5=")]),
        ),
    ]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_dynamic_deps(true);

    let outcome = Resolver::new(&available, &installed, params)
        .resolve(&["media-video/ffmpeg", "www-client/firefox"]);

    assert_eq!(outcome.mergelist, Vec::<String>::new());
    assert_eq!(outcome.error, None);
}

#[test]
fn conditional_multilib_use_deps_follow_the_parent_use_state() {
    let mut xextproto = pkg_slot_use("0", &["abi_x86_32", "abi_x86_64"], &[], &[]);
    xextproto.eapi = Some("5".to_string());
    let mut lib_xaw = pkg_slot_use(
        "0",
        &["abi_x86_32", "abi_x86_64"],
        &[],
        &[(
            "RDEPEND",
            "x11-proto/xextproto[abi_x86_32(-)?,abi_x86_64(-)?]",
        )],
    );
    lib_xaw.eapi = Some("5".to_string());
    let available = db(&[
        ("x11-proto/xextproto-7.2.1-r1", xextproto.clone()),
        ("x11-libs/libXaw-1.0.11-r2", lib_xaw.clone()),
        (
            "app-emulation/emul-linux-x86-xlibs-20130224-r2",
            with_eapi(pkg(&[("RDEPEND", "x11-libs/libXaw[abi_x86_32]")]), "5"),
        ),
        (
            "games-util/steam-client-meta-0-r20130514",
            with_eapi(
                pkg(&[("RDEPEND", "app-emulation/emul-linux-x86-xlibs")]),
                "5",
            ),
        ),
    ]);
    xextproto.use_enabled = vec!["abi_x86_32".to_string(), "abi_x86_64".to_string()];
    lib_xaw.use_enabled = vec!["abi_x86_32".to_string(), "abi_x86_64".to_string()];
    let installed = db(&[
        ("x11-proto/xextproto-7.2.1-r1", xextproto),
        ("x11-libs/libXaw-1.0.11-r2", lib_xaw),
        (
            "app-emulation/emul-linux-x86-xlibs-20130224-r2",
            with_eapi(pkg(&[("RDEPEND", "x11-libs/libXaw[abi_x86_32]")]), "5"),
        ),
        (
            "games-util/steam-client-meta-0-r20130514",
            with_eapi(
                pkg(&[("RDEPEND", "app-emulation/emul-linux-x86-xlibs")]),
                "5",
            ),
        ),
    ]);
    let params = ResolveParams::default()
        .with_use(["abi_x86_64"])
        .with_autounmask(true);

    let outcome = Resolver::new(&available, &installed, params)
        .resolve(&["x11-proto/xextproto", "x11-libs/libXaw"]);

    assert_eq!(
        outcome.mergelist,
        ["x11-proto/xextproto-7.2.1-r1", "x11-libs/libXaw-1.0.11-r2",]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn autounmask_can_disable_parent_flags_for_conditional_use_deps() {
    let mut parent = pkg_slot_use(
        "0",
        &["bar", "foo"],
        &["bar", "foo"],
        &[("DEPEND", "dev-libs/D[foo(-)?,bar(-)?]")],
    );
    parent.eapi = Some("5".to_string());
    let available = db(&[
        ("dev-libs/B-1", parent),
        ("dev-libs/D-1", with_eapi(pkg(&[]), "0")),
    ]);
    let params = ResolveParams::default().with_autounmask(true);

    let outcome = Resolver::new(&available, &PackageDb::new(), params)
        .resolve_with_autounmask(&["=dev-libs/B-1"]);

    assert!(!outcome.is_success());
    assert_eq!(
        outcome.use_changes,
        BTreeMap::from([(
            "dev-libs/B-1".to_string(),
            BTreeMap::from([("bar".to_string(), false), ("foo".to_string(), false)]),
        )])
    );
}

#[test]
fn autounmask_keeps_compatible_binary_packages_after_use_changes() {
    let mut source_a = pkg(&[
        ("DEPEND", "dev-libs/B[foo]"),
        ("RDEPEND", "dev-libs/B[foo]"),
    ]);
    source_a.eapi = Some("6".to_string());
    let mut source_b = pkg_slot_use("0", &["foo"], &[], &[]);
    source_b.eapi = Some("6".to_string());
    let available = db(&[
        ("dev-libs/A-1", source_a.clone()),
        ("dev-libs/B-1", source_b.clone()),
    ]);
    let mut binary_b = source_b;
    binary_b.use_enabled = vec!["foo".to_string()];
    let binary = BinarySelectionPolicy::new(
        BinarySelectionMode::Prefer,
        vec![
            BinaryPackageCandidate::new("dev-libs/A-1", source_a),
            BinaryPackageCandidate::new("dev-libs/B-1", binary_b),
        ],
    );
    let params = ResolveParams::default()
        .with_autounmask(true)
        .with_binary_policy(binary);

    let outcome = Resolver::new(&available, &PackageDb::new(), params)
        .resolve_with_autounmask(&["dev-libs/A"]);

    assert!(outcome.is_success(), "{:?}", outcome.outcome.error);
    assert_eq!(
        outcome
            .resolved_packages
            .iter()
            .map(|package| package.cpv.as_str())
            .collect::<Vec<_>>(),
        ["dev-libs/B-1", "dev-libs/A-1"]
    );
    assert!(
        outcome
            .resolved_packages
            .iter()
            .all(|package| package.source.is_binary())
    );
    assert_eq!(
        outcome.use_changes,
        BTreeMap::from([(
            "dev-libs/B-1".to_string(),
            BTreeMap::from([("foo".to_string(), true)]),
        )])
    );
}

#[test]
fn autounmask_use_changes_share_the_bounded_parent_backtrack() {
    let available = db(&[
        (
            "dev-libs/A-1",
            with_eapi(pkg(&[("RDEPEND", "dev-libs/C")]), "6"),
        ),
        (
            "dev-libs/A-2",
            with_eapi(pkg(&[("RDEPEND", "dev-libs/C[y]")]), "6"),
        ),
        (
            "dev-libs/A-3",
            with_eapi(pkg(&[("RDEPEND", "dev-libs/C")]), "6"),
        ),
        (
            "dev-libs/B-1",
            with_eapi(pkg(&[("RDEPEND", "<dev-libs/A-3")]), "6"),
        ),
        (
            "dev-libs/C-1",
            with_eapi(pkg_slot_use("0", &["x", "y", "z"], &[], &[]), "6"),
        ),
        (
            "dev-libs/D-1",
            with_eapi(pkg(&[("RDEPEND", ">=dev-libs/A-2 dev-libs/C[x]")]), "6"),
        ),
    ]);
    let installed = db(&[
        (
            "dev-libs/A-1",
            with_eapi(pkg(&[("RDEPEND", "dev-libs/C")]), "6"),
        ),
        (
            "dev-libs/B-1",
            with_eapi(pkg(&[("RDEPEND", "<dev-libs/A-3")]), "6"),
        ),
        (
            "dev-libs/C-1",
            with_eapi(pkg_slot_use("0", &["x", "y", "z"], &[], &[]), "6"),
        ),
    ]);
    let params = ResolveParams::default()
        .with_autounmask(true)
        .with_complete_graph(true)
        .with_backtrack_limit(2);

    let outcome =
        Resolver::new(&available, &installed, params).resolve_with_autounmask(&["dev-libs/D"]);

    assert!(!outcome.is_success());
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/C-1", "dev-libs/A-2", "dev-libs/D-1"]
    );
    assert_eq!(
        outcome.use_changes,
        BTreeMap::from([(
            "dev-libs/C-1".to_string(),
            BTreeMap::from([("x".to_string(), true), ("y".to_string(), true)]),
        )])
    );
}

#[test]
fn autounmask_coordinates_parent_and_child_use_for_a_slot_conflict() {
    let mut package_k = pkg_slot_use("0", &["foo"], &["foo"], &[]);
    package_k.eapi = Some("1".to_string());
    let mut package_l = pkg(&[("DEPEND", "sci-libs/K[-foo]")]);
    package_l.eapi = Some("2".to_string());
    let mut package_m = pkg_slot_use("0", &["foo"], &["foo"], &[("DEPEND", "sci-libs/K[foo=]")]);
    package_m.eapi = Some("2".to_string());
    let available = db(&[
        ("sci-libs/K-1", package_k),
        ("sci-libs/L-1", package_l),
        ("sci-libs/M-1", package_m),
    ]);
    let params = ResolveParams::default()
        .with_autounmask(true)
        .with_backtrack_limit(0);

    let outcome = Resolver::new(&available, &PackageDb::new(), params)
        .resolve_with_autounmask(&["sci-libs/L", "sci-libs/M"]);

    assert!(!outcome.is_success());
    assert_eq!(
        outcome.mergelist.iter().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "sci-libs/K-1".to_string(),
            "sci-libs/L-1".to_string(),
            "sci-libs/M-1".to_string(),
        ])
    );
    assert_eq!(
        outcome.slot_collision_solutions,
        [BTreeMap::from([
            (
                "sci-libs/K-1".to_string(),
                BTreeMap::from([("foo".to_string(), false)]),
            ),
            (
                "sci-libs/M-1".to_string(),
                BTreeMap::from([("foo".to_string(), false)]),
            ),
        ])]
    );
}

#[test]
fn autounmask_does_not_suggest_use_changes_that_leave_a_slot_conflict() {
    let available = db(&[
        (
            "app-misc/A-0",
            with_eapi(pkg(&[("RDEPEND", "app-misc/D[-foo]")]), "5"),
        ),
        (
            "app-misc/B-0",
            with_eapi(pkg(&[("RDEPEND", "app-misc/D[foo]")]), "5"),
        ),
        (
            "app-misc/C-0",
            with_eapi(pkg(&[("RDEPEND", ">=app-misc/D-1")]), "5"),
        ),
        (
            "app-misc/D-0",
            with_eapi(pkg_slot_use("0", &["foo"], &[], &[]), "5"),
        ),
        (
            "app-misc/D-1",
            with_eapi(pkg_slot_use("0", &["bar"], &[], &[]), "5"),
        ),
    ]);
    let target_permutations = [
        ["app-misc/C", "app-misc/B", "app-misc/A"],
        ["app-misc/C", "app-misc/A", "app-misc/B"],
        ["app-misc/B", "app-misc/C", "app-misc/A"],
        ["app-misc/B", "app-misc/A", "app-misc/C"],
        ["app-misc/A", "app-misc/C", "app-misc/B"],
        ["app-misc/A", "app-misc/B", "app-misc/C"],
    ];

    for targets in target_permutations {
        let params = ResolveParams::default().with_autounmask(true);
        let outcome =
            Resolver::new(&available, &PackageDb::new(), params).resolve_with_autounmask(&targets);

        assert!(!outcome.is_success(), "targets={targets:?}");
        assert!(outcome.use_changes.is_empty(), "targets={targets:?}");
        assert!(
            outcome.slot_collision_solutions.is_empty(),
            "targets={targets:?}"
        );
    }
}

/// Portage `depgraph._wrapped_select_pkg_highest_available_imp`: when the
/// highest visible ebuild matching `dev-libs/B` lacks the USE that
/// `dev-libs/B[foo]` needs, `--update` does not fall back to the installed
/// `dev-libs/B-1[foo]`; the autounmask pass selects `dev-libs/B-2` with a USE
/// change, so the resolution fails. Without `--update` (`avoid_update`) the
/// installed package is kept.
#[test]
fn update_does_not_fall_back_to_installed_use_match_below_a_use_mismatch() {
    let available = db(&[
        (
            "dev-libs/A-1",
            with_eapi(pkg(&[("RDEPEND", "dev-libs/B[foo]")]), "2"),
        ),
        (
            "dev-libs/B-2",
            with_eapi(pkg_slot_use("0", &["foo"], &[], &[]), "2"),
        ),
    ]);
    let installed = db(&[(
        "dev-libs/B-1",
        with_eapi(pkg_slot_use("0", &["foo"], &["foo"], &[]), "2"),
    )]);

    let update = ResolveParams::default().with_update(true).with_deep(true);
    let outcome = Resolver::new(&available, &installed, update).resolve(&["dev-libs/A"]);
    assert!(outcome.error.is_some(), "{outcome:?}");

    let deep_only = ResolveParams::default().with_deep(true);
    let outcome = Resolver::new(&available, &installed, deep_only).resolve(&["dev-libs/A"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, vec!["dev-libs/A-1".to_string()]);
}
