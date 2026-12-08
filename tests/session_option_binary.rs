use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::Session;

#[derive(Default)]
struct RecordingSpawner {
    compiled: Vec<String>,
}

impl PhaseSpawner for RecordingSpawner {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        if phase == Phase::SrcCompile {
            self.compiled.push(format!(
                "{}/{}",
                env.get("CATEGORY").unwrap(),
                env.get("PF").unwrap()
            ));
        }
        PhaseOutcome {
            phase,
            success: true,
            message: None,
        }
    }
}

fn metadata() -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".to_string()),
        repo: Some("gentoo".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    }
}

fn base_session(root: &Path) -> Session {
    let mut available = PackageDb::new();
    available.insert("app-misc/one-1", metadata());
    available.insert("app-misc/two-1", metadata());
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    }
}

fn images(root: &Path) -> HashMap<String, PathBuf> {
    let mut images = HashMap::new();
    for cpv in ["app-misc/one-1", "app-misc/two-1"] {
        let image = root.join("images").join(cpv);
        let name = cpv.split('/').next_back().unwrap();
        write(&image.join("usr/bin").join(name), cpv);
        images.insert(cpv.to_string(), image);
    }
    images
}

fn emit_binary_packages(session: &Session, images: &HashMap<String, PathBuf>) {
    for cpv in ["app-misc/one-1", "app-misc/two-1"] {
        let request = diverge::parse(["--buildpkgonly", &format!("={cpv}")]).unwrap();
        let mut spawner = RecordingSpawner::default();
        let report = session
            .merge_action(&request, &mut spawner, |selected| {
                images.get(selected).cloned()
            })
            .unwrap();
        assert_eq!(report.packaged, [cpv]);
    }
}

#[test]
fn buildpkg_exclude_skips_only_matching_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let session = base_session(root.path());
    let images = images(root.path());
    let request = diverge::parse([
        "--buildpkg",
        "--buildpkg-exclude=app-misc/two",
        "app-misc/one",
        "app-misc/two",
    ])
    .unwrap();
    let mut spawner = RecordingSpawner::default();

    let report = session
        .merge_action(&request, &mut spawner, |cpv| images.get(cpv).cloned())
        .unwrap();

    assert_eq!(report.merged.len(), 2);
    assert_eq!(report.packaged, ["app-misc/one-1"]);
    assert!(
        root.path()
            .join("var/cache/binpkgs/app-misc/one-1.gpkg.tar")
            .is_file()
    );
    assert!(
        !root
            .path()
            .join("var/cache/binpkgs/app-misc/two-1.gpkg.tar")
            .exists()
    );
}

#[test]
fn usepkg_include_and_exclude_select_local_binaries_per_package() {
    let root = tempfile::tempdir().unwrap();
    let session = base_session(root.path());
    let images = images(root.path());
    emit_binary_packages(&session, &images);
    let request = diverge::parse([
        "--usepkg",
        "--usepkg-include=app-misc/o*",
        "--usepkg-exclude=app-misc/two",
        "app-misc/one",
        "app-misc/two",
    ])
    .unwrap();
    let mut spawner = RecordingSpawner::default();

    let report = session
        .merge_action(&request, &mut spawner, |cpv| images.get(cpv).cloned())
        .unwrap();

    assert_eq!(report.merged.len(), 2);
    assert_eq!(spawner.compiled, ["app-misc/two-1"]);
}

#[test]
fn usepkgonly_fails_when_a_matching_binary_is_filtered_out() {
    let root = tempfile::tempdir().unwrap();
    let session = base_session(root.path());
    let images = images(root.path());
    emit_binary_packages(&session, &images);
    let request = diverge::parse([
        "--usepkgonly",
        "--usepkg-exclude=app-misc/two",
        "app-misc/two",
    ])
    .unwrap();
    let mut spawner = RecordingSpawner::default();

    let error = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap_err();

    assert!(error.to_string().contains("no binary package"), "{error}");
}

#[test]
fn getbinpkg_filters_gate_remote_fetch_without_disabling_source_fallback() {
    let root = tempfile::tempdir().unwrap();
    let mut emitter = base_session(root.path());
    emitter
        .variables
        .insert("PKGDIR".to_string(), "/remote-binhost".to_string());
    let images = images(root.path());
    emit_binary_packages(&emitter, &images);

    let mut session = base_session(root.path());
    session
        .variables
        .insert("PKGDIR".to_string(), "/local-binpkgs".to_string());
    session.variables.insert(
        "PORTAGE_BINHOST".to_string(),
        format!("file://{}", root.path().join("remote-binhost").display()),
    );
    let request = diverge::parse([
        "--getbinpkg=y",
        "--getbinpkg-include=app-misc/one",
        "--getbinpkg-exclude=app-misc/two",
        "app-misc/one",
        "app-misc/two",
    ])
    .unwrap();
    let mut spawner = RecordingSpawner::default();

    let report = session
        .merge_action(&request, &mut spawner, |cpv| images.get(cpv).cloned())
        .unwrap();

    assert_eq!(report.merged.len(), 2);
    assert_eq!(spawner.compiled, ["app-misc/two-1"]);
    assert!(
        root.path()
            .join("local-binpkgs/app-misc/one-1.gpkg.tar")
            .is_file()
    );
    assert!(
        !root
            .path()
            .join("local-binpkgs/app-misc/two-1.gpkg.tar")
            .exists()
    );
}

#[test]
fn usepkg_exclude_live_uses_properties_and_falls_back_to_source() {
    let root = tempfile::tempdir().unwrap();
    let mut session = base_session(root.path());
    session
        .variables
        .insert("ACCEPT_PROPERTIES".to_string(), "*".to_string());
    let mut live = metadata();
    live.deps
        .insert("PROPERTIES".to_string(), "interactive live".to_string());
    session.available.insert("app-misc/one-1", live);
    let images = images(root.path());
    emit_binary_packages(&session, &images);
    let request = diverge::parse(["--usepkg", "--usepkg-exclude-live=y", "app-misc/one"]).unwrap();
    let mut spawner = RecordingSpawner::default();

    let report = session
        .merge_action(&request, &mut spawner, |cpv| images.get(cpv).cloned())
        .unwrap();

    assert_eq!(report.merged, ["app-misc/one-1"]);
    assert_eq!(spawner.compiled, ["app-misc/one-1"]);
}

#[test]
fn usepkgonly_exclude_live_fails_instead_of_using_the_binary() {
    let root = tempfile::tempdir().unwrap();
    let mut session = base_session(root.path());
    session
        .variables
        .insert("ACCEPT_PROPERTIES".to_string(), "*".to_string());
    let mut live = metadata();
    live.deps
        .insert("PROPERTIES".to_string(), "live".to_string());
    session.available.insert("app-misc/one-1", live);
    let images = images(root.path());
    emit_binary_packages(&session, &images);
    let request =
        diverge::parse(["--usepkgonly", "--usepkg-exclude-live=y", "app-misc/one"]).unwrap();
    let mut spawner = RecordingSpawner::default();

    let error = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap_err();

    assert!(error.to_string().contains("no binary package"), "{error}");
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}
