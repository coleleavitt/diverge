//! Remaining XPAK/tbz2 parity grounded in Portage's `xpak.py`,
//! `dbapi/bintree.py`, `binpkg.py`, `misc-functions.sh`, and
//! `_emerge/BinpkgExtractorAsync.py`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::process::Command;

use diverge::binrepo::{BinpkgEmitOptions, PackagesIndex, update_xpak_metadata};
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::Session;
use diverge::tbz2::{Tbz2, Tbz2Compression};
use diverge::xpak::{XpakError, encodeint, xpak_mem, xpak_parse};

#[test]
fn metadata_update_preserves_image_and_refreshes_portage_index() {
    let root = tempfile::tempdir().unwrap();
    let package_path = root.path().join("app-misc/hello-1.tbz2");
    let original = Tbz2::new(
        BTreeMap::from([
            ("CPV".to_string(), b"app-misc/hello-1".to_vec()),
            ("EMPTY".to_string(), Vec::new()),
            ("OLD".to_string(), b"remove me".to_vec()),
            ("SLOT".to_string(), b"0".to_vec()),
        ]),
        image_tar_fixture(),
    )
    .try_encode_with_compression(Tbz2Compression::Bzip2)
    .unwrap();
    let updated = Tbz2::update_metadata(
        &original,
        &BTreeMap::from([
            ("OLD".to_string(), Vec::new()),
            ("RDEPEND".to_string(), b"dev-libs/example".to_vec()),
            ("SLOT".to_string(), b"1".to_vec()),
        ]),
    )
    .unwrap();

    assert_eq!(image_prefix(&original), image_prefix(&updated));
    let metadata = Tbz2::metadata_from_bytes(&updated).unwrap();
    assert_eq!(metadata.get("SLOT").map(Vec::as_slice), Some(&b"1"[..]));
    assert!(!metadata.contains_key("EMPTY"));
    assert!(!metadata.contains_key("OLD"));
    write(&package_path, &updated);
    let snapshot = root.path().join("hello-1.snapshot");
    fs::hard_link(&package_path, &snapshot).unwrap();

    let index = update_xpak_metadata(
        root.path(),
        &package_path,
        &BTreeMap::from([("DESCRIPTION".to_string(), b"updated".to_vec())]),
        &BinpkgEmitOptions::default(),
    )
    .unwrap();
    assert_eq!(
        Tbz2::metadata_from_bytes(&fs::read(&snapshot).unwrap())
            .unwrap()
            .get("DESCRIPTION"),
        None
    );
    assert_eq!(
        Tbz2::metadata_from_bytes(&fs::read(&package_path).unwrap())
            .unwrap()
            .get("DESCRIPTION")
            .map(Vec::as_slice),
        Some(&b"updated"[..])
    );
    let entry = index.package("app-misc/hello-1").unwrap();
    assert_eq!(entry.get("SLOT"), Some("1"));
    assert_eq!(entry.get("RDEPEND"), Some("dev-libs/example"));

    run_portage_python(
        r#"
import sys
from portage.getbinpkg import PackageIndex
from portage.xpak import tbz2

pkg = tbz2(sys.argv[1])
assert pkg.scan() == 2
metadata = pkg.get_data()
assert metadata[b"SLOT"] == b"1"
assert metadata[b"RDEPEND"] == b"dev-libs/example"
assert b"OLD" not in metadata

index = PackageIndex()
with open(sys.argv[2], encoding="utf8") as source:
    index.read(source)
assert index.packages[0]["SLOT"] == "1"
assert index.packages[0]["RDEPEND"] == "dev-libs/example"
"#,
        &[&package_path, &root.path().join("Packages")],
    );
}

