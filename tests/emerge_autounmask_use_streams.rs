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

/// `_display_autounmask` builds the chain from the displayed graph's
/// `_parent_atoms` (`_get_dep_chain(pkg, unsatisfied_dependency=True)`,
/// `_emerge/depgraph.py:6327-6356`), not from the first parent that failed:
/// atoms the package matches without the change (d's `=dev-libs/B-1`) are
/// dropped, and `best_match_to_list` prefers c's `>=dev-libs/B-1[foo]` over
/// A's `dev-libs/B[foo]`, which the walk met first.
#[test]
fn a_use_change_chain_starts_at_the_best_matching_parent_atom() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "",
        "dev-libs/B[foo] dev-libs/C dev-libs/D",
    );
    add_ebuild(dir.path(), "dev-libs/B-1", "foo", "");
    add_ebuild(dir.path(), "dev-libs/C-1", "", ">=dev-libs/B-1[foo]");
    add_ebuild(dir.path(), "dev-libs/D-1", "", "=dev-libs/B-1");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A"]),
        format!(
            "{USE_HEADER}# required by dev-libs/C-1::gentoo\n\
             # required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             >=dev-libs/B-1 foo\n"
        )
    );

    // An argument among the parents ends the chain (`if ppkg in
    // self._dynamic_config._initial_arg_list: break`, :6352-6356) when
    // best_match_to_list picks its atom.
    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A", ">=dev-libs/B-1[foo]"]),
        format!(
            "{USE_HEADER}# required by >=dev-libs/B-1[foo] (argument)\n\
             >=dev-libs/B-1 foo\n"
        )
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
        &[
            ("DEPEND", "sys-apps/gone"),
            ("RDEPEND", "sys-apps/lib[gtk]"),
        ],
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
    add_ebuild_deps(
        dir.path(),
        "sys-apps/mid-1",
        "",
        &[("RDEPEND", "sys-apps/gone")],
    );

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
        &[
            ("BDEPEND", "sys-apps/gone-b"),
            ("DEPEND", "sys-apps/gone-d"),
        ],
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
    let (out, err) = session.pretend_streams(&EmergeRequest::parse(["-p", "cat/top"]).unwrap());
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
    assert!(
        !err.contains("cat/gone\".\n(dependency required by \"cat/top-1"),
        "{err}"
    );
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
    add_ebuild_deps(
        dir.path(),
        "cat/top-1",
        "",
        &[("RDEPEND", "cat/lib cat/other")],
    );
    add_ebuild_deps(
        dir.path(),
        "cat/other-1",
        "",
        &[("RDEPEND", "cat/lib[gtk]")],
    );
    add_ebuild_deps(dir.path(), "cat/lib-1", "gtk", &[]);

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let (out, err) = session.pretend_streams(&EmergeRequest::parse(["-p", "cat/top"]).unwrap());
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

/// Portage `depgraph._resolve` serializes the graph (`self.altlist()`,
/// `_emerge/depgraph.py:5695-5698`) before it returns False on a slot
/// conflict (:5700-5705), so a run that recorded a USE change and ended on a
/// slot conflict still has a merge list: `_show_slot_collision_notice`
/// shows it (:1738) and the conflict's USE strings are `_pkg_use_enabled`'s,
/// with the recorded change (:7707-7716). `need_config_change` prints the
/// backtracking note only when the slot conflict handler suggests no
/// changes (:11849-11883).
#[test]
fn a_use_change_with_a_slot_conflict_still_shows_the_merge_list() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "",
        "dev-libs/G:0[foo] dev-libs/C",
    );
    add_ebuild(dir.path(), "dev-libs/C-1", "", "<dev-libs/G-2");
    add_ebuild(dir.path(), "dev-libs/G-2", "foo", "");
    add_ebuild(dir.path(), "dev-libs/G-1", "foo", "");

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let (out, err) = session.pretend_streams(&EmergeRequest::parse(["-pv", "dev-libs/A"]).unwrap());
    assert!(
        out.contains(
            "[ebuild  N     ] dev-libs/G-2::gentoo  USE=\"foo\" 0 KiB\n\
             [ebuild  N     ] dev-libs/G-1::gentoo  USE=\"-foo\" 0 KiB\n\
             [ebuild  N     ] dev-libs/C-1::gentoo  0 KiB\n\
             [ebuild  N     ] dev-libs/A-1::gentoo  0 KiB\n\
             \n\
             Total: 4 packages (4 new), Size of downloads: 0 KiB\n"
        ),
        "{out}"
    );
    assert!(
        err.contains(
            "(dev-libs/G-2:0/0::gentoo, ebuild scheduled for merge) USE=\"foo\" pulled in by"
        ),
        "{err}"
    );
    // G-1 with +foo satisfies both parents, so the slot conflict handler
    // has changes and need_config_change returns before the note.
    assert!(
        err.ends_with(&format!(
            "{USE_HEADER}# required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             >=dev-libs/G-2 foo\n"
        )),
        "{err}"
    );

    // A version conflict no USE change solves: the handler has no changes,
    // so the autounmask branch sets _autounmask_backtrack_disabled.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "",
        ">=dev-libs/G-2:0[foo] dev-libs/C",
    );
    add_ebuild(dir.path(), "dev-libs/C-1", "", "<dev-libs/G-2");
    add_ebuild(dir.path(), "dev-libs/G-2", "foo", "");
    add_ebuild(dir.path(), "dev-libs/G-1", "foo", "");

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let (out, err) = session.pretend_streams(&EmergeRequest::parse(["-pv", "dev-libs/A"]).unwrap());
    assert!(out.contains("Total: 4 packages (4 new)"), "{out}");
    assert!(
        err.ends_with(&format!(
            "{USE_HEADER}# required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             >=dev-libs/G-2 foo\n\
             {BACKTRACK_NOTE}"
        )),
        "{err}"
    );

    // Two USE-dep parents that G-1 satisfies with a USE change: no note.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "",
        "dev-libs/G:0[foo] dev-libs/C",
    );
    add_ebuild(dir.path(), "dev-libs/C-1", "", "dev-libs/G:0[bar]");
    add_ebuild(dir.path(), "dev-libs/G-2", "foo", "");
    add_ebuild(dir.path(), "dev-libs/G-1", "foo bar", "");

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let (out, err) = session.pretend_streams(&EmergeRequest::parse(["-pv", "dev-libs/A"]).unwrap());
    assert!(
        out.contains("[ebuild  N     ] dev-libs/G-1::gentoo  USE=\"bar -foo\" 0 KiB\n"),
        "{out}"
    );
    assert!(err.contains(USE_HEADER), "{err}");
    assert!(!err.contains(BACKTRACK_NOTE), "{err}");
}

