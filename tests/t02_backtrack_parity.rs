//! `emerge --pretend` cases of thread T02 where diverge resolved what
//! Portage fails on, or kept what Portage replaces. Each case was checked
//! against emerge 3.0.83 with `theseus check`.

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
        &root.join("var/db/repos/gentoo/profiles/categories"),
        "dev-libs\nmedia-libs\nsys-apps\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

/// An ebuild with the given metadata lines (`KEY="value"`).
fn ebuild(root: &Path, cpv: &str, lines: &[(&str, &str)]) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let (cp, ver) = if ver.starts_with('r') {
        let (cp2, v2) = cp.rsplit_once('-').unwrap();
        (cp2, format!("{v2}-{ver}"))
    } else {
        (cp, ver.to_string())
    };
    let pkg = cp.rsplit_once('/').unwrap().1;
    // EAPI is set first, as in any ebuild (the lines start with it).
    let mut text = String::new();
    for (key, value) in lines {
        text.push_str(&format!("{key}=\"{value}\"\n"));
    }
    if !lines.iter().any(|(key, _)| *key == "SLOT") {
        text.push_str("SLOT=\"0\"\n");
    }
    text.push_str("KEYWORDS=\"amd64\"\n");
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &text,
    );
}

/// An installed package: its vdb entry, with the given files.
fn installed(root: &Path, cpv: &str, files: &[(&str, &str)]) {
    let dir = root.join("var/db/pkg").join(cpv);
    let has = |name: &str| files.iter().any(|(key, _)| *key == name);
    for (key, value) in files {
        write(&dir.join(key), &format!("{value}\n"));
    }
    if !has("SLOT") {
        write(&dir.join("SLOT"), "0\n");
    }
    if !has("repository") {
        write(&dir.join("repository"), "gentoo\n");
    }
    if !has("KEYWORDS") {
        write(&dir.join("KEYWORDS"), "amd64\n");
    }
    write(&dir.join("CONTENTS"), "");
    write(&dir.join("BUILD_TIME"), "0\n");
    let pf = cpv.rsplit_once('/').unwrap().1;
    let ebuild: String = files
        .iter()
        .map(|(key, value)| format!("{key}=\"{value}\"\n"))
        .collect();
    write(&dir.join(format!("{pf}.ebuild")), &ebuild);
}

fn normalize_timing(stdout: &str) -> String {
    let Some(start) = stdout.find("took ") else {
        return stdout.to_string();
    };
    let rest = &stdout[start + 5..];
    let end = rest.find(" s ").unwrap();
    format!("{}took ?{}", &stdout[..start], &rest[end..])
}

fn streams(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr) =
        session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    (normalize_timing(&stdout), stderr)
}

fn backtracks(stdout: &str) -> &str {
    let start = stdout.find("(backtrack: ").expect(stdout) + "(backtrack: ".len();
    let end = stdout[start..].find('/').unwrap();
    &stdout[start..start + end]
}

#[test]
fn missing_dependency_masks_only_the_parent_that_added_it() {
    // Backtracker._feedback_missing_dep (_emerge/resolver/backtracking.py)
    // masks exactly `dep.parent` of the "missing dependency" _add_dep
    // recorded (depgraph.py:3517): baz-1, not the bar-2 above it. The rerun
    // picks util[-qt] for bar-2's || ( ), which fails only on its USE deps,
    // so _add_dep records no backtrack info ("Do not backtrack if only USE
    // have to be changed") and get_best_run's root run is shown.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "dev-libs/bar-1", &[("EAPI", "8")]);
    ebuild(
        dir.path(),
        "dev-libs/bar-2",
        &[
            ("EAPI", "8"),
            ("RDEPEND", "|| ( dev-libs/baz dev-libs/util[-qt] )"),
        ],
    );
    ebuild(
        dir.path(),
        "dev-libs/baz-1",
        &[("EAPI", "8"), ("PDEPEND", "=dev-libs/foo-1.5")],
    );
    ebuild(
        dir.path(),
        "dev-libs/util-1",
        &[("EAPI", "8"), ("IUSE", "gtk")],
    );

    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-libs/bar"]);
    assert_eq!(backtracks(&stdout), "1", "{stdout}");
    assert!(!stdout.contains("[ebuild"), "{stdout}");
    assert!(
        stderr.contains(
            "emerge: there are no ebuilds to satisfy \"=dev-libs/foo-1.5\".\n\
             (dependency required by \"dev-libs/baz-1::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/bar-2::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/bar\" [argument])\n"
        ),
        "{stderr}"
    );
}

