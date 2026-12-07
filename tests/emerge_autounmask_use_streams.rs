//! `emerge --pretend` when the graph needs autounmask USE changes, and the
//! dependency chain under an unsatisfied dependency.
//!
//! Portage `_emerge/depgraph.py`: `_select_pkg_highest_available_imp`
//! selects a package whose USE must change (`_needed_use_config_changes`,
//! `portage/tests/resolver/test_autounmask.py` "USE changes"), and
//! `display_problems` -> `_display_autounmask` prints the change with its
//! `_get_dep_chain_as_comment` before `_show_unsatisfied_dep` reports a
//! failure with its `(dependency required by ...)` chain.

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

fn stderr(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    session
        .pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
        .1
}

const USE_HEADER: &str = "\nThe following USE changes are necessary to proceed:\n \
     (see \"package.use\" in the portage(5) man page for more details)\n";

const BACKTRACK_NOTE: &str = "\n * In order to avoid wasting time, backtracking has terminated early\n \
     * due to the above autounmask change(s). The --autounmask-backtrack=y\n \
     * option can be used to force further backtracking, but there is no\n \
     * guarantee that it will produce a solution.\n";

#[test]
fn an_argument_use_change_is_reported_before_the_dependency_it_exposes() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-1", "foo", "foo? ( dev-libs/B )");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A[foo]"]),
        format!(
            "{USE_HEADER}# required by dev-libs/A[foo] (argument)\n\
             >=dev-libs/A-1 foo\n\
             {BACKTRACK_NOTE}\n\
             emerge: there are no ebuilds to satisfy \"dev-libs/B\".\n\
             (dependency required by \"dev-libs/A-1::gentoo[foo]\" [ebuild])\n\
             (dependency required by \"dev-libs/A[foo]\" [argument])\n"
        )
    );
    // --autounmask=n keeps the failure on the argument (show_missing_use).
    assert_eq!(
        stderr(dir.path(), &["-p", "--autounmask=n", "dev-libs/A[foo]"]),
        "\nemerge: there are no ebuilds built with USE flags to satisfy \"dev-libs/A[foo]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - dev-libs/A-1::gentoo (Change USE: +foo)\n"
    );
}

#[test]
fn a_dependency_use_change_names_its_parents() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-1", "", "dev-libs/B");
    add_ebuild(dir.path(), "dev-libs/B-1", "", "dev-libs/C[x]");
    add_ebuild(dir.path(), "dev-libs/C-1", "x", "x? ( dev-libs/D )");
    add_ebuild(dir.path(), "dev-libs/C-2", "x", "x? ( dev-libs/D )");

    let report = stderr(dir.path(), &["-p", "dev-libs/A"]);
    assert!(
        report.starts_with(&format!(
            "{USE_HEADER}# required by dev-libs/B-1::gentoo\n\
             # required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             >=dev-libs/C-2 x\n"
        )),
        "{report}"
    );
    assert!(
        report.ends_with(
            "(dependency required by \"dev-libs/C-2::gentoo[x]\" [ebuild])\n\
             (dependency required by \"dev-libs/B-1::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/A-1::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/A\" [argument])\n"
        ),
        "{report}"
    );
}

#[test]
fn an_unsatisfied_dependency_shows_its_chain() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "", "app-misc/missing");

    assert_eq!(
        stderr(dir.path(), &["-p", "app-misc/top"]),
        "\nemerge: there are no ebuilds to satisfy \"app-misc/missing\".\n\
         (dependency required by \"app-misc/top-1::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/top\" [argument])\n"
    );
}

/// `_minimize_children` yields a dependency no package can be selected
/// for before the atoms that select one, so the missing dependency fails the
/// first run before the sibling's USE change is recorded; backtracking to the
/// older version only meets a blocker, and the rerun with the backtracker's
/// best parameters shows the first run's problem.
#[test]
fn a_missing_dependency_is_reported_before_a_sibling_use_change_or_a_later_blocker() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-2", "", "dev-libs/B[foo] dev-libs/Z");
    add_ebuild(dir.path(), "dev-libs/A-1", "", "dev-libs/C");
    add_ebuild(dir.path(), "dev-libs/B-1", "foo", "");
    add_ebuild(dir.path(), "dev-libs/C-1", "", "!dev-libs/A");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A"]),
        "\nemerge: there are no ebuilds to satisfy \"dev-libs/Z\".\n\
         (dependency required by \"dev-libs/A-2::gentoo\" [ebuild])\n\
         (dependency required by \"dev-libs/A\" [argument])\n"
    );
}

/// With a USE change recorded, `_autounmask_backtrack_disabled` stops
/// before the backtrack that would select the blocked older version, and the
/// missing dependency of the changed package is reported.
#[test]
fn a_use_change_stops_backtracking_before_a_blocked_older_version() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-1", "", "dev-libs/B[foo]");
    add_ebuild(dir.path(), "dev-libs/B-2", "foo", "dev-libs/Z");
    add_ebuild(dir.path(), "dev-libs/B-1", "+foo", "!dev-libs/A");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A"]),
        format!(
            "{USE_HEADER}# required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             >=dev-libs/B-2 foo\n\
             {BACKTRACK_NOTE}\n\
             emerge: there are no ebuilds to satisfy \"dev-libs/Z\".\n\
             (dependency required by \"dev-libs/B-2::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/A-1::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/A\" [argument])\n"
        )
    );
}
