use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::profile::StackedProfile;
use diverge::session::{RepoConfig, Session};

fn metadata(repo: &str, slot: &str, deps: &[(&str, &str)]) -> PackageMetadata {
    PackageMetadata {
        slot: Some(slot.to_string()),
        repo: Some(repo.to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        deps: deps
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<BTreeMap<_, _>>(),
        ..PackageMetadata::default()
    }
}

fn session(root: &Path, available: PackageDb, installed: PackageDb) -> Session {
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
        installed,
        profile: None,
        repos: Vec::new(),
    }
}

#[test]
fn exclude_removes_candidates_before_dependency_resolution() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert(
        "app-misc/consumer-1",
        metadata("gentoo", "0", &[("RDEPEND", "dev-libs/required")]),
    );
    available.insert("dev-libs/required-1", metadata("gentoo", "0", &[]));
    let session = session(root.path(), available, PackageDb::new());
    let request =
        EmergeRequest::parse(["--exclude=dev-libs/required", "app-misc/consumer"]).unwrap();

    let outcome = session.resolve(&request);

    assert!(outcome.error.is_some(), "outcome: {outcome:?}");
    assert!(outcome.mergelist.is_empty());
}

#[test]
fn exclude_allows_an_installed_package_to_satisfy_the_dependency() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert(
        "app-misc/consumer-1",
        metadata("gentoo", "0", &[("RDEPEND", "dev-libs/required")]),
    );
    available.insert("dev-libs/required-2", metadata("gentoo", "0", &[]));
    let mut installed = PackageDb::new();
    installed.insert("dev-libs/required-1", metadata("gentoo", "0", &[]));
    let session = session(root.path(), available, installed);
    let request =
        EmergeRequest::parse(["--exclude=dev-libs/required", "app-misc/consumer"]).unwrap();

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(outcome.mergelist, ["app-misc/consumer-1"]);
}

#[test]
fn rebuild_if_new_rev_adds_direct_installed_build_dependents() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("sys-libs/tool-1-r1", metadata("gentoo", "0", &[]));
    available.insert(
        "sys-apps/consumer-2",
        metadata("gentoo", "0", &[("DEPEND", "sys-libs/tool")]),
    );
    let mut installed = PackageDb::new();
    installed.insert("sys-libs/tool-1", metadata("gentoo", "0", &[]));
    installed.insert(
        "sys-apps/consumer-1",
        metadata("gentoo", "0", &[("DEPEND", "sys-libs/tool")]),
    );
    let session = session(root.path(), available, installed);
    let request = EmergeRequest::parse(["--rebuild-if-new-rev=y", "=sys-libs/tool-1-r1"]).unwrap();

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(
        outcome.mergelist,
        ["sys-libs/tool-1-r1", "sys-apps/consumer-2"]
    );
}

#[test]
fn rebuild_if_new_ver_ignores_revision_only_changes() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("sys-libs/tool-1-r1", metadata("gentoo", "0", &[]));
    available.insert(
        "sys-apps/consumer-2",
        metadata("gentoo", "0", &[("DEPEND", "sys-libs/tool")]),
    );
    let mut installed = PackageDb::new();
    installed.insert("sys-libs/tool-1", metadata("gentoo", "0", &[]));
    installed.insert(
        "sys-apps/consumer-1",
        metadata("gentoo", "0", &[("DEPEND", "sys-libs/tool")]),
    );
    let session = session(root.path(), available, installed);
    let request = EmergeRequest::parse(["--rebuild-if-new-ver=y", "=sys-libs/tool-1-r1"]).unwrap();

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(outcome.mergelist, ["sys-libs/tool-1-r1"]);
}