/// Installed util-3 needs `<dev-libs/foo-2`; installed foo-1, available
/// foo-1 and foo-2.
fn broken_deep_dependency_tree(root: &Path, util_keywords_unstable: bool) {
    base(root);
    let mut util = vec![("EAPI", "8"), ("RDEPEND", "<dev-libs/foo-2")];
    if util_keywords_unstable {
        util.push(("KEYWORDS", "~amd64"));
    }
    ebuild(root, "dev-libs/util-3", &util);
    ebuild(root, "dev-libs/foo-1", &[("EAPI", "8")]);
    ebuild(root, "dev-libs/foo-2", &[("EAPI", "8")]);
    installed(
        root,
        "dev-libs/util-3",
        &[
            ("EAPI", "8"),
            ("RDEPEND", "<dev-libs/foo-2"),
            ("COUNTER", "1"),
        ],
    );
    installed(root, "dev-libs/foo-1", &[("EAPI", "8"), ("COUNTER", "2")]);
    write(
        &root.join("var/lib/portage/world"),
        "dev-libs/foo\ndev-libs/util\n",
    );
}

#[test]
fn complete_mode_reports_a_broken_deep_dependency_as_a_slot_conflict() {
    // _complete_graph (depgraph.py:8635-8691): the foo-2 upgrade is a
    // version change, so complete mode walks @world. util-3's `<foo-2` is
    // unsatisfied in the graph but the installed foo-1 satisfied it, so
    // "a scheduled installation broke a deep dependency" and foo-1 is added
    // to the graph (:8803-8837). The slot conflict masks foo-2, and the
    // argument gets foo-1 again.
    let dir = tempfile::tempdir().unwrap();
    broken_deep_dependency_tree(dir.path(), false);

    let (stdout, _) = streams(dir.path(), &["-p", "dev-libs/foo"]);
    assert!(
        stdout.contains("[ebuild   R    ] dev-libs/foo-1 "),
        "{stdout}"
    );
    assert!(!stdout.contains("dev-libs/foo-2"), "{stdout}");
}

#[test]
fn complete_mode_leaves_an_initially_unsatisfied_dependency_alone() {
    // The same walk: a dependency no installed package satisfied before is
    // only `_initially_unsatisfied_deps` (depgraph.py:8806-8809), so the
    // upgrade stays.
    let dir = tempfile::tempdir().unwrap();
    broken_deep_dependency_tree(dir.path(), false);
    fs::remove_dir_all(dir.path().join("var/db/pkg/dev-libs/foo-1")).unwrap();
    ebuild(
        dir.path(),
        "dev-libs/bar-1",
        &[("EAPI", "8"), ("RDEPEND", "dev-libs/foo")],
    );
    installed(
        dir.path(),
        "dev-libs/foo-0",
        &[("EAPI", "8"), ("COUNTER", "3")],
    );
    write(
        &dir.path()
            .join("var/db/repos/gentoo/dev-libs/util/util-3.ebuild"),
        "EAPI=\"8\"\nRDEPEND=\"<dev-libs/foo-0\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
    );

    let (stdout, _) = streams(dir.path(), &["-p", "dev-libs/foo"]);
    assert!(
        stdout.contains("[ebuild     U  ] dev-libs/foo-2 [0]"),
        "{stdout}"
    );
}

