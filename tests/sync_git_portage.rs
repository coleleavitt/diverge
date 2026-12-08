//! Portage's `GitSync` run in place on the repository location.
//!
//! References:
//! - `research/portage/lib/portage/sync/modules/git/git.py` (`GitSync.new`,
//!   `GitSync.update`, `add_safe_directory`)
//! - `research/portage/lib/portage/repository/config.py` (`RepoConfig.volatile`)
//! - `research/portage/lib/portage/sync/controller.py` (`SyncManager.sync`)
//! - `research/portage/lib/portage/emaint/modules/sync/sync.py`
//!   (`SyncRepos._sync`)

use std::fs;
use std::path::Path;
use std::process::Command;

use diverge::sync::{
    GitRepoSettings,
    SyncConfig,
    SyncOptions,
    SyncType,
    portage_git_sync,
    repository_volatile,
};

fn git(cwd: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string()
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// `GitSync.add_safe_directory` writes the system gitconfig: point git at a
/// scratch file instead, once, before any test spawns git.
fn isolate_system_gitconfig() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let path = std::env::temp_dir().join(format!(
            "diverge-sync-git-portage-{}.gitconfig",
            std::process::id()
        ));
        // SAFETY: every test calls this before spawning git or reading the
        // environment, and Once blocks the others until it returns.
        unsafe { std::env::set_var("GIT_CONFIG_SYSTEM", path) };
    });
}

fn git_available() -> bool {
    isolate_system_gitconfig();
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// A source repository with one commit, plus the configured repository
/// pointing at it with a file:// sync-uri.
fn source_and_config(root: &Path) -> (std::path::PathBuf, SyncConfig) {
    let source = root.join("upstream");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "--initial-branch=main"]);
    git(&source, &["config", "user.name", "Diverge Test"]);
    git(
        &source,
        &["config", "user.email", "diverge@example.invalid"],
    );
    write(&source.join("profiles/repo_name"), "overlay\n");
    write(&source.join("dev-util/qq/qq-1.ebuild"), "EAPI=7\n");
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "first"]);
    let config = SyncConfig {
        name: "overlay".to_string(),
        location: root.join("repos/overlay"),
        uri: format!("file://{}", source.display()),
        sync_type: SyncType::Git,
    };
    (source, config)
}

fn commit_upstream(source: &Path) {
    write(&source.join("dev-util/qq/qq-2.ebuild"), "EAPI=7\n");
    git(source, &["add", "."]);
    git(source, &["commit", "-m", "second"]);
}

/// GitSync.new: `git clone --depth 1 <sync-uri without file://> .` in the
/// location itself, printed on stdout, with no lock or staging tree beside it.
#[test]
fn clone_runs_in_place_with_the_plain_source_path() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (source, config) = source_and_config(temp.path());

    let report = portage_git_sync(
        &config,
        &SyncOptions::default(),
        &GitRepoSettings::default(),
    );

    assert_eq!(report.exitcode, 0, "{report:?}");
    assert!(report.updated);
    let first = report.stdout.lines().next().unwrap_or_default();
    assert!(first.starts_with('/'), "{}", report.stdout);
    assert!(
        first.ends_with(&format!("/git clone --depth 1 {} .", source.display())),
        "{}",
        report.stdout
    );
    assert_eq!(
        git(&config.location, &["remote", "get-url", "origin"]),
        source.display().to_string()
    );
    let siblings = fs::read_dir(config.location.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(siblings, ["overlay"]);
}

