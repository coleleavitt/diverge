//! Port of
//! `research/portage/lib/portage/tests/util/test_manifest.py::test_simple_addFile`.

use diverge::manifest::{Manifest, ManifestError, ManifestType};

#[test]
fn add_file_hashes_an_aux_file_from_the_package_directory() {
    let package = tempfile::tempdir().unwrap();
    let patch = package.path().join("files/test.patch");
    std::fs::create_dir_all(patch.parent().unwrap()).unwrap();
    std::fs::write(&patch, "Fix the diffball foobar functionality.\n").unwrap();
    let mut manifest = Manifest::for_package_dir(package.path(), ["SHA512", "BLAKE2B"]).unwrap();

    assert!(matches!(
        manifest.file_hash(ManifestType::Aux, "test.patch", "SHA512"),
        Err(ManifestError::UnknownFile(_))
    ));
    manifest
        .add_file(ManifestType::Aux, "files/test.patch")
        .unwrap();

    assert_eq!(manifest.entries_of(ManifestType::Aux).len(), 1);
    assert_eq!(
        manifest
            .file_hash(ManifestType::Aux, "test.patch", "SHA512")
            .unwrap(),
        "e30d069dcf284cbcb2d5685f03ca362469026b469dec4f8655d0c9a2bf317f5d9f68f61855ea403f4959bc0b9c003ae824fb9d6ab2472a739950623523af9da9"
    );
}

#[test]
fn add_file_rejects_paths_outside_the_package_directory() {
    let package = tempfile::tempdir().unwrap();
    let mut manifest = Manifest::for_package_dir(package.path(), ["SHA512"]).unwrap();

    let error = manifest
        .add_file(ManifestType::Aux, "../outside")
        .unwrap_err();

    assert!(matches!(error, ManifestError::UnsafePath(_)));
}

#[test]
fn file_checksums_match_in_memory_checksums_for_large_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("large.dist");
    let bytes = vec![0x5a; 2 * 1024 * 1024 + 17];
    std::fs::write(&path, &bytes).unwrap();

    for algorithm in ["SHA512", "WHIRLPOOL"] {
        assert_eq!(
            diverge::manifest::checksum_file(&path, algorithm).unwrap(),
            diverge::manifest::checksum_str(&bytes, algorithm)
        );
    }
    assert_eq!(
        diverge::manifest::checksum_file(&path, "unknown").unwrap(),
        None
    );
}