#[test]
fn newuse_compares_the_highest_installed_package_with_the_best_ebuild() {
    // _wrapped_select_pkg_highest_available_imp: with --newuse the first
    // (highest) installed package is compared with `myeb`, the best ebuild
    // matched, whatever its slot (depgraph.py:8302-8331); qux-3's IUSE
    // differs from the installed qux-1's, so qux-1 is dropped and qux-3 is
    // pulled in. --noreplace does not compare flags and keeps qux-1.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "sys-apps/qux-1",
        &[("EAPI", "8"), ("IUSE", "static-libs")],
    );
    ebuild(
        dir.path(),
        "sys-apps/qux-3",
        &[("EAPI", "8"), ("IUSE", "+doc"), ("SLOT", "2")],
    );
    installed(
        dir.path(),
        "sys-apps/qux-1",
        &[("EAPI", "8"), ("IUSE", "static-libs"), ("COUNTER", "1")],
    );

    let (stdout, _) = streams(dir.path(), &["-p", "--newuse", "sys-apps/qux"]);
    assert!(
        stdout.contains("[ebuild  NS    ] sys-apps/qux-3 [1]"),
        "{stdout}"
    );
    let (stdout, _) = streams(dir.path(), &["-p", "--noreplace", "sys-apps/qux"]);
    assert!(!stdout.contains("[ebuild"), "{stdout}");
}

/// Installed glib-1 (no visible ebuild: its ebuild is ~amd64) needs
/// `=dev-libs/zlib-1[X?]`; zlib-1 has no IUSE X.
fn conditional_use_dep_tree(root: &Path) {
    base(root);
    let glib = [
        ("EAPI", "8"),
        ("IUSE", "test"),
        ("RDEPEND", "=dev-libs/zlib-1[X?]"),
    ];
    ebuild(root, "dev-libs/glib-1", &glib);
    write(&root.join("etc/portage/package.mask"), "dev-libs/glib\n");
    ebuild(root, "dev-libs/zlib-1", &[("EAPI", "7")]);
    let mut glib_installed = glib.to_vec();
    glib_installed.push(("COUNTER", "1"));
    installed(root, "dev-libs/glib-1", &glib_installed);
    write(&root.join("var/lib/portage/world"), "dev-libs/glib\n");
}

#[test]
fn installed_package_without_visible_ebuild_has_its_deps_walked() {
    // _select_package returns the installed glib-1 for the @selected atom
    // (no ebuild matches, so `found_available_arg` stays false,
    // depgraph.py:7891-7896); _add_pkg / _add_pkg_deps walk its deps under
    // --deep. The unevaluated `[X?]` needs IUSE X even though the parent's X
    // is off (_show_unsatisfied_dep checks `atom.unevaluated_atom.use.required`,
    // depgraph.py:6623-6634, 6741-6748), and its USE-less form selects zlib-1,
    // so _add_dep records no backtrack and the run fails.
    let dir = tempfile::tempdir().unwrap();
    conditional_use_dep_tree(dir.path());

    let (stdout, stderr) = streams(dir.path(), &["-p", "--deep", "@world"]);
    assert_eq!(backtracks(&stdout), "0", "{stdout}");
    assert!(!stdout.contains("[ebuild"), "{stdout}");
    assert!(
        stderr.contains(
            "emerge: there are no ebuilds built with USE flags to satisfy \"=dev-libs/zlib-1[X?]\".\n\
             !!! One of the following packages is required to complete your request:\n\
             - dev-libs/zlib-1::gentoo (Missing IUSE: X)\n\
             (dependency required by \"dev-libs/glib-1::gentoo\" [installed])\n"
        ),
        "{stderr}"
    );
}

#[test]
fn installed_package_without_visible_ebuild_has_its_deps_walked_counter_case() {
    // The same walk with a dependency zlib-1 satisfies: nothing to merge.
    let dir = tempfile::tempdir().unwrap();
    conditional_use_dep_tree(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/zlib-1",
        &[("EAPI", "7"), ("IUSE", "X")],
    );

    let (stdout, _) = streams(dir.path(), &["-p", "--deep", "@world"]);
    assert!(
        stdout.contains("[ebuild  N     ] dev-libs/zlib-1"),
        "{stdout}"
    );
}

