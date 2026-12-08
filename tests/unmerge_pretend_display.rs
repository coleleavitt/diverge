//! Pretend unmerge output.
//!
//! Reference: `research/portage/lib/_emerge/unmerge.py::_unmerge_display`
//! (called from `unmerge(..., ordered=True)` by
//! `research/portage/lib/_emerge/actions.py::action_uninstall`), and the
//! `run_action` warning printed before it. Expected text measured against
//! legacy Portage.

use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::PackageMetadata;
use diverge::session::Session;

fn warning() -> String {
    let program = diverge::cli::program_name();
    format!(
        " * This action can remove important packages! In order to be safer, use
 * `{program} -pv --depclean <atom>` to check for reverse dependencies before
 * removing packages.
"
    )
}

const LEGEND: &str = "
>>> 'Selected' packages are slated for removal.
>>> 'Protected' and 'omitted' packages will not be removed.

";

fn record(root: &Path, cpv: &str, slot: &str) {
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some(slot.into()),
            eapi: Some("8".into()),
            ..Default::default()
        },
        &[],
    )
    .expect("record install");
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("etc/portage")).expect("etc/portage");
    std::fs::write(root.join("etc/portage/make.conf"), "ARCH=\"x86\"\n").expect("make.conf");
    record(root, "x11-libs/qq-1", "0");
    record(root, "x11-libs/qq-2", "2");
    record(root, "x11-libs/qq-1.10-r1", "1");
    record(root, "media-gfx/pix-1", "0");
    record(root, "media-gfx/pix-3", "3");
    dir
}

fn run(args: &[&str]) -> (String, String, bool) {
    let dir = fixture();
    let session = Session::load(dir.path(), dir.path()).expect("session");
    let request = EmergeRequest::parse(args.iter().copied()).expect("request");
    let (stdout, stderr, status) = session.dispatch_streams_status(&request);
    (stdout, stderr, status == Some(1))
}

#[test]
fn every_installed_version_of_the_argument_is_selected() {
    let (stdout, stderr, failed) = run(&["--pretend", "--unmerge", "x11-libs/qq"]);
    assert_eq!(
        stdout,
        format!(
            "\n>>> These are the packages that would be unmerged:\n\n x11-libs/qq\n    \
             selected: 1 1.10-r1 2 \n   protected: none \n     omitted: none \n\n\
             All selected packages: =x11-libs/qq-1 =x11-libs/qq-2 =x11-libs/qq-1.10-r1\n{LEGEND}"
        )
    );
    assert_eq!(stderr, warning());
    assert!(!failed);
}

#[test]
fn ordered_entries_follow_the_arguments_and_skip_earlier_selections() {
    // ordered=True: one pkgmap entry per argument; a package an earlier
    // argument selected is not selected again.
    let (stdout, _, failed) = run(&["--pretend", "--unmerge", "=x11-libs/qq-2", "qq"]);
    assert_eq!(
        stdout,
        format!(
            "\n>>> These are the packages that would be unmerged:\n\n x11-libs/qq\n    \
             selected: 2 \n   protected: none \n     omitted: none \n\n x11-libs/qq\n    \
             selected: 1 1.10-r1 \n   protected: none \n     omitted: none \n\n\
             All selected packages: =x11-libs/qq-1 =x11-libs/qq-2 =x11-libs/qq-1.10-r1\n{LEGEND}"
        )
    );
    assert!(!failed);
}

#[test]
fn unselected_versions_of_the_cp_are_omitted() {
    let (stdout, _, _) = run(&["--unmerge", "--pretend", "x11-libs/qq:1"]);
    assert!(
        stdout.contains(
            " x11-libs/qq\n    selected: 1.10-r1 \n   protected: none \n     omitted: 1 2 \n"
        ),
        "{stdout}"
    );
}

#[test]
fn quiet_prints_one_line_per_entry_and_no_warning() {
    // An operator on a name without a category is expanded against the vardb
    // (dep_expand); an argument matching nothing is reported on stderr.
    let (stdout, stderr, failed) = run(&["--pretend", "--quiet", "--unmerge", "<pix-3", "nope"]);
    assert_eq!(
        stdout,
        "media-gfx/pix: 1 none 3 \n\nAll selected packages: =media-gfx/pix-1\n"
    );
    assert_eq!(stderr, "\n--- Couldn't find 'nope' to unmerge.\n");
    assert!(!failed);
}

#[test]
fn nothing_selected_fails() {
    let (stdout, stderr, failed) = run(&["--pretend", "--unmerge", "media-gfx/none"]);
    assert_eq!(
        stdout,
        "\n>>> These are the packages that would be unmerged:\n\n\
         >>> No packages selected for removal by unmerge\n"
    );
    assert_eq!(
        stderr,
        format!(
            "{}\n--- Couldn't find 'media-gfx/none' to unmerge.\n",
            warning()
        )
    );
    assert!(failed);
}

#[test]
fn no_arguments_fails() {
    let (stdout, stderr, failed) = run(&["--unmerge", "--pretend"]);
    assert_eq!(
        stdout,
        format!(
            "\n{} unmerge can only be used with specific package names\n\n",
            diverge::cli::program_name()
        )
    );
    assert_eq!(stderr, warning());
    assert!(failed);
}

fn run_with_world(args: &[&str]) -> (String, String, bool) {
    let dir = fixture();
    std::fs::create_dir_all(dir.path().join("var/lib/portage")).expect("var/lib/portage");
    std::fs::write(dir.path().join("var/lib/portage/world"), "media-gfx/pix\n").expect("world");
    let session = Session::load(dir.path(), dir.path()).expect("session");
    let request = EmergeRequest::parse(args.iter().copied()).expect("request");
    let (stdout, stderr, status) = session.dispatch_streams_status(&request);
    (stdout, stderr, status == Some(1))
}

