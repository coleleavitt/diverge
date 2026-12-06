//! Full observable ports of:
//! - `research/portage/lib/portage/tests/update/test_move_ent.py`
//! - `research/portage/lib/portage/tests/update/test_move_slot_ent.py`
//!
//! Production behavior is defined by `vardbapi.move_ent`,
//! `dbapi.move_slot_ent`, and `binarytree.move_ent` in the local Portage
//! checkout.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use diverge::gpkg::Gpkg;
use diverge::tbz2::{Tbz2, Tbz2Compression};
use diverge::update::{
    move_binary_ent,
    move_binary_slot_ent,
    move_ent,
    move_slot_ent,
    parse_updates,
};

#[derive(Clone, Copy)]
enum BinpkgFormat {
    Xpak,
    Gpkg,
}

#[test]
fn package_move_migrates_vdb_and_copies_unsigned_binpkgs() {
    for format in [BinpkgFormat::Xpak, BinpkgFormat::Gpkg] {
        let root = tempfile::tempdir().unwrap();
        let vdb = root.path().join("var/db/pkg");
        let pkgdir = root.path().join("var/cache/binpkgs");
        let old_vdb = write_vdb(&vdb, "dev-libs/A-1", "test_repo", "0");
        let excluded_vdb = write_vdb(&vdb, "dev-libs/A-2", "dont_apply_updates", "2");
        let old_bin = write_binpkg(
            &pkgdir,
            "dev-libs/A-1",
            "test_repo",
            "0",
            format,
            false,
            None,
        );
        let excluded_bin = write_binpkg(
            &pkgdir,
            "dev-libs/A-2",
            "dont_apply_updates",
            "2",
            format,
            false,
            None,
        );
        let repo_match = |repo: &str| repo == "test_repo";

        assert_eq!(
            move_ent(&vdb, "dev-libs/A", "dev-libs/A-moved", Some(&repo_match)).unwrap(),
            1
        );
        let new_vdb = vdb.join("dev-libs/A-moved-1");
        assert!(!old_vdb.exists());
        assert!(new_vdb.is_dir());
        assert_eq!(read(&new_vdb.join("PF")), "A-moved-1\n");
        assert_eq!(read(&new_vdb.join("CATEGORY")), "dev-libs\n");
        assert!(new_vdb.join("A-moved-1.ebuild").is_file());
        assert!(!new_vdb.join("A-1.ebuild").exists());
        assert_eq!(read(&new_vdb.join("MARKER")), "installed payload\n");
        assert!(excluded_vdb.is_dir());
        assert!(!vdb.join("dev-libs/A-moved-2").exists());

        assert_eq!(
            move_binary_ent(&pkgdir, "dev-libs/A", "dev-libs/A-moved", Some(&repo_match)).unwrap(),
            1
        );
        let new_bin = binpkg_path(&pkgdir, "dev-libs/A-moved-1", format, None);
        assert!(old_bin.is_file(), "binary moves are copy-on-write");
        assert!(new_bin.is_file());
        let metadata = binpkg_metadata(&new_bin);
        assert_eq!(metadata_value(&metadata, "CPV"), "dev-libs/A-moved-1");
        assert_eq!(metadata_value(&metadata, "PF"), "A-moved-1");
        assert_eq!(metadata_value(&metadata, "CATEGORY"), "dev-libs");
        assert_eq!(metadata_value(&metadata, "RDEPEND"), "dev-libs/A-moved");
        assert!(metadata.contains_key("A-moved-1.ebuild"));
        assert!(!metadata.contains_key("A-1.ebuild"));
        assert!(excluded_bin.is_file());
        assert!(!binpkg_path(&pkgdir, "dev-libs/A-moved-2", format, None).exists());
    }
}

#[test]
fn signed_gpkg_move_is_ignored_while_the_vdb_still_moves() {
    let root = tempfile::tempdir().unwrap();
    let vdb = root.path().join("var/db/pkg");
    let pkgdir = root.path().join("var/cache/binpkgs");
    write_vdb(&vdb, "dev-libs/A-1", "test_repo", "0");
    let signed = write_binpkg(
        &pkgdir,
        "dev-libs/A-1",
        "test_repo",
        "0",
        BinpkgFormat::Gpkg,
        true,
        None,
    );

    assert_eq!(
        move_ent(&vdb, "dev-libs/A", "dev-libs/A-moved", None).unwrap(),
        1
    );
    assert_eq!(
        move_binary_ent(&pkgdir, "dev-libs/A", "dev-libs/A-moved", None).unwrap(),
        0
    );
    assert!(vdb.join("dev-libs/A-moved-1").is_dir());
    assert!(signed.is_file());
    assert!(!binpkg_path(&pkgdir, "dev-libs/A-moved-1", BinpkgFormat::Gpkg, None).exists());
}

