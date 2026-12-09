//! Observable ports of:
//! - `research/portage/lib/portage/tests/gpkg/test_gpkg_gpg.py`
//! - `research/portage/lib/portage/tests/gpkg/test_gpkg_gpg_emerge.py`
//! - `research/portage/lib/portage/tests/gpkg/test_gpkg_metadata_update.py`
//! - `research/portage/lib/portage/tests/gpkg/test_gpkg_metadata_url.py`
//! - `research/portage/lib/portage/tests/gpkg/test_gpkg_path.py`
//! - `research/portage/lib/portage/tests/gpkg/test_gpkg_size.py`
//! - `research/portage/lib/portage/tests/gpkg/test_gpkg_stream.py`

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::ops::RangeInclusive;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};

use diverge::gpkg::{
    Gpkg,
    GpkgCompression,
    GpkgError,
    GpkgImageStats,
    GpkgSignaturePolicy,
    GpkgSigningConfig,
    GpkgTarFormat,
};

#[test]
fn stream_adapters_copy_incrementally_with_and_without_a_filter() {
    let data = (0..1024 * 1024)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();

    let mut direct = ShortWriter::new(97);
    let copied = GpkgCompression::None
        .compress_stream(ChunkedReader::new(data.clone(), 113), &mut direct)
        .unwrap();
    assert_eq!(copied, data.len() as u64);
    assert_eq!(direct.bytes, data);

    let mut compressed = ShortWriter::new(89);
    GpkgCompression::Gzip
        .compress_stream(ChunkedReader::new(data.clone(), 127), &mut compressed)
        .unwrap();
    assert_ne!(compressed.bytes, data);

    let mut decompressed = ShortWriter::new(83);
    GpkgCompression::Gzip
        .decompress_stream(ChunkedReader::new(compressed.bytes, 109), &mut decompressed)
        .unwrap();
    assert_eq!(decompressed.bytes, data);

    assert!(matches!(
        GpkgCompression::Gzip.decompress_stream(Cursor::new(b"not gzip"), Vec::new()),
        Err(GpkgError::ExternalTool(_))
    ));
}

