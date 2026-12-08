//! Local transport parity for Portage repository sync.
//!
//! References:
//! - `research/portage/lib/portage/tests/sync/test_sync_local.py`
//! - `research/portage/lib/portage/sync/modules/git/git.py`
//! - `research/portage/lib/portage/sync/modules/rsync/rsync.py`
//! - `research/portage/lib/portage/sync/modules/webrsync/webrsync.py`

use std::fs;
use std::path::Path;
use std::process::Command;

use diverge::cli::SyncSubmodule;
use diverge::sync::{
    GitSync,
    LocalSync,
    RsyncSync,
    SyncBackend,
    SyncConfig,
    SyncDispatcher,
    SyncError,
    SyncOptions,
    SyncType,
};

fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, contents).expect("write fixture");
}

fn command_exists(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(unix)]
fn inode(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;

    fs::metadata(path).expect("metadata").ino()
}

#[test]
fn git_file_url_clones_updates_and_detects_noop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    fs::create_dir(&source).expect("create source");
    git(&source, &["init", "--initial-branch=main"]);
    git(&source, &["config", "user.name", "Diverge Test"]);
    git(
        &source,
        &["config", "user.email", "diverge@example.invalid"],
    );
    write(&source.join("profiles/repo_name"), "test\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "initial"]);

    let config = SyncConfig {
        name: "test".to_string(),
        location: destination.clone(),
        uri: format!("file://{}", source.display()),
        sync_type: SyncType::Git,
    };
    let mut backend = GitSync;

    let cloned = backend.sync(&config).expect("clone");
    assert!(cloned.updated);
    assert_eq!(cloned.changed_files, ["profiles/repo_name"]);
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "test\n"
    );

    write(&source.join("profiles/repo_name"), "updated\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "update"]);
    let stale = temp.path().join(".destination.diverge-git-2147483647-0");
    write(&stale.join("incomplete"), "stale staging tree\n");

    #[cfg(unix)]
    let previous_inode = inode(&destination);
    let updated = backend.sync(&config).expect("update");
    assert!(updated.updated);
    assert!(!stale.exists());
    #[cfg(unix)]
    assert_ne!(inode(&destination), previous_inode);
    assert_eq!(updated.changed_files, ["profiles/repo_name"]);
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "updated\n"
    );

    let noop = backend.sync(&config).expect("noop");
    assert!(!noop.updated);
    assert!(noop.changed_files.is_empty());
}

#[test]
fn volatile_git_update_preserves_tracked_and_untracked_local_changes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    fs::create_dir(&source).expect("create source");
    git(&source, &["init", "--initial-branch=main"]);
    git(&source, &["config", "user.name", "Diverge Test"]);
    git(
        &source,
        &["config", "user.email", "diverge@example.invalid"],
    );
    write(&source.join("profiles/repo_name"), "test\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "initial"]);

    for (name, depth) in [("full", 0), ("shallow", 1)] {
        let destination = temp.path().join(name);
        let config = SyncConfig {
            name: "test".to_string(),
            location: destination.clone(),
            uri: format!("file://{}", source.display()),
            sync_type: SyncType::Git,
        };
        let mut backend = SyncDispatcher::configured(
            SyncOptions::default()
                .with_volatile(true)
                .with_git_depth(depth),
        );
        backend.sync(&config).expect("initial clone");

        write(&destination.join("profiles/repo_name"), "local edit\n");
        write(&destination.join("local-note"), "keep untracked\n");
        write(
            &source.join(format!("metadata/{name}.txt")),
            "remote update\n",
        );
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", name]);

        let outcome = backend.sync(&config).expect("volatile update");

        assert!(outcome.updated);
        assert_eq!(
            fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
            "local edit\n"
        );
        assert_eq!(
            fs::read_to_string(destination.join("local-note")).unwrap(),
            "keep untracked\n"
        );
        assert_eq!(
            fs::read_to_string(destination.join(format!("metadata/{name}.txt"))).unwrap(),
            "remote update\n"
        );
    }
}

