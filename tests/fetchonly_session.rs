use std::fs;
use std::path::Path;

use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::manifest::checksum_str;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

#[derive(Default)]
struct OkSpawner;

impl PhaseSpawner for OkSpawner {
    fn run_phase(
        &mut self,
        phase: Phase,
        _env: &std::collections::BTreeMap<String, String>,
    ) -> PhaseOutcome {
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

fn fetch_fixture(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    let mirror = root.join("mirror");
    let dist = b"hello distfile\n";
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &mirror.join("hello-1.tar.gz"),
        std::str::from_utf8(dist).unwrap(),
    );
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        &format!(
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nSRC_URI=\"file://{}\"\n",
            mirror.join("hello-1.tar.gz").display()
        ),
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/hello-1"),
        &format!(
            "EAPI=7\nSLOT=0\nKEYWORDS=amd64\nSRC_URI=file://{}\n",
            mirror.join("hello-1.tar.gz").display()
        ),
    );
    write(
        &repo.join("app-misc/hello/Manifest"),
        &format!(
            "DIST hello-1.tar.gz {} BLAKE2B {} SHA512 {}\n",
            dist.len(),
            checksum_str(dist, "BLAKE2B").unwrap(),
            checksum_str(dist, "SHA512").unwrap()
        ),
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
}

#[test]
fn fetchonly_fetches_distfiles_without_building_or_merging() {
    let dir = tempfile::tempdir().unwrap();
    fetch_fixture(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(["--fetchonly", "app-misc/hello"]).unwrap();

    let report = session.dispatch(&request);

    assert!(
        report.contains(">>> Fetched app-misc/hello-1."),
        "report: {report}"
    );
    assert!(
        dir.path()
            .join("var/cache/distfiles/hello-1.tar.gz")
            .exists()
    );
    assert!(!dir.path().join("usr/bin/hello").exists());
    assert!(!dir.path().join("var/lib/portage/world").exists());
}

#[test]
fn fetch_all_uri_uses_fetch_mode_instead_of_reporting_unwired() {
    let dir = tempfile::tempdir().unwrap();
    fetch_fixture(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(["--fetch-all-uri", "app-misc/hello"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(report.contains("package(s) fetched"), "report: {report}");
    assert!(
        dir.path()
            .join("var/cache/distfiles/hello-1.tar.gz")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn nodeps_merge_ignores_declared_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/leaf/leaf-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"app-misc/dep\"\n",
    );
    write(
        &repo.join("app-misc/dep/dep-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/leaf-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\nRDEPEND=app-misc/dep\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/dep-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    let image = root.join("image");
    write(&image.join("usr/bin/leaf"), "leaf\n");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--nodeps", "app-misc/leaf"]).unwrap();
    let mut spawner = OkSpawner;
    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/leaf-1"]);
    assert!(root.join("var/db/pkg/app-misc/leaf-1").exists());
    assert!(!root.join("var/db/pkg/app-misc/dep-1").exists());
}
