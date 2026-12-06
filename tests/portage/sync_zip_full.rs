//! Audited port of:
//! - `research/portage/lib/portage/tests/sync/test_sync_zipfile.py`
//! - `research/portage/lib/portage/sync/modules/zipfile/zipfile.py`
//!
//! The upstream test covers HTTP extraction and ETag retrieval. The production
//! module supplies update, metadata, malformed archive, and cleanup semantics;
//! rejection and quota cases below document Diverge's stricter staged boundary.

use std::fs;
#[cfg(unix)]
use std::fs::{FileTimes, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::time::{Duration, UNIX_EPOCH};

use diverge::sync::{
    SyncBackend,
    SyncConfig,
    SyncDispatcher,
    SyncError,
    SyncOptions,
    SyncType,
    ZipFileSync,
};

fn command_exists(program: &str) -> bool {
    Command::new(program).arg("-h").output().is_ok()
}

fn zip_tools_available() -> bool {
    ["curl", "unzip", "zip", "zipinfo"]
        .into_iter()
        .all(command_exists)
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent");
    }
    fs::write(path, contents).expect("write fixture");
}

fn repository_zip(root: &Path, archive: &Path, wrapped: bool) {
    let snapshot = root.join("snapshot");
    write(&snapshot.join("profiles/repo_name"), "test_repo\n");
    write(
        &snapshot.join("dev-libs/A/A-0.ebuild"),
        "EAPI=8\nDESCRIPTION=zip parity\n",
    );
    let mut command = Command::new("zip");
    command.args(["-qr"]).arg(archive);
    if wrapped {
        command.arg("snapshot").current_dir(root);
    } else {
        command.arg(".").current_dir(&snapshot);
    }
    let output = command.output().expect("run zip");
    assert!(
        output.status.success(),
        "zip failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn config(location: PathBuf, uri: String) -> SyncConfig {
    SyncConfig {
        name: "test_repo".to_string(),
        location,
        uri,
        sync_type: SyncType::ZipFile,
    }
}

fn serve_retry_etag(archive: Vec<u8>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let address = listener.local_addr().expect("server address");
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for attempt in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept request");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .expect("set read timeout");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut buffer).expect("read request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            requests.push(String::from_utf8_lossy(&request).into_owned());

            match attempt {
                0 => stream
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .expect("write retry response"),
                1 => {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: foo\r\nConnection: close\r\n\r\n",
                        archive.len()
                    )
                    .expect("write response headers");
                    stream.write_all(&archive).expect("write archive");
                }
                _ => stream
                    .write_all(
                        b"HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nETag: foo\r\nConnection: close\r\n\r\n",
                    )
                    .expect("write unchanged response"),
            }
        }
        requests
    });
    (format!("http://{address}/test_repo.zip"), handle)
}