/// GitSync.update on a volatile, non-shallow checkout: `git fetch origin`
/// then `git merge refs/remotes/origin/main`, keeping tracked and untracked
/// edits and the existing origin.
#[test]
fn volatile_update_fetches_and_merges_keeping_edits() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (source, config) = source_and_config(temp.path());
    fs::create_dir_all(&config.location).unwrap();
    git(
        &config.location,
        &["clone", &source.display().to_string(), "."],
    );
    write(
        &config.location.join("dev-util/qq/qq-1.ebuild"),
        "EAPI=7\n# hand edit\n",
    );
    write(&config.location.join("notes.txt"), "keep\n");
    commit_upstream(&source);

    let options = SyncOptions::default().with_volatile(true);
    let report = portage_git_sync(&config, &options, &GitRepoSettings::default());

    assert_eq!(report.exitcode, 0, "{report:?}");
    assert!(report.updated);
    let commands = report
        .stdout
        .lines()
        .filter(|line| line.starts_with('/'))
        .map(|line| line.rsplit_once("/git ").unwrap().1)
        .collect::<Vec<_>>();
    assert_eq!(commands, ["fetch origin", "merge refs/remotes/origin/main"]);
    assert_eq!(
        fs::read_to_string(config.location.join("dev-util/qq/qq-1.ebuild")).unwrap(),
        "EAPI=7\n# hand edit\n"
    );
    assert!(config.location.join("notes.txt").is_file());
    assert!(config.location.join("dev-util/qq/qq-2.ebuild").is_file());
    assert_eq!(
        git(&config.location, &["remote", "get-url", "origin"]),
        source.display().to_string()
    );
    assert_eq!(
        git(&config.location, &["rev-parse", "--is-shallow-repository"]),
        "false"
    );
}

/// GitSync.update on a non-volatile checkout: origin follows the sync-uri,
/// the fetch is shallow (depth 1), `git clean` drops untracked files and a
/// dirty tree is reset with `git reset --hard`.
#[test]
fn non_volatile_update_points_origin_at_sync_uri_and_resets() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (source, config) = source_and_config(temp.path());
    fs::create_dir_all(&config.location).unwrap();
    git(
        &config.location,
        &["clone", &source.display().to_string(), "."],
    );
    write(
        &config.location.join("dev-util/qq/qq-1.ebuild"),
        "EAPI=7\n# hand edit\n",
    );
    write(&config.location.join("notes.txt"), "drop\n");
    commit_upstream(&source);

    let options = SyncOptions::default().with_volatile(false);
    let report = portage_git_sync(&config, &options, &GitRepoSettings::default());

    assert_eq!(report.exitcode, 0, "{report:?}");
    assert!(
        report
            .stdout
            .starts_with(&format!("git remote set-url origin {}\n", config.uri)),
        "{}",
        report.stdout
    );
    assert!(
        report.stdout.contains("fetch origin --depth 1\n"),
        "{}",
        report.stdout
    );
    assert!(
        report
            .stdout
            .contains("reset --hard refs/remotes/origin/main\n"),
        "{}",
        report.stdout
    );
    assert_eq!(
        fs::read_to_string(config.location.join("dev-util/qq/qq-1.ebuild")).unwrap(),
        "EAPI=7\n"
    );
    assert!(!config.location.join("notes.txt").exists());
    assert_eq!(
        git(&config.location, &["remote", "get-url", "origin"]),
        config.uri
    );
}

/// RepoConfig.volatile: explicit values win ("true"/"yes" only); unset, a
/// missing location or one outside /var/db/repos is volatile.
#[test]
fn volatile_follows_repo_config_rules() {
    let temp = tempfile::tempdir().unwrap();
    assert!(repository_volatile(Some("yes"), temp.path()));
    assert!(repository_volatile(Some("true"), temp.path()));
    assert!(!repository_volatile(Some("no"), temp.path()));
    assert!(!repository_volatile(Some("1"), temp.path()));
    assert!(repository_volatile(None, temp.path()));
    assert!(repository_volatile(None, &temp.path().join("missing")));
    assert!(repository_volatile(
        None,
        Path::new("/var/db/repos/diverge-test-missing-location")
    ));
}

/// GitSync.update with PORTAGE_QUIET=1: `--quiet` on every git command and
/// no command line printed (`if not quiet: writemsg_level(...)`).
#[test]
fn quiet_update_prints_no_command_lines() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (source, config) = source_and_config(temp.path());
    fs::create_dir_all(&config.location).unwrap();
    git(
        &config.location,
        &["clone", &source.display().to_string(), "."],
    );
    commit_upstream(&source);

    let settings = GitRepoSettings {
        quiet: true,
        ..GitRepoSettings::default()
    };
    let options = SyncOptions::default().with_volatile(true);
    let report = portage_git_sync(&config, &options, &settings);

    assert_eq!(report.exitcode, 0, "{report:?}");
    assert!(report.updated);
    assert_eq!(report.stdout, "");
    assert!(config.location.join("dev-util/qq/qq-2.ebuild").is_file());
}

