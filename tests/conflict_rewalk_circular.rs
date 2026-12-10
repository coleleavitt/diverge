//! A slot conflict's re-walk of the kept packages' `|| ( )` groups, and the
//! cycle `_serialize_tasks` then finds next to the conflict.
//!
//! Portage `_emerge/depgraph.py`: `_resolve_conflicts` turns on complete
//! mode for a slot conflict when backtracking is allowed (:9473-9485), so
//! `_complete_graph` switches `_select_atoms` to `_select_atoms_from_graph`
//! (:8704-8705). `_solve_non_slot_operator_slot_conflicts` then walks the
//! kept packages' dependencies again (:2082-2100), and dep_zapdeps
//! (`portage/dep/dep_check.py`) chooses over the graph trees, where the
//! package tracker stands in for the vardb: a choice the graph satisfies is
//! never a circular_atom (:673-689), and a lower version of a slot holding
//! two packages is a conflict_downgrade (:480-490). `altlist()` serializes
//! after the conflicts (:9352-9361): a cycle through a node the run's
//! circular_dependency already holds is an unsolved_cycle, which sets
//! `_skip_restart` (:10293-10324), so the run fails without backtracking on
//! the conflict and has no merge list.
//!
//! The tree is upstream's `test_circular_choices_rust.py` (bug 756961);
//! checked against emerge with the theseus harness (`local_check`).

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

const RUST_147_BDEPEND: &str = "|| ( =dev-lang/rust-1.46* =dev-lang/rust-bin-1.46* =dev-lang/rust-1.47* =dev-lang/rust-bin-1.47* )";
const RUST_146_BDEPEND: &str = "|| ( =dev-lang/rust-1.45* =dev-lang/rust-bin-1.45* =dev-lang/rust-1.46* =dev-lang/rust-bin-1.46* )";

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn base(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\n",
    );
    write(
        &root.join("var/db/repos/test_repo/profiles/repo_name"),
        "test_repo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[test_repo]\nlocation = {}\n",
            root.join("var/db/repos/test_repo").display()
        ),
    );
    write(&root.join("var/lib/portage/world"), "dev-lang/rust\n");
}

fn add_ebuild(root: &Path, cpv: &str, slot: &str, bdepend: &str) {
    let (cp, version) = cpv.rsplit_once('-').unwrap();
    let (cp, version) = if version.starts_with('r') {
        let (cp, ver) = cp.rsplit_once('-').unwrap();
        (cp, format!("{ver}-{version}"))
    } else {
        (cp, version.to_string())
    };
    let package = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/test_repo")
            .join(cp)
            .join(format!("{package}-{version}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"{slot}\"\nKEYWORDS=\"x86\"\nBDEPEND=\"{bdepend}\"\n"),
    );
}

fn add_installed(root: &Path, cpv: &str, slot: &str, bdepend: &str) {
    let dir = root.join("var/db/pkg").join(cpv);
    write(&dir.join("SLOT"), &format!("{slot}\n"));
    write(&dir.join("EAPI"), "7\n");
    write(&dir.join("KEYWORDS"), "~x86\n");
    write(&dir.join("repository"), "test_repo\n");
    if !bdepend.is_empty() {
        write(&dir.join("BDEPEND"), &format!("{bdepend}\n"));
    }
}

/// The upstream tree, with `rust_147_bdepend` as rust-1.47's BDEPEND.
fn rust_tree(root: &Path, rust_147_bdepend: &str) {
    base(root);
    add_ebuild(
        root,
        "dev-lang/rust-1.47.0-r2",
        "stable/1.47",
        rust_147_bdepend,
    );
    add_ebuild(
        root,
        "dev-lang/rust-1.46.0",
        "stable/1.46",
        RUST_146_BDEPEND,
    );
    add_ebuild(root, "dev-lang/rust-bin-1.47.0", "0", "");
    add_ebuild(root, "dev-lang/rust-bin-1.46.0", "0", "");
    add_installed(
        root,
        "dev-lang/rust-1.46.0",
        "stable/1.46",
        RUST_146_BDEPEND,
    );
}

fn resolve(root: &Path, args: &[&str]) -> (bool, Option<Vec<String>>) {
    let session = Session::load(root, root).unwrap();
    let request = EmergeRequest::parse(args.iter().copied()).unwrap();
    let (outcome, has_mergelist) = session.resolve_with_mergelist_state(&request);
    let success = outcome.error.is_none();
    let mergelist =
        (success || !outcome.mergelist.is_empty() || has_mergelist).then_some(outcome.mergelist);
    (success, mergelist)
}

