//! An autounmask USE change recorded for a package already in the graph.
//!
//! `depgraph._pkg_use_enabled` (`_emerge/depgraph.py:7709-7825`) only stores
//! the change in `_needed_use_config_changes[pkg]` (:7816);
//! `want_restart_for_use_change` (:7747-7787) only sets `_need_restart`, and
//! need_config_change (`_have_autounmask_changes`, :11887-11904) ends
//! backtracking with that run's merge list. So:
//! - the (parent, atom) pairs in `_parent_atoms[pkg]` before the change are
//!   never matched again, while a pair added after it is matched with the
//!   changed USE (and `_pkg_use_enabled` refuses to flip the flag back,
//!   :7736-7737, :7742-7743);
//! - `_add_pkg_deps` reduces the dependency strings with the USE the package
//!   has when it is popped (:4179);
//! - `_add_pkg` checks REQUIRED_USE with `_pkg_use_enabled(pkg)` on every
//!   call (:3641-3673), so a later selection sees the change.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{LateUseChange, ResolveFailure, ResolveParams, Resolver, UseChanges};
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

fn resolve(root: &Path, args: &[&str]) -> diverge::depgraph::ResolveOutcome {
    let session = Session::load(root, root).unwrap();
    session.resolve(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

/// parent RDEPEND `<parent_deps>`, sibling RDEPEND `lib[foo]`, lib with the
/// `lib_metadata` lines (IUSE foo, off) and RDEPEND `foo? ( extra )`.
fn late_change_tree(root: &Path, parent_deps: &str, lib_metadata: &str) {
    base(root);
    add_ebuild(root, "app-misc/parent-1", "", parent_deps);
    add_ebuild(root, "app-misc/sibling-1", "", "dev-libs/lib[foo]");
    add_ebuild(
        root,
        "dev-libs/lib-1",
        lib_metadata,
        "foo? ( app-misc/extra )",
    );
    add_ebuild(root, "app-misc/extra-1", "", "");
}

// legacy (local_check, key 4d9aee921c): lib is still on _dep_stack when
// sibling's lib[foo] records +foo, so its dependencies see the change, and
// parent's lib[-foo] (matched before it) is not checked again.
#[test]
fn a_change_on_a_graph_package_keeps_the_earlier_parent_atom() {
    let dir = tempfile::tempdir().unwrap();
    late_change_tree(
        dir.path(),
        "dev-libs/lib[-foo] app-misc/sibling",
        "IUSE=\"foo\"\n",
    );
    let outcome = resolve(dir.path(), &["app-misc/parent"]);
    assert_eq!(
        outcome.mergelist,
        [
            "app-misc/extra-1",
            "dev-libs/lib-1",
            "app-misc/sibling-1",
            "app-misc/parent-1"
        ]
    );
}

// legacy (local_check, key 37ce757bef): lib is popped (_add_pkg_deps,
// depgraph.py:4179) before sibling records +foo, so its dependencies were
// reduced without foo and extra is never pulled in.
#[test]
fn dependencies_added_before_the_change_keep_the_old_use() {
    let dir = tempfile::tempdir().unwrap();
    late_change_tree(
        dir.path(),
        "app-misc/sibling dev-libs/lib[-foo]",
        "IUSE=\"foo\"\n",
    );
    let outcome = resolve(dir.path(), &["app-misc/parent"]);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/lib-1", "app-misc/sibling-1", "app-misc/parent-1"]
    );
}

// `_pkg_use_enabled` records a change that breaks REQUIRED_USE
// (required_use_satisfied=False, depgraph.py:7795-7815); sibling's own
// `_add_pkg` call then checks REQUIRED_USE with the changed USE
// (:3641-3673) and the run has no merge list. parent's earlier call passed
// with the USE lib had then.
#[test]
fn a_later_add_pkg_checks_required_use_with_the_change() {
    let dir = tempfile::tempdir().unwrap();
    late_change_tree(
        dir.path(),
        "dev-libs/lib[-foo] app-misc/sibling",
        "IUSE=\"foo bar\"\nREQUIRED_USE=\"foo? ( bar )\"\n",
    );
    let outcome = resolve(dir.path(), &["app-misc/parent"]);
    assert!(
        matches!(
            &outcome.error,
            Some(ResolveFailure::RequiredUseUnsatisfied { cpv, .. }) if cpv == "dev-libs/lib-1"
        ),
        "{:?}",
        outcome.error
    );
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
}

fn pkg(iuse: &[&str], rdepend: &str) -> PackageMetadata {
    let mut meta = PackageMetadata {
        slot: Some("0".to_string()),
        sub_slot: None,
        repo: Some("test_repo".to_string()),
        eapi: Some("7".to_string()),
        iuse: iuse.iter().map(|flag| (*flag).to_string()).collect(),
        use_enabled: Vec::new(),
        keywords: vec!["x86".to_string()],
        deps: Default::default(),
    };
    meta.deps.insert("RDEPEND".to_string(), rdepend.to_string());
    meta
}

/// Resolves `app-misc/parent` once, then reruns it with +foo on lib-1
/// recorded as a change of the first run's graph package (what the session
/// does), and returns the rerun's outcome.
fn rerun_with_late_change(available: &PackageDb) -> diverge::depgraph::ResolvePlanOutcome {
    let installed = PackageDb::new();
    let first = Resolver::new(available, &installed, ResolveParams::default())
        .resolve_plan(&["app-misc/parent"]);
    assert_eq!(
        first.error,
        Some(ResolveFailure::Unsatisfied("dev-libs/lib[foo]".to_string()))
    );
    let lib = first
        .graph_packages
        .iter()
        .find(|package| package.cpv == "dev-libs/lib-1")
        .expect("lib-1 is in the first run's graph");
    let overrides: UseChanges = BTreeMap::from([(
        "dev-libs/lib-1".to_string(),
        BTreeMap::from([("foo".to_string(), true)]),
    )]);
    let late = BTreeMap::from([(
        "dev-libs/lib-1".to_string(),
        LateUseChange {
            previous: BTreeMap::new(),
            parent_atoms: lib.parent_atoms.clone(),
            deps_added: lib.deps_added,
            restart_at: None,
        },
    )]);
    let params = ResolveParams::default()
        .with_use_overrides(&overrides)
        .with_late_use_changes(&late);
    Resolver::new(available, &installed, params).resolve_plan(&["app-misc/parent"])
}

// The grandfathered pairs are (parent, atom) pairs, not atoms: a third
// package's `lib[-foo]` added after the change goes through
// `_pkg_use_enabled` with the changed USE, which refuses to turn foo back off
// (depgraph.py:7742-7743), so it is unsatisfied.
#[test]
fn a_pair_added_after_the_change_sees_the_changed_use() {
    let available = {
        let mut db = PackageDb::new();
        db.insert(
            "app-misc/parent-1",
            pkg(&[], "dev-libs/lib[-foo] app-misc/sibling"),
        );
        db.insert(
            "app-misc/sibling-1",
            pkg(&[], "dev-libs/lib[foo] app-misc/third"),
        );
        db.insert("app-misc/third-1", pkg(&[], "dev-libs/lib[-foo]"));
        db.insert("dev-libs/lib-1", pkg(&["foo"], "foo? ( app-misc/extra )"));
        db.insert("app-misc/extra-1", pkg(&[], ""));
        db
    };
    let rerun = rerun_with_late_change(&available);
    assert_eq!(
        rerun.error,
        Some(ResolveFailure::Unsatisfied(
            "dev-libs/lib[-foo]".to_string()
        ))
    );
}

// Without the third package the same rerun keeps parent's lib[-foo] and
// succeeds, lib's dependencies reduced with the change.
#[test]
fn the_grandfathered_pair_selects_the_package_it_matched() {
    let available = {
        let mut db = PackageDb::new();
        db.insert(
            "app-misc/parent-1",
            pkg(&[], "dev-libs/lib[-foo] app-misc/sibling"),
        );
        db.insert("app-misc/sibling-1", pkg(&[], "dev-libs/lib[foo]"));
        db.insert("dev-libs/lib-1", pkg(&["foo"], "foo? ( app-misc/extra )"));
        db.insert("app-misc/extra-1", pkg(&[], ""));
        db
    };
    let rerun = rerun_with_late_change(&available);
    assert_eq!(rerun.error, None);
    assert_eq!(
        rerun.mergelist,
        [
            "app-misc/extra-1",
            "dev-libs/lib-1",
            "app-misc/sibling-1",
            "app-misc/parent-1"
        ]
    );
}
