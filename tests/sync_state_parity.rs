//! Stateful repository-sync parity beyond individual transfer adapters.
//!
//! References:
//! - `research/portage/lib/portage/sync/modules/git/git.py`
//! - `research/portage/lib/portage/sync/revision_history.py`
//! - `research/portage/lib/portage/repository/storage/hardlink_rcu.py`
//! - `research/portage/lib/portage/sync/controller.py`

#![cfg(unix)]

use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use std::{fs, thread};

use diverge::executor::AdvisoryLock;
use diverge::sync::{
    SyncBackend,
    SyncConfig,
    SyncDispatcher,
    SyncError,
    SyncOptions,
    SyncType,
    SyncUser,
};

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent");
    }
    fs::write(path, contents).expect("write fixture");
}

fn executable(path: &Path, contents: &str) {
    write(path, contents);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make executable");
}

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

fn current_ids() -> SyncUser {
    unsafe extern "C" {
        fn geteuid() -> u32;
        fn getegid() -> u32;
    }
    // SAFETY: geteuid/getegid have no arguments and no failure mode.
    let (uid, gid) = unsafe { (geteuid(), getegid()) };
    SyncUser::new(uid, gid)
}

fn local_config(source: &Path, destination: &Path) -> SyncConfig {
    SyncConfig {
        name: "test".to_string(),
        location: destination.to_path_buf(),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Local,
    }
}

#[test]
fn repository_lock_reports_live_and_stale_recorded_holders() {
    let temp = tempfile::tempdir().expect("tempdir");
    let helper = temp.path().join("fake-emerge-webrsync");
    let marker = temp.path().join("helper-started");
    executable(
        &helper,
        &format!(
            "#!/bin/sh\nprintf started > '{}'\nsleep 1\nlocation=$(printf '%s\\n' \"$PORTAGE_REPOSITORIES\" | sed -n 's/^location = //p')\nmkdir -p \"$location/profiles\"\nprintf 'gentoo\\n' > \"$location/profiles/repo_name\"\n",
            marker.display()
        ),
    );
    let config = SyncConfig {
        name: "gentoo".to_string(),
        location: temp.path().join("repository"),
        uri: "https://mirror.invalid".to_string(),
        sync_type: SyncType::WebRsync,
    };
    let options = SyncOptions::default()
        .with_webrsync_command(&helper)
        .with_timeout(Duration::from_secs(5));
    let first_config = config.clone();
    let first_options = options.clone();
    let first =
        thread::spawn(move || SyncDispatcher::configured(first_options).sync(&first_config));
    let deadline = Instant::now() + Duration::from_secs(3);
    while !marker.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(marker.exists(), "first helper did not start");

    let error = SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect_err("second sync must contend");
    assert!(matches!(
        error,
        SyncError::Locked { holder, .. }
            if holder.contains(&format!("pid {}", std::process::id()))
    ));
    assert!(
        first
            .join()
            .expect("join first sync")
            .expect("first sync")
            .updated
    );

    let lock_name = Path::new(".repository.diverge-sync.lock");
    let held = AdvisoryLock::acquire(temp.path(), lock_name).expect("hold repository lock");
    write(
        &temp.path().join(lock_name),
        "pid=2147483647\nstarted_unix=0\nrepository=gentoo\n",
    );
    let error = SyncDispatcher::configured(options)
        .sync(&config)
        .expect_err("held lock with stale metadata must fail");
    assert!(matches!(
        error,
        SyncError::Locked { holder, .. } if holder.contains("recorded holder pid 2147483647 is stale")
    ));
    drop(held);
}

#[test]
fn existing_git_checkout_stages_natively_at_depth_and_reset_failure_rolls_back() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("repository");
    let wrapper = temp.path().join("git-wrapper");
    let log = temp.path().join("git.log");
    let fail_reset = temp.path().join("fail-reset");
    fs::create_dir(&source).expect("create source");
    git(&source, &["init", "--initial-branch=main"]);
    git(&source, &["config", "user.name", "Diverge Sync Test"]);
    git(&source, &["config", "user.email", "sync@example.invalid"]);
    write(&source.join("profiles/repo_name"), "one\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "one"]);
    executable(
        &wrapper,
        "#!/bin/sh\ndir=$(dirname \"$0\")\nprintf '%s\\n' \"$*\" >> \"$dir/git.log\"\nprintf 'config:%s=%s,%s=%s\\n' \"$GIT_CONFIG_KEY_0\" \"$GIT_CONFIG_VALUE_0\" \"$GIT_CONFIG_KEY_1\" \"$GIT_CONFIG_VALUE_1\" >> \"$dir/git.log\"\nif [ -f \"$dir/fail-reset\" ] && [ \"$1\" = reset ]; then exit 42; fi\nexec git \"$@\"\n",
    );
    let config = SyncConfig {
        name: "test".to_string(),
        location: destination.clone(),
        uri: format!("file://{}", source.display()),
        sync_type: SyncType::Git,
    };
    let options = SyncOptions::default()
        .with_git_command(&wrapper)
        .with_git_depth(2);

    SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect("initial clone");
    fs::write(&log, "").expect("clear log");
    write(&source.join("profiles/repo_name"), "two\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "two"]);
    let old_inode = fs::metadata(&destination).unwrap().ino();

    let update = SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect("incremental update");
    assert!(update.updated);
    assert_ne!(fs::metadata(&destination).unwrap().ino(), old_inode);
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "two\n"
    );
    let commands = fs::read_to_string(&log).expect("read git command log");
    assert!(commands.contains("fetch --depth 2 --prune --force -- origin"));
    assert!(commands.contains("reset --hard refs/remotes/origin/main"));
    assert!(commands.contains("config:gc.auto=0,maintenance.auto=false"));
    assert!(
        commands
            .lines()
            .any(|line| line.starts_with("clone --no-local -- "))
    );

    write(&source.join("profiles/repo_name"), "three\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "three"]);
    write(&fail_reset, "fail\n");
    let active_inode = fs::metadata(&destination).unwrap().ino();
    let error = SyncDispatcher::configured(options)
        .sync(&config)
        .expect_err("reset failure must abort staging");
    assert!(matches!(
        error,
        SyncError::CommandFailed {
            command,
            code: Some(42),
            ..
        } if command == "git reset"
    ));
    assert_eq!(fs::metadata(&destination).unwrap().ino(), active_inode);
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "two\n"
    );
}

