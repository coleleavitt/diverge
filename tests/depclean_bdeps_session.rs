use std::collections::HashMap;
use std::fs;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::session::Session;

#[test]
fn depclean_with_bdeps_n_drops_build_only_dependencies() {
    let root = tempfile::tempdir().unwrap();
    let world = root.path().join("var/lib/portage/world");
    fs::create_dir_all(world.parent().unwrap()).unwrap();
    fs::write(&world, "app-misc/a\n").unwrap();

    let mut installed = PackageDb::new();
    let mut a = metadata();
    a.deps
        .insert("DEPEND".to_string(), "app-misc/b".to_string());
    a.deps
        .insert("RDEPEND".to_string(), "app-misc/c".to_string());
    installed.insert("app-misc/a-1", a);
    installed.insert("app-misc/b-1", metadata());
    installed.insert("app-misc/c-1", metadata());
    let session = Session {
        config_root: root.path().to_path_buf(),
        eroot: root.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: HashMap::new(),
        available: PackageDb::new(),
        installed,
        profile: None,
        repos: Vec::new(),
    };

    let default = diverge::parse(["--depclean", "--pretend"]).unwrap();
    let without_build = diverge::parse(["--depclean", "--pretend", "--with-bdeps=n"]).unwrap();

    assert!(
        session
            .depclean_report(&default)
            .contains("Total: 0 package(s)")
    );
    let report = session.depclean_report(&without_build);
    assert!(report.contains("app-misc/b-1"), "{report}");
    assert!(!report.contains("app-misc/c-1"), "{report}");
}

fn metadata() -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    }
}
