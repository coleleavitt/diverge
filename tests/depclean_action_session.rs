//! Real `emerge --depclean` action behavior.
//!
//! Reference: `research/portage/lib/_emerge/actions.py::action_depclean`.

use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::PackageMetadata;
use diverge::executor::ContentEntry;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, contents).expect("write fixture");
}

fn record(root: &Path, cpv: &str, installed_path: &str) {
    write(&root.join(installed_path), cpv);
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some("0".into()),
            eapi: Some("8".into()),
            ..Default::default()
        },
        &[ContentEntry::File {
            path: installed_path.to_string(),
            protected: false,
        }],
    )
    .expect("record install");
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(&root.join("etc/portage/make.conf"), "ARCH=\"amd64\"\n");
    record(root, "dev-libs/keep-1", "usr/lib/libkeep.so");
    record(root, "dev-libs/orphan-1", "usr/lib/liborphan.so");
    write(&root.join("var/lib/portage/world"), "dev-libs/keep\n");
    dir
}

#[test]
fn depclean_without_pretend_unmerges_unreferenced_packages() {
    let dir = fixture();
    let root = dir.path();

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--depclean"]).expect("request");
    let report = session.dispatch(&request);

    assert!(
        report.contains(">>> Unmerging (1 of 1) dev-libs/orphan-1..."),
        "{report}"
    );
    assert!(!root.join("usr/lib/liborphan.so").exists());
    assert!(!root.join("var/db/pkg/dev-libs/orphan-1").exists());
    assert!(root.join("usr/lib/libkeep.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/keep-1").exists());
}

#[test]
fn depclean_pretend_only_reports_removals() {
    let dir = fixture();
    let root = dir.path();

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--depclean", "--pretend"]).expect("request");
    let report = session.dispatch(&request);

    assert!(
        report.contains("packages that would be unmerged"),
        "{report}"
    );
    assert!(report.contains("dev-libs/orphan-1"), "{report}");
    assert!(root.join("usr/lib/liborphan.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/orphan-1").exists());
}

#[test]
fn depclean_aborts_without_removing_packages_for_malformed_dependency_expression() {
    let dir = fixture();
    let root = dir.path();
    write(
        &root.join("var/db/pkg/dev-libs/orphan-1/RDEPEND"),
        "|| ( dev-libs/keep\n",
    );

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--depclean"]).expect("request");
    let report = session.dispatch(&request);

    assert!(
        report.contains("invalid RDEPEND metadata for dev-libs/orphan-1"),
        "{report}"
    );
    assert!(!report.contains(">>> Unmerging"), "{report}");
    assert!(root.join("usr/lib/libkeep.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/keep-1").exists());
    assert!(root.join("usr/lib/liborphan.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/orphan-1").exists());
}

#[test]
fn depclean_aborts_without_removing_packages_for_malformed_dependency_atom() {
    let dir = fixture();
    let root = dir.path();
    write(
        &root.join("var/db/pkg/dev-libs/keep-1/RDEPEND"),
        "disabled? ( not-an-atom )\n",
    );

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--depclean"]).expect("request");
    let report = session.dispatch(&request);

    assert!(
        report.contains(
            "invalid dependency atom \"not-an-atom\" in RDEPEND metadata for dev-libs/keep-1"
        ),
        "{report}"
    );
    assert!(!report.contains(">>> Unmerging"), "{report}");
    assert!(root.join("usr/lib/libkeep.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/keep-1").exists());
    assert!(root.join("usr/lib/liborphan.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/orphan-1").exists());
}

#[test]
fn targeted_depclean_does_not_remove_unrelated_orphans() {
    let dir = fixture();
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request =
        EmergeRequest::parse(["--depclean", "--pretend", "dev-libs/keep"]).expect("request");

    let report = session.dispatch(&request);

    assert!(!report.contains("dev-libs/orphan-1"), "{report}");
    assert!(root.join("usr/lib/liborphan.so").exists());
}

#[test]
fn depclean_refuses_host_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session = Session {
        config_root: dir.path().to_path_buf(),
        eroot: "/".into(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: Default::default(),
        available: Default::default(),
        installed: Default::default(),
        profile: None,
        repos: Vec::new(),
    };
    let request = EmergeRequest::parse(["--depclean"]).expect("request");

    assert!(
        session
            .dispatch(&request)
            .contains("refusing to depclean ROOT=/")
    );
}

// actions.py run_action expands removal-action targets with dep_expand against
// the installed database; cpv_expand raises AmbiguousPackageName for a short
// name that two installed categories provide.
#[test]
fn removal_actions_reject_ambiguous_short_names_on_stderr() {
    let dir = fixture();
    let root = dir.path();
    record(root, "app-misc/orphan-1", "usr/lib/liborphan2.so");

    let session = Session::load(root, root).expect("session");
    for args in [
        &["--depclean", "--pretend", "orphan"][..],
        &["--prune", "--pretend", "orphan"][..],
        &["--unmerge", "--pretend", "orphan"][..],
        &["--deselect", "--pretend", "orphan"][..],
    ] {
        let request = EmergeRequest::parse(args.iter().copied()).expect("request");
        let (stdout, stderr) = session.dispatch_streams(&request);
        assert_eq!(stdout, "", "{args:?}");
        assert_eq!(
            stderr,
            "!!! The short ebuild name \"orphan\" is ambiguous.  Please specify one of\n\
             !!! the following fully-qualified ebuild names instead:\n    \
             app-misc/orphan\n    dev-libs/orphan\n\n",
            "{args:?}"
        );
    }
}

