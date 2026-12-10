use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::num::NonZeroU64;
use std::os::unix::fs::{MetadataExt, symlink};
use std::process::Command;

use diverge::binrepo::{
    BinRepoError,
    BinaryPackageRole,
    BinaryRepositoryPolicy,
    BinarySelectionInput,
    BinpkgEmitOptions,
    EbuildAvailability,
    PackagesIndex,
    acquire_package,
    emit_gpkg,
    emit_tbz2,
    generate_packages_index,
    load_binrepos,
};
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::gpkg::{Gpkg, GpkgSignaturePolicy};
use diverge::manifest::checksum_str;
use diverge::tbz2::{Tbz2, Tbz2Compression};

const PACKAGES_V0: &str = "\
VERSION: 0
TIMESTAMP: 1710000000
PACKAGES: 1
URI: file:///srv/binpkgs
CHOST: x86_64-pc-linux-gnu
REPO: gentoo

CPV: app-misc/hello-1
PATH: app-misc/hello-1.gpkg.tar
SIZE: 30720
MD5: 91c6d3f0f54a42560f19708d1164a1fd
SHA1: ed4e29f9642574ce2f94a5c9cc9cb3d51d728b56
DESC: upstream fixture
SLOT: 0

";

#[test]
fn packages_v0_parses_portage_stanzas_and_translated_keys() {
    let index = PackagesIndex::parse(PACKAGES_V0).unwrap();

    assert_eq!(index.header.get("VERSION").map(String::as_str), Some("0"));
    let package = index.package("app-misc/hello-1").unwrap();
    assert_eq!(package.path().unwrap(), "app-misc/hello-1.gpkg.tar");
    assert_eq!(package.size().unwrap(), 30_720);
    assert_eq!(package.get("DESCRIPTION"), Some("upstream fixture"));
    assert_eq!(package.get("repository"), Some("gentoo"));
    assert_eq!(package.get("CHOST"), Some("x86_64-pc-linux-gnu"));
}

#[test]
fn binrepos_conf_and_portage_binhost_merge_in_priority_order() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("etc/portage/binrepos.conf");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        &config,
        "\
[DEFAULT]
frozen = yes
verify-signature = false

[slow]
sync-uri = file:///srv/slow/
priority = 20
location = %(EROOT)s/var/cache/binhost/slow

[preferred]
sync-uri = file:///srv/preferred
priority = 5
verify-signature = true
",
    )
    .unwrap();
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        "file:///srv/legacy-a file:///srv/legacy-b/ file:///srv/preferred".to_string(),
    )]);

    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();

    assert_eq!(
        repos
            .iter()
            .map(|repo| repo.sync_uri.as_str())
            .collect::<Vec<_>>(),
        vec![
            "file:///srv/legacy-b",
            "file:///srv/legacy-a",
            "file:///srv/preferred",
            "file:///srv/slow",
        ]
    );
    assert!(repos[2].verify_signature);
    assert!(repos[3].frozen);
    assert_eq!(
        repos[3].location.as_deref(),
        Some(root.path().join("var/cache/binhost/slow").as_path())
    );
}

#[test]
fn acquisition_uses_descending_priority_and_falls_back_after_verification_failure() {
    let root = tempfile::tempdir().unwrap();
    let low = root.path().join("low");
    let high = root.path().join("high");
    write_binhost(&low, b"fallback package\n");
    write_binhost(&high, b"preferred package\n");
    write_file(
        &root.path().join("etc/portage/binrepos.conf"),
        format!(
            "[low]\nsync-uri = file://{}\npriority = 1\n\n[high]\nsync-uri = file://{}\npriority = 20\n",
            low.display(),
            high.display(),
        )
        .as_bytes(),
    );
    let repos = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap();

    let first = acquire_package(&repos, "app-misc/hello-1", &root.path().join("first"))
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(&first).unwrap(), b"preferred package\n");
    // Without PORTAGE_BINHOST a binrepos.conf repository keeps what it
    // fetched in ${EPREFIX}/var/cache/binhost/<name> (binrepo/config.py:
    // 161-168), where a later fetch would find it (bintree.download_required).
    assert_eq!(
        first,
        root.path()
            .join("var/cache/binhost/high/app-misc/hello-1.gpkg.tar")
    );
    fs::remove_dir_all(root.path().join("var/cache/binhost/high")).unwrap();

    fs::write(high.join("app-misc/hello-1.gpkg.tar"), b"corrupt\n").unwrap();
    let second = acquire_package(&repos, "app-misc/hello-1", &root.path().join("second"))
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(second).unwrap(), b"fallback package\n");
}