fn add_installed_with_use(root: &Path, cat_pkg_ver: &str, iuse: &str, use_flags: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("IUSE"), &format!("{iuse}\n"));
    write(&pkg.join("USE"), &format!("{use_flags}\n"));
    write(&pkg.join("repository"), "gentoo\n");
}

/// Portage `_wrapped_select_pkg_highest_available_imp`: below an ebuild
/// rejected only for its USE (packages_with_invalid_use_config), every
/// candidate is skipped (higher_version_rejected), the installed one too
/// with --update (dont_miss_updates), whatever the dependency's depth.
/// Beyond the update depth the autounmask level matches the ebuild with
/// the USE change, nothing is rejected and the installed package is kept;
/// with --autounmask=n (or --autounmask-use=n) no level can change USE, so
/// the dependency is unsatisfied.
#[test]
fn an_update_skips_the_installed_match_below_a_use_rejected_ebuild_without_autounmask() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/App-1", "", "dev-libs/Lib[ssl]");
    add_ebuild(dir.path(), "dev-libs/Lib-1", "ssl", "");
    add_ebuild(dir.path(), "dev-libs/Lib-2", "ssl", "");
    add_installed_with_use(dir.path(), "dev-libs/Lib-1", "ssl", "ssl");

    let unsatisfied = "\nemerge: there are no ebuilds built with USE flags to satisfy \"dev-libs/Lib[ssl]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - dev-libs/Lib-2::gentoo (Change USE: +ssl)\n\
         (dependency required by \"dev-libs/App-1::gentoo\" [ebuild])\n\
         (dependency required by \"dev-libs/App\" [argument])\n";
    assert_eq!(
        stderr(dir.path(), &["-pu", "--autounmask=n", "dev-libs/App"]),
        unsatisfied
    );
    assert_eq!(
        stderr(dir.path(), &["-pu", "--autounmask-use=n", "dev-libs/App"]),
        unsatisfied
    );
    // create_depgraph_params.py:64-68: `--binpkg-respect-use=y` makes
    // autounmask_use "n" (autounmask_keep_use, and with --autounmask unset
    // autounmask stays None), even under an explicit --autounmask=y.
    assert_eq!(
        stderr(
            dir.path(),
            &["-pu", "--binpkg-respect-use=y", "dev-libs/App"]
        ),
        unsatisfied
    );
    assert_eq!(
        stderr(
            dir.path(),
            &[
                "-pu",
                "--autounmask=y",
                "--binpkg-respect-use=y",
                "dev-libs/App"
            ]
        ),
        unsatisfied
    );
    // --binpkg-respect-use=n leaves autounmask_use alone.
    assert_eq!(
        stderr(
            dir.path(),
            &["-pu", "--binpkg-respect-use=n", "dev-libs/App"]
        ),
        ""
    );
    // The autounmask level keeps the installed package beyond the depth.
    assert_eq!(stderr(dir.path(), &["-pu", "dev-libs/App"]), "");
    // Without --update, avoid_update returns the installed match.
    assert_eq!(
        stderr(dir.path(), &["-p", "--autounmask=n", "dev-libs/App"]),
        ""
    );
}

