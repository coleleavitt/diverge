use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use diverge::sync::{
    MirrorConfig,
    OpenPgpPolicy,
    OpenPgpRefreshPolicy,
    SyncBackend,
    SyncConfig,
    SyncDispatcher,
    SyncError,
    SyncOptions,
    SyncType,
};
use md5::{Digest, Md5};
use tar::{Builder, Header};

struct TestKey {
    home: PathBuf,
    public: PathBuf,
    fingerprint: String,
}

fn gpg_available() -> bool {
    Command::new("gpg")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn run_gpg(home: &Path, args: &[&str], fake_time: Option<u64>) -> Vec<u8> {
    let mut command = Command::new("gpg");
    command.args(["--batch", "--homedir"]).arg(home);
    let fake_time = fake_time.map(|time| format!("{time}!"));
    if let Some(fake_time) = &fake_time {
        command.args(["--faked-system-time", fake_time]);
    }
    let output = command.args(args).output().expect("run gpg");
    assert!(
        output.status.success(),
        "gpg {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn generate_key(root: &Path, name: &str, created: Option<u64>, expiry: &str) -> TestKey {
    let home = root.join(format!("gnupg-{name}"));
    fs::create_dir(&home).expect("create GnuPG home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let uid = format!("Diverge {name} <{name}@example.invalid>");
    run_gpg(
        &home,
        &[
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-generate-key",
            &uid,
            "ed25519",
            "sign",
            expiry,
        ],
        created,
    );
    let listing = String::from_utf8(run_gpg(
        &home,
        &["--with-colons", "--fingerprint", "--list-keys", &uid],
        None,
    ))
    .unwrap();
    let fingerprint = listing
        .lines()
        .find_map(|line| {
            let fields = line.split(':').collect::<Vec<_>>();
            (fields.first() == Some(&"fpr")).then(|| fields[9].to_string())
        })
        .expect("generated key fingerprint");
    let public = root.join(format!("{name}.gpg"));
    fs::write(&public, run_gpg(&home, &["--export", &fingerprint], None))
        .expect("write public key");
    TestKey {
        home,
        public,
        fingerprint,
    }
}

fn append(builder: &mut Builder<fs::File>, path: &str, contents: &[u8]) {
    let mut header = Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(contents.len() as u64);
    builder
        .append_data(&mut header, path, contents)
        .expect("append snapshot entry");
}

fn signed_snapshot(root: &Path, key: &TestKey, name: &str, timestamp: u64, body: &str) -> PathBuf {
    signed_snapshot_at(root, key, name, timestamp, body, None)
}

fn signed_snapshot_at(
    root: &Path,
    key: &TestKey,
    name: &str,
    timestamp: u64,
    body: &str,
    signature_time: Option<u64>,
) -> PathBuf {
    fs::create_dir_all(root).expect("create snapshot directory");
    let snapshot = root.join(name);
    let file = fs::File::create(&snapshot).expect("create snapshot");
    let mut builder = Builder::new(file);
    append(
        &mut builder,
        "gentoo-snapshot/profiles/repo_name",
        b"gentoo\n",
    );
    append(
        &mut builder,
        "gentoo-snapshot/metadata/timestamp.x",
        format!("{timestamp}\n").as_bytes(),
    );
    append(
        &mut builder,
        "gentoo-snapshot/app-misc/policy/policy-1.ebuild",
        body.as_bytes(),
    );
    builder.finish().expect("finish snapshot");

    let digest = Md5::digest(fs::read(&snapshot).unwrap());
    fs::write(
        format!("{}.md5sum", snapshot.display()),
        format!("{digest:x}  {name}\n"),
    )
    .unwrap();
    let signature = format!("{}.gpgsig", snapshot.display());
    run_gpg(
        &key.home,
        &[
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--local-user",
            &key.fingerprint,
            "--yes",
            "--detach-sign",
            "--output",
            &signature,
            snapshot.to_str().unwrap(),
        ],
        signature_time,
    );
    snapshot
}

fn config(location: PathBuf, snapshot: &Path) -> SyncConfig {
    SyncConfig {
        name: "gentoo".to_string(),
        location,
        uri: format!("file://{}", snapshot.display()),
        sync_type: SyncType::WebRsync,
    }
}

fn policy_options(key: &TestKey, state: &Path) -> SyncOptions {
    let policy = OpenPgpPolicy::new([key.fingerprint.as_str()], state)
        .unwrap()
        .with_max_timestamp_age(Duration::from_secs(24 * 60 * 60));
    SyncOptions::default()
        .with_openpgp_key(&key.public)
        .with_openpgp_policy(policy)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn trusted_policy_persists_state_and_falls_back_from_stale_mirror() {
    if !gpg_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let key = generate_key(temp.path(), "trusted", None, "0");
    let state = temp.path().join("state");
    let destination = temp.path().join("repo");
    let current = now();
    let baseline = signed_snapshot(
        temp.path(),
        &key,
        "gentoo-baseline.tar",
        current - 120,
        "EAPI=8\nDESCRIPTION=baseline\n",
    );
    let options = policy_options(&key, &state);
    SyncDispatcher::configured(options.clone())
        .sync(&config(destination.clone(), &baseline))
        .expect("activate baseline");

    let first = temp.path().join("mirror-first/snapshots");
    let second = temp.path().join("mirror-second/snapshots");
    let stale = signed_snapshot(
        &first,
        &key,
        "gentoo-20260710.tar",
        current - 180,
        "EAPI=8\nDESCRIPTION=stale\n",
    );
    let fresh = signed_snapshot(
        &second,
        &key,
        "gentoo-20260710.tar",
        current - 60,
        "EAPI=8\nDESCRIPTION=fresh\n",
    );
    let mirrors = MirrorConfig::new([
        format!("file://{}", first.parent().unwrap().display()),
        format!("file://{}", second.parent().unwrap().display()),
    ])
    .unwrap();
    let outcome = SyncDispatcher::configured(options.clone().with_mirrors(mirrors))
        .sync(&config(destination.clone(), &stale))
        .expect("fall back to fresh mirror");
    assert!(outcome.updated);
    assert_eq!(
        fs::read_to_string(destination.join("app-misc/policy/policy-1.ebuild")).unwrap(),
        "EAPI=8\nDESCRIPTION=fresh\n"
    );

    let state_value: serde_json::Value = serde_json::from_slice(
        &fs::read(state.join("gentoo.openpgp.json")).expect("persisted trust state"),
    )
    .unwrap();
    assert_eq!(state_value["repository_timestamp"], current - 60);
    assert_eq!(state_value["primary_fingerprint"], key.fingerprint);
    assert!(
        state_value["revision"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );

    let error = SyncDispatcher::configured(options)
        .sync(&config(destination.clone(), &stale))
        .expect_err("older signed snapshot must be rejected");
    assert!(matches!(error, SyncError::Freshness(_)), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("app-misc/policy/policy-1.ebuild")).unwrap(),
        "EAPI=8\nDESCRIPTION=fresh\n"
    );
    assert!(fresh.is_file());
}

#[test]
fn configured_key_file_is_a_trust_root_without_a_repeated_fingerprint() {
    if !gpg_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let key = generate_key(temp.path(), "imported", None, "0");
    let state = temp.path().join("state");
    let destination = temp.path().join("repo");
    let timestamp = now() - 1;
    let archive = signed_snapshot(
        temp.path(),
        &key,
        "gentoo-imported.tar",
        timestamp,
        "EAPI=8\nDESCRIPTION=imported-key\n",
    );
    let policy = OpenPgpPolicy::from_imported_keys(&state)
        .unwrap()
        .with_max_timestamp_age(Duration::from_secs(24 * 60 * 60));

    SyncDispatcher::configured(
        SyncOptions::default()
            .with_openpgp_key(&key.public)
            .with_openpgp_policy(policy),
    )
    .sync(&config(destination.clone(), &archive))
    .expect("configured key file should verify its signer");

    assert_eq!(
        fs::read_to_string(destination.join("app-misc/policy/policy-1.ebuild")).unwrap(),
        "EAPI=8\nDESCRIPTION=imported-key\n"
    );
    let state_value: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("gentoo.openpgp.json")).unwrap()).unwrap();
    assert_eq!(state_value["repository_timestamp"], timestamp);
    assert_eq!(state_value["primary_fingerprint"], key.fingerprint);
}

#[test]
fn signer_must_match_an_explicit_trusted_fingerprint() {
    if !gpg_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let key = generate_key(temp.path(), "untrusted", None, "0");
    let archive = signed_snapshot(
        temp.path(),
        &key,
        "gentoo-untrusted.tar",
        now() - 1,
        "EAPI=8\n",
    );
    let destination = temp.path().join("repo");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("sentinel"), "keep\n").unwrap();
    let policy = OpenPgpPolicy::new(
        ["AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"],
        temp.path().join("state"),
    )
    .unwrap();
    let error = SyncDispatcher::configured(
        SyncOptions::default()
            .with_openpgp_key(&key.public)
            .with_openpgp_policy(policy),
    )
    .sync(&config(destination.clone(), &archive))
    .expect_err("untrusted signer must fail closed");
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert!(error.to_string().contains("untrusted key"), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("sentinel")).unwrap(),
        "keep\n"
    );
}

