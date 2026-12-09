//! Merge-order and slot rules of Portage's depgraph that the port used to
//! miss: the digraph node an --onlydeps argument adds, the installed nodes
//! `_serialize_tasks` keeps for `_merge_order_bias`, complete mode decided
//! at run time, and --onlydeps nodes kept out of the package tracker.
//! Every merge list below is emerge's, checked with the theseus resolve
//! adapter.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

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

/// An ebuild `cpv` (no revision) with SLOT 0 unless `body` sets one.
fn ebuild(root: &Path, cpv: &str, body: &str) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    let slot = if body.contains("SLOT=") {
        ""
    } else {
        "SLOT=\"0\"\n"
    };
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"8\"\nKEYWORDS=\"amd64\"\n{slot}{body}"),
    );
}

/// An installed `cpv` with the given vdb `files` (SLOT 0 unless given).
fn installed(root: &Path, cpv: &str, files: &[(&str, &str)]) {
    let pkg = root.join("var/db/pkg").join(cpv);
    for (name, value) in [
        ("SLOT", "0"),
        ("EAPI", "8"),
        ("KEYWORDS", "amd64"),
        ("repository", "gentoo"),
    ] {
        write(&pkg.join(name), &format!("{value}\n"));
    }
    for (name, value) in files {
        write(&pkg.join(name), &format!("{value}\n"));
    }
}

fn resolve(root: &Path, args: &[&str]) -> diverge::depgraph::ResolveOutcome {
    let session = Session::load(root, root).unwrap();
    session.resolve(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

/// Under --onlydeps an argument's package is a nomerge node of its own
/// (`Dependency(..., onlydeps=onlydeps)`, depgraph.py:5505-5516; Package.py
/// :288-291). glib-1's merge node joins the digraph only when ncurses-2's
/// `|| ( )` group is popped, after foo-2 (PDEPEND, added at once), so
/// foo-2 is the first leaf, whichever order the arguments come in.
#[test]
fn an_onlydeps_argument_does_not_take_its_merge_nodes_place() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/ncurses-2",
        "PDEPEND=\"sys-apps/foo:=\"\nRDEPEND=\"|| ( sys-apps/glib =sys-apps/glib-3 )\"\n",
    );
    ebuild(dir.path(), "sys-apps/foo-2", "");
    ebuild(dir.path(), "sys-apps/glib-1", "");

    for args in [
        ["--onlydeps", "dev-libs/ncurses", "sys-apps/glib"],
        ["--onlydeps", "sys-apps/glib", "dev-libs/ncurses"],
    ] {
        let outcome = resolve(dir.path(), &args);
        assert_eq!(outcome.error, None);
        assert_eq!(outcome.mergelist, ["sys-apps/foo-2", "sys-apps/glib-1"]);
    }
    // Without --onlydeps the argument glib-1 is the merge node.
    let outcome = resolve(dir.path(), &["dev-libs/ncurses", "sys-apps/glib"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["sys-apps/glib-1", "sys-apps/foo-2", "dev-libs/ncurses-2"]
    );
}

/// `_serialize_tasks` prunes installed root nodes repeatedly
/// (depgraph.py:9535-9548); installed nodes in a cycle (qux-3's BDEPEND on
/// glib-1, glib-1's RDEPEND on qux) are never roots and stay, so glib-1
/// counts as foo-1's parent in `_merge_order_bias` (:9317-9350) and foo-1
/// merges before bar-3, although bar-3 joined the digraph first.
#[test]
fn installed_nodes_in_a_cycle_count_as_parents_for_merge_order() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "dev-libs/foo-1", "");
    ebuild(dir.path(), "sys-apps/bar-3", "");
    ebuild(
        dir.path(),
        "sys-apps/qux-3",
        "BDEPEND=\"=sys-apps/glib-1\"\n",
    );
    installed(dir.path(), "sys-apps/qux-3", &[]);
    installed(
        dir.path(),
        "sys-apps/glib-1",
        &[("RDEPEND", "sys-apps/qux dev-libs/foo")],
    );

    let outcome = resolve(
        dir.path(),
        &["--deep", "--selective", "sys-apps/qux", "sys-apps/bar"],
    );
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/foo-1", "sys-apps/bar-3"]);
}