// Two matches of which one is a virtual: cpv_expand assumes the non-virtual.
#[test]
fn removal_short_name_prefers_non_virtual_over_one_virtual() {
    let dir = fixture();
    let root = dir.path();
    record(root, "virtual/orphan-1", "usr/lib/liborphan2.so");

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--depclean", "--pretend", "orphan"]).expect("request");
    let (_, stderr) = session.dispatch_streams(&request);
    assert!(!stderr.contains("ambiguous"), "{stderr}");
}

// emerge aborts depclean with arguments and prune when @world is empty.
#[test]
fn depclean_and_prune_abort_on_empty_world_set() {
    let dir = fixture();
    let root = dir.path();
    std::fs::remove_file(root.join("var/lib/portage/world")).expect("remove world");

    let session = Session::load(root, root).expect("session");
    for args in [
        &["--depclean", "--pretend", "dev-libs/orphan"][..],
        &["--prune", "--pretend"][..],
    ] {
        let request = EmergeRequest::parse(args.iter().copied()).expect("request");
        let (stdout, stderr) = session.dispatch_streams(&request);
        assert_eq!(stdout, "", "{args:?}");
        assert_eq!(
            stderr,
            "!!! You have no system list.\n!!! You have no world file.\n\
             !!! Your @world set is empty.\n\
             !!! Aborting due to set configuration errors displayed above.\n",
            "{args:?}"
        );
    }
}

// actions.py run_action hands depclean and prune to action_uninstall, which
// checks the arguments itself: an argument that is no valid package atom is
// tried as `Atom(x, allow_repo=True, allow_wildcard=True)` and stands for
// every installed package it matches (`vardb.cpv_all()` with
// match_from_list); `files and not valid_atoms` returns 1 with no output.
#[test]
fn depclean_pretend_expands_wildcard_arguments_like_action_uninstall() {
    let dir = fixture();
    let root = dir.path();
    let session = Session::load(root, root).expect("session");

    let request =
        EmergeRequest::parse(["--depclean", "--pretend", "dev-libs/orph*"]).expect("request");
    let (stdout, stderr, status) = session.dispatch_streams_status(&request);
    assert_eq!(status, Some(0), "{stderr}");
    assert!(
        stdout.contains(" dev-libs/orphan\n    selected: 1 \n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("All selected packages: =dev-libs/orphan-1\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("dev-libs/keep-1"), "{stdout}");
    assert!(!stderr.contains("not a valid package atom"), "{stderr}");

    let request = EmergeRequest::parse(["--depclean", "--pretend", "app-misc/*"]).expect("request");
    assert_eq!(
        session.dispatch_streams_status(&request),
        (String::new(), String::new(), Some(1))
    );
}

// action_uninstall's ignore_missing_eq is only for clean, rage-clean and
// unmerge: depclean rejects a version without an operator with run_action's
// "is not a valid package atom" text.
#[test]
fn depclean_pretend_rejects_versions_without_operator() {
    let dir = fixture();
    let root = dir.path();
    let session = Session::load(root, root).expect("session");

    let request =
        EmergeRequest::parse(["--depclean", "--pretend", "dev-libs/orphan-1"]).expect("request");
    assert_eq!(
        session.dispatch_streams_status(&request),
        (
            String::new(),
            "!!! 'dev-libs/orphan-1' is not a valid package atom.\n\
             !!! Please check ebuild(5) for full details.\n"
                .to_string(),
            Some(1)
        )
    );
}

// run_action sends a real --depclean to action_uninstall too
// (actions.py:4418-4427, `elif emerge_config.action in ("clean",
// "depclean", "deselect", "prune", "unmerge", "rage-clean"):`), whose
// argument check (:2875-2878) aborts with the same text before anything is
// removed.
#[test]
fn real_depclean_rejects_versions_without_operator() {
    let dir = fixture();
    let root = dir.path();
    let session = Session::load(root, root).expect("session");

    let request = EmergeRequest::parse(["--depclean", "dev-libs/orphan-1"]).expect("request");
    assert_eq!(
        session.dispatch_streams_status(&request),
        (
            String::new(),
            "!!! 'dev-libs/orphan-1' is not a valid package atom.\n\
             !!! Please check ebuild(5) for full details.\n"
                .to_string(),
            Some(1)
        )
    );
    assert!(root.join("usr/lib/liborphan.so").exists());
}

// action_deselect also gets action_uninstall's valid_atoms: a wildcard stands
// for the installed cps it matches, and a short name is dep_expanded against
// the vardb before the world file is searched.
#[test]
fn deselect_pretend_takes_action_uninstall_arguments() {
    let dir = fixture();
    let root = dir.path();
    let session = Session::load(root, root).expect("session");

    for target in ["dev-libs/k*", "keep"] {
        let request = EmergeRequest::parse(["--deselect", "--pretend", target]).expect("request");
        let (stdout, stderr, _) = session.dispatch_streams_status(&request);
        assert_eq!(
            stdout, ">>> Would remove dev-libs/keep from \"world\" favorites file...\n",
            "{target}"
        );
        assert_eq!(stderr, "", "{target}");
    }
}

// action_uninstall sends a path argument to the owner lookup
// (actions.py:2822-2832, `lookup_owners.append(x)`), which diverge does not
// port; --deselect reports that instead of matching nothing.
#[test]
fn deselect_reports_unported_path_arguments() {
    let dir = fixture();
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let path = root.join("usr/lib/libkeep.so");
    let request =
        EmergeRequest::parse(["--deselect", "--pretend", path.to_str().unwrap()]).expect("request");
    let (stdout, stderr, status) = session.dispatch_streams_status(&request);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "!!! diverge does not support path arguments for --deselect yet (owner lookup)\n"
    );
    assert_eq!(status, Some(1));
}
