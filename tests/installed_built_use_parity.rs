//! An installed package's dependencies are reduced with its built USE.
//!
//! `depgraph._pkg_use_enabled` returns `pkg.use.enabled` for a built package
//! (depgraph.py:7707-7708): the USE recorded in the vdb, never the configured
//! (make.conf/profile) USE. `Package._init_use` (Package.py:732-744) keeps the
//! recorded flags `iuse.is_valid_flag` accepts; from EAPI 5 on,
//! `dbapi._iuse_implicit_cnstr` (dbapi/__init__.py:261-278) counts every
//! recorded flag as implicit IUSE for a built package, so a flag outside IUSE
//! stays enabled, while before EAPI 5 only IUSE and the implicit IUSE count.
//! Under --deep the installed package's (dynamic) deps are traversed with
//! that USE.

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

fn base(root: &Path, use_flags: &str) {
    write(
        &root.join("etc/portage/make.conf"),
        &format!("ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nUSE=\"{use_flags}\"\n"),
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

fn add_ebuild(root: &Path, eapi: &str, cat_pkg_ver: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"{eapi}\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn add_installed(root: &Path, eapi: &str, cat_pkg_ver: &str, iuse: &str, use_flags: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), &format!("{eapi}\n"));
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("IUSE"), &format!("{iuse}\n"));
    write(&pkg.join("USE"), &format!("{use_flags}\n"));
    write(&pkg.join("RDEPEND"), "\n");
    write(&pkg.join("repository"), "gentoo\n");
}

fn resolve(root: &Path, args: &[&str]) -> diverge::depgraph::ResolveOutcome {
    let session = Session::load(root, root).unwrap();
    session.resolve(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

#[test]
fn a_recorded_flag_outside_iuse_stays_enabled_for_eapi_5_and_later() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "");
    add_ebuild(dir.path(), "7", "dev-libs/a-1", "", "dev-libs/c");
    // The ebuild's conditional names a flag outside IUSE; the installed
    // package recorded it in USE, so `!foo? ( )` does not apply.
    add_ebuild(
        dir.path(),
        "7",
        "dev-libs/c-1",
        "",
        "!foo? ( dev-libs/missing )",
    );
    add_installed(dir.path(), "7", "dev-libs/c-1", "", "foo");

    let outcome = resolve(dir.path(), &["--deep", "dev-libs/a"]);
    assert_eq!(outcome.error, None, "{:?}", outcome.mergelist);
    assert_eq!(outcome.mergelist, ["dev-libs/a-1"]);
}

#[test]
fn configured_use_does_not_apply_to_an_installed_package() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "foo");
    add_ebuild(dir.path(), "7", "dev-libs/a-1", "", "dev-libs/c");
    add_ebuild(
        dir.path(),
        "7",
        "dev-libs/c-1",
        "foo",
        "foo? ( dev-libs/missing )",
    );
    // Built without foo: make.conf's USE="foo" does not change that.
    add_installed(dir.path(), "7", "dev-libs/c-1", "foo", "");

    let outcome = resolve(dir.path(), &["--deep", "dev-libs/a"]);
    assert_eq!(outcome.error, None, "{:?}", outcome.mergelist);
    assert_eq!(outcome.mergelist, ["dev-libs/a-1"]);
}

#[test]
fn before_eapi_5_a_recorded_flag_outside_iuse_is_dropped() {
    for (eapi, picked) in [("4", "dev-libs/e-1"), ("7", "dev-libs/d-1")] {
        let dir = tempfile::tempdir().unwrap();
        base(dir.path(), "");
        add_ebuild(dir.path(), eapi, "dev-libs/a-1", "", "dev-libs/c");
        add_ebuild(
            dir.path(),
            eapi,
            "dev-libs/c-1",
            "",
            "foo? ( dev-libs/d ) !foo? ( dev-libs/e )",
        );
        add_ebuild(dir.path(), eapi, "dev-libs/d-1", "", "");
        add_ebuild(dir.path(), eapi, "dev-libs/e-1", "", "");
        add_installed(dir.path(), eapi, "dev-libs/c-1", "", "foo");

        let outcome = resolve(dir.path(), &["--deep", "dev-libs/a"]);
        assert_eq!(outcome.error, None, "EAPI {eapi}: {:?}", outcome.mergelist);
        assert_eq!(outcome.mergelist, [picked, "dev-libs/a-1"], "EAPI {eapi}");
    }
}
