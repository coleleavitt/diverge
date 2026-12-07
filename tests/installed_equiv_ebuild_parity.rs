//! Argument and --update selection rules around installed packages that
//! Portage's depgraph applies and the port used to miss.
//!
//! - `depgraph._select_pkg_highest_available_imp` keeps an installed package
//!   under --update only while `_equiv_ebuild_visible` holds (an ebuild with
//!   the same cpv is visible). Otherwise the best visible ebuild wins, even a
//!   lower version or one in another slot.
//! - `depgraph._greedy_slots` adds a slot atom for another installed slot
//!   of an --update argument only when `_select_package` finds a package for
//!   it that is lower than the highest package of the plain atom.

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

fn add_ebuild(root: &Path, cat_pkg_ver: &str, slot: &str, rdepend: &str) {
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

fn add_installed(root: &Path, cat_pkg_ver: &str, slot: &str, rdepend: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), &format!("{slot}\n"));
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
    write(&pkg.join("repository"), "gentoo\n");
}

fn resolve(root: &Path, args: &[&str]) -> diverge::depgraph::ResolveOutcome {
    let session = Session::load(root, root).unwrap();
    session.resolve(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

#[test]
fn update_replaces_an_installed_package_whose_ebuild_is_gone_with_a_lower_version() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/server-1", "0", "");
    // The installed package's own dependency is unsatisfiable: Portage never
    // reaches it because the installed package is not selected.
    add_installed(dir.path(), "net-misc/server-2", "0", "net-misc/absent");

    let outcome = resolve(dir.path(), &["--update", "--deep", "net-misc/server"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["net-misc/server-1"]);
}

#[test]
fn update_replaces_an_installed_package_whose_ebuild_is_keyword_masked() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/server-1", "0", "");
    add_ebuild(dir.path(), "net-misc/server-2", "0", "");
    add_installed(dir.path(), "net-misc/server-2", "0", "");
    write(
        &dir.path()
            .join("var/db/repos/gentoo/net-misc/server/server-2.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"~amd64\"\n",
    );

    let outcome = resolve(dir.path(), &["--update", "net-misc/server"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["net-misc/server-1"]);
}

#[test]
fn an_installed_package_with_a_visible_equivalent_ebuild_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/server-1", "0", "");
    add_ebuild(dir.path(), "net-misc/server-2", "0", "");
    add_installed(dir.path(), "net-misc/server-2", "0", "");

    let outcome = resolve(dir.path(), &["--update", "net-misc/server"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
}

#[test]
fn without_update_or_below_the_depth_limit_the_installed_package_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/client-1", "0", "net-misc/server");
    add_ebuild(dir.path(), "net-misc/server-1", "0", "");
    add_installed(dir.path(), "net-misc/client-1", "0", "net-misc/server");
    add_installed(dir.path(), "net-misc/server-2", "0", "");

    // --noreplace (selective, no --update): nothing to do.
    let outcome = resolve(dir.path(), &["--noreplace", "net-misc/server"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);

    // A dependency below the --update depth limit (_too_deep) is kept.
    let outcome = resolve(dir.path(), &["--update", "net-misc/client"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);

    // With --deep the dependency is reconsidered and downgraded.
    let outcome = resolve(dir.path(), &["--update", "--deep", "net-misc/client"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["net-misc/server-1"]);
}

#[test]
fn an_installed_slot_with_no_selectable_package_adds_no_greedy_slot_atom() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    // The ebuild moved to slot 2 without a revbump; under --emptytree the
    // installed slot-0 package is no candidate, so _greedy_slots drops it.
    add_ebuild(dir.path(), "net-misc/server-1", "2", "");
    add_installed(dir.path(), "net-misc/server-1", "0", "");

    let outcome = resolve(dir.path(), &["--update", "--emptytree", "net-misc/server"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["net-misc/server-1"]);
}

#[test]
fn a_lower_package_in_another_installed_slot_is_pulled_by_a_greedy_slot_atom() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/server-1.5", "1", "");
    add_ebuild(dir.path(), "net-misc/server-2", "2", "");
    add_installed(dir.path(), "net-misc/server-1", "1", "");

    let outcome = resolve(dir.path(), &["--update", "net-misc/server"]);
    assert_eq!(outcome.error, None);
    let mut mergelist = outcome.mergelist.clone();
    mergelist.sort();
    assert_eq!(mergelist, ["net-misc/server-1.5", "net-misc/server-2"]);
}

#[test]
fn a_downgrade_an_unrebuildable_installed_parent_blocks_is_masked_and_the_rebuild_kept() {
    // Portage: _equiv_ebuild_visible fails for the keyword-masked
    // net-misc/lib-3, so --update downgrades it and
    // _slot_operator_update_probe rebuilds net-misc/viewer against it
    // (_slot_operator_update_backtrack puts viewer in the backtrack
    // parameter slot_operator_replace_installed). The built :0/3=
    // dependency of net-misc/tool cannot be rebuilt (its ebuild is
    // keyword-masked), so tool keeps the installed lib-3 in the slot, and
    // _feedback_slot_conflict masks lib-2 (runtime_pkg_mask): the rerun
    // keeps the installed lib-3 and still rebuilds viewer, because
    // slot_operator_replace_installed is copied into every later run.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/viewer-1", "0", "net-misc/lib:=");
    add_ebuild(dir.path(), "net-misc/lib-2", "0/2", "");
    add_installed(dir.path(), "net-misc/viewer-1", "0", "net-misc/lib:0/3=");
    add_installed(dir.path(), "net-misc/tool-1", "0", "net-misc/lib:0/3=");
    add_installed(dir.path(), "net-misc/lib-3", "0/3", "");
    for (path, contents) in [
        (
            "net-misc/tool/tool-1.ebuild",
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"~amd64\"\nRDEPEND=\"net-misc/lib:0=\"\n",
        ),
        (
            "net-misc/lib/lib-3.ebuild",
            "EAPI=\"7\"\nSLOT=\"0/3\"\nKEYWORDS=\"~amd64\"\n",
        ),
    ] {
        write(&dir.path().join("var/db/repos/gentoo").join(path), contents);
    }

    let outcome = resolve(
        dir.path(),
        &["--update", "--deep", "net-misc/viewer", "net-misc/tool"],
    );
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["net-misc/viewer-1"]);
}

#[test]
fn a_child_masked_by_a_missing_dependency_does_not_rebuild_a_parent_no_probe_chose() {
    // The only visible ebuild of net-misc/lib (lib-4) has a missing
    // dependency, so the first run fails while expanding it, before any
    // _slot_operator_update_probe runs, and _feedback_missing_dep masks it.
    // The rerun keeps the installed lib-3 (its own ebuild is keyword-masked).
    // net-misc/viewer is not in slot_operator_replace_installed, so its
    // installed version, built against lib:0/3, is kept: nothing is merged.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/viewer-1", "0", "net-misc/lib:=");
    add_ebuild(dir.path(), "net-misc/lib-4", "0/4", "net-misc/absent");
    add_installed(dir.path(), "net-misc/viewer-1", "0", "net-misc/lib:0/3=");
    add_installed(dir.path(), "net-misc/lib-3", "0/3", "");
    write(
        &dir.path()
            .join("var/db/repos/gentoo/net-misc/lib/lib-3.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0/3\"\nKEYWORDS=\"~amd64\"\n",
    );

    let outcome = resolve(
        dir.path(),
        &["--update", "--deep", "net-misc/lib", "net-misc/viewer"],
    );
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
}
