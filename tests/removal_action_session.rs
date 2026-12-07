//! Pretend and execution behavior for package-removal actions.
//!
//! Reference: `research/portage/lib/_emerge/actions.py::unmerge`.

use diverge::cli::EmergeRequest;
use diverge::dbapi::PackageMetadata;
use diverge::executor::ContentEntry;
use diverge::session::Session;

fn installed_fixture(cpv: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let installed_path = "usr/lib/libfixture.so";
    std::fs::create_dir_all(root.join("usr/lib")).expect("lib dir");
    std::fs::write(root.join(installed_path), cpv).expect("installed file");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some("0".into()),
            eapi: Some("8".into()),
            ..Default::default()
        },
        &[ContentEntry::File {
            path: installed_path.into(),
            protected: false,
        }],
    )
    .expect("record install");
    dir
}

#[test]
fn unmerge_pretend_reports_without_removing() {
    let dir = installed_fixture("dev-libs/fixture-1");
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request =
        EmergeRequest::parse(["--unmerge", "--pretend", "dev-libs/fixture"]).expect("request");

    let report = session.dispatch(&request);

    assert!(report.contains("dev-libs/fixture-1"), "{report}");
    assert!(root.join("usr/lib/libfixture.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/fixture-1").exists());
}

#[test]
fn clean_pretend_reports_without_removing() {
    let dir = installed_fixture("dev-libs/fixture-1");
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--clean", "--pretend"]).expect("request");

    let report = session.dispatch(&request);

    assert!(report.contains("dev-libs/fixture-1"), "{report}");
    assert!(root.join("usr/lib/libfixture.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/fixture-1").exists());
}

#[test]
fn prune_pretend_reports_without_removing_old_versions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    // Two slots: the vardb holds one package per slot, and prune keeps the
    // highest version of the cat/pn (actions.py calc_depclean).
    for (cpv, path, slot) in [
        ("dev-libs/fixture-1", "usr/lib/libfixture-1.so", "1"),
        ("dev-libs/fixture-2", "usr/lib/libfixture-2.so", "2"),
    ] {
        std::fs::create_dir_all(root.join("usr/lib")).expect("lib dir");
        std::fs::write(root.join(path), cpv).expect("installed file");
        diverge::vardb::record_install(
            &diverge::vardb::vdb_path(root),
            cpv,
            &PackageMetadata {
                slot: Some(slot.into()),
                eapi: Some("8".into()),
                ..Default::default()
            },
            &[ContentEntry::File {
                path: path.into(),
                protected: false,
            }],
        )
        .expect("record install");
    }
    // emerge aborts prune when @world is empty, so select the package.
    std::fs::create_dir_all(root.join("var/lib/portage")).expect("world dir");
    std::fs::write(root.join("var/lib/portage/world"), "dev-libs/fixture\n").expect("world");
    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--prune", "--pretend"]).expect("request");

    let report = session.dispatch(&request);

    assert!(report.contains("dev-libs/fixture-1"), "{report}");
    assert!(root.join("usr/lib/libfixture-1.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/fixture-1").exists());
    assert!(root.join("var/db/pkg/dev-libs/fixture-2").exists());
}

#[test]
fn unmerge_ask_requires_a_terminal_before_removing() {
    let dir = installed_fixture("dev-libs/fixture-1");
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request =
        EmergeRequest::parse(["--unmerge", "--ask=y", "dev-libs/fixture"]).expect("request");

    let report = session.dispatch(&request);

    assert!(report.contains("terminal"), "{report}");
    assert!(root.join("usr/lib/libfixture.so").exists());
    assert!(root.join("var/db/pkg/dev-libs/fixture-1").exists());
}
