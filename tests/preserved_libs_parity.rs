//! Behavioral ports of:
//! - `portage/util/_dyn_libs/PreservedLibsRegistry.py`
//! - `portage/dbapi/vartree.py::_find_libs_to_preserve`
//! - `portage/dbapi/vartree.py::_find_unused_preserved_libs`

#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use diverge::dynlibs::{InstalledDynlibIndex, NeededElfEntry};
use diverge::preserved_libs::{
    PRESERVED_LIBS_REGISTRY_PATH,
    PreservedLibOwner,
    PreservedLibPath,
    PreservedLibsCommitStatus,
    PreservedLibsLoadStatus,
    PreservedLibsRegistry,
};
use serde_json::{Value, json};

fn rooted(root: &Path, path: &str) -> PathBuf {
    root.join(path.trim_start_matches('/'))
}

fn write_file(root: &Path, path: &str) {
    let path = rooted(root, path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"ELF fixture").unwrap();
}

fn write_registry(root: &Path, value: &[u8]) {
    let path = root.join(PRESERVED_LIBS_REGISTRY_PATH);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value).unwrap();
}

fn add(index: &mut InstalledDynlibIndex, owner: &str, value: &str) {
    index
        .add(Some(owner), NeededElfEntry::parse(value).unwrap())
        .unwrap();
}

fn owner(cpv: &str, slot: &str, counter: &str) -> PreservedLibOwner {
    PreservedLibOwner::new(cpv, slot, counter).unwrap()
}

fn strings<'a>(
    paths: impl IntoIterator<Item = &'a diverge::preserved_libs::PreservedLibPath>,
) -> BTreeSet<String> {
    paths
        .into_iter()
        .map(|path| path.as_str().to_string())
        .collect()
}

#[test]
fn portage_json_loads_prunes_and_rewrites_atomically() {
    let temp = tempfile::tempdir().unwrap();
    write_file(temp.path(), "/usr/lib/libfoo.so.1.2");
    symlink("libfoo.so.1.2", rooted(temp.path(), "/usr/lib/libfoo.so.1")).unwrap();
    write_registry(
        temp.path(),
        serde_json::to_vec_pretty(&json!({
            "sys-libs/foo:0": [
                "sys-libs/foo-1.2",
                17,
                [
                    "/usr/lib/libfoo.so.1",
                    "/usr/lib/libfoo.so.1.2",
                    "/usr/lib/libfoo-missing.so.1"
                ]
            ]
        }))
        .unwrap()
        .as_slice(),
    );

    let mut registry = PreservedLibsRegistry::load(temp.path()).unwrap();
    assert_eq!(
        registry.load_status(),
        &PreservedLibsLoadStatus::CurrentJson
    );
    let record = registry.record("sys-libs/foo", "0").unwrap();
    assert_eq!(record.owner().cpv(), "sys-libs/foo-1.2");
    assert_eq!(record.owner().slot(), "0");
    assert_eq!(record.owner().counter(), "17");
    assert_eq!(
        strings(record.paths()),
        BTreeSet::from([
            "/usr/lib/libfoo.so.1".to_string(),
            "/usr/lib/libfoo.so.1.2".to_string(),
        ])
    );

    assert_eq!(
        registry.commit().unwrap(),
        PreservedLibsCommitStatus::Written
    );
    assert_eq!(
        registry.commit().unwrap(),
        PreservedLibsCommitStatus::Unchanged
    );
    let document: Value = serde_json::from_slice(&fs::read(registry.path()).unwrap()).unwrap();
    assert_eq!(document["sys-libs/foo:0"][0], "sys-libs/foo-1.2");
    assert_eq!(document["sys-libs/foo:0"][1], "17");
    assert_eq!(document["sys-libs/foo:0"][2].as_array().unwrap().len(), 2);
    assert!(
        fs::read_dir(registry.path().parent().unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("diverge-part"))
    );
}

