//! Resolver behavior ports for upstream cases already covered by public APIs.
//!
//! References:
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_bdeps.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_complete_graph.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_reverse_deps.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_runtime_pkg_mask.py`
//! - `research/portage/lib/portage/tests/resolver/test_virtual_slot.py`
//! - `research/portage/lib/portage/tests/resolver/test_package_tracker.py`
//! - `research/portage/lib/portage/tests/resolver/test_multirepo.py`
//! - `research/portage/lib/portage/tests/resolver/test_onlydeps_circular.py`
//! - `research/portage/lib/portage/tests/resolver/test_old_dep_chain_display.py`
//! - `research/portage/lib/portage/tests/resolver/test_output.py`
//! - `research/portage/lib/portage/tests/resolver/test_or_choices.py`

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{ResolveFailure, ResolveOutcome, ResolveParams, Resolver};
use diverge::session::Session;

use crate::resolver_fixture::{db, pkg, pkg_slot, playground_resolve};

fn with_repo(mut metadata: PackageMetadata, repo: &str) -> PackageMetadata {
    metadata.repo = Some(repo.to_string());
    metadata
}

fn with_eapi(mut metadata: PackageMetadata, eapi: &str) -> PackageMetadata {
    metadata.eapi = Some(eapi.to_string());
    metadata
}

fn with_iuse(
    mut metadata: PackageMetadata,
    declared: &[&str],
    enabled: &[&str],
) -> PackageMetadata {
    metadata.iuse = declared.iter().map(|flag| (*flag).to_string()).collect();
    metadata.use_enabled = enabled.iter().map(|flag| (*flag).to_string()).collect();
    metadata
}

fn with_raw(mut metadata: PackageMetadata, key: &str, value: &str) -> PackageMetadata {
    metadata.deps.insert(key.to_string(), value.to_string());
    metadata
}

fn with_keywords(mut metadata: PackageMetadata, keywords: &[&str]) -> PackageMetadata {
    metadata.keywords = keywords
        .iter()
        .map(|keyword| (*keyword).to_string())
        .collect();
    metadata
}

fn test_session(available: PackageDb, installed: PackageDb) -> Session {
    Session {
        config_root: PathBuf::new(),
        eroot: PathBuf::new(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: HashMap::from([
            ("ARCH".to_string(), "x86".to_string()),
            ("ACCEPT_KEYWORDS".to_string(), "x86".to_string()),
        ]),
        available,
        installed,
        profile: None,
        repos: Vec::new(),
    }
}

fn assert_slot_graph(outcome: ResolveOutcome) {
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist.len(), 5, "{:?}", outcome.mergelist);
    assert_eq!(outcome.mergelist.first().unwrap(), "dev-libs/foo-2");
    assert_eq!(outcome.mergelist.last().unwrap(), "app-misc/meta-pkg-2");
    assert_eq!(
        outcome.mergelist[1..4]
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["app-misc/B-2", "app-misc/C-1", "app-misc/D-1"]),
    );
}

fn slot_graph_fixture(c_depends_on_b: bool) -> (PackageDb, PackageDb) {
    let c_deps = if c_depends_on_b {
        "dev-libs/foo:= app-misc/B"
    } else {
        "dev-libs/foo:="
    };
    let available = db(&[
        (
            "app-misc/meta-pkg-1",
            pkg(&[
                (
                    "DEPEND",
                    "=app-misc/B-1 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-1",
                ),
                (
                    "RDEPEND",
                    "=app-misc/B-1 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-1",
                ),
            ]),
        ),
        (
            "app-misc/meta-pkg-2",
            pkg(&[
                (
                    "DEPEND",
                    "=app-misc/B-2 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-2",
                ),
                (
                    "RDEPEND",
                    "=app-misc/B-2 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-2",
                ),
            ]),
        ),
        (
            "app-misc/B-1",
            pkg(&[("DEPEND", "dev-libs/foo:="), ("RDEPEND", "dev-libs/foo:=")]),
        ),
        (
            "app-misc/B-2",
            pkg(&[("DEPEND", "dev-libs/foo:="), ("RDEPEND", "dev-libs/foo:=")]),
        ),
        (
            "app-misc/C-1",
            pkg(&[("DEPEND", c_deps), ("RDEPEND", c_deps)]),
        ),
        (
            "app-misc/C-2",
            pkg(&[("DEPEND", c_deps), ("RDEPEND", c_deps)]),
        ),
        (
            "app-misc/D-1",
            pkg(&[("DEPEND", "dev-libs/foo:="), ("RDEPEND", "dev-libs/foo:=")]),
        ),
        (
            "app-misc/D-2",
            pkg(&[("DEPEND", "dev-libs/foo:="), ("RDEPEND", "dev-libs/foo:=")]),
        ),
        ("dev-libs/foo-1", pkg_slot("0/1", &[])),
        ("dev-libs/foo-2", pkg_slot("0/2", &[])),
    ]);
    let installed = db(&[
        (
            "app-misc/meta-pkg-1",
            pkg(&[
                (
                    "DEPEND",
                    "=app-misc/B-1 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-1",
                ),
                (
                    "RDEPEND",
                    "=app-misc/B-1 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-1",
                ),
            ]),
        ),
        (
            "app-misc/B-1",
            pkg(&[
                ("DEPEND", "dev-libs/foo:0/1="),
                ("RDEPEND", "dev-libs/foo:0/1="),
            ]),
        ),
        (
            "app-misc/C-1",
            pkg(&[
                (
                    "DEPEND",
                    if c_depends_on_b {
                        "dev-libs/foo:0/1= app-misc/B"
                    } else {
                        "dev-libs/foo:0/1="
                    },
                ),
                (
                    "RDEPEND",
                    if c_depends_on_b {
                        "dev-libs/foo:0/1= app-misc/B"
                    } else {
                        "dev-libs/foo:0/1="
                    },
                ),
            ]),
        ),
        (
            "app-misc/D-1",
            pkg(&[
                ("DEPEND", "dev-libs/foo:0/1="),
                ("RDEPEND", "dev-libs/foo:0/1="),
            ]),
        ),
        ("dev-libs/foo-1", pkg_slot("0/1", &[])),
    ]);
    (available, installed)
}

#[test]
fn bdepend_slot_operator_rebuilds_consumers_after_a_go_upgrade() {
    // test_slot_operator_bdeps.py resolves @world: the world atoms are the
    // arguments. Their installed BDEPEND `dev-lang/go:0/1.14.12=` is walked
    // under bdeps=auto, and `_slot_operator_trigger_reinstalls` schedules
    // the rebuilds (emerge 3.0.83: backtrack 1/20).
    let available = db(&[
        (
            "app-emulation/buildah-1.16.1",
            pkg(&[("BDEPEND", "dev-lang/go:=")]),
        ),
        (
            "app-emulation/libpod-2.1.0",
            pkg(&[("BDEPEND", "dev-lang/go:=")]),
        ),
        ("dev-lang/go-1.14.12", pkg_slot("0/1.14.12", &[])),
        ("dev-lang/go-1.15.5", pkg_slot("0/1.15.5", &[])),
    ]);
    let installed = db(&[
        (
            "app-emulation/buildah-1.16.1",
            pkg(&[("BDEPEND", "dev-lang/go:0/1.14.12=")]),
        ),
        (
            "app-emulation/libpod-2.1.0",
            pkg(&[("BDEPEND", "dev-lang/go:0/1.14.12=")]),
        ),
        ("dev-lang/go-1.14.12", pkg_slot("0/1.14.12", &[])),
    ]);
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_update(true)
            .with_deep(true)
            .with_protected_atoms(["app-emulation/buildah", "app-emulation/libpod"]),
    )
    .resolve(&["app-emulation/buildah", "app-emulation/libpod"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-lang/go-1.15.5",
            "app-emulation/buildah-1.16.1",
            "app-emulation/libpod-2.1.0",
        ]
    );
}

#[test]
fn slot_operator_complete_graph_keeps_the_scheduled_rebuild_set() {
    // test_slot_operator_complete_graph.py's world.
    // `emerge --backtrack=9 =app-misc/meta-pkg-2 app-misc/C` through
    // `_backtrack_depgraph` (emerge 3.0.83: backtrack 5/9, the same list).
    let (available, installed) = slot_graph_fixture(true);
    let outcome = playground_resolve(
        available,
        installed,
        &["app-misc/meta-pkg"],
        &["--backtrack=9", "=app-misc/meta-pkg-2", "app-misc/C"],
    );

    assert_slot_graph(outcome);
}

#[test]
fn virtual_reverse_dependencies_rebuild_for_the_new_kernel_subslot() {
    let available = db(&[
        (
            "app-emulation/virtualbox-modules-6.1.16-r1",
            pkg(&[
                ("DEPEND", "virtual/dist-kernel"),
                ("RDEPEND", "virtual/dist-kernel:="),
            ]),
        ),
        ("sys-kernel/gentoo-kernel-5.10.5", pkg_slot("5.10.5", &[])),
        ("sys-kernel/gentoo-kernel-5.10.6", pkg_slot("5.10.6", &[])),
        (
            "virtual/dist-kernel-5.10.5",
            pkg_slot(
                "0/5.10.5",
                &[("RDEPEND", "~sys-kernel/gentoo-kernel-5.10.5")],
            ),
        ),
        (
            "virtual/dist-kernel-5.10.6",
            pkg_slot(
                "0/5.10.6",
                &[("RDEPEND", "~sys-kernel/gentoo-kernel-5.10.6")],
            ),
        ),
        (
            "x11-drivers/nvidia-drivers-460.32.03",
            pkg(&[
                ("DEPEND", "virtual/dist-kernel"),
                ("RDEPEND", "virtual/dist-kernel:="),
            ]),
        ),
    ]);
    let installed = db(&[
        (
            "app-emulation/virtualbox-modules-6.1.16-r1",
            pkg(&[
                ("DEPEND", "virtual/dist-kernel"),
                ("RDEPEND", "virtual/dist-kernel:0/5.10.5="),
            ]),
        ),
        ("sys-kernel/gentoo-kernel-5.10.5", pkg_slot("5.10.5", &[])),
        (
            "virtual/dist-kernel-5.10.5",
            pkg_slot(
                "0/5.10.5",
                &[("RDEPEND", "~sys-kernel/gentoo-kernel-5.10.5")],
            ),
        ),
        (
            "x11-drivers/nvidia-drivers-460.32.03",
            pkg(&[
                ("DEPEND", "virtual/dist-kernel"),
                ("RDEPEND", "virtual/dist-kernel:0/5.10.5="),
            ]),
        ),
    ]);

    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_update(true).with_deep(true),
    )
    .resolve(&[
        "app-emulation/virtualbox-modules",
        "x11-drivers/nvidia-drivers",
    ]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "sys-kernel/gentoo-kernel-5.10.6",
            "virtual/dist-kernel-5.10.6",
            "app-emulation/virtualbox-modules-6.1.16-r1",
            "x11-drivers/nvidia-drivers-460.32.03",
        ]
    );
}

#[test]
fn runtime_package_mask_backtracking_preserves_slot_operator_rebuilds() {
    // test_slot_operator_runtime_pkg_mask.py through `_backtrack_depgraph`
    // (emerge 3.0.83: backtrack 5/14, the same list).
    let (available, installed) = slot_graph_fixture(false);
    let outcome = playground_resolve(
        available,
        installed,
        &["app-misc/meta-pkg"],
        &["--backtrack=14", "=app-misc/meta-pkg-2"],
    );

    assert_slot_graph(outcome);
}

fn java_virtual_fixture() -> (PackageDb, PackageDb) {
    let entries = [
        (
            "dev-java/oracle-jdk-bin-1.7.0",
            with_raw(pkg_slot("1.7", &[]), "LICENSE", "TEST"),
        ),
        (
            "dev-java/sun-jdk-1.6.0",
            with_raw(pkg_slot("1.6", &[]), "LICENSE", "TEST"),
        ),
        ("dev-java/icedtea-6.1.10.3", pkg_slot("6", &[])),
        ("dev-java/icedtea-7", pkg_slot("7", &[])),
        (
            "app-misc/java-app-1",
            pkg(&[("RDEPEND", ">=virtual/jdk-1.6.0")]),
        ),
        (
            "virtual/jdk-1.6.0",
            pkg_slot(
                "1.6",
                &[(
                    "RDEPEND",
                    "|| ( =dev-java/icedtea-6* =dev-java/sun-jdk-1.6.0* )",
                )],
            ),
        ),
        (
            "virtual/jdk-1.7.0",
            pkg_slot(
                "1.7",
                &[(
                    "RDEPEND",
                    "|| ( =dev-java/icedtea-7* =dev-java/oracle-jdk-bin-1.7.0* ) !virtual/jdk-does-not-exist",
                )],
            ),
        ),
    ];
    let installed = db(&[
        (
            "app-misc/java-app-1",
            pkg(&[("RDEPEND", ">=virtual/jdk-1.6.0")]),
        ),
        ("dev-java/icedtea-6.1.10.3", pkg_slot("6", &[])),
        (
            "virtual/jdk-1.6.0",
            pkg_slot(
                "1.6",
                &[(
                    "RDEPEND",
                    "|| ( =dev-java/icedtea-6* =dev-java/sun-jdk-1.6.0* )",
                )],
            ),
        ),
    ]);
    (db(&entries), installed)
}

#[test]
fn virtual_slot_update_selects_a_visible_provider() {
    let (available, installed) = java_virtual_fixture();
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_accept_license(["BSD"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/java-app"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["dev-java/icedtea-7", "virtual/jdk-1.7.0"]
    );
}

#[test]
fn virtual_slots_in_world_remain_depclean_reachable() {
    let (available, mut installed) = java_virtual_fixture();
    installed.insert("dev-java/icedtea-7", pkg_slot("7", &[]));
    installed.insert(
        "virtual/jdk-1.7.0",
        pkg_slot(
            "1.7",
            &[(
                "RDEPEND",
                "|| ( =dev-java/icedtea-7* =dev-java/oracle-jdk-bin-1.7.0* )",
            )],
        ),
    );
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());

    assert_eq!(
        resolver.depclean(&["virtual/jdk:1.6", "app-misc/java-app"]),
        Vec::<String>::new()
    );
}

#[test]
fn package_database_tracks_sorted_matches_replacements_and_removals() {
    let mut packages = PackageDb::new();
    packages.insert("dev-libs/X-2", pkg_slot("0", &[]));
    packages.insert("dev-libs/X-1", pkg_slot("0", &[]));
    packages.insert("dev-libs/X-3", pkg_slot("1", &[]));

    assert_eq!(
        packages.match_str("dev-libs/X").unwrap(),
        ["dev-libs/X-1", "dev-libs/X-2", "dev-libs/X-3"]
    );
    assert_eq!(
        packages.match_str("dev-libs/X:0").unwrap(),
        ["dev-libs/X-1", "dev-libs/X-2"]
    );

    packages.insert("dev-libs/X-2", with_repo(pkg_slot("0", &[]), "replacement"));
    assert_eq!(packages.len(), 3);
    assert_eq!(
        packages.aux_get("dev-libs/X-2", "repository").as_deref(),
        Some("replacement")
    );
    packages.remove("dev-libs/X-2");
    packages.remove("dev-libs/missing-1");
    assert_eq!(
        packages.match_str("dev-libs/X").unwrap(),
        ["dev-libs/X-1", "dev-libs/X-3"]
    );
}

#[test]
fn package_selection_reports_same_slot_conflicts() {
    let available = db(&[
        ("dev-libs/X-1", pkg_slot("0", &[])),
        ("dev-libs/X-2", pkg_slot("0", &[])),
    ]);
    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["=dev-libs/X-1", "=dev-libs/X-2"]);

    // `_resolve` fails on the unsolved slot conflict
    // (`_package_tracker.slot_conflicts()`); `_show_slot_collision_notice`
    // names dev-libs/X:0 from the outcome's conflict graph.
    assert_eq!(outcome.error, Some(ResolveFailure::SlotConflict));
}

#[test]
fn repo_qualified_targets_select_only_the_requested_repository() {
    let available = db(&[
        ("dev-libs/A-1", with_repo(pkg(&[]), "repo2")),
        ("dev-libs/A-2", with_repo(pkg(&[]), "repo1")),
        ("dev-libs/B-1", with_repo(pkg(&[]), "test_repo")),
        ("dev-libs/C-1", with_repo(pkg_slot("1", &[]), "repo2")),
    ]);

    for (target, expected) in [
        ("dev-libs/A", "dev-libs/A-2"),
        ("dev-libs/A::repo2", "dev-libs/A-1"),
        ("=dev-libs/A-2::repo1", "dev-libs/A-2"),
        ("dev-libs/B::test_repo", "dev-libs/B-1"),
        ("dev-libs/C:1::repo2", "dev-libs/C-1"),
    ] {
        let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
            .resolve(&[target]);
        assert_eq!(outcome.error, None, "{target}: {:?}", outcome.error);
        assert_eq!(outcome.mergelist, [expected], "{target}");
    }
}

#[test]
fn onlydeps_avoids_a_direct_cycle_and_omits_the_requested_package() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg_slot("1", &[("DEPEND", "|| ( app-misc/B app-misc/A:1 )")]),
        ),
        ("app-misc/A-2", pkg_slot("2", &[])),
        ("app-misc/B-0", pkg(&[])),
    ]);
    let installed = db(&[("app-misc/A-2", pkg_slot("2", &[]))]);
    let session = test_session(available, installed);
    let request = EmergeRequest::parse(["--onlydeps", "app-misc/A:1"]).unwrap();

    let outcome = session.resolve(&request);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/B-0"]);
}

#[test]
fn old_dependency_chain_failures_retain_the_unsatisfied_leaf() {
    let available = db(&[
        (
            "dev-libs/A-1",
            with_iuse(
                with_eapi(pkg(&[("DEPEND", "foo? ( dev-libs/B[-bar] )")]), "2"),
                &["foo"],
                &["foo"],
            ),
        ),
        (
            "dev-libs/A-2",
            with_iuse(
                with_eapi(pkg(&[("DEPEND", "foo? ( dev-libs/C )")]), "1"),
                &["foo"],
                &["foo"],
            ),
        ),
        (
            "dev-libs/B-1",
            with_iuse(
                with_eapi(pkg(&[("DEPEND", "!bar? ( dev-libs/D[-baz] )")]), "2"),
                &["bar"],
                &[],
            ),
        ),
        (
            "dev-libs/C-1",
            PackageMetadata {
                keywords: vec!["~x86".to_string()],
                ..pkg(&[])
            },
        ),
        (
            "dev-libs/D-1",
            with_iuse(with_eapi(pkg(&[]), "1"), &["baz"], &["baz"]),
        ),
    ]);

    for (target, leaf) in [
        ("=dev-libs/A-1", "dev-libs/D[-baz]"),
        ("=dev-libs/A-2", "dev-libs/C"),
    ] {
        let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
            .resolve(&[target]);
        let error = outcome.error.expect("dependency chain must fail");
        assert!(error.to_string().contains(leaf), "{target}: {error}");
        assert!(outcome.mergelist.is_empty());
    }
}

/// resolver/output.py `Display._blockers`: a satisfied blocker prints
/// `[blocks b      ] atom ("atom" is soft blocking <parents>)`, where the
/// parents are `blocker_parents.parent_nodes(blocker)`, the packages whose
/// deps hold the blocker. Covers both uninstall paths of
/// `_validate_blockers`: a merge's blocker uninstalling an installed package
/// (the parent is the merge), and an installed package's blocker against a
/// merge, which uninstalls the installed owner (the parent is that owner).
/// Both lines were checked against emerge -pv.
#[test]
fn pretend_verbose_blocker_lines_name_the_blocker_parent() {
    let installed_pkg =
        |deps: &[(&str, &str)]| with_repo(with_iuse(pkg(deps), &["q"], &["q"]), "test_repo");

    // dev-libs/a-1 (merge) holds !dev-libs/b: b-1 is uninstalled.
    let session = test_session(
        db(&[("dev-libs/a-1", pkg(&[("RDEPEND", "!dev-libs/b")]))]),
        db(&[("dev-libs/b-1", installed_pkg(&[]))]),
    );
    let report = session.pretend(&EmergeRequest::parse(["-pv", "dev-libs/a"]).unwrap());
    assert!(
        report.contains(
            "[ebuild  N     ] dev-libs/a-1::test_repo  0 KiB\n\
             [uninstall     ] dev-libs/b-1::test_repo  USE=\"q\" \n\
             [blocks b      ] dev-libs/b (\"dev-libs/b\" is soft blocking dev-libs/a-1)\n\
             \n\
             Total: 1 package (1 new, 1 uninstall), Size of downloads: 0 KiB\n\
             Conflict: 1 block (all satisfied)\n"
        ),
        "{report}"
    );

    // Installed dev-libs/x-1 holds !dev-libs/y and y-1 is merged: the
    // owner x-1 is uninstalled and is also the blocker's parent.
    let session = test_session(
        db(&[("dev-libs/y-1", pkg(&[]))]),
        db(&[("dev-libs/x-1", installed_pkg(&[("RDEPEND", "!dev-libs/y")]))]),
    );
    let report = session.pretend(&EmergeRequest::parse(["-pv", "dev-libs/y"]).unwrap());
    assert!(
        report.contains(
            "[ebuild  N     ] dev-libs/y-1::test_repo  0 KiB\n\
             [uninstall     ] dev-libs/x-1::test_repo  USE=\"q\" \n\
             [blocks b      ] dev-libs/y (\"dev-libs/y\" is soft blocking dev-libs/x-1)\n"
        ),
        "{report}"
    );
}

#[test]
fn pretend_output_handles_the_upstream_option_and_reinstall_matrix() {
    let available = db(&[
        (
            "dev-libs/A-1",
            with_iuse(
                pkg(&[("DEPEND", "dev-libs/B dev-libs/C")]),
                &["foo"],
                &["foo"],
            ),
        ),
        (
            "dev-libs/B-1",
            with_iuse(pkg(&[("DEPEND", "dev-libs/D")]), &["foo", "bar"], &["bar"]),
        ),
        (
            "dev-libs/C-1",
            with_iuse(pkg(&[("DEPEND", "dev-libs/E")]), &["foo", "bar"], &[]),
        ),
        ("dev-libs/D-1", pkg(&[])),
        ("dev-libs/E-1", pkg(&[])),
        ("dev-libs/Z-1", with_iuse(pkg(&[]), &["foo"], &["foo"])),
        ("dev-libs/Y-1", with_iuse(pkg(&[]), &["foo"], &[])),
        ("dev-libs/X-1", pkg(&[])),
        ("dev-libs/W-1", with_iuse(pkg(&[]), &["foo"], &["foo"])),
    ]);
    let installed = db(&[
        ("dev-libs/Z-1", with_iuse(pkg(&[]), &["foo"], &[])),
        ("dev-libs/Y-1", with_iuse(pkg(&[]), &["foo"], &["foo"])),
        ("dev-libs/X-1", with_iuse(pkg(&[]), &["foo"], &["foo"])),
        ("dev-libs/W-1", pkg(&[])),
    ]);
    let session = test_session(available, installed);
    let option_sets: &[&[&str]] = &[
        &[],
        &["--verbose"],
        &["--tree"],
        &["--tree", "--unordered-display"],
        &["--verbose", "--tree"],
        &["--verbose", "--tree", "--unordered-display"],
    ];

    for options in option_sets {
        let mut args = options.to_vec();
        args.push("dev-libs/A");
        let report = session.pretend(&EmergeRequest::parse(args).unwrap());
        assert!(!report.contains("!!!"), "{options:?}: {report}");
        for cpv in [
            "dev-libs/A-1",
            "dev-libs/B-1",
            "dev-libs/C-1",
            "dev-libs/D-1",
            "dev-libs/E-1",
        ] {
            assert!(report.contains(cpv), "{options:?}: missing {cpv}: {report}");
        }
        // resolver/output.py prints the counters only at verbosity 3.
        if options.contains(&"--verbose") {
            assert!(
                report.contains("Total: 5 packages (5 new), Size of downloads: 0 KiB"),
                "{options:?}: {report}"
            );
        } else {
            assert!(!report.contains("Total:"), "{options:?}: {report}");
        }

        for cp in ["Z", "Y", "X", "W"] {
            let mut args = options.to_vec();
            args.push(match cp {
                "Z" => "dev-libs/Z",
                "Y" => "dev-libs/Y",
                "X" => "dev-libs/X",
                _ => "dev-libs/W",
            });
            let report = session.pretend(&EmergeRequest::parse(args).unwrap());
            assert!(
                report.contains(&format!("dev-libs/{cp}-1")),
                "{options:?}: {report}"
            );
            if options.contains(&"--verbose") {
                assert!(
                    // Z, Y, X and W are all installed at the same version.
                    report.contains("Total: 1 package (1 reinstall), Size of downloads: 0 KiB"),
                    "{options:?}: {report}"
                );
            } else {
                assert!(!report.contains("Total:"), "{options:?}: {report}");
            }
        }
    }
}

#[test]
fn or_choice_skips_an_unstable_first_branch_for_an_installed_stable_branch() {
    let dependency = "|| ( >=dev-build/autoconf-2.73:2.73 >=dev-build/autoconf-2.72-r1:2.72 )";
    let owner = pkg(&[("BDEPEND", dependency)]);
    let stable = pkg_slot("2.72", &[]);
    let unstable = with_keywords(pkg_slot("2.73", &[]), &["~x86"]);
    let available = db(&[
        ("app-misc/owner-1", owner.clone()),
        ("dev-build/autoconf-2.72-r7", stable.clone()),
        ("dev-build/autoconf-2.73-r2", unstable),
    ]);
    let installed = db(&[
        ("app-misc/owner-1", owner),
        ("dev-build/autoconf-2.72-r7", stable),
    ]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_newuse(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/owner"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert!(
        !outcome
            .mergelist
            .iter()
            .any(|cpv| cpv == "dev-build/autoconf-2.73-r2")
    );
}

#[test]
fn unrelated_failure_does_not_backtrack_into_an_unavailable_or_branch() {
    let available = db(&[
        (
            "app-misc/owner-1",
            pkg(&[(
                "RDEPEND",
                "|| ( >=sys-libs/glibc-2.36 dev-libs/libbsd[abi_x86_32(-),abi_x86_64(-)] ) app-misc/missing",
            )]),
        ),
        ("sys-libs/glibc-2.42-r3", pkg(&[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/owner"]);

    assert_eq!(
        outcome.error,
        Some(ResolveFailure::Unsatisfied("app-misc/missing".to_string()))
    );
}

// _serialize_tasks records only circular_dependency config feedback for a
// cycle it cannot break, never a runtime_pkg_mask, so emerge reports the cycle
// through the newest parent instead of backtracking to the older version
// without the cycle (Backtracker._feedback_missing_dep never runs).
#[test]
fn unbreakable_cycle_does_not_backtrack_to_an_older_parent() {
    let available = db(&[
        ("app-misc/A-1", pkg(&[])),
        ("app-misc/A-2", pkg(&[("DEPEND", "app-misc/B")])),
        ("app-misc/B-1", pkg(&[("DEPEND", "app-misc/A")])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/A"]);

    assert!(
        matches!(outcome.error, Some(ResolveFailure::CircularDependency(_))),
        "{:?}",
        outcome.error
    );
    assert!(!outcome.mergelist.iter().any(|cpv| cpv == "app-misc/A-1"));
}

// An unmet REQUIRED_USE goes to _unsatisfied_deps_for_display and records no
// backtrack_infos, so emerge reports it (backtrack: 0/20) instead of masking
// the parent and resolving with its older version.
#[test]
fn unmet_required_use_does_not_backtrack_to_an_older_parent() {
    let child = with_raw(
        with_iuse(with_eapi(pkg(&[]), "4"), &["foo"], &[]),
        "REQUIRED_USE",
        "foo",
    );
    let available = db(&[
        ("app-misc/X-1", pkg(&[])),
        (
            "app-misc/X-2",
            with_eapi(pkg(&[("DEPEND", "app-misc/A")]), "4"),
        ),
        ("app-misc/A-1", child),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/X"]);

    assert!(
        matches!(
            &outcome.error,
            Some(ResolveFailure::RequiredUseUnsatisfied { cpv, .. }) if cpv == "app-misc/A-1"
        ),
        "{:?}",
        outcome.error
    );
}

// The counter-case: a plain missing dependency still masks the parent
// (_feedback_missing_dep), so the older version without it is merged.
#[test]
fn missing_dependency_still_backtracks_to_an_older_parent() {
    let available = db(&[
        ("app-misc/X-1", pkg(&[])),
        ("app-misc/X-2", pkg(&[("DEPEND", "app-misc/missing")])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/X"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["app-misc/X-1".to_string()]);
}