#[test]
fn runtime_masked_ebuild_keeps_its_installed_world_package() {
    // Backtracking masks core-2's ebuild for its missing BDEPEND
    // (_feedback_missing_dep). runtime_pkg_mask only skips the ebuild in
    // _select_pkg_highest_available_imp (depgraph.py:7910-7912); it still
    // exists, so the @selected atom selects the installed core-2, whose deps
    // pull qux-2 in, and installed glib-2's weak blocker uninstalls glib-2.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "sys-apps/core-2",
        &[
            ("EAPI", "8"),
            ("RDEPEND", "sys-apps/qux"),
            ("BDEPEND", "sys-apps/missing"),
        ],
    );
    ebuild(dir.path(), "sys-apps/qux-2", &[("EAPI", "8")]);
    ebuild(
        dir.path(),
        "sys-apps/glib-2",
        &[("EAPI", "8"), ("RDEPEND", "!sys-apps/qux")],
    );
    installed(
        dir.path(),
        "sys-apps/core-2",
        &[("EAPI", "8"), ("RDEPEND", "sys-apps/qux"), ("COUNTER", "1")],
    );
    installed(
        dir.path(),
        "sys-apps/glib-2",
        &[
            ("EAPI", "8"),
            ("RDEPEND", "!sys-apps/qux"),
            ("COUNTER", "2"),
        ],
    );
    write(&dir.path().join("var/lib/portage/world"), "sys-apps/core\n");

    let (stdout, _) = streams(dir.path(), &["-p", "--deep", "@world"]);
    assert_eq!(backtracks(&stdout), "1", "{stdout}");
    assert!(
        stdout.contains("[ebuild  N     ] sys-apps/qux-2"),
        "{stdout}"
    );
    assert!(
        stdout.contains("[uninstall     ] sys-apps/glib-2"),
        "{stdout}"
    );
}

#[test]
fn use_only_failure_does_not_retry_an_any_of_choice() {
    // foo-2-r1's DEPEND `|| ( dev-libs/bar media-libs/core )` takes the
    // installed bar-1.5 (dep_zapdeps). bar-1.5's `=media-libs/libpng-1.5[X]`
    // fails only on its USE deps, so _add_dep records no backtrack info
    // ("Do not backtrack if only USE have to be changed",
    // depgraph.py:3488-3522) and no run tries the other choice.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/foo-2",
        &[
            ("EAPI", "8"),
            ("DEPEND", "|| ( dev-libs/bar media-libs/core )"),
        ],
    );
    ebuild(dir.path(), "media-libs/core-1", &[("EAPI", "8")]);
    ebuild(
        dir.path(),
        "media-libs/libpng-1.5",
        &[("EAPI", "8"), ("IUSE", "gtk")],
    );
    installed(
        dir.path(),
        "dev-libs/bar-1.5",
        &[
            ("EAPI", "7"),
            ("RDEPEND", "=media-libs/libpng-1.5[X]"),
            ("COUNTER", "2"),
        ],
    );
    installed(
        dir.path(),
        "dev-libs/foo-2",
        &[
            ("EAPI", "8"),
            ("DEPEND", "|| ( dev-libs/bar media-libs/core )"),
            ("COUNTER", "1"),
        ],
    );
    write(&dir.path().join("var/lib/portage/world"), "dev-libs/foo\n");

    let (stdout, stderr) = streams(dir.path(), &["-p", "--deep", "@world"]);
    assert!(!stdout.contains("media-libs/core"), "{stdout}");
    assert!(
        stderr.contains(
            "emerge: there are no ebuilds built with USE flags to satisfy \"=media-libs/libpng-1.5[X]\"."
        ),
        "{stderr}"
    );
}

