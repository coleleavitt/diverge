//! Observable DBAPI parity for Portage's binary tree and pre-generated cache.
//!
//! References:
//! - `research/portage/lib/portage/tests/dbapi/test_bintree.py`
//! - `research/portage/lib/portage/tests/dbapi/test_portdb_cache.py`

use std::io::ErrorKind;

use diverge::dbapi::{
    BinaryPackageTree,
    BinaryTreePopulateOptions,
    BinaryTreeWarning,
    MAX_PORTDB_CACHE_ENTRY_BYTES,
    PackageDb,
    PackageMetadata,
    PortDbCache,
    PortDbCacheFormat,
};

use crate::fs_fixture::write;

fn package_db(cpvs: &[&str]) -> PackageDb {
    let mut db = PackageDb::new();
    for cpv in cpvs {
        db.insert(
            *cpv,
            PackageMetadata {
                slot: Some("0".to_string()),
                ..PackageMetadata::default()
            },
        );
    }
    db
}

#[test]
fn bintree_population_rechecks_local_index_and_adds_repositories() {
    let temp = tempfile::tempdir().unwrap();
    let local_before_lock = package_db(&["dev-libs/A-1"]);
    let local_after_lock = package_db(&["dev-libs/A-2"]);
    let additional = package_db(&["sys-apps/B-1"]);
    let remote = package_db(&["sys-apps/C-1"]);
    let mut tree = BinaryPackageTree::new(
        temp.path(),
        ["binpkg-multi-instance", "binpkg-request-signature"],
    )
    .unwrap();
    assert!(!tree.is_populated());

    let report = tree.populate(
        &local_before_lock,
        Some(&local_after_lock),
        &[&additional],
        Some(&remote),
        &BinaryTreePopulateOptions {
            getbinpkgs: true,
            getbinpkg_exclude: Some(vec!["dev-libs/old".to_string()]),
            getbinpkg_include: Some(vec!["sys-apps/*".to_string()]),
            ..BinaryTreePopulateOptions::default()
        },
    );

    assert!(tree.multi_instance());
    assert!(tree.is_populated());
    assert_eq!(tree.pkgdir(), temp.path());
    assert_eq!(report.local_passes, 2);
    assert_eq!(report.additional_repositories, 1);
    assert!(report.trust_helper_required);
    let remote_request = report.remote.unwrap();
    assert!(!remote_request.refresh, "refresh defaults to false");
    assert!(!remote_request.pretend);
    assert!(!remote_request.verbose);
    assert_eq!(
        remote_request.exclude,
        Some(vec!["dev-libs/old".to_string()])
    );
    assert_eq!(remote_request.include, Some(vec!["sys-apps/*".to_string()]));
    assert_eq!(
        tree.db().cpv_all(),
        ["dev-libs/A-2", "sys-apps/B-1", "sys-apps/C-1"]
    );
}

#[test]
fn bintree_missing_remote_warns_and_pretend_skips_trust_helper() {
    let error = BinaryPackageTree::new("", std::iter::empty::<&str>()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(error.to_string(), "pkgdir parameter is required");

    let temp = tempfile::tempdir().unwrap();
    let local = package_db(&["dev-libs/A-1"]);
    let remote = PackageDb::new();
    let mut tree = BinaryPackageTree::new(temp.path(), ["binpkg-request-signature"]).unwrap();

    let missing = tree.populate(
        &local,
        None,
        &[],
        None,
        &BinaryTreePopulateOptions {
            getbinpkgs: true,
            ..BinaryTreePopulateOptions::default()
        },
    );
    assert_eq!(missing.local_passes, 1);
    assert_eq!(missing.warnings, [BinaryTreeWarning::MissingBinrepo]);
    assert_eq!(
        missing.warnings[0].to_string(),
        "!!! binrepos.conf is missing (or PORTAGE_BINHOST is unset), but use is requested.\n"
    );

    let pretend = tree.populate(
        &local,
        None,
        &[],
        Some(&remote),
        &BinaryTreePopulateOptions {
            getbinpkgs: true,
            pretend: true,
            getbinpkg_refresh: true,
            ..BinaryTreePopulateOptions::default()
        },
    );
    assert!(!pretend.trust_helper_required);
    let request = pretend.remote.unwrap();
    assert!(request.refresh);
    assert!(request.pretend);
}

#[test]
fn portdb_cache_autodetects_md5_and_honors_layout_order() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(PortDbCache::open(&repo).unwrap().is_none());

    write(
        &repo.join("metadata/md5-cache/sys-apps/C-1"),
        "EAPI=8\nSLOT=0\nIDEPEND=dev-libs/A\n",
    );
    let cache = PortDbCache::open(&repo).unwrap().unwrap();
    assert_eq!(cache.format(), PortDbCacheFormat::Md5Dict);
    assert_eq!(
        cache.get("sys-apps/C-1").unwrap().unwrap()["IDEPEND"],
        "dev-libs/A"
    );

    let mut pms = vec![String::new(); 22];
    pms[9] = "dev-libs/A".to_string();
    pms[15] = "8".to_string();
    write(
        &repo.join("metadata/cache/sys-apps/C-1"),
        &(pms.join("\n") + "\n"),
    );
    write(
        &repo.join("metadata/layout.conf"),
        "cache-formats = pms md5-dict\n",
    );
    let cache = PortDbCache::open(&repo).unwrap().unwrap();
    assert_eq!(cache.format(), PortDbCacheFormat::Pms);
    assert_eq!(
        cache.get("sys-apps/C-1").unwrap().unwrap()["IDEPEND"],
        "dev-libs/A"
    );

    write(
        &repo.join("metadata/layout.conf"),
        "cache-formats = md5-dict pms\n",
    );
    assert_eq!(
        PortDbCache::open(&repo).unwrap().unwrap().format(),
        PortDbCacheFormat::Md5Dict
    );

    std::fs::remove_file(repo.join("metadata/layout.conf")).unwrap();
    assert_eq!(
        PortDbCache::open(&repo).unwrap().unwrap().format(),
        PortDbCacheFormat::Md5Dict,
        "auto-detection prefers md5-dict when both formats exist"
    );
}

#[test]
fn portdb_cache_rejects_unsafe_unbounded_or_malformed_entries() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    write(&repo.join("metadata/md5-cache/sys-apps/C-1"), "EAPI=8\n");
    let cache = PortDbCache::open(&repo).unwrap().unwrap();

    assert_eq!(
        cache.get("../outside").unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    std::fs::write(
        repo.join("metadata/md5-cache/sys-apps/C-1"),
        vec![b'x'; MAX_PORTDB_CACHE_ENTRY_BYTES as usize + 1],
    )
    .unwrap();
    assert_eq!(
        cache.get("sys-apps/C-1").unwrap_err().kind(),
        ErrorKind::InvalidData
    );

    write(
        &repo.join("metadata/md5-cache/sys-apps/C-1"),
        "missing delimiter\n",
    );
    assert_eq!(
        cache.get("sys-apps/C-1").unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

#[cfg(unix)]
#[test]
fn portdb_cache_rejects_symlink_escape() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let outside = temp.path().join("outside");
    write(&outside.join("C-1"), "EAPI=8\n");
    std::fs::create_dir_all(repo.join("metadata/md5-cache/sys-apps")).unwrap();
    symlink(
        outside.join("C-1"),
        repo.join("metadata/md5-cache/sys-apps/C-1"),
    )
    .unwrap();

    let cache = PortDbCache::open(&repo).unwrap().unwrap();
    assert_eq!(
        cache.get("sys-apps/C-1").unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}
