//! Session integration for Portage's `--quickpkg-direct` handoff.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::{ContentEntry, Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::Session;

#[derive(Default)]
struct RecordingSpawner {
    phases: Vec<Phase>,
}

impl PhaseSpawner for RecordingSpawner {
    fn run_phase(&mut self, phase: Phase, _environment: &BTreeMap<String, String>) -> PhaseOutcome {
        self.phases.push(phase);
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn metadata() -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    }
}

#[test]
fn quickpkg_direct_packages_source_root_and_reuses_local_binary_flow() {
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    write(
        &source.path().join("usr/bin/demo"),
        b"source-root payload\n",
    );
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(source.path()),
        "app-misc/demo-1",
        &metadata(),
        &[ContentEntry::File {
            path: "usr/bin/demo".to_string(),
            protected: false,
        }],
    )
    .unwrap();

    let mut available = PackageDb::new();
    available.insert("app-misc/demo-1", metadata());
    let session = Session {
        config_root: target.path().to_path_buf(),
        eroot: target.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: HashMap::from([
            ("ARCH".to_string(), "amd64".to_string()),
            ("PKGDIR".to_string(), "/pkgdir".to_string()),
            ("BINPKG_FORMAT".to_string(), "xpak".to_string()),
            ("BINPKG_COMPRESS".to_string(), "none".to_string()),
        ]),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };
    let request = EmergeRequest::parse([
        "--usepkg",
        "--quickpkg-direct=y",
        &format!("--quickpkg-direct-root={}", source.path().display()),
        "app-misc/demo",
    ])
    .unwrap();
    let mut spawner = RecordingSpawner::default();

    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(report.merged, ["app-misc/demo-1"]);
    assert_eq!(
        std::fs::read(target.path().join("usr/bin/demo")).unwrap(),
        b"source-root payload\n"
    );
    assert!(target.path().join("pkgdir/Packages").is_file());
    assert!(
        !spawner.phases.iter().any(|phase| matches!(
            phase,
            Phase::SrcUnpack
                | Phase::SrcPrepare
                | Phase::SrcConfigure
                | Phase::SrcCompile
                | Phase::SrcTest
                | Phase::SrcInstall
        )),
        "quickpkg-direct unexpectedly built from source: {:?}",
        spawner.phases
    );
}

#[cfg(unix)]
#[test]
fn quickpkg_direct_rejects_a_symlinked_requested_source_root() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let requested = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    write(&outside.path().join("usr/bin/demo"), b"outside payload\n");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(outside.path()),
        "app-misc/demo-1",
        &metadata(),
        &[ContentEntry::File {
            path: "usr/bin/demo".to_string(),
            protected: false,
        }],
    )
    .unwrap();
    let source = requested.path().join("requested-source");
    symlink(outside.path(), &source).unwrap();

    let mut available = PackageDb::new();
    available.insert("app-misc/demo-1", metadata());
    let session = Session {
        config_root: target.path().to_path_buf(),
        eroot: target.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: HashMap::from([
            ("ARCH".to_string(), "amd64".to_string()),
            ("PKGDIR".to_string(), "/pkgdir".to_string()),
            ("BINPKG_FORMAT".to_string(), "xpak".to_string()),
            ("BINPKG_COMPRESS".to_string(), "none".to_string()),
        ]),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };
    let request = EmergeRequest::parse([
        "--usepkg",
        "--quickpkg-direct=y",
        &format!("--quickpkg-direct-root={}", source.display()),
        "app-misc/demo",
    ])
    .unwrap();

    let error = session
        .merge_action(&request, &mut RecordingSpawner::default(), |_| None)
        .unwrap_err();

    assert!(
        error.to_string().contains("unsafe quickpkg path"),
        "{error}"
    );
    assert!(!target.path().join("pkgdir/Packages").exists());
    assert!(!target.path().join("pkgdir/app-misc/demo-1.tbz2").exists());
}
