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

#[test]
fn autounmask_continue_relaxes_the_current_resolution() {
    let root = tempfile::tempdir().unwrap();
    let session = unstable_session(root.path());
    let request = diverge::parse([
        "--autounmask=y",
        "--autounmask-continue=y",
        "app-misc/unstable",
    ])
    .unwrap();

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(outcome.mergelist, ["app-misc/unstable-1"]);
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

    assert!(output.contains("2 synced, 0 failed"), "{output}");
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
