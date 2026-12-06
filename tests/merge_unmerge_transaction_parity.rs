//! Filesystem transaction cases derived from Portage's `dblink.mergeme`,
//! `_protect`, `_collision_protect`, and `_unmerge_pkgfiles` in
//! `research/portage/lib/portage/dbapi/vartree.py`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::executor::unmerge::unmerge_with_owners;
use diverge::executor::{ConfigProtect, ContentEntry, MergeError, MergeTransaction};

#[test]
fn config_memory_suppresses_a_repeated_rejected_update() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/app.conf"), b"local\n");
    write(&image.path().join("etc/app.conf"), b"package\n");
    let digest = diverge::manifest::checksum_str(b"package\n", "MD5").unwrap();
    let memory = BTreeMap::from([("etc/app.conf".to_string(), digest.clone())]);
    let protect = ConfigProtect::new(&["/etc"], &[]);

    let result = MergeTransaction::new(image.path(), root.path(), &protect)
        .with_config_memory(&memory)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("etc/app.conf")).unwrap(),
        b"local\n"
    );
    assert!(!root.path().join("etc/._cfg0000_app.conf").exists());
    assert!(result.contents.iter().any(|entry| matches!(
        entry,
        ContentEntry::RecordedFile { path, digest: recorded, .. }
            if path == "etc/app.conf" && recorded == &digest
    )));
}

#[test]
fn deleted_installed_config_is_forced_to_a_cfg_name() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&image.path().join("etc/app.conf"), b"package\n");
    let installed = [ContentEntry::RecordedFile {
        path: "etc/app.conf".to_string(),
        digest: diverge::manifest::checksum_str(b"old\n", "MD5").unwrap(),
        mtime: 0,
    }];
    let protect = ConfigProtect::new(&["/etc"], &[]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .with_installed_contents(&installed)
        .run()
        .unwrap();

    assert!(!root.path().join("etc/app.conf").exists());
    assert_eq!(
        fs::read(root.path().join("etc/._cfg0000_app.conf")).unwrap(),
        b"package\n"
    );
}

#[test]
fn config_protect_mask_allows_normal_replacement() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/generated/app.conf"), b"old\n");
    write(&image.path().join("etc/generated/app.conf"), b"new\n");
    let protect = ConfigProtect::new(&["/etc"], &["/etc/generated"]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("etc/generated/app.conf")).unwrap(),
        b"new\n"
    );
    assert!(
        !root
            .path()
            .join("etc/generated/._cfg0000_app.conf")
            .exists()
    );
    assert_no_transaction_files(root.path());
}

#[test]
fn noconfmem_emits_an_update_even_when_digest_is_remembered() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/app.conf"), b"local\n");
    write(&image.path().join("etc/app.conf"), b"package\n");
    let memory = BTreeMap::from([(
        "etc/app.conf".to_string(),
        diverge::manifest::checksum_str(b"package\n", "MD5").unwrap(),
    )]);
    let protect = ConfigProtect::new(&["/etc"], &[]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .with_config_memory(&memory)
        .without_config_memory()
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("etc/._cfg0000_app.conf")).unwrap(),
        b"package\n"
    );
}

#[test]
fn collision_protect_blocks_unowned_files_before_mutation() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("usr/bin/tool"), b"unowned\n");
    write(&image.path().join("usr/bin/tool"), b"package\n");
    let protect = ConfigProtect::new(&[], &[]);

    let error = MergeTransaction::new(image.path(), root.path(), &protect)
        .with_collision_protect(true)
        .run()
        .unwrap_err();

    assert!(
        matches!(error, MergeError::Collision { ref owner, .. } if owner == "unowned filesystem object")
    );
    assert_eq!(
        fs::read(root.path().join("usr/bin/tool")).unwrap(),
        b"unowned\n"
    );
}