#[test]
fn legacy_pickle_is_read_and_changed_data_is_written_as_json() {
    let temp = tempfile::tempdir().unwrap();
    write_file(temp.path(), "/lib/liblegacy.so.1");
    let document = BTreeMap::from([(
        "sys-libs/legacy:0".to_string(),
        (
            "sys-libs/legacy-1".to_string(),
            4_i64,
            BTreeSet::from(["/lib/liblegacy.so.1".to_string()]),
        ),
    )]);
    write_registry(
        temp.path(),
        &serde_pickle::to_vec(&document, serde_pickle::SerOptions::new()).unwrap(),
    );

    let mut registry = PreservedLibsRegistry::load(temp.path()).unwrap();
    assert_eq!(
        registry.load_status(),
        &PreservedLibsLoadStatus::LegacyPickle
    );
    assert_eq!(
        registry
            .record("sys-libs/legacy", "0")
            .unwrap()
            .owner()
            .counter(),
        "4"
    );
    registry
        .register(
            owner("sys-libs/legacy-2", "0", " 5 "),
            ["/lib/liblegacy.so.1"],
        )
        .unwrap();
    assert_eq!(
        registry.commit().unwrap(),
        PreservedLibsCommitStatus::Written
    );
    let value: Value = serde_json::from_slice(&fs::read(registry.path()).unwrap()).unwrap();
    assert_eq!(value["sys-libs/legacy:0"][0], "sys-libs/legacy-2");
    assert_eq!(value["sys-libs/legacy:0"][1], "5");
}

#[test]
fn corrupt_registry_recovers_without_destroying_the_original() {
    let temp = tempfile::tempdir().unwrap();
    let corrupt = b"this is neither JSON nor pickle";
    write_registry(temp.path(), corrupt);

    let mut registry = PreservedLibsRegistry::load(temp.path()).unwrap();
    assert!(matches!(
        registry.load_status(),
        PreservedLibsLoadStatus::RecoveredCorrupt { .. }
    ));
    assert!(registry.is_empty());
    assert_eq!(
        registry.commit().unwrap(),
        PreservedLibsCommitStatus::Unchanged
    );
    assert_eq!(fs::read(registry.path()).unwrap(), corrupt);
}

#[test]
fn normalized_links_may_cross_root_directories_but_paths_may_not_traverse() {
    let temp = tempfile::tempdir().unwrap();
    write_file(temp.path(), "/usr/lib/libfoo.so.1.2");
    fs::create_dir_all(rooted(temp.path(), "/lib")).unwrap();
    symlink(
        "../usr/lib/libfoo.so.1.2",
        rooted(temp.path(), "/lib/libfoo.so.1"),
    )
    .unwrap();
    write_registry(
        temp.path(),
        &serde_json::to_vec(&json!({
            "sys-libs/foo:0": [
                "sys-libs/foo-1.2",
                "1",
                ["/lib/libfoo.so.1", "/usr/lib/libfoo.so.1.2"]
            ]
        }))
        .unwrap(),
    );

    let registry = PreservedLibsRegistry::load(temp.path()).unwrap();
    assert_eq!(registry.preserved_paths().len(), 2);
    assert!(PreservedLibPath::new("/usr/lib/../etc/passwd").is_err());
}

