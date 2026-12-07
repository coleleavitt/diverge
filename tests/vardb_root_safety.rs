use diverge::dbapi::PackageMetadata;

#[cfg(unix)]
fn snapshot_tree(root: &std::path::Path) -> Vec<(std::path::PathBuf, u8, Vec<u8>)> {
    fn visit(
        root: &std::path::Path,
        path: &std::path::Path,
        snapshot: &mut Vec<(std::path::PathBuf, u8, Vec<u8>)>,
    ) {
        let metadata = std::fs::symlink_metadata(path).unwrap();
        let relative = path.strip_prefix(root).unwrap().to_path_buf();
        if metadata.file_type().is_symlink() {
            snapshot.push((
                relative,
                b'l',
                std::fs::read_link(path)
                    .unwrap()
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec(),
            ));
        } else if metadata.is_dir() {
            if !relative.as_os_str().is_empty() {
                snapshot.push((relative, b'd', Vec::new()));
            }
            let mut children: Vec<_> = std::fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            children.sort();
            for child in children {
                visit(root, &child, snapshot);
            }
        } else {
            snapshot.push((relative, b'f', std::fs::read(path).unwrap()));
        }
    }

    let mut snapshot = Vec::new();
    visit(root, root, &mut snapshot);
    snapshot
}

#[cfg(unix)]
fn symlinked_vdb() -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let package = outside.path().join("app-misc/tool-1");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("CONTENTS"), "obj /outside keep 1\n").unwrap();
    std::fs::write(package.join("COUNTER"), "41\n").unwrap();
    std::fs::write(package.join("repository"), "gentoo\n").unwrap();
    std::fs::write(package.join("RDEPEND"), "old/pkg\n").unwrap();
    std::fs::create_dir_all(root.path().join("var/db")).unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    std::os::unix::fs::symlink(outside.path(), &vdb).unwrap();
    (root, outside, vdb)
}

#[cfg(unix)]
#[test]
fn vardb_mutations_reject_symlinked_category_escape() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(&vdb).unwrap();
    std::os::unix::fs::symlink(outside.path(), vdb.join("app-misc")).unwrap();
    std::fs::create_dir(outside.path().join("tool-1")).unwrap();
    std::fs::write(outside.path().join("tool-1/CONTENTS"), "dir /external\n").unwrap();

    let record_error =
        diverge::vardb::record_install(&vdb, "app-misc/tool-1", &PackageMetadata::default(), &[])
            .unwrap_err();
    let remove_error = diverge::vardb::remove_install(&vdb, "app-misc/tool-1").unwrap_err();

    assert!(record_error.to_string().contains("symlink"));
    assert!(remove_error.to_string().contains("unsafe VDB category"));
    assert!(outside.path().join("tool-1/CONTENTS").is_file());
    assert!(diverge::vardb::read_contents(&vdb, "app-misc/tool-1").is_empty());
}

#[test]
fn vardb_mutations_reject_unsafe_cpv_components() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());

    for cpv in [
        "../outside",
        "app-misc/../../outside",
        "/absolute",
        "missing",
    ] {
        assert!(
            diverge::vardb::record_install(&vdb, cpv, &PackageMetadata::default(), &[]).is_err(),
            "accepted {cpv}"
        );
        assert!(diverge::vardb::remove_install(&vdb, cpv).is_err());
        assert!(diverge::vardb::read_contents(&vdb, cpv).is_empty());
    }
}

#[test]
fn record_install_validates_keys_before_replacing_an_existing_entry() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    let original = PackageMetadata {
        slot: Some("old".to_string()),
        deps: [("OLD_KEY".to_string(), "old value".to_string())]
            .into_iter()
            .collect(),
        ..PackageMetadata::default()
    };
    diverge::vardb::record_install(&vdb, "app-misc/tool-1", &original, &[]).unwrap();
    let invalid = PackageMetadata {
        slot: Some("new".to_string()),
        deps: [("../escape".to_string(), "bad".to_string())]
            .into_iter()
            .collect(),
        ..PackageMetadata::default()
    };

    let error = diverge::vardb::record_install(&vdb, "app-misc/tool-1", &invalid, &[]).unwrap_err();

    assert!(error.to_string().contains("metadata key"));
    let package = vdb.join("app-misc/tool-1");
    assert_eq!(
        std::fs::read_to_string(package.join("SLOT")).unwrap(),
        "old\n"
    );
    assert!(package.join("OLD_KEY").is_file());
    assert!(!vdb.join("app-misc/escape").exists());
}

#[test]
fn successful_record_replacement_drops_stale_metadata_files() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    let original = PackageMetadata {
        deps: [("OLD_KEY".to_string(), "old value".to_string())]
            .into_iter()
            .collect(),
        ..PackageMetadata::default()
    };
    diverge::vardb::record_install(&vdb, "app-misc/tool-1", &original, &[]).unwrap();

    diverge::vardb::record_install(&vdb, "app-misc/tool-1", &PackageMetadata::default(), &[])
        .unwrap();

    assert!(!vdb.join("app-misc/tool-1/OLD_KEY").exists());
    assert!(vdb.join("app-misc/tool-1/CONTENTS").is_file());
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