#[test]
fn a_version_without_the_equals_prefix_is_accepted() {
    // actions.py action_uninstall: ignore_missing_eq for "unmerge" accepts
    // is_valid_package_atom("=" + x), and dep_expand adds the '=' ("Missing
    // '=' prefix is allowed for backward compatibility"), so a miss is
    // reported with it.
    let (stdout, stderr, failed) = run(&["--pretend", "--unmerge", "x11-libs/qq-1.10-r1", "pix-1"]);
    assert_eq!(
        stdout,
        format!(
            "\n>>> These are the packages that would be unmerged:\n\n x11-libs/qq\n    \
             selected: 1.10-r1 \n   protected: none \n     omitted: 1 2 \n\n media-gfx/pix\n    \
             selected: 1 \n   protected: none \n     omitted: 3 \n\n\
             All selected packages: =media-gfx/pix-1 =x11-libs/qq-1.10-r1\n{LEGEND}"
        )
    );
    assert_eq!(stderr, warning());
    assert!(!failed);
    let (stdout, stderr, failed) = run(&["--pretend", "--unmerge", "x11-libs/qq-9"]);
    assert!(
        stdout.ends_with(">>> No packages selected for removal by unmerge\n"),
        "{stdout}"
    );
    assert_eq!(
        stderr,
        format!(
            "{}\n--- Couldn't find '=x11-libs/qq-9' to unmerge.\n",
            warning()
        )
    );
    assert!(failed);
}

#[test]
fn an_invalid_argument_aborts_before_the_warning() {
    // action_uninstall checks every argument before unmerge() and returns 1
    // on "'x' is not a valid package atom." or a USE conditional.
    let (stdout, stderr, failed) =
        run(&["--pretend", "--unmerge", "media-gfx/pix", "!!x11-libs/qq"]);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "!!! '!!x11-libs/qq' is not a valid package atom.\n\
         !!! Please check ebuild(5) for full details.\n"
    );
    assert!(failed);
    let (stdout, stderr, failed) = run(&["--pretend", "--unmerge", "media-gfx/pix[gif?]"]);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "\n\n!!! 'media-gfx/pix[gif?]' contains a conditional which is not allowed.\n\
         !!! Please check ebuild(5) for full details.\n"
    );
    assert!(failed);
    // `_use_dep.conditional` counts an item with a missing-flag default too
    // (actions.py:2809 `if atom.use and atom.use.conditional`).
    let (_, stderr, failed) = run(&["--pretend", "--unmerge", "media-gfx/pix[gif(+)?]"]);
    assert_eq!(
        stderr,
        "\n\n!!! 'media-gfx/pix[gif(+)?]' contains a conditional which is not allowed.\n\
         !!! Please check ebuild(5) for full details.\n"
    );
    assert!(failed);
}

#[test]
fn a_wildcard_argument_stands_for_the_installed_cps_it_matches() {
    // A cat/pkg wildcard keeps the rest of the atom; one matching nothing
    // drops out, and with no argument left action_uninstall returns 1
    // silently ("files and not valid_atoms").
    let (stdout, stderr, failed) =
        run(&["--pretend", "--unmerge", "media-gfx/nope*", "x11-*/qq:2"]);
    assert_eq!(
        stdout,
        format!(
            "\n>>> These are the packages that would be unmerged:\n\n x11-libs/qq\n    \
             selected: 2 \n   protected: none \n     omitted: 1 1.10-r1 \n\n\
             All selected packages: =x11-libs/qq-2\n{LEGEND}"
        )
    );
    assert_eq!(stderr, warning());
    assert!(!failed);
    let (stdout, stderr, failed) = run(&["--pretend", "--unmerge", "media-gfx/pix-*"]);
    assert_eq!((stdout.as_str(), stderr.as_str()), ("", ""));
    assert!(failed);
}

#[test]
fn sets_that_do_not_support_unmerge_are_refused() {
    // actions.py expand_set_arguments: "world"/"system" become sets, and a
    // set whose supportsOperation("unmerge") is false is refused for every
    // such argument before action_uninstall runs; @installed warns first.
    let program = diverge::cli::program_name();
    let (stdout, stderr, failed) = run_with_world(&[
        "--pretend",
        "--unmerge",
        "media-gfx/pix",
        "world",
        "@installed",
    ]);
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        format!(
            "{program}: the given set 'world' does not support unmerge operations\n \
             * The @installed set is not recommended when updating\n \
             * packages because it will often introduce unsolved blocker\n \
             * conflicts. Please refer to bug #387059 for details.\n\
             {program}: the given set 'installed' does not support unmerge operations\n"
        )
    );
    assert!(failed);
}

#[test]
fn quiet_drops_the_nothing_selected_line() {
    // _unmerge_display: ">>> No packages selected ..." goes through
    // portage.writemsg_stdout (noiselevel 0), which run_action's
    // portage.util.noiselimit = -1 under --quiet suppresses; "Couldn't find"
    // is written with noiselevel=-1 and still printed.
    let (stdout, stderr, failed) = run(&["--pretend", "--quiet", "--unmerge", "media-gfx/none"]);
    assert_eq!(stdout, "");
    assert_eq!(stderr, "\n--- Couldn't find 'media-gfx/none' to unmerge.\n");
    assert!(failed);
}
