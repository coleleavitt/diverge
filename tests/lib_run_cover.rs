//! Coverage for the top-level `diverge::{parse, run}` entry points and the
//! sync backend, driven against an isolated config root via env vars.

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use diverge::sync::{LocalSync, SyncBackend, SyncConfig, SyncType};

// `run` reads process-global env (PORTAGE_CONFIGROOT/ROOT); serialize the tests
// that mutate it so they don't race. Only `diverge::run` reads these vars and
// only this test binary sets them, so a process-local mutex is sufficient.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// RAII guard that points the roots at `dir` and unconditionally restores
/// (removes) them on drop — even if the test panics in between.
struct RootEnv;
impl RootEnv {
    fn set(dir: &Path) -> Self {
        // SAFETY: serialized by ENV_LOCK; no other reader runs concurrently.
        unsafe {
            std::env::set_var("PORTAGE_CONFIGROOT", dir);
            std::env::set_var("ROOT", dir);
        }
        RootEnv
    }
}

struct UnsafeEbuildEnv;
impl UnsafeEbuildEnv {
    fn set() -> Self {
        unsafe {
            std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1");
        }
        Self
    }
}
impl Drop for UnsafeEbuildEnv {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD");
        }
    }
}
impl Drop for RootEnv {
    fn drop(&mut self) {
        // SAFETY: same serialization invariant as `set`.
        unsafe {
            std::env::remove_var("PORTAGE_CONFIGROOT");
            std::env::remove_var("ROOT");
        }
    }
}

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn fixture(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
}

#[cfg(unix)]
fn merge_fixture(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        r#"EAPI="7"
SLOT="0"
KEYWORDS="amd64"
src_install() {
    dodir /usr/bin
    printf '#!/bin/sh\necho hello\n' > "${D}/usr/bin/hello"
    chmod +x "${D}/usr/bin/hello"
}
"#,
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/hello-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
}

#[test]
fn parse_returns_request() {
    let req = diverge::parse(["-p", "app-misc/hello"]).unwrap();
    assert_eq!(req.action, diverge::cli::EmergeAction::Merge);
    assert!(req.options.pretend);
    // A bad option surfaces a CLI error.
    assert!(diverge::parse(["--nonsense-flag"]).is_err());
}

#[test]
fn run_pretend_against_isolated_root() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    let _env = RootEnv::set(dir.path());

    // -p hello resolves and prints a plan; run returns Ok.
    let r = diverge::run(["-p", "app-misc/hello"]);
    assert!(r.is_ok(), "run failed: {:?}", r.err());
    // --version path.
    assert!(diverge::run(["--version"]).is_ok());
    // A search.
    assert!(diverge::run(["-s", "hello"]).is_ok());
}

#[test]
fn run_returns_nonzero_for_failed_dispatch() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    let _env = RootEnv::set(dir.path());

    assert_eq!(
        diverge::run(["--pretend", "app-misc/does-not-exist"]).unwrap(),
        1
    );
}

#[cfg(unix)]
#[test]
fn run_default_merge_executes_against_isolated_root() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    merge_fixture(dir.path());
    let _env = RootEnv::set(dir.path());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();

    let result = diverge::run(["app-misc/hello"]);

    assert!(result.is_ok(), "run failed: {:?}", result.err());
    assert_eq!(result.ok(), Some(0));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("usr/bin/hello")).unwrap(),
        "#!/bin/sh\necho hello\n"
    );
    assert!(
        dir.path()
            .join("var/db/pkg/app-misc/hello-1/CONTENTS")
            .exists()
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("var/lib/portage/world")).unwrap(),
        "app-misc/hello\n"
    );
}

#[cfg(unix)]
#[test]
fn command_line_roots_override_environment_roots() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env_root = tempfile::tempdir().unwrap();
    let cli_root = tempfile::tempdir().unwrap();
    merge_fixture(env_root.path());
    merge_fixture(cli_root.path());
    let _env = RootEnv::set(env_root.path());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();

    let result = diverge::run([
        format!("--config-root={}", cli_root.path().display()),
        format!("--root={}", cli_root.path().display()),
        "app-misc/hello".to_string(),
    ]);

    assert!(result.is_ok(), "run failed: {:?}", result.err());
    assert!(cli_root.path().join("usr/bin/hello").is_file());
    assert!(!env_root.path().join("usr/bin/hello").exists());
}