#[test]
fn runtime_masked_installed_package_still_breaks_a_deep_dependency() {
    // The first run's slot conflict masks ncurses-1, ebuild and installed
    // (_feedback_slot_conflict). runtime_pkg_mask only skips packages in
    // _select_pkg_highest_available_imp (depgraph.py:7910-7912): the
    // FakeVartree still holds the installed ncurses-1, so ncurses-3 is still a
    // version change for _complete_graph (:8676-8691) and zlib-1's broken
    // `<ncurses-2` adds the installed ncurses-1 through
    // _select_pkg_from_installed (:8561-8603, :8803-8837): a slot conflict
    // again. Its backtrack node equals the one already added (Backtracker._add),
    // so only the ncurses-3 mask is left, which fails: 3 steps, then
    // get_best_run's root run.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "media-libs/ncurses-1", &[("EAPI", "6")]);
    ebuild(dir.path(), "media-libs/ncurses-3", &[("EAPI", "7")]);
    ebuild(
        dir.path(),
        "media-libs/zlib-1",
        &[("EAPI", "8"), ("RDEPEND", "<media-libs/ncurses-2")],
    );
    installed(
        dir.path(),
        "media-libs/ncurses-1",
        &[("EAPI", "6"), ("COUNTER", "3")],
    );
    installed(
        dir.path(),
        "media-libs/ncurses-3",
        &[("EAPI", "7"), ("COUNTER", "2")],
    );
    installed(
        dir.path(),
        "media-libs/zlib-1",
        &[
            ("EAPI", "8"),
            ("RDEPEND", "<media-libs/ncurses-2"),
            ("COUNTER", "1"),
        ],
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/ncurses\nmedia-libs/zlib\n",
    );

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let request = EmergeRequest::parse(["-p", ">=media-libs/ncurses-2"]).unwrap();
    assert!(session.resolve(&request).error.is_some());
    let (stdout, _) = streams(dir.path(), &["-p", ">=media-libs/ncurses-2"]);
    assert_eq!(backtracks(&stdout), "3", "{stdout}");
}

/// foo-2 needs util (RDEPEND, when `util_in_rdepend`) and, in PDEPEND,
/// `util[ssl(+)]` (util-1.5 has ssl off) and the missing `>=util-3`.
fn use_change_tree(root: &Path, util_in_rdepend: bool) {
    base(root);
    ebuild(root, "dev-libs/foo-1", &[("EAPI", "8")]);
    let rdepend = if util_in_rdepend { "dev-libs/util" } else { "" };
    ebuild(
        root,
        "dev-libs/foo-2",
        &[
            ("EAPI", "8"),
            ("RDEPEND", rdepend),
            ("PDEPEND", "dev-libs/util[ssl(+)] >=dev-libs/util-3"),
        ],
    );
    ebuild(root, "dev-libs/util-1.5", &[("EAPI", "6"), ("IUSE", "ssl")]);
    installed(root, "dev-libs/foo-1", &[("EAPI", "8"), ("COUNTER", "1")]);
    write(&root.join("var/lib/portage/world"), "dev-libs/foo\n");
}

#[test]
fn use_change_of_a_graph_package_stops_backtracking() {
    // RDEPEND adds util-1.5 to the graph; PDEPEND's `util[ssl(+)]` records
    // its ssl change before `>=util-3` fails. _have_autounmask_changes
    // (depgraph.py:11887-11904) counts the change because util-1.5 is in
    // `digraph.nodes`, so need_config_change ends _backtrack_depgraph.
    let dir = tempfile::tempdir().unwrap();
    use_change_tree(dir.path(), true);

    let args = ["-p", "--update", "--selective", "dev-libs/foo"];
    let session = Session::load(dir.path(), dir.path()).unwrap();
    assert!(
        session
            .resolve(&EmergeRequest::parse(args).unwrap())
            .error
            .is_some()
    );
    let (stdout, _) = streams(dir.path(), &args);
    assert_eq!(backtracks(&stdout), "0", "{stdout}");
}

#[test]
fn use_change_of_a_sibling_never_added_does_not_stop_backtracking() {
    // Without the RDEPEND, util-1.5 is only `_minimize_children`'s sibling
    // ahead of the missing atom, never added to the graph, so its change is
    // not counted: foo-2 is masked and the installed foo-1 is kept.
    let dir = tempfile::tempdir().unwrap();
    use_change_tree(dir.path(), false);

    let args = ["-p", "--update", "--selective", "dev-libs/foo"];
    let session = Session::load(dir.path(), dir.path()).unwrap();
    assert!(
        session
            .resolve(&EmergeRequest::parse(args).unwrap())
            .error
            .is_none()
    );
    let (stdout, _) = streams(dir.path(), &args);
    assert_eq!(backtracks(&stdout), "1", "{stdout}");
}

