//! Session-level ports for the final non-slot resolver/action inventory wave.
//!
//! Upstream references:
//! - `research/portage/lib/portage/tests/resolver/test_broken_deps.py`
//! - `research/portage/lib/portage/tests/resolver/test_depclean_order.py`
//! - `research/portage/lib/portage/tests/resolver/test_depclean_slot_unavailable.py`
//! - `research/portage/lib/portage/tests/resolver/test_features_test_use.py`
//! - `research/portage/lib/portage/tests/resolver/test_onlydeps.py`
//! - `research/portage/lib/portage/tests/resolver/test_onlydeps_ideps.py`
//! - `research/portage/lib/portage/tests/resolver/test_onlydeps_minimal.py`
//! - `research/portage/lib/portage/tests/resolver/test_targetroot.py`
//! - `research/portage/lib/portage/tests/resolver/test_unmerge_order.py`

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::{
    DbKind,
    PackageCandidate,
    PackageDb,
    PackageIdentity,
    PackageMetadata,
    RootRole,
};
use diverge::session::Session;

fn metadata(eapi: &str, slot: &str, deps: &[(&str, &str)]) -> PackageMetadata {
    PackageMetadata {
        eapi: Some(eapi.to_string()),
        slot: Some(slot.to_string()),
        keywords: vec!["amd64".to_string()],
        deps: deps
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect(),
        ..PackageMetadata::default()
    }
}

fn db(packages: &[(&str, PackageMetadata)]) -> PackageDb {
    let mut db = PackageDb::new();
    for (cpv, metadata) in packages {
        db.insert(*cpv, metadata.clone());
    }
    db
}

fn session(
    root: &Path,
    available: PackageDb,
    installed: PackageDb,
    variables: &[(&str, &str)],
) -> Session {
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        calling_environment: Default::default(),
        variables: variables
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect::<HashMap<_, _>>(),
        available,
        installed,
        profile: None,
        repos: Vec::new(),
    }
}

fn plan(session: &Session, args: &[&str]) -> Vec<String> {
    let request = EmergeRequest::parse(args.iter().copied()).unwrap();
    let outcome = session.resolve(&request);
    assert_eq!(outcome.error, None, "{outcome:?}");
    outcome.mergelist
}

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn onlydeps_keeps_a_requested_package_needed_by_another_target() {
    // test_onlydeps.py runs both argument permutations and keeps B even though
    // B is itself requested, because A reaches it as a dependency.
    let root = tempfile::tempdir().unwrap();
    let available = db(&[
        (
            "dev-libs/A-1",
            metadata("8", "0", &[("DEPEND", "dev-libs/B")]),
        ),
        ("dev-libs/B-1", metadata("8", "0", &[])),
    ]);
    let installed = db(&[("dev-libs/B-1", metadata("8", "0", &[]))]);
    let session = session(root.path(), available, installed, &[]);

    for targets in [
        ["--onlydeps", "dev-libs/A", "dev-libs/B"],
        ["--onlydeps", "dev-libs/B", "dev-libs/A"],
    ] {
        assert_eq!(plan(&session, &targets), ["dev-libs/B-1"]);
    }
}