/// zlib-3 in slot 0 next to the installed zlib-3 in slot 1 turns on
/// complete mode at run time (`_complete_graph`), which puts the @selected
/// foo-2 in the digraph with a parent. Its blocker on zlib-3 is then
/// unresolved without an uninstall task ("Make sure we don't unmerge any
/// package that have been pulled into the graph", depgraph.py:9259-9267),
/// so zlib-3 waits for nothing and merges in digraph order.
#[test]
fn runtime_complete_mode_leaves_no_uninstall_task_for_a_selected_package() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "dev-libs/bar-3", "");
    ebuild(
        dir.path(),
        "dev-libs/foo-2",
        "PDEPEND=\"ssl? ( dev-libs/qux ) !ssl? ( dev-libs/bar:* ) !dev-libs/zlib\"\n",
    );
    ebuild(dir.path(), "dev-libs/zlib-3", "");
    installed(dir.path(), "dev-libs/foo-2", &[]);
    installed(dir.path(), "dev-libs/zlib-3", &[("SLOT", "1")]);
    write(&dir.path().join("var/lib/portage/world"), "dev-libs/foo\n");

    let outcome = resolve(dir.path(), &["dev-libs/zlib", "dev-libs/bar"]);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/zlib-3", "dev-libs/bar-3", "!dev-libs/zlib"]
    );
}

/// An --onlydeps argument node never joins the package tracker
/// (`_add_pkg`: `if not pkg.onlydeps:`, depgraph.py:3675-3756): bar-3's
/// BDEPEND on `<app-misc/core-1.5` merges core-1 without a slot conflict
/// with the argument's core-1.5.
#[test]
fn an_onlydeps_argument_is_in_no_slot_conflict() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "app-misc/bar-3",
        "BDEPEND=\"<app-misc/core-1.5\"\n",
    );
    ebuild(dir.path(), "app-misc/core-1", "");
    ebuild(
        dir.path(),
        "app-misc/core-1.5",
        "RDEPEND=\"!!>=app-misc/util-3 app-misc/bar\"\n",
    );

    let outcome = resolve(dir.path(), &["--onlydeps", "app-misc/core"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/core-1", "app-misc/bar-3"]);
}

/// In complete mode (core-2-r1 replaces the installed core-1.5 at a new
/// version), `_complete_graph` walks the installed bar-2's dependencies:
/// `<sys-apps/core-2` matches nothing in the graph but the vardb's
/// core-1.5, so "An scheduled installation broke a deep dependency"
/// (depgraph.py:8803-8837) adds core-1.5 next to core-2-r1, a slot conflict
/// the backtracker solves by masking core-2-r1. Nothing is merged.
#[test]
fn complete_mode_adds_the_installed_package_a_merge_breaks() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "sys-apps/core-2", "");
    installed(dir.path(), "sys-apps/core-1.5", &[]);
    installed(
        dir.path(),
        "sys-apps/bar-2",
        &[("RDEPEND", "<sys-apps/core-2")],
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "sys-apps/bar\nsys-apps/core\n",
    );

    let outcome = resolve(dir.path(), &["@world"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
}

/// bar-2's dependency on `>=dev-libs/util-1` selects util-1.5 as a merge
/// node (`_select_package(..., onlydeps=dep.onlydeps)`, False for a
/// dependency, depgraph.py:3396-3398), although util-1.5 is also the
/// --onlydeps argument's node, so util-1.5 is merged.
#[test]
fn a_dependency_on_the_onlydeps_argument_merges_it() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/util-1.5",
        "RDEPEND=\"sys-apps/bar\"\n",
    );
    ebuild(
        dir.path(),
        "sys-apps/bar-2",
        "RDEPEND=\"sys-apps/baz >=dev-libs/util-1\"\n",
    );
    ebuild(dir.path(), "sys-apps/baz-3", "");

    let outcome = resolve(dir.path(), &["--onlydeps", "dev-libs/util"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["sys-apps/baz-3", "sys-apps/bar-2", "dev-libs/util-1.5"]
    );
}