/// Run 0 takes `=dev-lang/rust-1.47*` (in the graph) and records rust-1.47's
/// self-cycle. Run 1 bins that choice in `other` (circular_atom) and takes
/// `=dev-lang/rust-1.46*`, a slot conflict with rust-1.47 (both are SLOT
/// "stable"). The solver keeps both, and its re-walk over the graph trees
/// takes `=dev-lang/rust-1.47*` again: `=dev-lang/rust-1.46*` is a
/// conflict_downgrade, and rust-bin-1.47 is not in the graph. The cycle is
/// unsolved, so emerge stops at backtrack 1/20 with no merge list instead of
/// backtracking on the conflict to rust-bin-1.47.
#[test]
fn an_unsolved_cycle_from_the_conflict_rewalk_ends_the_run() {
    let dir = tempfile::tempdir().unwrap();
    rust_tree(dir.path(), RUST_147_BDEPEND);
    assert_eq!(
        resolve(dir.path(), &["--pretend", "--emptytree", "dev-lang/rust"]),
        (false, None)
    );
}

/// Without `=dev-lang/rust-1.46*` run 1 takes rust-bin-1.47 (the
/// circular_atom choice is in `other`): no slot conflict, no re-walk.
#[test]
fn without_the_conflicting_choice_the_rerun_takes_the_binary_compiler() {
    let dir = tempfile::tempdir().unwrap();
    rust_tree(
        dir.path(),
        "|| ( =dev-lang/rust-1.47* =dev-lang/rust-bin-1.47* )",
    );
    assert_eq!(
        resolve(dir.path(), &["--pretend", "--emptytree", "dev-lang/rust"]),
        (
            true,
            Some(vec![
                "dev-lang/rust-bin-1.47.0".to_string(),
                "dev-lang/rust-1.47.0-r2".to_string(),
            ])
        )
    );
}

/// A tree of two slot conflicts, dev-libs/lib (lib-1, lib-2) and dev-libs/M
/// (M-1, M-2). A's `|| ( )` group is popped first and takes lib-1, whose
/// own group then takes `=dev-libs/M-1` (nothing of M is in the graph yet);
/// C's groups then take lib-2 and M-2. The solver forces all four
/// (`_solve_non_slot_operator_slot_conflicts` re-walks the forced packages,
/// depgraph.py:2073-2100), and over the graph trees lib-1's `=dev-libs/M-1`
/// is a conflict_downgrade (M:0 holds M-1 and M-2, dep_check.py:480-490):
/// it is binned in `other`, so the re-walk takes `dev-libs/other` instead.
/// C's `dev-libs/U[foo]` records an autounmask USE change, so
/// need_config_change stops backtracking and the conflict run's merge list
/// is shown (`_resolve` serializes before returning on the conflict).
fn two_conflicts_tree(root: &Path, c_extra_dependency: &str) {
    base(root);
    add_slot0_ebuild(
        root,
        "dev-libs/A-1",
        "RDEPEND=\"|| ( =dev-libs/lib-1 dev-libs/nothing1 )\"\n",
    );
    add_slot0_ebuild(
        root,
        "dev-libs/C-1",
        &format!(
            "RDEPEND=\"|| ( =dev-libs/lib-2 dev-libs/nothing2 ) dev-libs/U[foo] {c_extra_dependency}\"\n"
        ),
    );
    add_slot0_ebuild(
        root,
        "dev-libs/lib-1",
        "RDEPEND=\"|| ( =dev-libs/M-1 dev-libs/other )\"\n",
    );
    add_slot0_ebuild(
        root,
        "dev-libs/lib-2",
        "RDEPEND=\"|| ( =dev-libs/M-2 dev-libs/nothing3 )\"\n",
    );
    add_slot0_ebuild(root, "dev-libs/M-1", "");
    add_slot0_ebuild(root, "dev-libs/U-1", "IUSE=\"foo\"\n");
}

/// An EAPI 7, SLOT 0 ebuild of `cpv` (no revision) with `body`'s variables.
fn add_slot0_ebuild(root: &Path, cpv: &str, body: &str) {
    let (cp, version) = cpv.rsplit_once('-').unwrap();
    let package = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/test_repo")
            .join(cp)
            .join(format!("{package}-{version}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"x86\"\n{body}"),
    );
}

