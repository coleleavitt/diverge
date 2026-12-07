use std::fs;

use diverge::executor::{ConfigProtect, ContentEntry, MergeTransaction};

#[test]
fn identical_protected_file_does_not_create_a_cfg_update() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/app.conf"), b"same\n");
    write(&image.path().join("etc/app.conf"), b"same\n");
    let protect = ConfigProtect::new(&["/etc"], &[]);

    let result = MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert!(!root.path().join("etc/._cfg0000_app.conf").exists());
    assert!(result.contents.contains(&ContentEntry::File {
        path: "etc/app.conf".to_string(),
        protected: false,
    }));
}

#[test]
fn matching_pending_config_update_is_reused() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/app.conf"), b"local\n");
    write(
        &root.path().join("etc/._cfg0000_app.conf"),
        b"new version\n",
    );
    write(&image.path().join("etc/app.conf"), b"new version\n");
    let protect = ConfigProtect::new(&["/etc"], &[]);

    let result = MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert!(!root.path().join("etc/._cfg0001_app.conf").exists());
    assert_eq!(
        fs::read(root.path().join("etc/app.conf")).unwrap(),
        b"local\n"
    );
    // CONTENTS names the config itself (dblink), not the reused ._cfg file.
    assert!(result.contents.iter().any(|entry| matches!(
        entry,
        ContentEntry::RecordedFile { path, .. } if path == "etc/app.conf"
    )));
}

#[test]
fn protect_if_modified_overwrites_an_unchanged_installed_config() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/app.conf"), b"installed\n");
    write(&image.path().join("etc/app.conf"), b"new version\n");
    let protect = ConfigProtect::new(&["/etc"], &[]);
    let baseline = [ContentEntry::RecordedFile {
        path: "etc/app.conf".to_string(),
        digest: diverge::manifest::checksum_str(b"installed\n", "MD5").unwrap(),
        mtime: 0,
    }];

    MergeTransaction::new(image.path(), root.path(), &protect)
        .with_config_protect_if_modified(&baseline)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("etc/app.conf")).unwrap(),
        b"new version\n"
    );
    assert!(!root.path().join("etc/._cfg0000_app.conf").exists());
}

#[test]
fn protect_if_modified_keeps_an_administrator_modified_config() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/app.conf"), b"local edit\n");
    write(&image.path().join("etc/app.conf"), b"new version\n");
    let protect = ConfigProtect::new(&["/etc"], &[]);
    let baseline = [ContentEntry::RecordedFile {
        path: "etc/app.conf".to_string(),
        digest: diverge::manifest::checksum_str(b"installed\n", "MD5").unwrap(),
        mtime: 0,
    }];

    MergeTransaction::new(image.path(), root.path(), &protect)
        .with_config_protect_if_modified(&baseline)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("etc/app.conf")).unwrap(),
        b"local edit\n"
    );
    assert_eq!(
        fs::read(root.path().join("etc/._cfg0000_app.conf")).unwrap(),
        b"new version\n"
    );
}

#[cfg(unix)]
#[test]
fn changed_protected_symlink_is_written_as_a_cfg_update() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("etc")).unwrap();
    fs::create_dir_all(image.path().join("etc")).unwrap();
    symlink("local-target", root.path().join("etc/service")).unwrap();
    symlink("package-target", image.path().join("etc/service")).unwrap();
    let protect = ConfigProtect::new(&["/etc"], &[]);

    let result = MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert_eq!(
        fs::read_link(root.path().join("etc/service")).unwrap(),
        std::path::Path::new("local-target")
    );
    assert_eq!(
        fs::read_link(root.path().join("etc/._cfg0000_service")).unwrap(),
        std::path::Path::new("package-target")
    );
    assert!(result.contents.contains(&ContentEntry::Symlink {
        path: "etc/._cfg0000_service".to_string(),
        target: "package-target".to_string(),
    }));
}

fn write(path: &std::path::Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}