#[test]
fn rcu_generations_and_revision_history_are_bounded() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("repository");
    let store = temp.path().join("rcu-store");
    let history = temp.path().join("history");
    write(&source.join("profiles/repo_name"), "one\n");
    let config = local_config(&source, &destination);
    let options = SyncOptions::default()
        .with_rcu_generations(&store, 2)
        .with_revision_history(&history, 3);

    SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect("first generation");
    let first = fs::canonicalize(&destination).expect("first canonical generation");
    assert!(
        fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    write(&source.join("profiles/repo_name"), "two\n");
    SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect("second generation");
    let second = fs::canonicalize(&destination).expect("second canonical generation");
    assert_ne!(first, second);
    assert_eq!(
        fs::read_to_string(first.join("profiles/repo_name")).unwrap(),
        "one\n"
    );

    write(&source.join("profiles/repo_name"), "three\n");
    SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect("third generation");
    assert!(!first.exists(), "oldest generation should be pruned");
    assert_eq!(
        fs::read_to_string(second.join("profiles/repo_name")).unwrap(),
        "two\n"
    );

    write(&source.join("profiles/repo_name"), "four\n");
    SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect("fourth generation");
    let generations = fs::read_dir(store.join("snapshots")).unwrap().count();
    assert_eq!(generations, 2);
    let revision_file = history.join("test.json");
    let revisions: Vec<String> =
        serde_json::from_slice(&fs::read(&revision_file).unwrap()).expect("revision history JSON");
    assert_eq!(revisions.len(), 3);
    assert_eq!(
        revisions
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );

    let unchanged = SyncDispatcher::configured(options)
        .sync(&config)
        .expect("unchanged RCU sync");
    assert!(!unchanged.updated);
    let unchanged_revisions: Vec<String> =
        serde_json::from_slice(&fs::read(revision_file).unwrap()).expect("revision history JSON");
    assert_eq!(unchanged_revisions, revisions);
}

#[test]
fn sync_user_executes_helpers_and_owns_tree_with_safe_fallback() {
    let temp = tempfile::tempdir().expect("tempdir");
    let current = current_ids();
    let user = if current.uid == 0 {
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        SyncUser::new(65534, 65534)
    } else {
        current
    };
    let helper = temp.path().join("fake-emerge-webrsync");
    let identity = temp.path().join("identity");
    executable(
        &helper,
        &format!(
            "#!/bin/sh\nprintf '%s:%s\\n' \"$(id -u)\" \"$(id -g)\" > '{}'\nlocation=$(printf '%s\\n' \"$PORTAGE_REPOSITORIES\" | sed -n 's/^location = //p')\nmkdir -p \"$location/profiles\"\nprintf 'gentoo\\n' > \"$location/profiles/repo_name\"\n",
            identity.display()
        ),
    );
    if current.uid == 0 {
        write(&identity, "");
        chown(&identity, Some(user.uid), Some(user.gid)).expect("chown identity output");
    }
    let destination = temp.path().join("repository");
    let config = SyncConfig {
        name: "gentoo".to_string(),
        location: destination.clone(),
        uri: "https://mirror.invalid".to_string(),
        sync_type: SyncType::WebRsync,
    };
    SyncDispatcher::configured(
        SyncOptions::default()
            .with_webrsync_command(&helper)
            .with_sync_user(user),
    )
    .sync(&config)
    .expect("sync as current user");
    assert_eq!(
        fs::read_to_string(identity).unwrap(),
        format!("{}:{}\n", user.uid, user.gid)
    );
    let root = fs::metadata(&destination).unwrap();
    let file = fs::metadata(destination.join("profiles/repo_name")).unwrap();
    assert_eq!((root.uid(), root.gid()), (user.uid, user.gid));
    assert_eq!((file.uid(), file.gid()), (user.uid, user.gid));

    if current.uid != 0 {
        let source = temp.path().join("local-source");
        let denied = temp.path().join("denied-repository");
        write(&source.join("profiles/repo_name"), "test\n");
        let error = SyncDispatcher::configured(
            SyncOptions::default().with_sync_user(SyncUser::new(current.uid + 1, current.gid)),
        )
        .sync(&local_config(&source, &denied))
        .expect_err("unprivileged identity change must fail");
        assert!(matches!(error, SyncError::Privilege(_)));
        assert!(!denied.exists());
    }
}
