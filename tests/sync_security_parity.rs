//! Sync security and lifecycle parity.
//!
//! References:
//! - `research/portage/lib/portage/sync/modules/webrsync/webrsync.py`
//! - `research/portage/bin/emerge-webrsync`
//! - `research/portage/lib/portage/sync/controller.py`
//! - `research/portage/lib/portage/sync/modules/rsync/rsync.py`
//! - `research/portage/lib/portage/util/__init__.py::_recursive_file_list`

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use diverge::sync::{
    GitSignatureVerification,
    MirrorConfig,
    RsyncVerification,
    SyncBackend,
    SyncConfig,
    SyncDispatcher,
    SyncError,
    SyncOptions,
    SyncType,
};
use md5::{Digest, Md5};
use sha2::Sha256;
use tar::{Builder, EntryType, Header};

fn command_exists(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, contents).expect("write fixture");
}

fn append_file(builder: &mut Builder<fs::File>, path: &str, contents: &[u8]) {
    let mut header = Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(contents.len() as u64);
    builder
        .append_data(&mut header, path, contents)
        .expect("append tar file");
}

fn snapshot(path: &Path, unsafe_symlink: bool) {
    let file = fs::File::create(path).expect("create snapshot");
    let mut builder = Builder::new(file);
    append_file(
        &mut builder,
        "gentoo-snapshot/profiles/repo_name",
        b"gentoo\n",
    );
    append_file(
        &mut builder,
        "gentoo-snapshot/metadata/timestamp.x",
        b"1770000000\n",
    );
    append_file(
        &mut builder,
        "gentoo-snapshot/app-misc/hello/hello-1.ebuild",
        b"EAPI=8\n",
    );
    if unsafe_symlink {
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Symlink);
        header.set_mode(0o777);
        header.set_size(0);
        builder
            .append_link(&mut header, "gentoo-snapshot/escape", "../../outside")
            .expect("append unsafe symlink");
    }
    builder.finish().expect("finish snapshot");
}

fn checksum_sidecar(snapshot: &Path) -> PathBuf {
    PathBuf::from(format!("{}.md5sum", snapshot.display()))
}

fn signature_sidecar(snapshot: &Path) -> PathBuf {
    PathBuf::from(format!("{}.gpgsig", snapshot.display()))
}

fn write_checksum(snapshot: &Path) {
    let digest = Md5::digest(fs::read(snapshot).expect("read snapshot"));
    write(
        &checksum_sidecar(snapshot),
        &format!(
            "{digest:x}  {}\n",
            snapshot.file_name().unwrap().to_string_lossy()
        ),
    );
}

fn compress_snapshot(snapshot: &Path, program: &str, suffix: &str) -> PathBuf {
    let compressed = PathBuf::from(format!("{}.{}", snapshot.display(), suffix));
    let output = Command::new(program)
        .args(["--compress", "--stdout", "--"])
        .arg(snapshot)
        .output()
        .expect("run compressor");
    assert!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::write(&compressed, output.stdout).expect("write compressed snapshot");
    compressed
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

fn run_git(repo: &Path, args: &[&str], gnupg_home: Option<&Path>) {
    let mut command = Command::new("git");
    command.args(args).current_dir(repo);
    if let Some(home) = gnupg_home {
        command.env("GNUPGHOME", home);
    }
    let output = command.output().expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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
            "Diverge Sync Test <sync@example.invalid>",
            "ed25519",
            "sign",
            "0",
        ],
    );
    let key = root.join("sync-key.gpg");
    fs::write(
        &key,
        run_gpg(
            &home,
            &["--export", "Diverge Sync Test <sync@example.invalid>"],
        ),
    )
    .expect("write public key");
    key
}

fn sign(root: &Path, snapshot: &Path) {
    let home = root.join("gnupg");
    let signature = signature_sidecar(snapshot);
    let snapshot = snapshot.to_str().expect("utf8 snapshot");
    let signature = signature.to_str().expect("utf8 signature");
    run_gpg(
        &home,
        &[
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--yes",
            "--detach-sign",
            "--output",
            signature,
            snapshot,
        ],
    );
}