/// Portage `_wrapped_select_pkg_highest_available_imp` without --update
/// returns the installed match (`avoid_update`): no ebuild matches the
/// argument's USE deps, so `found_available_arg` stays false and the
/// installed package is not skipped. `_want_installed_pkg` refuses it for
/// an argument outside selective mode at every autounmask level, so the
/// argument is unsatisfied. `_show_unsatisfied_dep` judges each ebuild by
/// `_pkg_use_enabled`, which includes the change recorded for the best one,
/// so only the lower version needs a USE change.
#[test]
fn a_non_selective_argument_refuses_its_installed_match_without_a_use_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/Lib-1", "ssl", "");
    add_ebuild(dir.path(), "dev-libs/Lib-2", "ssl", "");
    add_installed_with_use(dir.path(), "dev-libs/Lib-1", "ssl", "ssl");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/Lib[ssl]"]),
        "\nemerge: there are no ebuilds built with USE flags to satisfy \"dev-libs/Lib[ssl]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - dev-libs/Lib-1::gentoo (Change USE: +ssl)\n"
    );
    // With --update the installed match is not returned first: the
    // autounmask level selects the best ebuild with the USE change.
    assert!(
        stderr(dir.path(), &["-pu", "dev-libs/Lib[ssl]"]).starts_with(&format!(
            "{USE_HEADER}# required by dev-libs/Lib[ssl] (argument)\n>=dev-libs/Lib-2 ssl\n"
        ))
    );
    // Selective mode (_want_installed_pkg) keeps the installed match.
    assert_eq!(
        stderr(dir.path(), &["-p", "--noreplace", "dev-libs/Lib[ssl]"]),
        ""
    );
}

/// Portage `_show_unsatisfied_dep`: an ebuild matching the atom with its
/// `_pkg_use_enabled` USE (here the configured default, or the recorded
/// autounmask change) and masked by nothing goes to masked_packages with no
/// reasons, so the masked report lists it as "(masked by: )".
#[test]
fn a_refused_argument_lists_its_use_matching_ebuilds_as_masked_by_nothing() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/Lib-1", "+ssl", "");
    add_ebuild(dir.path(), "dev-libs/Lib-2", "ssl", "");
    add_installed_with_use(dir.path(), "dev-libs/Lib-1", "ssl", "ssl");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/Lib[ssl]"]),
        "\n!!! All ebuilds that could satisfy \"dev-libs/Lib[ssl]\" have been masked.\n\
         !!! One of the following masked packages is required to complete your request:\n\
         - dev-libs/Lib-2::gentoo (masked by: )\n\
         - dev-libs/Lib-1::gentoo (masked by: )\n\
         \n\
         For more information, see the MASKED PACKAGES section in the emerge\n\
         man page or refer to the Gentoo Handbook.\n\
         \n"
    );
}

fn add_unstable_ebuild(root: &Path, cat_pkg_ver: &str, iuse: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"~amd64\"\nIUSE=\"{iuse}\"\n"),
    );
}

/// Portage `dep_zapdeps` (portage/dep/dep_check.py) bins a choice that is
/// available once its USE deps are ignored (`mydbapi_match_pkgs(atom.without_use)`)
/// but not as it is in unsat_use_non_installed, ahead of the `other` bin of
/// a choice with no package at all, so autounmask selects it with a USE
/// change instead of reporting the missing first choice.
#[test]
fn an_any_of_choice_needing_a_use_change_comes_before_a_missing_choice() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "",
        "|| ( dev-libs/D dev-libs/C[bar] )",
    );
    add_ebuild(dir.path(), "dev-libs/C-1", "bar", "");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A"]),
        format!(
            "{USE_HEADER}# required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             >=dev-libs/C-1 bar\n"
        )
    );
}

/// Portage `dep_zapdeps`: under --emptytree an installed choice whose ebuild
/// is keyword-masked is not all_available and goes to other_installed, which
/// comes after the unsat_use bins, so the choice needing a USE change wins.
#[test]
fn an_any_of_choice_needing_a_use_change_comes_before_an_installed_masked_choice() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "",
        "|| ( dev-libs/C[bar] dev-libs/D[baz] )",
    );
    add_unstable_ebuild(dir.path(), "dev-libs/C-1", "bar");
    add_installed_with_use(dir.path(), "dev-libs/C-1", "bar", "");
    add_ebuild(dir.path(), "dev-libs/D-1", "baz", "");

    assert_eq!(
        stderr(dir.path(), &["-pe", "dev-libs/A"]),
        format!(
            "{USE_HEADER}# required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             >=dev-libs/D-1 baz\n"
        )
    );
}

