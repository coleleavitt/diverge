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

fn add_slotted_ebuild(root: &Path, cat_pkg_ver: &str, slot: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"{slot}\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

fn add_installed(root: &Path, cat_pkg_ver: &str) {
    add_installed_in_slot(root, cat_pkg_ver, "0");
}

fn add_installed_in_slot(root: &Path, cat_pkg_ver: &str, slot: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), &format!("{slot}\n"));
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("repository"), "gentoo\n");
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

/// A `@world` member is an argument too: `depgraph._iter_atoms_for_pkg`
/// yields its SetArg, so outside selective mode `_want_installed_pkg`
/// refuses the installed package and an autounmask level selects the
/// masked ebuild (recording the change). Without the mask levels the atom
/// goes to `_missing_args` and the run succeeds with nothing to merge;
/// under --update ("selective") the installed package is kept.
#[test]
fn a_world_member_reinstalls_its_masked_ebuild_through_autounmask() {
    for (package_mask, keywords, unstable) in
        [("app-misc/lib\n", "amd64", false), ("", "~amd64", true)]
    {
        let dir = tempfile::tempdir().unwrap();
        base(dir.path(), package_mask);
        add_ebuild(dir.path(), "app-misc/lib-1", keywords, "");
        add_installed(dir.path(), "app-misc/lib-1");
        write(&dir.path().join("var/lib/portage/world"), "app-misc/lib\n");

        let outcome = resolve(dir.path(), &["--autounmask=y", "@world"]);
        assert!(outcome.error.is_some(), "{outcome:?}");
        assert_eq!(outcome.mergelist, ["app-misc/lib-1"]);
        if unstable {
            assert_eq!(outcome.unstable_keywords, ["app-misc/lib-1"]);
            assert!(outcome.p_mask_changes.is_empty(), "{outcome:?}");
        } else {
            assert_eq!(outcome.p_mask_changes, ["app-misc/lib-1"]);
            assert!(outcome.unstable_keywords.is_empty(), "{outcome:?}");
        }

        for args in [
            &["@world"][..],
            &["--autounmask=y", "--update", "@world"][..],
        ] {
            let outcome = resolve(dir.path(), args);
            assert!(outcome.error.is_none(), "{args:?}: {outcome:?}");
            assert!(outcome.mergelist.is_empty(), "{args:?}: {outcome:?}");
            assert!(outcome.p_mask_changes.is_empty(), "{args:?}");
            assert!(outcome.unstable_keywords.is_empty(), "{args:?}");
        }
    }
}

/// `_want_installed_pkg` asks whether the installed *package* matches an
/// argument atom (`_iter_atoms_for_pkg`: `iterAtomsForPackage(pkg)`), not
/// whether a world atom shares its cp. A world atom for another slot
/// (`app-misc/lib:1`) or a version range that excludes the installed
/// package (`<app-misc/lib-2`) yields nothing for the installed lib-2, so it
/// is kept for app-misc/top's `app-misc/lib:2` and its package.mask'ed
/// ebuild is not unmasked.
#[test]
fn a_world_atom_that_does_not_match_the_installed_package_keeps_it() {
    for world_lib in ["app-misc/lib:1", "<app-misc/lib-2"] {
        let dir = tempfile::tempdir().unwrap();
        base(dir.path(), "=app-misc/lib-2\n");
        add_slotted_ebuild(dir.path(), "app-misc/lib-1", "1", "");
        add_slotted_ebuild(dir.path(), "app-misc/lib-2", "2", "");
        add_slotted_ebuild(dir.path(), "app-misc/top-1", "0", "app-misc/lib:2");
        add_installed_in_slot(dir.path(), "app-misc/lib-2", "2");
        write(
            &dir.path().join("var/lib/portage/world"),
            &format!("{world_lib}\napp-misc/top\n"),
        );

        let outcome = resolve(dir.path(), &["--autounmask=y", "@world"]);
        assert!(outcome.error.is_none(), "{world_lib}: {outcome:?}");
        assert!(
            outcome.p_mask_changes.is_empty(),
            "{world_lib}: {outcome:?}"
        );
        assert!(
            !outcome.mergelist.iter().any(|cpv| cpv == "app-misc/lib-2"),
            "{world_lib}: {outcome:?}"
        );
        assert!(
            outcome.mergelist.iter().any(|cpv| cpv == "app-misc/lib-1"),
            "{world_lib}: {outcome:?}"
        );
    }
}

/// The `allow_missing_keywords` levels (depgraph._autounmask_levels
/// :7517-7520 and :7531-7538) exist only when neither
/// --autounmask-keep-keywords nor --autounmask-keep-masks is set. An ebuild
/// keyworded for no form of the arch gets the `**` unmask hint
/// (getmaskingstatus.py:143-144); `_pkg_visibility_check` records it in
/// `_needed_unstable_keywords` (:7622-7625, :7670-7671). A `~arch` version
/// wins at the earlier level (:7513-7515); a `-arch` keyword has no hint and
/// is never unmasked.
#[test]
fn a_missing_keyword_is_unmasked_only_at_the_missing_keywords_levels() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "");
    add_ebuild(dir.path(), "app-misc/top-1", "amd64", "app-misc/lib");
    add_ebuild(dir.path(), "app-misc/lib-1", "~x86", "");

    for args in [
        &["--autounmask=y"][..],
        &["--autounmask-keep-masks=n", "--autounmask-keep-keywords=n"][..],
    ] {
        let mut args = args.to_vec();
        args.push("app-misc/top");
        let outcome = resolve(dir.path(), &args);
        assert!(outcome.error.is_some(), "{args:?}: {outcome:?}");
        assert_eq!(outcome.unstable_keywords, ["app-misc/lib-1"], "{args:?}");
        assert!(outcome.p_mask_changes.is_empty(), "{args:?}");
        assert_eq!(
            outcome.mergelist,
            ["app-misc/lib-1", "app-misc/top-1"],
            "{args:?}"
        );
    }
    // create_depgraph_params.py:77-83: without --autounmask=y an unset
    // keep-keywords (or keep-masks) option defaults to y.
    for args in [
        &[][..],
        &["--autounmask-keep-masks=n"][..],
        &["--autounmask=y", "--autounmask-keep-masks=y"][..],
        &["--autounmask=y", "--autounmask-keep-keywords=y"][..],
    ] {
        let mut args = args.to_vec();
        args.push("app-misc/top");
        let outcome = resolve(dir.path(), &args);
        assert!(outcome.error.is_some(), "{args:?}: {outcome:?}");
        assert!(
            outcome.unstable_keywords.is_empty(),
            "{args:?}: {outcome:?}"
        );
        assert!(outcome.mergelist.is_empty(), "{args:?}: {outcome:?}");
    }

    // ~arch (level 2) before missing keywords (level 3).
    add_ebuild(dir.path(), "app-misc/lib-0", "~amd64", "");
    let outcome = resolve(dir.path(), &["--autounmask=y", "app-misc/top"]);
    assert_eq!(outcome.unstable_keywords, ["app-misc/lib-0"]);
    assert_eq!(outcome.mergelist, ["app-misc/lib-0", "app-misc/top-1"]);

    // `-arch` has no unmask hint.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "");
    add_ebuild(dir.path(), "app-misc/top-1", "amd64", "app-misc/lib");
    add_ebuild(dir.path(), "app-misc/lib-1", "-amd64", "");
    let outcome = resolve(dir.path(), &["--autounmask=y", "app-misc/top"]);
    assert!(outcome.unstable_keywords.is_empty(), "{outcome:?}");
    assert!(outcome.mergelist.is_empty(), "{outcome:?}");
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