#[test]
fn old_and_expired_signatures_fail_before_activation() {
    if !gpg_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let current = now();
    let old_time = current - 3 * 24 * 60 * 60;
    let old_key = generate_key(temp.path(), "old", Some(old_time), "0");
    let old_archive = signed_snapshot_at(
        temp.path(),
        &old_key,
        "gentoo-old.tar",
        current - 1,
        "EAPI=8\nDESCRIPTION=old signature\n",
        Some(old_time + 60),
    );
    let old_policy = OpenPgpPolicy::new(
        [old_key.fingerprint.as_str()],
        temp.path().join("old-state"),
    )
    .unwrap()
    .with_max_signature_age(Duration::from_secs(24 * 60 * 60));
    let error = SyncDispatcher::configured(
        SyncOptions::default()
            .with_openpgp_key(&old_key.public)
            .with_openpgp_policy(old_policy),
    )
    .sync(&config(temp.path().join("old-repo"), &old_archive))
    .expect_err("old signature must fail");
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert!(error.to_string().contains("maximum age"), "{error}");

    let expired_key = generate_key(temp.path(), "expired", Some(old_time), "1d");
    let expired_archive = signed_snapshot_at(
        temp.path(),
        &expired_key,
        "gentoo-expired.tar",
        current - 1,
        "EAPI=8\nDESCRIPTION=expired key\n",
        Some(old_time + 60),
    );
    let error = SyncDispatcher::configured(policy_options(
        &expired_key,
        &temp.path().join("expired-state"),
    ))
    .sync(&config(temp.path().join("expired-repo"), &expired_archive))
    .expect_err("expired signing key must fail");
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert!(error.to_string().contains("expired"), "{error}");
}

