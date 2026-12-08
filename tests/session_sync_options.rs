use std::fs;
use std::path::Path;

use diverge::session::Session;
use md5::{Digest, Md5};
use tar::{Builder, Header};

#[cfg(unix)]
#[test]
fn emerge_sync_runs_config_root_postsync_hooks() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("var/db/repos/gentoo");
    write(&source.join("profiles/repo_name"), "gentoo\n");
    write(&source.join("metadata/timestamp"), "2026-07-10\n");
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\nsync-type = local\nsync-uri = {}\nsync-hooks-only-on-change = true\n",
            destination.display(),
            source.display()
        ),
    );
    let hook = root.path().join("etc/portage/repo.postsync.d/50-record");
    write(
        &hook,
        "#!/bin/sh\nprintf '%s\\n%s\\n%s\\n' \"$1\" \"$2\" \"$3\" > \"${PORTAGE_CONFIGROOT}/hook-ran\"\n",
    );
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--sync"]).unwrap();
    let output = session.dispatch(&request);

    // SyncRepos._sync's rmessage (portage/emaint/modules/sync/sync.py:418-425).
    assert!(
        output.contains("Action: sync for repo: gentoo, returned code = 0\n"),
        "{output}"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("hook-ran")).unwrap(),
        format!("gentoo\n{}\n{}\n", source.display(), destination.display())
    );
}

#[cfg(unix)]
#[test]
fn sync_jobs_respect_parallel_fetch_masters_auto_sync_and_aliases() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("etc/portage/make.conf"),
        "FEATURES=\"parallel-fetch\"\n",
    );
    let mut sections = String::new();
    for (name, masters, auto_sync, aliases) in [
        ("master", "", "yes", ""),
        ("independent", "", "yes", ""),
        ("child", "master", "yes", ""),
        ("manual", "", "no", "manual-alias"),
    ] {
        let source = root.path().join(format!("source-{name}"));
        let destination = root.path().join(format!("var/db/repos/{name}"));
        write(&source.join("profiles/repo_name"), &format!("{name}\n"));
        sections.push_str(&format!(
            "[{name}]\nlocation = {}\nsync-type = local\nsync-uri = {}\nmasters = {masters}\nauto-sync = {auto_sync}\naliases = {aliases}\n\n",
            destination.display(),
            source.display(),
        ));
    }
    write(&root.path().join("etc/portage/repos.conf"), &sections);

    let hook = root.path().join("etc/portage/repo.postsync.d/50-order");
    write(
        &hook,
        "#!/bin/sh\nset -eu\ncase \"$1\" in\n  master|independent)\n    : > \"$PORTAGE_CONFIGROOT/$1.started\"\n    tries=0\n    while [ ! -e \"$PORTAGE_CONFIGROOT/master.started\" ] || [ ! -e \"$PORTAGE_CONFIGROOT/independent.started\" ]; do\n      tries=$((tries + 1))\n      [ \"$tries\" -lt 200 ] || exit 42\n      sleep 0.01\n    done\n    [ \"$1\" != master ] || : > \"$PORTAGE_CONFIGROOT/master.done\"\n    ;;\n  child)\n    [ -e \"$PORTAGE_CONFIGROOT/master.done\" ] || exit 43\n    ;;\nesac\n",
    );
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let session = Session::load(root.path(), root.path()).unwrap();
    let output = session.dispatch(&diverge::parse(["--sync", "--jobs=2"]).unwrap());

    for name in ["master", "independent", "child"] {
        assert!(
            output.contains(&format!(
                "Action: sync for repo: {name}, returned code = 0\n"
            )),
            "{output}"
        );
    }
    assert!(root.path().join("master.started").exists());
    assert!(root.path().join("independent.started").exists());
    assert!(root.path().join("master.done").exists());
    assert!(!root.path().join("var/db/repos/manual").exists());

    let output = session.dispatch(&diverge::parse(["--sync", "manual-alias"]).unwrap());
    assert!(
        output.contains("Action: sync for repo: manual, returned code = 0\n"),
        "{output}"
    );
    assert!(root.path().join("var/db/repos/manual").exists());

    let output = session.dispatch(&diverge::parse(["--sync", "missing"]).unwrap());
    assert!(
        output.contains("repo(s) were not found: missing"),
        "{output}"
    );
}

