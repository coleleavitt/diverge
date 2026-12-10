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

/// `_want_installed_pkg` (depgraph.py:7308-7330) refuses an installed
/// package a `force_reinstall` argument yields (:7319-7323) before its
/// `if "selective" in myparams: return True`. Merging lib-2 (sub-slot 0/2)
/// breaks the installed viewer's built `net-misc/lib:0/1=`, so
/// `_slot_operator_update_backtrack` puts viewer's slot in
/// `@__auto_slot_operator_replace_installed__` (a force_reinstall SetArg),
/// and the rerun rebuilds viewer even under --noreplace / --selective.
/// Nothing is forced when no new sub-slot is merged.
#[test]
fn a_selective_run_rebuilds_a_slot_operator_consumer_the_auto_set_names() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/lib-1", "0/1", "");
    add_ebuild(dir.path(), "net-misc/lib-2", "0/2", "");
    add_ebuild(dir.path(), "net-misc/viewer-1", "0", "net-misc/lib:=");
    add_installed(dir.path(), "net-misc/lib-1", "0/1", "");
    add_installed(dir.path(), "net-misc/viewer-1", "0", "net-misc/lib:0/1=");
    write(
        &dir.path().join("var/lib/portage/world"),
        "net-misc/viewer\n",
    );

    for option in ["--noreplace", "--selective", "--update"] {
        let outcome = resolve(dir.path(), &[option, "=net-misc/lib-2"]);
        assert_eq!(outcome.error, None, "{option}");
        assert_eq!(
            outcome.mergelist,
            ["net-misc/lib-2", "net-misc/viewer-1"],
            "{option}"
        );
    }

    let outcome = resolve(dir.path(), &["--noreplace", "net-misc/lib"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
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

#[test]
fn update_skips_a_masked_installed_version_and_compares_the_next_lower_one() {
    // _wrapped_select_pkg_highest_available_imp (depgraph.py:8024-8076)
    // rejects the installed server-2-r1 (its ebuild is keyword-masked, so
    // _equiv_ebuild_visible fails) and tries the next installed version,
    // server-1 in slot 0. portage.best(server-2, server-1) (:8518-8536)
    // selects the visible ebuild server-2.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/server-1", "0", "");
    add_ebuild(dir.path(), "net-misc/server-2", "1", "");
    add_installed(dir.path(), "net-misc/server-1", "0", "");
    add_installed(dir.path(), "net-misc/server-2-r1", "1", "");
    write(
        &dir.path()
            .join("var/db/repos/gentoo/net-misc/server/server-2-r1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"1\"\nKEYWORDS=\"~amd64\"\n",
    );

    let outcome = resolve(dir.path(), &["--update", "net-misc/server"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["net-misc/server-2"]);

    // Without --update (avoid_update) the installed package is not
    // visibility-checked and is kept (:8503-8508).
    let outcome = resolve(dir.path(), &["--noreplace", "net-misc/server"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
}

#[test]
fn an_installed_package_replaced_by_a_graph_node_in_its_slot_adds_no_dependencies() {
    // _add_pkg's _check_slot_conflict reuses the matching node already in
    // the slot ("Re-used Child", depgraph.py:3680-3684): previously_added,
    // so the installed bar-3 that baz's BDEPEND keeps never queues its own
    // deps (`if not previously_added: dep_stack.append(pkg)`, :3841-3842),
    // and its PDEPEND on the missing util-3 never fails the resolution. The
    // only failure is the keyword change util-2-r1 needs, with a merge list.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    let repo = dir.path().join("var/db/repos/gentoo/app-misc");
    add_ebuild(dir.path(), "app-misc/bar-1.5", "0", "");
    write(
        &repo.join("bar/bar-3.ebuild"),
        "EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nPDEPEND=\">=app-misc/util-3:*\"\n",
    );
    write(
        &repo.join("baz/baz-3.ebuild"),
        "EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nBDEPEND=\"app-misc/bar\"\nPDEPEND=\"=app-misc/bar-1.5\"\n",
    );
    write(
        &repo.join("util/util-2-r1.ebuild"),
        "EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"~amd64\"\n",
    );
    add_installed(dir.path(), "app-misc/bar-3", "0", "");
    write(
        &dir.path().join("var/db/pkg/app-misc/bar-3/PDEPEND"),
        ">=app-misc/util-3:*\n",
    );

    let outcome = resolve(
        dir.path(),
        &["--deep", "--autounmask=y", "app-misc/baz", "app-misc/util"],
    );
    assert!(outcome.error.is_some());
    assert_eq!(outcome.unstable_keywords, ["app-misc/util-2-r1"]);
    assert_eq!(
        outcome.mergelist,
        ["app-misc/bar-1.5", "app-misc/util-2-r1", "app-misc/baz-3"]
    );
}

#[test]
fn greedy_slot_atoms_are_added_for_atom_arguments_only() {
    // select_files calls _greedy_slots only for AtomArg arguments
    // (depgraph.py:5419-5421, 5434-5436): `emerge -u dev-libs/foo` updates
    // the other installed slot, `emerge -u @world` (a SetArg) does not.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/foo-1.5", "1", "");
    add_ebuild(dir.path(), "dev-libs/foo-2", "2", "");
    add_installed(dir.path(), "dev-libs/foo-1", "1", "");
    add_installed(dir.path(), "dev-libs/foo-2", "2", "");
    write(&dir.path().join("var/lib/portage/world"), "dev-libs/foo\n");

    let outcome = resolve(dir.path(), &["--update", "dev-libs/foo"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/foo-1.5"]);

    let outcome = resolve(dir.path(), &["--update", "@world"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
}

#[test]
fn a_masked_installed_argument_still_has_its_dependencies_walked_under_deep() {
    // With no visible ebuild, _select_pkg_highest_available_imp returns
    // the installed package (installed visibility is enforced only when
    // another package matched, depgraph.py:8024), and _add_pkg_deps walks
    // its dependencies like any package's under --deep.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "sys-apps/baz-1", "0", "");
    add_installed(dir.path(), "sys-apps/foo-2", "0", "<sys-apps/baz-2");
    // The user package.mask applies on top of a profile.
    write(
        &dir.path().join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    write(
        &dir.path().join("etc/portage/package.mask"),
        ">=sys-apps/foo-2\n",
    );

    let outcome = resolve(dir.path(), &["--deep", "--selective", "sys-apps/foo"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["sys-apps/baz-1"]);
}

#[test]
fn a_dependency_minimized_to_an_installed_child_orders_no_ebuild() {
    // zlib-2 RDEPENDs "sys-apps/glib =sys-apps/glib-1" while the argument
    // glib-2-r1 is in the graph. _minimize_children (depgraph.py:4766-4870)
    // selects glib-2-r1 for "sys-apps/glib" (the find_existing_node pass,
    // :8215-8260) and the installed glib-1 for "=sys-apps/glib-1", then
    // eliminates glib-2-r1 (installed packages first): both atoms get the
    // installed glib-1 as Dependency.child, and _add_dep adds the edge to
    // it (:4586-4594), so no runtime cycle forms and zlib-2 merges first.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "app-misc/zlib-2",
        "0",
        "sys-apps/glib =sys-apps/glib-1",
    );
    add_ebuild(dir.path(), "sys-apps/glib-2-r1", "0", ">=app-misc/zlib-2");
    add_installed(dir.path(), "sys-apps/glib-1", "0", "");

    let outcome = resolve(dir.path(), &["sys-apps/glib"]);
    assert!(outcome.error.is_some());
    assert_eq!(outcome.mergelist, ["app-misc/zlib-2", "sys-apps/glib-2-r1"]);
}

fn ebuild(root: &Path, cpv: &str, body: &str) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let (cp, ver) = if ver.starts_with('r') && cp.contains('-') {
        let (cp, base) = cp.rsplit_once('-').unwrap();
        (cp, format!("{base}-{ver}"))
    } else {
        (cp, ver.to_string())
    };
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"8\"\nSLOT=\"0\"\n{body}"),
    );
}

/// `_add_pkg_deps` reduces a built package's dependencies with
/// `self._pkg_use_enabled(pkg)` (depgraph.py:4179, 4508-4515), its built USE.
/// The installed libpng was built without `test`, so `!test? ( bar:1 )`
/// holds and nothing satisfies it: `_add_dep` records a "missing dependency"
/// for the installed parent (:3517), and the next run replaces it with the
/// ebuild, whose configured USE enables `test`.
#[test]
fn installed_dependencies_are_read_with_the_built_use() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    write(
        &dir.path().join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nUSE=\"test\"\n",
    );
    let deps = "IUSE=\"-test\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"!test? ( media-libs/bar:1 )\"\n";
    ebuild(dir.path(), "sys-apps/libpng-2-r1", deps);
    add_installed(
        dir.path(),
        "sys-apps/libpng-2-r1",
        "0",
        "!test? ( media-libs/bar:1 )",
    );
    let installed = dir.path().join("var/db/pkg/sys-apps/libpng-2-r1");
    write(&installed.join("IUSE"), "-test\n");
    write(&installed.join("USE"), "\n");
    write(
        &dir.path().join("var/lib/portage/world"),
        "sys-apps/libpng\n",
    );

    let outcome = resolve(dir.path(), &["--update", "--deep", "@world"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["sys-apps/libpng-2-r1"]);
}

/// `_select_pkg_highest_available_imp` (depgraph.py:7543-7586) tries the
/// autounmask levels only when the plain selection found nothing or an
/// installed package `_want_installed_pkg` (:7308-7330) refuses. With
/// glib-2 masked by backtracking and glib-2-r1 keyword-masked, the plain
/// walk returns the installed glib-1.5; under --update ("selective") it is
/// wanted and kept. Without --update the argument is not wanted installed,
/// and the keyword change for glib-2-r1 is needed.
#[test]
fn a_wanted_installed_package_is_kept_before_autounmask_levels() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "media-libs/glib-2",
        "KEYWORDS=\"amd64\"\nDEPEND=\"sys-apps/foo\"\n",
    );
    ebuild(dir.path(), "media-libs/glib-2-r1", "KEYWORDS=\"~amd64\"\n");
    add_installed(dir.path(), "media-libs/glib-1.5", "0", "");
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/glib\n",
    );

    let outcome = resolve(dir.path(), &["--update", "--autounmask=y", "@world"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);

    let outcome = resolve(dir.path(), &["--autounmask=y", "media-libs/glib"]);
    assert!(outcome.error.is_some());
    assert_eq!(outcome.unstable_keywords, ["media-libs/glib-2-r1"]);
}

/// A dependency the installed bar-1 satisfies is selected as that installed
/// package (the plain selection, depgraph.py:7543-7547), so no keyword
/// change is recorded for the keyword-masked bar-1 ebuild, and the missing
/// BDEPEND of foo-2-r1 backtracks to foo-2 ("missing dependency", :3517).
#[test]
fn an_installed_dependency_records_no_keyword_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "app-misc/bar-1", "KEYWORDS=\"~amd64\"\n");
    add_installed(dir.path(), "app-misc/bar-1", "0", "");
    ebuild(dir.path(), "sys-apps/foo-2", "KEYWORDS=\"amd64\"\n");
    ebuild(
        dir.path(),
        "sys-apps/foo-2-r1",
        "KEYWORDS=\"amd64\"\nIUSE=\"+qt\"\nBDEPEND=\"qt? ( sys-apps/zlib:1 )\"\nRDEPEND=\"<app-misc/bar-1.5:=\"\n",
    );

    let outcome = resolve(dir.path(), &["--autounmask=y", "sys-apps/foo"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.unstable_keywords.is_empty());
    assert_eq!(outcome.mergelist, ["sys-apps/foo-2"]);
}

/// `_select_pkg_from_installed` (depgraph.py:8561-8603) narrows several
/// installed matches to those without masks (`not pkg.masks`). The packages
/// are FakeVartree's: with dynamic deps the KEYWORDS of an installed package
/// whose ebuild is still in the repository are the ebuild's
/// (FakeVartree._apply_dynamic_deps, `_portdb_keys = Package._dep_keys +
/// ("EAPI", "KEYWORDS")`). Both installed packages were built with
/// `~amd64`; baz-1's ebuild is stable, so it is the unmasked one the
/// @selected atom keeps in complete mode, and the blocked baz-2 is
/// uninstalled.
#[test]
fn installed_selection_reads_keywords_through_the_fake_vartree() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "app-misc/baz-1", "KEYWORDS=\"amd64\"\n");
    ebuild(
        dir.path(),
        "app-misc/ncurses-2",
        "KEYWORDS=\"amd64\"\nRDEPEND=\"!>=app-misc/baz-1.5\"\n",
    );
    add_installed(dir.path(), "app-misc/baz-1", "1", "");
    add_installed(dir.path(), "app-misc/baz-2", "0", "");
    for cpv in ["baz-1", "baz-2"] {
        write(
            &dir.path()
                .join("var/db/pkg/app-misc")
                .join(cpv)
                .join("KEYWORDS"),
            "~amd64\n",
        );
    }
    write(&dir.path().join("var/lib/portage/world"), "app-misc/baz\n");

    let outcome = resolve(dir.path(), &["app-misc/ncurses"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "app-misc/ncurses-2",
            "[uninstall]app-misc/baz-2",
            "!>=app-misc/baz-1.5"
        ]
    );
}

/// `_add_pkg_dep_string` turns autounmask off for an optional dependency
/// (depgraph.py:4426-4436): the installed qux's BDEPEND
/// `<media-libs/ncurses-2[X]` (optional for a built package, :4286-4305)
/// would need a USE change on ncurses-1, so nothing is selected and
/// `_add_dep` drops it (:3410-3413). No USE change is needed.
#[test]
fn an_installed_packages_build_dependency_records_no_autounmask_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "media-libs/ncurses-1",
        "KEYWORDS=\"amd64\"\nIUSE=\"X\"\n",
    );
    ebuild(
        dir.path(),
        "media-libs/ncurses-3",
        "KEYWORDS=\"amd64\"\nRDEPEND=\"media-libs/qux\"\n",
    );
    ebuild(
        dir.path(),
        "media-libs/qux-1.5",
        "KEYWORDS=\"amd64\"\nBDEPEND=\"<media-libs/ncurses-2[X]\"\n",
    );
    add_installed(dir.path(), "media-libs/qux-1.5", "0", "");
    write(
        &dir.path().join("var/db/pkg/media-libs/qux-1.5/BDEPEND"),
        "<media-libs/ncurses-2[X]\n",
    );

    let outcome = resolve(dir.path(), &["--deep", "media-libs/ncurses"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["media-libs/ncurses-3"]);
}

/// The installed ncurses' DEPEND (optional, depgraph.py:4286-4305) selects
/// core-1, whose PDEPEND is missing. `_feedback_missing_dep` masks core-1
/// although no other core matches, and the rerun's `_add_dep` drops the
/// optional dependency it can no longer satisfy (:3410-3413), so zlib-2-r1
/// merges without the keyword change zlib-1 would need.
#[test]
fn a_package_an_optional_dependency_pulls_is_masked_for_a_missing_dependency() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "sys-apps/core-1",
        "KEYWORDS=\"amd64\"\nPDEPEND=\"=app-misc/util-1[ssl(+)]\"\n",
    );
    ebuild(dir.path(), "sys-apps/zlib-1", "KEYWORDS=\"~amd64\"\n");
    ebuild(
        dir.path(),
        "sys-apps/zlib-2-r1",
        "KEYWORDS=\"amd64\"\nDEPEND=\"|| ( =app-misc/util-3[-test] app-misc/ncurses )\"\n",
    );
    add_installed(dir.path(), "app-misc/ncurses-1", "0", "");
    write(
        &dir.path().join("var/db/pkg/app-misc/ncurses-1/DEPEND"),
        "<sys-apps/core-1.5 sys-apps/core <app-misc/util-1.5\n",
    );

    let outcome = resolve(dir.path(), &["--deep", "--autounmask=y", "sys-apps/zlib"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.unstable_keywords.is_empty());
    assert_eq!(outcome.mergelist, ["sys-apps/zlib-2-r1"]);
}

/// `_feedback_missing_dep` masks the parent of a missing dependency, and the
/// rerun takes the best match of the atom that is left, in any slot: foo-2-r1
/// (slot 2, whose PDEPEND is missing) gives way to foo-2 in slot 0, so
/// ncurses-3 stays selected.
#[test]
fn a_missing_dependency_masks_its_parent_for_a_version_in_another_slot() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "dev-libs/ncurses-2", "KEYWORDS=\"amd64\"\n");
    ebuild(
        dir.path(),
        "dev-libs/ncurses-3",
        "KEYWORDS=\"amd64\"\nPDEPEND=\"media-libs/foo\"\n",
    );
    ebuild(dir.path(), "media-libs/foo-2", "KEYWORDS=\"amd64\"\n");
    ebuild(
        dir.path(),
        "media-libs/foo-2-r1",
        "KEYWORDS=\"amd64\"\nSLOT=\"2\"\nPDEPEND=\"<media-libs/libpng-1\"\n",
    );

    let outcome = resolve(dir.path(), &["dev-libs/ncurses"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["media-libs/foo-2", "dev-libs/ncurses-3"]
    );
}

