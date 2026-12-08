//! The package.mask levels of Portage's autounmask.
//!
//! `depgraph._autounmask_levels` yields, after the USE and license levels,
//! `allow_unstable_keywords` (unless --autounmask-keep-keywords), then
//! "4. USE + license + masks" (`allow_package_masks`, unless
//! --autounmask-keep-masks), then both together. `_pkg_visibility_check`
//! records a package it accepts only through package.mask being ignored in
//! `_needed_p_mask_changes` (ResolverPlayground's `needed_p_mask_changes`),
//! and the run keeps its merge list. Like the keyword levels, these levels
//! only exist under an explicit --autounmask=y or --autounmask-keep-masks=n
//! (create_depgraph_params).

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

fn base(root: &Path, package_mask: &str) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    // The user package.mask applies on top of a profile.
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

fn add_ebuild(root: &Path, cat_pkg_ver: &str, keywords: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"{keywords}\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

fn resolve(root: &Path, args: &[&str]) -> diverge::depgraph::ResolveOutcome {
    let session = Session::load(root, root).unwrap();
    session.resolve(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

/// A dependency only a package.mask'ed ebuild satisfies: the
/// `allow_package_masks` level selects it, records the change and the run
/// keeps its merge list; without that level it stays unsatisfied (None).
#[test]
fn a_masked_dependency_is_unmasked_only_when_the_mask_levels_exist() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "app-misc/lib\n");
    add_ebuild(dir.path(), "app-misc/top-1", "amd64", "app-misc/lib");
    add_ebuild(dir.path(), "app-misc/lib-1", "amd64", "");

    for args in [
        &["--autounmask=y"][..],
        &["--autounmask-keep-masks=n"][..],
        &["--autounmask=y", "--autounmask-keep-keywords=y"][..],
    ] {
        let mut args = args.to_vec();
        args.push("app-misc/top");
        let outcome = resolve(dir.path(), &args);
        assert!(outcome.error.is_some(), "{args:?}: {outcome:?}");
        assert_eq!(outcome.p_mask_changes, ["app-misc/lib-1"], "{args:?}");
        assert!(outcome.unstable_keywords.is_empty(), "{args:?}");
        assert_eq!(
            outcome.mergelist,
            ["app-misc/lib-1", "app-misc/top-1"],
            "{args:?}"
        );
    }
    for args in [
        &[][..],
        &["--autounmask-write=y", "--pretend"][..],
        &["--autounmask=y", "--autounmask-keep-masks=y"][..],
        &["--autounmask=n"][..],
    ] {
        let mut args = args.to_vec();
        args.push("app-misc/top");
        let outcome = resolve(dir.path(), &args);
        assert!(outcome.error.is_some(), "{args:?}: {outcome:?}");
        assert!(outcome.p_mask_changes.is_empty(), "{args:?}: {outcome:?}");
        assert!(outcome.mergelist.is_empty(), "{args:?}: {outcome:?}");
    }
}

/// _autounmask_levels tries ~arch (level 2) before package.mask (level 4):
/// a ~arch version wins over a higher-ranked stable but masked one, unless
/// --autounmask-keep-keywords leaves only the mask level.
#[test]
fn keyword_changes_come_before_package_mask_changes() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "=app-misc/lib-1\n");
    add_ebuild(dir.path(), "app-misc/top-1", "amd64", "app-misc/lib");
    add_ebuild(dir.path(), "app-misc/lib-1", "amd64", "");
    add_ebuild(dir.path(), "app-misc/lib-2", "~amd64", "");

    let outcome = resolve(dir.path(), &["--autounmask=y", "app-misc/top"]);
    assert_eq!(outcome.unstable_keywords, ["app-misc/lib-2"]);
    assert!(outcome.p_mask_changes.is_empty(), "{outcome:?}");
    assert_eq!(outcome.mergelist, ["app-misc/lib-2", "app-misc/top-1"]);

    let outcome = resolve(
        dir.path(),
        &[
            "--autounmask=y",
            "--autounmask-keep-keywords=y",
            "app-misc/top",
        ],
    );
    assert!(outcome.unstable_keywords.is_empty(), "{outcome:?}");
    assert_eq!(outcome.p_mask_changes, ["app-misc/lib-1"]);
    assert_eq!(outcome.mergelist, ["app-misc/lib-1", "app-misc/top-1"]);
}

/// A masked ~arch-only ebuild needs both changes (level 5): it is listed in
/// unstable_keywords and p_mask_changes.
#[test]
fn a_masked_testing_ebuild_needs_both_changes() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "app-misc/lib\n");
    add_ebuild(dir.path(), "app-misc/top-1", "amd64", "app-misc/lib");
    add_ebuild(dir.path(), "app-misc/lib-1", "~amd64", "");

    let outcome = resolve(dir.path(), &["--autounmask=y", "app-misc/top"]);
    assert_eq!(outcome.unstable_keywords, ["app-misc/lib-1"]);
    assert_eq!(outcome.p_mask_changes, ["app-misc/lib-1"]);
    assert_eq!(outcome.mergelist, ["app-misc/lib-1", "app-misc/top-1"]);
}
