//! Same-slot package replacement during a world update.
//!
//! Reference: `research/portage/lib/portage/dbapi/vartree.py::dblink.merge`.

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::ContentEntry;
use diverge::session::Session;

fn metadata(slot: &str) -> PackageMetadata {
    PackageMetadata {
        slot: Some(slot.into()),
        eapi: Some("8".into()),
        keywords: vec!["amd64".into()],
        ..Default::default()
    }
}

#[test]
fn installing_new_same_slot_version_retires_old_vdb_and_obsolete_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("usr/bin")).expect("bin");
    std::fs::create_dir_all(root.join("usr/share/fixture")).expect("share");
    std::fs::write(root.join("usr/bin/fixture"), "old").expect("old shared");
    std::fs::write(root.join("usr/share/fixture/obsolete"), "old").expect("old obsolete");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "dev-libs/fixture-1",
        &metadata("0"),
        &[
            ContentEntry::File {
                path: "usr/bin/fixture".into(),
                protected: false,
            },
            ContentEntry::File {
                path: "usr/share/fixture/obsolete".into(),
                protected: false,
            },
        ],
    )
    .expect("old vdb");

    let image = root.join("image");
    std::fs::create_dir_all(image.join("usr/bin")).expect("image bin");
    std::fs::write(image.join("usr/bin/fixture"), "new").expect("new image");
    let mut available = PackageDb::new();
    available.insert("dev-libs/fixture-2", metadata("0"));
    let mut installed = PackageDb::new();
    installed.insert("dev-libs/fixture-1", metadata("0"));
    let session = Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: Default::default(),
        available,
        installed,
        profile: None,
        repos: Vec::new(),
    };

    session
        .install_image("dev-libs/fixture-2", &image, false)
        .expect("upgrade");

    assert_eq!(
        std::fs::read_to_string(root.join("usr/bin/fixture")).expect("installed shared"),
        "new"
    );
    assert!(!root.join("usr/share/fixture/obsolete").exists());
    assert!(!root.join("var/db/pkg/dev-libs/fixture-1").exists());
    assert!(root.join("var/db/pkg/dev-libs/fixture-2").exists());
}

#[test]
fn install_rejects_a_path_owned_by_another_package() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("usr/bin")).expect("bin");
    std::fs::write(root.join("usr/bin/shared"), "owner").expect("owned file");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "dev-libs/owner-1",
        &metadata("0"),
        &[ContentEntry::File {
            path: "usr/bin/shared".into(),
            protected: false,
        }],
    )
    .expect("owner vdb");
    let image = root.join("image");
    std::fs::create_dir_all(image.join("usr/bin")).expect("image bin");
    std::fs::write(image.join("usr/bin/shared"), "intruder").expect("image file");

    let mut available = PackageDb::new();
    available.insert("app-misc/intruder-1", metadata("0"));
    let mut installed = PackageDb::new();
    installed.insert("dev-libs/owner-1", metadata("0"));
    let session = Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: Default::default(),
        available,
        installed,
        profile: None,
        repos: Vec::new(),
    };

    let error = session
        .install_image("app-misc/intruder-1", &image, false)
        .expect_err("collision must fail");

    assert!(error.to_string().contains("collision"), "{error}");
    assert_eq!(
        std::fs::read_to_string(root.join("usr/bin/shared")).expect("owned file remains"),
        "owner"
    );
    assert!(!root.join("var/db/pkg/app-misc/intruder-1").exists());
}