#[cfg(unix)]
#[test]
fn existing_git_staging_uses_native_clone_during_concurrent_repack() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    fs::create_dir(&source).expect("create source");
    git(&source, &["init", "--initial-branch=main"]);
    git(&source, &["config", "user.name", "Diverge Test"]);
    git(
        &source,
        &["config", "user.email", "diverge@example.invalid"],
    );
    write(&source.join("profiles/repo_name"), "test\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "initial"]);

    let config = SyncConfig {
        name: "test".to_string(),
        location: destination.clone(),
        uri: format!("file://{}", source.display()),
        sync_type: SyncType::Git,
    };
    SyncDispatcher::configured(SyncOptions::default().with_git_depth(0))
        .sync(&config)
        .expect("initial clone");
    git(&destination, &["config", "user.name", "Diverge Test"]);
    git(
        &destination,
        &["config", "user.email", "diverge@example.invalid"],
    );
    for index in 0..2048 {
        write(
            &destination.join(format!("stress/object-{index:03}")),
            &format!("object {index}\n"),
        );
    }
    git(&destination, &["add", "."]);
    git(&destination, &["commit", "-m", "local object stress"]);
    write(&source.join("metadata/timestamp.chk"), "2026-07-11\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "remote update"]);

    let wrapper = temp.path().join("git-wrapper");
    let log = temp.path().join("git.log");
    let clone_ready = temp.path().join("clone-ready");
    let repack_ready = temp.path().join("repack-ready");
    write(
        &wrapper,
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\" >> '{}'\n\
             if [ \"$#\" -gt 0 ] && [ \"$1\" = clone ]; then\n\
               native=no\n\
               for arg in \"$@\"; do\n\
                 [ \"$arg\" != --no-local ] || native=yes\n\
               done\n\
               if [ \"$native\" = yes ]; then\n\
                 : > '{}'\n\
                 while [ ! -e '{}' ]; do sleep 0.01; done\n\
               fi\n\
             fi\n\
             exec git \"$@\"\n",
            log.display(),
            clone_ready.display(),
            repack_ready.display(),
        ),
    );
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let repack_source = destination.clone();
    let repack = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !clone_ready.exists() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let Ok(mut child) = Command::new("git")
            .arg("-C")
            .arg(repack_source)
            .args(["repack", "-Ad"])
            .spawn()
        else {
            let _ = fs::write(&repack_ready, b"go\n");
            return false;
        };
        let running = child.try_wait().is_ok_and(|status| status.is_none());
        let released = fs::write(&repack_ready, b"go\n").is_ok();
        let succeeded = child.wait().is_ok_and(|status| status.success());
        running && released && succeeded
    });

    let previous_inode = inode(&destination);
    let outcome = SyncDispatcher::configured(
        SyncOptions::default()
            .with_git_depth(0)
            .with_git_command(&wrapper),
    )
    .sync(&config)
    .expect("sync during source repack");

    assert!(repack.join().expect("repack thread"));
    assert!(outcome.updated);
    assert_ne!(inode(&destination), previous_inode);
    assert!(!destination.join("stress").exists());
    assert_eq!(
        fs::read_to_string(destination.join("metadata/timestamp.chk")).unwrap(),
        "2026-07-11\n"
    );
    assert!(
        fs::read_to_string(log)
            .unwrap()
            .lines()
            .any(|line| line.starts_with("clone --no-local "))
    );
}

#[test]
fn rsync_accepts_file_url_and_plain_local_sources() {
    if !command_exists("rsync") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    write(&source.join("metadata/timestamp.chk"), "first\n");
    write(&destination.join("stale"), "remove me\n");
    for excluded in ["distfiles", "local", "packages"] {
        write(
            &destination.join(excluded).join("keep"),
            "preserve excluded content\n",
        );
    }

    let file_config = SyncConfig {
        name: "test".to_string(),
        location: destination.clone(),
        uri: format!("file://{}", source.display()),
        sync_type: SyncType::Rsync,
    };
    let mut backend = RsyncSync;

    #[cfg(unix)]
    let previous_inode = inode(&destination);
    let first = backend.sync(&file_config).expect("file URL sync");
    assert!(first.updated);
    #[cfg(unix)]
    assert_ne!(inode(&destination), previous_inode);
    assert!(!destination.join("stale").exists());
    for excluded in ["distfiles", "local", "packages"] {
        assert!(destination.join(excluded).join("keep").is_file());
    }
    assert_eq!(
        fs::read_to_string(destination.join("metadata/timestamp.chk")).unwrap(),
        "first\n"
    );

    let noop = backend.sync(&file_config).expect("noop");
    assert!(!noop.updated);

    write(&source.join("metadata/timestamp.chk"), "second\n");
    let local_config = SyncConfig {
        uri: source.to_string_lossy().into_owned(),
        ..file_config
    };
    let second = backend.sync(&local_config).expect("plain local sync");
    assert!(second.updated);
    assert_eq!(second.changed_files, ["metadata/timestamp.chk"]);
    assert_eq!(
        fs::read_to_string(destination.join("metadata/timestamp.chk")).unwrap(),
        "second\n"
    );
}

