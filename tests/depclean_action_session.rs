//! Real `emerge --depclean` action behavior.
//!
//! Reference: `research/portage/lib/_emerge/actions.py::action_depclean`.

use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::PackageMetadata;
use diverge::executor::ContentEntry;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, contents).expect("write fixture");
}

fn record(root: &Path, cpv: &str, installed_path: &str) {
    write(&root.join(installed_path), cpv);
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some("0".into()),
            eapi: Some("8".into()),
            ..Default::default()
        },
        &[ContentEntry::File {
            path: installed_path.to_string(),
            protected: false,
        }],
    )
    .expect("record install");
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(&root.join("etc/portage/make.conf"), "ARCH=\"amd64\"\n");
    record(root, "dev-libs/keep-1", "usr/lib/libkeep.so");
    record(root, "dev-libs/orphan-1", "usr/lib/liborphan.so");
    write(&root.join("var/lib/portage/world"), "dev-libs/keep\n");
    dir
}

#[test]
fn depclean_without_pretend_unmerges_unreferenced_packages() {
    let dir = fixture();
    let root = dir.path();

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--depclean"]).expect("request");
    let report = session.dispatch(&request);

    assert!(
        report.contains(">>> Unmerging dev-libs/orphan-1"),
        "{report}"
    );
    assert!(!root.join("usr/lib/liborphan.so").exists());
    assert!(!root.join("var/db/pkg/dev-libs/orphan-1").exists());
    assert!(root.join("usr/lib/libkeep.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/keep-1").exists());
}

#[test]
fn depclean_pretend_only_reports_removals() {
    let dir = fixture();
    let root = dir.path();

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--depclean", "--pretend"]).expect("request");
    let report = session.dispatch(&request);

    assert!(
        report.contains("packages that would be unmerged"),
        "{report}"
    );
    assert!(report.contains("dev-libs/orphan-1"), "{report}");
    assert!(root.join("usr/lib/liborphan.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/orphan-1").exists());
}

#[test]
fn depclean_aborts_without_removing_packages_for_malformed_dependency_expression() {
    let dir = fixture();
    let root = dir.path();
    write(
        &root.join("var/db/pkg/dev-libs/orphan-1/RDEPEND"),
        "|| ( dev-libs/keep\n",
    );

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--depclean"]).expect("request");
    let report = session.dispatch(&request);

    assert!(
        report.contains("invalid RDEPEND metadata for dev-libs/orphan-1"),
        "{report}"
    );
    assert!(!report.contains(">>> Unmerging"), "{report}");
    assert!(root.join("usr/lib/libkeep.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/keep-1").exists());
    assert!(root.join("usr/lib/liborphan.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/orphan-1").exists());
}

#[test]
fn depclean_aborts_without_removing_packages_for_malformed_dependency_atom() {
    let dir = fixture();
    let root = dir.path();
    write(
        &root.join("var/db/pkg/dev-libs/keep-1/RDEPEND"),
        "disabled? ( not-an-atom )\n",
    );

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--depclean"]).expect("request");
    let report = session.dispatch(&request);

    assert!(
        report.contains(
            "invalid dependency atom \"not-an-atom\" in RDEPEND metadata for dev-libs/keep-1"
        ),
        "{report}"
    );
    assert!(!report.contains(">>> Unmerging"), "{report}");
    assert!(root.join("usr/lib/libkeep.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/keep-1").exists());
    assert!(root.join("usr/lib/liborphan.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/orphan-1").exists());
}

#[test]
fn targeted_depclean_does_not_remove_unrelated_orphans() {
    let dir = fixture();
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request =
        EmergeRequest::parse(["--depclean", "--pretend", "dev-libs/keep"]).expect("request");

    let report = session.dispatch(&request);

    assert!(!report.contains("dev-libs/orphan-1"), "{report}");
    assert!(root.join("usr/lib/liborphan.so").exists());
}

#[test]
fn depclean_refuses_host_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session = Session {
        config_root: dir.path().to_path_buf(),
        eroot: "/".into(),
        variables: Default::default(),
        available: Default::default(),
        installed: Default::default(),
        profile: None,
        repos: Vec::new(),
    };
    let request = EmergeRequest::parse(["--depclean"]).expect("request");

    assert!(
        session
            .dispatch(&request)
            .contains("refusing to depclean ROOT=/")
    );
}