/// dep_zapdeps' installed_downgrade (dep_check.py:531-541) compares the
/// choice's package with `mydbapi_match_pkgs(avail_slot)[-1]`, what
/// `_select_package` picks for the slot (depgraph.py:11964-11977). Under
/// --update the installed ncurses-3, whose ebuild is gone, fails
/// `_equiv_ebuild_visible` (:8059-8076), so ncurses-1 is that pick: no
/// downgrade, and the ncurses choice (installed cp, preferred_installed)
/// wins over foo.
#[test]
fn an_installed_package_without_an_ebuild_is_no_downgrade_bar_under_update() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "app-misc/core-3",
        "BDEPEND=\"|| ( dev-libs/foo <dev-libs/ncurses-3 )\"\n",
    );
    ebuild(dir.path(), "dev-libs/foo-1.5", "");
    ebuild(dir.path(), "dev-libs/ncurses-1", "");
    installed(dir.path(), "dev-libs/ncurses-3", &[]);

    let outcome = resolve(dir.path(), &["--update", "app-misc/core"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/ncurses-1", "app-misc/core-3"]);
}

/// A package a plain atom of a dependency string selects joins the digraph
/// when `_add_pkg_dep_string` adds the plain atoms, before the string's
/// queued `|| ( )` groups (`_queue_disjunctive_deps`), even when a group
/// selects it too: bar-1 joins before zlib-1.5, so the bar/zlib runtime
/// cycle is ordered bar first (depgraph.py:9990-10026, `cycle_digraph.order`).
#[test]
fn a_plain_atom_also_in_an_any_of_group_joins_the_digraph_first() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "media-libs/bar-1",
        "RDEPEND=\"media-libs/zlib\"\n",
    );
    ebuild(
        dir.path(),
        "media-libs/qux-2",
        "PDEPEND=\"media-libs/bar || ( media-libs/bar:* media-libs/zlib ) media-libs/zlib\"\n",
    );
    ebuild(
        dir.path(),
        "media-libs/zlib-1.5",
        "RDEPEND=\"media-libs/bar\"\n",
    );

    let outcome = resolve(dir.path(), &["media-libs/qux"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "media-libs/qux-2",
            "media-libs/bar-1",
            "media-libs/zlib-1.5"
        ]
    );
}

/// An --onlydeps argument's installed package is a nomerge node outside the
/// package tracker, but its dependencies are walked all the same
/// (`_add_pkg` queues them, depgraph.py:3841-3842): with --deep, bar-1's
/// missing `=app-misc/libpng-2` masks it, and the rerun takes bar-3, whose
/// dependencies are merged.
#[test]
fn an_onlydeps_argument_kept_installed_still_has_its_deps_walked() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "app-misc/bar-3",
        "RDEPEND=\"dev-libs/zlib dev-libs/foo:0=\"\n",
    );
    ebuild(dir.path(), "dev-libs/foo-2", "");
    ebuild(dir.path(), "dev-libs/zlib-3", "");
    installed(
        dir.path(),
        "app-misc/bar-1",
        &[("RDEPEND", "dev-libs/zlib =app-misc/libpng-2 dev-libs/foo")],
    );
    write(&dir.path().join("var/lib/portage/world"), "app-misc/bar\n");

    let outcome = resolve(
        dir.path(),
        &["--deep", "--onlydeps", "--changed-use", "@world"],
    );
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/zlib-3", "dev-libs/foo-2"]);
}