fn write_signed_glep74_manifest(root: &Path, signing_root: &Path) {
    let mut entries = Vec::new();
    for relative in [
        "app-misc/hello/hello-1.ebuild",
        "metadata/timestamp.chk",
        "profiles/repo_name",
    ] {
        let data = fs::read(root.join(relative)).expect("read manifest input");
        entries.push(format!(
            "DATA {relative} {} SHA256 {:x}",
            data.len(),
            Sha256::digest(&data)
        ));
    }
    entries.push("TIMESTAMP 2026-07-10T00:00:00Z".to_string());
    entries.sort();

    let unsigned = root.join("Manifest.unsigned");
    write(&unsigned, &(entries.join("\n") + "\n"));
    let manifest = root.join("Manifest");
    run_gpg(
        &signing_root.join("gnupg"),
        &[
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--yes",
            "--clear-sign",
            "--output",
            manifest.to_str().unwrap(),
            unsigned.to_str().unwrap(),
        ],
    );
    fs::remove_file(unsigned).unwrap();
}

fn web_config(location: PathBuf, snapshot: &Path) -> SyncConfig {
    SyncConfig {
        name: "gentoo".to_string(),
        location,
        uri: format!("file://{}", snapshot.display()),
        sync_type: SyncType::WebRsync,
    }
}

#[test]
fn native_compressed_webrsync_snapshots_are_verified_and_extracted() {
    for (program, suffix) in [("xz", "xz"), ("bzip2", "bz2")] {
        if !command_exists(program) {
            continue;
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let plain = temp.path().join("gentoo-20260710.tar");
        snapshot(&plain, false);
        let compressed = compress_snapshot(&plain, program, suffix);
        write_checksum(&compressed);

        let destination = temp.path().join(format!("repo-{suffix}"));
        let outcome = SyncDispatcher::configured(SyncOptions::default())
            .sync(&web_config(destination.clone(), &compressed))
            .expect("compressed snapshot sync");

        assert!(outcome.updated);
        assert_eq!(
            fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
            "gentoo\n"
        );
    }
}

#[test]
fn webrsync_tar_quotas_fail_before_activation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let archive = temp.path().join("gentoo-20260710.tar");
    snapshot(&archive, false);
    write_checksum(&archive);
    let destination = temp.path().join("repo");
    write(&destination.join("sentinel"), "keep\n");

    let error =
        SyncDispatcher::configured(SyncOptions::default().with_zip_limits(u64::MAX, 2, u64::MAX))
            .sync(&web_config(destination.clone(), &archive))
            .unwrap_err();

    assert!(matches!(error, SyncError::UnsafeArchive(_)), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("sentinel")).unwrap(),
        "keep\n"
    );
}

#[test]
fn rsync_glep74_manifest_is_verified_before_atomic_activation() {
    if !command_exists("rsync") || !command_exists("gpg") || !command_exists("gpgv") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("repo");
    let key = signing_key(temp.path());
    write(&source.join("profiles/repo_name"), "gentoo\n");
    write(
        &source.join("metadata/timestamp.chk"),
        "Fri, 10 Jul 2026 00:00:00 +0000\n",
    );
    write(
        &source.join("app-misc/hello/hello-1.ebuild"),
        "EAPI=8\nDESCRIPTION=verified\n",
    );
    write_signed_glep74_manifest(&source, temp.path());
    write(&destination.join("sentinel"), "old tree\n");

    let config = SyncConfig {
        name: "gentoo".to_string(),
        location: destination.clone(),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Rsync,
    };
    let options = SyncOptions::default()
        .with_openpgp_key(&key)
        .with_rsync_verification(RsyncVerification::Glep74);
    let mut backend = SyncDispatcher::configured(options.clone());

    let outcome = backend.sync(&config).expect("verified rsync");
    assert!(outcome.updated);
    assert!(!destination.join("sentinel").exists());
    assert_eq!(
        fs::read_to_string(destination.join("app-misc/hello/hello-1.ebuild")).unwrap(),
        "EAPI=8\nDESCRIPTION=verified\n"
    );

    write(
        &source.join("app-misc/hello/hello-1.ebuild"),
        "EAPI=8\nDESCRIPTION=tampered\n",
    );
    let error = SyncDispatcher::configured(options)
        .sync(&config)
        .unwrap_err();
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("app-misc/hello/hello-1.ebuild")).unwrap(),
        "EAPI=8\nDESCRIPTION=verified\n"
    );
}

