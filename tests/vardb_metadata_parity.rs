use std::collections::BTreeMap;

use diverge::dbapi::PackageMetadata;

#[test]
fn vardb_record_and_reload_preserves_policy_and_soname_metadata() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    let raw = BTreeMap::from([
        ("CHOST".to_string(), "x86_64-pc-linux-gnu".to_string()),
        ("LICENSE".to_string(), "GPL-2".to_string()),
        ("PROPERTIES".to_string(), "live".to_string()),
        ("RESTRICT".to_string(), "test".to_string()),
        ("PROVIDES".to_string(), "x86_64: libtool.so.1".to_string()),
        ("REQUIRES".to_string(), "x86_64: libc.so.6".to_string()),
        ("DEFINED_PHASES".to_string(), "compile install".to_string()),
        ("INHERITED".to_string(), "toolchain-funcs".to_string()),
    ]);
    let metadata = PackageMetadata {
        slot: Some("0".to_string()),
        eapi: Some("8".to_string()),
        deps: raw.clone(),
        ..PackageMetadata::default()
    };

    diverge::vardb::record_install(&vdb, "app-misc/tool-1", &metadata, &[]).unwrap();
    let loaded = diverge::vardb::load(&vdb).unwrap();
    let installed = loaded.metadata("app-misc/tool-1").unwrap();

    for (key, value) in raw {
        assert_eq!(installed.raw(&key), Some(value.as_str()), "missing {key}");
    }
    assert_eq!(installed.raw("COUNTER"), Some("1"));
}
