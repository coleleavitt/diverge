//! `display_problems` (Portage `_emerge/depgraph.py:11260-11433`) prints
//! the `_masked_installed` report after `_show_slot_collision_notice` too:
//! a run that fails on a slot conflict still reports the masked installed
//! packages `_add_pkg` put in the graph. Expected texts were checked
//! against emerge 3.0.83.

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
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn add_installed(root: &Path, cat_pkg_ver: &str, iuse: &str, use_flags: &str, rdepend: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "8\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("repository"), "gentoo\n");
    write(&pkg.join("IUSE"), &format!("{iuse}\n"));
    write(&pkg.join("USE"), &format!("{use_flags}\n"));
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
}

/// The pretend streams.
fn pretend(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

/// Two arguments pull both versions of app-misc/x into slot 0; app-misc/x-1
/// depends on dev-util/low, satisfied by its masked installed package.
fn conflict_tree(root: &Path) {
    base(root);
    add_ebuild(root, "app-misc/x-1", "", "dev-util/low");
    add_ebuild(root, "app-misc/x-2", "", "");
    add_ebuild(root, "dev-util/low-1", "", "");
    add_installed(root, "dev-util/low-1", "", "", "");
    write(
        &root.join("etc/portage/package.mask"),
        "# held back\ndev-util/low\n",
    );
}

#[test]
fn a_slot_conflict_still_reports_masked_installed_packages() {
    let dir = tempfile::tempdir().unwrap();
    conflict_tree(dir.path());

    let (_, stderr) = pretend(dir.path(), &["-p", "=app-misc/x-1", "=app-misc/x-2"]);
    let (notice, masked) = stderr
        .split_once("\n!!! The following installed packages are masked:\n")
        .unwrap();
    assert!(notice.contains("app-misc/x:0\n"), "{notice}");
    assert_eq!(
        masked,
        format!(
            "- dev-util/low-1::gentoo (masked by: package.mask)\n\
             {}:\n# held back\n\n\
             For more information, see the MASKED PACKAGES section in the emerge\n\
             man page or refer to the Gentoo Handbook.\n\n",
            dir.path().join("etc/portage/package.mask").display()
        )
    );
}

/// Without app-misc/x-1 nothing pulls the masked installed package into the
/// graph, so the slot conflict-free run reports nothing.
#[test]
fn a_masked_installed_package_outside_the_graph_is_not_reported() {
    let dir = tempfile::tempdir().unwrap();
    conflict_tree(dir.path());

    let (_, stderr) = pretend(dir.path(), &["-p", "=app-misc/x-2"]);
    assert_eq!(stderr, "");
}
