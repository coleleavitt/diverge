//! Complete observable ports for remaining standalone `portage.util` helpers.
//!
//! References:
//! - `research/portage/lib/portage/tests/util/test_atomic_ofstream.py`
//! - `research/portage/lib/portage/tests/util/test_install_mask.py`
//! - `research/portage/lib/portage/tests/util/test_stackDictList.py`
//! - `research/portage/lib/portage/tests/util/test_uniqueArray.py`
//! - `research/portage/lib/portage/tests/util/test_shelve.py`

use std::collections::BTreeMap;
use std::io::{self, Write};

use diverge::util::{
    InstallMask,
    ShelfValues,
    atomic_write_with,
    dump_shelf_records,
    install_mask_dir,
    restore_shelf_records,
    stack_dictlist,
    unique_array,
    write_atomic,
};

fn dict(key: &str, values: &[&str]) -> BTreeMap<String, Vec<String>> {
    [(
        key.to_string(),
        values.iter().map(|value| (*value).to_string()).collect(),
    )]
    .into_iter()
    .collect()
}

#[test]
fn unique_array_preserves_first_equal_values_without_hashing() {
    assert_eq!(unique_array([1, 1, 1, 2, 3, 4, 4]), [1, 2, 3, 4]);
    assert_eq!(
        unique_array([vec![1], vec![1], Vec::<i32>::new(), Vec::new()]),
        [vec![1], Vec::new()]
    );
}

#[test]
fn stack_dictlist_applies_incremental_clear_and_removal() {
    assert_eq!(
        stack_dictlist(
            &[Some(dict("a", &["b"])), Some(dict("x", &["y"]))],
            false,
            &[],
        ),
        [
            ("a".to_string(), vec!["b".to_string()]),
            ("x".to_string(), vec!["y".to_string()]),
        ]
        .into_iter()
        .collect()
    );
    assert!(
        stack_dictlist(
            &[
                Some(dict("KEYWORDS", &["alpha", "x86"])),
                Some(dict("KEYWORDS", &["-*"])),
            ],
            true,
            &[],
        )
        .is_empty()
    );
    assert_eq!(
        stack_dictlist(
            &[
                Some(dict("KEYWORDS", &["alpha", "x86"])),
                Some(dict("KEYWORDS", &["-x86"])),
            ],
            true,
            &[],
        ),
        dict("KEYWORDS", &["alpha"])
    );
}

#[test]
fn shelf_pickle_records_dump_and_restore_portage_value_shapes() {
    use serde_pickle::Value;

    let cases: Vec<ShelfValues> = vec![
        [
            (
                "portage-2.3.89.tar.bz2".to_string(),
                Value::String("sys-apps/portage-2.3.89".to_string()),
            ),
            (
                "portage-2.3.99.tar.bz2".to_string(),
                Value::String("sys-apps/portage-2.3.99".to_string()),
            ),
        ]
        .into_iter()
        .collect(),
        [
            (
                "portage-2.3.89.tar.bz2".to_string(),
                Value::F64(1_720_000_000.25),
            ),
            (
                "portage-2.3.99.tar.bz2".to_string(),
                Value::F64(1_720_000_001.5),
            ),
        ]
        .into_iter()
        .collect(),
        [
            (
                "portage-2.3.89.tar.bz2".to_string(),
                Value::Tuple(vec![Value::I64(0), Value::F64(1_720_000_000.25)]),
            ),
            (
                "portage-2.3.99.tar.bz2".to_string(),
                Value::Tuple(vec![Value::I64(0), Value::F64(1_720_000_001.5)]),
            ),
        ]
        .into_iter()
        .collect(),
    ];

    for values in cases {
        let root = tempfile::tempdir().unwrap();
        let dump = root.path().join("shelf.pickle");
        dump_shelf_records(&dump, &values).unwrap();
        assert_eq!(restore_shelf_records(&dump).unwrap(), values);
    }
}

#[test]
fn atomic_write_rolls_back_errors_and_open_failures() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("foo");
    let error = atomic_write_with(&target, true, |file| {
        file.write_all(b"hello")?;
        Err(io::Error::from_raw_os_error(28))
    })
    .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(28));
    assert!(!target.exists());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

    assert!(write_atomic(root.path().join("bad/path"), b"").is_err());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn atomic_write_follows_reachable_broken_links_and_preserves_mode() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    for (link_target, remains_link) in [("foo/bar/baz", false), ("baz", true)] {
        let root = tempfile::tempdir().unwrap();
        let link = root.path().join("symlink");
        symlink(link_target, &link).unwrap();
        write_atomic(&link, b"foo").unwrap();
        assert_eq!(std::fs::read(&link).unwrap(), b"foo");
        assert_eq!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            remains_link
        );
    }

    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("mode");
    std::fs::write(&target, b"old").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o604)).unwrap();
    let before = std::fs::metadata(&target).unwrap();
    write_atomic(&target, b"new").unwrap();
    let after = std::fs::metadata(&target).unwrap();
    assert_ne!(before.ino(), after.ino());
    assert_eq!(after.mode() & 0o7777, 0o604);
}

#[test]
fn install_mask_matches_ordered_anchored_and_basename_rules() {
    let cases: Vec<(&str, Vec<(&str, bool)>)> = vec![
        (
            "/foo/bar/ -/foo/bar/*.foo -*.baz",
            vec![
                ("foo/bar/baz", true),
                ("foo/bar/", true),
                ("foo/bar", false),
                ("foo/bar/baz.foo", false),
                ("foo/bar/baz.baz", false),
                ("foo/bar/baz.bar", true),
            ],
        ),
        (
            "/foo/bar -/foo/bar/*.foo -*.baz",
            vec![
                ("foo/bar/baz", true),
                ("foo/bar/", true),
                ("foo/bar", true),
                ("foo/bar/baz.foo", false),
                ("foo/bar/baz.baz", false),
                ("foo/bar/baz.bar", true),
            ],
        ),
        (
            "/foo*",
            vec![
                ("foo", true),
                ("foo/", true),
                ("foobar", true),
                ("foobar/", true),
            ],
        ),
        (
            "/foo*/",
            vec![
                ("foo", false),
                ("foo/", true),
                ("foobar", false),
                ("foobar/", true),
            ],
        ),
        (
            "/usr/share/locale -/usr/share/locale/en* -/usr/share/locale/kf5_all_languages -/usr/share/locale/locale.alias",
            vec![
                ("usr/share/locale/en", false),
                ("usr/share/locale/en_GB", false),
                ("usr/share/locale/en/kf5_all_languages", false),
                ("usr/share/locale/locale.alias", false),
                ("usr/share/locale/es", true),
                ("usr/share/locale/fr", true),
                ("usr/share/locale", true),
            ],
        ),
    ];

    for (specification, paths) in cases {
        let mask = InstallMask::new(specification);
        for (path, expected) in paths {
            assert_eq!(
                mask.matches(path),
                expected,
                "{specification:?} with {path:?}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn install_mask_removes_masked_symlink_directories_bottom_up() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("foo");
    let target = base.join("bar");
    let link = base.join("baz");
    std::fs::create_dir(&base).unwrap();
    std::fs::create_dir(&target).unwrap();
    symlink(&target, &link).unwrap();

    install_mask_dir(root.path(), &InstallMask::new("/foo/")).unwrap();

    assert!(!link.try_exists().unwrap());
    assert!(!base.try_exists().unwrap());
}
