use std::fs;

use diverge::executor::{ConfigProtect, ContentEntry, MergeError, MergeTransaction};

const DIRTY: &[u8] = b"dependency_libs=' /usr/lib64/liba.la -pthread /usr/lib64/libb.la -lc'\ninherited_linker_flags=''\n";
const FIXED: &[u8] =
    b"dependency_libs=' -L/usr/lib64 -la -lb -lc'\ninherited_linker_flags=' -pthread'\n";
const CLEAN: &[u8] = b"dependency_libs=' -L/usr/lib64 -la -lb -lc'\n";

#[test]
fn opt_in_rewrites_only_la_destinations_without_mutating_the_image() {
    let root = tempfile::tempdir().unwrap();
    let disabled_root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let source = image.path().join("usr/lib64/libfoo.la");
    write(&source, DIRTY);
    fs::hard_link(&source, image.path().join("usr/lib64/libfoo.txt")).unwrap();
    let protect = ConfigProtect::new(&[], &[]);

    MergeTransaction::new(image.path(), disabled_root.path(), &protect)
        .run()
        .unwrap();
    MergeTransaction::new(image.path(), root.path(), &protect)
        .with_fix_lafiles(true)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(disabled_root.path().join("usr/lib64/libfoo.la")).unwrap(),
        DIRTY
    );
    assert_eq!(
        fs::read(root.path().join("usr/lib64/libfoo.la")).unwrap(),
        FIXED
    );
    assert_eq!(
        fs::read(root.path().join("usr/lib64/libfoo.txt")).unwrap(),
        DIRTY
    );
    assert_eq!(fs::read(source).unwrap(), DIRTY);
}

#[test]
fn clean_lafile_remains_byte_identical() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let source = image.path().join("usr/lib64/libfoo.la");
    write(&source, CLEAN);
    let protect = ConfigProtect::new(&[], &[]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .with_fix_lafiles(true)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("usr/lib64/libfoo.la")).unwrap(),
        CLEAN
    );
    assert_eq!(fs::read(source).unwrap(), CLEAN);
}

#[test]
fn malformed_lafile_fails_before_replacing_an_existing_target() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let target = root.path().join("usr/lib64/libfoo.la");
    let source = image.path().join("usr/lib64/libfoo.la");
    write(&target, b"installed\n");
    write(&source, b"dependency_libs='unterminated\n");
    let protect = ConfigProtect::new(&[], &[]);

    let error = MergeTransaction::new(image.path(), root.path(), &protect)
        .with_fix_lafiles(true)
        .run()
        .unwrap_err();

    assert!(matches!(error, MergeError::InvalidLaFile { .. }));
    assert_eq!(fs::read(target).unwrap(), b"installed\n");
    assert_eq!(
        fs::read(source).unwrap(),
        b"dependency_libs='unterminated\n"
    );
}

#[test]
fn oversized_lafile_fails_before_replacing_an_existing_target() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let target = root.path().join("usr/lib64/libfoo.la");
    let source = image.path().join("usr/lib64/libfoo.la");
    write(&target, b"installed\n");
    write(&source, b"");
    fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .unwrap()
        .set_len(8 * 1024 * 1024 + 1)
        .unwrap();
    let protect = ConfigProtect::new(&[], &[]);

    let error = MergeTransaction::new(image.path(), root.path(), &protect)
        .with_fix_lafiles(true)
        .run()
        .unwrap_err();

    assert!(matches!(error, MergeError::InvalidLaFile { .. }));
    assert_eq!(fs::read(target).unwrap(), b"installed\n");
}

#[test]
fn protected_lafile_writes_rewritten_cfg_update() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/libfoo.la"), b"local edit\n");
    write(&image.path().join("etc/libfoo.la"), DIRTY);
    let protect = ConfigProtect::new(&["/etc"], &[]);

    let result = MergeTransaction::new(image.path(), root.path(), &protect)
        .with_fix_lafiles(true)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("etc/libfoo.la")).unwrap(),
        b"local edit\n"
    );
    assert_eq!(
        fs::read(root.path().join("etc/._cfg0000_libfoo.la")).unwrap(),
        FIXED
    );
    // dblink records the config under its real name with the rewritten
    // file's md5, never the ._cfg name.
    assert!(result.contents.iter().any(|entry| matches!(
        entry,
        ContentEntry::RecordedFile { path, digest, .. }
            if path == "etc/libfoo.la" && digest.len() == 32
    )));
    assert!(!result.contents.iter().any(|entry| matches!(
        entry,
        ContentEntry::File { path, .. } if path.contains("._cfg")
    )));
}

#[cfg(unix)]
#[test]
fn rewritten_hardlinks_preserve_file_metadata_and_xattrs() {
    use std::ffi::OsStr;
    use std::fs::{FileTimes, OpenOptions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::time::{Duration, UNIX_EPOCH};

    use diverge::xattr::{self, SymlinkMode};

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let first = image.path().join("usr/lib64/liba.la");
    let second = image.path().join("usr/lib64/libb.la");
    write(&first, DIRTY);
    fs::hard_link(&first, &second).unwrap();
    fs::set_permissions(&first, fs::Permissions::from_mode(0o6750)).unwrap();
    let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    OpenOptions::new()
        .write(true)
        .open(&first)
        .unwrap()
        .set_times(FileTimes::new().set_modified(modified))
        .unwrap();
    let copied_xattr = xattr::set(
        &first,
        "user.diverge-fixlafiles",
        b"preserved",
        SymlinkMode::Follow,
    )
    .is_ok();
    let source_metadata = fs::metadata(&first).unwrap();
    let protect = ConfigProtect::new(&[], &[]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .with_fix_lafiles(true)
        .with_xattrs(std::iter::empty::<&OsStr>())
        .run()
        .unwrap();

    let installed_first = root.path().join("usr/lib64/liba.la");
    let installed_second = root.path().join("usr/lib64/libb.la");
    let first_metadata = fs::metadata(&installed_first).unwrap();
    let second_metadata = fs::metadata(&installed_second).unwrap();
    assert_eq!(fs::read(&installed_first).unwrap(), FIXED);
    assert_eq!(
        (first_metadata.dev(), first_metadata.ino()),
        (second_metadata.dev(), second_metadata.ino())
    );
    assert_eq!(first_metadata.permissions().mode() & 0o7777, 0o6750);
    assert_eq!(first_metadata.uid(), source_metadata.uid());
    assert_eq!(first_metadata.gid(), source_metadata.gid());
    assert_eq!(first_metadata.modified().unwrap(), modified);
    if copied_xattr {
        assert_eq!(
            xattr::get(
                &installed_first,
                "user.diverge-fixlafiles",
                SymlinkMode::Follow,
            )
            .unwrap(),
            b"preserved"
        );
    }
}

fn write(path: &std::path::Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}