#[test]
fn onlydeps_rdeps_and_ideps_follow_eapi() {
    // test_onlydeps_ideps.py and test_onlydeps_minimal.py use this exact
    // DEPEND/RDEPEND/PDEPEND/IDEPEND matrix for EAPI 7 and EAPI 8.
    for (eapi, all, with_ideps) in [
        (
            "7",
            set(&["dev-libs/B-1", "dev-libs/C-1", "dev-libs/D-1"]),
            set(&["dev-libs/B-1"]),
        ),
        (
            "8",
            set(&[
                "dev-libs/B-1",
                "dev-libs/C-1",
                "dev-libs/D-1",
                "dev-libs/E-1",
            ]),
            set(&["dev-libs/B-1", "dev-libs/E-1"]),
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let available = db(&[
            (
                "dev-libs/A-1",
                metadata(
                    eapi,
                    "0",
                    &[
                        ("DEPEND", "dev-libs/B"),
                        ("RDEPEND", "dev-libs/C"),
                        ("PDEPEND", "dev-libs/D"),
                        ("IDEPEND", "dev-libs/E"),
                    ],
                ),
            ),
            ("dev-libs/B-1", metadata("8", "0", &[])),
            ("dev-libs/C-1", metadata("8", "0", &[])),
            ("dev-libs/D-1", metadata("8", "0", &[])),
            ("dev-libs/E-1", metadata("8", "0", &[])),
        ]);
        let session = session(root.path(), available, PackageDb::new(), &[]);

        assert_eq!(
            plan(
                &session,
                &["--onlydeps", "--onlydeps-with-rdeps=y", "dev-libs/A"]
            )
            .into_iter()
            .collect::<BTreeSet<_>>(),
            all
        );
        assert_eq!(
            plan(
                &session,
                &["--onlydeps", "--onlydeps-with-rdeps=n", "dev-libs/A"]
            ),
            ["dev-libs/B-1"]
        );
        assert_eq!(
            plan(
                &session,
                &[
                    "--onlydeps",
                    "--onlydeps-with-rdeps=n",
                    "--onlydeps-with-ideps=y",
                    "dev-libs/A",
                ],
            )
            .into_iter()
            .collect::<BTreeSet<_>>(),
            with_ideps
        );
        assert_eq!(
            plan(
                &session,
                &[
                    "--onlydeps",
                    "--onlydeps-with-rdeps=n",
                    "--onlydeps-with-ideps=n",
                    "dev-libs/A",
                ],
            ),
            ["dev-libs/B-1"]
        );
    }
}

#[test]
fn features_test_is_a_resolution_default_not_a_global_use_override() {
    // test_features_test_use.py: FEATURES=test enables test by default, while
    // an explicit USE=-test wins and --newuse observes the defaulted flag.
    let available = db(&[
        (
            "dev-libs/A-1",
            PackageMetadata {
                iuse: vec!["test".to_string()],
                ..metadata("8", "0", &[("DEPEND", "test? ( dev-libs/B )")])
            },
        ),
        ("dev-libs/B-1", metadata("8", "0", &[])),
    ]);

    let first = tempfile::tempdir().unwrap();
    let enabled = session(
        first.path(),
        available.clone(),
        PackageDb::new(),
        &[("FEATURES", "test"), ("USE", "")],
    );
    assert_eq!(
        plan(&enabled, &["dev-libs/A"]),
        ["dev-libs/B-1", "dev-libs/A-1"]
    );
    assert!(
        enabled.use_flags().is_empty(),
        "FEATURES must not mutate USE"
    );

    let second = tempfile::tempdir().unwrap();
    let disabled = session(
        second.path(),
        available.clone(),
        PackageDb::new(),
        &[("FEATURES", "test"), ("USE", "-test")],
    );
    assert_eq!(plan(&disabled, &["dev-libs/A"]), ["dev-libs/A-1"]);

    let third = tempfile::tempdir().unwrap();
    let installed = db(&[(
        "dev-libs/A-1",
        PackageMetadata {
            iuse: vec!["test".to_string()],
            ..metadata("8", "0", &[("DEPEND", "test? ( dev-libs/B )")])
        },
    )]);
    let newuse = session(
        third.path(),
        available,
        installed,
        &[("FEATURES", "test"), ("USE", "")],
    );
    assert_eq!(
        plan(&newuse, &["--newuse", "--selective", "dev-libs/A"]),
        ["dev-libs/B-1", "dev-libs/A-1"]
    );
}

fn write_world(root: &Path, atoms: &[&str]) {
    let path = root.join("var/lib/portage/world");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, atoms.join("\n") + "\n").unwrap();
}

fn depclean_list(session: &Session) -> Vec<String> {
    let request = EmergeRequest::parse(["--depclean", "--pretend"]).unwrap();
    session
        .depclean_report(&request)
        .lines()
        .filter_map(|line| line.strip_prefix(' ').map(str::to_string))
        .filter(|line| line.contains('/'))
        .collect()
}

#[test]
fn depclean_prefers_the_best_world_slot_that_remains_available() {
    // test_depclean_slot_unavailable.py, bug 445506.
    let root = tempfile::tempdir().unwrap();
    write_world(root.path(), &["sys-kernel/gentoo-sources"]);
    let installed = db(&[
        (
            "sys-kernel/gentoo-sources-3.0.53",
            metadata("8", "3.0.53", &[]),
        ),
        (
            "sys-kernel/gentoo-sources-3.2.21",
            metadata("8", "3.2.21", &[]),
        ),
    ]);
    let available_old = db(&[(
        "sys-kernel/gentoo-sources-3.0.53",
        metadata("8", "3.0.53", &[]),
    )]);
    let old_only = session(root.path(), available_old, installed.clone(), &[]);
    assert_eq!(
        depclean_list(&old_only),
        ["sys-kernel/gentoo-sources-3.2.21"]
    );

    let available_both = db(&[
        (
            "sys-kernel/gentoo-sources-3.0.53",
            metadata("8", "3.0.53", &[]),
        ),
        (
            "sys-kernel/gentoo-sources-3.2.21",
            metadata("8", "3.2.21", &[]),
        ),
    ]);
    let both = session(root.path(), available_both, installed, &[]);
    assert_eq!(depclean_list(&both), ["sys-kernel/gentoo-sources-3.0.53"]);
}

