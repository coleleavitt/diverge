//! Session wiring for resolver visibility and USE policy.
//!
//! Reference: `research/portage/lib/portage/package/ebuild/config.py`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::phase::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::profile::StackedProfile;
use diverge::session::Session;

#[derive(Default)]
struct UseRecordingFailure {
    use_values: Vec<String>,
}

impl PhaseSpawner for UseRecordingFailure {
    fn run_phase(&mut self, phase: Phase, environment: &BTreeMap<String, String>) -> PhaseOutcome {
        self.use_values
            .push(environment.get("USE").cloned().unwrap_or_default());
        PhaseOutcome {
            phase,
            success: false,
            message: Some("stop after observing USE".to_string()),
        }
    }
}

fn package() -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".into()),
        eapi: Some("9".into()),
        keywords: vec!["amd64".into()],
        ..Default::default()
    }
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

#[test]
fn session_wires_visibility_and_use_policy_into_resolution() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut selected = package();
    selected.iuse = vec!["video_cards_intel".into(), "forced".into(), "masked".into()];
    selected.deps.extend([
        ("CHOST".into(), "x86_64-pc-linux-gnu".into()),
        ("LICENSE".into(), "BSD".into()),
        ("PROPERTIES".into(), "interactive".into()),
        ("RESTRICT".into(), "mirror".into()),
        (
            "RDEPEND".into(),
            "video_cards_intel? ( dev-libs/video ) forced? ( dev-libs/force ) masked? ( dev-libs/masked )"
                .into(),
        ),
    ]);
    let mut available = PackageDb::new();
    available.insert("app-misc/selected-1", selected);
    available.insert("dev-libs/video-1", package());
    available.insert("dev-libs/force-1", package());
    available.insert("dev-libs/masked-1", package());
    let session = Session {
        config_root: dir.path().to_path_buf(),
        eroot: dir.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [
            ("ARCH", "amd64"),
            ("CHOST", "x86_64-pc-linux-gnu"),
            ("ACCEPT_LICENSE", "BSD"),
            ("ACCEPT_PROPERTIES", "interactive"),
            ("ACCEPT_RESTRICT", "mirror"),
            ("USE_EXPAND", "VIDEO_CARDS"),
            ("VIDEO_CARDS", "intel"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect(),
        available,
        installed: PackageDb::new(),
        profile: Some(StackedProfile {
            package_mask: vec!["app-misc/selected".into()],
            package_unmask: vec!["app-misc/selected".into()],
            use_force: vec!["forced".into()],
            use_mask: vec!["masked".into()],
            ..Default::default()
        }),
        repos: Vec::new(),
    };
    let request = EmergeRequest::parse(["app-misc/selected"]).expect("request");

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert!(outcome.mergelist.contains(&"dev-libs/video-1".into()));
    assert!(outcome.mergelist.contains(&"dev-libs/force-1".into()));
    assert!(!outcome.mergelist.contains(&"dev-libs/masked-1".into()));
}

#[test]
fn session_global_use_disables_override_iuse_defaults() {
    let dir = tempfile::tempdir().expect("tempdir");
    let metadata = PackageMetadata {
        iuse: vec!["telemetry".into()],
        use_enabled: vec!["telemetry".into()],
        ..package()
    };
    let session = Session {
        config_root: dir.path().to_path_buf(),
        eroot: dir.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("USE".to_string(), "-telemetry".to_string())]
            .into_iter()
            .collect(),
        available: PackageDb::new(),
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };

    let params = session.resolve_params(&EmergeRequest::parse(["app-misc/demo"]).unwrap());

    assert!(!params.effective_use(&metadata).contains("telemetry"));
}

#[test]
fn merge_build_receives_package_specific_use() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile_dir = dir.path().join("profile");
    write(&profile_dir.join("make.defaults"), "ARCH=amd64\n");
    write(
        &dir.path().join("etc/portage/package.use"),
        "app-misc/demo feature\n",
    );
    let profile = StackedProfile::from_dir(&profile_dir)
        .unwrap()
        .with_user_config(dir.path().join("etc/portage"))
        .unwrap();
    let mut metadata = package();
    metadata.iuse = vec!["feature".to_string()];
    let mut available = PackageDb::new();
    available.insert("app-misc/demo-1", metadata);
    let session = Session {
        config_root: dir.path().to_path_buf(),
        eroot: dir.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed: PackageDb::new(),
        profile: Some(profile),
        repos: Vec::new(),
    };
    let request = EmergeRequest::parse(["app-misc/demo"]).unwrap();
    let mut spawner = UseRecordingFailure::default();

    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(report.failed.as_deref(), Some("app-misc/demo-1"));
    assert_eq!(spawner.use_values, ["feature"]);
}

#[test]
fn session_loads_license_groups_from_repository_profile_roots() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("var/db/repos/gentoo");
    write(&repository.join("profiles/repo_name"), "gentoo\n");
    write(
        &repository.join("profiles/license_groups"),
        "FREE MIT BSD\n",
    );
    write(
        &root.path().join("etc/portage/make.profile/make.defaults"),
        "ARCH=amd64\n",
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        "ACCEPT_LICENSE=@FREE\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = gentoo\n[gentoo]\nlocation = {}\n",
            repository.display()
        ),
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    let request = EmergeRequest::parse(["app-misc/example"]).unwrap();
    let params = session.resolve_params(&request);

    assert_eq!(
        params
            .profile_policy
            .expand_license_tokens(["@FREE"])
            .unwrap(),
        ["BSD", "MIT"]
    );
}