#[test]
fn image_stats_match_portage_path_link_and_sparse_size_accounting() {
    let temp = tempfile::tempdir().unwrap();

    let short = temp.path().join("short");
    let short_path = "aaaabbbb/ccccdddd/eeeeffff/gggghhhh/iiiijjjj/kkkkllll/\
                      mmmmnnnn/oooopppp/qqqqrrrr/sssstttt";
    sparse_file(&short.join(short_path).join("test"), 1_048_576);
    assert_stats(
        &short,
        GpkgImageStats {
            max_prefix_length: 95,
            max_name_length: 4,
            max_link_length: 0,
            max_file_size: 1_048_576,
            total_file_size: 1_048_576,
        },
        (GpkgTarFormat::Ustar, GpkgTarFormat::Ustar),
    );

    let long = temp.path().join("long");
    let long_path = "aaaabbbb/ccccdddd/eeeeffff/gggghhhh/iiiijjjj/kkkkllll/\
                     mmmmnnnn/oooopppp/qqqqrrrr/sssstttt/uuuuvvvv/wwwwxxxx/\
                     yyyyzzzz/00001111/22223333/44445555/66667777/88889999/\
                     aaaabbbb/ccccdddd/eeeeffff/gggghhhh/iiiijjjj/kkkkllll/\
                     mmmmnnnn/oooopppp/qqqqrrrr/sssstttt/uuuuvvvv/wwwwxxxx/\
                     yyyyzzzz/00001111/22223333/44445555/66667777/88889999";
    sparse_file(&long.join(long_path).join("test"), 1_048_576);
    assert_stats(
        &long,
        GpkgImageStats {
            max_prefix_length: 329,
            max_name_length: 4,
            max_link_length: 0,
            max_file_size: 1_048_576,
            total_file_size: 1_048_576,
        },
        (GpkgTarFormat::Ustar, GpkgTarFormat::Gnu),
    );

    let unicode = temp.path().join("unicode");
    sparse_file(
        &unicode
            .join("中文测试/日本語テスト/한국어시험")
            .join("test"),
        1_048_576,
    );
    assert_stats(
        &unicode,
        GpkgImageStats {
            max_prefix_length: 53,
            max_name_length: 4,
            max_link_length: 0,
            max_file_size: 1_048_576,
            total_file_size: 1_048_576,
        },
        (GpkgTarFormat::Ustar, GpkgTarFormat::Ustar),
    );

    let links = temp.path().join("links");
    fs::create_dir(&links).unwrap();
    symlink(
        "aaaabbbb/ccccdddd/eeeeffff/gggghhhh/iiiijjjj/kkkkllll/\
         mmmmnnnn/oooopppp/qqqqrrrr/sssstttt/uuuuvvvv/wwwwxxxx/\
         yyyyzzzz/00001111/22223333/44445555/66667777/88889999/test",
        links.join("a_long_symlink"),
    )
    .unwrap();
    assert_stats(
        &links,
        GpkgImageStats {
            max_prefix_length: 0,
            max_name_length: 14,
            max_link_length: 166,
            max_file_size: 0,
            total_file_size: 0,
        },
        (GpkgTarFormat::Ustar, GpkgTarFormat::Gnu),
    );

    let hardlinks = temp.path().join("hardlinks");
    let hardlink_path = "aaaabbbb/ccccdddd/eeeeffff/gggghhhh/iiiijjjj/kkkkllll/\
                         mmmmnnnn/oooopppp/qqqqrrrr/sssstttt/uuuuvvvv/wwwwxxxx";
    let hardlink_name = "test-A-B-C-D-E-F-G-H-I-J-K-L-M-N-O-P-Q-R-S-T-U-V-W-X-Y-Z\
                         A-B-C-D-E-F-G-H-I-J-K-L-M-N-O-P-Q-R-S-T-U-V-W-X-Y-Z\
                         A-B-C-D-E-F-G-H-I-J-K-L-M-N-O-P-Q-R-S-T-U-V-W-X-Y-Z";
    let source = hardlinks.join(hardlink_path).join("test");
    sparse_file(&source, 1_048_576);
    fs::hard_link(&source, hardlinks.join(hardlink_path).join(hardlink_name)).unwrap();
    assert_stats(
        &hardlinks,
        GpkgImageStats {
            max_prefix_length: 113,
            max_name_length: 158,
            max_link_length: 272,
            max_file_size: 1_048_576,
            total_file_size: 2_097_152,
        },
        (GpkgTarFormat::Ustar, GpkgTarFormat::Gnu),
    );

    let long_name = temp.path().join("long-name");
    let name_path = "aaaabbbb/ccccdddd/eeeeffff/gggghhhh/iiiijjjj/kkkkllll";
    let filename = "test1234567890\
                    A-B-C-D-E-F-G-H-I-J-K-L-M-N-O-P-Q-R-S-T-U-V-W-X-Y-Z\
                    A-B-C-D-E-F-G-H-I-J-K-L-M-N-O-P-Q-R-S-T-U-V-W-X-Y-Z\
                    A-B-C-D-E-F-G-H-I-J-K-L-M-N-O-P-Q-R-S-T-U-V-W-X-Y-Z";
    sparse_file(&long_name.join(name_path).join(filename), 1_048_576);
    assert_stats(
        &long_name,
        GpkgImageStats {
            max_prefix_length: 59,
            max_name_length: 167,
            max_link_length: 0,
            max_file_size: 1_048_576,
            total_file_size: 1_048_576,
        },
        (GpkgTarFormat::Ustar, GpkgTarFormat::Gnu),
    );

    let sparse = temp.path().join("sparse");
    sparse_file(&sparse.join("test"), 10_737_418_240);
    assert_stats(
        &sparse,
        GpkgImageStats {
            max_prefix_length: 0,
            max_name_length: 4,
            max_link_length: 0,
            max_file_size: 10_737_418_240,
            total_file_size: 10_737_418_240,
        },
        (GpkgTarFormat::Gnu, GpkgTarFormat::Gnu),
    );
}

#[test]
fn ranged_metadata_and_atomic_updates_interoperate_with_portage() {
    let temp = tempfile::tempdir().unwrap();
    let package_path = temp.path().join("test.gpkg.tar");
    create_upstream_gpkg(&package_path);

    let package_bytes = fs::read(&package_path).unwrap();
    let mut ranges = Vec::new();
    let metadata = Gpkg::metadata_from_range_fetch(
        |range| {
            ranges.push(range.clone());
            Ok(slice_range(&package_bytes, range))
        },
        "unused",
        temp.path(),
        GpkgSignaturePolicy::Ignore,
    )
    .unwrap();
    assert_eq!(metadata.get("test1"), Some(&b"upstream metadata".to_vec()));
    assert_eq!(metadata.get("test2").map(Vec::len), Some(102_400));
    assert_eq!(ranges[0], 0..=51_200);
    assert!(
        ranges.len() >= 2,
        "large metadata must trigger a second range"
    );
    assert_eq!(*ranges[1].start(), 51_201);
    assert!((*ranges.last().unwrap().end() as usize) < package_bytes.len());

    let mut calls = 0;
    let oversized_range = Gpkg::metadata_from_range_fetch(
        |range| {
            calls += 1;
            let mut bytes = slice_range(&package_bytes, range);
            if calls > 1 {
                bytes.push(0);
            }
            Ok(bytes)
        },
        "unused",
        temp.path(),
        GpkgSignaturePolicy::Ignore,
    );
    assert!(matches!(oversized_range, Err(GpkgError::Malformed(_))));

    let original_image = Gpkg::decode(&package_bytes).unwrap().image;
    let replacement = BTreeMap::from([
        ("CPV".to_string(), b"app-misc/test-1".to_vec()),
        ("test3".to_string(), b"replacement".to_vec()),
    ]);
    Gpkg::update_metadata_file(&package_path, replacement.clone(), None).unwrap();
    let updated = Gpkg::decode(&fs::read(&package_path).unwrap()).unwrap();
    assert_eq!(updated.metadata, replacement);
    assert_eq!(updated.image, original_image);
    assert_portage_reads_updated_package(&package_path);
}

