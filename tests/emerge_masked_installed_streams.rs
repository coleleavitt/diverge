//! `emerge --pretend` when the graph holds a masked installed package.
//!
//! Portage `_emerge/depgraph.py`: `_add_pkg` puts an installed package that
//! is not visible (for an installed package: package.mask) in
//! `_dynamic_config._masked_installed` when it joins the graph, and
//! `display_problems` prints "The following installed packages are
//! masked:", `show_masked_packages` (with the `getmaskingreason` comment),
//! `show_mask_docs` and a blank line on stderr. `_complete_graph` pulls the
//! installed packages of the "world" set into the graph when a merge changes
//! an installed package's version or USE (`complete_if_new_ver` and
//! `complete_if_new_use`, both "y" by default).

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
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
    // The user package.mask applies on top of a profile.
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, rdepend: &str) {
    add_slotted_ebuild(root, cat_pkg_ver, "0", rdepend);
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

fn add_installed(root: &Path, cat_pkg_ver: &str, rdepend: &str) {
    add_slotted_installed(root, cat_pkg_ver, "0", rdepend);
}

fn add_slotted_installed(root: &Path, cat_pkg_ver: &str, slot: &str, rdepend: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), &format!("{slot}\n"));
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("repository"), "gentoo\n");
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
}

fn stderr(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    session
        .pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
        .1
}

fn report(location: &Path, comment: &str, cpv: &str) -> String {
    format!(
        "\n!!! The following installed packages are masked:\n\
         - {cpv}::gentoo (masked by: package.mask)\n\
         {}:\n{comment}\n\
         For more information, see the MASKED PACKAGES section in the emerge\n\
         man page or refer to the Gentoo Handbook.\n\n",
        location.display()
    )
}

/// `_add_pkg`: the installed package a new merge's dependency selects joins
/// the graph, so its package.mask is reported.
#[test]
fn a_masked_installed_dependency_of_a_merge_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "media-libs/top-1", "dev-util/low");
    add_ebuild(dir.path(), "dev-util/low-1", "");
    add_installed(dir.path(), "dev-util/low-1", "");
    let mask = dir.path().join("etc/portage/package.mask");
    write(&mask, "# held back\ndev-util/low\n");

    assert_eq!(
        stderr(dir.path(), &["-p", "media-libs/top"]),
        report(&mask, "# held back\n", "dev-util/low-1")
    );
}

/// Nothing pulls an unrelated masked installed package into the graph when
/// no installed package changes (no complete mode): no report.
#[test]
fn a_masked_installed_package_outside_the_graph_is_not_reported() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "media-libs/top-1", "");
    add_ebuild(dir.path(), "dev-util/low-1", "");
    add_installed(dir.path(), "dev-util/low-1", "");
    write(&dir.path().join("var/lib/portage/world"), "dev-util/low\n");
    write(
        &dir.path().join("etc/portage/package.mask"),
        "# held back\ndev-util/low\n",
    );

    assert_eq!(stderr(dir.path(), &["-p", "media-libs/top"]), "");
}

/// `_complete_graph`: an update changes an installed version, so complete
/// mode adds the world set and its masked installed member is reported;
/// `--complete-graph-if-new-ver=n` turns that trigger off.
#[test]
fn a_version_change_reports_masked_installed_world_packages() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "media-libs/top-1", "");
    add_ebuild(dir.path(), "media-libs/top-2", "");
    add_installed(dir.path(), "media-libs/top-1", "");
    add_ebuild(dir.path(), "dev-util/mid-1", "dev-util/low");
    add_installed(dir.path(), "dev-util/mid-1", "dev-util/low");
    add_ebuild(dir.path(), "dev-util/low-1", "");
    add_installed(dir.path(), "dev-util/low-1", "");
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/top\ndev-util/mid\n",
    );
    let mask = dir.path().join("etc/portage/package.mask");
    write(&mask, "# held back\ndev-util/low\n");

    assert_eq!(
        stderr(dir.path(), &["-pu", "media-libs/top"]),
        report(&mask, "# held back\n", "dev-util/low-1")
    );
    assert_eq!(
        stderr(
            dir.path(),
            &["-pu", "--complete-graph-if-new-ver=n", "media-libs/top"]
        ),
        ""
    );
}

fn add_installed_with(root: &Path, cat_pkg_ver: &str, files: &[(&str, &str)]) {
    add_installed(root, cat_pkg_ver, "");
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    for (name, value) in files {
        write(&pkg.join(name), &format!("{value}\n"));
    }
}

/// `_complete_graph` walks the world set with `_add_pkg_deps`, which reduces
/// an installed package's deps with `use_reduce(..., uselist=use_enabled,
/// token_class=Atom)` (dep/__init__.py:984-985), so a conditional USE dep
/// `[foo?]` is evaluated with the parent's USE (Atom.evaluate_conditionals,
/// dep/__init__.py:2304-2323): with foo off the atom is plain `dev-util/low`
/// and selects the installed dev-util/low-1 whatever its USE, so its mask is
/// reported; with foo on it is `dev-util/low[foo]`, which the installed
/// package (foo off) does not satisfy, so nothing joins the graph.
#[test]
fn complete_mode_evaluates_conditional_use_deps_with_the_parent_use() {
    for (parent_use, reported) in [("", true), ("foo", false)] {
        let dir = tempfile::tempdir().unwrap();
        base(dir.path());
        add_ebuild(dir.path(), "media-libs/top-1", "");
        add_ebuild(dir.path(), "media-libs/top-2", "");
        add_installed(dir.path(), "media-libs/top-1", "");
        add_installed_with(
            dir.path(),
            "dev-util/mid-1",
            &[
                ("IUSE", "foo"),
                ("USE", parent_use),
                ("RDEPEND", "dev-util/low[foo?]"),
            ],
        );
        add_installed_with(
            dir.path(),
            "dev-util/low-1",
            &[("IUSE", "foo"), ("USE", "")],
        );
        write(
            &dir.path().join("var/lib/portage/world"),
            "media-libs/top\ndev-util/mid\n",
        );
        let mask = dir.path().join("etc/portage/package.mask");
        write(&mask, "# held back\ndev-util/low\n");

        let expected = if reported {
            report(&mask, "# held back\n", "dev-util/low-1")
        } else {
            String::new()
        };
        assert_eq!(
            stderr(dir.path(), &["-pu", "media-libs/top"]),
            expected,
            "USE={parent_use:?}"
        );
    }
}