#[test]
fn session_keeps_valid_candidates_when_one_ebuild_metadata_fails() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repo");
    write(&repository.join("profiles/repo_name"), "test_repo\n");
    write(
        &repository.join("app-misc/good/good-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &repository.join("app-misc/bad/bad-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\npython forbidden\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = test_repo\n[test_repo]\nlocation = {}\n",
            repository.display()
        ),
    );

    let session = Session::load(root.path(), root.path()).unwrap();

    assert!(session.available.metadata("app-misc/good-1").is_some());
    assert!(session.available.metadata("app-misc/bad-1").is_none());
}

#[test]
fn parallel_repository_loading_preserves_configured_priority() {
    let root = tempfile::tempdir().unwrap();
    let low = root.path().join("low");
    let high = root.path().join("high");
    for (repository, name, description) in [
        (&low, "low", "low priority"),
        (&high, "high", "high priority"),
    ] {
        write(&repository.join("profiles/repo_name"), &format!("{name}\n"));
        write(
            &repository.join("app-misc/demo/demo-1.ebuild"),
            &format!("EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDESCRIPTION=\"{description}\"\n"),
        );
    }
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!(
            "[low]\nlocation = {}\npriority = 0\n[high]\nlocation = {}\npriority = 10\n",
            low.display(),
            high.display()
        ),
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    let selected = session.available.metadata("app-misc/demo-1").unwrap();

    assert_eq!(selected.repo.as_deref(), Some("high"));
    assert_eq!(selected.raw("DESCRIPTION"), Some("high priority"));
}

/// A session whose profile defines `@EULA` and `@FREE`, with one ebuild per
/// license kind, and `ACCEPT_LICENSE` stacked from the given profile and
/// make.conf values.
fn license_session(profile_accept: Option<&str>, conf_accept: Option<&str>) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut available = PackageDb::new();
    for (cpv, license) in [("app-misc/free-1", "MIT"), ("app-misc/eula-1", "ms-eula")] {
        let mut metadata = package();
        metadata.deps.insert("LICENSE".into(), license.into());
        available.insert(cpv, metadata);
    }
    let mut variables: std::collections::HashMap<String, String> =
        [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect();
    if let Some(value) = conf_accept {
        variables.insert("ACCEPT_LICENSE".into(), value.into());
    }
    let mut profile = StackedProfile {
        license_groups: [
            (
                "EULA".to_string(),
                ["ms-eula".to_string()].into_iter().collect(),
            ),
            (
                "FREE".to_string(),
                ["MIT".to_string()].into_iter().collect(),
            ),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    if let Some(value) = profile_accept {
        profile
            .variables
            .insert("ACCEPT_LICENSE".into(), value.into());
    }
    Session {
        config_root: dir.path().to_path_buf(),
        eroot: dir.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        calling_environment: Default::default(),
        variables,
        available,
        installed: PackageDb::new(),
        profile: Some(profile),
        repos: Vec::new(),
    }
}

fn resolves(session: &Session, atom: &str) -> bool {
    let request = EmergeRequest::parse([atom]).expect("request");
    session.resolve(&request).is_success()
}

/// config.py:2724-2731: ACCEPT_LICENSE set nowhere is "* -@EULA", so a
/// package under any license outside @EULA is visible.
#[test]
fn unset_accept_license_accepts_everything_but_eula() {
    let session = license_session(None, None);
    let params = session.resolve_params(&EmergeRequest::parse(["app-misc/free"]).unwrap());
    assert_eq!(
        params.accept_license.as_deref(),
        Some(&["*".to_string(), "-@EULA".to_string()][..])
    );
    assert!(resolves(&session, "app-misc/free"));
    assert!(!resolves(&session, "app-misc/eula"));
}

/// ACCEPT_LICENSE is a lazily evaluated incremental: prune_incremental
/// (_config/helper.py:51-70) keeps the tokens after the last `*`/`-*`,
/// negative ones included, so `* -@EULA` still refuses @EULA licenses.
#[test]
fn accept_license_keeps_negative_tokens_after_the_last_wildcard() {
    let session = license_session(Some("-* @FREE"), Some("* -@EULA"));
    let params = session.resolve_params(&EmergeRequest::parse(["app-misc/free"]).unwrap());
    assert_eq!(
        params.accept_license.as_deref(),
        Some(&["*".to_string(), "-@EULA".to_string()][..])
    );
    assert!(resolves(&session, "app-misc/free"));
    assert!(!resolves(&session, "app-misc/eula"));

    let session = license_session(Some("-* @FREE"), Some("-* @EULA"));
    assert!(!resolves(&session, "app-misc/free"));
    assert!(resolves(&session, "app-misc/eula"));
}

/// A value that prunes to nothing falls back to the default as well
/// (`" ".join(mysplit) or "* -@EULA"`), but a trailing `-*` is kept and
/// accepts nothing.
#[test]
fn accept_license_trailing_clear_accepts_nothing() {
    let session = license_session(None, Some("@FREE -*"));
    let params = session.resolve_params(&EmergeRequest::parse(["app-misc/free"]).unwrap());
    assert_eq!(
        params.accept_license.as_deref(),
        Some(&["-*".to_string()][..])
    );
    assert!(!resolves(&session, "app-misc/free"));
}
