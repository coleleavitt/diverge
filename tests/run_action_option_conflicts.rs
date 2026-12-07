//! The option conflicts `_emerge.actions.run_action` rejects before it runs
//! an action, checked in run_action's order through the built binary.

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

/// Runs the binary and returns (stdout, stderr, exit code).
fn run(args: &[&str]) -> (String, String, Option<i32>) {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path());
    let out = Command::new(env!("CARGO_BIN_EXE_diverge"))
        .args(args)
        .env("PORTAGE_CONFIGROOT", dir.path())
        .env("ROOT", dir.path())
        .output()
        .expect("spawn diverge");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// The program name emerge prints before its own messages, as the usage
/// banner (`--help`) shows it.
fn program() -> String {
    let (stdout, _, _) = run(&["--help"]);
    stdout.split(':').next().unwrap_or_default().to_string()
}

fn tree_columns() -> String {
    format!(
        "{}: can't specify both of \"--tree\" and \"--columns\".\n",
        program()
    )
}

fn emptytree_noreplace() -> String {
    format!(
        "{}: can't specify both of \"--emptytree\" and \"--noreplace\".\n",
        program()
    )
}

#[test]
fn tree_with_columns_prints_on_stdout_and_exits_1() {
    // run_action: `print('emerge: can\'t specify both of "--tree" and "--columns".')`.
    let (stdout, stderr, code) = run(&["-p", "--tree", "--columns", "app-misc/hello"]);
    assert_eq!(stdout, tree_columns());
    assert_eq!(stderr, "");
    assert_eq!(code, Some(1));
}

#[test]
fn emptytree_with_noreplace_writes_stderr_and_exits_1() {
    // run_action: writemsg_level(... "--emptytree" and "--noreplace" ...); return 1.
    let (stdout, stderr, code) = run(&["-p", "-e", "--noreplace", "app-misc/hello"]);
    assert_eq!(stdout, "");
    assert_eq!(stderr, emptytree_noreplace());
    assert_eq!(code, Some(1));
}

#[test]
fn tree_columns_check_comes_before_emptytree_noreplace() {
    // run_action tests --tree/--columns first.
    let (stdout, stderr, code) = run(&[
        "-p",
        "--tree",
        "--columns",
        "-e",
        "--noreplace",
        "app-misc/hello",
    ]);
    assert_eq!(stdout, tree_columns());
    assert_eq!(stderr, "");
    assert_eq!(code, Some(1));
}

#[test]
fn pretend_is_refused_for_config_metadata_regen_and_sync() {
    // run_action: `if emerge_config.action in ("config", "metadata", "regen",
    // "sync")` with --pretend writes the refusal to sys.stderr and returns 1.
    for action in ["config", "metadata", "regen", "sync"] {
        let option = format!("--{action}");
        let (stdout, stderr, code) = run(&["-p", &option]);
        assert_eq!(stdout, "", "{action}");
        assert_eq!(
            stderr,
            format!(
                "{}: The '{action}' action does not support '--pretend'.\n",
                program()
            ),
            "{action}"
        );
        assert_eq!(code, Some(1), "{action}");
    }
}

#[test]
fn option_conflicts_come_before_the_pretend_refusal() {
    // The --emptytree/--noreplace check precedes the --pretend one.
    let (stdout, stderr, code) = run(&["-p", "-e", "--noreplace", "--config"]);
    assert_eq!(stdout, "");
    assert_eq!(stderr, emptytree_noreplace());
    assert_eq!(code, Some(1));
}

#[test]
fn resume_with_arguments_comes_first_and_writes_stderr() {
    // run_action: `if emerge_config.action is None and "--resume" in opts and
    // args` writes "unexpected argument(s) for --resume" with writemsg and
    // returns 1, before the --tree/--columns check.
    let (stdout, stderr, code) = run(&["--resume", "--tree", "--columns", "app-misc/hello"]);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        format!(
            "{}: unexpected argument(s) for --resume: app-misc/hello\n",
            program()
        )
    );
    assert_eq!(code, Some(1));
}

#[test]
fn version_skips_the_option_conflicts() {
    // run_action returns for --version before any of these checks.
    let (stdout, _, code) = run(&["--version", "--tree", "--columns"]);
    assert_ne!(stdout, tree_columns());
    assert_eq!(code, Some(0));
}
