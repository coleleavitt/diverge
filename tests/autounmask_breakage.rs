//! An autounmask USE change that a later dependency contradicts.
//!
//! `depgraph._pkg_use_enabled` never reverts a change it recorded
//! (`_emerge/depgraph.py:7734-7744` return `old_use`), so the later atom is
//! unsatisfied. backtrack_depgraph then calls `autounmask_breakage_detected`
//! (:12441, :11909-11917): `_show_unsatisfied_dep(check_autounmask_breakage=
//! True)` (:6623-6636, :6725-6729) finds a package that matches the atom with
//! its own USE but not with the changed USE, and the depgraph is rebuilt with
//! `myparams["autounmask"] = False` (:12449-12459): no USE change, the first
//! USE-dep failure of that run, no merge list.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::depgraph::ResolveFailure;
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

fn add_ebuild(root: &Path, cat_pkg_ver: &str, extra: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n{extra}RDEPEND=\"{rdepend}\"\n"),
    );
}

fn resolve(root: &Path, args: &[&str]) -> diverge::session::AutounmaskState {
    let session = Session::load(root, root).unwrap();
    session.resolve_with_autounmask_state(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

/// top RDEPEND `<top_deps>`, s1 RDEPEND `lib[-foo]`, s2 RDEPEND `lib[foo]`,
/// lib IUSE foo (off).
fn tree(root: &Path, top_deps: &str) {
    base(root);
    add_ebuild(root, "app-misc/top-1", "", top_deps);
    add_ebuild(root, "app-misc/s1-1", "", "dev-libs/lib[-foo]");
    add_ebuild(root, "app-misc/s2-1", "", "dev-libs/lib[foo]");
    add_ebuild(root, "dev-libs/lib-1", "IUSE=\"foo\"\n", "");
}

// legacy (local_check): s2 is popped first (_dep_stack LIFO) and records +foo
// on lib-1; s1's lib[-foo] cannot turn it back off, lib-1 matches lib[-foo]
// with its own USE, so the depgraph reruns without autounmask and fails on
// s2's lib[foo]: merge list None, no use_changes.
#[test]
fn a_contradicted_change_reruns_without_autounmask() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "app-misc/s1 app-misc/s2");
    let state = resolve(dir.path(), &["app-misc/top"]);
    assert_eq!(
        state.outcome.error,
        Some(ResolveFailure::Unsatisfied("dev-libs/lib[foo]".to_string()))
    );
    assert!(!state.has_mergelist, "{:?}", state.outcome.mergelist);
    assert!(state.use_changes.is_empty(), "{:?}", state.use_changes);
}

// Two arguments: `a` is the last argument, popped first, and records +foo;
// `c`'s lib[-foo] then breaks it the same way.
#[test]
fn a_contradicting_later_argument_reruns_without_autounmask() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "");
    add_ebuild(dir.path(), "app-misc/a-1", "", "dev-libs/lib[foo]");
    add_ebuild(dir.path(), "app-misc/c-1", "", "dev-libs/lib[-foo]");
    let state = resolve(dir.path(), &["app-misc/c", "app-misc/a"]);
    assert!(
        matches!(&state.outcome.error, Some(ResolveFailure::Unsatisfied(_))),
        "{:?}",
        state.outcome.error
    );
    assert!(!state.has_mergelist, "{:?}", state.outcome.mergelist);
    assert!(state.use_changes.is_empty(), "{:?}", state.use_changes);
}

// Counter-case: with no lib[-foo] in the graph nothing contradicts +foo, so
// there is no unsatisfied dep, no breakage, and the change is kept with the
// run's merge list (the lib[-foo]-first order is covered in
// autounmask_late_use_change.rs).
#[test]
fn an_uncontradicted_change_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "app-misc/s2");
    let state = resolve(dir.path(), &["app-misc/top"]);
    assert!(state.has_mergelist);
    assert_eq!(
        state
            .use_changes
            .get("dev-libs/lib-1")
            .map(|changes| changes.get("foo")),
        Some(Some(&true))
    );
}