#[test]
fn git_head_signature_is_verified_before_atomic_activation() {
    if !command_exists("git") || !command_exists("gpg") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let key = signing_key(temp.path());
    let gnupg_home = temp.path().join("gnupg");
    let source = temp.path().join("source");
    let destination = temp.path().join("repo");
    fs::create_dir(&source).unwrap();
    run_git(&source, &["init", "--initial-branch=main"], None);
    run_git(&source, &["config", "user.name", "Diverge Sync Test"], None);
    run_git(
        &source,
        &["config", "user.email", "sync@example.invalid"],
        None,
    );
    write(&source.join("profiles/repo_name"), "gentoo\n");
    run_git(&source, &["add", "."], None);
    run_git(
        &source,
        &[
            "-c",
            "user.signingkey=sync@example.invalid",
            "-c",
            "commit.gpgsign=true",
            "commit",
            "-m",
            "signed",
        ],
        Some(&gnupg_home),
    );

    let config = SyncConfig {
        name: "gentoo".to_string(),
        location: destination.clone(),
        uri: format!("file://{}", source.display()),
        sync_type: SyncType::Git,
    };
    let options = SyncOptions::default()
        .with_openpgp_key(&key)
        .with_git_signature_verification(GitSignatureVerification::HeadCommit);
    let outcome = SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect("signed git sync");
    assert!(outcome.updated);
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "gentoo\n"
    );

    write(&source.join("profiles/repo_name"), "unsigned\n");
    run_git(&source, &["add", "."], None);
    run_git(&source, &["commit", "-m", "unsigned"], None);
    let error = SyncDispatcher::configured(options)
        .sync(&config)
        .unwrap_err();
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "gentoo\n"
    );
}

#[test]
fn git_tag_signature_selects_and_verifies_the_tagged_tree() {
    if !command_exists("git") || !command_exists("gpg") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let key = signing_key(temp.path());
    let gnupg_home = temp.path().join("gnupg");
    let source = temp.path().join("source");
    let destination = temp.path().join("repo");
    fs::create_dir(&source).unwrap();
    run_git(&source, &["init", "--initial-branch=main"], None);
    run_git(&source, &["config", "user.name", "Diverge Sync Test"], None);
    run_git(
        &source,
        &["config", "user.email", "sync@example.invalid"],
        None,
    );
    write(&source.join("profiles/repo_name"), "signed-tag\n");
    run_git(&source, &["add", "."], None);
    run_git(&source, &["commit", "-m", "tagged tree"], None);
    run_git(
        &source,
        &[
            "-c",
            "user.signingkey=sync@example.invalid",
            "tag",
            "--sign",
            "v1",
            "--message",
            "signed v1",
        ],
        Some(&gnupg_home),
    );

    let config = SyncConfig {
        name: "gentoo".to_string(),
        location: destination.clone(),
        uri: format!("file://{}", source.display()),
        sync_type: SyncType::Git,
    };
    let options = SyncOptions::default()
        .with_openpgp_key(&key)
        .with_git_signature_verification(GitSignatureVerification::Tag("v1".to_string()));
    SyncDispatcher::configured(options.clone())
        .sync(&config)
        .expect("signed tag sync");
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "signed-tag\n"
    );

    write(&source.join("profiles/repo_name"), "unsigned-tag\n");
    run_git(&source, &["add", "."], None);
    run_git(&source, &["commit", "-m", "unsigned tag tree"], None);
    run_git(&source, &["tag", "--delete", "v1"], None);
    run_git(&source, &["-c", "tag.gpgSign=false", "tag", "v1"], None);
    let error = SyncDispatcher::configured(options)
        .sync(&config)
        .unwrap_err();
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "signed-tag\n"
    );
}