/// `_add_pkg_deps` (depgraph.py:4268-4306) walks IDEPEND as well
/// ("installtime" with the runtime priority), so complete mode reaches an
/// installed package that a world member only IDEPENDs on.
#[test]
fn complete_mode_walks_idepend() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "media-libs/top-1", "");
    add_ebuild(dir.path(), "media-libs/top-2", "");
    add_installed(dir.path(), "media-libs/top-1", "");
    add_installed_with(
        dir.path(),
        "dev-util/mid-1",
        &[("EAPI", "8"), ("IDEPEND", "dev-util/low")],
    );
    add_installed(dir.path(), "dev-util/low-1", "");
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/top\ndev-util/mid\n",
    );
    let mask = dir.path().join("etc/portage/package.mask");
    write(&mask, "# held back\ndev-util/low\n");

    assert_eq!(
        stderr(dir.path(), &["-pu", "media-libs/top"]),
        report(&mask, "# held back\n", "dev-util/low-1")
    );
}

/// `_complete_graph` (depgraph.py:8677-8688): `complete_if_new_slot` asks
/// `not any(node.slot == pkg.slot and node.sub_slot == pkg.sub_slot for pkg
/// in cp_list)`, so rebuilding the same version with a new sub-slot enables
/// complete mode.
#[test]
fn a_new_sub_slot_reports_masked_installed_world_packages() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_slotted_ebuild(dir.path(), "media-libs/top-1", "0/2", "");
    add_slotted_installed(dir.path(), "media-libs/top-1", "0/1", "");
    add_ebuild(dir.path(), "dev-util/low-1", "");
    add_installed(dir.path(), "dev-util/low-1", "");
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/top\ndev-util/low\n",
    );
    let mask = dir.path().join("etc/portage/package.mask");
    write(&mask, "# held back\ndev-util/low\n");

    assert_eq!(
        stderr(dir.path(), &["-p", "media-libs/top"]),
        report(&mask, "# held back\n", "dev-util/low-1")
    );
}

/// `_complete_graph`: `complete_if_new_slot = rebuild_if_new_slot` (default
/// "y") enables complete mode when a merged node's cp is installed only in
/// other slots (`not any(node.slot == pkg.slot for pkg in cp_list)`), so the
/// masked world package is reported; `--rebuild-if-new-slot=n` turns that
/// trigger off.
#[test]
fn a_merge_into_a_new_slot_reports_masked_installed_world_packages() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_slotted_ebuild(dir.path(), "media-libs/top-1", "1", "");
    add_slotted_ebuild(dir.path(), "media-libs/top-2", "2", "");
    add_slotted_installed(dir.path(), "media-libs/top-1", "1", "");
    add_ebuild(dir.path(), "dev-util/low-1", "");
    add_installed(dir.path(), "dev-util/low-1", "");
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/top\ndev-util/low\n",
    );
    let mask = dir.path().join("etc/portage/package.mask");
    write(&mask, "# held back\ndev-util/low\n");

    assert_eq!(
        stderr(dir.path(), &["-p", "media-libs/top:2"]),
        report(&mask, "# held back\n", "dev-util/low-1")
    );
    assert_eq!(
        stderr(
            dir.path(),
            &["-p", "--rebuild-if-new-slot=n", "media-libs/top:2"]
        ),
        ""
    );
}

/// `_complete_graph` returns first when `"--buildpkgonly" in myopts or
/// "recurse" not in myparams`, and `create_depgraph_params` pops "recurse"
/// under --nodeps: a version update then never enters complete mode, and
/// the masked world package is not reported.
#[test]
fn nodeps_never_enters_complete_mode() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "media-libs/top-1", "");
    add_ebuild(dir.path(), "media-libs/top-2", "");
    add_installed(dir.path(), "media-libs/top-1", "");
    add_ebuild(dir.path(), "dev-util/low-1", "");
    add_installed(dir.path(), "dev-util/low-1", "");
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/top\ndev-util/low\n",
    );
    write(
        &dir.path().join("etc/portage/package.mask"),
        "# held back\ndev-util/low\n",
    );

    assert_eq!(
        stderr(dir.path(), &["-pu", "--nodeps", "media-libs/top"]),
        ""
    );
}

/// `getmaskingreason` reads the user config first, then the profiles, then
/// the repository's `profiles` directory, and names the file holding the
/// mask atom.
#[test]
fn a_repository_mask_comment_names_the_repository_file() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "media-libs/top-1", "dev-util/low");
    add_ebuild(dir.path(), "dev-util/low-1", "");
    add_installed(dir.path(), "dev-util/low-1", "");
    let mask = dir.path().join("var/db/repos/gentoo/profiles/package.mask");
    write(&mask, "# Someone (2026-01-01)\n# Removal.\ndev-util/low\n");

    assert_eq!(
        stderr(dir.path(), &["-p", "media-libs/top"]),
        report(
            &mask,
            "# Someone (2026-01-01)\n# Removal.\n",
            "dev-util/low-1"
        )
    );
}
