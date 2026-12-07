use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;
use diverge::session::Session;

#[test]
fn unmerge_removes_matching_world_atom_by_default() {
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--unmerge", "app-misc/hello"]).unwrap();

    let output = session.dispatch(&request);

    // unmerge.py: ">>> Unmerging (i of n) cpv...".
    assert!(
        output.contains(">>> Unmerging (1 of 1) app-misc/hello-1..."),
        "{output}"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("var/lib/portage/world")).unwrap(),
        ""
    );
}

#[test]
fn unmerge_deselect_n_preserves_world_atom() {
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());
    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--unmerge", "--deselect=n", "app-misc/hello"]).unwrap();

    let output = session.dispatch(&request);

    assert!(
        output.contains(">>> Unmerging (1 of 1) app-misc/hello-1..."),
        "{output}"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("var/lib/portage/world")).unwrap(),
        "app-misc/hello\n"
    );
}

fn fixture(root: &Path) {
    let world = root.join("var/lib/portage/world");
    fs::create_dir_all(world.parent().unwrap()).unwrap();
    fs::write(world, "app-misc/hello\n").unwrap();
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/hello-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("8".to_string()),
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();
}