#[test]
fn outgoing_provider_chain_and_soname_links_are_retained() {
    let temp = tempfile::tempdir().unwrap();
    for path in [
        "/usr/lib/libbase.so.1.0",
        "/usr/lib/libtop.so.1.0",
        "/usr/lib/libunused.so.1.0",
    ] {
        write_file(temp.path(), path);
    }
    for (link, target) in [
        ("/usr/lib/libbase.so.1", "libbase.so.1.0"),
        ("/usr/lib/libtop.so.1", "libtop.so.1.0"),
        ("/usr/lib/libunused.so.1", "libunused.so.1.0"),
    ] {
        symlink(target, rooted(temp.path(), link)).unwrap();
    }

    let mut index = InstalledDynlibIndex::new(&["/lib", "/usr/lib"]);
    add(
        &mut index,
        "sys-libs/stack-1",
        "X86_64;/usr/lib/libbase.so.1.0;libbase.so.1;;;x86_64",
    );
    add(
        &mut index,
        "sys-libs/stack-1",
        "X86_64;/usr/lib/libtop.so.1.0;libtop.so.1;;libbase.so.1;x86_64",
    );
    add(
        &mut index,
        "sys-libs/stack-1",
        "X86_64;/usr/lib/libunused.so.1.0;libunused.so.1;;;x86_64",
    );
    add(
        &mut index,
        "app-misc/consumer-1",
        "X86_64;/usr/bin/consumer;;;libtop.so.1;x86_64",
    );

    let mut registry = PreservedLibsRegistry::load(temp.path()).unwrap();
    let plan = registry
        .plan_preservation(
            &index,
            owner("sys-libs/stack-2", "0", "8"),
            &BTreeSet::from(["sys-libs/stack-1".to_string()]),
        )
        .unwrap();
    assert_eq!(
        strings(plan.retained_paths()),
        BTreeSet::from([
            "/usr/lib/libbase.so.1".to_string(),
            "/usr/lib/libbase.so.1.0".to_string(),
            "/usr/lib/libtop.so.1".to_string(),
            "/usr/lib/libtop.so.1.0".to_string(),
        ])
    );

    let applied = registry.apply(plan).unwrap();
    assert_eq!(applied.commit_status(), PreservedLibsCommitStatus::Written);
    assert_eq!(applied.registered_paths().len(), 4);
    assert_eq!(
        registry
            .record("sys-libs/stack", "0")
            .unwrap()
            .owner()
            .cpv(),
        "sys-libs/stack-2"
    );
}

#[test]
fn visible_replacement_provider_avoids_preservation() {
    let temp = tempfile::tempdir().unwrap();
    write_file(temp.path(), "/usr/lib/libfoo.so.1.0");
    write_file(temp.path(), "/lib/libfoo.so.1");

    let mut index = InstalledDynlibIndex::new(&["/lib", "/usr/lib"]);
    add(
        &mut index,
        "sys-libs/foo-1",
        "X86_64;/usr/lib/libfoo.so.1.0;libfoo.so.1;;;x86_64",
    );
    add(
        &mut index,
        "sys-libs/foo-2",
        "X86_64;/lib/libfoo.so.1;libfoo.so.1;;;x86_64",
    );
    add(
        &mut index,
        "app-misc/consumer-1",
        "X86_64;/usr/bin/consumer;;;libfoo.so.1;x86_64",
    );

    let registry = PreservedLibsRegistry::load(temp.path()).unwrap();
    let plan = registry
        .plan_preservation(
            &index,
            owner("sys-libs/foo-2", "0", "2"),
            &BTreeSet::from(["sys-libs/foo-1".to_string()]),
        )
        .unwrap();
    assert!(plan.retained_paths().is_empty());
}