#[test]
fn typed_selection_preserves_build_instances_nobindeps_and_visibility_inputs() {
    let index = PackagesIndex::parse(
        "VERSION: 0\nTIMESTAMP: 1\nPACKAGES: 2\n\n\
         CPV: app-misc/hello-1\nPATH: app-misc/hello/hello-1-1.xpak\nBUILD_ID: 1\nBUILD_TIME: 20\n\n\
         CPV: app-misc/hello-1\nPATH: app-misc/hello/hello-1-2.gpkg.tar\nBUILD_ID: 2\nBUILD_TIME: 10\n\n",
    )
    .unwrap();
    let policy = BinaryRepositoryPolicy::default();
    let argument = BinarySelectionInput::new(
        "app-misc/hello-1",
        BinaryPackageRole::Argument,
        EbuildAvailability::Visible,
    );
    assert_eq!(
        index.select(argument, policy).unwrap().get("BUILD_ID"),
        Some("1"),
        "BUILD_TIME selects the newest compatible instance"
    );

    let build_two = argument.with_build_id(NonZeroU64::new(2).unwrap());
    assert_eq!(
        index.select(build_two, policy).unwrap().build_id(),
        NonZeroU64::new(2)
    );
    assert!(
        index
            .select(
                BinarySelectionInput::new(
                    "app-misc/hello-1",
                    BinaryPackageRole::Dependency,
                    EbuildAvailability::Visible,
                ),
                BinaryRepositoryPolicy {
                    nobindeps: true,
                    ..policy
                },
            )
            .is_none()
    );
    assert!(
        index
            .select(
                BinarySelectionInput::new(
                    "app-misc/hello-1",
                    BinaryPackageRole::Argument,
                    EbuildAvailability::Unavailable,
                ),
                BinaryRepositoryPolicy {
                    require_visible_ebuild: false,
                    ..policy
                },
            )
            .is_some()
    );
    assert!(
        index
            .select(
                BinarySelectionInput::new(
                    "app-misc/hello-1",
                    BinaryPackageRole::Argument,
                    EbuildAvailability::Unavailable,
                ),
                policy,
            )
            .is_none()
    );
    assert_eq!(
        index
            .select(
                argument,
                BinaryRepositoryPolicy {
                    signature: GpkgSignaturePolicy::Require,
                    ..policy
                },
            )
            .unwrap()
            .get("BUILD_ID"),
        Some("2"),
        "required signatures exclude XPAK instances"
    );
}

#[test]
fn bare_path_binhost_resolves_relative_header_uri_and_caches_typed_metadata() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost with spaces");
    let package = b"relative URI package\n";
    let relative = "app-misc/hello-1.gpkg.tar";
    write_file(&binhost.join("payloads").join(relative), package);
    let index = format!(
        "VERSION: 0\r\nTIMESTAMP: 1710000000\r\nPACKAGES: 1\r\nURI: payloads\r\n\r\nCPV: app-misc/hello-1\r\nPATH: {relative}\r\nSIZE: {}\r\nSHA512: {}\r\n\r\n",
        package.len(),
        checksum_str(package, "SHA512").unwrap(),
    );
    write_file(&binhost.join("Packages"), index.as_bytes());
    write_file(
        &root.path().join("etc/portage/binrepos.conf"),
        format!("[local]\nsync-uri = {}\n", binhost.display()).as_bytes(),
    );
    let repos = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap();

    let acquired = acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir"))
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(acquired).unwrap(), package);

    let cached = PackagesIndex::parse(&fs::read_to_string(&repos[0].index_cache).unwrap()).unwrap();
    let metadata = cached.cache_metadata().unwrap();
    assert_eq!(metadata.timestamp, 1_710_000_000);
    assert!(metadata.downloaded_at.is_some());
}

