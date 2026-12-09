//! USE changes at the unmasking autounmask levels.
//!
//! Portage `_emerge/depgraph.py` `_autounmask_levels` (:7503-7538) mutates
//! and re-yields one `_AutounmaskLevel`, so `allow_use_changes` stays on at
//! the unstable-keyword and package.mask levels, and
//! `_select_pkg_highest_available_imp` stops at the first level that selects
//! a package (:7558-7560). A USE-dep atom only a ~arch ebuild can satisfy is
//! selected with both the keyword and the USE change, and a level's
//! candidates never compete with those of a later level.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::{AutounmaskState, Session};

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn base(root: &Path, package_mask: &str) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    write(&root.join("etc/portage/package.mask"), package_mask);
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

fn add_ebuild(root: &Path, cat_pkg_ver: &str, keywords: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"{keywords}\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn resolve(root: &Path) -> AutounmaskState {
    let session = Session::load(root, root).unwrap();
    let request = EmergeRequest::parse(["--autounmask=y", "dev-libs/A"]).unwrap();
    session.resolve_with_autounmask_state(&request)
}

fn bar_on(cpv: &str) -> diverge::depgraph::UseChanges {
    BTreeMap::from([(cpv.to_string(), BTreeMap::from([("bar".to_string(), true)]))])
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

/// The || choice whose atom needs a USE change on a ~arch-only ebuild is
/// taken at the keyword level with both changes; the run is serialized.
#[test]
fn a_keyword_level_selection_carries_the_use_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "");
    add_ebuild(
        dir.path(),
        "dev-libs/A-1",
        "amd64",
        "",
        "|| ( dev-libs/B[bar] dev-libs/C )",
    );
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "bar", "");
    add_ebuild(dir.path(), "dev-libs/C-1", "~amd64", "", "");

    let state = resolve(dir.path());
    assert!(state.has_mergelist);
    assert_eq!(
        state.outcome.mergelist,
        strings(&["dev-libs/B-1", "dev-libs/A-1"])
    );
    assert_eq!(state.outcome.unstable_keywords, strings(&["dev-libs/B-1"]));
    assert_eq!(state.use_changes, bar_on("dev-libs/B-1"));
}

/// The keyword level comes before "USE + license + masks": a higher
/// package.mask'ed ebuild does not take the USE change.
#[test]
fn the_keyword_level_wins_over_a_higher_masked_ebuild() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "=dev-libs/B-2\n");
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "dev-libs/B[bar]");
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "bar", "");
    add_ebuild(dir.path(), "dev-libs/B-2", "amd64", "bar", "");

    let state = resolve(dir.path());
    assert!(state.has_mergelist);
    assert_eq!(
        state.outcome.mergelist,
        strings(&["dev-libs/B-1", "dev-libs/A-1"])
    );
    assert_eq!(state.outcome.unstable_keywords, strings(&["dev-libs/B-1"]));
    assert!(state.outcome.p_mask_changes.is_empty());
    assert_eq!(state.use_changes, bar_on("dev-libs/B-1"));
}

/// A ~arch ebuild that already satisfies the atom is the keyword level's
/// pick: no USE change, and a higher package.mask'ed ebuild that would need
/// one is not preferred.
#[test]
fn a_keyword_level_match_needs_no_use_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "=dev-libs/B-3\n");
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "dev-libs/B[bar]");
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "bar", "");
    add_ebuild(dir.path(), "dev-libs/B-2", "~amd64", "+bar", "");
    add_ebuild(dir.path(), "dev-libs/B-3", "amd64", "bar", "");

    let state = resolve(dir.path());
    assert!(state.has_mergelist);
    assert_eq!(
        state.outcome.mergelist,
        strings(&["dev-libs/B-2", "dev-libs/A-1"])
    );
    assert_eq!(state.outcome.unstable_keywords, strings(&["dev-libs/B-2"]));
    assert!(state.use_changes.is_empty());
}

/// The USE level comes first: a stable ebuild that takes the USE change
/// wins over a ~arch one that needs none.
#[test]
fn the_use_level_wins_over_a_keyword_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "");
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "dev-libs/B[bar]");
    add_ebuild(dir.path(), "dev-libs/B-1", "amd64", "bar", "");
    add_ebuild(dir.path(), "dev-libs/B-2", "~amd64", "+bar", "");

    let state = resolve(dir.path());
    assert!(state.has_mergelist);
    assert_eq!(
        state.outcome.mergelist,
        strings(&["dev-libs/B-1", "dev-libs/A-1"])
    );
    assert!(state.outcome.unstable_keywords.is_empty());
    assert_eq!(state.use_changes, bar_on("dev-libs/B-1"));
}
