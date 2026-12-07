//! `emerge --pretend` when every package that could satisfy an atom is
//! masked.
//!
//! Portage `_emerge/depgraph.py` `_show_unsatisfied_dep`: when no unmasked
//! package fails only on USE, the `masked_packages` branch prints "All
//! ebuilds that could satisfy ... have been masked", `show_masked_packages`
//! (one `- cpv::repo (masked by: ...)` line per ebuild matching the atom
//! without its USE deps, newest first, with the package.mask comment from
//! `portage.getmaskingreason`), the dependency chain and `show_mask_docs`.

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

fn stderr(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    session
        .pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
        .1
}

const MASK_DOCS: &str = "For more information, see the MASKED PACKAGES section in the emerge\n\
                         man page or refer to the Gentoo Handbook.\n\n";

#[test]
fn a_masked_argument_lists_every_version_with_its_reasons() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/B-1", "", "", "");
    add_ebuild(dir.path(), "dev-libs/B-2", "~amd64", "", "");
    add_ebuild(dir.path(), "dev-libs/B-3", "-amd64", "", "");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/B"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"dev-libs/B\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - dev-libs/B-3::gentoo (masked by: missing keyword)\n\
             - dev-libs/B-2::gentoo (masked by: ~amd64 keyword)\n\
             - dev-libs/B-1::gentoo (masked by: missing keyword)\n\
             \n{MASK_DOCS}"
        )
    );
}

#[test]
fn a_package_mask_comment_is_printed_under_the_package() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/B-1", "~amd64", "", "");
    // The user package.mask applies on top of a profile.
    write(
        &dir.path().join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    write(
        &dir.path().join("etc/portage/package.mask"),
        "# masked for testing\n# second line\ndev-libs/B\n",
    );

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/B"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"dev-libs/B\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - dev-libs/B-1::gentoo (masked by: package.mask, ~amd64 keyword)\n\
             {}:\n# masked for testing\n# second line\n\n\
             \n{MASK_DOCS}",
            dir.path().join("etc/portage/package.mask").display()
        )
    );
}

#[test]
fn a_masked_use_dependency_shows_the_masked_report_and_its_chain() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "dev-libs/B[foo]");
    // B-1 is visible but lacks the flag (a missing_use package); only the
    // masked B-2 has it, so the masked branch wins.
    add_ebuild(dir.path(), "dev-libs/B-1", "amd64", "", "");
    add_ebuild(dir.path(), "dev-libs/B-2", "~amd64", "foo", "");

    assert_eq!(
        stderr(dir.path(), &["-p", "dev-libs/A"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"dev-libs/B[foo]\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - dev-libs/B-2::gentoo (masked by: ~amd64 keyword)\n\
             \n\
             (dependency required by \"dev-libs/A-1::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/A\" [argument])\n\
             {MASK_DOCS}"
        )
    );
}

fn add_installed(root: &Path, cat_pkg_ver: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
}

/// Portage `dep_zapdeps` under --emptytree: when no choice of an any-of
/// group has a selectable package, it still prefers the choice that is
/// installed, so the report names that choice's masked ebuild, not the
/// first choice's missing one.
#[test]
fn an_emptytree_any_of_reports_the_installed_masked_choice() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/A-1", "amd64", "", "|| ( dev-libs/X dev-libs/C )");
    add_ebuild(dir.path(), "dev-libs/C-1", "~amd64", "", "");
    add_installed(dir.path(), "dev-libs/C-1");

    assert_eq!(
        stderr(dir.path(), &["-pe", "dev-libs/A"]),
        format!(
            "\n!!! All ebuilds that could satisfy \"dev-libs/C\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - dev-libs/C-1::gentoo (masked by: ~amd64 keyword)\n\
             \n\
             (dependency required by \"dev-libs/A-1::gentoo\" [ebuild])\n\
             (dependency required by \"dev-libs/A\" [argument])\n\
             {MASK_DOCS}"
        )
    );
}
