use std::fs::{self, FileTimes, OpenOptions};
use std::time::{Duration, UNIX_EPOCH};

use diverge::dbapi::PackageMetadata;
use diverge::executor::{ContentEntry, unmerge};

#[test]
fn vdb_unmerge_preserves_modified_files_and_removes_unchanged_files() {
    let root = tempfile::tempdir().unwrap();
    let changed = root.path().join("usr/bin/changed");
    let unchanged = root.path().join("usr/bin/unchanged");
    write(&changed, b"original");
    write(&unchanged, b"unchanged");
    let recorded_time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    set_mtime(&changed, recorded_time);
    set_mtime(&unchanged, recorded_time);

    let vdb = diverge::vardb::vdb_path(root.path());
    diverge::vardb::record_install(
        &vdb,
        "app-misc/tools-1",
        &PackageMetadata::default(),
        &[
            ContentEntry::File {
                path: "usr/bin/changed".to_string(),
                protected: false,
            },
            ContentEntry::File {
                path: "usr/bin/unchanged".to_string(),
                protected: false,
            },
        ],
    )
    .unwrap();

    fs::write(&changed, b"locally modified").unwrap();
    set_mtime(&changed, recorded_time);
    let recorded = diverge::vardb::read_contents(&vdb, "app-misc/tools-1");

    let result = unmerge(root.path(), &recorded).unwrap();

    assert_eq!(fs::read(&changed).unwrap(), b"locally modified");
    assert!(!unchanged.exists());
    assert_eq!(result.kept_files, ["usr/bin/changed"]);
    assert!(
        result
            .removed
            .iter()
            .any(|path| path == "usr/bin/unchanged")
    );
}

fn write(path: &std::path::Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn set_mtime(path: &std::path::Path, time: std::time::SystemTime) {
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(time))
        .unwrap();
}
