use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::gpkg::Gpkg;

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
            phase,
            success: true,
            message: None,
        }
    }
}

#[derive(Default)]
struct FailingSpawner;

impl PhaseSpawner for FailingSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        let success = matches!(phase, Phase::PkgPreinst | Phase::PkgPostinst);
        PhaseOutcome {
            phase,
            success,
            message: if success {
                None
            } else {
                Some("build phase should not run".to_string())
            },
        }
    }
}

fn buildpkg_fixture(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"foo\"\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/hello-1"),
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
}

fn package_path(root: &Path) -> std::path::PathBuf {
    root.join("var/cache/binpkgs/app-misc/hello-1.gpkg.tar")
}

#[test]
fn buildpkg_writes_binary_package_and_merges() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    buildpkg_fixture(root);
    let image = root.join("image");
    write(&image.join("usr/bin/hello"), "hello\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--buildpkg", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;

    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/hello-1"]);
    assert_eq!(report.packaged, vec!["app-misc/hello-1"]);
    assert!(root.join("usr/bin/hello").exists());
    let decoded = Gpkg::decode(&fs::read(package_path(root)).unwrap()).unwrap();
    assert_eq!(
        decoded.metadata_str("CPV").as_deref(),
        Some("app-misc/hello-1")
    );
    assert!(
        decoded
            .image
            .windows(b"usr/bin/hello".len())
            .any(|w| w == b"usr/bin/hello")
    );
}

#[test]
fn buildpkgonly_writes_binary_package_without_merge_or_world_update() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    buildpkg_fixture(root);
    let image = root.join("image");
    write(&image.join("usr/bin/hello"), "hello\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--buildpkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;

    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert!(report.merged.is_empty());
    assert_eq!(report.packaged, vec!["app-misc/hello-1"]);
    assert!(!root.join("usr/bin/hello").exists());
    assert!(!root.join("var/lib/portage/world").exists());
    let decoded = Gpkg::decode(&fs::read(package_path(root)).unwrap()).unwrap();
    assert_eq!(decoded.metadata_str("USE").as_deref(), Some("foo"));
}

#[test]
fn usepkg_merges_from_existing_binary_without_running_build_phases() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    buildpkg_fixture(root);
    let image = root.join("image");
    write(&image.join("usr/bin/hello"), "hello\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--buildpkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;
    session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--usepkg", "app-misc/hello"]).unwrap();
    let mut failing = FailingSpawner;
    let report = session
        .merge_action(&request, &mut failing, |_| None)
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/hello-1"]);
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/hello")).unwrap(),
        "hello\n"
    );
    assert!(root.join("var/lib/portage/world").exists());
}

#[test]
fn getbinpkg_merges_from_existing_binary_without_reporting_unwired() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    buildpkg_fixture(root);
    let image = root.join("image");
    write(&image.join("usr/bin/hello"), "hello\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--buildpkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;
    session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--getbinpkg=y", "app-misc/hello"]).unwrap();
    let mut failing = FailingSpawner;
    let report = session
        .merge_action(&request, &mut failing, |_| None)
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/hello-1"]);
    assert!(report.failed.is_none(), "report: {report:?}");
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/hello")).unwrap(),
        "hello\n"
    );
}

#[test]
fn getbinpkg_fetchonly_is_not_reported_as_unwired() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    buildpkg_fixture(root);
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--getbinpkg=y", "app-misc/hello"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
}

#[test]
fn getbinpkg_without_existing_binary_falls_back_to_source_merge() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    buildpkg_fixture(root);
    let image = root.join("image");
    write(&image.join("usr/bin/hello"), "hello\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--getbinpkg=y", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;

    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/hello-1"]);
    assert!(root.join("usr/bin/hello").exists());
}

#[test]
fn usepkgonly_fails_when_binary_package_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    buildpkg_fixture(root);
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--usepkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;

    let err = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap_err();

    assert!(
        format!("{err}").contains("no binary package"),
        "error: {err}"
    );
    assert!(!root.join("usr/bin/hello").exists());
}