#[test]
fn revoked_key_fails_before_activation() {
    if !gpg_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let key = generate_key(temp.path(), "revoked", None, "0");
    let archive = signed_snapshot(
        temp.path(),
        &key,
        "gentoo-revoked.tar",
        now() - 1,
        "EAPI=8\nDESCRIPTION=revoked\n",
    );
    let certificate = fs::read_to_string(
        key.home
            .join("openpgp-revocs.d")
            .join(format!("{}.rev", key.fingerprint)),
    )
    .expect("generated revocation certificate");
    let start = certificate
        .find(":-----BEGIN PGP PUBLIC KEY BLOCK-----")
        .expect("armored revocation certificate");
    let revocation = temp.path().join("revocation.asc");
    fs::write(&revocation, &certificate[start + 1..]).unwrap();
    run_gpg(&key.home, &["--import", revocation.to_str().unwrap()], None);
    fs::write(
        &key.public,
        run_gpg(&key.home, &["--export", &key.fingerprint], None),
    )
    .unwrap();

    let destination = temp.path().join("repo");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("sentinel"), "keep\n").unwrap();
    let error = SyncDispatcher::configured(policy_options(&key, &temp.path().join("state")))
        .sync(&config(destination.clone(), &archive))
        .expect_err("revoked signing key must fail");
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert!(error.to_string().contains("revoked"), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("sentinel")).unwrap(),
        "keep\n"
    );
}

