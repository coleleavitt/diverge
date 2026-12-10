//! A slot conflict formed by a package selected with an autounmask USE change.
//!
//! `_process_slot_conflicts` runs `_solve_non_slot_operator_slot_conflicts`
//! inside the run (`_emerge/depgraph.py:2123-2147`, 1789-2121), before
//! `_backtrack_depgraph` asks `need_config_change` (:12405-12413), so a
//! recorded autounmask change does not keep a conflict that one version
//! settles from being solved (backtrack: 0/20). The conflict packages are
//! matched with `pkg.with_use(self._pkg_use_enabled(pkg))` there (:1931), in
//! `_process_slot_conflict` (:2193) and in `_check_slot_conflict` (:3559-3561),
//! i.e. with the USE changes recorded for them.
//!
//! Every tree: a RDEPEND `lib[foo]`, lib-1 IUSE foo (off), lib-2 without foo
//! in IUSE (or with +foo), so only lib-1 with +foo satisfies `a`.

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

/// c RDEPEND `c_dep`, lib-2 IUSE `lib2_iuse`.
fn tree(root: &Path, c_dep: &str, lib2_iuse: &str) {
    base(root);
    add_ebuild(root, "dev-libs/a-1", "", "dev-libs/lib[foo]");
    add_ebuild(root, "dev-libs/c-1", "", c_dep);
    add_ebuild(root, "dev-libs/lib-1", "foo", "");
    add_ebuild(root, "dev-libs/lib-2", lib2_iuse, "");
}

fn resolve(root: &Path, args: &[&str]) -> diverge::session::AutounmaskState {
    let session = Session::load(root, root).unwrap();
    session.resolve_with_autounmask_state(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

fn assert_lib1_foo(state: &diverge::session::AutounmaskState) {
    assert_eq!(
        state
            .use_changes
            .get("dev-libs/lib-1")
            .map(|changes| changes.get("foo")),
        Some(Some(&true)),
        "{:?}",
        state.use_changes
    );
}

// legacy (local_check): `a` is popped first (_dep_stack LIFO) and selects
// lib-1 with +foo, `c`'s plain `lib` then the graph's lib-1. In the
// session's rerun with the change, `c` pulls lib-2 and `a` lib-1: the
// conflict has one version every parent atom matches, which the run solves
// although it recorded a USE change. Before, the port kept both.
#[test]
fn a_shared_version_conflict_is_solved_despite_a_use_change() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "dev-libs/lib", "bar");
    let state = resolve(dir.path(), &["dev-libs/c", "dev-libs/a"]);
    assert_eq!(
        state.outcome.mergelist,
        ["dev-libs/lib-1", "dev-libs/c-1", "dev-libs/a-1"]
    );
    assert_lib1_foo(&state);
}

// `c` is popped first and pulls lib-2, `a`'s lib[foo] then lib-1 with +foo:
// a real conflict. `a`'s atom matches lib-1 only with the recorded +foo
// (`_pkg_use_enabled`, :1931), so the solver keeps lib-1 alone; matching
// with lib-1's own USE (foo off) forced both and left the conflict.
#[test]
fn the_solver_matches_with_the_recorded_use_change() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "dev-libs/lib", "bar");
    let state = resolve(dir.path(), &["dev-libs/a", "dev-libs/c"]);
    assert_eq!(
        state.outcome.mergelist,
        ["dev-libs/lib-1", "dev-libs/a-1", "dev-libs/c-1"]
    );
    assert_lib1_foo(&state);
}

// `c`'s `<lib-2[foo]` records +foo on lib-1. `a`'s lib[foo] would select
// lib-2 (IUSE +foo), but lib-1, already in the slot, matches it with the
// recorded change (`_check_slot_conflict`, :3559-3561), so lib-1 is reused.
#[test]
fn an_existing_node_matches_with_the_recorded_use_change() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "<dev-libs/lib-2[foo]", "+foo");
    let state = resolve(dir.path(), &["dev-libs/a", "dev-libs/c"]);
    assert_eq!(
        state.outcome.mergelist,
        ["dev-libs/lib-1", "dev-libs/a-1", "dev-libs/c-1"]
    );
    assert_lib1_foo(&state);
}

// Counter-case: `c` needs >=lib-2, which lacks foo, so no version matches
// both parents; the conflict stays and legacy lists both versions.
#[test]
fn a_conflict_without_a_shared_version_stays() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), ">=dev-libs/lib-2", "bar");
    let state = resolve(dir.path(), &["dev-libs/c", "dev-libs/a"]);
    assert!(state.outcome.error.is_some());
    assert_eq!(
        state.outcome.mergelist,
        [
            "dev-libs/lib-1",
            "dev-libs/lib-2",
            "dev-libs/c-1",
            "dev-libs/a-1"
        ]
    );
}