#[test]
fn collision_protect_reports_a_blocking_parent_object() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("usr"), b"blocking file\n");
    write(&image.path().join("usr/bin/tool"), b"package\n");
    let protect = ConfigProtect::new(&[], &[]);

    let error = MergeTransaction::new(image.path(), root.path(), &protect)
        .with_collision_protect(true)
        .run()
        .unwrap_err();

    assert!(matches!(error, MergeError::Collision { ref path, .. } if path == "usr"));
    assert_eq!(
        fs::read(root.path().join("usr")).unwrap(),
        b"blocking file\n"
    );
}

#[test]
fn protect_owned_ignores_config_protected_paths() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/app.conf"), b"local\n");
    write(&image.path().join("etc/app.conf"), b"package\n");
    let protect = ConfigProtect::new(&["/etc"], &[]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .with_existing_owner("other/package-1", &["etc/app.conf"])
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("etc/app.conf")).unwrap(),
        b"local\n"
    );
    assert!(root.path().join("etc/._cfg0000_app.conf").exists());
}

#[test]
fn collision_protect_allows_paths_from_the_replaced_instance() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("usr/bin/tool"), b"old\n");
    write(&image.path().join("usr/bin/tool"), b"new\n");
    let protect = ConfigProtect::new(&[], &[]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .with_collision_protect(true)
        .with_replaced_paths(&["usr/bin/tool"])
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("usr/bin/tool")).unwrap(),
        b"new\n"
    );
}

#[test]
fn low_level_transactions_refuse_host_root_without_opt_in() {
    if std::env::var_os("DIVERGE_ALLOW_ROOT").is_some() {
        return;
    }
    let image = tempfile::tempdir().unwrap();
    let protect = ConfigProtect::new(&[], &[]);

    let merge_error = MergeTransaction::new(image.path(), "/", &protect)
        .run()
        .unwrap_err();
    let unmerge_error = unmerge_with_owners("/", &[], &[]).unwrap_err();

    assert!(
        merge_error
            .to_string()
            .contains("refusing to merge into ROOT=/")
    );
    assert!(
        unmerge_error
            .to_string()
            .contains("refusing to unmerge from ROOT=/")
    );
}

#[cfg(unix)]
#[test]
fn late_path_failure_rolls_back_prior_replacements() {
    use std::os::unix::fs::symlink;

    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("root");
    let image = parent.path().join("image");
    let outside = parent.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    write(&root.join("a-first"), b"old\n");
    write(&image.join("a-first"), b"new\n");
    write(&image.join("z-parent/child"), b"must not escape\n");
    symlink(&outside, root.join("z-parent")).unwrap();
    let protect = ConfigProtect::new(&[], &[]);

    let error = MergeTransaction::new(&image, &root, &protect)
        .run()
        .unwrap_err();

    assert!(error.to_string().contains("symlink in merge root"));
    assert_eq!(fs::read(root.join("a-first")).unwrap(), b"old\n");
    assert!(!outside.join("child").exists());
    assert_no_transaction_files(&root);
}

