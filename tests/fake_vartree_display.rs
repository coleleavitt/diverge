//! The merge list compares a package with the installed packages Display
//! reads from the depgraph's FakeVartree (`_frozen_config.trees`), which
//! FakeVartree._sync fills with one package per slot, the highest COUNTER
//! (_emerge/FakeVartree.py:328-367, PackageVirtualDbapi.cpv_inject).

use std::fs;
use std::path::Path;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn installed(root: &Path, cpv: &str, counter: &str) {
    let vdb = root.join("var/db/pkg").join(cpv);
    for (key, value) in [
        ("SLOT", "0"),
        ("EAPI", "8"),
        ("repository", "gentoo"),
        ("COUNTER", counter),
        ("CONTENTS", ""),
    ] {
        write(&vdb.join(key), &format!("{value}\n"));
    }
}

#[test]
fn a_damaged_vdb_slot_shows_only_the_highest_counter() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for version in ["1.5", "3"] {
        let metadata = "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n";
        write(
            &repo.join(format!("app-misc/pkg/pkg-{version}.ebuild")),
            metadata,
        );
        write(
            &repo.join(format!("metadata/md5-cache/app-misc/pkg-{version}")),
            metadata,
        );
    }
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    // Two versions in one slot: pkg-3 has the higher COUNTER, so the
    // FakeVartree holds only it, and pkg-1.5 is a downgrade from it rather
    // than a reinstall.
    installed(root, "app-misc/pkg-1.5", "2");
    installed(root, "app-misc/pkg-3", "3");
    let session = diverge::session::Session::load(root, root).unwrap();

    let output = session.dispatch(&diverge::parse(["-p", "=app-misc/pkg-1.5"]).unwrap());

    assert!(
        output.contains("[ebuild     UD ] app-misc/pkg-1.5 [3]"),
        "{output}"
    );
}
