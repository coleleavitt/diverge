use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::ResolveFailure;
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::Session;

fn metadata(repo: &str, slot: &str, deps: &[(&str, &str)]) -> PackageMetadata {
    PackageMetadata {
        slot: Some(slot.to_string()),
        sub_slot: Some(slot.to_string()),
        repo: Some(repo.to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        deps: deps
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect::<BTreeMap<_, _>>(),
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

fn session(root: &Path, available: PackageDb, installed: PackageDb) -> Session {
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        calling_environment: Default::default(),
        variables: HashMap::from([("ARCH".to_string(), "amd64".to_string())]),
        available,
        installed,
        profile: None,
        repos: Vec::new(),
    }
}

#[test]
fn resolver_options_map_to_the_existing_typed_policies() {
    let root = tempfile::tempdir().unwrap();
    let session = session(root.path(), PackageDb::new(), PackageDb::new());
    let request = EmergeRequest::parse([
        "--changed-deps=y",
        "--dynamic-deps=n",
        "--backtrack=3",
        "--rebuilt-binaries=y",
        "--rebuilt-binaries-timestamp=42",
        "--rebuild-if-new-slot=n",
        "--rebuild-if-unbuilt=y",
        "app-misc/example",
    ])
    .unwrap();

    let params = session.resolve_params(&request);

    assert!(params.changed_deps);
    assert!(!params.dynamic_deps);
    assert_eq!(params.backtrack_limit, 3);
    assert!(params.rebuilt_binaries);
    assert_eq!(params.rebuilt_binaries_timestamp, Some(42));
    assert!(!params.rebuild.if_new_slot);
    assert!(params.rebuild.if_unbuilt);

    let revision = EmergeRequest::parse(["--rebuild-if-new-rev=y", "app-misc/example"]).unwrap();
    assert!(session.resolve_params(&revision).rebuild.if_new_revision);
    let version = EmergeRequest::parse(["--rebuild-if-new-ver=y", "app-misc/example"]).unwrap();
    assert!(session.resolve_params(&version).rebuild.if_new_version);
}

#[test]
fn repo_slot_and_reinstall_atom_controls_force_same_cpv_reinstalls() {
    let root = tempfile::tempdir().unwrap();
    let available = db(&[("app-misc/demo-1", metadata("new", "1", &[]))]);

    for (option, installed_metadata) in [
        ("--newrepo", metadata("old", "1", &[])),
        ("--changed-slot=y", metadata("new", "0", &[])),
        ("--reinstall-atoms=app-misc/demo", metadata("new", "1", &[])),
    ] {
        let installed = db(&[("app-misc/demo-1", installed_metadata)]);
        let session = session(root.path(), available.clone(), installed);
        let request = EmergeRequest::parse([option, "--selective", "app-misc/demo"]).unwrap();
        let outcome = session.resolve(&request);

        assert_eq!(outcome.error, None, "{option}: {outcome:?}");
        assert_eq!(outcome.mergelist, ["app-misc/demo-1"], "{option}");
    }
}

#[test]
fn useoldpkg_atoms_keep_the_matching_installed_version_during_update() {
    let root = tempfile::tempdir().unwrap();
    let available = db(&[
        ("app-misc/demo-1", metadata("gentoo", "0", &[])),
        ("app-misc/demo-2", metadata("gentoo", "0", &[])),
    ]);
    let installed = db(&[("app-misc/demo-1", metadata("gentoo", "0", &[]))]);
    let session = session(root.path(), available, installed);
    let request = EmergeRequest::parse([
        "--update",
        "--useoldpkg-atoms=app-misc/demo",
        "app-misc/demo",
    ])
    .unwrap();

    let outcome = session.resolve(&request);

    assert_eq!(outcome.error, None, "{outcome:?}");
    assert!(outcome.mergelist.is_empty(), "{outcome:?}");
}

#[test]
fn dynamic_deps_uses_current_source_metadata_only_when_enabled() {
    let root = tempfile::tempdir().unwrap();
    let available = db(&[
        (
            "app-misc/parent-1",
            metadata("gentoo", "0", &[("RDEPEND", "app-misc/new-dep")]),
        ),
        ("app-misc/new-dep-1", metadata("gentoo", "0", &[])),
    ]);
    let installed = db(&[("app-misc/parent-1", metadata("gentoo", "0", &[]))]);
    let session = session(root.path(), available, installed);

    let enabled =
        EmergeRequest::parse(["--update", "--deep", "--dynamic-deps=y", "app-misc/parent"])
            .unwrap();
    assert_eq!(session.resolve(&enabled).mergelist, ["app-misc/new-dep-1"]);

    let disabled =
        EmergeRequest::parse(["--update", "--deep", "--dynamic-deps=n", "app-misc/parent"])
            .unwrap();
    assert!(session.resolve(&disabled).mergelist.is_empty());
}

/// Portage's `create_depgraph_params` turns dynamic deps on unless
/// `--dynamic-deps=n`, and `FakeVartree._apply_dynamic_deps` takes only the
/// dependency keys from the ebuild: conditionals still follow the installed
/// USE.
#[test]
fn dynamic_deps_are_on_by_default_and_keep_installed_use() {
    let root = tempfile::tempdir().unwrap();
    let mut live_parent = metadata("gentoo", "0", &[("RDEPEND", "bar? ( app-misc/new-dep )")]);
    live_parent.iuse = vec!["bar".to_string()];
    let mut installed_parent = metadata("gentoo", "0", &[]);
    installed_parent.iuse = vec!["bar".to_string()];
    installed_parent.use_enabled = vec!["bar".to_string()];
    let available = db(&[
        ("app-misc/parent-1", live_parent),
        ("app-misc/new-dep-1", metadata("gentoo", "0", &[])),
    ]);
    let installed = db(&[("app-misc/parent-1", installed_parent)]);
    let session = session(root.path(), available, installed);

    let request = EmergeRequest::parse(["--update", "--deep", "app-misc/parent"]).unwrap();
    let outcome = session.resolve(&request);
    assert_eq!(outcome.error, None, "{outcome:?}");
    assert_eq!(outcome.mergelist, ["app-misc/new-dep-1"], "{outcome:?}");
}

/// `find_built_slot_operator_atoms`: the installed package's built
/// `:slot/sub-slot=` atoms are appended to the live deps, so a sub-slot
/// upgrade still rebuilds the installed consumer.
#[test]
fn dynamic_deps_keep_built_slot_operator_atoms() {
    let root = tempfile::tempdir().unwrap();
    let mut lib1 = metadata("gentoo", "0", &[]);
    lib1.sub_slot = Some("1".to_string());
    let mut lib2 = metadata("gentoo", "0", &[]);
    lib2.sub_slot = Some("2".to_string());
    let available = db(&[
        (
            "app-misc/parent-1",
            metadata("gentoo", "0", &[("RDEPEND", "app-misc/lib")]),
        ),
        ("app-misc/lib-1", lib1.clone()),
        ("app-misc/lib-2", lib2),
    ]);
    let installed = db(&[
        (
            "app-misc/parent-1",
            metadata("gentoo", "0", &[("RDEPEND", "app-misc/lib:0/1=")]),
        ),
        ("app-misc/lib-1", lib1),
    ]);
    let session = session(root.path(), available, installed);

    let request = EmergeRequest::parse(["--update", "--deep", "app-misc/parent"]).unwrap();
    let outcome = session.resolve(&request);
    assert_eq!(outcome.error, None, "{outcome:?}");
    assert_eq!(
        outcome.mergelist,
        ["app-misc/lib-2", "app-misc/parent-1"],
        "{outcome:?}"
    );
}

#[test]
fn complete_graph_if_new_ver_runs_only_when_enabled() {
    let root = tempfile::tempdir().unwrap();
    let available = db(&[("sys-libs/provider-3", metadata("gentoo", "0", &[]))]);
    let installed = db(&[
        ("sys-libs/provider-1", metadata("gentoo", "0", &[])),
        (
            "app-misc/consumer-1",
            metadata("gentoo", "0", &[("RDEPEND", "<sys-libs/provider-2")]),
        ),
    ]);
    let session = session(root.path(), available, installed);

    let automatic = EmergeRequest::parse([
        "--update",
        "--complete-graph-if-new-ver=y",
        "sys-libs/provider",
    ])
    .unwrap();
    assert!(matches!(
        session.resolve(&automatic).error,
        Some(ResolveFailure::CompleteGraphBreakage { .. })
    ));

    let disabled = EmergeRequest::parse([
        "--update",
        "--complete-graph-if-new-ver=n",
        "--rebuild-if-new-slot=n",
        "sys-libs/provider",
    ])
    .unwrap();
    let outcome = session.resolve(&disabled);
    assert_eq!(outcome.error, None, "{outcome:?}");
    assert_eq!(outcome.mergelist, ["sys-libs/provider-3"]);
}

#[test]
fn changed_deps_report_warns_without_scheduling_a_rebuild() {
    let root = tempfile::tempdir().unwrap();
    let available = db(&[
        (
            "app-misc/parent-1",
            metadata("gentoo", "0", &[("RDEPEND", "app-misc/new-dep")]),
        ),
        ("app-misc/new-dep-1", metadata("gentoo", "0", &[])),
    ]);
    let installed = db(&[("app-misc/parent-1", metadata("gentoo", "0", &[]))]);
    let session = session(root.path(), available, installed);
    let request = EmergeRequest::parse([
        "--pretend",
        "--selective",
        "--dynamic-deps=n",
        "--changed-deps-report=y",
        "app-misc/parent",
    ])
    .unwrap();

    let output = session.dispatch(&request);

    assert!(
        output.contains("dependency change(s) without revision bump"),
        "{output}"
    );
    assert!(output.contains("app-misc/parent-1::gentoo"), "{output}");
    assert!(!output.contains("not yet wired"), "{output}");
}

#[test]
fn depclean_lib_check_keeps_the_only_provider_for_a_retained_consumer() {
    let root = tempfile::tempdir().unwrap();
    let provider = metadata(
        "gentoo",
        "0",
        &[(
            "NEEDED.ELF.2",
            "X86_64;/usr/lib/libdemo.so.1;libdemo.so.1;;;x86_64",
        )],
    );
    let consumer = metadata(
        "gentoo",
        "0",
        &[(
            "NEEDED.ELF.2",
            "X86_64;/usr/bin/consumer;;;libdemo.so.1;x86_64",
        )],
    );
    let installed = db(&[
        ("dev-libs/provider-1", provider.clone()),
        ("app-misc/consumer-1", consumer.clone()),
    ]);
    let session = session(
        root.path(),
        db(&[
            ("dev-libs/provider-1", provider),
            ("app-misc/consumer-1", consumer),
        ]),
        installed,
    );
    write_world(root.path(), &["app-misc/consumer"]);

    let checked = EmergeRequest::parse(["--depclean", "--pretend"]).unwrap();
    assert!(
        !session
            .depclean_report(&checked)
            .contains("dev-libs/provider-1")
    );

    let disabled =
        EmergeRequest::parse(["--depclean", "--pretend", "--depclean-lib-check=n"]).unwrap();
    assert!(
        session
            .depclean_report(&disabled)
            .contains("dev-libs/provider-1")
    );
}

struct CompileFailure;

impl PhaseSpawner for CompileFailure {
    fn run_phase(&mut self, phase: Phase, _environment: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            phase,
            success: phase != Phase::SrcCompile,
            message: None,
        }
    }
}

#[test]
fn fail_clean_removes_the_failed_package_build_directory() {
    let root = tempfile::tempdir().unwrap();
    let session = session(
        root.path(),
        db(&[("app-misc/demo-1", metadata("gentoo", "0", &[]))]),
        PackageDb::new(),
    );
    let request = EmergeRequest::parse(["--fail-clean=y", "app-misc/demo"]).unwrap();

    let report = session
        .merge_action(&request, &mut CompileFailure, |_| None)
        .unwrap();

    assert_eq!(report.failed.as_deref(), Some("app-misc/demo-1"));
    assert!(!root.path().join("var/tmp/portage/app-misc/demo-1").exists());
}

fn write_world(root: &Path, atoms: &[&str]) {
    let path = root.join("var/lib/portage/world");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, atoms.join("\n") + "\n").unwrap();
}

