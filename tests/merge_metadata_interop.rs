#[cfg(unix)]
#[test]
fn merge_preserves_modes_for_new_directories_and_files() {
    use std::fs;
    use std::fs::{FileTimes, OpenOptions};
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, UNIX_EPOCH};

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let directory = image.path().join("opt/private/bin");
    fs::create_dir_all(&directory).unwrap();
    fs::set_permissions(
        image.path().join("opt/private"),
        fs::Permissions::from_mode(0o750),
    )
    .unwrap();
    let executable = directory.join("tool");
    fs::write(&executable, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    let source_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    OpenOptions::new()
        .write(true)
        .open(&executable)
        .unwrap()
        .set_times(FileTimes::new().set_modified(source_mtime))
        .unwrap();
    let protect = diverge::executor::ConfigProtect::new(&[], &[]);

    diverge::executor::MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert_eq!(
        fs::metadata(root.path().join("opt/private"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o750
    );
    assert_eq!(
        fs::metadata(root.path().join("opt/private/bin/tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );
    assert_eq!(
        fs::metadata(root.path().join("opt/private/bin/tool"))
            .unwrap()
            .modified()
            .unwrap(),
        source_mtime
    );
}

#[cfg(unix)]
#[test]
fn merge_preserves_source_hardlink_groups() {
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let first = image.path().join("usr/bin/tool");
    let second = image.path().join("usr/bin/tool-alias");
    fs::create_dir_all(first.parent().unwrap()).unwrap();
    fs::write(&first, b"payload").unwrap();
    fs::hard_link(&first, &second).unwrap();
    let protect = diverge::executor::ConfigProtect::new(&[], &[]);

    diverge::executor::MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    let first = fs::metadata(root.path().join("usr/bin/tool")).unwrap();
    let second = fs::metadata(root.path().join("usr/bin/tool-alias")).unwrap();
    assert_eq!((first.dev(), first.ino()), (second.dev(), second.ino()));
}

#[cfg(target_os = "linux")]
#[test]
fn merge_recreates_fifo_nodes_without_opening_them() {
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::process::Command;

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let fifo = image.path().join("run/tool/control pipe");
    fs::create_dir_all(fifo.parent().unwrap()).unwrap();
    let status = Command::new("mkfifo")
        .args(["-m", "640"])
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    let protect = diverge::executor::ConfigProtect::new(&[], &[]);

    let result = diverge::executor::MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    let installed = fs::symlink_metadata(root.path().join("run/tool/control pipe")).unwrap();
    assert!(installed.file_type().is_fifo());
    assert_eq!(installed.permissions().mode() & 0o7777, 0o640);
    assert!(
        result
            .contents
            .contains(&diverge::executor::ContentEntry::Fifo {
                path: "run/tool/control pipe".to_string(),
            })
    );
}

#[cfg(unix)]
#[test]
fn merge_rejects_socket_nodes_without_blocking() {
    use std::fs;
    use std::os::unix::net::UnixListener;

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let socket = image.path().join("run/tool/socket");
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let _listener = UnixListener::bind(&socket).unwrap();
    let protect = diverge::executor::ConfigProtect::new(&[], &[]);

    let error = diverge::executor::MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap_err();

    assert!(matches!(
        error,
        diverge::executor::MergeError::UnsupportedFileType { ref kind, .. }
            if kind == "socket"
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn merge_copies_enabled_xattrs_and_honors_fnmatch_exclusions() {
    use std::ffi::OsStr;
    use std::fs;

    use diverge::xattr::{self, SymlinkMode};

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let source = image.path().join("usr/bin/tool");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, b"payload").unwrap();
    if xattr::set(&source, "user.diverge-kept", b"kept", SymlinkMode::Follow).is_err() {
        return;
    }
    xattr::set(
        &source,
        "user.diverge-excluded",
        b"excluded",
        SymlinkMode::Follow,
    )
    .unwrap();
    let protect = diverge::executor::ConfigProtect::new(&[], &[]);

    diverge::executor::MergeTransaction::new(image.path(), root.path(), &protect)
        .with_xattrs([OsStr::new("user.*excluded")])
        .run()
        .unwrap();

    let installed = root.path().join("usr/bin/tool");
    assert_eq!(
        xattr::get(&installed, "user.diverge-kept", SymlinkMode::Follow).unwrap(),
        b"kept"
    );
    assert!(xattr::get(&installed, "user.diverge-excluded", SymlinkMode::Follow).is_err());
}

#[test]
fn regular_file_blocked_by_directory_uses_a_backup_filename() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("opt/item")).unwrap();
    std::fs::write(root.path().join("opt/item/keep"), b"admin").unwrap();
    std::fs::create_dir_all(image.path().join("opt")).unwrap();
    std::fs::write(image.path().join("opt/item"), b"package file").unwrap();
    let protect = diverge::executor::ConfigProtect::new(&[], &[]);

    let result = diverge::executor::MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert_eq!(
        std::fs::read(root.path().join("opt/item/keep")).unwrap(),
        b"admin"
    );
    assert_eq!(
        std::fs::read(root.path().join("opt/item.backup.0000")).unwrap(),
        b"package file"
    );
    assert!(
        result
            .contents
            .contains(&diverge::executor::ContentEntry::File {
                path: "opt/item.backup.0000".to_string(),
                protected: false,
            })
    );
}

#[test]
fn directory_blocked_by_file_moves_the_file_out_of_the_way() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("opt")).unwrap();
    std::fs::write(root.path().join("opt/item"), b"admin file").unwrap();
    std::fs::create_dir_all(image.path().join("opt/item")).unwrap();
    std::fs::write(image.path().join("opt/item/tool"), b"package file").unwrap();
    let protect = diverge::executor::ConfigProtect::new(&[], &[]);

    diverge::executor::MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert_eq!(
        std::fs::read(root.path().join("opt/item.backup.0000")).unwrap(),
        b"admin file"
    );
    assert_eq!(
        std::fs::read(root.path().join("opt/item/tool")).unwrap(),
        b"package file"
    );
}