#[test]
fn a_missing_dependency_masks_the_parent_not_the_any_of_choice() {
    // baz-1.5's `=dev-libs/nc-2` is missing: _feedback_missing_dep masks
    // baz-1.5 (backtracking.py), and the rerun's dep_zapdeps takes
    // `dev-libs/baz` again, now baz-1, not the || ( ) alternative util.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/foo-1",
        &[
            ("EAPI", "8"),
            ("RDEPEND", "|| ( dev-libs/baz dev-libs/util )"),
        ],
    );
    ebuild(
        dir.path(),
        "dev-libs/baz-1.5",
        &[("EAPI", "8"), ("RDEPEND", "=dev-libs/nc-2")],
    );
    ebuild(dir.path(), "dev-libs/baz-1", &[("EAPI", "8")]);
    ebuild(dir.path(), "dev-libs/util-1", &[("EAPI", "8")]);

    let (stdout, _) = streams(dir.path(), &["-p", "dev-libs/foo"]);
    assert_eq!(backtracks(&stdout), "1", "{stdout}");
    assert!(stdout.contains("dev-libs/baz-1 "), "{stdout}");
    assert!(!stdout.contains("dev-libs/util"), "{stdout}");
}

#[test]
fn a_missing_dependency_mask_that_undoes_a_slot_conflict_mask_is_dropped() {
    // The first run's slot conflict on sys-apps/util gives a node masking
    // util-1 (ebuild and installed) for libpng-3's atoms. Its rerun fails on
    // libpng-3's `<sys-apps/util-3`; masking libpng-3 there would leave
    // util-1's slot-conflict entry with every conflict parent masked, so
    // Backtracker._check_runtime_pkg_mask (backtracking.py) drops that node
    // and the other conflict node (masking util-3) runs. It fails too, and
    // get_best_run's root run is shown: no libpng-2 fallback.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "media-libs/libpng-2",
        &[
            ("EAPI", "7"),
            ("IUSE", "ssl"),
            ("DEPEND", "!>=sys-apps/util-1[X(+)]"),
        ],
    );
    ebuild(
        dir.path(),
        "media-libs/libpng-3",
        &[
            ("EAPI", "7"),
            (
                "BDEPEND",
                ">=sys-apps/util-3 || ( <sys-apps/util-3 <sys-apps/util-1 )",
            ),
            ("RDEPEND", ">=sys-apps/util-2:*[doc(+)]"),
        ],
    );
    ebuild(dir.path(), "sys-apps/util-1", &[("EAPI", "8")]);
    ebuild(dir.path(), "sys-apps/util-3", &[("EAPI", "8")]);
    installed(
        dir.path(),
        "media-libs/libpng-2",
        &[
            ("EAPI", "7"),
            ("IUSE", "ssl"),
            ("USE", ""),
            ("DEPEND", "!>=sys-apps/util-1[X(+)]"),
            ("COUNTER", "2"),
        ],
    );
    installed(
        dir.path(),
        "sys-apps/util-1",
        &[("EAPI", "8"), ("COUNTER", "1")],
    );

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let request = EmergeRequest::parse(["--oneshot", "media-libs/libpng"]).unwrap();
    let (outcome, _) = session.resolve_with_mergelist_state(&request);
    assert!(outcome.error.is_some());
    assert_eq!(
        outcome.mergelist,
        vec![
            "sys-apps/util-3".to_string(),
            "media-libs/libpng-3".to_string()
        ]
    );
}