#[test]
fn fetched_snapshot_retries_tracks_etag_and_reports_not_modified() {
    // Portage test_sync_zipfile.py::test_sync_zipfile and zipfile.py::sync.
    if !zip_tools_available() {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let archive = temp.path().join("test_repo.zip");
    repository_zip(&temp.path().join("source"), &archive, false);
    let (uri, server) = serve_retry_etag(fs::read(&archive).expect("read archive"));
    let location = temp.path().join("repository");
    let config = config(location.clone(), uri);
    let options = SyncOptions::default().with_retries(1);

    let first = SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect("initial sync");
    assert!(first.updated);
    assert_eq!(
        fs::read_to_string(location.join("dev-libs/A/A-0.ebuild")).unwrap(),
        "EAPI=8\nDESCRIPTION=zip parity\n"
    );
    assert_eq!(
        ZipFileSync::retrieve_head(&location).unwrap().as_deref(),
        Some("foo")
    );

    let second = SyncDispatcher::configured(options)
        .sync(&config)
        .expect("conditional sync");
    assert!(!second.updated);
    assert!(second.changed_files.is_empty());

    let requests = server.join().expect("server thread");
    assert_eq!(requests.len(), 3);
    assert!(!requests[1].to_ascii_lowercase().contains("if-none-match"));
    assert!(requests[2].contains("If-None-Match: foo"));
}

#[test]
fn local_and_file_snapshots_activate_once_and_then_compare_unchanged() {
    // Portage zipfile.py::sync compares prior files before replacing the tree.
    if !zip_tools_available() {
        return;
    }
    assert_eq!(" zipfile ".parse::<SyncType>().unwrap(), SyncType::ZipFile);
    let temp = tempfile::tempdir().expect("tempdir");
    let archive = temp.path().join("test_repo.zip");
    repository_zip(&temp.path().join("source"), &archive, true);

    let location = temp.path().join("plain-repository");
    write(&location.join("old"), "remove atomically\n");
    let plain = config(location.clone(), archive.display().to_string());
    let mut backend = ZipFileSync;
    assert!(backend.sync(&plain).expect("plain local sync").updated);
    assert!(!location.join("old").exists());
    assert!(!backend.sync(&plain).expect("repeat local sync").updated);
    assert_eq!(ZipFileSync::retrieve_head(&location).unwrap(), None);

    let file_location = temp.path().join("file-repository");
    let file = config(
        file_location.clone(),
        format!("file://{}", archive.display()),
    );
    assert!(backend.sync(&file).expect("file URI sync").updated);
    assert!(file_location.join("profiles/repo_name").is_file());
}

#[cfg(unix)]
#[test]
fn update_preserves_unchanged_metadata_and_resets_changed_archive_metadata() {
    // Portage zipfile.py::_do_cmp reuses identical files with os.rename, while
    // changed files are created under the sync umask instead of restoring zip metadata.
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if !zip_tools_available() {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source/snapshot");
    let archived_unchanged = source.join("metadata/unchanged");
    let archived_changed = source.join("metadata/changed");
    write(&source.join("profiles/repo_name"), "test_repo\n");
    write(&archived_unchanged, "same\n");
    write(&archived_changed, "new\n");
    for path in [&archived_unchanged, &archived_changed] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o777)).unwrap();
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(946_684_800)))
            .unwrap();
    }
    let archive = temp.path().join("test_repo.zip");
    let output = Command::new("zip")
        .args(["-qr"])
        .arg(&archive)
        .arg("snapshot")
        .current_dir(temp.path().join("source"))
        .output()
        .expect("run zip");
    assert!(output.status.success());

    let location = temp.path().join("repository");
    let active_unchanged = location.join("metadata/unchanged");
    write(&location.join("profiles/repo_name"), "test_repo\n");
    write(&active_unchanged, "same\n");
    write(&location.join("metadata/changed"), "old\n");
    fs::set_permissions(&active_unchanged, fs::Permissions::from_mode(0o640)).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&active_unchanged)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000)))
        .unwrap();

    let outcome = SyncDispatcher::configured(SyncOptions::default().with_repository_umask(0o077))
        .sync(&config(location.clone(), archive.display().to_string()))
        .expect("zip update");
    assert!(outcome.updated);

    let unchanged = fs::metadata(&active_unchanged).unwrap();
    assert_eq!(unchanged.mode() & 0o777, 0o640);
    assert_eq!(unchanged.mtime(), 1_000_000_000);

    let changed = fs::metadata(location.join("metadata/changed")).unwrap();
    assert_eq!(changed.mode() & 0o777, 0o600);
    assert_ne!(changed.mtime(), 946_684_800);
}