/// Portage's `create_depgraph_params`: "bdeps" is the --with-bdeps value,
/// else "auto" unless --with-bdeps-auto=n or --usepkg (which emerge_main adds
/// for --getbinpkg too). `depgraph._add_pkg_deps` only traverses an installed
/// package's DEPEND/BDEPEND (optional priority) for "y" and "auto"; otherwise
/// they are ignored deps, so --deep does not update them.
#[test]
fn installed_build_deps_follow_the_bdeps_param() {
    let root = tempfile::tempdir().unwrap();
    let available = db(&[
        (
            "dev-util/host-1",
            metadata("gentoo", "0", &[("BDEPEND", "dev-util/maker")]),
        ),
        ("dev-util/maker-1", metadata("gentoo", "0", &[])),
        ("dev-util/maker-2", metadata("gentoo", "0", &[])),
    ]);
    let installed = db(&[
        (
            "dev-util/host-1",
            metadata("gentoo", "0", &[("BDEPEND", "dev-util/maker")]),
        ),
        ("dev-util/maker-1", metadata("gentoo", "0", &[])),
    ]);
    let session = session(root.path(), available, installed);

    for extra in [None, Some("--with-bdeps=y"), Some("--with-bdeps-auto=n")]
        .into_iter()
        .chain([
            Some("--with-bdeps=n"),
            Some("--usepkg"),
            Some("--usepkgonly"),
            Some("--getbinpkg"),
        ])
    {
        let mut args = vec!["--update", "--deep"];
        args.extend(extra);
        args.push("dev-util/host");
        let request = EmergeRequest::parse(args).unwrap();
        let params = session.resolve_params(&request);
        let traversed = matches!(extra, None | Some("--with-bdeps=y"));
        assert_eq!(params.built_build_deps, traversed, "{extra:?}");
        let outcome = session.resolve(&request);
        assert_eq!(outcome.error, None, "{extra:?}: {outcome:?}");
        let expected: &[&str] = if traversed {
            &["dev-util/maker-2"]
        } else {
            &[]
        };
        assert_eq!(outcome.mergelist, expected, "{extra:?}: {outcome:?}");
    }
}

