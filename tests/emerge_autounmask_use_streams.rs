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

fn add_ebuild_deps(root: &Path, cat_pkg_ver: &str, iuse: &str, deps: &[(&str, &str)]) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    let mut body = format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\n");
    for (key, value) in deps {
        body.push_str(&format!("{key}=\"{value}\"\n"));
    }
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &body,
    );
}

/// `_add_pkg_deps` adds RDEPEND before DEPEND, so the USE change an RDEPEND
/// atom needs is recorded before the missing DEPEND atom ends the run; then
/// `need_config_change` (`_have_autounmask_changes`) stops
/// `_backtrack_depgraph` instead of masking the newest version and resolving
/// with the older one.
#[test]
fn a_use_change_before_a_missing_build_dependency_stops_backtracking() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild_deps(dir.path(), "sys-apps/top-1", "", &[]);
    add_ebuild_deps(
        dir.path(),
        "sys-apps/top-2",
        "",
        &[("DEPEND", "sys-apps/gone"), ("RDEPEND", "sys-apps/lib[gtk]")],
    );
    add_ebuild_deps(dir.path(), "sys-apps/lib-1", "gtk", &[]);

    assert_eq!(
        stderr(dir.path(), &["-p", "sys-apps/top"]),
        format!(
            "{USE_HEADER}# required by sys-apps/top-2::gentoo\n\
             # required by sys-apps/top (argument)\n\
             >=sys-apps/lib-1 gtk\n\
             {BACKTRACK_NOTE}\n\
             emerge: there are no ebuilds to satisfy \"sys-apps/gone\".\n\
             (dependency required by \"sys-apps/top-2::gentoo\" [ebuild])\n\
             (dependency required by \"sys-apps/top\" [argument])\n"
        )
    );
}

/// The USE change of one dependency and a missing dependency deeper under a
/// sibling: the rerun with the change applied does not backtrack either.
#[test]
fn a_use_change_stops_backtracking_on_a_sibling_missing_dependency() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild_deps(dir.path(), "sys-apps/top-1", "", &[]);
    add_ebuild_deps(
        dir.path(),
        "sys-apps/top-2",
        "",
        &[("RDEPEND", "sys-apps/lib[gtk] sys-apps/mid")],
    );
    add_ebuild_deps(dir.path(), "sys-apps/lib-1", "gtk", &[]);
    add_ebuild_deps(dir.path(), "sys-apps/mid-1", "", &[("RDEPEND", "sys-apps/gone")]);

    let report = stderr(dir.path(), &["-p", "sys-apps/top"]);
    assert!(report.contains(BACKTRACK_NOTE), "{report}");
    assert!(
        report.ends_with(
            "(dependency required by \"sys-apps/mid-1::gentoo\" [ebuild])\n\
             (dependency required by \"sys-apps/top-2::gentoo\" [ebuild])\n\
             (dependency required by \"sys-apps/top\" [argument])\n"
        ),
        "{report}"
    );
}

/// Missing atoms in several dependency strings: the first string
/// `_add_pkg_deps` adds (RDEPEND, PDEPEND, DEPEND, BDEPEND) is reported.
#[test]
fn missing_dependencies_are_reported_in_add_pkg_deps_order() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild_deps(
        dir.path(),
        "sys-apps/top-1",
        "",
        &[
            ("BDEPEND", "sys-apps/gone-b"),
            ("DEPEND", "sys-apps/gone-d"),
            ("PDEPEND", "sys-apps/gone-p"),
        ],
    );
    let report = stderr(dir.path(), &["-p", "sys-apps/top"]);
    assert!(report.contains("\"sys-apps/gone-p\""), "{report}");
    add_ebuild_deps(
        dir.path(),
        "sys-apps/top-1",
        "",
        &[("BDEPEND", "sys-apps/gone-b"), ("DEPEND", "sys-apps/gone-d")],
    );
    let report = stderr(dir.path(), &["-p", "sys-apps/top"]);
    assert!(report.contains("\"sys-apps/gone-d\""), "{report}");
}

