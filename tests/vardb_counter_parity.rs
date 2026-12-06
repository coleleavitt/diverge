use diverge::dbapi::PackageMetadata;

#[test]
fn installs_receive_monotonically_increasing_global_counters() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    let attempted_override = PackageMetadata {
        deps: [("COUNTER".to_string(), "999".to_string())]
            .into_iter()
            .collect(),
        ..PackageMetadata::default()
    };

    diverge::vardb::record_install(&vdb, "app-misc/one-1", &attempted_override, &[]).unwrap();
    diverge::vardb::record_install(&vdb, "dev-libs/two-1", &PackageMetadata::default(), &[])
        .unwrap();
    diverge::vardb::record_install(&vdb, "app-misc/one-1", &PackageMetadata::default(), &[])
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(vdb.join("dev-libs/two-1/COUNTER")).unwrap(),
        "2\n"
    );
    assert_eq!(
        std::fs::read_to_string(vdb.join("app-misc/one-1/COUNTER")).unwrap(),
        "3\n"
    );
}

#[test]
fn an_invalid_existing_counter_aborts_before_staging_an_install() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    let existing = vdb.join("app-misc/existing-1");
    std::fs::create_dir_all(&existing).unwrap();
    std::fs::write(existing.join("COUNTER"), "corrupt\n").unwrap();

    let error =
        diverge::vardb::record_install(&vdb, "app-misc/new-1", &PackageMetadata::default(), &[])
            .unwrap_err();

    assert!(error.to_string().contains("invalid VDB counter"));
    assert!(!vdb.join("app-misc/new-1").exists());
    assert!(
        std::fs::read_dir(vdb.join("app-misc"))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".diverge-"))
    );
}
