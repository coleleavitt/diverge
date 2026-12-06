//! Full observable ports of:
//! - `research/portage/lib/portage/tests/util/test_xattr.py`
//! - `research/portage/lib/portage/tests/util/file_copy/test_copyfile.py`
//! - `research/portage/lib/portage/tests/util/test_file_copier.py`

#![cfg(unix)]

use std::ffi::OsStr;
use std::fs::{self, FileTimes, OpenOptions, Permissions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::time::{Duration, UNIX_EPOCH};

use diverge::file_copy::{CopyOptions, copy_file, copy_file_with};
use diverge::xattr::{self, SymlinkMode};

const PROBE_ATTR: &str = "user.diverge_probe";
const EOPNOTSUPP: i32 = 95;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn require_xattrs(path: &std::path::Path) -> bool {
    match xattr::set(path, PROBE_ATTR, b"supported", SymlinkMode::Follow) {
        Ok(()) => true,
        Err(error) if error.raw_os_error() == Some(EOPNOTSUPP) => {
            eprintln!("skipping: temporary filesystem reports xattrs unsupported");
            false
        }
        Err(error) => panic!("xattr probe failed unexpectedly: {error}"),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn xattr_api_round_trips_bytes_and_honors_symlink_mode() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    let link = temp.path().join("link");
    fs::write(&target, b"data").unwrap();
    symlink(&target, &link).unwrap();
    if !require_xattrs(&target) {
        return;
    }

    let binary_name = "user.diverge_binary";
    let binary_value = [0, 1, 2, 0xff];
    xattr::set(&target, binary_name, binary_value, SymlinkMode::Follow).unwrap();
    xattr::set(&target, "user.diverge_empty", [], SymlinkMode::Follow).unwrap();

    let names = xattr::list(&target, SymlinkMode::Follow).unwrap();
    assert!(names.windows(2).all(|pair| pair[0] <= pair[1]));
    assert!(names.iter().any(|name| name == PROBE_ATTR));
    assert!(names.iter().any(|name| name == binary_name));
    assert_eq!(
        xattr::get(&target, binary_name, SymlinkMode::Follow).unwrap(),
        binary_value
    );
    assert!(
        xattr::get(&target, "user.diverge_empty", SymlinkMode::Follow)
            .unwrap()
            .is_empty()
    );

    let all = xattr::get_all(&target, SymlinkMode::Follow).unwrap();
    assert_eq!(
        all.iter()
            .find(|(name, _)| name == binary_name)
            .map(|(_, value)| value.as_slice()),
        Some(binary_value.as_slice())
    );

    assert_eq!(
        xattr::get(&link, binary_name, SymlinkMode::Follow).unwrap(),
        binary_value
    );
    assert!(xattr::get(&link, binary_name, SymlinkMode::NoFollow).is_err());
    assert!(
        !xattr::list(&link, SymlinkMode::NoFollow)
            .unwrap()
            .iter()
            .any(|name| name == binary_name)
    );

    let nofollow_name = "user.diverge_nofollow";
    let nofollow_set = xattr::set(&link, nofollow_name, b"link only", SymlinkMode::NoFollow);
    assert!(
        xattr::get(&target, nofollow_name, SymlinkMode::Follow).is_err(),
        "nofollow set modified the symlink target"
    );
    if nofollow_set.is_ok() {
        xattr::remove(&link, nofollow_name, SymlinkMode::NoFollow).unwrap();
    }

    let removed_name = "user.diverge_removed";
    xattr::set(&target, removed_name, b"remove me", SymlinkMode::Follow).unwrap();
    assert!(xattr::remove(&link, removed_name, SymlinkMode::NoFollow).is_err());
    assert_eq!(
        xattr::get(&target, removed_name, SymlinkMode::Follow).unwrap(),
        b"remove me"
    );
    xattr::remove(&link, removed_name, SymlinkMode::Follow).unwrap();
    assert!(xattr::get(&target, removed_name, SymlinkMode::Follow).is_err());
}

#[test]
fn file_copy_preserves_content_mode_mtime_and_available_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let destination = temp.path().join("destination");
    let content = b"metadata-preserving copy";

    fs::write(&source, content).unwrap();
    fs::set_permissions(&source, Permissions::from_mode(0o640)).unwrap();
    let source_file = OpenOptions::new().write(true).open(&source).unwrap();
    source_file
        .set_times(FileTimes::new().set_modified(
            UNIX_EPOCH + Duration::from_secs(1_600_000_000) + Duration::from_nanos(123_456_789),
        ))
        .unwrap();

    let result = copy_file(&source, &destination).unwrap();
    assert_eq!(result.bytes_copied, content.len() as u64);
    assert!(result.ownership_preserved);
    assert_eq!(fs::read(&destination).unwrap(), content);

    let source_metadata = fs::metadata(&source).unwrap();
    let destination_metadata = fs::metadata(&destination).unwrap();
    assert_eq!(
        source_metadata.mode() & 0o7777,
        destination_metadata.mode() & 0o7777
    );
    assert_eq!(source_metadata.mtime(), destination_metadata.mtime());
    assert_eq!(
        source_metadata.mtime_nsec(),
        destination_metadata.mtime_nsec()
    );
    assert_eq!(source_metadata.uid(), destination_metadata.uid());
    assert_eq!(source_metadata.gid(), destination_metadata.gid());
}

#[test]
fn file_copy_keeps_sparse_layout_and_reports_missing_sources() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("sparse-source");
    let destination = temp.path().join("sparse-destination");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&source)
        .unwrap();
    file.seek(SeekFrom::Start(1 << 16)).unwrap();
    file.write_all(b"foo").unwrap();
    file.seek(SeekFrom::Start(1 << 17)).unwrap();
    file.write_all(b"foo").unwrap();
    file.set_len(1 << 18).unwrap();
    drop(file);

    copy_file(&source, &destination).unwrap();
    assert_eq!(fs::read(&source).unwrap(), fs::read(&destination).unwrap());
    let source_metadata = fs::metadata(&source).unwrap();
    let destination_metadata = fs::metadata(&destination).unwrap();
    assert_eq!(source_metadata.len(), destination_metadata.len());
    assert!(
        destination_metadata.blocks() <= source_metadata.blocks(),
        "kernel copy path densified the sparse file: source={} destination={}",
        source_metadata.blocks(),
        destination_metadata.blocks()
    );

    let existing = temp.path().join("existing");
    fs::write(&existing, b"unchanged").unwrap();
    let error = copy_file(temp.path().join("missing"), &existing).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert_eq!(fs::read(&existing).unwrap(), b"unchanged");
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn file_copy_can_copy_xattrs_with_exact_exclusions() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let plain_destination = temp.path().join("plain-destination");
    let xattr_destination = temp.path().join("xattr-destination");
    fs::write(&source, b"content").unwrap();
    if !require_xattrs(&source) {
        return;
    }

    let kept = "user.diverge_kept";
    let excluded = "user.diverge_excluded";
    xattr::set(&source, kept, b"kept value", SymlinkMode::Follow).unwrap();
    xattr::set(&source, excluded, b"excluded value", SymlinkMode::Follow).unwrap();

    copy_file(&source, &plain_destination).unwrap();
    assert!(xattr::get(&plain_destination, kept, SymlinkMode::Follow).is_err());

    copy_file_with(
        &source,
        &xattr_destination,
        CopyOptions {
            copy_xattrs: true,
            exclude_xattrs: &[OsStr::new(excluded)],
        },
    )
    .unwrap();
    assert_eq!(
        xattr::get(&xattr_destination, kept, SymlinkMode::Follow).unwrap(),
        b"kept value"
    );
    assert!(xattr::get(&xattr_destination, excluded, SymlinkMode::Follow).is_err());
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[test]
fn xattrs_fail_clearly_on_unsupported_unix_platforms() {
    let error = xattr::list(".", SymlinkMode::Follow).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
}