#[test]
fn package_move_validates_keys_and_preserves_destination_collisions() {
    let root = tempfile::tempdir().unwrap();
    let vdb = root.path().join("var/db/pkg");
    let source = write_vdb(&vdb, "dev-libs/A-1", "test_repo", "0");
    let destination = write_vdb(&vdb, "dev-libs/A-moved-1", "test_repo", "0");
    fs::write(source.join("IDENTITY"), "source\n").unwrap();
    fs::write(destination.join("IDENTITY"), "destination\n").unwrap();

    let error = move_ent(&vdb, "=dev-libs/A-1", "dev-libs/B", None).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    let error = move_ent(&vdb, "dev-libs/A", "dev-libs/A.bad", None).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        move_ent(&vdb, "dev-libs/Missing", "dev-libs/B", None).unwrap(),
        0
    );

    assert_eq!(
        move_ent(&vdb, "dev-libs/A", "dev-libs/A-moved", None).unwrap(),
        1
    );
    assert_eq!(read(&source.join("IDENTITY")), "source\n");
    assert_eq!(read(&destination.join("IDENTITY")), "destination\n");
}

#[test]
fn stale_multi_instance_index_entry_is_a_missing_source_noop() {
    let root = tempfile::tempdir().unwrap();
    let pkgdir = root.path().join("var/cache/binpkgs");
    let package = write_binpkg(
        &pkgdir,
        "dev-libs/A-1",
        "test_repo",
        "0",
        BinpkgFormat::Gpkg,
        false,
        Some(1),
    );
    fs::remove_file(&package).unwrap();
    fs::write(
        pkgdir.join("Packages"),
        "VERSION: 0\nPACKAGES: 1\n\nCPV: dev-libs/A-1\nPATH: dev-libs/A/A-1-1.gpkg.tar\n\n",
    )
    .unwrap();

    assert_eq!(
        move_binary_ent(&pkgdir, "dev-libs/A", "dev-libs/A-moved", None).unwrap(),
        0
    );
    assert!(!binpkg_path(&pkgdir, "dev-libs/A-moved-1", BinpkgFormat::Gpkg, Some(1)).exists());
}

#[test]
fn slotmove_updates_vdb_and_unsigned_binpkg_metadata() {
    for format in [BinpkgFormat::Xpak, BinpkgFormat::Gpkg] {
        let root = tempfile::tempdir().unwrap();
        let vdb = root.path().join("var/db/pkg");
        let pkgdir = root.path().join("var/cache/binpkgs");
        for (cpv, slot) in [
            ("dev-libs/A-1", "0/2.30"),
            ("dev-libs/B-1", "0"),
            ("dev-libs/C-1", "0/1"),
        ] {
            write_vdb(&vdb, cpv, "test_repo", slot);
            write_binpkg(&pkgdir, cpv, "test_repo", slot, format, false, None);
        }
        for (cpv, slot) in [
            ("dev-libs/A-2", "0/2.30"),
            ("dev-libs/B-2", "0"),
            ("dev-libs/C-2.1", "0/2.1"),
        ] {
            write_binpkg(
                &pkgdir,
                cpv,
                "dont_apply_updates",
                slot,
                format,
                false,
                None,
            );
        }
        let repo_match = |repo: &str| repo == "test_repo";

        for (cp, to_slot) in [
            ("dev-libs/A", "2"),
            ("dev-libs/B", "1"),
            ("dev-libs/C", "1"),
        ] {
            assert_eq!(
                move_slot_ent(&vdb, cp, "0", to_slot, Some(&repo_match)).unwrap(),
                1
            );
            assert_eq!(
                move_binary_slot_ent(&pkgdir, cp, "0", to_slot, Some(&repo_match)).unwrap(),
                1
            );
        }

        assert_eq!(read(&vdb.join("dev-libs/A-1/SLOT")), "2/2.30\n");
        assert_eq!(read(&vdb.join("dev-libs/B-1/SLOT")), "1\n");
        assert_eq!(read(&vdb.join("dev-libs/C-1/SLOT")), "1\n");
        assert_binpkg_slot(&pkgdir, "dev-libs/A-1", format, "2/2.30");
        assert_binpkg_slot(&pkgdir, "dev-libs/B-1", format, "1");
        assert_binpkg_slot(&pkgdir, "dev-libs/C-1", format, "1");
        assert_binpkg_slot(&pkgdir, "dev-libs/A-2", format, "0/2.30");
        assert_binpkg_slot(&pkgdir, "dev-libs/B-2", format, "0");
        assert_binpkg_slot(&pkgdir, "dev-libs/C-2.1", format, "0/2.1");
    }
}

