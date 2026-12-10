use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use diverge::binrepo::{BinpkgEmitOptions, PackagesIndex, emit_gpkg};
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::gpkg::{Gpkg, GpkgCompression};

#[test]
fn multi_instance_emission_generates_a_portage_packages_index() {
    let root = tempfile::tempdir().unwrap();
    let pkgdir = root.path().join("pkgdir");
    let options = BinpkgEmitOptions {
        compression: GpkgCompression::None,
        multi_instance: true,
        compress_index: true,
        signing: None,
        index_header: BTreeMap::from([
            ("CHOST".to_string(), "x86_64-pc-linux-gnu".to_string()),
            ("repository".to_string(), "gentoo".to_string()),
            ("TTL".to_string(), "600".to_string()),
            ("URI".to_string(), "https://binhost.invalid".to_string()),
        ]),
        index_defaults: BTreeMap::new(),
    };
    let metadata = BTreeMap::from([
        ("CPV".to_string(), b"app-misc/hello-1".to_vec()),
        ("SLOT".to_string(), b"0".to_vec()),
        ("EAPI".to_string(), b"8".to_vec()),
        ("DESCRIPTION".to_string(), b"emitted package".to_vec()),
        ("CHOST".to_string(), b"x86_64-pc-linux-gnu".to_vec()),
        ("repository".to_string(), b"gentoo".to_vec()),
    ]);

    let first = emit_gpkg(
        &pkgdir,
        Gpkg::new(metadata.clone(), image_tar_fixture()),
        &options,
    )
    .unwrap();
    let second = emit_gpkg(&pkgdir, Gpkg::new(metadata, image_tar_fixture()), &options).unwrap();

    assert_eq!(first.build_id, Some(1));
    assert_eq!(second.build_id, Some(2));
    assert_eq!(
        first.path.strip_prefix(&pkgdir).unwrap(),
        Path::new("app-misc/hello/hello-1-1.gpkg.tar")
    );
    assert_eq!(
        second.path.strip_prefix(&pkgdir).unwrap(),
        Path::new("app-misc/hello/hello-1-2.gpkg.tar")
    );
    assert_eq!(
        Gpkg::decode(&fs::read(&second.path).unwrap())
            .unwrap()
            .metadata_str("BUILD_ID")
            .as_deref(),
        Some("2")
    );

    let index_text = fs::read_to_string(pkgdir.join("Packages")).unwrap();
    let index = PackagesIndex::parse(&index_text).unwrap();
    assert_eq!(index.header.get("PACKAGES").map(String::as_str), Some("2"));
    assert_eq!(index.header.get("TTL").map(String::as_str), Some("600"));
    assert_eq!(index.packages.len(), 2);
    assert_eq!(index.packages[0].get("BUILD_ID"), Some("1"));
    assert_eq!(index.packages[1].get("BUILD_ID"), Some("2"));
    // bintree.inject's entry is the package's dbapi._aux_cache_keys
    // metadata (bintree.py:95-124, 2274-2298), which has no DESCRIPTION.
    assert_eq!(index.packages[0].get("DESCRIPTION"), None);
    assert!(pkgdir.join("Packages.gz").is_file());

    let script = r#"
import gzip
import sys
from portage.getbinpkg import PackageIndex

for path, compressed in ((sys.argv[1], False), (sys.argv[2], True)):
    index = PackageIndex(
        inherited_keys=["CHOST", "repository"],
        translated_keys=(("DESCRIPTION", "DESC"), ("_mtime_", "MTIME"), ("repository", "REPO")),
    )
    opener = gzip.open if compressed else open
    with opener(path, "rt", encoding="utf8") as source:
        index.read(source)
    assert index.header["VERSION"] == "0"
    assert index.header["PACKAGES"] == "2"
    assert index.header["TTL"] == "600"
    assert [p["BUILD_ID"] for p in index.packages] == ["1", "2"]
    assert "DESCRIPTION" not in index.packages[0]
    assert index.packages[1]["PATH"] == "app-misc/hello/hello-1-2.gpkg.tar"
"#;
    run_portage_python(
        script,
        &[
            pkgdir.join("Packages").to_str().unwrap(),
            pkgdir.join("Packages.gz").to_str().unwrap(),
        ],
    );
}

// bintree._update_pkgindex_header sets TTL only with a profile and
// IUSE_IMPLICIT (bintree.py:2372-2392); without them the header keeps
// VERSION alone.
#[test]
fn session_buildpkg_uses_multi_instance_emission_and_index_ttl() {
    let without_profile = buildpkg_index(false);
    assert_eq!(without_profile.header.get("TTL"), None);
    assert_eq!(without_profile.packages.len(), 2);
    let with_profile = buildpkg_index(true);
    assert_eq!(
        with_profile.header.get("TTL").map(String::as_str),
        Some("900")
    );
    assert_eq!(
        with_profile.header.get("PROFILE").map(String::as_str),
        Some("default")
    );
    assert_eq!(with_profile.packages.len(), 2);
}

fn buildpkg_index(profile: bool) -> PackagesIndex {
    let root = tempfile::tempdir().unwrap();
    if profile {
        write(
            &root
                .path()
                .join("var/db/repos/gentoo/profiles/default/make.defaults"),
            b"IUSE_IMPLICIT=\"prefix\"\n",
        );
        fs::create_dir_all(root.path().join("etc/portage")).unwrap();
        std::os::unix::fs::symlink(
            root.path().join("var/db/repos/gentoo/profiles/default"),
            root.path().join("etc/portage/make.profile"),
        )
        .unwrap();
    }
    let repo = root.path().join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), b"gentoo\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDESCRIPTION='hello'\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()).as_bytes(),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        b"ARCH=amd64\nACCEPT_KEYWORDS=amd64\nFEATURES='binpkg-multi-instance compress-index'\nPORTAGE_BINHOST_TTL=900\n",
    );
    let image = root.path().join("image");
    write(&image.join("usr/bin/hello"), b"hello\n");
    let session = diverge::session::Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--buildpkgonly", "app-misc/hello"]).unwrap();
    let mut spawner = OkSpawner;

    session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();
    session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    let pkgdir = root.path().join("var/cache/binpkgs");
    assert!(pkgdir.join("app-misc/hello/hello-1-1.gpkg.tar").is_file());
    assert!(pkgdir.join("app-misc/hello/hello-1-2.gpkg.tar").is_file());
    PackagesIndex::parse(&fs::read_to_string(pkgdir.join("Packages")).unwrap()).unwrap()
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

fn image_tar_fixture() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut bytes);
        let data = b"hello from rust\n";
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder
            .append_data(&mut header, "image/usr/bin/hello", data.as_slice())
            .unwrap();
        builder.finish().unwrap();
    }
    bytes.resize(bytes.len().next_multiple_of(10 * 1024), 0);
    bytes
}

fn run_portage_python(script: &str, args: &[&str]) {
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .args(args)
        .env(
            "PYTHONPATH",
            format!("{}/research/portage/lib", env!("CARGO_MANIFEST_DIR")),
        )
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "upstream Portage failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

#[allow(dead_code)]
fn gzip(input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("gzip")
        .args(["-n", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap().stdout
}
