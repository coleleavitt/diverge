//! Covers `main.rs` by spawning the actual built binary. cargo-llvm-cov merges
//! the subprocess's profile data, so the binary entry/exit paths count.

use std::fs;
use std::path::Path;
use std::process::Command;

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

fn run(args: &[&str], root: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_diverge"))
        .args(args)
        .env("PORTAGE_CONFIGROOT", root)
        .env("ROOT", root)
        .output()
        .expect("spawn diverge")
}

#[test]
fn binary_pretend_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    let out = run(&["-p", "app-misc/hello"], dir.path());
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("app-misc/hello-1"), "stdout: {stdout}");
}

#[test]
fn binary_version_and_search() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    assert!(run(&["--version"], dir.path()).status.success());
    assert!(run(&["-s", "hello"], dir.path()).status.success());
}

#[test]
fn binary_cli_error_exits_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    // An EMERGE_DEFAULT_OPTS that shlex.split cannot split has no message of
    // emerge's own (Python raises ValueError), so diverge reports it under its
    // own name and exits 1.
    write(
        &dir.path().join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nEMERGE_DEFAULT_OPTS=\"'unterminated\"\n",
    );
    let out = run(&["-p", "app-misc/hello"], dir.path());
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("diverge:"));
}

#[test]
fn binary_multiple_actions_print_portage_text() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    // Errors raised after argparse (here two actions) exit 1, with
    // `_emerge/main.py` multiple_actions' text; the `actions` frozenset puts
    // "version" before "info".
    let out = run(&["--info", "--version"], dir.path());
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "\n!!! Multiple actions requested... Please choose one only.\n!!! 'version' or 'info'\n\n"
    );
}

#[test]
fn binary_argparse_error_exits_two() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    // An unknown option is an argparse error upstream (`_emerge/main.py`
    // `parse_opts`): usage plus `emerge: error: ...` on stderr, exit 2.
    let out = run(&["--definitely-not-an-option"], dir.path());
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains(": error: unrecognized arguments: --definitely-not-an-option")
    );
}

/// `_emerge/main.py` emerge_main's first `parse_opts(args, silent=True)`
/// makes no value or search-term checks. The second pass, over
/// EMERGE_DEFAULT_OPTS and the command line, reaches run_action, whose
/// --pkg-format check runs before action_search looks for search terms; a
/// --jobs value from EMERGE_DEFAULT_OPTS fails parse_opts' check there.
#[test]
fn binary_default_opts_checked_before_missing_search_terms() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    for (opts, code, suffix) in [
        (
            "--pkg-format=zip",
            1,
            ": --pkg-format is not set correctly. Format 'zip' is not supported.\n",
        ),
        (
            "--jobs=many",
            2,
            ": error: Invalid --jobs parameter: 'many'\n\n",
        ),
    ] {
        write(
            &dir.path().join("etc/portage/make.conf"),
            &format!("ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nEMERGE_DEFAULT_OPTS=\"{opts}\"\n"),
        );
        let out = run(&["--search"], dir.path());
        assert_eq!(out.status.code(), Some(code), "{opts}");
        assert!(out.stdout.is_empty(), "{opts}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.ends_with(suffix), "{opts}: {stderr}");
    }
}

#[test]
fn default_opts_option_error_comes_before_the_target_check() {
    // _emerge/main.py parse_opts merges EMERGE_DEFAULT_OPTS and rejects a bad
    // --jobs value through parser.error (exit 2); actions.run_action checks
    // the targets with is_valid_package_atom only after that, so an invalid
    // target is never reported.
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    write(
        &dir.path().join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nEMERGE_DEFAULT_OPTS=\"--jobs=x\"\n",
    );
    let out = run(&["-p", "=app-misc/hello"], dir.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains(": error: Invalid --jobs parameter: 'x'"),
        "stderr: {stderr}"
    );
    assert!(
        !stderr.contains("is not a valid package atom"),
        "stderr: {stderr}"
    );

    // Without the bad default, the same target gets run_action's report.
    fixture(dir.path());
    let out = run(&["-p", "=app-misc/hello"], dir.path());
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "!!! '=app-misc/hello' is not a valid package atom.\n!!! Please check ebuild(5) for full details.\n"
    );
}
