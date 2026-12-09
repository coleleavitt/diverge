//! `_backtrack_depgraph` stops on the run that recorded an autounmask change.
//!
//! Portage `_emerge/depgraph.py` `_backtrack_depgraph`:
//! `if success or mydepgraph.need_config_change(): break`, and only
//! `if not (success or mydepgraph.need_config_change()) and backtracked:`
//! does `Backtracker.get_best_run` replace the result. need_config_change
//! (`_have_autounmask_changes`) looks at what that one run recorded
//! (`_needed_use_config_changes`, `_needed_unstable_keywords`), so a rerun
//! reached by a "missing dependency" mask that selects a package with a USE
//! or keyword change is the result, with its backtrack count and the update
//! the mask skipped (`_show_missed_update`); a rerun that records nothing
//! still falls back to the root run.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn base(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("var/db/repos/gentoo/profiles/repo_name"),
        "gentoo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, keywords: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"{keywords}\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn add_installed(root: &Path, cat_pkg_ver: &str, iuse: &str, use_flags: &str, rdepend: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("IUSE"), &format!("{iuse}\n"));
    write(&pkg.join("USE"), &format!("{use_flags}\n"));
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
    write(&pkg.join("repository"), "gentoo\n");
}

fn streams(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

const USE_HEADER: &str = "\nThe following USE changes are necessary to proceed:\n \
     (see \"package.use\" in the portage(5) man page for more details)\n";

const SKIPPED: &str =
    "\n!!! The following update has been skipped due to unsatisfied dependencies:\n";

/// The rerun that masks the missing dependency's parent keeps the installed
/// version, whose deep dependency needs a USE change: need_config_change
/// ends backtracking there and that run is shown, not the root run's
/// missing dependency.
#[test]
fn a_backtracked_rerun_that_records_a_use_change_is_the_result() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-2", "amd64", "", "dev-libs/C");
    add_ebuild(dir.path(), "dev-libs/B-1", "amd64", "foo", "");
    add_installed(dir.path(), "dev-libs/A-1", "", "", "dev-libs/B[foo]");
    add_installed(dir.path(), "dev-libs/B-1", "foo", "", "");

    let (stdout, stderr) = streams(dir.path(), &["-puD", "dev-libs/A"]);
    assert!(stdout.contains("(backtrack: 1/20)"), "{stdout}");
    assert!(stdout.contains("dev-libs/B-1"), "{stdout}");
    assert!(stderr.starts_with(SKIPPED), "{stderr}");
    assert!(
        stderr.contains("  skipped: (dev-libs/A-2:0/0::gentoo, ebuild scheduled for merge)"),
        "{stderr}"
    );
    assert!(
        stderr.ends_with(&format!(
            "{USE_HEADER}# required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             >=dev-libs/B-1 foo\n"
        )),
        "{stderr}"
    );
}

/// Without an autounmask change in the rerun, get_best_run still shows the
/// root run's missing dependency.
#[test]
fn a_backtracked_rerun_without_a_change_shows_the_root_run() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-2", "amd64", "", "dev-libs/C");
    add_installed(dir.path(), "dev-libs/A-1", "", "", "dev-libs/D");

    let (_, stderr) = streams(dir.path(), &["-puD", "dev-libs/A"]);
    assert!(
        stderr.contains("emerge: there are no ebuilds to satisfy \"dev-libs/C\"."),
        "{stderr}"
    );
    assert!(!stderr.contains("USE changes"), "{stderr}");
}

/// A run reached by the resolver's own parent-version mask that records a
/// USE change keeps that backtrack in its count and reports the skipped
/// update before the USE change.
#[test]
fn the_use_change_run_keeps_its_backtrack_count_and_missed_update() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-2", "amd64", "", "dev-libs/C");
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "dev-libs/B[foo]");
    add_ebuild(dir.path(), "dev-libs/B-1", "amd64", "foo", "");

    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-libs/A"]);
    assert!(stdout.contains("(backtrack: 1/20)"), "{stdout}");
    assert!(stderr.starts_with(SKIPPED), "{stderr}");
    assert!(
        stderr.ends_with(&format!(
            "{USE_HEADER}# required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             >=dev-libs/B-1 foo\n"
        )),
        "{stderr}"
    );
}