#[cfg(unix)]
#[test]
fn metadata_failure_rollback_restores_the_exact_pre_merge_tree() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    const XATTR: &str = "user.diverge_rollback_test";

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let tool = root.path().join("usr/bin/tool");
    let alias = root.path().join("usr/bin/tool-alias");
    write(&tool, b"old tool\n");
    fs::hard_link(&tool, &alias).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o751)).unwrap();
    fs::create_dir_all(root.path().join("usr/lib")).unwrap();
    symlink("libold.so", root.path().join("usr/lib/current")).unwrap();
    write(&root.path().join("etc/app.conf"), b"local config\n");
    write(&root.path().join("var/lib/app/keep"), b"keep\n");
    fs::set_permissions(
        root.path().join("var/lib/app"),
        fs::Permissions::from_mode(0o750),
    )
    .unwrap();

    let image_tool = image.path().join("usr/bin/tool");
    write(&image_tool, b"new tool\n");
    fs::hard_link(&image_tool, image.path().join("usr/bin/tool-alias")).unwrap();
    fs::set_permissions(&image_tool, fs::Permissions::from_mode(0o640)).unwrap();
    fs::create_dir_all(image.path().join("usr/lib")).unwrap();
    symlink("libnew.so", image.path().join("usr/lib/current")).unwrap();
    write(&image.path().join("etc/app.conf"), b"package config\n");
    write(&image.path().join("var/lib/app/added"), b"added\n");

    let xattrs = diverge::xattr::set(
        &tool,
        XATTR,
        b"old xattr",
        diverge::xattr::SymlinkMode::Follow,
    )
    .is_ok();
    if xattrs {
        diverge::xattr::set(
            &image_tool,
            XATTR,
            b"new xattr",
            diverge::xattr::SymlinkMode::Follow,
        )
        .unwrap();
    }

    let old_inode = fs::metadata(&tool).unwrap().ino();
    let protect = ConfigProtect::new(&["/etc"], &[]);
    let transaction = MergeTransaction::new(image.path(), root.path(), &protect);
    let transaction = if xattrs {
        transaction.with_xattrs(std::iter::empty::<&str>())
    } else {
        transaction
    };
    let pending = transaction.run_pending().unwrap();

    assert_eq!(fs::read(&tool).unwrap(), b"new tool\n");
    assert_eq!(
        fs::read_link(root.path().join("usr/lib/current")).unwrap(),
        Path::new("libnew.so")
    );
    assert!(root.path().join("etc/._cfg0000_app.conf").exists());

    // Simulate a durable metadata-write failure after the filesystem stage.
    pending.rollback().unwrap();

    assert_eq!(fs::read(&tool).unwrap(), b"old tool\n");
    assert_eq!(fs::read(&alias).unwrap(), b"old tool\n");
    assert_eq!(fs::metadata(&tool).unwrap().ino(), old_inode);
    assert_eq!(fs::metadata(&alias).unwrap().ino(), old_inode);
    assert_eq!(
        fs::metadata(&tool).unwrap().permissions().mode() & 0o7777,
        0o751
    );
    assert_eq!(
        fs::read_link(root.path().join("usr/lib/current")).unwrap(),
        Path::new("libold.so")
    );
    assert_eq!(
        fs::read(root.path().join("etc/app.conf")).unwrap(),
        b"local config\n"
    );
    assert!(!root.path().join("etc/._cfg0000_app.conf").exists());
    assert_eq!(
        fs::metadata(root.path().join("var/lib/app"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o750
    );
    assert_eq!(
        fs::read(root.path().join("var/lib/app/keep")).unwrap(),
        b"keep\n"
    );
    assert!(!root.path().join("var/lib/app/added").exists());
    if xattrs {
        assert_eq!(
            diverge::xattr::get(&tool, XATTR, diverge::xattr::SymlinkMode::Follow).unwrap(),
            b"old xattr"
        );
    }
    assert_no_transaction_files(root.path());
}

#[test]
fn dropping_a_pending_merge_rolls_back_a_metadata_failure() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let destination = root.path().join("usr/bin/tool");
    write(&destination, b"old\n");
    write(&image.path().join("usr/bin/tool"), b"new\n");
    let protect = ConfigProtect::new(&[], &[]);

    {
        let _pending = MergeTransaction::new(image.path(), root.path(), &protect)
            .run_pending()
            .unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"new\n");
    }

    assert_eq!(fs::read(destination).unwrap(), b"old\n");
    assert_no_transaction_files(root.path());
}

#[cfg(unix)]
#[test]
fn restrictive_directory_mode_is_applied_after_children() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&image.path().join("opt/locked/child"), b"payload\n");
    fs::set_permissions(
        image.path().join("opt/locked"),
        fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    let protect = ConfigProtect::new(&[], &[]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("opt/locked/child")).unwrap(),
        b"payload\n"
    );
    assert_eq!(
        fs::metadata(root.path().join("opt/locked"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o555
    );
}

#[cfg(unix)]
#[test]
fn symlink_blocked_by_directory_uses_a_backup_name() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    write(&root.path().join("opt/item/keep"), b"keep\n");
    fs::create_dir_all(image.path().join("opt")).unwrap();
    symlink("target", image.path().join("opt/item")).unwrap();
    let protect = ConfigProtect::new(&[], &[]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("opt/item/keep")).unwrap(),
        b"keep\n"
    );
    assert_eq!(
        fs::read_link(root.path().join("opt/item.backup.0000")).unwrap(),
        Path::new("target")
    );
}