#[test]
fn file_binhost_acquires_verified_index_path_into_pkgdir() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    let remote_package = binhost.join("app-misc/hello-1.gpkg.tar");
    fs::create_dir_all(remote_package.parent().unwrap()).unwrap();
    fs::write(&remote_package, b"upstream gpkg fixture bytes\n").unwrap();
    fs::write(
        binhost.join("Packages"),
        "\
VERSION: 0
TIMESTAMP: 1710000000
PACKAGES: 1

CPV: app-misc/hello-1
PATH: app-misc/hello-1.gpkg.tar
SIZE: 28
MD5: 914de5ecbc8360ceb5451c444228acfc
SHA1: 346b1228d34ceea79583f72f0afc7513be0f87c8

",
    )
    .unwrap();
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        format!("file://{}", binhost.display()),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");

    let acquired = acquire_package(&repos, "app-misc/hello-1", &pkgdir)
        .unwrap()
        .unwrap();

    assert_eq!(acquired, pkgdir.join("app-misc/hello-1.gpkg.tar"));
    assert_eq!(
        fs::read(acquired).unwrap(),
        b"upstream gpkg fixture bytes\n"
    );
}

#[test]
fn file_binhost_rejects_corruption_without_writing_pkgdir() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    fs::create_dir_all(binhost.join("app-misc")).unwrap();
    fs::write(
        binhost.join("app-misc/hello-1.gpkg.tar"),
        b"upstream gpkg fixture byteS\n",
    )
    .unwrap();
    fs::write(
        binhost.join("Packages"),
        PACKAGES_V0
            .replace(
                "file:///srv/binpkgs",
                &format!("file://{}", binhost.display()),
            )
            .replace("SIZE: 30720", "SIZE: 28"),
    )
    .unwrap();
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        format!("file://{}", binhost.display()),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");

    let error = acquire_package(&repos, "app-misc/hello-1", &pkgdir).unwrap_err();

    assert!(matches!(error, BinRepoError::ChecksumMismatch(_)));
    assert!(!pkgdir.join("app-misc/hello-1.gpkg.tar").exists());
}

#[test]
fn file_binhost_rejects_index_path_traversal() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    fs::create_dir_all(&binhost).unwrap();
    fs::write(
        binhost.join("Packages"),
        "\
VERSION: 0
TIMESTAMP: 1710000000
PACKAGES: 1

CPV: app-misc/hello-1
PATH: ../escape.gpkg.tar
SIZE: 1
MD5: 9dd4e461268c8034f5c8564e155c67a6

",
    )
    .unwrap();
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        format!("file://{}", binhost.display()),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();

    let error =
        acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir")).unwrap_err();

    assert!(matches!(error, BinRepoError::UnsafePath(_)));
    assert!(!root.path().join("escape.gpkg.tar").exists());
}

#[cfg(unix)]
#[test]
fn file_binhost_rejects_an_existing_destination_symlink() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    let package = b"symlink target package\n";
    write_binhost(&binhost, package);
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        format!("file://{}", binhost.display()),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");
    let destination = pkgdir.join("app-misc/hello-1.gpkg.tar");
    let outside = root.path().join("outside.gpkg.tar");
    write_file(&outside, package);
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    symlink(&outside, &destination).unwrap();

    let error = acquire_package(&repos, "app-misc/hello-1", &pkgdir).unwrap_err();
    assert!(matches!(error, BinRepoError::UnsafePath(_)));
    assert_eq!(fs::read(outside).unwrap(), package);
}