/// The same for a keyword change (`_needed_unstable_keywords`): the rerun
/// that selects the ~arch package is the result.
#[test]
fn a_backtracked_rerun_that_records_a_keyword_change_is_the_result() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-2", "amd64", "", "dev-libs/C");
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "", "");
    add_installed(dir.path(), "dev-libs/A-1", "", "", "dev-libs/B");

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let request =
        EmergeRequest::parse(["--update", "--deep", "--autounmask=y", "dev-libs/A"]).unwrap();
    let (outcome, has_mergelist) = session.resolve_with_mergelist_state(&request);
    assert!(has_mergelist);
    assert_eq!(outcome.unstable_keywords, vec!["dev-libs/B-1".to_string()]);
    assert_eq!(outcome.mergelist, vec!["dev-libs/B-1".to_string()]);
}

/// `_have_autounmask_changes` counts only changed packages `in
/// digraph_nodes`. A ~arch sibling `_minimize_children` selects ahead of a
/// missing atom has its keyword change recorded but is never added to the
/// graph, so that run still backtracks (to A-1, which adds B-1 and stops).
#[test]
fn a_keyword_sibling_ahead_of_a_missing_atom_does_not_stop_backtracking() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-2",
        "amd64",
        "",
        "dev-libs/B dev-libs/Y",
    );
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "dev-libs/B");
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "", "");

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let request = EmergeRequest::parse(["--autounmask=y", "dev-libs/A"]).unwrap();
    let (outcome, has_mergelist) = session.resolve_with_mergelist_state(&request);
    assert!(has_mergelist);
    assert_eq!(outcome.unstable_keywords, vec!["dev-libs/B-1".to_string()]);
    assert_eq!(
        outcome.mergelist,
        vec!["dev-libs/B-1".to_string(), "dev-libs/A-1".to_string()]
    );
}

fn add_ebuild_deps(root: &Path, cat_pkg_ver: &str, keywords: &str, deps: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"{keywords}\"\n{deps}"),
    );
}

fn autounmask_keywords(root: &Path) -> Vec<String> {
    let session = Session::load(root, root).unwrap();
    let request = EmergeRequest::parse(["--autounmask=y", "dev-libs/A"]).unwrap();
    session
        .resolve_with_mergelist_state(&request)
        .0
        .unstable_keywords
}

/// `_minimize_children` (depgraph.py:4776-4786) is a generator: it yields a
/// missing atom at once, `_add_dep` returns 0 for it and
/// `_add_pkg_dep_string` returns 0 (:4630-4631), so `_select_package` never
/// runs for the atoms after it and their keyword changes are not recorded.
/// The ~arch sibling before the missing atom is.
#[test]
fn a_keyword_sibling_after_a_missing_atom_is_never_selected() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "amd64",
        "",
        "dev-libs/D dev-libs/C dev-libs/B",
    );
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "", "");
    add_ebuild(dir.path(), "dev-libs/D-1", "~amd64", "", "");

    assert_eq!(
        autounmask_keywords(dir.path()),
        vec!["dev-libs/D-1".to_string()]
    );
}

/// `_add_pkg_deps` returns at the first string that fails (:4415-4418), so
/// a later string's atoms are never selected either; the earlier string's
/// ~arch package is.
#[test]
fn a_keyword_atom_in_a_string_after_the_failing_one_is_never_selected() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild_deps(
        dir.path(),
        "dev-libs/A-1",
        "amd64",
        "RDEPEND=\"dev-libs/D\"\nDEPEND=\"dev-libs/C\"\nBDEPEND=\"dev-libs/B\"\n",
    );
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "", "");
    add_ebuild(dir.path(), "dev-libs/D-1", "~amd64", "", "");

    assert_eq!(
        autounmask_keywords(dir.path()),
        vec!["dev-libs/D-1".to_string()]
    );
}