fn session_repo(root: &Path, extra: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let (source, config) = source_and_config(root);
    fs::create_dir_all(&config.location).unwrap();
    git(
        &config.location,
        &["clone", &source.display().to_string(), "."],
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[overlay]\nlocation = {}\nsync-type = git\nsync-uri = {}\nmasters =\n{extra}",
            config.location.display(),
            config.uri
        ),
    );
    (source, config.location)
}

/// emerge --sync of a volatile git repository with a local edit and nothing
/// new upstream: SyncManager.pre_sync's line, GitSync.update's command lines
/// and git's own output, do_callback's "=== Sync completed", then
/// SyncRepos._sync's rmessage printed by action_sync's print_results. The
/// edit stays, and nothing is written beside the repository.
#[test]
fn emerge_sync_of_a_current_volatile_checkout_prints_portage_messages() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (_source, location) = session_repo(root, "");
    write(&location.join("profiles/repo_name"), "overlay\n# edited\n");

    let session = diverge::session::Session::load(root, root).unwrap();
    let (stdout, _stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["--sync"]).unwrap());

    assert_eq!(status, Some(0));
    let git = stdout
        .lines()
        .nth(1)
        .and_then(|line| line.strip_suffix(" fetch origin"))
        .unwrap_or_else(|| panic!("{stdout}"))
        .to_string();
    assert_eq!(
        stdout,
        format!(
            ">>> Syncing repository 'overlay' into '{}'...\n\
             {git} fetch origin\n\
             {git} merge refs/remotes/origin/main\n\
             Already up to date.\n\
             === Sync completed for overlay\n\
             Action: sync for repo: overlay, returned code = 0\n",
            location.display()
        )
    );
    assert_eq!(
        fs::read_to_string(location.join("profiles/repo_name")).unwrap(),
        "overlay\n# edited\n"
    );
    let siblings = fs::read_dir(location.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(siblings, ["overlay"]);
}

/// get_repo_revision_history (portage/sync/revision_history.py): a
/// non-volatile repository's HEAD goes first in
/// <EROOT>/var/lib/portage/repo_revisions, written with json.dump(...,
/// sort_keys=True); a volatile repository's entry is dropped.
#[test]
fn emerge_sync_records_non_volatile_revisions() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (source, location) = session_repo(root, "volatile = no\n");
    commit_upstream(&source);
    let revisions = root.join("var/lib/portage/repo_revisions");
    write(&revisions, "{\"other\": [\"abc\"]}");

    let session = diverge::session::Session::load(root, root).unwrap();
    let (_, _, status) = session.dispatch_streams_status(&diverge::parse(["--sync"]).unwrap());

    assert_eq!(status, Some(0));
    let head = git(&location, &["rev-parse", "HEAD"]);
    assert_eq!(
        fs::read_to_string(&revisions).unwrap(),
        format!("{{\"other\": [\"abc\"], \"overlay\": [\"{head}\"]}}")
    );

    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[overlay]\nlocation = {}\nsync-type = git\nsync-uri = file://{}\nmasters =\nvolatile = yes\n",
            location.display(),
            source.display()
        ),
    );
    let session = diverge::session::Session::load(root, root).unwrap();
    let (_, _, status) = session.dispatch_streams_status(&diverge::parse(["--sync"]).unwrap());
    assert_eq!(status, Some(0));
    assert_eq!(
        fs::read_to_string(&revisions).unwrap(),
        "{\"other\": [\"abc\"]}"
    );
}

/// emerge --quiet --sync: run_action sets portage.util.noiselimit = -1
/// (_emerge/actions.py:4178-4180), so writemsg_level's default-level lines
/// (pre_sync's, GitSync's command lines, "=== Sync completed") are dropped,
/// and action_sync prints no messages without return_messages.
#[test]
fn quiet_emerge_sync_prints_nothing_on_success() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (source, location) = session_repo(root, "");
    commit_upstream(&source);

    let session = diverge::session::Session::load(root, root).unwrap();
    let (stdout, _stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["--quiet", "--sync"]).unwrap());

    assert_eq!(status, Some(0));
    assert_eq!(stdout, "");
    assert!(location.join("dev-util/qq/qq-2.ebuild").is_file());
}