#[test]
fn emitters_reject_a_symlinked_category_without_touching_outside_packages() {
    let root = tempfile::tempdir().unwrap();
    let pkgdir = root.path().join("pkgdir");
    let outside = root.path().join("outside");
    fs::create_dir_all(&pkgdir).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let outside_gpkg = outside.join("hello-1.gpkg.tar");
    let outside_tbz2 = outside.join("hello-1.tbz2");
    fs::write(&outside_gpkg, b"outside gpkg\n").unwrap();
    fs::write(&outside_tbz2, b"outside tbz2\n").unwrap();
    symlink(&outside, pkgdir.join("app-misc")).unwrap();
    let metadata = BTreeMap::from([("CPV".to_string(), b"app-misc/hello-1".to_vec())]);

    let gpkg_error = emit_gpkg(
        &pkgdir,
        Gpkg::new(metadata.clone(), Vec::new()),
        &BinpkgEmitOptions::default(),
    )
    .unwrap_err();
    let tbz2_error = emit_tbz2(
        &pkgdir,
        Tbz2::new(metadata, Vec::new()),
        Tbz2Compression::None,
        &BinpkgEmitOptions::default(),
    )
    .unwrap_err();

    assert!(matches!(gpkg_error, BinRepoError::UnsafePath(_)));
    assert!(matches!(tbz2_error, BinRepoError::UnsafePath(_)));
    assert_eq!(fs::read(outside_gpkg).unwrap(), b"outside gpkg\n");
    assert_eq!(fs::read(outside_tbz2).unwrap(), b"outside tbz2\n");
    assert!(!pkgdir.join("Packages").exists());
}

#[test]
fn index_generation_rejects_a_symlinked_pkgdir_without_touching_outside_index() {
    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside");
    let pkgdir = root.path().join("pkgdir");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("Packages"), b"outside index\n").unwrap();
    symlink(&outside, &pkgdir).unwrap();

    let error = generate_packages_index(&pkgdir, BTreeMap::new(), false).unwrap_err();

    assert!(matches!(error, BinRepoError::UnsafePath(_)));
    assert_eq!(
        fs::read(outside.join("Packages")).unwrap(),
        b"outside index\n"
    );
}

#[test]
fn rust_consumes_unsigned_uncompressed_upstream_gpkg() {
    let root = tempfile::tempdir().unwrap();
    let package = root.path().join("hello-1.gpkg.tar");
    let script = r#"
import os
import sys
import tempfile
from portage.gpkg import gpkg

class Settings(dict):
    features = set()
    def environ(self):
        return dict(os.environ)

with tempfile.TemporaryDirectory() as root:
    image = os.path.join(root, "image")
    os.makedirs(os.path.join(image, "usr", "bin"))
    with open(os.path.join(image, "usr", "bin", "hello"), "wb") as output:
        output.write(b"hello from upstream\n")
    package = gpkg(
        Settings(BINPKG_COMPRESS="none"),
        "hello-1",
        sys.argv[1],
        verify_signature=False,
    )
    package.compress(
        image,
        {"CPV": b"app-misc/hello-1", "SLOT": b"0", "EAPI": b"8"},
    )
"#;
    let status = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&package)
        .env(
            "PYTHONPATH",
            format!("{}/research/portage/lib", env!("CARGO_MANIFEST_DIR")),
        )
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .status()
        .unwrap();
    assert!(status.success());

    let decoded = Gpkg::decode(&fs::read(package).unwrap()).unwrap();

    assert_eq!(
        decoded.metadata_str("CPV").as_deref(),
        Some("app-misc/hello-1")
    );
    assert_eq!(decoded.metadata_str("SLOT").as_deref(), Some("0"));
    assert!(
        decoded
            .image
            .windows(b"hello from upstream\n".len())
            .any(|window| window == b"hello from upstream\n")
    );
}

