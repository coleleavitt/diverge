//! Full observable ports of:
//! - `research/portage/lib/portage/tests/util/dyn_libs/test_soname_deps.py`
//! - `research/portage/lib/portage/tests/util/dyn_libs/test_installed_dynlibs.py`

#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;

use diverge::dep::SonameAtom;
use diverge::dynlibs::{
    InstalledDynlibIndex,
    NeededElfEntry,
    SonameDepsProcessor,
    installed_dynlibs,
};

fn entry(value: &str) -> NeededElfEntry {
    NeededElfEntry::parse(value).unwrap()
}

fn write(path: &std::path::Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"regular file").unwrap();
}

#[test]
fn internal_libraries_without_sonames_are_resolved_through_runpath() {
    let needed_elf_2 = [
        "X86_64;/sbin/ebtables;;/lib64/ebtables;libebt_802_3.so,libebtable_broute.so,libc.so.6;x86_64",
        "X86_64;/lib64/ebtables/libebtable_broute.so;;;libc.so.6;x86_64",
        "X86_64;/lib64/ebtables/libebt_802_3.so;;;libc.so.6;x86_64",
    ];
    let mut processor = SonameDepsProcessor::new("", "").unwrap();
    for line in needed_elf_2 {
        processor.add(entry(line)).unwrap();
    }

    assert_eq!(processor.provides(), None);
    assert_eq!(processor.requires().as_deref(), Some("x86_64: libc.so.6\n"));
}

#[test]
fn soname_metadata_applies_abi_intersection_and_exclusion_rules() {
    let mut processor = SonameDepsProcessor::new(
        "usr/lib/libfoo.so.1 libhidden.so.* opt/lib/*",
        "libskip.so usr/libexec/*",
    )
    .unwrap();
    for line in [
        "X86_64;/usr/lib/libfoo.so.1;libfoo.so.1;;libc.so.6;x86_64",
        "X86_64;/usr/bin/app;;/usr/lib;libfoo.so.1,libm.so.6,libskip.so;x86_64",
        "X86_64;/usr/lib/libhidden.so.1;libhidden.so.1;;;x86_64",
        "X86_64;/opt/lib/libopt.so.1;libopt.so.1;;;x86_64",
        "X86_64;/usr/libexec/helper;;;libignored.so;x86_64",
        "386;/usr/lib32/libcompat.so.1;libcompat.so.1;;;x86_32",
    ] {
        processor.add(entry(line)).unwrap();
    }

    let deps = processor.process();
    assert_eq!(
        deps.provides,
        BTreeSet::from([SonameAtom::new("x86_32", "libcompat.so.1")])
    );
    assert_eq!(
        deps.requires,
        BTreeSet::from([
            SonameAtom::new("x86_64", "libc.so.6"),
            SonameAtom::new("x86_64", "libm.so.6"),
        ])
    );
    assert_eq!(
        deps.provides_metadata().as_deref(),
        Some("x86_32: libcompat.so.1\n")
    );
    assert!(SonameDepsProcessor::new("'unterminated", "").is_err());
}

#[test]
fn needed_entries_are_bounded_and_processor_requires_an_abi_category() {
    assert!(NeededElfEntry::parse("X86_64;/usr/bin/foo").is_err());
    assert!(NeededElfEntry::parse(&"x".repeat(64 * 1024 + 1)).is_err());

    let mut processor = SonameDepsProcessor::new("", "").unwrap();
    let error = processor
        .add(entry("X86_64;/usr/bin/foo;;;libc.so.6"))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "missing ABI category for dynamic object: /usr/bin/foo"
    );
}

#[test]
fn installed_dynlibs_finds_regular_so_files() {
    let temp = tempfile::tempdir().unwrap();
    write(&temp.path().join("lib/libfoo.so"));
    assert!(installed_dynlibs(temp.path()).unwrap());
}

