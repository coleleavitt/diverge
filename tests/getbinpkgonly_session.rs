use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::gpkg::Gpkg;
use diverge::manifest::checksum_str;
use diverge::session::Session;

#[derive(Default)]
struct BinaryOnlySpawner;

impl PhaseSpawner for BinaryOnlySpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            exit_code: None,
            phase,
            success: matches!(phase, Phase::PkgPreinst | Phase::PkgPostinst),
            message: Some("source build must not run".to_string()),
        }
    }
}

#[test]
fn getbinpkgonly_fetches_and_merges_without_source_fallback() {
    let root = tempfile::tempdir().unwrap();
    let binhost = fixture(root.path(), true);
    let package = gpkg_fixture();
    write(&binhost.join("app-misc/hello-1.gpkg.tar"), &package);
    packages_index(&binhost, &package);

    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--getbinpkgonly=y", "app-misc/hello"]).unwrap();
    let mut spawner = BinaryOnlySpawner;
    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(report.merged, ["app-misc/hello-1"]);
    assert_eq!(
        fs::read(root.path().join("usr/bin/hello")).unwrap(),
        b"hello from binhost\n"
    );
}

#[test]
fn getbinpkgonly_fails_when_binhost_has_no_matching_package() {
    let root = tempfile::tempdir().unwrap();
    let binhost = fixture(root.path(), false);
    write(
        &binhost.join("Packages"),
        b"VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 0\n\n",
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--getbinpkgonly=y", "app-misc/hello"]).unwrap();
    let mut spawner = BinaryOnlySpawner;
    let error = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap_err();

    assert!(error.to_string().contains("no binary package"));
    assert!(!root.path().join("usr/bin/hello").exists());
}

fn fixture(root: &Path, with_binpkg: bool) -> std::path::PathBuf {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), b"gentoo\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()).as_bytes(),
    );
    let binhost = root.join("remote-binhost");
    fs::create_dir_all(&binhost).unwrap();
    write(
        &root.join("etc/portage/make.conf"),
        format!(
            "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nPORTAGE_BINHOST=file://{}\n{}",
            binhost.display(),
            if with_binpkg { "" } else { "PKGDIR=/pkgdir\n" }
        )
        .as_bytes(),
    );
    binhost
}

fn gpkg_fixture() -> Vec<u8> {
    let owner = fs::metadata(".").unwrap();
    let mut image = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut image);
        let data = b"hello from binhost\n";
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_uid(u64::from(owner.uid()));
        header.set_gid(u64::from(owner.gid()));
        header.set_mtime(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder
            .append_data(&mut header, "image/usr/bin/hello", data.as_slice())
            .unwrap();
        builder.finish().unwrap();
    }
    image.resize(image.len().next_multiple_of(10 * 1024), 0);
    Gpkg::new(
        BTreeMap::from([
            ("CPV".to_string(), b"app-misc/hello-1".to_vec()),
            ("SLOT".to_string(), b"0".to_vec()),
            ("EAPI".to_string(), b"8".to_vec()),
            ("KEYWORDS".to_string(), b"amd64".to_vec()),
        ]),
        image,
    )
    .encode()
}

fn packages_index(binhost: &Path, package: &[u8]) {
    write(
        &binhost.join("Packages"),
        format!(
            "VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 1\n\nCPV: app-misc/hello-1\nPATH: app-misc/hello-1.gpkg.tar\nSIZE: {}\nSHA256: {}\nSLOT: 0\nEAPI: 8\nKEYWORDS: amd64\n\n",
            package.len(),
            checksum_str(package, "SHA256").unwrap()
        )
        .as_bytes(),
    );
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}
