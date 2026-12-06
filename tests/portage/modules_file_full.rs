//! Complete port of
//! `research/portage/lib/portage/tests/env/config/test_PortageModulesFile.py`.

use diverge::config::PortageModulesFile;

#[test]
fn modules_file_loads_valid_keys_and_rejects_empty_keys() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("modules");
    std::fs::write(
        &path,
        "foo.bar=spanky\nbaz=zmedico\nbob=antarus\nextra_key=ricer\n=6\n",
    )
    .unwrap();

    let modules = PortageModulesFile::load(&path).unwrap();

    assert_eq!(
        modules.values.get("foo.bar").map(String::as_str),
        Some("spanky")
    );
    assert_eq!(
        modules.values.get("baz").map(String::as_str),
        Some("zmedico")
    );
    assert_eq!(
        modules.values.get("bob").map(String::as_str),
        Some("antarus")
    );
    assert_eq!(
        modules.values.get("extra_key").map(String::as_str),
        Some("ricer")
    );
    assert!(!modules.values.contains_key(""));
    assert_eq!(modules.errors.len(), 1);
}

#[test]
fn modules_file_is_bounded_regular_and_last_value_wins() {
    let parsed = PortageModulesFile::parse("# comment\nfoo = first\ninvalid\nfoo=second\n");
    assert_eq!(parsed.values.get("foo").map(String::as_str), Some("second"));
    assert_eq!(parsed.errors.len(), 1);

    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("modules");
    std::fs::create_dir(&directory).unwrap();
    assert!(PortageModulesFile::load(directory).is_err());
}