#[cfg(unix)]
#[test]
fn replacing_one_hardlink_does_not_modify_its_sibling() {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let destination = root.path().join("usr/bin/tool");
    let sibling = root.path().join("usr/bin/tool-old-link");
    write(&destination, b"old\n");
    fs::hard_link(&destination, &sibling).unwrap();
    write(&image.path().join("usr/bin/tool"), b"new\n");
    let protect = ConfigProtect::new(&[], &[]);

    MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert_eq!(fs::read(destination).unwrap(), b"new\n");
    assert_eq!(fs::read(sibling).unwrap(), b"old\n");
}

#[cfg(target_os = "linux")]
#[test]
fn existing_special_destination_is_not_replaced() {
    use std::process::Command;

    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let source = image.path().join("run/control");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&source)
            .status()
            .unwrap()
            .success()
    );
    write(&root.path().join("run/control"), b"existing\n");
    let protect = ConfigProtect::new(&[], &[]);

    let result = MergeTransaction::new(image.path(), root.path(), &protect)
        .run()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("run/control")).unwrap(),
        b"existing\n"
    );
    assert!(result.contents.contains(&ContentEntry::Fifo {
        path: "run/control".to_string(),
    }));
}

#[cfg(all(unix, target_os = "linux"))]
#[test]
fn pending_rollback_works_when_image_and_root_are_on_different_devices() {
    use std::os::unix::fs::MetadataExt;

    let image = tempfile::tempdir().unwrap();
    let Ok(root) = tempfile::Builder::new()
        .prefix("diverge-cross-device-")
        .tempdir_in("/dev/shm")
    else {
        return;
    };
    if fs::metadata(image.path()).unwrap().dev() == fs::metadata(root.path()).unwrap().dev() {
        return;
    }
    write(&image.path().join("usr/bin/tool"), b"payload\n");
    write(&root.path().join("usr/bin/tool"), b"old\n");
    let protect = ConfigProtect::new(&[], &[]);

    let pending = MergeTransaction::new(image.path(), root.path(), &protect)
        .run_pending()
        .unwrap();

    assert_eq!(
        fs::read(root.path().join("usr/bin/tool")).unwrap(),
        b"payload\n"
    );
    pending.rollback().unwrap();
    assert_eq!(
        fs::read(root.path().join("usr/bin/tool")).unwrap(),
        b"old\n"
    );
    assert_no_transaction_files(root.path());
}

#[cfg(unix)]
#[test]
fn unmerge_preserves_other_owned_and_retargeted_paths() {
    use std::os::unix::fs::symlink;
    use std::time::UNIX_EPOCH;

    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("usr/bin/shared");
    let link = root.path().join("usr/bin/current");
    write(&file, b"same\n");
    symlink("new-target", &link).unwrap();
    let file_metadata = fs::metadata(&file).unwrap();
    let link_metadata = fs::symlink_metadata(&link).unwrap();
    let entries = [
        ContentEntry::RecordedFile {
            path: "usr/bin/shared".to_string(),
            digest: diverge::manifest::checksum_str(b"same\n", "MD5").unwrap(),
            mtime: file_metadata
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        },
        ContentEntry::RecordedSymlink {
            path: "usr/bin/current".to_string(),
            target: "old-target".to_string(),
            mtime: link_metadata
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        },
    ];

    let result = unmerge_with_owners(root.path(), &entries, &["usr/bin/shared"]).unwrap();

    assert_eq!(fs::read(&file).unwrap(), b"same\n");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("new-target"));
    assert_eq!(
        result.kept_files,
        ["usr/bin/shared".to_string(), "usr/bin/current".to_string()]
    );
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn assert_no_transaction_files(root: &Path) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let metadata = fs::symlink_metadata(entry.path()).unwrap();
            assert!(
                !entry.file_name().to_string_lossy().starts_with(".diverge-"),
                "transaction artifact remained at {}",
                entry.path().display()
            );
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                pending.push(entry.path());
            }
        }
    }
}
