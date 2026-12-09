//! dep_zapdeps (portage/dep/dep_check.py:469-478) counts an `|| ( )` choice
//! as all_available only when the depgraph's `_dep_check_composite_db`
//! returns a package for each atom. Its `_visible` (_emerge/depgraph.py:
//! 12054-12072) rejects an installed package with masks (`pkg.masks`, which
//! keeps the KEYWORDS mask an installed package's visibility ignores) under
//! --update unless `_equiv_ebuild_visible(pkg)` holds. So with the
//! installed `~arch` b-1's ebuild gone, `<app-misc/b-2` is unavailable and
//! dep_zapdeps takes the next choice. A stable installed b-1, a visible b-1
//! ebuild, or no --update (`avoid_update`) keeps the first choice.

use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn tree(root: &Path, installed_keyword: &str, b1_ebuild: bool) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    let mut ebuilds = vec![
        (
            "app-misc/top/top-1",
            "RDEPEND=\"app-misc/e || ( ( <app-misc/b-2 app-misc/d ) app-misc/c )\"\n",
        ),
        ("app-misc/b/b-2", ""),
        ("app-misc/c/c-1", ""),
        ("app-misc/d/d-1", ""),
        ("app-misc/e/e-1", ""),
    ];
    if b1_ebuild {
        ebuilds.push(("app-misc/b/b-1", ""));
    }
    for (path, body) in ebuilds {
        write(
            &repo.join(format!("{path}.ebuild")),
            &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n{body}"),
        );
    }
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/b-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            keywords: vec![installed_keyword.to_string()],
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();
}

fn mergelist(installed_keyword: &str, b1_ebuild: bool, args: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), installed_keyword, b1_ebuild);
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(args.iter().copied()).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.error.is_none(), "{args:?}: {:?}", outcome.error);
    outcome.mergelist
}

const UPDATE: &[&str] = &["--pretend", "--update", "app-misc/top"];

#[test]
fn update_skips_masked_installed_without_ebuild() {
    let list = mergelist("~amd64", false, UPDATE);
    assert_eq!(list, ["app-misc/e-1", "app-misc/c-1", "app-misc/top-1"]);
}

#[test]
fn update_keeps_stable_installed_without_ebuild() {
    let list = mergelist("amd64", false, UPDATE);
    assert_eq!(list, ["app-misc/e-1", "app-misc/d-1", "app-misc/top-1"]);
}

#[test]
fn update_keeps_masked_installed_with_visible_ebuild() {
    let list = mergelist("~amd64", true, UPDATE);
    assert_eq!(list, ["app-misc/e-1", "app-misc/d-1", "app-misc/top-1"]);
}

#[test]
fn without_update_masked_installed_choice_stays() {
    let list = mergelist("~amd64", false, &["--pretend", "app-misc/top"]);
    assert_eq!(list, ["app-misc/e-1", "app-misc/d-1", "app-misc/top-1"]);
}
