use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::tbz2::Tbz2;

#[test]
fn configured_xpak_buildpkg_writes_standard_tbz2() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fixture(root, "BINPKG_FORMAT=xpak\nBINPKG_COMPRESS=bzip2\n");
    let image = root.join("image");
    write(&image.join("usr/bin/hello"), b"hello from xpak\n");
    let request = diverge::parse(["--buildpkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;

    let report = diverge::session::Session::load(root, root)
        .unwrap()
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    let package = root.join("var/cache/binpkgs/app-misc/hello-1.tbz2");
    assert_eq!(report.packaged, ["app-misc/hello-1"]);
    assert!(package.is_file());
    assert!(
        !root
            .join("var/cache/binpkgs/app-misc/hello-1.gpkg.tar")
            .exists()
    );
    assert_eq!(
        Tbz2::decode(&fs::read(&package).unwrap())
            .unwrap()
            .metadata
            .get("CPV")
            .map(Vec::as_slice),
        Some(b"app-misc/hello-1".as_slice())
    );
}

fn fixture(root: &Path, make_conf: &str) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), b"gentoo\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/hello-1"),
        b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()).as_bytes(),
    );
    write(
        &root.join("etc/portage/make.conf"),
        format!("ARCH=amd64\nACCEPT_KEYWORDS=amd64\n{make_conf}").as_bytes(),
    );
}

#[derive(Default)]
struct OkSpawner;

impl PhaseSpawner for OkSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}
