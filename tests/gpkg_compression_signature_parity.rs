use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use diverge::binrepo::{acquire_package, load_binrepos};
use diverge::gpkg::{Gpkg, GpkgCompression, GpkgError, GpkgSignaturePolicy, GpkgSigningConfig};
use diverge::manifest::checksum_str;

#[test]
fn rust_consumes_every_available_standard_compressed_upstream_gpkg() {
    let root = tempfile::tempdir().unwrap();
    for (name, program, _) in standard_compressors() {
        if Command::new(program).arg("--version").output().is_err() {
            continue;
        }
        let package = root.path().join(format!("hello-1-{name}.gpkg.tar"));
        create_upstream_gpkg(&package, name, None);

        let decoded = Gpkg::decode(&fs::read(package).unwrap()).unwrap();

        assert_eq!(
            decoded.metadata_str("CPV").as_deref(),
            Some("app-misc/hello-1"),
            "{name} metadata"
        );
        assert!(
            decoded
                .image
                .windows(b"hello from upstream\n".len())
                .any(|window| window == b"hello from upstream\n"),
            "{name} image"
        );
    }
}

#[test]
fn upstream_portage_consumes_every_available_standard_compressed_rust_gpkg() {
    let root = tempfile::tempdir().unwrap();
    let metadata = BTreeMap::from([
        ("CPV".to_string(), b"app-misc/hello-1".to_vec()),
        ("SLOT".to_string(), b"0".to_vec()),
        ("EAPI".to_string(), b"8".to_vec()),
    ]);
    let script = r#"
import os
import sys
import tempfile
from portage.gpkg import gpkg

class Settings(dict):
    features = set()
    def environ(self):
        return dict(os.environ)

settings = Settings(
    BINPKG_COMPRESS=sys.argv[2],
    BINPKG_COMPRESS_FLAGS="",
    PORTAGE_BZIP2_COMMAND="bzip2",
    PORTAGE_BUNZIP2_COMMAND="bzip2 -d",
    MAKEOPTS="-j1",
)
package = gpkg(settings, "hello-1", sys.argv[1], verify_signature=False)
assert package.get_metadata()["CPV"] == b"app-misc/hello-1"
with tempfile.TemporaryDirectory() as destination:
    package.decompress(destination)
    with open(os.path.join(destination, "usr", "bin", "hello"), "rb") as source:
        assert source.read() == b"hello from rust\n"
"#;
    for (name, program, compression) in standard_compressors() {
        if Command::new(program).arg("--version").output().is_err() {
            continue;
        }
        let package = root.path().join(format!("hello-1-{name}.gpkg.tar"));
        fs::write(
            &package,
            Gpkg::new(metadata.clone(), image_tar_fixture())
                .try_encode_with_compression(compression)
                .unwrap(),
        )
        .unwrap();
        run_portage_python(script, &[package.to_str().unwrap(), name]);
    }
}