#[test]
fn webrsync_rotates_mirrors_with_bounded_backoff() {
    let temp = tempfile::tempdir().expect("tempdir");
    let first = temp.path().join("mirror-one/snapshots");
    let second = temp.path().join("mirror-two/snapshots");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();

    let corrupt = first.join("gentoo-20260710.tar");
    snapshot(&corrupt, false);
    write(
        &checksum_sidecar(&corrupt),
        "00000000000000000000000000000000\n",
    );
    let valid = second.join("gentoo-20260710.tar");
    snapshot(&valid, false);
    write_checksum(&valid);

    let config = web_config(temp.path().join("repo"), &corrupt);
    let mirrors = MirrorConfig::new([
        format!("file://{}", first.parent().unwrap().display()),
        format!("file://{}", second.parent().unwrap().display()),
    ])
    .expect("mirror config")
    .with_backoff(Duration::from_millis(1), Duration::from_millis(2));
    let outcome = SyncDispatcher::configured(SyncOptions::default().with_mirrors(mirrors))
        .sync(&config)
        .expect("second mirror succeeds");

    assert!(outcome.updated);
    assert_eq!(
        fs::read_to_string(config.location.join("profiles/repo_name")).unwrap(),
        "gentoo\n"
    );
}

#[test]
fn webrsync_mirror_rotation_fails_closed_on_signature_error() {
    if !command_exists("gpg") || !command_exists("gpgv") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let key = signing_key(temp.path());
    let first = temp.path().join("mirror-one/snapshots");
    let second = temp.path().join("mirror-two/snapshots");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();

    let unsigned = first.join("gentoo-20260710.tar");
    snapshot(&unsigned, false);
    write_checksum(&unsigned);
    let signed = second.join("gentoo-20260710.tar");
    snapshot(&signed, false);
    write_checksum(&signed);
    sign(temp.path(), &signed);

    let destination = temp.path().join("repo");
    write(&destination.join("sentinel"), "keep\n");
    let config = web_config(destination.clone(), &unsigned);
    let mirrors = MirrorConfig::new([
        format!("file://{}", first.parent().unwrap().display()),
        format!("file://{}", second.parent().unwrap().display()),
    ])
    .unwrap();
    let error = SyncDispatcher::configured(
        SyncOptions::default()
            .with_openpgp_key(key)
            .with_mirrors(mirrors),
    )
    .sync(&config)
    .unwrap_err();

    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("sentinel")).unwrap(),
        "keep\n"
    );
}

#[cfg(unix)]
#[test]
fn global_postsync_hooks_run_once_without_repository_arguments() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let config_root = temp.path().join("config-root");
    let log = temp.path().join("global.log");
    write(&source.join("profiles/repo_name"), "test\n");
    let hook = config_root.join("etc/portage/postsync.d/10-global");
    write(
        &hook,
        &format!(
            "#!/bin/sh\nprintf '%s|%s\n' \"$#\" \"$PORTAGE_CONFIGROOT\" >> '{}'\n",
            log.display()
        ),
    );
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let options = SyncOptions::default().with_post_sync_hooks(&config_root);
    let mut backend = SyncDispatcher::configured(options);
    for name in ["one", "two"] {
        let config = SyncConfig {
            name: name.to_string(),
            location: temp.path().join(format!("repo-{name}")),
            uri: source.to_string_lossy().into_owned(),
            sync_type: SyncType::Local,
        };
        backend.sync(&config).unwrap();
    }
    assert!(!log.exists(), "global hook must not run per repository");

    backend.run_global_post_sync_hooks().unwrap();
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        format!("0|{}\n", config_root.display())
    );
}