#[test]
fn signature_policy_enforces_missing_invalid_unknown_and_untrusted_failures() {
    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }
    assert_eq!(
        GpkgSignaturePolicy::from_portage(None, false, false),
        GpkgSignaturePolicy::VerifyIfPresent
    );
    assert_eq!(
        GpkgSignaturePolicy::from_portage(Some(true), false, false),
        GpkgSignaturePolicy::Require
    );
    assert_eq!(
        GpkgSignaturePolicy::from_portage(Some(false), false, false),
        GpkgSignaturePolicy::Ignore
    );
    assert_eq!(
        GpkgSignaturePolicy::from_portage(Some(false), true, true),
        GpkgSignaturePolicy::Require
    );
    assert_eq!(
        GpkgSignaturePolicy::from_portage(Some(true), false, true),
        GpkgSignaturePolicy::Ignore
    );

    let temp = tempfile::tempdir().unwrap();
    let (signing_home, fingerprint) = generate_signing_key(temp.path());
    let signing = signing_config(&signing_home, &fingerprint);
    let verify_command = verify_command();
    let package = Gpkg::new(
        BTreeMap::from([("CPV".to_string(), b"app-misc/test-1".to_vec())]),
        image_tar(),
    );
    let unsigned = package.encode();
    // _verify_binpkg hands an unsigned Manifest to GnuPG when signatures are
    // requested (gpkg.py:1749-1761), which finds no OpenPGP data in it.
    match Gpkg::verify_openpgp_with_policy(
        &unsigned,
        verify_command,
        &signing_home,
        GpkgSignaturePolicy::Require,
    ) {
        Err(GpkgError::GpgRejected(lines)) => assert!(
            lines.iter().any(|line| line.starts_with("[GNUPG:] NODATA")),
            "{lines:?}"
        ),
        other => panic!("{other:?}"),
    }
    Gpkg::verify_openpgp_with_policy(
        &unsigned,
        verify_command,
        &signing_home,
        GpkgSignaturePolicy::VerifyIfPresent,
    )
    .unwrap();

    let signed = package
        .try_encode_signed(GpkgCompression::Gzip, &signing)
        .unwrap();
    Gpkg::verify_openpgp_with_policy(
        &signed,
        verify_command,
        &signing_home,
        GpkgSignaturePolicy::VerifyIfPresent,
    )
    .unwrap();
    Gpkg::verify_openpgp_with_policy(&signed, "unused", temp.path(), GpkgSignaturePolicy::Ignore)
        .unwrap();

    let without_signatures = remove_detached_signatures(&signed);
    assert!(matches!(
        Gpkg::verify_openpgp_with_policy(
            &without_signatures,
            verify_command,
            &signing_home,
            GpkgSignaturePolicy::VerifyIfPresent,
        ),
        Err(GpkgError::MissingSignature(_))
    ));

    let mut invalid_manifest = signed.clone();
    let manifest_data = find(&invalid_manifest, b"DATA ").unwrap();
    invalid_manifest[manifest_data + 5] ^= 1;
    assert!(matches!(
        Gpkg::verify_openpgp(&invalid_manifest, verify_command, &signing_home),
        Err(GpkgError::GpgRejected(_))
    ));

    let unknown_home = gpg_home(temp.path(), "unknown");
    assert!(matches!(
        Gpkg::verify_openpgp(&signed, verify_command, &unknown_home),
        Err(GpkgError::GpgRejected(_))
    ));

    let untrusted_home = gpg_home(temp.path(), "untrusted");
    import_public_key(&signing_home, &untrusted_home, &fingerprint);
    assert!(matches!(
        Gpkg::verify_openpgp(&signed, verify_command, &untrusted_home),
        Err(GpkgError::GpgRejected(_))
    ));

    let ranged = Gpkg::metadata_from_range_fetch(
        |range| Ok(slice_range(&signed, range)),
        verify_command,
        &unknown_home,
        GpkgSignaturePolicy::Require,
    );
    assert!(matches!(ranged, Err(GpkgError::GpgRejected(_))));

    let package_path = temp.path().join("signed.gpkg.tar");
    fs::write(&package_path, &signed).unwrap();
    let before = fs::read(&package_path).unwrap();
    assert!(matches!(
        Gpkg::update_metadata_file(
            &package_path,
            BTreeMap::from([("updated".to_string(), b"unsigned".to_vec())]),
            None,
        ),
        Err(GpkgError::SignedPackage(_))
    ));
    assert_eq!(fs::read(&package_path).unwrap(), before);

    let replacement = BTreeMap::from([
        ("CPV".to_string(), b"app-misc/test-1".to_vec()),
        ("updated".to_string(), b"signed".to_vec()),
    ]);
    Gpkg::update_metadata_file(&package_path, replacement.clone(), Some(&signing)).unwrap();
    let updated_bytes = fs::read(&package_path).unwrap();
    assert_eq!(Gpkg::decode(&updated_bytes).unwrap().metadata, replacement);
    Gpkg::verify_openpgp(&updated_bytes, verify_command, &signing_home).unwrap();
    assert_portage_verifies_signed_package(&package_path, &signing_home);

    let failing = GpkgSigningConfig {
        command_template: "/usr/bin/false [PORTAGE_CONFIG]".to_string(),
        ..signing
    };
    let before_failure = fs::read(&package_path).unwrap();
    assert!(matches!(
        Gpkg::update_metadata_file(
            &package_path,
            BTreeMap::from([("broken".to_string(), Vec::new())]),
            Some(&failing),
        ),
        Err(GpkgError::Signing(_))
    ));
    assert_eq!(fs::read(&package_path).unwrap(), before_failure);
}