#[test]
fn unused_provider_chain_is_unlinked_and_removed_from_registry() {
    let temp = tempfile::tempdir().unwrap();
    for path in ["/usr/lib/libbase.so.1.0", "/usr/lib/libtop.so.1.0"] {
        write_file(temp.path(), path);
    }
    for (link, target) in [
        ("/usr/lib/libbase.so.1", "libbase.so.1.0"),
        ("/usr/lib/libtop.so.1", "libtop.so.1.0"),
    ] {
        symlink(target, rooted(temp.path(), link)).unwrap();
    }
    let paths = [
        "/usr/lib/libbase.so.1",
        "/usr/lib/libbase.so.1.0",
        "/usr/lib/libtop.so.1",
        "/usr/lib/libtop.so.1.0",
    ];
    let mut registry = PreservedLibsRegistry::load(temp.path()).unwrap();
    registry
        .register(owner("sys-libs/stack-2", "0", "8"), paths)
        .unwrap();
    registry.commit().unwrap();

    let mut index = InstalledDynlibIndex::new(&["/usr/lib"]);
    add(
        &mut index,
        "sys-libs/stack-2",
        "X86_64;/usr/lib/libbase.so.1.0;libbase.so.1;;;x86_64",
    );
    add(
        &mut index,
        "sys-libs/stack-2",
        "X86_64;/usr/lib/libtop.so.1.0;libtop.so.1;;libbase.so.1;x86_64",
    );

    let plan = registry.plan_prune(&index, &BTreeSet::new()).unwrap();
    assert_eq!(
        strings(plan.paths_to_unlink()),
        strings(registry.preserved_paths().iter())
    );
    let applied = registry.apply(plan).unwrap();
    assert_eq!(applied.unlinked_paths().len(), 4);
    assert!(registry.is_empty());
    for path in paths {
        assert!(!rooted(temp.path(), path).exists());
    }
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(registry.path()).unwrap()).unwrap(),
        json!({})
    );
}

#[test]
fn preserved_dependency_cycles_are_kept_conservatively() {
    let temp = tempfile::tempdir().unwrap();
    write_file(temp.path(), "/usr/lib/liba.so.1");
    write_file(temp.path(), "/usr/lib/libb.so.1");
    let mut registry = PreservedLibsRegistry::load(temp.path()).unwrap();
    registry
        .register(
            owner("sys-libs/cycle-1", "0", "1"),
            ["/usr/lib/liba.so.1", "/usr/lib/libb.so.1"],
        )
        .unwrap();

    let mut index = InstalledDynlibIndex::new(&["/usr/lib"]);
    add(
        &mut index,
        "sys-libs/cycle-1",
        "X86_64;/usr/lib/liba.so.1;liba.so.1;;libb.so.1;x86_64",
    );
    add(
        &mut index,
        "sys-libs/cycle-1",
        "X86_64;/usr/lib/libb.so.1;libb.so.1;;liba.so.1;x86_64",
    );

    let plan = registry.plan_prune(&index, &BTreeSet::new()).unwrap();
    assert!(plan.removals().is_empty());
    assert!(plan.paths_to_unlink().is_empty());
}

#[test]
fn parent_symlink_swap_cannot_escape_root_during_apply() {
    let temp = tempfile::tempdir().unwrap();
    write_file(temp.path(), "/usr/lib/libfoo.so.1");
    let mut registry = PreservedLibsRegistry::load(temp.path()).unwrap();
    registry
        .register(owner("sys-libs/foo-1", "0", "1"), ["/usr/lib/libfoo.so.1"])
        .unwrap();

    let mut index = InstalledDynlibIndex::new(&["/usr/lib"]);
    add(
        &mut index,
        "sys-libs/foo-1",
        "X86_64;/usr/lib/libfoo.so.1;libfoo.so.1;;;x86_64",
    );
    let plan = registry.plan_prune(&index, &BTreeSet::new()).unwrap();
    assert_eq!(plan.paths_to_unlink().len(), 1);

    fs::remove_file(rooted(temp.path(), "/usr/lib/libfoo.so.1")).unwrap();
    fs::remove_dir(rooted(temp.path(), "/usr/lib")).unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_file(outside.path(), "/libfoo.so.1");
    symlink(outside.path(), rooted(temp.path(), "/usr/lib")).unwrap();

    let error = registry.apply(plan).unwrap_err();
    assert!(error.to_string().contains("parent symlink escapes"));
    assert_eq!(
        fs::read(rooted(outside.path(), "/libfoo.so.1")).unwrap(),
        b"ELF fixture"
    );
}

#[test]
fn registry_parent_symlink_escape_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("var/lib")).unwrap();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), temp.path().join("var/lib/portage")).unwrap();

    let error = PreservedLibsRegistry::load(temp.path()).unwrap_err();
    assert!(error.to_string().contains("registry parent escapes"));
}