/// SyncRepos._get_repos' error returns, printed by action_sync's
/// print_results on stdout (nothing under --quiet, where SyncRepos.repo
/// returns no messages), with exit status 1. Texts from emerge 3.0.79.
#[test]
fn sync_selection_errors_match_get_repos() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    write(&source.join("profiles/repo_name"), "synced\n");
    write(&root.path().join("plain/profiles/repo_name"), "plain\n");
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!(
            "[synced]\nlocation = {}\nsync-type = local\nsync-uri = {}\nmasters =\n\n\
             [plain]\nlocation = {}\nmasters =\n",
            root.path().join("var/db/repos/synced").display(),
            source.display(),
            root.path().join("plain").display(),
        ),
    );
    let session = Session::load(root.path(), root.path()).unwrap();
    let run = |args: &[&str]| {
        let request = diverge::parse(args.iter().copied()).unwrap();
        session.dispatch_streams_status(&request)
    };

    // missing = match_repos - repo_names, in Python set order.
    assert_eq!(
        run(&["--sync", "zz", "aa", "mm", "bb", "qq"]),
        (
            " * The specified repo(s) were not found: zz mm bb qq aa\n   ...returning\n"
                .to_string(),
            String::new(),
            Some(1)
        )
    );
    assert_eq!(
        run(&["--sync", "synced", "zz", "aa", "mm", "qq"]),
        (
            " * The specified repo(s) were not found: qq zz mm aa\n   ...returning\n".to_string(),
            String::new(),
            Some(1)
        )
    );
    // sync_disabled: the matched repositories without a sync-type.
    assert_eq!(
        run(&["--sync", "plain", "synced", "plain"]),
        (
            " * The specified repo(s) have sync disabled: plain\n   ...returning\n".to_string(),
            String::new(),
            Some(1)
        )
    );
    assert_eq!(
        run(&["--sync", "--quiet", "zz", "plain"]),
        (String::new(), String::new(), Some(1))
    );
    assert!(!root.path().join("var/db/repos/synced").exists());
}

#[cfg(unix)]
#[test]
fn sync_is_serial_without_explicit_jobs_even_with_parallel_fetch() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("etc/portage/make.conf"),
        "FEATURES=\"parallel-fetch\"\n",
    );
    let mut sections = String::new();
    for name in ["first", "second"] {
        let source = root.path().join(format!("source-{name}"));
        write(&source.join("profiles/repo_name"), &format!("{name}\n"));
        sections.push_str(&format!(
            "[{name}]\nlocation = {}\nsync-type = local\nsync-uri = {}\nmasters =\n\n",
            root.path().join(format!("var/db/repos/{name}")).display(),
            source.display(),
        ));
    }
    write(&root.path().join("etc/portage/repos.conf"), &sections);
    let hook = root.path().join("etc/portage/repo.postsync.d/50-serial");
    write(
        &hook,
        "#!/bin/sh\nset -eu\nif [ \"$1\" = first ]; then\n  sleep 0.15\n  : > \"$PORTAGE_CONFIGROOT/first.done\"\nelif [ ! -e \"$PORTAGE_CONFIGROOT/first.done\" ]; then\n  exit 44\nfi\n",
    );
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let session = Session::load(root.path(), root.path()).unwrap();
    let output = session.dispatch(&diverge::parse(["--sync"]).unwrap());

    // SyncScheduler appends each retval as its sync finishes, so the serial
    // run reports them in order.
    assert!(
        output.contains("Action: sync for repo: first, returned code = 0\nAction: sync for repo: second, returned code = 0\n"),
        "{output}"
    );
}

