use std::fs;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::profile::StackedProfile;
use diverge::session::Session;

fn package_with(key: &str, value: &str) -> PackageMetadata {
    let mut metadata = PackageMetadata {
        slot: Some("0".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    };
    metadata.deps.insert(key.to_string(), value.to_string());
    metadata
}

fn session(metadata: PackageMetadata) -> (tempfile::TempDir, Session) {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("app-misc/hello-1", metadata);
    let session = Session {
        config_root: root.path().to_path_buf(),
        eroot: root.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };
    (root, session)
}

#[test]
fn accept_properties_cli_value_overrides_configured_visibility() {
    let (_root, mut session) = session(package_with("PROPERTIES", "interactive"));
    session
        .variables
        .insert("ACCEPT_PROPERTIES".to_string(), "-interactive".to_string());
    let hidden = diverge::parse(["app-misc/hello"]).unwrap();
    assert!(session.resolve(&hidden).error.is_some());

    let accepted = diverge::parse(["--accept-properties=interactive", "app-misc/hello"]).unwrap();
    assert!(session.resolve(&accepted).is_success());
}

#[test]
fn accept_restrict_cli_value_overrides_configured_visibility() {
    let (_root, mut session) = session(package_with("RESTRICT", "mirror"));
    session
        .variables
        .insert("ACCEPT_RESTRICT".to_string(), "-mirror".to_string());
    let hidden = diverge::parse(["app-misc/hello"]).unwrap();
    assert!(session.resolve(&hidden).error.is_some());

    let accepted = diverge::parse(["--accept-restrict=mirror", "app-misc/hello"]).unwrap();
    assert!(session.resolve(&accepted).is_success());
}

#[test]
fn profile_chost_is_used_when_make_conf_does_not_override_it() {
    let (_root, mut session) = session(package_with("CHOST", "x86_64-pc-linux-gnu"));
    session.profile = Some(StackedProfile {
        variables: [("CHOST".to_string(), "x86_64-pc-linux-gnu".to_string())]
            .into_iter()
            .collect(),
        ..StackedProfile::default()
    });
    let request = diverge::parse(["app-misc/hello"]).unwrap();

    assert!(session.resolve(&request).is_success());
}

#[test]
fn session_load_applies_user_package_visibility_policy() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=~amd64\nLICENSE=EULA\nPROPERTIES=interactive\nRESTRICT=mirror\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/hello-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=~amd64\nLICENSE=EULA\nPROPERTIES=interactive\nRESTRICT=mirror\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nACCEPT_LICENSE=-*\nACCEPT_PROPERTIES=-*\nACCEPT_RESTRICT=-*\n",
    );
    fs::create_dir_all(root.path().join("etc/portage/make.profile")).unwrap();
    write(
        &root.path().join("etc/portage/package.accept_keywords"),
        "app-misc/hello ~amd64\n",
    );
    write(
        &root.path().join("etc/portage/package.license"),
        "app-misc/hello EULA\n",
    );
    write(
        &root.path().join("etc/portage/package.properties"),
        "app-misc/hello interactive\n",
    );
    write(
        &root.path().join("etc/portage/package.accept_restrict"),
        "app-misc/hello mirror\n",
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["app-misc/hello"]).unwrap();

    assert!(session.resolve(&request).is_success());
}

fn write(path: &std::path::Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}