#[test]
fn rsync_submodules_update_only_the_portage_mapped_paths() {
    if !command_exists("rsync") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    write(&source.join("metadata/layout.conf"), "masters = gentoo\n");
    write(&source.join("profiles/repo_name"), "test\n");
    write(&source.join("profiles/updates/1Q-2026"), "move old new\n");
    write(
        &source.join("metadata/news/new/2026-01/2026-01.en.txt"),
        "new\n",
    );
    write(&destination.join("metadata/layout.conf"), "old layout\n");
    write(&destination.join("profiles/repo_name"), "old\n");
    write(&destination.join("profiles/stale"), "remove\n");
    write(
        &destination.join("metadata/news/old/2025-01/2025-01.en.txt"),
        "keep\n",
    );
    write(&destination.join("app-misc/keep/keep-1.ebuild"), "EAPI=8\n");

    let config = SyncConfig {
        name: "test".to_string(),
        location: destination.clone(),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Rsync,
    };
    let outcome = SyncDispatcher::configured(
        SyncOptions::default().with_submodules([SyncSubmodule::Profiles]),
    )
    .sync(&config)
    .expect("selective rsync");

    assert!(outcome.updated);
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "test\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join("metadata/layout.conf")).unwrap(),
        "masters = gentoo\n"
    );
    assert!(!destination.join("profiles/stale").exists());
    assert!(
        destination
            .join("metadata/news/old/2025-01/2025-01.en.txt")
            .is_file()
    );
    assert!(
        !destination
            .join("metadata/news/new/2026-01/2026-01.en.txt")
            .exists()
    );
    assert!(destination.join("app-misc/keep/keep-1.ebuild").is_file());
}

#[cfg(unix)]
#[test]
fn local_sync_is_an_exact_atomic_mirror_with_repository_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    let executable = source.join("metadata/dtd/test.sh");
    write(&executable, "#!/bin/sh\n");
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    write(&destination.join("stale"), "remove\n");
    let previous_inode = inode(&destination);
    let config = SyncConfig {
        name: "test".to_string(),
        location: destination.clone(),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Local,
    };

    let outcome = SyncDispatcher::configured(SyncOptions::default().with_repository_umask(0o077))
        .sync(&config)
        .expect("local mirror");

    assert!(outcome.updated);
    assert_ne!(inode(&destination), previous_inode);
    assert!(!destination.join("stale").exists());
    assert_eq!(
        fs::metadata(destination.join("metadata/dtd/test.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
        0o700
    );

    fs::set_permissions(&executable, fs::Permissions::from_mode(0o644)).unwrap();
    let mode_change =
        SyncDispatcher::configured(SyncOptions::default().with_repository_umask(0o077))
            .sync(&config)
            .expect("mode-only update");
    assert!(mode_change.updated);
    assert_eq!(mode_change.changed_files, ["metadata/dtd/test.sh"]);
    assert_eq!(
        fs::metadata(destination.join("metadata/dtd/test.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
}

#[cfg(unix)]
#[test]
fn helper_webrsync_failure_cannot_replace_the_active_tree() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let destination = temp.path().join("repository");
    let helper = temp.path().join("fake-emerge-webrsync");
    write(&destination.join("sentinel"), "keep\n");
    write(
        &helper,
        "#!/bin/sh\nlocation=$(printf '%s\\n' \"$PORTAGE_REPOSITORIES\" | sed -n 's/^location = //p')\nmkdir -p \"$location/profiles\"\nprintf 'gentoo\\n' > \"$location/profiles/repo_name\"\nexit 23\n",
    );
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    let config = SyncConfig {
        name: "gentoo".to_string(),
        location: destination.clone(),
        uri: "https://mirror.invalid".to_string(),
        sync_type: SyncType::WebRsync,
    };

    let error = SyncDispatcher::configured(SyncOptions::default().with_webrsync_command(&helper))
        .sync(&config)
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::CommandFailed { code: Some(23), .. }
    ));
    assert_eq!(
        fs::read_to_string(destination.join("sentinel")).unwrap(),
        "keep\n"
    );
    assert!(!destination.join("profiles/repo_name").exists());

    write(
        &helper,
        "#!/bin/sh\nlocation=$(printf '%s\\n' \"$PORTAGE_REPOSITORIES\" | sed -n 's/^location = //p')\nmkdir -p \"$location/profiles\"\nprintf 'gentoo\\n' > \"$location/profiles/repo_name\"\n",
    );
    let outcome = SyncDispatcher::configured(SyncOptions::default().with_webrsync_command(&helper))
        .sync(&config)
        .expect("helper sync");
    assert!(outcome.updated);
    assert!(!destination.join("sentinel").exists());
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "gentoo\n"
    );
}