fn assert_stats(root: &Path, expected: GpkgImageStats, formats: (GpkgTarFormat, GpkgTarFormat)) {
    let actual = GpkgImageStats::scan(root).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.tar_formats(), formats);
}

fn sparse_file(path: &Path, size: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::File::create(path).unwrap().set_len(size).unwrap();
}

struct ChunkedReader {
    data: Vec<u8>,
    position: usize,
    chunk: usize,
}

impl ChunkedReader {
    fn new(data: Vec<u8>, chunk: usize) -> Self {
        Self {
            data,
            position: 0,
            chunk,
        }
    }
}

impl Read for ChunkedReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let size = buffer
            .len()
            .min(self.chunk)
            .min(self.data.len().saturating_sub(self.position));
        buffer[..size].copy_from_slice(&self.data[self.position..self.position + size]);
        self.position += size;
        Ok(size)
    }
}

struct ShortWriter {
    bytes: Vec<u8>,
    chunk: usize,
}

impl ShortWriter {
    fn new(chunk: usize) -> Self {
        Self {
            bytes: Vec::new(),
            chunk,
        }
    }
}

impl Write for ShortWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let size = buffer.len().min(self.chunk);
        self.bytes.extend_from_slice(&buffer[..size]);
        Ok(size)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn slice_range(bytes: &[u8], range: RangeInclusive<u64>) -> Vec<u8> {
    let start = *range.start() as usize;
    if start >= bytes.len() {
        return Vec::new();
    }
    let end = (*range.end() as usize + 1).min(bytes.len());
    bytes[start..end].to_vec()
}

fn create_upstream_gpkg(path: &Path) {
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
    BINPKG_COMPRESS="gzip",
    BINPKG_COMPRESS_FLAGS="",
    PORTAGE_BZIP2_COMMAND="bzip2",
    PORTAGE_BUNZIP2_COMMAND="bzip2 -d",
    MAKEOPTS="-j1",
)
with tempfile.TemporaryDirectory() as root:
    image = os.path.join(root, "image")
    os.mkdir(image)
    with open(os.path.join(image, "payload"), "wb") as output:
        output.write(b"upstream image\n" * 65536)
    package = gpkg(settings, "test", sys.argv[1], verify_signature=False)
    package.compress(image, {
        "CPV": b"app-misc/test-1",
        "test1": b"upstream metadata",
        "test2": os.urandom(102400),
    })
"#;
    run_portage_python(script, &[path.to_str().unwrap()]);
}