/// The same masking for a dependency that a visible foo-1.5 has: glib-3
/// (missing BDEPEND) gives way to glib-2-r1 in slot 2, and the
/// keyword-masked foo-2 is never needed.
#[test]
fn a_missing_dependency_masks_its_parent_before_any_keyword_change() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/foo-1.5",
        "KEYWORDS=\"amd64\"\nDEPEND=\"|| ( >=dev-libs/glib-3:* dev-libs/glib )\"\n",
    );
    ebuild(dir.path(), "dev-libs/foo-2", "KEYWORDS=\"~amd64\"\n");
    ebuild(
        dir.path(),
        "dev-libs/glib-2-r1",
        "KEYWORDS=\"amd64\"\nSLOT=\"2/2\"\n",
    );
    ebuild(
        dir.path(),
        "dev-libs/glib-3",
        "KEYWORDS=\"amd64\"\nBDEPEND=\"<dev-libs/baz-1\"\n",
    );

    let outcome = resolve(dir.path(), &["--autounmask=y", "dev-libs/foo"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.unstable_keywords.is_empty());
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/glib-2-r1", "dev-libs/foo-1.5"]
    );
}

/// The FakeVartree's dynamic deps read the repository ebuild
/// (FakeVartree._apply_dynamic_deps), and runtime_pkg_mask only skips a
/// package at selection (depgraph.py:7910): after the baz-1.5 ebuild is
/// masked for its missing PDEPEND, the installed baz-1.5 still carries that
/// PDEPEND, fails the same way and is masked too; ncurses-1 then has no
/// baz and is masked, and only the keyword-masked ncurses-1.5 is left.
#[test]
fn a_runtime_masked_ebuild_still_gives_its_installed_package_dynamic_deps() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "app-misc/baz-1.5",
        "KEYWORDS=\"amd64\"\nPDEPEND=\"=sys-apps/bar-3\"\n",
    );
    ebuild(
        dir.path(),
        "app-misc/ncurses-1",
        "KEYWORDS=\"amd64\"\nIUSE=\"-ipv6\"\nRDEPEND=\"!ipv6? ( app-misc/baz[ssl(+)] )\"\n",
    );
    ebuild(dir.path(), "app-misc/ncurses-1.5", "KEYWORDS=\"~amd64\"\n");
    add_installed(dir.path(), "app-misc/baz-1.5", "0", "");
    write(
        &dir.path().join("var/lib/portage/world"),
        "app-misc/baz\napp-misc/ncurses\n",
    );

    let outcome = resolve(dir.path(), &["--deep", "--autounmask=y", "@world"]);
    assert!(outcome.error.is_some());
    assert_eq!(outcome.unstable_keywords, ["app-misc/ncurses-1.5"]);
    assert_eq!(outcome.mergelist, ["app-misc/ncurses-1.5"]);
}