#[test]
fn malformed_xpak_indexes_are_rejected() {
    let mut non_contiguous = xpak_mem(&BTreeMap::from([("SLOT".to_string(), b"0".to_vec())]));
    non_contiguous[24..28].copy_from_slice(&encodeint(1));
    assert_eq!(xpak_parse(&non_contiguous), Err(XpakError::MalformedIndex));

    let mut index = Vec::new();
    for offset in [0, 1] {
        index.extend_from_slice(&encodeint(4));
        index.extend_from_slice(b"SLOT");
        index.extend_from_slice(&encodeint(offset));
        index.extend_from_slice(&encodeint(1));
    }
    let duplicate = raw_xpak(&index, b"01");
    assert_eq!(
        xpak_parse(&duplicate),
        Err(XpakError::DuplicateName("SLOT".to_string()))
    );

    let mut trailing_data = xpak_mem(&BTreeMap::new());
    trailing_data[12..16].copy_from_slice(&encodeint(1));
    trailing_data.insert(trailing_data.len() - 8, 0);
    assert_eq!(xpak_parse(&trailing_data), Err(XpakError::MalformedIndex));
}

#[test]
fn non_utf8_xpak_names_survive_typed_decode_reencode_and_update() {
    let raw_name = b"OPAQUE\xff";
    let mut index = Vec::new();
    index.extend_from_slice(&encodeint(raw_name.len() as u32));
    index.extend_from_slice(raw_name);
    index.extend_from_slice(&encodeint(0));
    index.extend_from_slice(&encodeint(6));
    let segment = raw_xpak(&index, b"secret");
    let mut package = image_tar_fixture();
    package.extend_from_slice(&segment);
    package.extend_from_slice(&encodeint(segment.len() as u32));
    package.extend_from_slice(b"STOP");

    let mut decoded = Tbz2::decode(&package).unwrap();
    let lossy_name = String::from_utf8_lossy(raw_name).into_owned();
    assert_eq!(
        decoded.metadata.get(&lossy_name).map(Vec::as_slice),
        Some(&b"secret"[..])
    );
    assert_eq!(
        decoded
            .raw_metadata()
            .get(raw_name.as_slice())
            .map(Vec::as_slice),
        Some(&b"secret"[..])
    );

    decoded.metadata.insert("SLOT".to_string(), b"0".to_vec());
    let reencoded = decoded
        .try_encode_with_compression(Tbz2Compression::None)
        .unwrap();
    let raw = Tbz2::raw_metadata_from_bytes(&reencoded).unwrap();
    assert_eq!(
        raw.get(raw_name.as_slice()).map(Vec::as_slice),
        Some(&b"secret"[..])
    );
    assert!(!raw.contains_key(lossy_name.as_bytes()));
    assert_eq!(
        raw.get(b"SLOT".as_slice()).map(Vec::as_slice),
        Some(&b"0"[..])
    );

    let updated = Tbz2::update_metadata(
        &reencoded,
        &BTreeMap::from([("SLOT".to_string(), b"1".to_vec())]),
    )
    .unwrap();
    let raw = Tbz2::raw_metadata_from_bytes(&updated).unwrap();
    assert_eq!(
        raw.get(raw_name.as_slice()).map(Vec::as_slice),
        Some(&b"secret"[..])
    );
    assert_eq!(
        raw.get(b"SLOT".as_slice()).map(Vec::as_slice),
        Some(&b"1"[..])
    );

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("opaque-name.tbz2");
    fs::write(&path, updated).unwrap();
    run_portage_python(
        r#"
import sys
from portage.xpak import tbz2

metadata = tbz2(sys.argv[1]).get_data()
assert metadata[b"OPAQUE\xff"] == b"secret"
assert metadata[b"SLOT"] == b"1"
"#,
        &[&path],
    );
}