#[cfg(unix)]
#[test]
fn symlinked_vdb_root_cannot_mutate_outside_tree() {
    {
        let (_root, outside, vdb) = symlinked_vdb();
        let before = snapshot_tree(outside.path());
        let result = diverge::vardb::record_install(
            &vdb,
            "app-misc/new-1",
            &PackageMetadata::default(),
            &[],
        );
        assert_eq!(snapshot_tree(outside.path()), before);
        assert!(result.is_err());
    }

    {
        let (_root, outside, vdb) = symlinked_vdb();
        let before = snapshot_tree(outside.path());
        let result = diverge::vardb::remove_install(&vdb, "app-misc/tool-1");
        assert_eq!(snapshot_tree(outside.path()), before);
        assert!(result.is_err());
    }

    {
        let (_root, outside, vdb) = symlinked_vdb();
        let before = snapshot_tree(outside.path());
        let paths = std::collections::BTreeSet::from(["outside".to_string()]);
        let result = diverge::vardb::remove_from_contents(&vdb, "app-misc/tool-1", &paths);
        assert_eq!(snapshot_tree(outside.path()), before);
        assert!(result.is_err());
    }

    {
        let (_root, outside, vdb) = symlinked_vdb();
        let before = snapshot_tree(outside.path());
        let command = diverge::update::UpdateCommand::Move {
            from: "old/pkg".to_string(),
            to: "new/pkg".to_string(),
        };
        let result =
            diverge::vardb::apply_dependency_updates(&vdb, &[("gentoo".to_string(), command)]);
        assert_eq!(snapshot_tree(outside.path()), before);
        assert!(result.is_err());
    }
}

#[cfg(unix)]
#[test]
fn symlinked_counter_is_rejected_without_touching_its_target() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    let installed = vdb.join("app-misc/installed-1");
    std::fs::create_dir_all(&installed).unwrap();
    std::fs::write(outside.path().join("counter"), "41\n").unwrap();
    std::os::unix::fs::symlink(outside.path().join("counter"), installed.join("COUNTER")).unwrap();
    let before = snapshot_tree(outside.path());

    let result =
        diverge::vardb::record_install(&vdb, "app-misc/new-1", &PackageMetadata::default(), &[]);

    assert_eq!(snapshot_tree(outside.path()), before);
    assert!(result.is_err());
    assert!(!vdb.join("app-misc/new-1").exists());
}

#[cfg(unix)]
#[test]
fn symlinked_temporary_paths_are_rejected_without_touching_targets() {
    {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let vdb = diverge::vardb::vdb_path(root.path());
        let category = vdb.join("app-misc");
        std::fs::create_dir_all(&category).unwrap();
        std::fs::write(outside.path().join("marker"), b"unchanged").unwrap();
        let staging = category.join(format!(".diverge-merging-tool-1-{}-0", std::process::id()));
        std::os::unix::fs::symlink(outside.path(), staging).unwrap();
        let before = snapshot_tree(outside.path());

        let result = diverge::vardb::record_install(
            &vdb,
            "app-misc/tool-1",
            &PackageMetadata::default(),
            &[],
        );

        assert_eq!(snapshot_tree(outside.path()), before);
        assert!(result.is_err());
    }

    {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let vdb = diverge::vardb::vdb_path(root.path());
        std::fs::create_dir_all(&vdb).unwrap();
        let portage = root.path().join("var/lib/portage");
        std::fs::create_dir_all(&portage).unwrap();
        std::fs::write(outside.path().join("config"), b"unchanged").unwrap();
        let temporary = portage.join(format!(".diverge-config-{}-0", std::process::id()));
        std::os::unix::fs::symlink(outside.path().join("config"), temporary).unwrap();
        let before = snapshot_tree(outside.path());
        let memory = std::collections::BTreeMap::from([(
            "etc/tool.conf".to_string(),
            "0123456789abcdef0123456789abcdef".to_string(),
        )]);

        let result = diverge::vardb::write_config_memory(&vdb, &memory);

        assert_eq!(snapshot_tree(outside.path()), before);
        assert!(result.is_err());
    }
}

#[test]
fn non_directory_vdb_components_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("var"), b"not a directory").unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());

    assert!(
        diverge::vardb::record_install(&vdb, "app-misc/tool-1", &PackageMetadata::default(), &[],)
            .is_err()
    );
    assert!(diverge::vardb::prepare_vdb_root(root.path()).is_err());
    assert_eq!(
        std::fs::read(root.path().join("var")).unwrap(),
        b"not a directory"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_eroot_cannot_escape_config_memory_or_lock_path() {
    let parent = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(outside.path().join("var/db/pkg")).unwrap();
    std::fs::write(outside.path().join("marker"), b"unchanged").unwrap();
    let eroot = parent.path().join("root");
    std::os::unix::fs::symlink(outside.path(), &eroot).unwrap();
    let vdb = diverge::vardb::vdb_path(&eroot);
    let before = snapshot_tree(outside.path());

    let memory = std::collections::BTreeMap::from([(
        "etc/tool.conf".to_string(),
        "0123456789abcdef0123456789abcdef".to_string(),
    )]);
    let config_result = diverge::vardb::write_config_memory(&vdb, &memory);
    assert_eq!(snapshot_tree(outside.path()), before);
    assert!(config_result.is_err());

    let prepare_result = diverge::vardb::prepare_vdb_root(&eroot);
    if prepare_result.is_ok() {
        let _ = diverge::executor::locks::AdvisoryLock::acquire_removable(
            &eroot,
            std::path::Path::new("var/db/.pkg.portage_lockfile"),
        );
    }
    assert_eq!(snapshot_tree(outside.path()), before);
    assert!(prepare_result.is_err());
}
