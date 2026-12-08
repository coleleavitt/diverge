use std::fs;
use std::path::Path;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::session::Session;

fn unstable_session(root: &Path) -> Session {
    let mut available = PackageDb::new();
    available.insert(
        "app-misc/unstable-1",
        PackageMetadata {
            slot: Some("0".to_string()),
            repo: Some("gentoo".to_string()),
            eapi: Some("8".to_string()),
            keywords: vec!["~amd64".to_string()],
            ..PackageMetadata::default()
        },
    );
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    }
}

#[test]
fn autounmask_only_reports_keyword_changes_without_merging() {
    let root = tempfile::tempdir().unwrap();
    let session = unstable_session(root.path());
    let request =
        diverge::parse(["--autounmask=y", "--autounmask-only=y", "app-misc/unstable"]).unwrap();

    let output = session.dispatch(&request);

    assert!(output.contains("=app-misc/unstable-1 ~amd64"), "{output}");
    assert!(!root.path().join("var/db/pkg").exists());
}

#[test]
fn autounmask_write_persists_deduplicated_keywords_and_stops() {
    let root = tempfile::tempdir().unwrap();
    let session = unstable_session(root.path());
    let request = diverge::parse([
        "--autounmask=y",
        "--autounmask-write=y",
        "app-misc/unstable",
    ])
    .unwrap();

    let first = session.dispatch(&request);
    let second = session.dispatch(&request);

    assert!(first.contains("package.accept_keywords"), "{first}");
    assert!(second.contains("package.accept_keywords"), "{second}");
    let content =
        fs::read_to_string(root.path().join("etc/portage/package.accept_keywords")).unwrap();
    assert_eq!(content, "=app-misc/unstable-1 ~amd64\n");
    assert!(!root.path().join("var/db/pkg").exists());
}