fn cpvs(list: &[&str]) -> Option<Vec<String>> {
    Some(list.iter().map(|cpv| format!("dev-libs/{cpv}")).collect())
}

/// `dev-libs/other` is a merge M-2 pulls in, so it is in the graph when the
/// re-walk chooses: lib-1 now depends on it and merges after it (emerge's
/// order, checked with `local_check`). The first walk had taken
/// `=dev-libs/M-1`.
#[test]
fn the_conflict_rewalk_skips_a_conflict_downgrade_choice() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    two_conflicts_tree(root, "");
    add_slot0_ebuild(root, "dev-libs/M-2", "RDEPEND=\"dev-libs/other\"\n");
    add_slot0_ebuild(root, "dev-libs/other-1", "DEPEND=\"dev-libs/Z\"\n");
    add_slot0_ebuild(root, "dev-libs/Z-1", "DEPEND=\"dev-libs/Y\"\n");
    add_slot0_ebuild(root, "dev-libs/Y-1", "");
    assert_eq!(
        resolve(root, &["--pretend", "dev-libs/A", "dev-libs/C"]),
        (
            false,
            cpvs(&[
                "U-1", "M-1", "Y-1", "Z-1", "other-1", "lib-1", "M-2", "lib-2", "A-1", "C-1",
            ])
        )
    );
}

/// `dev-libs/other` is only installed (no ebuild; under --update its ~x86
/// KEYWORDS make it unavailable to the first walk's composite db,
/// depgraph.py:12054-12072). Over the graph trees the vardb is the package
/// tracker's wrapper, which returns installed packages, so the re-walk takes
/// it, and `_select_pkg_from_graph` returns the installed package
/// (`_select_pkg_from_installed`, :8557), which is not in the graph yet:
/// `_add_pkg` adds it and `_create_graph` walks its RDEPEND on Y
/// (:3750-3751, 3841-3842). lib-1 then waits for that nomerge node, which
/// waits for Y, so emerge lists lib-2 and C-1 before lib-1.
#[test]
fn the_conflict_rewalk_adds_an_installed_choice_outside_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    two_conflicts_tree(root, "dev-libs/Y");
    add_slot0_ebuild(root, "dev-libs/M-2", "");
    add_slot0_ebuild(root, "dev-libs/Y-1", "DEPEND=\"dev-libs/Z\"\n");
    add_slot0_ebuild(root, "dev-libs/Z-1", "");
    let vdb = root.join("var/db/pkg/dev-libs/other-1");
    write(&vdb.join("SLOT"), "0\n");
    write(&vdb.join("EAPI"), "7\n");
    write(&vdb.join("KEYWORDS"), "~x86\n");
    write(&vdb.join("repository"), "test_repo\n");
    write(&vdb.join("RDEPEND"), "dev-libs/Y\n");
    assert_eq!(
        resolve(root, &["--pretend", "--update", "dev-libs/A", "dev-libs/C"]),
        (
            false,
            cpvs(&[
                "U-1", "Z-1", "M-1", "M-2", "Y-1", "lib-2", "C-1", "lib-1", "A-1",
            ])
        )
    );
    // Without the installed package the re-walk keeps `=dev-libs/M-1` (the
    // other choice is not available at all), so lib-1 merges right after
    // Y-1, before lib-2, as emerge does for that tree.
    fs::remove_dir_all(&vdb).unwrap();
    assert_eq!(
        resolve(root, &["--pretend", "--update", "dev-libs/A", "dev-libs/C"]),
        (
            false,
            cpvs(&[
                "U-1", "Z-1", "M-1", "M-2", "Y-1", "lib-1", "lib-2", "A-1", "C-1",
            ])
        )
    );
}

/// Upstream's own cases (test_circular_choices_rust.py): the installed
/// rust-1.46 satisfies rust-1.47's build dependency, so there is no cycle
/// and no conflict.
#[test]
fn the_upstream_cases_still_resolve() {
    let dir = tempfile::tempdir().unwrap();
    rust_tree(dir.path(), RUST_147_BDEPEND);
    for args in [
        &["--pretend", "dev-lang/rust"][..],
        &["--pretend", "--update", "dev-lang/rust"][..],
        &["--pretend", "--deep", "--update", "@world"][..],
    ] {
        assert_eq!(
            resolve(dir.path(), args),
            (true, Some(vec!["dev-lang/rust-1.47.0-r2".to_string()])),
            "{args:?}"
        );
    }
}