#[test]
fn runtime_masked_installed_packages_keep_their_blockers() {
    // Backtracking masks the installed bar-1 and then the installed glib-3
    // (_feedback_missing_dep). runtime_pkg_mask only skips them in package
    // selection (depgraph.py:7910-7912): they stay in the FakeVartree, so
    // _validate_blockers still reads glib-3's `!!media-libs/bar` (Package
    // ._runtime_keys) and the third run fails on it as an unsolvable blocker;
    // get_best_run then shows the root run.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "media-libs/bar-1",
        &[
            ("BDEPEND", "sys-apps/qux"),
            (
                "DEPEND",
                "media-libs/zlib || ( media-libs/ncurses <media-libs/ncurses-3:= ) qt? ( =media-libs/zlib-1.5:0= )",
            ),
            ("EAPI", "6"),
            ("IUSE", "gtk qt"),
            ("RDEPEND", ">=sys-apps/baz-1.5"),
            ("SLOT", "1/1"),
        ],
    );
    ebuild(
        dir.path(),
        "media-libs/bar-3",
        &[("EAPI", "8"), ("IUSE", "+test -ipv6")],
    );
    ebuild(
        dir.path(),
        "media-libs/glib-2-r1",
        &[("EAPI", "7"), ("IUSE", "-qt"), ("SLOT", "1")],
    );
    ebuild(
        dir.path(),
        "media-libs/glib-3",
        &[
            ("EAPI", "7"),
            ("IUSE", "+X"),
            ("KEYWORDS", "~amd64"),
            (
                "RDEPEND",
                "!!media-libs/bar <media-libs/bar-1 || ( >=sys-apps/qux-3:* <media-libs/zlib-2 )",
            ),
        ],
    );
    ebuild(
        dir.path(),
        "media-libs/ncurses-1.5",
        &[
            ("EAPI", "7"),
            (
                "RDEPEND",
                "|| ( media-libs/glib:0= media-libs/bar:0=[test] ) sys-apps/qux !!media-libs/zlib",
            ),
        ],
    );
    ebuild(
        dir.path(),
        "media-libs/ncurses-3",
        &[
            ("EAPI", "6"),
            ("PDEPEND", "media-libs/bar:0[-X]"),
            ("RDEPEND", "<media-libs/glib-1.5"),
        ],
    );
    ebuild(
        dir.path(),
        "media-libs/zlib-2-r1",
        &[("EAPI", "8"), ("SLOT", "1/2")],
    );
    ebuild(
        dir.path(),
        "sys-apps/baz-2",
        &[
            ("BDEPEND", "media-libs/bar"),
            ("EAPI", "8"),
            ("IUSE", "+qt"),
            ("KEYWORDS", "~amd64"),
            ("PDEPEND", "media-libs/ncurses:2"),
            ("SLOT", "0/2"),
        ],
    );
    ebuild(
        dir.path(),
        "sys-apps/qux-1",
        &[("EAPI", "8"), ("IUSE", "+doc -test"), ("SLOT", "1")],
    );
    ebuild(
        dir.path(),
        "sys-apps/qux-1.5",
        &[
            ("EAPI", "7"),
            ("PDEPEND", "|| ( media-libs/glib >=media-libs/zlib-1.5 )"),
            ("RDEPEND", "media-libs/bar"),
            ("SLOT", "0"),
        ],
    );
    ebuild(
        dir.path(),
        "sys-apps/qux-2",
        &[("EAPI", "7"), ("KEYWORDS", "~amd64"), ("SLOT", "0")],
    );
    installed(
        dir.path(),
        "media-libs/bar-1",
        &[
            ("COUNTER", "1"),
            (
                "DEPEND",
                "media-libs/zlib || ( media-libs/ncurses <media-libs/ncurses-3:= ) qt? ( =media-libs/zlib-1.5:0= )",
            ),
            ("EAPI", "6"),
            ("IUSE", "gtk qt"),
            ("RDEPEND", ">=sys-apps/baz-1.5"),
            ("SLOT", "1/1"),
        ],
    );
    installed(
        dir.path(),
        "media-libs/glib-2-r1",
        &[
            ("COUNTER", "3"),
            ("EAPI", "7"),
            ("IUSE", "-qt"),
            ("SLOT", "1"),
            ("USE", ""),
        ],
    );
    installed(
        dir.path(),
        "media-libs/glib-3",
        &[
            ("COUNTER", "2"),
            ("EAPI", "7"),
            ("IUSE", "+X"),
            (
                "RDEPEND",
                "!!media-libs/bar <media-libs/bar-1 || ( >=sys-apps/qux-3:* <media-libs/zlib-2 )",
            ),
        ],
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/bar\nmedia-libs/glib\n",
    );
    write(
        &dir.path().join("etc/portage/package.mask"),
        ">=sys-apps/qux-2\n",
    );
    write(
        &dir.path().join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    let session = Session::load(dir.path(), dir.path()).unwrap();
    let request =
        EmergeRequest::parse(["--deep", "--autounmask-keep-masks=y", "sys-apps/qux"]).unwrap();
    let (outcome, _) = session.resolve_with_mergelist_state(&request);
    assert!(outcome.error.is_some());
}