#[cfg(unix)]
#[test]
fn run_default_merge_requires_unsandboxed_opt_in() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    merge_fixture(dir.path());
    let _env = RootEnv::set(dir.path());

    let result = diverge::run(["app-misc/hello"]);

    assert!(result.is_ok(), "run failed: {:?}", result.err());
    assert!(!dir.path().join("usr/bin/hello").exists());
    assert!(!dir.path().join("var/lib/portage/world").exists());
}

#[cfg(unix)]
#[test]
fn unsandboxed_opt_in_must_be_exactly_one() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    merge_fixture(dir.path());
    let _env = RootEnv::set(dir.path());
    unsafe {
        std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "0");
    }
    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            unsafe {
                std::env::remove_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD");
            }
        }
    }
    let _cleanup = Cleanup;

    let result = diverge::run(["app-misc/hello"]);

    assert!(result.is_ok(), "run failed: {:?}", result.err());
    assert!(!dir.path().join("usr/bin/hello").exists());
}

#[cfg(unix)]
#[test]
fn fetchonly_runs_without_unsandboxed_ebuild_or_merge() {
    let dir = tempfile::tempdir().unwrap();
    merge_fixture(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(["--fetchonly", "app-misc/hello"]).unwrap();

    let report = session.dispatch(&request);

    assert!(
        report.contains(">>> Fetched app-misc/hello-1."),
        "report: {report}"
    );
    assert!(!dir.path().join("usr/bin/hello").exists());
    assert!(!dir.path().join("var/lib/portage/world").exists());
}

#[cfg(unix)]
#[test]
fn remaining_unwired_real_merge_options_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    merge_fixture(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse([
        "--buildpkg",
        "--buildpkgonly",
        "--changed-use",
        "--reinstall=changed-use",
        "--with-bdeps=y",
        "--with-test-deps=y",
        "app-misc/hello",
    ])
    .unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("--getbinpkg"), "report: {report}");
    assert!(!report.contains("--with-bdeps"), "report: {report}");
    assert!(!report.contains("--with-test-deps"), "report: {report}");
    assert!(!report.contains("--buildpkg"), "report: {report}");
    assert!(!report.contains("--buildpkgonly"), "report: {report}");
    assert!(!report.contains("--changed-use"), "report: {report}");
    assert!(!report.contains("--reinstall"), "report: {report}");
    assert!(!dir.path().join("usr/bin/hello").exists());
}

#[test]
fn run_surfaces_cli_error() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let err = diverge::run(["--bogus-option-xyz"]);
    assert!(err.is_err());
    // RunError Display covers the Cli arm.
    let msg = format!("{}", err.unwrap_err());
    assert!(!msg.is_empty());
}

#[test]
fn run_exit_codes_match_emerge() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    let _env = RootEnv::set(dir.path());

    // No arguments: usage banner, exit 1 (like emerge).
    let no_args: [&str; 0] = [];
    assert_eq!(diverge::run(no_args).ok(), Some(1));
    // --help / -h: usage banner, exit 0.
    assert_eq!(diverge::run(["--help"]).ok(), Some(0));
    assert_eq!(diverge::run(["-h"]).ok(), Some(0));
}

#[test]
fn sync_nested_tree_and_changes_reported() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let dest = dir.path().join("dest");
    write(&src.join("a/b/c.txt"), "deep\n");
    write(&src.join("top.txt"), "t\n");
    let cfg = SyncConfig {
        name: "gentoo".to_string(),
        location: dest.clone(),
        uri: src.to_string_lossy().into_owned(),
        sync_type: SyncType::Rsync,
    };
    let mut backend = LocalSync;
    let out = backend.sync(&cfg).unwrap();
    assert!(out.updated);
    assert_eq!(out.changed_files.len(), 2);
    assert!(dest.join("a/b/c.txt").exists());

    // Changing a file is detected on the next sync.
    write(&src.join("top.txt"), "changed\n");
    let out2 = backend.sync(&cfg).unwrap();
    assert!(out2.updated);
    assert!(out2.changed_files.iter().any(|f| f.contains("top.txt")));
}