#[cfg(unix)]
#[test]
fn configured_sync_wires_submodules_umask_retries_timeout_and_verification() {
    use std::os::unix::fs::PermissionsExt;

    if !Path::new("/usr/bin/rsync").is_file() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let signed_source = root.path().join("signed-source");
    let destination = root.path().join("var/db/repos/gentoo");
    write(&source.join("profiles/repo_name"), "gentoo\n");
    write(&source.join("metadata/layout.conf"), "masters =\n");
    write(&source.join("metadata/news/ignored"), "news\n");
    write(
        &source.join("app-misc/ignored/ignored-1.ebuild"),
        "EAPI=8\n",
    );
    write(&signed_source.join("profiles/repo_name"), "signed\n");
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!(
            "[DEFAULT]\n\
             sync-umask = 027\n\
             sync-retries = 2\n\
             sync-timeout = 1\n\
             sync-rsync-verify-metamanifest = no\n\
             \n\
             [gentoo]\n\
             location = {}\n\
             sync-type = rsync\n\
             sync-uri = {}\n\
             \n\
             [retry]\n\
             location = {}\n\
             sync-type = rsync\n\
             sync-uri = rsync://127.0.0.1:1/repository\n\
             \n\
             [signed]\n\
             location = {}\n\
             sync-type = rsync\n\
             sync-uri = {}\n\
             sync-rsync-verify-metamanifest = yes\n",
            destination.display(),
            source.display(),
            root.path().join("var/db/repos/retry").display(),
            root.path().join("var/db/repos/signed").display(),
            signed_source.display(),
        ),
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--sync", "--sync-submodule", "profiles"]).unwrap();
    let (output, errors, status) = session.dispatch_streams_status(&request);

    assert_eq!(status, Some(1));
    for (name, code) in [("gentoo", 0), ("retry", 1), ("signed", 1)] {
        assert!(
            output.contains(&format!(
                "Action: sync for repo: {name}, returned code = {code}\n"
            )),
            "{output}"
        );
    }
    // Sync errors are written at ERROR level, on stderr.
    let output = errors;
    assert!(output.contains("after 3 attempts"), "{output}");
    assert!(
        output.contains("rsync Manifest verification requires sync-openpgp-key-path"),
        "{output}"
    );
    assert!(destination.join("profiles/repo_name").is_file());
    assert!(destination.join("metadata/layout.conf").is_file());
    assert!(!destination.join("metadata/news/ignored").exists());
    assert!(!destination.join("app-misc/ignored").exists());
    assert_eq!(
        fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
        0o750
    );
}

#[test]
fn configured_sync_orders_mirrors_and_accepts_key_path_as_the_trust_root() {
    let root = tempfile::tempdir().unwrap();
    let snapshot = root.path().join("mirror/gentoo-20260710.tar");
    let gentoo = root.path().join("var/db/repos/gentoo");
    let signed = root.path().join("var/db/repos/signed");
    let signed_source = root.path().join("signed-source");
    write_snapshot(&snapshot);
    write(&signed_source.join("profiles/repo_name"), "signed\n");
    write(&signed_source.join("metadata/timestamp.x"), "1770000000\n");
    write(
        &root.path().join("etc/portage/mirrors"),
        &format!("gentoo file://{}\n", snapshot.display()),
    );
    write(
        &root.path().join("etc/portage/repo-key.asc"),
        "configured key material\n",
    );
    write(&signed.join("sentinel"), "keep\n");
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\n\
             location = {}\n\
             sync-type = webrsync\n\
             sync-uri = file://{}\n\
             \n\
             [signed]\n\
             location = {}\n\
             sync-type = rsync\n\
             sync-uri = file://{}\n\
             sync-rsync-verify-metamanifest = yes\n\
             sync-openpgp-key-path = /etc/portage/repo-key.asc\n",
            gentoo.display(),
            root.path().join("missing-snapshot").display(),
            signed.display(),
            signed_source.display(),
        ),
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    let (output, errors, status) =
        session.dispatch_streams_status(&diverge::parse(["--sync"]).unwrap());

    assert_eq!(status, Some(1));
    assert!(
        output.contains("Action: sync for repo: gentoo, returned code = 0\n"),
        "{output}"
    );
    assert!(
        output.contains("Action: sync for repo: signed, returned code = 1\n"),
        "{output}"
    );
    let output = errors;
    assert!(output.contains("GLEP 74 Manifest is missing"), "{output}");
    assert!(!output.contains("key-fingerprint"), "{output}");
    assert_eq!(
        fs::read_to_string(gentoo.join("profiles/repo_name")).unwrap(),
        "gentoo\n"
    );
    assert_eq!(
        fs::read_to_string(signed.join("sentinel")).unwrap(),
        "keep\n"
    );
}

fn write_snapshot(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut builder = Builder::new(fs::File::create(path).unwrap());
    for (name, content) in [
        ("gentoo-snapshot/profiles/repo_name", b"gentoo\n".as_slice()),
        (
            "gentoo-snapshot/metadata/timestamp.x",
            b"1770000000\n".as_slice(),
        ),
    ] {
        let mut header = Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(content.len() as u64);
        builder.append_data(&mut header, name, content).unwrap();
    }
    builder.finish().unwrap();

    let digest = Md5::digest(fs::read(path).unwrap());
    write(
        Path::new(&format!("{}.md5sum", path.display())),
        &format!(
            "{digest:x}  {}\n",
            path.file_name().unwrap().to_string_lossy()
        ),
    );
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}