/// Portage `dep_zapdeps`: a choice whose needed flag is in use.mask
/// (`all_use_unmasked` false) goes to `other`, but it is all_available, so
/// the first `allow_masked=False` pass still returns it before an earlier
/// choice with no package.
#[test]
fn an_any_of_choice_with_a_masked_use_change_comes_before_a_missing_choice() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    write(
        &dir.path().join("etc/portage/make.profile/use.mask"),
        "bar\n",
    );
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "",
        "|| ( dev-libs/D dev-libs/C[bar] )",
    );
    add_ebuild(dir.path(), "dev-libs/C-1", "bar", "");

    let report = stderr(dir.path(), &["-p", "dev-libs/A"]);
    assert!(report.contains("\"dev-libs/C[bar]\""), "{report}");
    assert!(!report.contains("\"dev-libs/D\""), "{report}");
}

/// Portage `_display_autounmask`'s `check_if_latest(pkg, check_visibility=True)`
/// walks every db of the depgraph (ebuilds and installed packages) and skips
/// invisible ones: a newer installed package in the slot makes the line
/// `=cpv`, a newer keyword-masked ebuild does not count.
#[test]
fn a_use_change_line_counts_newer_installed_packages_but_not_masked_ebuilds() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-1", "", "dev-libs/B[foo]");
    add_ebuild(dir.path(), "dev-libs/B-1", "foo", "");
    add_installed_with_use(dir.path(), "dev-libs/B-3", "foo", "");
    let expected = |line: &str| {
        format!(
            "{USE_HEADER}# required by dev-libs/A-1::gentoo\n\
             # required by dev-libs/A (argument)\n\
             {line}\n"
        )
    };
    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A"]),
        expected("=dev-libs/B-1 foo")
    );
    assert_eq!(
        stderr(dir.path(), &["-pe", "dev-libs/A"]),
        expected("=dev-libs/B-1 foo")
    );

    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-1", "", "dev-libs/B[foo]");
    add_ebuild(dir.path(), "dev-libs/B-1", "foo", "");
    add_unstable_ebuild(dir.path(), "dev-libs/B-2", "foo");
    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A"]),
        expected(">=dev-libs/B-1 foo")
    );
}

fn base_with_arch_implicit(root: &Path) {
    base(root);
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\nUSE=\"amd64\"\n\
         USE_EXPAND_IMPLICIT=\"ARCH\"\nUSE_EXPAND_UNPREFIXED=\"ARCH\"\n\
         USE_EXPAND_VALUES_ARCH=\"amd64 x86\"\n",
    );
}

/// Portage `_show_unsatisfied_dep` sorts each ebuild by
/// `pkg.iuse.is_valid_flag(atom.unevaluated_atom.use.required)`: from EAPI 5
/// on (iuse_effective) Package._iuse.is_valid_flag accepts the implicit ARCH
/// flag, so an ebuild matched through it, with the recorded autounmask
/// change for the best one, goes to masked_packages ("(masked by: )"),
/// not missing_use. A default-less required flag the ebuild lacks in IUSE
/// (and implicit IUSE) makes it a missing_use package ("Missing IUSE").
#[test]
fn the_unsatisfied_report_judges_required_flags_by_effective_iuse() {
    let dir = tempfile::tempdir().unwrap();
    base_with_arch_implicit(dir.path());
    add_ebuild(dir.path(), "dev-libs/Lib-1", "+ssl", "");
    add_ebuild(dir.path(), "dev-libs/Lib-2", "ssl", "");
    add_installed_with_use(dir.path(), "dev-libs/Lib-1", "ssl", "ssl amd64");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/Lib[ssl,amd64]"]),
        "\n!!! All ebuilds that could satisfy \"dev-libs/Lib[ssl,amd64]\" have been masked.\n\
         !!! One of the following masked packages is required to complete your request:\n\
         - dev-libs/Lib-2::gentoo (masked by: )\n\
         - dev-libs/Lib-1::gentoo (masked by: )\n\
         \n\
         For more information, see the MASKED PACKAGES section in the emerge\n\
         man page or refer to the Gentoo Handbook.\n\
         \n"
    );

    let dir = tempfile::tempdir().unwrap();
    base_with_arch_implicit(dir.path());
    add_ebuild(dir.path(), "dev-libs/Lib-1", "+ssl", "");
    add_ebuild(dir.path(), "dev-libs/Lib-2", "ssl gtk", "");
    add_installed_with_use(dir.path(), "dev-libs/Lib-1", "ssl gtk", "ssl gtk");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/Lib[ssl,gtk]"]),
        "\nemerge: there are no ebuilds built with USE flags to satisfy \"dev-libs/Lib[ssl,gtk]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - dev-libs/Lib-1::gentoo (Missing IUSE: gtk)\n"
    );
}