/// Portage's `create_depgraph_params` sets "selective" for --update,
/// --newrepo, --newuse, --reinstall, --noreplace, --changed-deps,
/// --changed-slot and --selective; --reinstall-atoms is not among them, so an
/// installed argument is still reinstalled with it.
#[test]
fn reinstall_atoms_do_not_imply_selective() {
    let root = tempfile::tempdir().unwrap();
    let available = db(&[
        ("dev-util/host-1", metadata("gentoo", "0", &[])),
        ("dev-util/other-1", metadata("gentoo", "0", &[])),
    ]);
    let installed = db(&[("dev-util/host-1", metadata("gentoo", "0", &[]))]);
    let session = session(root.path(), available, installed);

    let request =
        EmergeRequest::parse(["--reinstall-atoms=dev-util/other", "dev-util/host"]).unwrap();
    assert!(!session.resolve_params(&request).selective);
    let outcome = session.resolve(&request);
    assert_eq!(outcome.error, None, "{outcome:?}");
    assert_eq!(outcome.mergelist, ["dev-util/host-1"], "{outcome:?}");

    for option in [
        "--newrepo",
        "--changed-deps=y",
        "--changed-slot=y",
        "--noreplace",
    ] {
        let request = EmergeRequest::parse([option, "dev-util/host"]).unwrap();
        assert!(session.resolve_params(&request).selective, "{option}");
    }
}