fn assert_portage_reads_updated_package(path: &Path) {
    let script = r#"
import os
import sys
import tempfile
from portage.gpkg import gpkg

class Settings(dict):
    features = {"binpkg-ignore-signature"}
    def environ(self):
        return dict(os.environ)

package = gpkg(Settings(BINPKG_COMPRESS="gzip"), "test", sys.argv[1], verify_signature=False)
assert package.get_metadata() == {
    "CPV": b"app-misc/test-1",
    "test3": b"replacement",
}
with tempfile.TemporaryDirectory() as destination:
    package.decompress(destination)
    with open(os.path.join(destination, "payload"), "rb") as source:
        assert source.read() == b"upstream image\n" * 65536
"#;
    run_portage_python(script, &[path.to_str().unwrap()]);
}

fn assert_portage_verifies_signed_package(path: &Path, home: &Path) {
    let script = r#"
import os
import sys
from portage.gpkg import gpkg

class Settings(dict):
    features = {"binpkg-request-signature"}
    def environ(self):
        return dict(os.environ)

settings = Settings(
    BINPKG_COMPRESS="gzip",
    BINPKG_GPG_VERIFY_BASE_COMMAND="gpg --verify --batch --no-tty --no-auto-check-trustdb --status-fd 2 [PORTAGE_CONFIG] [SIGNATURE]",
    BINPKG_GPG_VERIFY_GPG_HOME=sys.argv[2],
)
package = gpkg(settings, "test-1", sys.argv[1], verify_signature=True)
assert package.get_metadata()["updated"] == b"signed"
"#;
    run_portage_python(script, &[path.to_str().unwrap(), home.to_str().unwrap()]);
}

fn run_portage_python(script: &str, arguments: &[&str]) {
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .args(arguments)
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

fn signing_config(home: &Path, fingerprint: &str) -> GpkgSigningConfig {
    GpkgSigningConfig {
        command_template: "gpg --sign --armor --batch --no-tty --yes [PORTAGE_CONFIG]".to_string(),
        gpg_home: home.to_path_buf(),
        key: fingerprint.to_string(),
        digest: "SHA512".to_string(),
    }
}

fn verify_command() -> &'static str {
    "gpg --verify --batch --no-tty --no-auto-check-trustdb --status-fd 2 [PORTAGE_CONFIG] [SIGNATURE]"
}

fn generate_signing_key(root: &Path) -> (std::path::PathBuf, String) {
    let home = gpg_home(root, "signing");
    let output = Command::new("gpg")
        .args([
            "--homedir",
            home.to_str().unwrap(),
            "--batch",
            "--passphrase",
            "",
            "--quick-generate-key",
            "Diverge Gpkg Parity <gpkg@example.invalid>",
            "ed25519",
            "sign",
            "0",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "gpg key generation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let keys = Command::new("gpg")
        .args([
            "--homedir",
            home.to_str().unwrap(),
            "--batch",
            "--with-colons",
            "--list-secret-keys",
        ])
        .output()
        .unwrap();
    let fingerprint = String::from_utf8(keys.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("fpr:::::::::")?.strip_suffix(':'))
        .unwrap()
        .to_string();
    (home, fingerprint)
}

fn gpg_home(root: &Path, name: &str) -> std::path::PathBuf {
    let home = root.join(name);
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    home
}

fn import_public_key(signing_home: &Path, target_home: &Path, fingerprint: &str) {
    let public = Command::new("gpg")
        .args([
            "--homedir",
            signing_home.to_str().unwrap(),
            "--batch",
            "--export",
            fingerprint,
        ])
        .output()
        .unwrap();
    assert!(public.status.success());
    let mut import = Command::new("gpg")
        .args([
            "--homedir",
            target_home.to_str().unwrap(),
            "--batch",
            "--import",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    import
        .stdin
        .take()
        .unwrap()
        .write_all(&public.stdout)
        .unwrap();
    assert!(import.wait().unwrap().success());
}

fn remove_detached_signatures(bytes: &[u8]) -> Vec<u8> {
    let mut archive = tar::Archive::new(Cursor::new(bytes));
    let mut output = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut output);
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap().to_string_lossy().ends_with(".sig") {
                continue;
            }
            let header = entry.header().clone();
            builder.append(&header, &mut entry).unwrap();
        }
        builder.finish().unwrap();
    }
    output.resize(output.len().next_multiple_of(10 * 1024), 0);
    output
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn image_tar() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut bytes);
        let data = b"signed image\n";
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder
            .append_data(&mut header, "image/payload", data.as_slice())
            .unwrap();
        builder.finish().unwrap();
    }
    bytes.resize(bytes.len().next_multiple_of(10 * 1024), 0);
    bytes
}
