//! End-to-end `FEATURES=preserve-libs` Session behavior.
//!
//! Reference: `research/portage/lib/portage/dbapi/vartree.py`
//! (`_find_libs_to_preserve`, `_add_preserve_libs_to_contents`, and
//! `_prune_plib_registry`).

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::ContentEntry;
use diverge::preserved_libs::PreservedLibsRegistry;
use diverge::session::Session;

const OLD_PROVIDER: &str = "sys-libs/foo-1";
const NEW_PROVIDER: &str = "sys-libs/foo-2";
const CONSUMER: &str = "app-misc/consumer-1";
const OLD_NEEDED: &str = "X86_64;/usr/lib/libfoo.so.1.0;libfoo.so.1;;;x86_64";
const NEW_NEEDED: &str = "X86_64;/usr/lib/libfoo.so.2.0;libfoo.so.2;;;x86_64";
const CONSUMER_NEEDED: &str = "X86_64;/usr/bin/consumer;;;libfoo.so.1;x86_64";

fn metadata(needed: &str) -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".into()),
        eapi: Some("8".into()),
        deps: BTreeMap::from([("NEEDED.ELF.2".into(), needed.into())]),
        ..PackageMetadata::default()
    }
}

fn write(path: &Path, value: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, value).expect("write fixture");
}

fn install_fixture(root: &Path, cpv: &str, needed: &str, contents: &[ContentEntry]) {
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &metadata(needed),
        contents,
    )
    .expect("record fixture");
}

fn old_provider_contents() -> Vec<ContentEntry> {
    vec![
        ContentEntry::Dir { path: "usr".into() },
        ContentEntry::Dir {
            path: "usr/lib".into(),
        },
        ContentEntry::File {
            path: "usr/lib/libfoo.so.1.0".into(),
            protected: false,
        },
        ContentEntry::Symlink {
            path: "usr/lib/libfoo.so.1".into(),
            target: "libfoo.so.1.0".into(),
        },
    ]
}

fn prepare_installed_abi(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "FEATURES=\"preserve-libs\"\n",
    );
    write(&root.join("usr/lib/libfoo.so.1.0"), b"old abi");
    symlink("libfoo.so.1.0", root.join("usr/lib/libfoo.so.1")).expect("old soname link");
    write(&root.join("usr/bin/consumer"), b"consumer");
    install_fixture(root, OLD_PROVIDER, OLD_NEEDED, &old_provider_contents());
    install_fixture(
        root,
        CONSUMER,
        CONSUMER_NEEDED,
        &[
            ContentEntry::Dir { path: "usr".into() },
            ContentEntry::Dir {
                path: "usr/bin".into(),
            },
            ContentEntry::File {
                path: "usr/bin/consumer".into(),
                protected: false,
            },
        ],
    );
}

#[test]
fn same_slot_abi_replacement_preserves_old_library_and_transfers_contents() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    prepare_installed_abi(root);

    let build = root.join("build/foo-2");
    let image = build.join("image");
    write(&image.join("usr/lib/libfoo.so.2.0"), b"new abi");
    symlink("libfoo.so.2.0", image.join("usr/lib/libfoo.so.2")).expect("new soname link");
    write(
        &build.join("build-info/NEEDED.ELF.2"),
        format!("{NEW_NEEDED}\n"),
    );

    let mut available = PackageDb::new();
    available.insert(NEW_PROVIDER, metadata(""));
    let mut session = Session::load(root, root).expect("load");
    session.available = available;
    session
        .install_image(NEW_PROVIDER, &image, true)
        .expect("same-slot replacement");

    assert!(root.join("usr/lib/libfoo.so.1.0").is_file());
    assert!(root.join("usr/lib/libfoo.so.1").is_symlink());
    assert!(!root.join("var/db/pkg/sys-libs/foo-1").exists());
    let new_contents = diverge::vardb::read_contents(&diverge::vardb::vdb_path(root), NEW_PROVIDER);
    assert!(
        new_contents
            .iter()
            .any(|entry| entry.path() == "usr/lib/libfoo.so.1.0")
    );
    assert!(
        new_contents
            .iter()
            .any(|entry| entry.path() == "usr/lib/libfoo.so.1")
    );
    let installed = diverge::vardb::load(diverge::vardb::vdb_path(root)).expect("load VDB");
    let needed = installed
        .metadata(NEW_PROVIDER)
        .and_then(|metadata| metadata.raw("NEEDED.ELF.2"))
        .expect("retained linkage metadata");
    assert!(needed.lines().any(|line| line == OLD_NEEDED));
    assert!(needed.lines().any(|line| line == NEW_NEEDED));

    let registry = PreservedLibsRegistry::load(root).expect("registry");
    let record = registry.record("sys-libs/foo", "0").expect("preserved ABI");
    assert_eq!(record.owner().cpv(), NEW_PROVIDER);
}

#[test]
fn removing_last_consumer_prunes_replaced_abi_and_updates_contents() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    prepare_installed_abi(root);

    let build = root.join("build/foo-2");
    let image = build.join("image");
    write(&image.join("usr/lib/libfoo.so.2.0"), b"new abi");
    symlink("libfoo.so.2.0", image.join("usr/lib/libfoo.so.2")).expect("new soname link");
    write(
        &build.join("build-info/NEEDED.ELF.2"),
        format!("{NEW_NEEDED}\n"),
    );
    let mut session = Session::load(root, root).expect("load");
    session.available.insert(NEW_PROVIDER, metadata(""));
    session
        .install_image(NEW_PROVIDER, &image, true)
        .expect("same-slot replacement");

    let session = Session::load(root, root).expect("reload");
    session
        .unmerge_action(&["app-misc/consumer".into()])
        .expect("remove consumer");

    assert!(!root.join("usr/lib/libfoo.so.1.0").exists());
    assert!(!root.join("usr/lib/libfoo.so.1").exists());
    assert!(root.join("usr/lib/libfoo.so.2.0").is_file());
    assert!(
        PreservedLibsRegistry::load(root)
            .expect("registry")
            .is_empty()
    );
    let new_contents = diverge::vardb::read_contents(&diverge::vardb::vdb_path(root), NEW_PROVIDER);
    assert!(
        new_contents
            .iter()
            .all(|entry| !entry.path().contains("libfoo.so.1"))
    );
    let installed = diverge::vardb::load(diverge::vardb::vdb_path(root)).expect("reload VDB");
    let needed = installed
        .metadata(NEW_PROVIDER)
        .and_then(|metadata| metadata.raw("NEEDED.ELF.2"))
        .expect("new linkage metadata");
    assert!(!needed.lines().any(|line| line == OLD_NEEDED));
    assert!(needed.lines().any(|line| line == NEW_NEEDED));
}

#[test]
fn direct_unmerge_preserves_provider_needed_by_installed_consumer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    prepare_installed_abi(root);
    let session = Session::load(root, root).expect("load");

    let removed = session
        .unmerge_action(&["sys-libs/foo".into()])
        .expect("unmerge provider");

    assert_eq!(removed, [OLD_PROVIDER]);
    assert!(!root.join("var/db/pkg/sys-libs/foo-1").exists());
    assert!(root.join("usr/lib/libfoo.so.1.0").is_file());
    assert!(root.join("usr/lib/libfoo.so.1").is_symlink());
    assert!(root.join("usr/bin/consumer").is_file());
    let registry = PreservedLibsRegistry::load(root).expect("registry");
    let record = registry.record("sys-libs/foo", "0").expect("preserved ABI");
    assert_eq!(record.owner().cpv(), OLD_PROVIDER);
}
