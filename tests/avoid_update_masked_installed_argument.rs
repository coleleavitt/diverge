//! Portage `depgraph._wrapped_select_pkg_highest_available_imp`
//! (_emerge/depgraph.py:8503-8508, the `avoid_update` branch): without
//! --update, an argument (selected with `parent=None`) keeps its installed
//! package only when `_pkg_visibility_check` passes for it. A package.mask'ed
//! installed package falls through to `portage.best(visible_matches)`
//! (:8518-8536), the visible ebuild, even a lower version; when no ebuild
//! matches, `matched_packages` holds only the installed package and it is
//! kept.

use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn tree(root: &Path, ebuilds: &[&str], package_mask: &str) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for cpv in ebuilds {
        write(
            &repo.join(format!("{cpv}.ebuild")),
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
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
    // The user package.mask applies on top of a profile.
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    write(&root.join("etc/portage/package.mask"), package_mask);
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/leaf-2",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            keywords: vec!["amd64".to_string()],
            repo: Some("gentoo".to_string()),
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();
}

fn mergelist(ebuilds: &[&str], package_mask: &str, args: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), ebuilds, package_mask);
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(args.iter().copied()).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome.mergelist
}

const EBUILDS: [&str; 2] = ["app-misc/leaf/leaf-1", "app-misc/leaf/leaf-2"];

#[test]
fn masked_installed_argument_gives_way_to_visible_ebuild() {
    assert_eq!(
        mergelist(
            &EBUILDS,
            "=app-misc/leaf-2\n",
            &["--pretend", "--noreplace", "app-misc/leaf"]
        ),
        vec!["app-misc/leaf-1"]
    );
}

#[test]
fn visible_installed_argument_is_kept() {
    assert!(mergelist(&EBUILDS, "", &["--pretend", "--noreplace", "app-misc/leaf"]).is_empty());
}

#[test]
fn masked_installed_argument_without_visible_ebuild_is_kept() {
    assert!(
        mergelist(
            &["app-misc/leaf/leaf-2"],
            "=app-misc/leaf-2\n",
            &["--pretend", "--noreplace", "app-misc/leaf"]
        )
        .is_empty()
    );
}

#[test]
fn update_also_replaces_masked_installed_argument() {
    assert_eq!(
        mergelist(
            &EBUILDS,
            "=app-misc/leaf-2\n",
            &["--pretend", "--update", "app-misc/leaf"]
        ),
        vec!["app-misc/leaf-1"]
    );
}