#[test]
fn installed_dynlibs_rejects_external_and_looping_symlinks() {
    let temp = tempfile::tempdir().unwrap();
    let library = temp.path().join("lib/libfoo.so");
    fs::create_dir_all(library.parent().unwrap()).unwrap();
    symlink("/outside/diverge-test-target", &library).unwrap();
    assert!(!installed_dynlibs(temp.path()).unwrap());

    fs::remove_file(&library).unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("libfoo.so.1"));
    symlink(outside.path(), temp.path().join("escape")).unwrap();
    symlink("../escape/libfoo.so.1", &library).unwrap();
    assert!(!installed_dynlibs(temp.path()).unwrap());

    fs::remove_file(&library).unwrap();
    symlink("libbar.so", &library).unwrap();
    symlink("libfoo.so", temp.path().join("lib/libbar.so")).unwrap();
    assert!(!installed_dynlibs(temp.path()).unwrap());
}

#[test]
fn installed_dynlibs_follows_relative_symlinks_inside_root() {
    let temp = tempfile::tempdir().unwrap();
    write(&temp.path().join("usr/lib/libfoo.so.1"));
    let library = temp.path().join("lib/libfoo.so");
    fs::create_dir_all(library.parent().unwrap()).unwrap();
    symlink("../usr/lib/libfoo.so.1", &library).unwrap();
    assert!(installed_dynlibs(temp.path()).unwrap());
}

#[test]
fn installed_dynlibs_maps_absolute_symlinks_back_inside_root() {
    let temp = tempfile::tempdir().unwrap();
    write(&temp.path().join("usr/lib/libfoo.so.1"));
    let library = temp.path().join("lib/libfoo.so");
    fs::create_dir_all(library.parent().unwrap()).unwrap();
    symlink("/usr/lib/libfoo.so.1", &library).unwrap();
    assert!(installed_dynlibs(temp.path()).unwrap());
}

#[test]
fn installed_index_answers_ownership_provider_and_preservation_queries() {
    let mut index = InstalledDynlibIndex::new(&["/lib", "/usr/lib"]);
    index
        .add(
            Some("sys-libs/foo-1"),
            entry("X86_64;/usr/lib/libfoo.so.1;libfoo.so.1;;;x86_64"),
        )
        .unwrap();
    index
        .add(
            Some("sys-libs/foo-compat-1"),
            entry("X86_64;/lib/libfoo.so.1;libfoo.so.1;;;x86_64"),
        )
        .unwrap();
    index
        .add(
            Some("app-misc/consumer-1"),
            entry("X86_64;/usr/bin/consumer;;;libfoo.so.1,libmissing.so.1"),
        )
        .unwrap();

    assert_eq!(
        index.owner_of("/usr/lib/libfoo.so.1").unwrap(),
        Some("sys-libs/foo-1")
    );
    assert_eq!(
        index.library_objects(),
        ["/lib/libfoo.so.1", "/usr/lib/libfoo.so.1"]
    );
    assert_eq!(
        index.providers_for("/usr/bin/consumer").unwrap()
            [&SonameAtom::new("x86_64", "libfoo.so.1")],
        BTreeSet::from([
            "/lib/libfoo.so.1".to_string(),
            "/usr/lib/libfoo.so.1".to_string(),
        ])
    );
    assert_eq!(
        index.consumers_of("/usr/lib/libfoo.so.1").unwrap(),
        BTreeSet::from(["/usr/bin/consumer".to_string()])
    );
    assert_eq!(
        index.broken_consumers()["/usr/bin/consumer"],
        BTreeSet::from([SonameAtom::new("x86_64", "libmissing.so.1")])
    );

    let only_primary = BTreeSet::from(["sys-libs/foo-1".to_string()]);
    assert!(
        index
            .consumers_requiring("/usr/lib/libfoo.so.1", &only_primary)
            .unwrap()
            .is_empty()
    );
    let both = BTreeSet::from([
        "sys-libs/foo-1".to_string(),
        "sys-libs/foo-compat-1".to_string(),
    ]);
    assert_eq!(
        index
            .consumers_requiring("/usr/lib/libfoo.so.1", &both)
            .unwrap(),
        BTreeSet::from(["/usr/bin/consumer".to_string()])
    );
}
