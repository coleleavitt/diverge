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

/// The required sets (and @installed) as Portage's cnf/sets/portage.conf
/// defines them, so ensure_required_sets has nothing to add.
const SETS_CONF: &str = "[world]\nclass = portage.sets.base.DummyPackageSet\n\
                         packages = @selected @system\n\n\
                         [selected]\nclass = portage.sets.files.WorldSelectedSet\n\n\
                         [system]\nclass = portage.sets.profiles.PackagesSystemSet\n\n\
                         [installed]\nclass = portage.sets.dbapi.EverythingSet\n";

fn fixture(root: &Path) {
    write(&root.join("etc/portage/sets.conf"), SETS_CONF);
    bare_fixture(root);
}

fn bare_fixture(root: &Path) {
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
    run_in(fixture, args)
}

fn run_in(setup: fn(&Path), args: &[&str]) -> (String, String, Option<i32>) {
    let dir = tempfile::tempdir().unwrap();
    setup(dir.path());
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

// run_action writes these with a literal "emerge:" prefix, whatever name
// the program runs under.
fn tree_columns() -> String {
    "emerge: can't specify both of \"--tree\" and \"--columns\".\n".to_string()
}

fn emptytree_noreplace() -> String {
    "emerge: can't specify both of \"--emptytree\" and \"--noreplace\".\n".to_string()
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
            format!("emerge: The '{action}' action does not support '--pretend'.\n"),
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
        "emerge: unexpected argument(s) for --resume: app-misc/hello\n"
    );
    assert_eq!(code, Some(1));
}

/// `display_missing_pkg_set` (actions.py:3224-3236) for `name`: the error
/// line, a blank line, every `sorted(root_config.sets)` name indented by four
/// spaces (the names `--list-sets` prints), and a blank line.
fn missing_set(name: &str) -> String {
    let (list, _, code) = run(&["--list-sets"]);
    assert_eq!(code, Some(0));
    assert_eq!(list, "installed\nselected\nsystem\nworld\n");
    let names: String = list.lines().map(|name| format!("    {name}\n")).collect();
    format!("emerge: There are no sets to satisfy '{name}'. The following sets exist:\n\n{names}\n")
}

#[test]
fn unknown_set_writes_only_stderr_and_exits_1() {
    // expand_set_arguments (actions.py:3785-3790) returns (None, 1) before
    // any action runs, so the merge header never reaches stdout.
    for args in [
        &["-p", "@nosuchset"][..],
        &["-pc", "@nosuchset"][..],
        &["-pC", "@nosuchset"][..],
        &["-p", "app-misc/hello", "@nosuchset"][..],
    ] {
        let (stdout, stderr, code) = run(args);
        assert_eq!(stdout, "", "{args:?}");
        assert_eq!(stderr, missing_set("nosuchset"), "{args:?}");
        assert_eq!(code, Some(1), "{args:?}");
    }
}

#[test]
fn unknown_set_comes_before_tree_with_columns() {
    // run_action expands set arguments (actions.py:4140-4156) before the
    // --tree/--columns check (:4166-4168).
    let (stdout, stderr, code) = run(&["-p", "--tree", "--columns", "@nosuchset"]);
    assert_eq!(stdout, "");
    assert_eq!(stderr, missing_set("nosuchset"));
    assert_eq!(code, Some(1));
}

#[test]
fn installed_set_ewarn_precedes_a_later_unknown_set() {
    // For the merge action an @installed argument ewarns (actions.py:3791-3800)
    // and the walk continues (do_not_expand, :3803-3808) to the unknown set.
    let (stdout, stderr, code) = run(&["-p", "@installed", "@nosuchset"]);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        format!(
            " * The @installed set is not recommended when updating\n \
             * packages because it will often introduce unsolved blocker\n \
             * conflicts. Please refer to bug #387059 for details.\n{}",
            missing_set("nosuchset")
        )
    );
    assert_eq!(code, Some(1));
}

#[test]
fn missing_required_sets_leave_the_unknown_set_unchecked() {
    // Without "selected", "system" and "world", ensure_required_sets
    // (actions.py:3711-3719) warns and falls back first, which the port
    // does not model, so the unknown-set check stays out of the way.
    let (_, stderr, _) = run_in(bare_fixture, &["-p", "@nosuchset"]);
    assert!(!stderr.contains("There are no sets to satisfy"), "{stderr}");
}

fn ask_without_terminal() -> String {
    "!!! \"--ask\" should only be used in a terminal. Exiting.\n".to_string()
}

#[test]
fn ask_without_a_terminal_writes_stderr_and_exits_1() {
    // run_action (actions.py:4192-4198): `portage.writemsg('!!! "--ask" should
    // only be used in a terminal. Exiting.\n', noiselevel=-1); return 1`, for
    // every action that gets there (stdin is /dev/null under Command::output).
    for args in [
        &["--ask", "app-misc/hello"][..],
        &["--ask", "--depclean"][..],
        &["--ask", "--quiet", "app-misc/hello"][..],
    ] {
        let (stdout, stderr, code) = run(args);
        assert_eq!(stdout, "", "{args:?}");
        assert_eq!(stderr, ask_without_terminal(), "{args:?}");
        assert_eq!(code, Some(1), "{args:?}");
    }
}

#[test]
fn pretend_removes_ask() {
    // "Allow -p to remove --ask" (actions.py:4188-4190) runs first.
    let (_, stderr, _) = run(&["-p", "--ask", "app-misc/hello"]);
    assert_ne!(stderr, ask_without_terminal());
}

#[test]
fn ask_check_follows_the_option_conflicts() {
    // --emptytree/--noreplace (actions.py:4170-4176) precedes --ask (:4194).
    let (stdout, stderr, code) = run(&["--ask", "-e", "--noreplace", "app-misc/hello"]);
    assert_eq!(stdout, "");
    assert_eq!(stderr, emptytree_noreplace());
    assert_eq!(code, Some(1));
}

#[test]
fn run_action_checks_precede_the_empty_merge_usage() {
    // emerge_help() for no action and no arguments (actions.py:4222-4228)
    // comes after the --tree/--columns (:4166-4168) and --ask (:4194-4198)
    // checks.
    let (stdout, stderr, code) = run(&["--tree", "--columns"]);
    assert_eq!(stdout, tree_columns());
    assert_eq!(stderr, "");
    assert_eq!(code, Some(1));
    let (stdout, stderr, code) = run(&["--ask"]);
    assert_eq!(stdout, "");
    assert_eq!(stderr, ask_without_terminal());
    assert_eq!(code, Some(1));
}

#[test]
fn version_skips_the_option_conflicts() {
    // run_action returns for --version before any of these checks.
    let (stdout, _, code) = run(&["--version", "--tree", "--columns"]);
    assert_ne!(stdout, tree_columns());
    assert_eq!(code, Some(0));
}
