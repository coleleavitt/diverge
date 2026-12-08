use std::collections::HashMap;
use std::fs;

use diverge::cli::EmergeAction;
use diverge::dbapi::PackageDb;
use diverge::session::Session;

fn session(root: &std::path::Path) -> Session {
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        calling_environment: Default::default(),
        variables: HashMap::new(),
        available: PackageDb::new(),
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    }
}

#[test]
fn deselect_removes_matching_atom_without_unmerging_package() {
    let root = tempfile::tempdir().unwrap();
    let world = root.path().join("var/lib/portage/world");
    fs::create_dir_all(world.parent().unwrap()).unwrap();
    fs::write(&world, "app-misc/hello\napp-misc/other\napp-misc/slotted\n").unwrap();
    let request = diverge::parse(["--deselect", "app-misc/hello"]).unwrap();
    assert_eq!(request.action, EmergeAction::Deselect);

    let output = session(root.path()).dispatch(&request);

    assert!(output.contains("Removing app-misc/hello"), "{output}");
    assert_eq!(
        fs::read_to_string(world).unwrap(),
        "app-misc/other\napp-misc/slotted\n"
    );
}

#[test]
fn deselect_pretend_reports_without_writing() {
    let root = tempfile::tempdir().unwrap();
    let world = root.path().join("var/lib/portage/world");
    fs::create_dir_all(world.parent().unwrap()).unwrap();
    fs::write(&world, "app-misc/hello\n").unwrap();
    let request = diverge::parse(["--deselect", "--pretend", "app-misc/hello"]).unwrap();

    let output = session(root.path()).dispatch(&request);

    assert!(output.contains("Would remove app-misc/hello"), "{output}");
    assert_eq!(fs::read_to_string(world).unwrap(), "app-misc/hello\n");
}

#[test]
fn slotted_deselect_does_not_remove_unslotted_world_atom() {
    let root = tempfile::tempdir().unwrap();
    let world = root.path().join("var/lib/portage/world");
    fs::create_dir_all(world.parent().unwrap()).unwrap();
    fs::write(&world, "app-misc/hello\n").unwrap();
    let request = diverge::parse(["--deselect", "app-misc/hello:0"]).unwrap();

    let output = session(root.path()).dispatch(&request);

    assert!(output.contains("No matching atoms"), "{output}");
    assert_eq!(fs::read_to_string(world).unwrap(), "app-misc/hello\n");
}

#[test]
fn deselect_removes_named_set_from_world_sets() {
    let root = tempfile::tempdir().unwrap();
    let world_sets = root.path().join("var/lib/portage/world_sets");
    fs::create_dir_all(world_sets.parent().unwrap()).unwrap();
    fs::write(&world_sets, "@desktop\n@server\n").unwrap();
    let request = diverge::parse(["--deselect", "@desktop"]).unwrap();

    let output = session(root.path()).dispatch(&request);

    assert!(output.contains("world_sets"), "{output}");
    assert_eq!(fs::read_to_string(world_sets).unwrap(), "@server\n");
}