/// Portage's `create_depgraph_params` pops "selective" for --emptytree
/// (`if "--emptytree" in myopts: ... myparams.pop("selective", None)`) and,
/// last of all, for --selective=n (`if myopts.get("--selective") == "n":
/// myparams.pop("selective", None)`), whatever implied it. Without
/// "selective" an argument installed at its best version is reinstalled.
#[test]
fn popped_selective_reinstalls_an_installed_argument() {
    let root = tempfile::tempdir().unwrap();
    let available = db(&[("dev-util/kept-1", metadata("gentoo", "0", &[]))]);
    let installed = db(&[("dev-util/kept-1", metadata("gentoo", "0", &[]))]);
    let session = session(root.path(), available, installed);

    for args in [
        ["--update", "--selective=n", "dev-util/kept"],
        ["--newuse", "--selective=n", "dev-util/kept"],
        ["--noreplace", "--selective=n", "dev-util/kept"],
        ["--emptytree", "--noreplace", "dev-util/kept"],
    ] {
        let request = EmergeRequest::parse(args).unwrap();
        let params = session.resolve_params(&request);
        assert!(params.selective_dropped, "{args:?}");
        assert!(!params.selective, "{args:?}");
        let outcome = session.resolve(&request);
        assert_eq!(outcome.error, None, "{args:?}: {outcome:?}");
        assert_eq!(
            outcome.mergelist,
            ["dev-util/kept-1"],
            "{args:?}: {outcome:?}"
        );
    }

    // The control: --update alone keeps "selective" and merges nothing.
    let request = EmergeRequest::parse(["--update", "dev-util/kept"]).unwrap();
    assert!(!session.resolve_params(&request).selective_dropped);
    let outcome = session.resolve(&request);
    assert_eq!(outcome.error, None, "{outcome:?}");
    assert!(outcome.mergelist.is_empty(), "{outcome:?}");
}