#[test]
fn multi_instance_xpak_uses_portage_names_and_selects_latest_build() {
    if !command_exists("gtar") || !command_exists("bzip2") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let mut session = test_session(root.path(), "binpkg-multi-instance compress-index");
    session
        .variables
        .insert("BINPKG_COMPRESS".to_string(), "bz2".to_string());
    let image = root.path().join("source-image");
    write(&image.join("usr/bin/hello"), b"first\n");

    emit(&session, &image);
    write(&image.join("usr/bin/hello"), b"second\n");
    emit(&session, &image);

    let pkgdir = root.path().join("var/cache/binpkgs");
    let first = pkgdir.join("app-misc/hello/hello-1-1.xpak");
    let second = pkgdir.join("app-misc/hello/hello-1-2.xpak");
    assert!(first.is_file());
    assert!(second.is_file());
    assert!(!pkgdir.join("app-misc/hello-1.tbz2").exists());
    assert_eq!(metadata(&first, "BUILD_ID"), "1");
    assert_eq!(metadata(&second, "BUILD_ID"), "2");
    assert!(!metadata(&second, "BUILD_TIME").is_empty());

    let index =
        PackagesIndex::parse(&fs::read_to_string(pkgdir.join("Packages")).unwrap()).unwrap();
    assert_eq!(index.packages.len(), 2);
    assert_eq!(
        index.package("app-misc/hello-1").unwrap().get("PATH"),
        Some("app-misc/hello/hello-1-2.xpak")
    );
    assert!(pkgdir.join("Packages.gz").is_file());

    run_portage_python(
        r#"
import sys
from portage.getbinpkg import PackageIndex
from portage.xpak import tbz2

index = PackageIndex()
with open(sys.argv[1], encoding="utf8") as source:
    index.read(source)
assert [p["BUILD_ID"] for p in index.packages] == ["1", "2"]
assert [p["PATH"] for p in index.packages] == [
    "app-misc/hello/hello-1-1.xpak",
    "app-misc/hello/hello-1-2.xpak",
]
for build_id, path in zip((b"1", b"2"), sys.argv[2:]):
    pkg = tbz2(path)
    assert pkg.scan() == 2
    assert pkg.get_data()[b"BUILD_ID"] == build_id
"#,
        &[&pkgdir.join("Packages"), &first, &second],
    );

    let request = diverge::parse(["--usepkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;
    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();
    assert_eq!(report.merged, ["app-misc/hello-1"]);
    assert_eq!(
        fs::read(root.path().join("usr/bin/hello")).unwrap(),
        b"second\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn xpak_archive_restores_hardlinks_fifos_and_xattrs() {
    if !["gtar", "mkfifo", "setfattr", "getfattr"]
        .into_iter()
        .all(command_exists)
        || !gtar_supports_xattrs()
    {
        return;
    }
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let root = tempfile::tempdir().unwrap();
    let mut session = test_session(root.path(), "xattr");
    session
        .variables
        .insert("PORTAGE_XATTR_EXCLUDE".to_string(), "user.drop".to_string());
    let image = root.path().join("source-image");
    let first = image.join("usr/lib/libhello.so");
    let second = image.join("usr/lib/libhello-link.so");
    write(&first, b"shared inode\n");
    fs::hard_link(&first, &second).unwrap();
    let fifo = image.join("run/hello.pipe");
    fs::create_dir_all(fifo.parent().unwrap()).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    set_xattr(&first, "user.keep", "preserved");
    set_xattr(&first, "user.drop", "excluded");

    emit(&session, &image);
    let package = root.path().join("var/cache/binpkgs/app-misc/hello-1.tbz2");
    let decoded = Tbz2::decode(&fs::read(package).unwrap()).unwrap();
    let mut hardlink = false;
    let mut archived_fifo = false;
    for entry in tar::Archive::new(decoded.image.as_slice())
        .entries()
        .unwrap()
    {
        let entry = entry.unwrap();
        hardlink |= entry.header().entry_type().is_hard_link();
        archived_fifo |= entry.header().entry_type().is_fifo();
    }
    assert!(hardlink);
    assert!(archived_fifo);

    let request = diverge::parse(["--usepkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;
    session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();
    let extracted = root
        .path()
        .join("var/tmp/diverge-binpkg/app-misc/hello-1/image");
    let first_metadata = fs::metadata(extracted.join("usr/lib/libhello.so")).unwrap();
    let second_metadata = fs::metadata(extracted.join("usr/lib/libhello-link.so")).unwrap();
    assert_eq!(first_metadata.ino(), second_metadata.ino());
    assert!(
        fs::symlink_metadata(extracted.join("run/hello.pipe"))
            .unwrap()
            .file_type()
            .is_fifo()
    );
    assert_eq!(
        get_xattr(&extracted.join("usr/lib/libhello.so"), "user.keep"),
        Some("preserved".to_string())
    );
    assert_eq!(
        get_xattr(&extracted.join("usr/lib/libhello.so"), "user.drop"),
        None
    );
}

#[test]
fn xpak_signing_remains_fail_closed() {
    let root = tempfile::tempdir().unwrap();
    let session = test_session(root.path(), "binpkg-signing");
    let image = root.path().join("source-image");
    write(&image.join("usr/bin/hello"), b"hello\n");
    let request = diverge::parse(["--buildpkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;

    let error = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap_err();
    assert!(error.to_string().contains("requires BINPKG_FORMAT=gpkg"));

    if !command_exists("gtar") {
        return;
    }
    let mut session = test_session(root.path(), "");
    emit(&session, &image);
    session.variables.insert(
        "FEATURES".to_string(),
        "binpkg-request-signature".to_string(),
    );
    let request = diverge::parse(["--usepkgonly", "app-misc/hello"]).unwrap();
    let error = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("no binary package") || message.contains("no visible package"),
        "{message}"
    );
}

fn test_session(root: &Path, features: &str) -> Session {
    let mut available = PackageDb::new();
    available.insert(
        "app-misc/hello-1",
        PackageMetadata {
            slot: Some("0".to_string()),
            repo: Some("gentoo".to_string()),
            eapi: Some("8".to_string()),
            keywords: vec!["amd64".to_string()],
            ..PackageMetadata::default()
        },
    );
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        calling_environment: Default::default(),
        variables: HashMap::from([
            ("ARCH".to_string(), "amd64".to_string()),
            ("BINPKG_COMPRESS".to_string(), "none".to_string()),
            ("BINPKG_FORMAT".to_string(), "xpak".to_string()),
            ("FEATURES".to_string(), features.to_string()),
        ]),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    }
}

fn emit(session: &Session, image: &Path) {
    let request = diverge::parse(["--buildpkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;
    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.to_path_buf()))
        .unwrap();
    assert_eq!(report.packaged, ["app-misc/hello-1"]);
}

struct OkSpawner;

impl PhaseSpawner for OkSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            phase,
            success: true,
            message: None,
        }
    }
}

fn image_tar_fixture() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut bytes);
        let data = b"hello\n";
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        builder
            .append_data(&mut header, "usr/bin/hello", data.as_slice())
            .unwrap();
        builder.finish().unwrap();
    }
    bytes.resize(bytes.len().next_multiple_of(10 * 1024), 0);
    bytes
}