/// Portage's backtrack_depgraph (what --pretend and ResolverPlayground run)
/// only records the keyword change for --autounmask-continue: the run fails,
/// lists the change and keeps its merge list. Only actions.py action_build
/// resolves again after writing the change.
#[test]
fn autounmask_continue_does_not_relax_the_depgraph_run() {
    let root = tempfile::tempdir().unwrap();
    let session = unstable_session(root.path());
    let request = diverge::parse([
        "--autounmask=y",
        "--autounmask-continue=y",
        "app-misc/unstable",
    ])
    .unwrap();

    let outcome = session.resolve(&request);

    assert!(!outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(outcome.unstable_keywords, ["app-misc/unstable-1"]);
    assert_eq!(outcome.mergelist, ["app-misc/unstable-1"]);
}

/// The merge action applies the change it wrote, the way action_build re-runs
/// the depgraph after --autounmask-continue.
#[test]
fn autounmask_continue_applied_relaxes_the_rerun() {
    let root = tempfile::tempdir().unwrap();
    let session = unstable_session(root.path());
    let mut request = diverge::parse([
        "--autounmask=y",
        "--autounmask-continue=y",
        "app-misc/unstable",
    ])
    .unwrap();
    request.options.autounmask_continue_applied = true;

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(outcome.mergelist, ["app-misc/unstable-1"]);
}

/// create_depgraph_params: without an explicit --autounmask=y (or
/// --autounmask-keep-keywords=n) the autounmask levels never allow unstable
/// keywords, whether or not --autounmask-write/-only/-continue is given; the
/// argument stays masked and nothing is merged.
#[test]
fn keyword_changes_need_explicit_autounmask_or_keep_keywords_n() {
    let root = tempfile::tempdir().unwrap();
    let session = unstable_session(root.path());
    for options in [
        &[][..],
        &["--autounmask-continue=y"][..],
        &["--autounmask-write=y", "--pretend"][..],
        &["--autounmask-only=y"][..],
        &["--autounmask=y", "--autounmask-keep-keywords=y"][..],
    ] {
        let mut args: Vec<&str> = options.to_vec();
        args.push("app-misc/unstable");
        let outcome = session.resolve(&diverge::parse(args).unwrap());
        assert!(
            outcome.unstable_keywords.is_empty(),
            "{options:?}: {outcome:?}"
        );
        assert!(outcome.mergelist.is_empty(), "{options:?}: {outcome:?}");
        assert!(!outcome.is_success(), "{options:?}: {outcome:?}");
    }
    for options in [
        &["--autounmask=y"][..],
        &["--autounmask-keep-keywords=n"][..],
        &["--autounmask-continue=y", "--autounmask-keep-keywords=n"][..],
    ] {
        let mut args: Vec<&str> = options.to_vec();
        args.push("app-misc/unstable");
        let outcome = session.resolve(&diverge::parse(args).unwrap());
        assert_eq!(
            outcome.unstable_keywords,
            ["app-misc/unstable-1"],
            "{options:?}"
        );
        assert_eq!(outcome.mergelist, ["app-misc/unstable-1"], "{options:?}");
    }
}

fn keyword_session(root: &Path, packages: &[(&str, &str, &str)]) -> Session {
    let mut available = PackageDb::new();
    for (cpv, keyword, rdepend) in packages {
        available.insert(
            *cpv,
            PackageMetadata {
                slot: Some("0".to_string()),
                repo: Some("gentoo".to_string()),
                eapi: Some("8".to_string()),
                keywords: vec![keyword.to_string()],
                deps: [("RDEPEND".to_string(), rdepend.to_string())]
                    .into_iter()
                    .collect(),
                ..PackageMetadata::default()
            },
        );
    }
    Session {
        available,
        ..unstable_session(root)
    }
}

/// depgraph._select_pkg_highest_available_imp only tries the autounmask
/// levels when the selection without one found nothing: an atom matched by a
/// stable version and a higher ~arch one keeps the stable version and records
/// no keyword change for it, while the ~arch-only dependency gets one.
#[test]
fn autounmask_keeps_the_stable_match_when_one_exists() {
    let root = tempfile::tempdir().unwrap();
    let session = keyword_session(
        root.path(),
        &[
            ("sys-apps/parent-1", "amd64", "sys-apps/both sys-apps/edge"),
            ("sys-apps/both-1", "amd64", ""),
            ("sys-apps/both-2", "~amd64", ""),
            ("sys-apps/edge-1", "~amd64", ""),
        ],
    );
    let request = diverge::parse(["--autounmask=y", "sys-apps/parent"]).unwrap();

    let outcome = session.resolve(&request);

    assert!(!outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(outcome.unstable_keywords, ["sys-apps/edge-1"]);
    assert!(
        outcome.mergelist.iter().any(|cpv| cpv == "sys-apps/both-1"),
        "{outcome:?}"
    );
    assert!(
        !outcome.mergelist.iter().any(|cpv| cpv == "sys-apps/both-2"),
        "{outcome:?}"
    );
}

/// dep_zapdeps counts an || choice all_available only when the depgraph's
/// _dep_check_composite_db finds a package _pkg_visibility_check accepts
/// without an autounmask_level (or one already in the graph), so in
/// `|| ( ~arch-only stable )` the stable choice wins and only the other
/// dependency gets a keyword change.
#[test]
fn autounmask_prefers_the_any_of_choice_visible_without_a_keyword_change() {
    let root = tempfile::tempdir().unwrap();
    let session = keyword_session(
        root.path(),
        &[
            (
                "sys-apps/parent-1",
                "amd64",
                "|| ( sys-apps/testing sys-apps/steady ) sys-apps/edge",
            ),
            ("sys-apps/testing-1", "~amd64", ""),
            ("sys-apps/steady-1", "amd64", ""),
            ("sys-apps/edge-1", "~amd64", ""),
        ],
    );
    let request = diverge::parse(["--autounmask=y", "sys-apps/parent"]).unwrap();

    let outcome = session.resolve(&request);

    assert!(!outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(outcome.unstable_keywords, ["sys-apps/edge-1"]);
    assert!(
        outcome
            .mergelist
            .iter()
            .any(|cpv| cpv == "sys-apps/steady-1"),
        "{outcome:?}"
    );
    assert!(
        !outcome
            .mergelist
            .iter()
            .any(|cpv| cpv == "sys-apps/testing-1"),
        "{outcome:?}"
    );
}

#[test]
fn explicit_autounmask_no_disables_autounmask_only() {
    let root = tempfile::tempdir().unwrap();
    let session = unstable_session(root.path());
    let request =
        diverge::parse(["--autounmask=n", "--autounmask-only=y", "app-misc/unstable"]).unwrap();

    let output = session.dispatch(&request);

    assert!(!output.contains("=app-misc/unstable-1 ~amd64"), "{output}");
    // Portage _show_unsatisfied_dep's masked_packages branch.
    assert!(
        output.contains("- app-misc/unstable-1::gentoo (masked by: ~amd64 keyword)"),
        "{output}"
    );

    // A package with no ebuild at all is still reported as unsatisfiable.
    let request =
        diverge::parse(["--autounmask=n", "--autounmask-only=y", "app-misc/absent"]).unwrap();
    let output = session.dispatch(&request);
    assert!(output.contains("no ebuilds to satisfy"), "{output}");
}

#[test]
fn unsupported_autounmask_change_categories_are_reported() {
    let root = tempfile::tempdir().unwrap();
    let session = unstable_session(root.path());
    let request =
        diverge::parse(["--autounmask=y", "--autounmask-use=y", "app-misc/unstable"]).unwrap();

    let output = session.dispatch(&request);

    assert!(output.contains("--autounmask-use"), "{output}");
    assert!(output.contains("not yet wired"), "{output}");
}

#[cfg(unix)]
#[test]
fn configured_sync_runs_repo_hooks_per_repo_and_global_hooks_once() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let mut repos = String::new();
    for name in ["first", "second"] {
        let source = root.path().join(format!("source-{name}"));
        let destination = root.path().join("var/db/repos").join(name);
        write(&source.join("profiles/repo_name"), &format!("{name}\n"));
        repos.push_str(&format!(
            "[{name}]\nlocation = {}\nsync-type = local\nsync-uri = {}\n\n",
            destination.display(),
            source.display()
        ));
    }
    write(&root.path().join("etc/portage/repos.conf"), &repos);
    let repo_hook = root.path().join("etc/portage/repo.postsync.d/50-record");
    write(
        &repo_hook,
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"${PORTAGE_CONFIGROOT}/repo-hooks\"\n",
    );
    fs::set_permissions(&repo_hook, fs::Permissions::from_mode(0o755)).unwrap();
    let global_hook = root.path().join("etc/portage/postsync.d/50-record");
    write(
        &global_hook,
        "#!/bin/sh\nprintf 'global\\n' >> \"${PORTAGE_CONFIGROOT}/global-hooks\"\n",
    );
    fs::set_permissions(&global_hook, fs::Permissions::from_mode(0o755)).unwrap();

    let session = Session::load(root.path(), root.path()).unwrap();
    let output = session.dispatch(&diverge::parse(["--sync"]).unwrap());

    // SyncRepos._sync's rmessage (portage/emaint/modules/sync/sync.py:418-425).
    assert!(
        output.contains(
            "Action: sync for repo: first, returned code = 0\nAction: sync for repo: second, returned code = 0\n"
        ),
        "{output}"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("repo-hooks")).unwrap(),
        "first\nsecond\n"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("global-hooks")).unwrap(),
        "global\n"
    );
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Portage's _backtrack_depgraph stops when need_config_change finds the
/// keyword change the run recorded (_needed_unstable_keywords), also when that
/// run failed on a missing dependency: the session must not mask the parent
/// and rerun, so the change and the failure stay reported.
#[test]
fn recorded_keyword_change_stops_the_session_backtrack() {
    let root = tempfile::tempdir().unwrap();
    let mut session = unstable_session(root.path());
    let meta = |keywords: &str, rdepend: Option<&str>| PackageMetadata {
        slot: Some("0".to_string()),
        repo: Some("gentoo".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec![keywords.to_string()],
        deps: rdepend
            .map(|atom| {
                [("RDEPEND".to_string(), atom.to_string())]
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default(),
        ..PackageMetadata::default()
    };
    session
        .available
        .insert("app-misc/top-1", meta("amd64", None));
    session
        .available
        .insert("app-misc/top-2", meta("amd64", Some("app-misc/unstable")));
    session.available.insert(
        "app-misc/unstable-1",
        meta("~amd64", Some("app-misc/missing")),
    );
    let request = diverge::parse(["--pretend", "--autounmask=y", "app-misc/top"]).unwrap();

    let outcome = session.resolve(&request);

    assert!(!outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(outcome.unstable_keywords, ["app-misc/unstable-1"]);
    assert!(
        !outcome.mergelist.contains(&"app-misc/top-1".to_string()),
        "outcome: {outcome:?}"
    );
}

/// A USE-only autounmask run is not sent through the session's
/// portage_backtrack: Portage's need_config_change (_have_autounmask_changes
/// counts _needed_use_config_changes) stops _backtrack_depgraph after the run
/// that recorded the change, so the newest parent stays in the graph, the USE
/// change is listed and no backtrack step is counted.
#[test]
fn use_only_autounmask_change_does_not_backtrack_in_the_session() {
    let root = tempfile::tempdir().unwrap();
    let mut session = unstable_session(root.path());
    let meta = |rdepend: Option<&str>, iuse: &[&str]| PackageMetadata {
        slot: Some("0".to_string()),
        repo: Some("gentoo".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        iuse: iuse.iter().map(|flag| flag.to_string()).collect(),
        deps: rdepend
            .map(|atom| {
                [("RDEPEND".to_string(), atom.to_string())]
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default(),
        ..PackageMetadata::default()
    };
    session.available.insert("app-misc/top-1", meta(None, &[]));
    session
        .available
        .insert("app-misc/top-2", meta(Some("app-misc/lib[foo]"), &[]));
    session
        .available
        .insert("app-misc/lib-1", meta(None, &["foo"]));
    let request = diverge::parse(["--pretend", "app-misc/top"]).unwrap();

    let output = session.dispatch(&request);

    assert!(output.contains("backtrack: 0/20"), "{output}");
    assert!(
        output.contains("The following USE changes are necessary"),
        "{output}"
    );
    assert!(output.contains("app-misc/lib-1 foo"), "{output}");
    assert!(!output.contains("app-misc/top-1"), "{output}");
}