#[test]
fn depclean_orders_dependents_before_dependencies() {
    // All three ordered cleanlists are exact expectations from
    // test_depclean_order.py, including EAPI 8 IDEPEND.
    let cases = [
        (
            vec![
                (
                    "dev-libs/A-1",
                    metadata("5", "0", &[("RDEPEND", "dev-libs/B:0/0=")]),
                ),
                (
                    "dev-libs/B-1",
                    metadata("5", "0", &[("RDEPEND", "dev-libs/A")]),
                ),
                ("dev-libs/C-1", metadata("8", "0", &[])),
            ],
            vec!["dev-libs/A-1", "dev-libs/B-1"],
        ),
        (
            vec![
                ("dev-util/A-1", metadata("8", "0", &[])),
                (
                    "dev-libs/B-1",
                    metadata(
                        "8",
                        "0",
                        &[("IDEPEND", "dev-util/A"), ("RDEPEND", "dev-libs/B:0/0=")],
                    ),
                ),
                ("dev-libs/C-1", metadata("8", "0", &[])),
            ],
            vec!["dev-libs/B-1", "dev-util/A-1"],
        ),
        (
            vec![
                ("dev-util/A-1", metadata("8", "0", &[])),
                (
                    "dev-libs/B-1",
                    metadata(
                        "8",
                        "1",
                        &[("IDEPEND", "dev-util/A"), ("RDEPEND", "dev-libs/B:2/2=")],
                    ),
                ),
                (
                    "dev-libs/B-2",
                    metadata(
                        "8",
                        "2",
                        &[("IDEPEND", "dev-util/A"), ("RDEPEND", "dev-libs/B:1/1=")],
                    ),
                ),
                ("dev-libs/C-1", metadata("8", "0", &[])),
            ],
            vec!["dev-libs/B-2", "dev-libs/B-1", "dev-util/A-1"],
        ),
    ];

    for (packages, expected) in cases {
        let root = tempfile::tempdir().unwrap();
        write_world(root.path(), &["dev-libs/C"]);
        let installed = db(&packages);
        let available = installed.clone();
        let session = session(root.path(), available, installed, &[]);
        assert_eq!(depclean_list(&session), expected);
    }
}

#[test]
fn broken_dependency_check_reports_the_unsatisfied_installed_atom() {
    // test_broken_deps.py, bug 921333.
    let root = tempfile::tempdir().unwrap();
    let installed = db(&[
        ("dev-qt/qtcore-5.15.12", metadata("8", "5", &[])),
        (
            "dev-qt/qtxmlpatterns-5.15.11",
            metadata(
                "8",
                "5",
                &[
                    ("DEPEND", "=dev-qt/qtcore-5.15.11*"),
                    ("RDEPEND", "=dev-qt/qtcore-5.15.11*"),
                ],
            ),
        ),
        (
            "kde-frameworks/syntax-highlighting-5.113.0",
            metadata("8", "0", &[("DEPEND", ">=dev-qt/qtxmlpatterns-5.15.9:5")]),
        ),
    ]);
    let session = session(root.path(), PackageDb::new(), installed, &[]);

    assert_eq!(
        session.broken_dependencies(),
        BTreeMap::from([(
            "dev-qt/qtxmlpatterns-5.15.11".to_string(),
            set(&["=dev-qt/qtcore-5.15.11*"]),
        )])
    );
}

