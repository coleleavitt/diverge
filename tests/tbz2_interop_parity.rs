use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use diverge::tbz2::{Tbz2, Tbz2Compression, Tbz2Error};

#[test]
fn portage_reads_rust_emitted_tbz2() {
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("hello-1.tbz2");
    let metadata = BTreeMap::from([
        ("CPV".to_string(), b"app-misc/hello-1".to_vec()),
        ("SLOT".to_string(), b"0".to_vec()),
    ]);
    let bytes = Tbz2::new(metadata, image_tar_fixture())
        .try_encode_with_compression(Tbz2Compression::Bzip2)
        .unwrap();
    fs::write(&package, bytes).unwrap();

    run_portage_python(
        r#"
import sys
import tarfile
from portage.xpak import tbz2

package = tbz2(sys.argv[1])
assert package.scan() == 2
metadata = package.get_data()
assert metadata[b"CPV"] == b"app-misc/hello-1"
assert metadata[b"SLOT"] == b"0"
with tarfile.open(sys.argv[1], "r:*") as archive:
    assert archive.extractfile("usr/bin/hello").read() == b"hello from rust\n"
"#,
        &[&package],
    );
}

#[test]
fn rust_reads_portage_emitted_tbz2() {
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("hello-1.tbz2");
    run_portage_python(
        r#"
import io
import sys
import tarfile
from portage.xpak import tbz2, xpak_mem

with tarfile.open(sys.argv[1], "w:bz2") as archive:
    payload = b"hello from portage\n"
    member = tarfile.TarInfo("usr/bin/hello")
    member.mode = 0o755
    member.size = len(payload)
    archive.addfile(member, io.BytesIO(payload))
tbz2(sys.argv[1]).recompose_mem(xpak_mem({
    "CPV": "app-misc/hello-1",
    "SLOT": "0",
}))
"#,
        &[&package],
    );

    let decoded = Tbz2::decode(&fs::read(package).unwrap()).unwrap();
    assert_eq!(
        decoded.metadata.get("CPV").map(Vec::as_slice),
        Some(b"app-misc/hello-1".as_slice())
    );
    assert_eq!(
        decoded.metadata.get("SLOT").map(Vec::as_slice),
        Some(&b"0"[..])
    );
    assert_eq!(
        tar_file(&decoded.image, "usr/bin/hello"),
        b"hello from portage\n"
    );
}

#[test]
fn compressed_image_expansion_is_bounded() {
    let package = Tbz2::new(BTreeMap::new(), image_tar_fixture())
        .try_encode_with_compression(Tbz2Compression::Bzip2)
        .unwrap();

    assert_eq!(
        Tbz2::decode_with_limit(&package, 1024),
        Err(Tbz2Error::DecompressedTooLarge)
    );
}

#[test]
fn portage_tbz2_with_traversal_member_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("unsafe.tbz2");
    run_portage_python(
        r#"
import io
import sys
import tarfile
from portage.xpak import tbz2, xpak_mem

with tarfile.open(sys.argv[1], "w:bz2") as archive:
    payload = b"outside\n"
    member = tarfile.TarInfo("../../escape")
    member.size = len(payload)
    archive.addfile(member, io.BytesIO(payload))
tbz2(sys.argv[1]).recompose_mem(xpak_mem({"SLOT": "0"}))
"#,
        &[&package],
    );

    assert!(matches!(
        Tbz2::decode(&fs::read(package).unwrap()),
        Err(Tbz2Error::UnsafePath(_))
    ));
}

#[test]
fn standard_tbz2_compressions_round_trip() {
    for (program, name, compression) in [
        (None, "none", Tbz2Compression::None),
        (Some("bzip2"), "bzip2", Tbz2Compression::Bzip2),
        (Some("gzip"), "gzip", Tbz2Compression::Gzip),
        (Some("lz4"), "lz4", Tbz2Compression::Lz4),
        (Some("lzip"), "lzip", Tbz2Compression::Lzip),
        (Some("lzop"), "lzop", Tbz2Compression::Lzop),
        (Some("xz"), "xz", Tbz2Compression::Xz),
        (Some("zstd"), "zstd", Tbz2Compression::Zstd),
    ] {
        if program.is_some_and(|program| !command_exists(program)) {
            continue;
        }
        assert_eq!(Tbz2Compression::from_name(name).unwrap(), compression);
        let package = Tbz2::new(
            BTreeMap::from([("SLOT".to_string(), b"0".to_vec())]),
            image_tar_fixture(),
        )
        .try_encode_with_compression(compression)
        .unwrap();
        let decoded = Tbz2::decode(&package).unwrap();
        assert_eq!(
            decoded.metadata.get("SLOT").map(Vec::as_slice),
            Some(&b"0"[..])
        );
        assert_eq!(
            tar_file(&decoded.image, "usr/bin/hello"),
            b"hello from rust\n"
        );
    }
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
            .append_data(&mut header, "usr/bin/hello", data.as_slice())
            .unwrap();
        builder.finish().unwrap();
    }
    bytes.resize(bytes.len().next_multiple_of(10 * 1024), 0);
    bytes
}

fn tar_file(archive: &[u8], wanted: &str) -> Vec<u8> {
    use std::io::Read;

    let mut archive = tar::Archive::new(archive);
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        if entry.path().unwrap() == Path::new(wanted) {
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            return data;
        }
    }
    panic!("missing {wanted}");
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