#[test]
fn upstream_portage_consumes_unsigned_uncompressed_rust_gpkg() {
    let root = tempfile::tempdir().unwrap();
    let package = root.path().join("hello-1.gpkg.tar");
    let metadata = BTreeMap::from([
        ("CPV".to_string(), b"app-misc/hello-1".to_vec()),
        ("SLOT".to_string(), b"0".to_vec()),
        ("EAPI".to_string(), b"8".to_vec()),
    ]);
    fs::write(&package, Gpkg::new(metadata, image_tar_fixture()).encode()).unwrap();
    let script = r#"
import os
import sys
import tempfile
from portage.gpkg import gpkg

class Settings(dict):
    features = set()
    def environ(self):
        return dict(os.environ)

package = gpkg(
    Settings(BINPKG_COMPRESS="none"),
    "hello-1",
    sys.argv[1],
    verify_signature=False,
)
metadata = package.get_metadata()
assert metadata["CPV"] == b"app-misc/hello-1"
assert metadata["SLOT"] == b"0"
with tempfile.TemporaryDirectory() as destination:
    package.decompress(destination)
    with open(os.path.join(destination, "usr", "bin", "hello"), "rb") as source:
        assert source.read() == b"hello from rust\n"
"#;

    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&package)
        .env(
            "PYTHONPATH",
            format!("{}/research/portage/lib", env!("CARGO_MANIFEST_DIR")),
        )
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "upstream rejected Rust gpkg:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn image_tar_fixture() -> Vec<u8> {
    let owner = fs::metadata(".").unwrap();
    let mut bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut bytes);
        let data = b"hello from rust\n";
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_uid(u64::from(owner.uid()));
        header.set_gid(u64::from(owner.gid()));
        header.set_mtime(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder
            .append_data(&mut header, "image/usr/bin/hello", data.as_slice())
            .unwrap();
        builder.finish().unwrap();
    }
    bytes.resize(bytes.len().next_multiple_of(10 * 1024), 0);
    bytes
}

#[derive(Default)]
struct BinaryOnlySpawner;

impl PhaseSpawner for BinaryOnlySpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        let success = matches!(phase, Phase::PkgPreinst | Phase::PkgPostinst);
        PhaseOutcome {
            exit_code: None,
            phase,
            success,
            message: (!success).then(|| "source build must not run".to_string()),
        }
    }
}

#[test]
fn session_getbinpkg_acquires_and_merges_file_binhost_gpkg() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    write_file(&repo.join("profiles/repo_name"), b"gentoo\n");
    write_file(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write_file(
        &root.path().join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()).as_bytes(),
    );

    let binhost = root.path().join("remote-binhost");
    let relative = "app-misc/hello/hello-1-1.gpkg.tar";
    let package = Gpkg::new(
        BTreeMap::from([
            ("CPV".to_string(), b"app-misc/hello-1".to_vec()),
            ("SLOT".to_string(), b"0".to_vec()),
            ("EAPI".to_string(), b"8".to_vec()),
            ("KEYWORDS".to_string(), b"amd64".to_vec()),
        ]),
        image_tar_fixture(),
    )
    .encode();
    write_file(&binhost.join(relative), &package);
    write_file(
        &binhost.join("Packages"),
        format!(
            "VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 1\n\nCPV: app-misc/hello-1\nPATH: {relative}\nSIZE: {}\nMD5: {}\nSHA1: {}\nSLOT: 0\nEAPI: 8\nKEYWORDS: amd64\n\n",
            package.len(),
            checksum_str(&package, "MD5").unwrap(),
            checksum_str(&package, "SHA1").unwrap(),
        )
        .as_bytes(),
    );
    write_file(
        &root.path().join("etc/portage/make.conf"),
        format!(
            "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nPKGDIR=/custom/pkgdir\nPORTAGE_BINHOST=file://{}\n",
            binhost.display()
        )
        .as_bytes(),
    );

    let session = diverge::session::Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--getbinpkg=y", "app-misc/hello"]).unwrap();
    let mut spawner = BinaryOnlySpawner;
    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(report.merged, ["app-misc/hello-1"]);
    assert_eq!(
        fs::read(root.path().join("usr/bin/hello")).unwrap(),
        b"hello from rust\n"
    );
    assert_eq!(
        fs::read(root.path().join("custom/pkgdir").join(relative)).unwrap(),
        package
    );
}

fn write_file(path: &std::path::Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn write_binhost(root: &std::path::Path, package: &[u8]) {
    let relative = "app-misc/hello-1.gpkg.tar";
    write_file(&root.join(relative), package);
    write_file(
        &root.join("Packages"),
        format!(
            "VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 1\n\nCPV: app-misc/hello-1\nPATH: {relative}\nSIZE: {}\nSHA512: {}\n\n",
            package.len(),
            checksum_str(package, "SHA512").unwrap(),
        )
        .as_bytes(),
    );
}