#[test]
fn versioned_slotmove_selects_only_matching_installed_and_binary_packages() {
    for format in [BinpkgFormat::Xpak, BinpkgFormat::Gpkg] {
        let root = tempfile::tempdir().unwrap();
        let vdb = root.path().join("var/db/pkg");
        let pkgdir = root.path().join("var/cache/binpkgs");
        for cpv in [
            "sys-auth/libfprint-1.89",
            "sys-auth/libfprint-1.90",
            "sys-auth/libfprint-1.94",
        ] {
            write_vdb(&vdb, cpv, "gentoo", "0");
            write_binpkg(&pkgdir, cpv, "gentoo", "0", format, false, None);
        }

        let commands = parse_updates("slotmove >=sys-auth/libfprint-1.90 0 2\n").unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(
            move_slot_ent(&vdb, ">=sys-auth/libfprint-1.90", "0", "2", None).unwrap(),
            2
        );
        assert_eq!(
            move_binary_slot_ent(&pkgdir, ">=sys-auth/libfprint-1.90", "0", "2", None,).unwrap(),
            2
        );

        assert_eq!(read(&vdb.join("sys-auth/libfprint-1.89/SLOT")), "0\n");
        assert_eq!(read(&vdb.join("sys-auth/libfprint-1.90/SLOT")), "2\n");
        assert_eq!(read(&vdb.join("sys-auth/libfprint-1.94/SLOT")), "2\n");
        assert_binpkg_slot(&pkgdir, "sys-auth/libfprint-1.89", format, "0");
        assert_binpkg_slot(&pkgdir, "sys-auth/libfprint-1.90", format, "2");
        assert_binpkg_slot(&pkgdir, "sys-auth/libfprint-1.94", format, "2");
    }
}

#[test]
fn signed_gpkg_slotmove_removes_stale_binaries() {
    let root = tempfile::tempdir().unwrap();
    let vdb = root.path().join("var/db/pkg");
    let pkgdir = root.path().join("var/cache/binpkgs");
    let mut signed = Vec::new();
    for (cpv, slot) in [
        ("dev-libs/A-1", "0/2.30"),
        ("dev-libs/B-1", "0"),
        ("dev-libs/C-1", "0/1"),
    ] {
        write_vdb(&vdb, cpv, "test_repo", slot);
        signed.push(write_binpkg(
            &pkgdir,
            cpv,
            "test_repo",
            slot,
            BinpkgFormat::Gpkg,
            true,
            None,
        ));
    }

    for (cp, to_slot) in [
        ("dev-libs/A", "2"),
        ("dev-libs/B", "1"),
        ("dev-libs/C", "1"),
    ] {
        assert_eq!(move_slot_ent(&vdb, cp, "0", to_slot, None).unwrap(), 1);
        assert_eq!(
            move_binary_slot_ent(&pkgdir, cp, "0", to_slot, None).unwrap(),
            1
        );
    }

    assert_eq!(read(&vdb.join("dev-libs/A-1/SLOT")), "2/2.30\n");
    assert_eq!(read(&vdb.join("dev-libs/B-1/SLOT")), "1\n");
    assert_eq!(read(&vdb.join("dev-libs/C-1/SLOT")), "1\n");
    assert!(signed.into_iter().all(|path| !path.exists()));
}

#[test]
fn slotmove_validates_inputs_and_reports_noops_and_matches() {
    let root = tempfile::tempdir().unwrap();
    let vdb = root.path().join("var/db/pkg");
    let entry = write_vdb(&vdb, "dev-libs/A-1", "test_repo", "0/0");
    let repo_miss = |repo: &str| repo == "other_repo";

    assert!(parse_updates("slotmove dev-libs/A 0/1 2\n").is_err());
    assert_eq!(
        move_slot_ent(&vdb, "dev-libs/A", "0", "1", Some(&repo_miss)).unwrap(),
        0
    );
    assert_eq!(
        move_slot_ent(&vdb, "dev-libs/A", "1", "2", None).unwrap(),
        0
    );
    assert_eq!(
        move_slot_ent(&vdb, "dev-libs/Missing", "0", "1", None).unwrap(),
        0
    );
    assert_eq!(
        move_slot_ent(&vdb, "dev-libs/A", "0", "0", None).unwrap(),
        1
    );
    assert_eq!(read(&entry.join("SLOT")), "0\n");

    let error = move_slot_ent(&vdb, "dev-libs/A", ".bad", "1", None).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    let error = move_slot_ent(&vdb, "dev-libs/A:0", "0", "1", None).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

fn write_vdb(vdb: &Path, cpv: &str, repo: &str, slot: &str) -> PathBuf {
    let (category, pf) = cpv.split_once('/').unwrap();
    let path = vdb.join(category).join(pf);
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("CATEGORY"), format!("{category}\n")).unwrap();
    fs::write(path.join("PF"), format!("{pf}\n")).unwrap();
    fs::write(path.join("EAPI"), "5\n").unwrap();
    fs::write(path.join("SLOT"), format!("{slot}\n")).unwrap();
    fs::write(path.join("repository"), format!("{repo}\n")).unwrap();
    fs::write(path.join(format!("{pf}.ebuild")), "EAPI=5\n").unwrap();
    fs::write(path.join("MARKER"), "installed payload\n").unwrap();
    path
}