/// The same within the failing string when the missing atom fails only on
/// its USE deps (a flag outside the candidate's IUSE): the atom after it,
/// in another slot, is never selected.
#[test]
fn a_keyword_atom_after_a_use_dep_failure_is_never_selected() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild_deps(
        dir.path(),
        "dev-libs/A-1",
        "amd64",
        "RDEPEND=\"dev-libs/D:1 !dev-libs/Q\"\nDEPEND=\"dev-libs/C[ssl] dev-libs/D:2[ssl]\"\n",
    );
    add_ebuild_deps(dir.path(), "dev-libs/C-1", "amd64", "IUSE=\"doc\"\n");
    write(
        &dir.path().join("var/db/repos/gentoo/dev-libs/D/D-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"1\"\nKEYWORDS=\"~amd64\"\n",
    );
    write(
        &dir.path().join("var/db/repos/gentoo/dev-libs/D/D-2.ebuild"),
        "EAPI=\"7\"\nSLOT=\"2\"\nKEYWORDS=\"~amd64\"\nIUSE=\"ssl\"\n",
    );

    assert_eq!(
        autounmask_keywords(dir.path()),
        vec!["dev-libs/D-1".to_string()]
    );
}

/// An installed world package `_complete_graph` walks (A's version changes,
/// so complete_if_new_ver turns complete mode on) has a missing atom before a
/// ~arch one. There `_add_dep` returns 1 for the missing atom
/// (`allow_unsatisfied`, depgraph.py:3419-3421, after the `_complete_mode`
/// branch :3438-3453), so the walk goes on to the ~arch atom; but
/// `_complete_graph` set `self._select_package = self._select_pkg_from_graph`
/// first (:8704-8709), which only looks at the graph and the installed
/// packages and never calls `_pkg_visibility_check` with an autounmask level
/// (:7602), so B's keyword change is not recorded either. Legacy agrees
/// (checked with local_check).
#[test]
fn a_complete_graph_walk_records_no_keyword_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    let w_deps = "dev-libs/A dev-libs/C dev-libs/B";
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "");
    add_ebuild(dir.path(), "dev-libs/A-2", "amd64", "", "");
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "", "");
    add_ebuild(dir.path(), "dev-libs/W-1", "amd64", "", w_deps);
    add_installed(dir.path(), "dev-libs/A-1", "", "", "");
    add_installed(dir.path(), "dev-libs/W-1", "", "", w_deps);
    write(&dir.path().join("var/lib/portage/world"), "dev-libs/W\n");

    assert_eq!(autounmask_keywords(dir.path()), Vec::<String>::new());
}

/// The same for a package.mask change (`_needed_p_mask_changes`).
#[test]
fn a_package_masked_sibling_ahead_of_a_missing_atom_does_not_stop_backtracking() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    // The user package.mask applies on top of a profile.
    write(
        &dir.path().join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    write(&dir.path().join("etc/portage/package.mask"), "dev-libs/B\n");
    add_ebuild(
        dir.path(),
        "dev-libs/A-2",
        "amd64",
        "",
        "dev-libs/B dev-libs/Y",
    );
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "dev-libs/B");
    add_ebuild(dir.path(), "dev-libs/B-1", "amd64", "", "");

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let request = EmergeRequest::parse(["--autounmask=y", "dev-libs/A"]).unwrap();
    let (outcome, has_mergelist) = session.resolve_with_mergelist_state(&request);
    assert!(has_mergelist);
    assert_eq!(outcome.p_mask_changes, vec!["dev-libs/B-1".to_string()]);
    assert_eq!(
        outcome.mergelist,
        vec!["dev-libs/B-1".to_string(), "dev-libs/A-1".to_string()]
    );
}

/// When every parent version fails, the session backtracker still masks
/// each one (backtrack: 2/20): the root run's reported keyword change
/// belongs to a sibling outside the graph, so need_config_change is false
/// and only the run's own gate (`autounmask_change_recorded`) decides.
#[test]
fn a_reported_keyword_change_outside_the_graph_keeps_backtracking() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-2",
        "amd64",
        "",
        "dev-libs/B dev-libs/Y",
    );
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "amd64",
        "",
        "dev-libs/B dev-libs/Z",
    );
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "", "");

    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "dev-libs/A"]);
    assert!(stdout.contains("(backtrack: 2/20)"), "{stdout}");
    assert!(
        stderr.contains("emerge: there are no ebuilds to satisfy \"dev-libs/Y\"."),
        "{stderr}"
    );
}