#[test]
fn targetroot_identity_plan_applies_root_deps_without_changing_single_root() {
    // test_targetroot.py: build deps run on the running root by default,
    // runtime deps use the target root, All duplicates build deps into target,
    // and Runtime omits build deps.
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    std::fs::create_dir_all(&target).unwrap();
    let available = db(&[
        (
            "dev-libs/A-1",
            metadata(
                "4",
                "0",
                &[("DEPEND", "dev-libs/B"), ("RDEPEND", "dev-libs/C")],
            ),
        ),
        ("dev-libs/B-1", metadata("8", "0", &[])),
        ("dev-libs/C-1", metadata("8", "0", &[])),
    ]);
    let target_session = Session {
        eroot: target,
        eprefix: String::new(),
        calling_environment: Default::default(),
        ..session(root.path(), available.clone(), PackageDb::new(), &[])
    };

    for (args, expected) in [
        (
            vec!["dev-libs/A"],
            vec![
                ("dev-libs/C-1", RootRole::Target),
                ("dev-libs/B-1", RootRole::Running),
                ("dev-libs/A-1", RootRole::Target),
            ],
        ),
        (
            vec!["--root-deps", "dev-libs/A"],
            vec![
                ("dev-libs/C-1", RootRole::Target),
                ("dev-libs/B-1", RootRole::Running),
                ("dev-libs/B-1", RootRole::Target),
                ("dev-libs/A-1", RootRole::Target),
            ],
        ),
        (
            vec!["--root-deps=rdeps", "dev-libs/A"],
            vec![
                ("dev-libs/C-1", RootRole::Target),
                ("dev-libs/A-1", RootRole::Target),
            ],
        ),
    ] {
        let request = EmergeRequest::parse(args).unwrap();
        let identities = target_session.resolve_identities(&request).unwrap();
        assert_eq!(
            identities
                .iter()
                .map(|identity| (identity.cpv.as_str(), identity.root))
                .collect::<Vec<_>>(),
            expected
        );
    }

    let single_root = session(root.path(), available, PackageDb::new(), &[]);
    let request = EmergeRequest::parse(["dev-libs/A"]).unwrap();
    assert!(
        single_root
            .resolve_identities(&request)
            .unwrap()
            .iter()
            .all(|identity| identity.root == RootRole::Running)
    );
}

#[test]
fn targetroot_running_install_satisfies_a_build_dependency_only() {
    // The python case in test_targetroot.py keeps equal CPVs distinct by root.
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    std::fs::create_dir_all(&target).unwrap();
    let package = metadata("8", "0", &[("BDEPEND", "~dev-lang/python-3.2")]);
    let available = db(&[("dev-lang/python-3.2", package.clone())]);
    let mut installed = PackageDb::new();
    installed.insert_candidate(PackageCandidate::new(
        PackageIdentity::new(
            "dev-lang/python-3.2",
            "test_repo",
            RootRole::Running,
            DbKind::Installed,
        ),
        package,
        0,
    ));
    let target_session = Session {
        eroot: target,
        eprefix: String::new(),
        calling_environment: Default::default(),
        ..session(root.path(), available, installed, &[])
    };
    let request = EmergeRequest::parse(["dev-lang/python"]).unwrap();

    assert_eq!(
        target_session
            .resolve_identities(&request)
            .unwrap()
            .iter()
            .map(|identity| (identity.cpv.as_str(), identity.root))
            .collect::<Vec<_>>(),
        [("dev-lang/python-3.2", RootRole::Target)]
    );
}

#[test]
fn unmerge_preview_preserves_upstream_target_expansion_order() {
    // Material ordered cases from test_unmerge_order.py. Duplicate and covered
    // targets add no second selected package; CP atoms expand in CPV order.
    let installed = db(&[
        ("c/x-1", metadata("8", "0", &[])),
        ("c/z-4", metadata("8", "0", &[])),
        ("c/z-5", metadata("8", "1", &[])),
        ("c/z-6", metadata("8", "2", &[])),
        ("c/zz-4", metadata("8", "0", &[])),
        ("c/zz-5", metadata("8", "1", &[])),
        ("c/zz-6", metadata("8", "2", &[])),
    ]);
    let cases = [
        (vec!["c/x-1", "c/x-1"], vec!["c/x-1"]),
        (vec!["c/z", "c/z-6"], vec!["c/z-4", "c/z-5", "c/z-6"]),
        (vec!["c/z-6", "c/z"], vec!["c/z-6", "c/z-4", "c/z-5"]),
        (
            vec!["c/z-4", "c/z-5", "c/z"],
            vec!["c/z-4", "c/z-5", "c/z-6"],
        ),
        (
            vec!["c/z", "c/zz"],
            vec!["c/z-4", "c/z-5", "c/z-6", "c/zz-4", "c/zz-5", "c/zz-6"],
        ),
    ];

    for (targets, expected) in cases {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), PackageDb::new(), installed.clone(), &[]);
        assert_eq!(
            session.unmerge_candidates(
                &targets
                    .iter()
                    .map(|target| (*target).to_string())
                    .collect::<Vec<_>>()
            ),
            expected
        );
    }
}