fn write_binpkg(
    pkgdir: &Path,
    cpv: &str,
    repo: &str,
    slot: &str,
    format: BinpkgFormat,
    signed: bool,
    build_id: Option<u64>,
) -> PathBuf {
    let (category, pf) = cpv.split_once('/').unwrap();
    let mut metadata = BTreeMap::from([
        ("CPV".to_string(), cpv.as_bytes().to_vec()),
        ("CATEGORY".to_string(), format!("{category}\n").into_bytes()),
        ("PF".to_string(), format!("{pf}\n").into_bytes()),
        ("EAPI".to_string(), b"5\n".to_vec()),
        ("SLOT".to_string(), format!("{slot}\n").into_bytes()),
        ("repository".to_string(), format!("{repo}\n").into_bytes()),
        ("BUILD_TIME".to_string(), b"1\n".to_vec()),
        ("RDEPEND".to_string(), b"dev-libs/A\n".to_vec()),
        (format!("{pf}.ebuild"), b"EAPI=5\n".to_vec()),
    ]);
    if let Some(build_id) = build_id {
        metadata.insert("BUILD_ID".to_string(), build_id.to_string().into_bytes());
    }
    let bytes = match format {
        BinpkgFormat::Xpak => Tbz2::new(metadata, image_tar())
            .try_encode_with_compression(Tbz2Compression::None)
            .unwrap(),
        BinpkgFormat::Gpkg => {
            let package = Gpkg::new(metadata, image_tar());
            if signed {
                package
                    .with_signature(b"signature".to_vec())
                    .try_encode()
                    .unwrap()
            } else {
                package.try_encode().unwrap()
            }
        }
    };
    let path = binpkg_path(pkgdir, cpv, format, build_id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    path
}

fn binpkg_path(pkgdir: &Path, cpv: &str, format: BinpkgFormat, build_id: Option<u64>) -> PathBuf {
    let (category, pf) = cpv.split_once('/').unwrap();
    match (format, build_id) {
        (BinpkgFormat::Xpak, _) => pkgdir.join(category).join(format!("{pf}.tbz2")),
        (BinpkgFormat::Gpkg, Some(build_id)) => {
            let package = diverge::version::split_cpv(cpv).0;
            let package = package.split_once('/').unwrap().1;
            pkgdir
                .join(category)
                .join(package)
                .join(format!("{pf}-{build_id}.gpkg.tar"))
        }
        (BinpkgFormat::Gpkg, None) => pkgdir.join(category).join(format!("{pf}.gpkg.tar")),
    }
}

fn binpkg_metadata(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let bytes = fs::read(path).unwrap();
    if path.to_string_lossy().ends_with(".gpkg.tar") {
        Gpkg::decode(&bytes).unwrap().metadata
    } else {
        Tbz2::decode(&bytes).unwrap().metadata
    }
}

fn assert_binpkg_slot(pkgdir: &Path, cpv: &str, format: BinpkgFormat, expected: &str) {
    let metadata = binpkg_metadata(&binpkg_path(pkgdir, cpv, format, None));
    assert_eq!(metadata_value(&metadata, "SLOT"), expected);
}

fn metadata_value(metadata: &BTreeMap<String, Vec<u8>>, key: &str) -> String {
    String::from_utf8(metadata.get(key).unwrap().clone())
        .unwrap()
        .trim()
        .to_string()
}

fn image_tar() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut archive = tar::Builder::new(&mut bytes);
        let payload = b"binary payload\n";
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(payload.len() as u64);
        header.set_cksum();
        archive
            .append_data(&mut header, "usr/bin/A", &payload[..])
            .unwrap();
        archive.finish().unwrap();
    }
    bytes
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}