#[test]
fn signed_local_webrsync_snapshot_is_verified_and_activated_transactionally() {
    if !command_exists("gpg") || !command_exists("gpgv") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let key = signing_key(temp.path());
    let destination = temp.path().join("repo");
    write(&destination.join("old"), "preserve until activation\n");

    let valid = temp.path().join("gentoo-20260710.tar");
    snapshot(&valid, false);
    write_checksum(&valid);
    sign(temp.path(), &valid);

    let options = SyncOptions::default().with_openpgp_key(&key);
    let mut backend = SyncDispatcher::configured(options.clone());
    let outcome = backend
        .sync(&web_config(destination.clone(), &valid))
        .expect("verified sync");
    assert!(outcome.updated);
    assert!(!destination.join("old").exists());
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "gentoo\n"
    );

    let tampered = temp.path().join("gentoo-20260710-tampered.tar");
    let mut tampered_bytes = fs::read(&valid).unwrap();
    tampered_bytes.push(0);
    fs::write(&tampered, tampered_bytes).unwrap();
    fs::copy(signature_sidecar(&valid), signature_sidecar(&tampered)).unwrap();
    write_checksum(&tampered);
    let error = SyncDispatcher::configured(options.clone())
        .sync(&web_config(destination.clone(), &tampered))
        .unwrap_err();
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "gentoo\n"
    );

    let unsafe_archive = temp.path().join("gentoo-20260711.tar");
    snapshot(&unsafe_archive, true);
    write_checksum(&unsafe_archive);
    sign(temp.path(), &unsafe_archive);

    let error = SyncDispatcher::configured(options)
        .sync(&web_config(destination.clone(), &unsafe_archive))
        .unwrap_err();
    assert!(matches!(error, SyncError::UnsafeArchive(_)), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("profiles/repo_name")).unwrap(),
        "gentoo\n"
    );
    assert!(!temp.path().join("outside").exists());
}

#[test]
fn requested_webrsync_verification_fails_closed_before_activation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let destination = temp.path().join("repo");
    write(&destination.join("sentinel"), "keep\n");
    let archive = temp.path().join("gentoo-20260710.tar");
    snapshot(&archive, false);
    write_checksum(&archive);

    let options = SyncOptions::default().with_openpgp_key(temp.path().join("missing.gpg"));
    let error = SyncDispatcher::configured(options)
        .sync(&web_config(destination.clone(), &archive))
        .unwrap_err();
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("sentinel")).unwrap(),
        "keep\n"
    );
}

#[cfg(unix)]
#[test]
fn post_sync_hooks_are_config_root_scoped_and_can_be_change_gated() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("repo");
    let config_root = temp.path().join("config-root");
    let log = temp.path().join("hook.log");
    write(&source.join("profiles/repo_name"), "test\n");

    let hook = config_root.join("etc/portage/repo.postsync.d/10-record");
    write(
        &hook,
        &format!(
            "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$1\" \"$2\" \"$3\" >> '{}'\n",
            log.display()
        ),
    );
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let config = SyncConfig {
        name: "test".to_string(),
        location: destination.clone(),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Local,
    };
    let options = SyncOptions::default()
        .with_post_sync_hooks(&config_root)
        .with_hooks_only_on_change(true);
    let mut backend = SyncDispatcher::configured(options);

    assert!(backend.sync(&config).unwrap().updated);
    assert!(!backend.sync(&config).unwrap().updated);
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        format!("test|{}|{}\n", config.uri, destination.display())
    );
}

#[cfg(unix)]
#[test]
fn post_sync_hook_discovery_ignores_portage_filtered_names() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let config_root = temp.path().join("config-root");
    let log = temp.path().join("hook.log");
    write(&source.join("profiles/repo_name"), "test\n");

    for (relative, marker) in [
        ("10-run", "run"),
        (".hidden", "hidden"),
        ("20-backup~", "backup"),
        (".git/hooks/post-sync", "git"),
        ("CVS/post-sync", "cvs"),
        ("RCS/post-sync", "rcs"),
        ("SCCS/post-sync", "sccs"),
    ] {
        let hook = config_root
            .join("etc/portage/repo.postsync.d")
            .join(relative);
        write(
            &hook,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' '{marker}' >> '{}'\n",
                log.display()
            ),
        );
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let config = SyncConfig {
        name: "test".to_string(),
        location: temp.path().join("repo"),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Local,
    };
    SyncDispatcher::configured(SyncOptions::default().with_post_sync_hooks(&config_root))
        .sync(&config)
        .expect("sync with filtered hooks");

    assert_eq!(fs::read_to_string(log).unwrap(), "run\n");
}

