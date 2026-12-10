use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

#[derive(Default)]
struct OkSpawner;

impl PhaseSpawner for OkSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

fn repo_with_installed_use_drift(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/leaf/leaf-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"app-misc/dep\"\n",
    );
    write(
        &repo.join("app-misc/dep/dep-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"foo\"\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/leaf-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\nRDEPEND=app-misc/dep\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/dep-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\nIUSE=foo\nUSE=foo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nUSE=\"foo\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/dep-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            iuse: vec!["foo".to_string()],
            use_enabled: Vec::new(),
            keywords: vec!["amd64".to_string()],
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();
}

#[test]
fn changed_use_deep_reinstalls_installed_dependency_with_use_drift() {
    let dir = tempfile::tempdir().unwrap();
    repo_with_installed_use_drift(dir.path());
    let images = package_images(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(["--changed-use", "--deep", "app-misc/leaf"]).unwrap();
    let mut spawner = OkSpawner;

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            Some(images.join(cpv.replace('/', "_")))
        })
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/dep-1", "app-misc/leaf-1"]);
}

#[test]
fn reinstall_changed_use_deep_reinstalls_installed_dependency_with_use_drift() {
    let dir = tempfile::tempdir().unwrap();
    repo_with_installed_use_drift(dir.path());
    let images = package_images(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(["--reinstall=changed-use", "--deep", "app-misc/leaf"]).unwrap();
    let mut spawner = OkSpawner;

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            Some(images.join(cpv.replace('/', "_")))
        })
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/dep-1", "app-misc/leaf-1"]);
}

fn package_images(root: &Path) -> std::path::PathBuf {
    let images = root.join("images");
    write(&images.join("app-misc_dep-1/usr/bin/dep-payload"), "dep\n");
    write(
        &images.join("app-misc_leaf-1/usr/bin/leaf-payload"),
        "leaf\n",
    );
    images
}