fn image_prefix(package: &[u8]) -> &[u8] {
    let metadata_len = u32::from_be_bytes(
        package[package.len() - 8..package.len() - 4]
            .try_into()
            .unwrap(),
    ) as usize;
    &package[..package.len() - metadata_len - 8]
}

fn raw_xpak(index: &[u8], data: &[u8]) -> Vec<u8> {
    let mut segment = b"XPAKPACK".to_vec();
    segment.extend_from_slice(&encodeint(index.len() as u32));
    segment.extend_from_slice(&encodeint(data.len() as u32));
    segment.extend_from_slice(index);
    segment.extend_from_slice(data);
    segment.extend_from_slice(b"XPAKSTOP");
    segment
}

fn metadata(package: &Path, key: &str) -> String {
    let metadata = Tbz2::metadata_from_bytes(&fs::read(package).unwrap()).unwrap();
    String::from_utf8(metadata[key].clone()).unwrap()
}

fn run_portage_python(script: &str, args: &[&Path]) {
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .args(args)
        .env(
            "PYTHONPATH",
            format!("{}/research/portage/lib", env!("CARGO_MANIFEST_DIR")),
        )
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "upstream Portage failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn command_exists(command: &str) -> bool {
    Command::new(command)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn gtar_supports_xattrs() -> bool {
    Command::new("gtar")
        .arg("--help")
        .output()
        .is_ok_and(|output| {
            output.status.success() && output.stdout.windows(8).any(|w| w == b"--xattrs")
        })
}

fn set_xattr(path: &Path, name: &str, value: &str) {
    assert!(
        Command::new("setfattr")
            .args(["-n", name, "-v", value, "--"])
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}

fn get_xattr(path: &Path, name: &str) -> Option<String> {
    let output = Command::new("getfattr")
        .args(["--only-values", "-n", name, "--"])
        .arg(path)
        .output()
        .unwrap();
    output.status.success().then(|| {
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_string()
    })
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}