#[test]
fn malformed_or_missing_sync_config_fails_before_mutation() {
    assert!(matches!(
        "  ".parse::<SyncType>(),
        Err(SyncError::InvalidConfig(message)) if message.contains("sync-type")
    ));
    assert!(matches!(
        "svn".parse::<SyncType>(),
        Err(SyncError::UnsupportedType(value)) if value == "svn"
    ));
    assert_eq!(" git ".parse::<SyncType>().unwrap(), SyncType::Git);

    let temp = tempfile::tempdir().expect("tempdir");
    let destination = temp.path().join("must-not-exist");
    let config = SyncConfig {
        name: "test".to_string(),
        location: destination.clone(),
        uri: String::new(),
        sync_type: SyncType::Git,
    };
    let error = GitSync.sync(&config).unwrap_err();
    assert!(matches!(
        error,
        SyncError::InvalidConfig(message) if message.contains("sync-uri")
    ));
    assert!(!destination.exists());

    let source = temp.path().join("source");
    write(&source.join("profiles/repo_name"), "test\n");
    let unsafe_location = SyncConfig {
        name: "test".to_string(),
        location: Path::new("/").to_path_buf(),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Local,
    };
    assert!(matches!(
        LocalSync.sync(&unsafe_location),
        Err(SyncError::InvalidConfig(_))
    ));

    let overlapping = SyncConfig {
        location: source.join("nested-repository"),
        ..unsafe_location
    };
    assert!(matches!(
        LocalSync.sync(&overlapping),
        Err(SyncError::InvalidConfig(message)) if message.contains("overlap")
    ));
    assert!(!source.join("nested-repository").exists());
}

#[test]
fn dispatcher_selects_backend_while_local_sync_stays_injectable() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    write(&source.join("profiles/repo_name"), "test\n");

    let mut dispatcher = SyncDispatcher;
    let local_config = SyncConfig {
        name: "test".to_string(),
        location: temp.path().join("local-dispatch"),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Local,
    };
    assert!(dispatcher.sync(&local_config).unwrap().updated);
    assert!(local_config.location.join("profiles/repo_name").is_file());

    let git_config = SyncConfig {
        location: temp.path().join("git-dispatch"),
        sync_type: SyncType::Git,
        ..local_config.clone()
    };
    assert!(dispatcher.sync(&git_config).is_err());
    assert!(!git_config.location.join("profiles/repo_name").exists());

    let direct_local_config = SyncConfig {
        location: temp.path().join("direct-local"),
        ..git_config
    };
    assert!(LocalSync.sync(&direct_local_config).unwrap().updated);
    assert!(
        direct_local_config
            .location
            .join("profiles/repo_name")
            .is_file()
    );
}

#[test]
fn emerge_sync_dispatches_the_configured_git_backend() {
    if !command_exists("git") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    // GitSync.add_safe_directory writes the system gitconfig
    // (git.py:619-645); point it into the temp tree. This is the only test
    // in this binary that runs `emerge --sync` with git.
    // SAFETY: no other test of this binary reads GIT_CONFIG_SYSTEM.
    unsafe { std::env::set_var("GIT_CONFIG_SYSTEM", temp.path().join("system.gitconfig")) };
    let root = temp.path();
    let source = root.join("source");
    let destination = root.join("var/db/repos/gentoo");
    fs::create_dir(&source).expect("create source");
    git(&source, &["init", "--initial-branch=main"]);
    git(&source, &["config", "user.name", "Diverge Test"]);
    git(
        &source,
        &["config", "user.email", "diverge@example.invalid"],
    );
    write(&source.join("profiles/repo_name"), "gentoo\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "initial"]);
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\nsync-type = git\nsync-uri = file://{}\nvolatile = yes\n",
            destination.display(),
            source.display()
        ),
    );

    let session = diverge::session::Session::load(root, root).expect("session");
    let request = diverge::parse(["--sync"]).expect("request");
    let report = session.dispatch(&request);

    assert!(
        report.contains(
            "=== Sync completed for gentoo\nAction: sync for repo: gentoo, returned code = 0\n"
        ),
        "{report}"
    );
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).expect("synced repo"),
        "gentoo\n"
    );

    write(&destination.join("profiles/repo_name"), "local edit\n");
    write(&destination.join("local-note"), "keep untracked\n");
    write(&source.join("metadata/update"), "remote update\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "update"]);

    let report = session.dispatch(&request);

    assert!(
        report.contains(
            "=== Sync completed for gentoo\nAction: sync for repo: gentoo, returned code = 0\n"
        ),
        "{report}"
    );
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "local edit\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join("local-note")).unwrap(),
        "keep untracked\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join("metadata/update")).unwrap(),
        "remote update\n"
    );
}