#[cfg(unix)]
#[test]
fn refresh_uses_fixed_argv_bounded_retries_and_an_ephemeral_home() {
    use std::os::unix::fs::PermissionsExt;

    if !gpg_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let key = generate_key(temp.path(), "refresh", None, "0");
    let archive = signed_snapshot(
        temp.path(),
        &key,
        "gentoo-refresh.tar",
        now() - 1,
        "EAPI=8\nDESCRIPTION=refresh\n",
    );
    let command = temp.path().join("fake-refresh");
    let log = temp.path().join("refresh.log");
    let count = temp.path().join("refresh.count");
    fs::write(
        &command,
        format!(
            "#!/bin/sh\ncount=0\n[ ! -f '{count}' ] || read count < '{count}'\ncount=$((count + 1))\nprintf '%s|%s\\n' \"$GNUPGHOME\" \"$*\" >> '{log}'\nprintf '%s\\n' \"$count\" > '{count}'\n[ \"$count\" -ge 2 ]\n",
            count = count.display(),
            log = log.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&command, fs::Permissions::from_mode(0o755)).unwrap();
    let refresh = OpenPgpRefreshPolicy::keyserver("hkps://keys.example.invalid")
        .unwrap()
        .with_command(&command)
        .with_retries(1)
        .with_timeout(Duration::from_secs(1));
    let policy = OpenPgpPolicy::new([key.fingerprint.as_str()], temp.path().join("state"))
        .unwrap()
        .with_refresh(refresh);
    SyncDispatcher::configured(
        SyncOptions::default()
            .with_openpgp_key(&key.public)
            .with_openpgp_policy(policy),
    )
    .sync(&config(temp.path().join("repo"), &archive))
    .expect("second bounded refresh attempt succeeds");

    let lines = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 2);
    for line in &lines {
        let (home, argv) = line.split_once('|').unwrap();
        assert!(!Path::new(home).exists(), "ephemeral GNUPGHOME leaked");
        assert!(argv.contains("--keyserver hkps://keys.example.invalid --recv-keys --"));
        assert!(argv.ends_with(&key.fingerprint));
    }

    fs::write(
        &command,
        format!(
            "#!/bin/sh\nprintf '%s|%s\\n' \"$GNUPGHOME\" \"$*\" >> '{}'\n",
            log.display()
        ),
    )
    .unwrap();
    let wkd = OpenPgpRefreshPolicy::wkd(["refresh@example.invalid"])
        .unwrap()
        .with_command(&command);
    let policy = OpenPgpPolicy::new([key.fingerprint.as_str()], temp.path().join("wkd-state"))
        .unwrap()
        .with_refresh(wkd);
    SyncDispatcher::configured(
        SyncOptions::default()
            .with_openpgp_key(&key.public)
            .with_openpgp_policy(policy),
    )
    .sync(&config(temp.path().join("wkd-repo"), &archive))
    .expect("WKD adapter succeeds");
    let last = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .to_string();
    assert!(
        last.contains(
            "--auto-key-locate clear,wkd --locate-external-keys -- refresh@example.invalid"
        )
    );
}

#[cfg(unix)]
#[test]
fn refresh_timeout_is_bounded_and_preserves_the_active_tree() {
    use std::os::unix::fs::PermissionsExt;

    if !gpg_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let key = generate_key(temp.path(), "timeout", None, "0");
    let archive = signed_snapshot(
        temp.path(),
        &key,
        "gentoo-timeout.tar",
        now() - 1,
        "EAPI=8\n",
    );
    let command = temp.path().join("slow-refresh");
    fs::write(&command, "#!/bin/sh\nsleep 5\n").unwrap();
    fs::set_permissions(&command, fs::Permissions::from_mode(0o755)).unwrap();
    let refresh = OpenPgpRefreshPolicy::keyserver("hkps://keys.example.invalid")
        .unwrap()
        .with_command(command)
        .with_retries(1)
        .with_timeout(Duration::from_millis(50));
    let policy = OpenPgpPolicy::new([key.fingerprint.as_str()], temp.path().join("state"))
        .unwrap()
        .with_refresh(refresh);
    let destination = temp.path().join("repo");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("sentinel"), "keep\n").unwrap();
    let error = SyncDispatcher::configured(
        SyncOptions::default()
            .with_openpgp_key(&key.public)
            .with_openpgp_policy(policy),
    )
    .sync(&config(destination.clone(), &archive))
    .expect_err("refresh timeout must fail closed");
    assert!(matches!(error, SyncError::Verification(_)), "{error}");
    assert!(error.to_string().contains("timed out"), "{error}");
    assert_eq!(
        fs::read_to_string(destination.join("sentinel")).unwrap(),
        "keep\n"
    );
}