/// `need_config_change` looks only at the run that just finished: the
/// newest version fails on a missing DEPEND before any USE change is
/// recorded, so `_backtrack_depgraph` still masks it, and the older version's
/// run records the USE change and is reported.
#[test]
fn a_missing_dependency_still_backtracks_to_a_version_needing_a_use_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild_deps(dir.path(), "cat/top-2", "", &[("DEPEND", "cat/gone")]);
    add_ebuild_deps(dir.path(), "cat/top-1", "", &[("RDEPEND", "cat/lib[gtk]")]);
    add_ebuild_deps(dir.path(), "cat/lib-1", "gtk", &[]);

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let (out, err) =
        session.pretend_streams(&EmergeRequest::parse(["-p", "cat/top"]).unwrap());
    assert!(out.contains("cat/top-1 "), "{out}");
    assert!(!out.contains("cat/top-2"), "{out}");
    assert!(
        err.contains(&format!(
            "{USE_HEADER}# required by cat/top-1::gentoo\n\
             # required by cat/top (argument)\n\
             >=cat/lib-1 gtk\n"
        )),
        "{err}"
    );
    assert!(!err.contains("cat/gone\".\n(dependency required by \"cat/top-1"), "{err}");
}

/// `_have_autounmask_changes` sees only the changes the finished run put in
/// `_needed_use_config_changes`: top-2 pulls cat/lib through a plain atom
/// (no USE dep), so its run records no USE change even though the rerun
/// carries lib's gtk override for cat/other's `cat/lib[gtk]`. The missing
/// DEPEND still backtracks (`need_config_change` is false) to top-1, whose
/// run records the change.
#[test]
fn a_plain_atom_on_an_overridden_package_does_not_stop_backtracking() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild_deps(
        dir.path(),
        "cat/top-2",
        "",
        &[("DEPEND", "cat/gone"), ("RDEPEND", "cat/lib")],
    );
    add_ebuild_deps(dir.path(), "cat/top-1", "", &[("RDEPEND", "cat/lib cat/other")]);
    add_ebuild_deps(dir.path(), "cat/other-1", "", &[("RDEPEND", "cat/lib[gtk]")]);
    add_ebuild_deps(dir.path(), "cat/lib-1", "gtk", &[]);

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let (out, err) =
        session.pretend_streams(&EmergeRequest::parse(["-p", "cat/top"]).unwrap());
    assert!(out.contains("cat/top-1 "), "{out}");
    assert!(!out.contains("cat/top-2"), "{out}");
    assert!(
        err.contains(&format!(
            "{USE_HEADER}# required by cat/other-1::gentoo\n\
             # required by cat/top-1::gentoo\n\
             # required by cat/top (argument)\n\
             >=cat/lib-1 gtk\n"
        )),
        "{err}"
    );
    assert!(!err.contains(BACKTRACK_NOTE), "{err}");
}

/// An autounmask USE change overrides the user's /etc/portage/package.use:
/// `depgraph._pkg_use_enabled` starts from `pkg.use.enabled` (package.use
/// already applied) and adds `_needed_use_config_changes` on top, so the
/// package is selected with the change and the merge list is shown, as in
/// `portage/tests/resolver/test_autounmask.py`, instead of failing with the
/// 'built with USE flags' report.
#[test]
fn a_use_change_overrides_the_users_package_use() {
    for (package_use, wanted, change) in [("dev-libs/B -foo\n", "dev-libs/B[foo]", "foo")] {
        let dir = tempfile::tempdir().unwrap();
        base(dir.path());
        write(&dir.path().join("etc/portage/package.use"), package_use);
        add_ebuild(dir.path(), "dev-libs/A-1", "", wanted);
        add_ebuild(dir.path(), "dev-libs/B-1", "foo", "");

        let session = Session::load(dir.path(), dir.path()).unwrap();
        let (out, err) =
            session.pretend_streams(&EmergeRequest::parse(["-p", "dev-libs/A"]).unwrap());
        assert!(out.contains("dev-libs/B-1"), "{out}");
        assert!(out.contains("dev-libs/A-1"), "{out}");
        assert_eq!(
            err,
            format!(
                "{USE_HEADER}# required by dev-libs/A-1::gentoo\n\
                 # required by dev-libs/A (argument)\n\
                 >=dev-libs/B-1 {change}\n"
            )
        );
    }
}
