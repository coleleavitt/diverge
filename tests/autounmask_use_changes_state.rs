//! The autounmask USE changes a resolution records, as Portage's depgraph
//! keeps them in `_needed_use_config_changes` (each package's `changes`:
//! flag -> enabled) and ResolverPlayground reports them as `use_changes`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::{AutounmaskState, Session};

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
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

fn add_ebuild(root: &Path, cat_pkg_ver: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn state(root: &Path, args: &[&str]) -> AutounmaskState {
    let session = Session::load(root, root).unwrap();
    session.resolve_with_autounmask_state(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

fn changes(entries: &[(&str, &[(&str, bool)])]) -> diverge::depgraph::UseChanges {
    entries
        .iter()
        .map(|(cpv, flags)| {
            (
                (*cpv).to_string(),
                flags
                    .iter()
                    .map(|(flag, on)| ((*flag).to_string(), *on))
                    .collect::<BTreeMap<_, _>>(),
            )
        })
        .collect()
}

/// `_select_pkg_highest_available_imp` selects a package whose USE deps
/// hold only after a USE change and records the change: `codec-1 png`.
#[test]
fn a_use_dep_records_the_flag_it_enables() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "app-text/viewer-1",
        "",
        "app-text/codec[png,-gif]",
    );
    add_ebuild(dir.path(), "app-text/codec-1", "png +gif", "");

    let got = state(dir.path(), &["app-text/viewer"]);
    assert!(got.outcome.error.is_some());
    assert_eq!(
        got.use_changes,
        changes(&[("app-text/codec-1", &[("gif", false), ("png", true)])])
    );
}

/// --autounmask=n leaves out the autounmask levels (`_autounmask_levels`),
/// so nothing records a USE change.
#[test]
fn no_use_change_is_recorded_without_autounmask() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "app-text/viewer-1",
        "",
        "app-text/codec[png] app-text/absent",
    );
    add_ebuild(dir.path(), "app-text/codec-1", "png", "");

    let got = state(dir.path(), &["--autounmask=n", "app-text/viewer"]);
    assert!(got.outcome.error.is_some());
    assert!(got.use_changes.is_empty(), "{:?}", got.use_changes);
}

/// `_add_pkg_dep_string` selects the atoms ahead of the missing one before
/// `_add_dep` gives up on it, so the sibling's USE change is recorded
/// (`_pkg_use_enabled` also puts it in `_backtrack_infos["config"]`). The
/// missing dependency still backtracks to the older parent, and
/// `Backtracker._feedback_config` carries the change into that run's
/// parameters, so the successful run still holds it.
#[test]
fn a_sibling_use_change_is_carried_into_the_run_backtracking_reaches() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "app-text/viewer-2",
        "",
        "app-text/codec[png] app-text/absent",
    );
    add_ebuild(dir.path(), "app-text/viewer-1", "", "");
    add_ebuild(dir.path(), "app-text/codec-1", "png", "");

    let got = state(dir.path(), &["app-text/viewer"]);
    assert_eq!(got.outcome.error, None);
    assert_eq!(got.outcome.mergelist, ["app-text/viewer-1"]);
    assert_eq!(
        got.use_changes,
        changes(&[("app-text/codec-1", &[("png", true)])])
    );
}

/// A sibling's USE change does not end backtracking (legacy emerge reports
/// `backtrack: 1/20` here): the older parent is tried, needs a USE change
/// of its own, and the run holds both, the first carried over by
/// `Backtracker._feedback_config`.
#[test]
fn a_sibling_use_change_does_not_stop_backtracking() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "app-text/viewer-2",
        "",
        "app-text/codec[png] app-text/absent",
    );
    add_ebuild(dir.path(), "app-text/viewer-1", "", "app-text/codec[jpeg]");
    add_ebuild(dir.path(), "app-text/codec-1", "png jpeg", "");

    let got = state(dir.path(), &["app-text/viewer"]);
    assert!(got.outcome.error.is_some());
    assert_eq!(
        got.use_changes,
        changes(&[("app-text/codec-1", &[("jpeg", true), ("png", true)])])
    );
}

/// get_best_run's root run: every backtrack step failed, so the root node
/// is rerun and holds only the change it records itself.
#[test]
fn the_root_run_keeps_its_own_sibling_use_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "app-text/viewer-1",
        "",
        "app-text/codec[png] app-text/absent",
    );
    add_ebuild(dir.path(), "app-text/codec-1", "png", "");

    let got = state(dir.path(), &["app-text/viewer"]);
    assert!(got.outcome.error.is_some(), "{:?}", got.outcome.mergelist);
    assert_eq!(
        got.use_changes,
        changes(&[("app-text/codec-1", &[("png", true)])])
    );
}

/// The missing atom comes first in the string: `_add_dep` stops before the
/// USE-dep sibling is selected, so nothing is recorded.
#[test]
fn a_sibling_after_the_missing_atom_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "app-text/viewer-1",
        "",
        "app-text/absent app-text/codec[png]",
    );
    add_ebuild(dir.path(), "app-text/codec-1", "png", "");

    let got = state(dir.path(), &["app-text/viewer"]);
    assert!(got.outcome.error.is_some());
    assert!(got.use_changes.is_empty(), "{:?}", got.use_changes);
}

/// Backtracking runs out with no successful run: get_best_run
/// (_emerge/resolver/backtracking.py Backtracker) reruns the root node, whose
/// parameters are empty, so a USE change only a later attempt recorded is
/// not reported, and the root run's own change is (measured with legacy
/// emerge: only the root run's flag is listed).
#[test]
fn a_later_attempts_use_change_is_not_in_the_root_run() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-text/viewer-2", "", "app-text/absent");
    add_ebuild(
        dir.path(),
        "app-text/viewer-1",
        "",
        "app-text/codec[png] app-text/gone",
    );
    add_ebuild(dir.path(), "app-text/codec-1", "png jpeg", "");

    let got = state(dir.path(), &["app-text/viewer"]);
    assert!(got.outcome.error.is_some(), "{:?}", got.outcome.mergelist);
    assert!(got.use_changes.is_empty(), "{:?}", got.use_changes);

    // The root run records a change of its own: only that one is listed.
    add_ebuild(
        dir.path(),
        "app-text/viewer-2",
        "",
        "app-text/codec[jpeg] app-text/absent",
    );
    let got = state(dir.path(), &["app-text/viewer"]);
    assert!(got.outcome.error.is_some(), "{:?}", got.outcome.mergelist);
    assert_eq!(
        got.use_changes,
        changes(&[("app-text/codec-1", &[("jpeg", true)])])
    );
}
