use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use diverge::dbapi::PackageMetadata;
use diverge::executor::ContentEntry;
use diverge::manifest::checksum_str;

#[cfg(unix)]
#[test]
fn recorded_contents_uses_real_file_digest_and_timestamps() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let installed = root.path().join("usr/bin/tool");
    write(&installed, b"installed payload\n");
    let link = root.path().join("usr/bin/tool-link");
    symlink("tool", &link).unwrap();
    let file_mtime = fs::metadata(&installed)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let link_mtime = fs::symlink_metadata(&link)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let contents = [
        ContentEntry::File {
            path: "usr/bin/tool".to_string(),
            protected: false,
        },
        ContentEntry::Symlink {
            path: "usr/bin/tool-link".to_string(),
            target: "tool".to_string(),
        },
    ];

    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root.path()),
        "app-misc/tool-1",
        &PackageMetadata::default(),
        &contents,
    )
    .unwrap();

    let recorded =
        fs::read_to_string(root.path().join("var/db/pkg/app-misc/tool-1/CONTENTS")).unwrap();
    assert!(
        recorded.contains(&format!(
            "obj /usr/bin/tool {} {file_mtime}",
            checksum_str(b"installed payload\n", "MD5").unwrap()
        )),
        "{recorded}"
    );
    assert!(
        recorded.contains(&format!("sym /usr/bin/tool-link -> tool {link_mtime}")),
        "{recorded}"
    );
}

#[test]
fn contents_parser_preserves_spaces_and_special_node_rows() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    let package = vdb.join("app-misc/grammar-1");
    fs::create_dir_all(&package).unwrap();
    fs::write(
        package.join("CONTENTS"),
        concat!(
            "dir /usr/share/a directory\n",
            "obj /usr/share/a file 0123456789abcdef0123456789abcdef 1700000000\n",
            "sym /usr/bin/a link -> ../share/a target 1700000001\n",
            "fif /run/a fifo\n",
            "dev /dev/a device\n",
            "obj malformed\n",
        ),
    )
    .unwrap();

    let entries = diverge::vardb::read_contents(&vdb, "app-misc/grammar-1");

    assert_eq!(entries.len(), 5);
    assert!(entries.contains(&ContentEntry::Dir {
        path: "usr/share/a directory".to_string(),
    }));
    assert!(entries.contains(&ContentEntry::RecordedFile {
        path: "usr/share/a file".to_string(),
        digest: "0123456789abcdef0123456789abcdef".to_string(),
        mtime: 1_700_000_000,
    }));
    assert!(entries.contains(&ContentEntry::RecordedSymlink {
        path: "usr/bin/a link".to_string(),
        target: "../share/a target".to_string(),
        mtime: 1_700_000_001,
    }));
    assert!(entries.contains(&ContentEntry::Fifo {
        path: "run/a fifo".to_string(),
    }));
    assert!(entries.contains(&ContentEntry::Device {
        path: "dev/a device".to_string(),
    }));

    diverge::vardb::record_install(
        &vdb,
        "app-misc/grammar-copy-1",
        &PackageMetadata::default(),
        &entries,
    )
    .unwrap();
    let rendered = fs::read_to_string(vdb.join("app-misc/grammar-copy-1/CONTENTS")).unwrap();
    assert!(rendered.contains("fif /run/a fifo\n"));
    assert!(rendered.contains("dev /dev/a device\n"));
    assert!(rendered.contains("sym /usr/bin/a link -> ../share/a target 1700000001\n"));
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}