#[cfg(unix)]
#[test]
fn post_sync_hook_directory_cannot_escape_the_config_root() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let config_root = temp.path().join("config-root");
    let outside_hooks = temp.path().join("outside-hooks");
    let escaped = temp.path().join("escaped-hook-ran");
    write(&source.join("profiles/repo_name"), "test\n");
    let hook = outside_hooks.join("10-escape");
    write(
        &hook,
        &format!("#!/bin/sh\ntouch '{}'\n", escaped.display()),
    );
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(config_root.join("etc/portage")).unwrap();
    symlink(
        &outside_hooks,
        config_root.join("etc/portage/repo.postsync.d"),
    )
    .unwrap();

    let config = SyncConfig {
        name: "test".to_string(),
        location: temp.path().join("repo"),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Local,
    };
    let error =
        SyncDispatcher::configured(SyncOptions::default().with_post_sync_hooks(&config_root))
            .sync(&config)
            .unwrap_err();
    assert!(matches!(error, SyncError::InvalidConfig(_)), "{error}");
    assert!(!escaped.exists());
}

#[cfg(unix)]
#[test]
fn a_timed_out_hook_cannot_leave_a_mutating_child_running() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let config_root = temp.path().join("config-root");
    let escaped = temp.path().join("late-write");
    write(&source.join("profiles/repo_name"), "test\n");

    let hook = config_root.join("etc/portage/repo.postsync.d/10-timeout");
    write(
        &hook,
        &format!(
            "#!/bin/sh\n(sleep 0.3; touch '{}') &\nwait\n",
            escaped.display()
        ),
    );
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let config = SyncConfig {
        name: "test".to_string(),
        location: temp.path().join("repo"),
        uri: source.to_string_lossy().into_owned(),
        sync_type: SyncType::Local,
    };
    let error = SyncDispatcher::configured(
        SyncOptions::default()
            .with_post_sync_hooks(&config_root)
            .with_timeout(Duration::from_millis(50)),
    )
    .sync(&config)
    .unwrap_err();
    assert!(
        matches!(error, SyncError::CommandTimedOut { .. }),
        "{error}"
    );
    std::thread::sleep(Duration::from_millis(400));
    assert!(!escaped.exists());
}

#[test]
fn rsync_retries_report_attempts_and_command_timeout_is_enforced() {
    if !command_exists("rsync") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let refused = TcpListener::bind("127.0.0.1:0").expect("reserve port");
    let refused_addr = refused.local_addr().unwrap();
    drop(refused);
    let config = SyncConfig {
        name: "test".to_string(),
        location: temp.path().join("refused"),
        uri: format!("rsync://{refused_addr}/repo"),
        sync_type: SyncType::Rsync,
    };
    let error = SyncDispatcher::configured(
        SyncOptions::default()
            .with_retries(2)
            .with_timeout(Duration::from_secs(2)),
    )
    .sync(&config)
    .unwrap_err();
    assert!(
        matches!(
            error,
            SyncError::CommandFailed {
                ref command,
                code: Some(_),
                attempts: 3,
                ..
            } if command == "rsync"
        ),
        "{error}"
    );

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stall server");
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let _connection = listener.accept().expect("accept rsync").0;
        std::thread::sleep(Duration::from_secs(2));
    });
    let stalled = SyncConfig {
        location: temp.path().join("stalled"),
        uri: format!("rsync://{address}/repo"),
        ..config
    };
    let error =
        SyncDispatcher::configured(SyncOptions::default().with_timeout(Duration::from_millis(100)))
            .sync(&stalled)
            .unwrap_err();
    assert!(
        matches!(
            error,
            SyncError::CommandTimedOut {
                ref command,
                attempts: 1,
                ..
            } if command == "rsync"
        ),
        "{error}"
    );
    server.join().unwrap();
}

#[test]
fn git_failure_exposes_the_failing_stage_and_exit_code() {
    if !command_exists("git") {
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let not_a_repo = temp.path().join("not-a-repo");
    fs::create_dir(&not_a_repo).unwrap();
    let config = SyncConfig {
        name: "test".to_string(),
        location: temp.path().join("destination"),
        uri: format!("file://{}", not_a_repo.display()),
        sync_type: SyncType::Git,
    };
    let error = SyncDispatcher::configured(SyncOptions::default())
        .sync(&config)
        .unwrap_err();
    assert!(
        matches!(
            error,
            SyncError::CommandFailed {
                ref command,
                code: Some(128),
                attempts: 1,
                ..
            } if command == "git clone"
        ),
        "{error}"
    );
}