#[test]
fn configured_verification_accepts_trusted_upstream_openpgp_package() {
    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let gpg_home = root.path().join("gnupg");
    fs::create_dir(&gpg_home).unwrap();
    fs::set_permissions(&gpg_home, fs::Permissions::from_mode(0o700)).unwrap();
    let status = Command::new("gpg")
        .args([
            "--homedir",
            gpg_home.to_str().unwrap(),
            "--batch",
            "--passphrase",
            "",
            "--quick-generate-key",
            "Diverge Test <diverge@example.invalid>",
            "ed25519",
            "sign",
            "0",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let keys = Command::new("gpg")
        .args([
            "--homedir",
            gpg_home.to_str().unwrap(),
            "--batch",
            "--with-colons",
            "--list-secret-keys",
        ])
        .output()
        .unwrap();
    assert!(keys.status.success());
    let fingerprint = String::from_utf8(keys.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("fpr:::::::::")?.strip_suffix(':'))
        .unwrap()
        .to_string();

    let binhost = root.path().join("binhost");
    let relative = "app-misc/hello-1.gpkg.tar";
    let package_path = binhost.join(relative);
    fs::create_dir_all(package_path.parent().unwrap()).unwrap();
    create_upstream_gpkg(&package_path, "gzip", Some((&gpg_home, &fingerprint)));
    let package = fs::read(&package_path).unwrap();
    fs::write(
        binhost.join("Packages"),
        format!(
            "VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 1\n\nCPV: app-misc/hello-1\nPATH: {relative}\nSIZE: {}\nSHA512: {}\n\n",
            package.len(),
            checksum_str(&package, "SHA512").unwrap(),
        ),
    )
    .unwrap();
    let config = root.path().join("etc/portage/binrepos.conf");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        config,
        format!(
            "[signed]\nsync-uri = file://{}\nverify-signature = true\n",
            binhost.display()
        ),
    )
    .unwrap();
    let variables = HashMap::from([
        (
            "BINPKG_GPG_VERIFY_BASE_COMMAND".to_string(),
            "/usr/bin/gpg --verify --batch --no-tty --no-auto-check-trustdb --status-fd 2 [PORTAGE_CONFIG] [SIGNATURE]".to_string(),
        ),
        (
            "BINPKG_GPG_VERIFY_GPG_HOME".to_string(),
            gpg_home.display().to_string(),
        ),
    ]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();

    let acquired = acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir"))
        .unwrap()
        .unwrap();

    assert_eq!(fs::read(acquired).unwrap(), package);

    let public_key = Command::new("gpg")
        .args([
            "--homedir",
            gpg_home.to_str().unwrap(),
            "--batch",
            "--export",
            &fingerprint,
        ])
        .output()
        .unwrap();
    assert!(public_key.status.success());
    let public_key_path = root.path().join("signer.gpg");
    fs::write(&public_key_path, public_key.stdout).unwrap();
    let untrusted_home = root.path().join("untrusted-gnupg");
    fs::create_dir(&untrusted_home).unwrap();
    fs::set_permissions(&untrusted_home, fs::Permissions::from_mode(0o700)).unwrap();
    let imported = Command::new("gpg")
        .args([
            "--homedir",
            untrusted_home.to_str().unwrap(),
            "--batch",
            "--import",
            public_key_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(imported.status.success());
    let untrusted_variables = HashMap::from([
        (
            "BINPKG_GPG_VERIFY_BASE_COMMAND".to_string(),
            "/usr/bin/gpg --verify --batch --no-tty --no-auto-check-trustdb --status-fd 2 [PORTAGE_CONFIG] [SIGNATURE]".to_string(),
        ),
        (
            "BINPKG_GPG_VERIFY_GPG_HOME".to_string(),
            untrusted_home.display().to_string(),
        ),
    ]);
    let untrusted_repos = load_binrepos(root.path(), root.path(), &untrusted_variables).unwrap();
    // BinpkgFetcher and BinpkgVerifier check only the index's size and
    // digests; Binpkg._unpack_metadata's gpkg._verify_binpkg checks the
    // signature (Binpkg.py:347-349), where an untrusted key fails
    // (_check_gpg_status, gpkg.py:590-612).
    let fetched = acquire_package(
        &untrusted_repos,
        "app-misc/hello-1",
        &root.path().join("untrusted-pkgdir"),
    )
    .unwrap()
    .unwrap();
    let error = Gpkg::verify_openpgp_with_policy(
        &fs::read(fetched).unwrap(),
        &untrusted_repos[0].gpg_verify_command,
        &untrusted_home,
        GpkgSignaturePolicy::Require,
    )
    .unwrap_err();
    assert!(matches!(error, GpkgError::GpgRejected(_)), "{error}");
}

#[test]
fn configured_verification_rejects_an_unsigned_package_when_it_is_unpacked() {
    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    let relative = "app-misc/hello-1.gpkg.tar";
    let package = Gpkg::new(
        BTreeMap::from([("CPV".to_string(), b"app-misc/hello-1".to_vec())]),
        image_tar_fixture(),
    )
    .encode();
    fs::create_dir_all(binhost.join("app-misc")).unwrap();
    fs::write(binhost.join(relative), &package).unwrap();
    fs::write(
        binhost.join("Packages"),
        format!(
            "VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 1\n\nCPV: app-misc/hello-1\nPATH: {relative}\nSIZE: {}\nSHA512: {}\n\n",
            package.len(),
            checksum_str(&package, "SHA512").unwrap(),
        ),
    )
    .unwrap();
    let config = root.path().join("etc/portage/binrepos.conf");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        config,
        format!(
            "[signed]\nsync-uri = file://{}\nverify-signature = true\n",
            binhost.display()
        ),
    )
    .unwrap();
    let variables = HashMap::from([(
        "BINPKG_GPG_VERIFY_GPG_HOME".to_string(),
        root.path().join("gnupg").display().to_string(),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");

    // The fetch keeps the package (BinpkgFetcher, BinpkgVerifier); the
    // unpack hands its unsigned Manifest to GnuPG, which finds no OpenPGP
    // data (gpkg.py:1749-1761).
    let fetched = acquire_package(&repos, "app-misc/hello-1", &pkgdir)
        .unwrap()
        .unwrap();
    assert!(repos[0].verify_signature);
    let gpg_home = root.path().join("gnupg");
    fs::create_dir(&gpg_home).unwrap();
    fs::set_permissions(&gpg_home, fs::Permissions::from_mode(0o700)).unwrap();
    match Gpkg::verify_openpgp_with_policy(
        &fs::read(fetched).unwrap(),
        &repos[0].gpg_verify_command,
        &gpg_home,
        GpkgSignaturePolicy::Require,
    ) {
        Err(GpkgError::GpgRejected(lines)) => assert!(
            lines.iter().any(|line| line.starts_with("[GNUPG:] NODATA")),
            "{lines:?}"
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn rust_emits_a_portage_compatible_signed_gpkg() {
    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (gpg_home, fingerprint) = generate_signing_key(root.path());
    let signing = GpkgSigningConfig {
        command_template: "/usr/bin/gpg --sign --armor --batch --no-tty --yes [PORTAGE_CONFIG]"
            .to_string(),
        gpg_home: gpg_home.clone(),
        key: fingerprint,
        digest: "SHA512".to_string(),
    };
    let package = Gpkg::new(
        BTreeMap::from([
            ("CPV".to_string(), b"app-misc/hello-1".to_vec()),
            ("SLOT".to_string(), b"0".to_vec()),
            ("EAPI".to_string(), b"8".to_vec()),
        ]),
        image_tar_fixture(),
    )
    .try_encode_signed(GpkgCompression::Gzip, &signing)
    .unwrap();
    let package_path = root.path().join("hello-1.gpkg.tar");
    fs::write(&package_path, &package).unwrap();

    Gpkg::verify_openpgp(
        &package,
        "/usr/bin/gpg --verify --batch --no-tty --no-auto-check-trustdb --status-fd 2 [PORTAGE_CONFIG] [SIGNATURE]",
        &gpg_home,
    )
    .unwrap();

    let script = r#"
import os
import sys
import tempfile
from portage.gpkg import gpkg

class Settings(dict):
    features = {"binpkg-request-signature"}
    def environ(self):
        return dict(os.environ)

settings = Settings(
    BINPKG_COMPRESS="gzip",
    BINPKG_GPG_VERIFY_BASE_COMMAND="/usr/bin/gpg --verify --batch --no-tty --no-auto-check-trustdb --status-fd 2 [PORTAGE_CONFIG] [SIGNATURE]",
    BINPKG_GPG_VERIFY_GPG_HOME=sys.argv[2],
)
package = gpkg(settings, "hello-1", sys.argv[1], verify_signature=True)
assert package.get_metadata()["CPV"] == b"app-misc/hello-1"
with tempfile.TemporaryDirectory() as destination:
    package.decompress(destination)
    with open(os.path.join(destination, "usr", "bin", "hello"), "rb") as source:
        assert source.read() == b"hello from rust\n"
"#;
    run_portage_python(
        script,
        &[package_path.to_str().unwrap(), gpg_home.to_str().unwrap()],
    );
}

#[test]
fn signing_rejects_a_non_argument_placeholder() {
    let package = Gpkg::new(
        BTreeMap::from([("CPV".to_string(), b"app-misc/hello-1".to_vec())]),
        image_tar_fixture(),
    );
    let signing = GpkgSigningConfig {
        command_template: "gpg [PORTAGE_CONFIG]suffix".to_string(),
        gpg_home: "/tmp/unused".into(),
        key: "unused".to_string(),
        digest: "SHA512".to_string(),
    };

    let error = package
        .try_encode_signed(GpkgCompression::None, &signing)
        .unwrap_err();

    assert!(error.to_string().contains("placeholder"), "{error}");
}

fn create_upstream_gpkg(
    package: &std::path::Path,
    compression: &str,
    signing: Option<(&std::path::Path, &str)>,
) {
    let script = r#"
import os
import sys
import tempfile
from portage.gpkg import gpkg

class Settings(dict):
    def __init__(self, values, signing):
        super().__init__(values)
        self.features = {"binpkg-signing"} if signing else set()
    def environ(self):
        return dict(os.environ)

signing = bool(sys.argv[3])
values = {
    "BINPKG_COMPRESS": sys.argv[2],
    "BINPKG_COMPRESS_FLAGS": "",
    "PORTAGE_BZIP2_COMMAND": "bzip2",
    "PORTAGE_BUNZIP2_COMMAND": "bzip2 -d",
    "MAKEOPTS": "-j1",
}
if signing:
    values.update({
        "BINPKG_GPG_SIGNING_BASE_COMMAND": "/usr/bin/gpg --sign --armor --batch --no-tty --yes [PORTAGE_CONFIG]",
        "BINPKG_GPG_SIGNING_DIGEST": "SHA512",
        "BINPKG_GPG_SIGNING_GPG_HOME": sys.argv[3],
        "BINPKG_GPG_SIGNING_KEY": sys.argv[4],
    })
with tempfile.TemporaryDirectory() as root:
    image = os.path.join(root, "image")
    os.makedirs(os.path.join(image, "usr", "bin"))
    with open(os.path.join(image, "usr", "bin", "hello"), "wb") as output:
        output.write(b"hello from upstream\n")
    package = gpkg(Settings(values, signing), "hello-1", sys.argv[1], verify_signature=False)
    package.compress(image, {"CPV": b"app-misc/hello-1", "SLOT": b"0", "EAPI": b"8"})
"#;
    let (home, key) = signing
        .map(|(home, key)| (home.to_str().unwrap(), key))
        .unwrap_or(("", ""));
    run_portage_python(script, &[package.to_str().unwrap(), compression, home, key]);
}

fn run_portage_python(script: &str, args: &[&str]) {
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

fn generate_signing_key(root: &std::path::Path) -> (std::path::PathBuf, String) {
    let gpg_home = root.join("signing-gnupg");
    fs::create_dir(&gpg_home).unwrap();
    fs::set_permissions(&gpg_home, fs::Permissions::from_mode(0o700)).unwrap();
    let status = Command::new("gpg")
        .args([
            "--homedir",
            gpg_home.to_str().unwrap(),
            "--batch",
            "--passphrase",
            "",
            "--quick-generate-key",
            "Diverge Emission Test <emission@example.invalid>",
            "ed25519",
            "sign",
            "0",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let keys = Command::new("gpg")
        .args([
            "--homedir",
            gpg_home.to_str().unwrap(),
            "--batch",
            "--with-colons",
            "--list-secret-keys",
        ])
        .output()
        .unwrap();
    assert!(keys.status.success());
    let fingerprint = String::from_utf8(keys.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("fpr:::::::::")?.strip_suffix(':'))
        .unwrap()
        .to_string();
    (gpg_home, fingerprint)
}

fn standard_compressors() -> [(&'static str, &'static str, GpkgCompression); 7] {
    [
        ("gzip", "gzip", GpkgCompression::Gzip),
        ("bzip2", "bzip2", GpkgCompression::Bzip2),
        ("lz4", "lz4", GpkgCompression::Lz4),
        ("lzip", "lzip", GpkgCompression::Lzip),
        ("lzop", "lzop", GpkgCompression::Lzop),
        ("xz", "xz", GpkgCompression::Xz),
        ("zstd", "zstd", GpkgCompression::Zstd),
    ]
}

fn image_tar_fixture() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut bytes);
        let data = b"hello from rust\n";
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_uid(0);
        header.set_gid(0);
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