#[test]
fn rebuild_if_unbuilt_honors_parent_exclude_and_dependency_ignore() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("sys-libs/tool-2", metadata("gentoo", "0", &[]));
    available.insert(
        "sys-apps/rebuild-2",
        metadata("gentoo", "0", &[("BDEPEND", "sys-libs/tool")]),
    );
    available.insert(
        "sys-apps/excluded-2",
        metadata("gentoo", "0", &[("DEPEND", "sys-libs/tool")]),
    );
    let mut installed = PackageDb::new();
    installed.insert("sys-libs/tool-1", metadata("gentoo", "0", &[]));
    installed.insert(
        "sys-apps/rebuild-1",
        metadata("gentoo", "0", &[("BDEPEND", "sys-libs/tool")]),
    );
    installed.insert(
        "sys-apps/excluded-1",
        metadata("gentoo", "0", &[("DEPEND", "sys-libs/tool")]),
    );
    let session = session(root.path(), available, installed);
    let request = EmergeRequest::parse([
        "--rebuild-if-unbuilt=y",
        "--rebuild-exclude=sys-apps/excluded",
        "sys-libs/tool",
    ])
    .unwrap();

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(outcome.mergelist, ["sys-libs/tool-2", "sys-apps/rebuild-2"]);

    let ignored = EmergeRequest::parse([
        "--rebuild-if-unbuilt=y",
        "--rebuild-ignore=sys-libs/tool",
        "sys-libs/tool",
    ])
    .unwrap();
    assert_eq!(session.resolve(&ignored).mergelist, ["sys-libs/tool-2"]);
}

#[test]
fn disabling_new_slot_rebuilds_is_accepted() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("sys-libs/tool-1", metadata("gentoo", "0", &[]));
    let session = session(root.path(), available, PackageDb::new());
    let request = EmergeRequest::parse(["--rebuild-if-new-slot=n", "sys-libs/tool"]).unwrap();

    let output = session.dispatch(&request);

    assert!(!output.contains("not yet wired"), "{output}");
    assert!(output.contains("sys-libs/tool-1"), "{output}");
}

#[test]
fn rebuild_controls_with_binary_selection_are_accepted_in_pretend_mode() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("sys-libs/tool-1", metadata("gentoo", "0", &[]));
    let session = session(root.path(), available, PackageDb::new());
    let request = EmergeRequest::parse([
        "--pretend",
        "--usepkg",
        "--rebuild-if-unbuilt=y",
        "sys-libs/tool",
    ])
    .unwrap();

    let output = session.dispatch(&request);

    assert!(!output.contains("not yet wired"), "{output}");
    assert!(output.contains("sys-libs/tool-1"), "{output}");
}

#[test]
fn session_composes_repository_master_profile_and_user_policy() {
    let root = tempfile::tempdir().unwrap();
    let master = root.path().join("master");
    let overlay = root.path().join("overlay");
    write(&master.join("profiles/repo_name"), "master\n");
    write(&master.join("profiles/package.mask"), "app-misc/selected\n");
    write(&overlay.join("profiles/repo_name"), "overlay\n");
    write(&overlay.join("metadata/layout.conf"), "masters = master\n");
    let profile_dir = root.path().join("profile");
    write(&profile_dir.join("make.defaults"), "ARCH=amd64\n");
    write(
        &root.path().join("etc/portage/package.unmask"),
        "app-misc/selected\n",
    );
    write(
        &root.path().join("etc/portage/package.accept_keywords"),
        "app-misc/selected ~amd64\n",
    );
    write(
        &root.path().join("etc/portage/package.use"),
        "app-misc/selected feature\n",
    );
    let profile = StackedProfile::from_dir(&profile_dir)
        .unwrap()
        .with_user_config(root.path().join("etc/portage"))
        .unwrap();
    let mut selected = metadata(
        "overlay",
        "0",
        &[("RDEPEND", "feature? ( dev-libs/feature )")],
    );
    selected.keywords = vec!["~amd64".to_string()];
    selected.iuse = vec!["feature".to_string()];
    let mut available = PackageDb::new();
    available.insert("app-misc/selected-1", selected);
    available.insert("dev-libs/feature-1", metadata("overlay", "0", &[]));
    let mut session = session(root.path(), available, PackageDb::new());
    session.profile = Some(profile);
    session.repos = vec![repo("master", &master), repo("overlay", &overlay)];
    let request = EmergeRequest::parse(["app-misc/selected"]).unwrap();

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "outcome: {outcome:?}");
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/feature-1", "app-misc/selected-1"]
    );
}

fn repo(name: &str, location: &Path) -> RepoConfig {
    RepoConfig {
        name: name.to_string(),
        aliases: Vec::new(),
        masters: Vec::new(),
        location: location.to_path_buf(),
        sync_type: None,
        sync_uri: None,
        auto_sync: true,
        sync_openpgp_key_path: None,
        sync_hooks_only_on_change: false,
    }
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}