fn unsafe_zip(path: &Path, kind: &str) {
    const SCRIPT: &str = r#"
import stat
import sys
import zipfile

with zipfile.ZipFile(sys.argv[1], "w") as archive:
    archive.writestr("snapshot/profiles/repo_name", "test_repo\n")
    if sys.argv[2] == "traversal":
        archive.writestr("snapshot/../../escape", "escaped\n")
    else:
        entry = zipfile.ZipInfo("snapshot/unsafe")
        entry.create_system = 3
        kind = stat.S_IFLNK if sys.argv[2] == "symlink" else stat.S_IFIFO
        entry.external_attr = (kind | 0o777) << 16
        archive.writestr(entry, "target")
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(SCRIPT)
        .arg(path)
        .arg(kind)
        .output()
        .expect("run zip fixture builder");
    assert!(
        output.status.success(),
        "python zip fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn corrupt_zip_payload(path: &Path) {
    const SCRIPT: &str = r#"
import sys
import zipfile

path = sys.argv[1]
with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as archive:
    archive.writestr("snapshot/profiles/repo_name", "test_repo\n")
    archive.writestr("snapshot/a-valid", "valid\n")
    archive.writestr("snapshot/z-corrupt", "corrupt me\n" * 1024)

with zipfile.ZipFile(path) as archive:
    entry = archive.getinfo("snapshot/z-corrupt")
data = bytearray(open(path, "rb").read())
name_length = int.from_bytes(data[entry.header_offset + 26:entry.header_offset + 28], "little")
extra_length = int.from_bytes(data[entry.header_offset + 28:entry.header_offset + 30], "little")
payload = entry.header_offset + 30 + name_length + extra_length
data[payload + entry.compress_size // 2] ^= 0xff
open(path, "wb").write(data)
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(SCRIPT)
        .arg(path)
        .output()
        .expect("run corrupt zip fixture builder");
    assert!(
        output.status.success(),
        "python zip fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_no_zip_temps(parent: &Path, location: &Path) {
    let prefix = format!(
        ".{}.diverge-zip",
        location.file_name().unwrap().to_string_lossy()
    );
    let leftovers = fs::read_dir(parent)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "zip sync leftovers: {leftovers:?}");
}

#[test]
fn unsafe_and_invalid_archives_preserve_the_active_tree_and_cleanup() {
    // Portage zipfile.py::sync rejects non-zips but normalizes paths and streams
    // every non-directory entry. Diverge rejects traversal and non-regular types.
    if !zip_tools_available() || !command_exists("python3") {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    for kind in ["traversal", "symlink", "special", "invalid"] {
        let archive = temp.path().join(format!("{kind}.zip"));
        if kind == "invalid" {
            fs::write(&archive, b"not a zip archive").unwrap();
        } else {
            unsafe_zip(&archive, kind);
        }
        let location = temp.path().join(format!("repository-{kind}"));
        write(&location.join("sentinel"), "keep\n");
        let error = ZipFileSync
            .sync(&config(location.clone(), archive.display().to_string()))
            .expect_err("unsafe archive must fail");
        assert!(matches!(error, SyncError::UnsafeArchive(_)), "{error}");
        assert_eq!(
            fs::read_to_string(location.join("sentinel")).unwrap(),
            "keep\n"
        );
        assert!(!temp.path().join("escape").exists());
        assert_no_zip_temps(temp.path(), &location);
    }
}

#[test]
fn corrupt_and_post_extract_failures_roll_back_and_cleanup() {
    // Portage zipfile.py::sync moves the old tree before extraction. Diverge's
    // staged backend must retain it through unzip and repository validation errors.
    if !zip_tools_available() || !command_exists("python3") {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let corrupt = temp.path().join("corrupt.zip");
    corrupt_zip_payload(&corrupt);

    let mismatch_source = temp.path().join("mismatch-source/snapshot");
    write(
        &mismatch_source.join("profiles/repo_name"),
        "another_repo\n",
    );
    write(&mismatch_source.join("metadata/layout.conf"), "masters =\n");
    let mismatch = temp.path().join("mismatch.zip");
    let output = Command::new("zip")
        .args(["-qr"])
        .arg(&mismatch)
        .arg("snapshot")
        .current_dir(temp.path().join("mismatch-source"))
        .output()
        .expect("run zip");
    assert!(output.status.success());

    for (name, archive) in [("corrupt", corrupt), ("mismatch", mismatch)] {
        let location = temp.path().join(format!("rollback-repository-{name}"));
        write(&location.join("sentinel"), "keep\n");
        let error = ZipFileSync
            .sync(&config(location.clone(), archive.display().to_string()))
            .expect_err("invalid candidate must fail");
        assert!(matches!(error, SyncError::UnsafeArchive(_)), "{error}");
        assert_eq!(
            fs::read_to_string(location.join("sentinel")).unwrap(),
            "keep\n"
        );
        assert_no_zip_temps(temp.path(), &location);
    }
}

#[test]
fn archive_entry_and_expansion_quotas_fail_before_activation() {
    // Portage zipfile.py::sync has no archive, entry, or expanded-byte quota;
    // Diverge intentionally fails closed before activating the staged tree.
    if !zip_tools_available() {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let archive = temp.path().join("quota.zip");
    repository_zip(&temp.path().join("source"), &archive, true);
    let archive_size = fs::metadata(&archive).unwrap().len();

    let cases = [
        (
            "archive",
            SyncOptions::default().with_zip_limits(archive_size.saturating_sub(1), 100, 1024),
        ),
        (
            "entries",
            SyncOptions::default().with_zip_limits(archive_size, 2, 1024),
        ),
        (
            "expanded",
            SyncOptions::default().with_zip_limits(archive_size, 100, 4),
        ),
    ];

    for (name, options) in cases {
        let location = temp.path().join(format!("quota-repository-{name}"));
        write(&location.join("sentinel"), "keep\n");
        let error = SyncDispatcher::configured(options)
            .sync(&config(location.clone(), archive.display().to_string()))
            .expect_err("quota must reject the snapshot");
        assert!(matches!(error, SyncError::UnsafeArchive(_)), "{error}");
        assert_eq!(
            fs::read_to_string(location.join("sentinel")).unwrap(),
            "keep\n"
        );
        assert_no_zip_temps(temp.path(), &location);
    }
}

fn run_gpg(home: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("gpg")
        .args(["--batch", "--homedir"])
        .arg(home)
        .args(args)
        .output()
        .expect("run gpg");
    assert!(
        output.status.success(),
        "gpg {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn signing_key(root: &Path) -> PathBuf {
    let home = root.join("gnupg");
    fs::create_dir(&home).expect("create gnupg home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    }
    run_gpg(
        &home,
        &[
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-generate-key",
            "Diverge Zip Sync <zip@example.invalid>",
            "ed25519",
            "sign",
            "0",
        ],
    );
    let key = root.join("zip-key.gpg");
    fs::write(
        &key,
        run_gpg(
            &home,
            &["--export", "Diverge Zip Sync <zip@example.invalid>"],
        ),
    )
    .expect("write public key");
    key
}

fn sign(root: &Path, archive: &Path) {
    let signature = PathBuf::from(format!("{}.gpgsig", archive.display()));
    let output = Command::new("gpg")
        .args([
            "--batch",
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--yes",
            "--homedir",
        ])
        .arg(root.join("gnupg"))
        .args(["--detach-sign", "--output"])
        .arg(signature)
        .arg(archive)
        .output()
        .expect("sign zip");
    assert!(
        output.status.success(),
        "zip signing failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn requested_signature_is_verified_before_activation() {
    // Diverge extension: signature failure follows the same staged rollback contract.
    if !zip_tools_available() || !command_exists("gpg") || !command_exists("gpgv") {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let archive = temp.path().join("signed.zip");
    repository_zip(&temp.path().join("source"), &archive, true);
    let key = signing_key(temp.path());
    sign(temp.path(), &archive);

    let location = temp.path().join("signed-repository");
    let config = config(location.clone(), archive.display().to_string());
    let options = SyncOptions::default().with_openpgp_key(key);
    assert!(
        SyncDispatcher::configured(options.clone())
            .sync(&config)
            .expect("verified zip sync")
            .updated
    );

    fs::OpenOptions::new()
        .append(true)
        .open(&archive)
        .unwrap()
        .write_all(b"tampered")
        .unwrap();
    let error = SyncDispatcher::configured(options)
        .sync(&config)
        .expect_err("tampered signature must fail");
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert_eq!(
        fs::read_to_string(location.join("profiles/repo_name")).unwrap(),
        "test_repo\n"
    );
    assert_no_zip_temps(temp.path(), &location);
}
