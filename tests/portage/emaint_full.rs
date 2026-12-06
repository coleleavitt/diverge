//! File-level ports of Portage's emaint binhost and world tests.
//!
//! References:
//! - `research/portage/lib/portage/tests/emaint/test_emaint_binhost.py`
//! - `research/portage/lib/portage/tests/emaint/test_emaint_world.py`

use std::collections::BTreeMap;
use std::fs;
use std::time::{Duration, SystemTime};

use diverge::binrepo::{BinRepoError, BinhostIssue, check_packages_index, repair_packages_index};
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::gpkg::Gpkg;
use diverge::sets::{WorldFile, WorldIssue};
use diverge::tbz2::{Tbz2, Tbz2Compression};

#[test]
fn binhost_fix_keeps_compressed_index_in_sync_with_feature_policy() {
    let temp = tempfile::tempdir().unwrap();
    let pkgdir = temp.path().join("binpkgs");
    write_packages(&pkgdir);

    repair_packages_index(&pkgdir, false).unwrap();
    assert!(check_packages_index(&pkgdir, false).unwrap().is_clean());
    assert!(!pkgdir.join("Packages.gz").exists());

    repair_packages_index(&pkgdir, true).unwrap();
    assert!(check_packages_index(&pkgdir, true).unwrap().is_clean());
    assert!(pkgdir.join("Packages.gz").is_file());

    fs::remove_file(pkgdir.join("Packages.gz")).unwrap();
    assert!(matches!(
        check_packages_index(&pkgdir, true).unwrap().issues(),
        [BinhostIssue::MissingCompressedIndex(_)]
    ));
    repair_packages_index(&pkgdir, true).unwrap();
    assert!(check_packages_index(&pkgdir, true).unwrap().is_clean());

    let packages = fs::File::options()
        .write(true)
        .open(pkgdir.join("Packages"))
        .unwrap();
    packages
        .set_modified(SystemTime::now() + Duration::from_secs(2))
        .unwrap();
    assert!(
        check_packages_index(&pkgdir, true)
            .unwrap()
            .issues()
            .iter()
            .any(|issue| matches!(issue, BinhostIssue::StaleCompressedIndex))
    );
    repair_packages_index(&pkgdir, true).unwrap();
    assert!(check_packages_index(&pkgdir, true).unwrap().is_clean());

    repair_packages_index(&pkgdir, false).unwrap();
    assert!(!pkgdir.join("Packages.gz").exists());
    assert!(check_packages_index(&pkgdir, false).unwrap().is_clean());
}

#[test]
fn binhost_check_indexes_gpkg_and_tbz2_and_detects_stale_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let pkgdir = temp.path().join("binpkgs");
    write_packages(&pkgdir);

    let index = repair_packages_index(&pkgdir, false).unwrap();
    assert_eq!(index.packages.len(), 2);
    assert!(index.package("app-misc/A-1").is_some());
    assert!(index.package("app-misc/B-1").is_some());

    let packages_path = pkgdir.join("Packages");
    let tampered = fs::read_to_string(&packages_path)
        .unwrap()
        .replace("CPV: app-misc/A-1", "CPV: app-misc/wrong-1");
    fs::write(&packages_path, tampered).unwrap();
    assert!(
        check_packages_index(&pkgdir, false)
            .unwrap()
            .issues()
            .iter()
            .any(
                |issue| matches!(issue, BinhostIssue::ChangedPackage(cpv) if cpv == "app-misc/A-1")
            )
    );
    repair_packages_index(&pkgdir, false).unwrap();

    let package = pkgdir.join("app-misc/A-1.gpkg.tar");
    let file = fs::File::options().write(true).open(package).unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(2))
        .unwrap();
    assert!(
        check_packages_index(&pkgdir, false)
            .unwrap()
            .issues()
            .iter()
            .any(
                |issue| matches!(issue, BinhostIssue::ChangedPackage(cpv) if cpv == "app-misc/A-1")
            )
    );
}

#[test]
fn binhost_scan_rejects_oversized_artifact_before_allocating_it() {
    let temp = tempfile::tempdir().unwrap();
    let pkgdir = temp.path().join("binpkgs/app-misc");
    fs::create_dir_all(&pkgdir).unwrap();
    let package = fs::File::create(pkgdir.join("huge-1.tbz2")).unwrap();
    package.set_len(4 * 1024 * 1024 * 1024 + 1).unwrap();

    assert!(matches!(
        repair_packages_index(temp.path().join("binpkgs").as_path(), false),
        Err(BinRepoError::DownloadTooLarge { .. })
    ));
}

