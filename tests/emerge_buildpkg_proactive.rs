//! FEATURES=buildpkg-proactive: `_wrapped_select_pkg_highest_available_imp`
//! passes over an installed package whose ebuild wants a binary package
//! (`myeb.binpkg_wanted(buildpkg_exclude)`, `_emerge/Package.py`:626-652)
//! when no unmasked binary package of `=myeb.cpv` matches its USE and deps
//! (`_emerge/depgraph.py`:8081-8116), so --update rebuilds it. The bintree
//! dbapi populates PKGDIR when matched, with or without --usepkg. Expected
//! texts are emerge's for the same trees (portage/tests/resolver/
//! test_buildpkg.py has the full matrix).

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

/// dev-libs/A-1 in test_repo and installed, with `properties` as its
/// PROPERTIES and `features` in make.conf.
fn tree(root: &Path, features: &str, properties: &str) {
    write(
        &root.join("etc/portage/make.conf"),
        &format!("ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\nFEATURES=\"{features}\"\n"),
    );
    let repo = root.join("var/db/repos/test_repo");
    write(&repo.join("profiles/repo_name"), "test_repo\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[test_repo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"x86\"\n",
    );
    write(
        &repo.join("dev-libs/A/A-1.ebuild"),
        &format!("EAPI=\"0\"\nSLOT=\"0\"\nKEYWORDS=\"x86\"\nPROPERTIES=\"{properties}\"\n"),
    );
    let installed = root.join("var/db/pkg/dev-libs/A-1");
    for (key, value) in [
        ("EAPI", "0"),
        ("SLOT", "0"),
        ("KEYWORDS", "x86"),
        ("USE", ""),
        ("PROPERTIES", properties),
        ("repository", "test_repo"),
    ] {
        write(&installed.join(key), &format!("{value}\n"));
    }
}

/// Replaces the measured time in "took <n> s" with "?".
fn normalize_timing(stdout: &str) -> String {
    let Some(start) = stdout.find("took ") else {
        return stdout.to_string();
    };
    let rest = &stdout[start + 5..];
    let end = rest.find(" s ").unwrap();
    format!("{}took ?{}", &stdout[..start], &rest[end..])
}

fn update_a(root: &Path) -> String {
    let session = Session::load(root, root).unwrap();
    let request = EmergeRequest::parse(["-p", "--update", "dev-libs/A"]).unwrap();
    normalize_timing(&session.pretend_streams(&request).0)
}

const PREAMBLE: &str = "\nThese are the packages that would be merged, in order:\n\n\
    Calculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n";

/// No binary package of dev-libs/A-1 exists, so the installed package is
/// passed over and the ebuild reinstalls it.
#[test]
fn an_installed_package_without_a_binary_package_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "buildpkg buildpkg-proactive", "");
    assert_eq!(
        update_a(dir.path()),
        format!("{PREAMBLE}[ebuild   R    ] dev-libs/A-1 \n")
    );
}

/// Without FEATURES=buildpkg (and not buildsyspkg for an @system package),
/// `binpkg_wanted` is false and the installed package is kept.
#[test]
fn proactive_alone_wants_no_binary_package() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "buildpkg-proactive", "");
    assert_eq!(update_a(dir.path()), PREAMBLE);
}

/// A live package wants no binary package under -buildpkg-live.
#[test]
fn a_live_package_is_kept_without_buildpkg_live() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        "buildpkg buildpkg-proactive -buildpkg-live",
        "live",
    );
    assert_eq!(update_a(dir.path()), PREAMBLE);
}
