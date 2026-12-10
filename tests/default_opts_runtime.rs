use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

use diverge::RunError;
use diverge::cli::CliError;

static ENV_LOCK: Mutex<()> = Mutex::new(());

const ENV_NAMES: [&str; 5] = [
    "PORTAGE_CONFIGROOT",
    "ROOT",
    "EMERGE_DEFAULT_OPTS",
    "DIVERGE_ALLOW_ROOT",
    "DIVERGE_ALLOW_UNSANDBOXED_EBUILD",
];

struct TestEnv(Vec<(&'static str, Option<OsString>)>);

impl TestEnv {
    fn set(root: &Path, ambient_defaults: Option<&str>, allow_ebuild: bool) -> Self {
        let previous = ENV_NAMES
            .into_iter()
            .map(|name| (name, std::env::var_os(name)))
            .collect();
        unsafe {
            std::env::set_var("PORTAGE_CONFIGROOT", root);
            std::env::set_var("ROOT", root);
            match ambient_defaults {
                Some(value) => std::env::set_var("EMERGE_DEFAULT_OPTS", value),
                None => std::env::remove_var("EMERGE_DEFAULT_OPTS"),
            }
            std::env::remove_var("DIVERGE_ALLOW_ROOT");
            if allow_ebuild {
                std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1");
            } else {
                std::env::remove_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD");
            }
        }
        Self(previous)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        for (name, value) in self.0.drain(..) {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn fixture(root: &Path) {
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
    set_default_opts(root, "");
}

fn set_default_opts(root: &Path, value: &str) {
    write(
        &root.join("etc/portage/make.conf"),
        &format!("ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nEMERGE_DEFAULT_OPTS=\"{value}\"\n"),
    );
}

#[test]
fn run_reads_defaults_from_selected_config_not_ambient_env() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let environment_root = tempfile::tempdir().unwrap();
    let selected_root = tempfile::tempdir().unwrap();
    fixture(environment_root.path());
    fixture(selected_root.path());
    set_default_opts(environment_root.path(), "'unterminated");
    set_default_opts(selected_root.path(), "--pretend");
    let _env = TestEnv::set(environment_root.path(), Some("'unterminated"), true);

    assert_eq!(
        diverge::run([
            format!("--config-root={}", selected_root.path().display()),
            format!("--root={}", selected_root.path().display()),
            "app-misc/hello".to_string(),
        ])
        .unwrap(),
        0
    );
    assert!(!selected_root.path().join("usr/bin/hello").exists());
}

#[test]
fn run_honors_ignore_and_surfaces_default_parse_errors() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    set_default_opts(root.path(), "'unterminated");
    let _env = TestEnv::set(root.path(), None, false);

    assert!(matches!(
        diverge::run(["app-misc/hello"]),
        Err(RunError::Cli(CliError::InvalidDefaultOptions(_)))
    ));
    assert_eq!(
        diverge::run(["--ignore-default-opts", "--pretend", "app-misc/hello"]).unwrap(),
        0
    );
    assert_eq!(diverge::run(["--help"]).unwrap(), 0);
    assert!(matches!(
        diverge::run(["--version"]),
        Err(RunError::Cli(CliError::InvalidDefaultOptions(_)))
    ));
    assert_eq!(
        diverge::run(["--ignore-default-opts", "--version"]).unwrap(),
        0
    );
}

#[test]
fn run_applies_default_actions_targets_repeats_and_no_args_rule() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let _env = TestEnv::set(root.path(), None, false);

    set_default_opts(root.path(), "--pretend app-misc/hello");
    assert_eq!(diverge::run(std::iter::empty::<&str>()).unwrap(), 0);

    set_default_opts(root.path(), "--verbose");
    assert_eq!(diverge::run(std::iter::empty::<&str>()).unwrap(), 1);

    set_default_opts(root.path(), "--search");
    assert_eq!(diverge::run(["hello"]).unwrap(), 0);
    assert!(matches!(
        diverge::run(["--version"]),
        Err(RunError::Cli(CliError::MultipleActions { .. }))
    ));

    // --exclude appends, so the default's app-misc/hello stays excluded, and
    // depgraph._resolve skips an argument whose matches it names
    // (`if not pkg:` ... `if excluded: continue`, depgraph.py:5581-5607):
    // emerge exits 0 with nothing to merge.
    set_default_opts(root.path(), "--pretend --exclude=app-misc/hello");
    assert_eq!(
        diverge::run(["--exclude=app-misc/missing", "app-misc/hello"]).unwrap(),
        0
    );
}

#[cfg(unix)]
#[test]
fn defaults_cannot_reselect_roots_and_cli_values_still_override() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    set_default_opts(root.path(), "--config-root=/ --root=/ --ask=y");
    let _env = TestEnv::set(root.path(), None, true);

    assert_eq!(diverge::run(["--ask=n", "app-misc/hello"]).unwrap(), 0);
    assert_eq!(
        fs::read_to_string(root.path().join("usr/bin/hello")).unwrap(),
        "#!/bin/sh\necho hello\n"
    );
}