#[test]
fn world_check_removes_entries_that_are_not_installed() {
    let available = db(&["app-misc/A-1.0", "app-misc/B-1.0"]);
    let installed = db(&["app-misc/A-1.0"]);
    let world = WorldFile::parse("app-misc/A\napp-misc/B\n");

    let report = world.diagnose(&available, &installed);
    assert_eq!(report.messages(), ["'app-misc/B' is not installed"]);
    assert_eq!(report.fixed_world().render(), "app-misc/A\n");
    assert!(
        report
            .fixed_world()
            .diagnose(&available, &installed)
            .is_clean()
    );
}

#[test]
fn world_check_reports_deduplicated_non_live_masking_reasons() {
    let mut available = db(&[
        "app-misc/A-1.0",
        "app-misc/B-1.0",
        "app-misc/C-1.0",
        "app-misc/C-2.0",
    ]);
    let mut live = PackageMetadata::default();
    live.deps
        .insert("PROPERTIES".to_string(), "live".to_string());
    available.insert("app-misc/C-9999", live);
    let installed = available.clone();
    let world = WorldFile::parse("app-misc/A\napp-misc/B\napp-misc/C\n");

    let report = world.diagnose_with_visibility(&available, &installed, |cpv, _| match cpv {
        "app-misc/A-1.0" => None,
        "app-misc/B-1.0" => Some(vec!["missing keyword".to_string()]),
        "app-misc/C-1.0" => Some(vec!["TEST license(s)".to_string()]),
        "app-misc/C-2.0" => Some(vec![
            "TEST license(s)".to_string(),
            "package.mask".to_string(),
        ]),
        "app-misc/C-9999" => Some(vec!["missing keyword".to_string()]),
        other => panic!("unexpected package {other}"),
    });

    assert_eq!(
        report.messages(),
        [
            "'app-misc/B' has no visible ebuilds [missing keyword]",
            "'app-misc/C' has no visible ebuilds [TEST license(s), package.mask]",
        ]
    );
    assert_eq!(report.fixed_world().render(), "app-misc/A\n");
}

#[test]
fn world_check_distinguishes_missing_and_invalid_entries() {
    let available = db(&["app-misc/A-1.0"]);
    let installed = available.clone();
    let world = WorldFile::parse("app-misc/A\napp-misc/B\napp/misc/C\n");

    let report = world.diagnose(&available, &installed);

    assert_eq!(
        report.issues(),
        [
            WorldIssue::Missing("app-misc/B".to_string()),
            WorldIssue::Invalid("app/misc/C".to_string()),
        ]
    );
    assert_eq!(
        report.messages(),
        [
            "'app-misc/B' has no available ebuilds",
            "'app/misc/C' is not a valid atom",
        ]
    );
    assert_eq!(report.fixed_world().render(), "app-misc/A\n");
}

fn db(cpvs: &[&str]) -> PackageDb {
    let mut db = PackageDb::new();
    for cpv in cpvs {
        db.insert(*cpv, PackageMetadata::default());
    }
    db
}

fn write_packages(pkgdir: &std::path::Path) {
    fs::create_dir_all(pkgdir.join("app-misc")).unwrap();
    let image = image_tar();
    let gpkg = Gpkg::new(
        BTreeMap::from([
            ("CPV".to_string(), b"app-misc/A-1".to_vec()),
            ("EAPI".to_string(), b"8".to_vec()),
            ("SLOT".to_string(), b"0".to_vec()),
        ]),
        image.clone(),
    )
    .encode();
    fs::write(pkgdir.join("app-misc/A-1.gpkg.tar"), gpkg).unwrap();

    let tbz2 = Tbz2::new(
        BTreeMap::from([
            ("CPV".to_string(), b"app-misc/B-1".to_vec()),
            ("EAPI".to_string(), b"8".to_vec()),
            ("SLOT".to_string(), b"0".to_vec()),
        ]),
        image,
    )
    .try_encode_with_compression(Tbz2Compression::None)
    .unwrap();
    fs::write(pkgdir.join("app-misc/B-1.tbz2"), tbz2).unwrap();
}

fn image_tar() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut bytes);
        let data = b"emaint fixture\n";
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        builder
            .append_data(&mut header, "usr/share/emaint", data.as_slice())
            .unwrap();
        builder.finish().unwrap();
    }
    bytes.resize(bytes.len().next_multiple_of(10 * 1024), 0);
    bytes
}
