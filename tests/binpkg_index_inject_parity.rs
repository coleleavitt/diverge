//! PKGDIR's Packages index as bintree.inject writes it (bintree.py:1895-2021,
//! 2274-2412; getbinpkg.py PackageIndex.write).

use std::collections::BTreeMap;
use std::fs;

use diverge::binrepo::{BinpkgEmitOptions, emit_gpkg};
use diverge::gpkg::Gpkg;

fn build_info(pf: &str, extra: &[(&str, &str)]) -> BTreeMap<String, Vec<u8>> {
    let mut metadata = BTreeMap::from([
        ("CATEGORY".to_string(), b"app-misc\n".to_vec()),
        ("PF".to_string(), format!("{pf}\n").into_bytes()),
        ("SLOT".to_string(), b"0\n".to_vec()),
        ("EAPI".to_string(), b"8\n".to_vec()),
        ("KEYWORDS".to_string(), b"x86\n".to_vec()),
        ("USE".to_string(), b"ssl\n".to_vec()),
        ("IUSE".to_string(), b"+ssl doc\n".to_vec()),
        ("BUILD_TIME".to_string(), b"1\n".to_vec()),
        ("REPO_REVISIONS".to_string(), b"{}\n".to_vec()),
        ("repository".to_string(), b"test_repo\n".to_vec()),
    ]);
    for (key, value) in extra {
        metadata.insert((*key).to_string(), format!("{value}\n").into_bytes());
    }
    metadata
}

fn image() -> Vec<u8> {
    let mut image = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut image);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        header.set_cksum();
        builder
            .append_data(&mut header, "image", std::io::empty())
            .unwrap();
        builder.finish().unwrap();
    }
    image
}

fn emit(pkgdir: &std::path::Path, pf: &str, extra: &[(&str, &str)], options: &BinpkgEmitOptions) {
    emit_gpkg(pkgdir, Gpkg::new(build_info(pf, extra), image()), options).unwrap();
}

fn stanzas(pkgdir: &std::path::Path) -> Vec<Vec<String>> {
    fs::read_to_string(pkgdir.join("Packages"))
        .unwrap()
        .split("\n\n")
        .filter(|stanza| !stanza.is_empty())
        .map(|stanza| {
            stanza
                .lines()
                .filter(|line| {
                    !["TIMESTAMP:", "MD5:", "SHA1:", "SIZE:", "MTIME:"]
                        .iter()
                        .any(|volatile| line.starts_with(volatile))
                })
                .map(str::to_string)
                .collect()
        })
        .collect()
}

// _update_pkgindex_header returns after `header.setdefault("VERSION", ...)`
// without a profile and IUSE_IMPLICIT (bintree.py:2372-2374); an entry
// leaves out SLOT "0" and the empty defaults (_pkgindex_default_pkg_data,
// :593-613), reduces RDEPEND with the package's USE (_eval_use_flags,
// :2424-2443), and sorts its keys by their untranslated names, so REPO
// (`repository`) comes last.
#[test]
fn injected_entry_holds_the_package_metadata_with_defaults_left_out() {
    let root = tempfile::tempdir().unwrap();
    emit(
        root.path(),
        "hello-1",
        &[(
            "RDEPEND",
            "ssl? ( dev-libs/openssl ) doc? ( app-doc/doxygen )",
        )],
        &BinpkgEmitOptions::default(),
    );

    assert_eq!(
        stanzas(root.path()),
        [
            vec!["PACKAGES: 1".to_string(), "VERSION: 0".to_string()],
            [
                "BUILD_TIME: 1",
                "CPV: app-misc/hello-1",
                "EAPI: 8",
                "IUSE: +ssl doc",
                "KEYWORDS: x86",
                "PATH: app-misc/hello-1.gpkg.tar",
                "RDEPEND: dev-libs/openssl",
                "REPO_REVISIONS: {}",
                "USE: ssl",
                "REPO: test_repo",
            ]
            .map(str::to_string)
            .to_vec(),
        ]
    );
    let index = fs::read_to_string(root.path().join("Packages")).unwrap();
    assert!(index.contains("\nMD5: ") && index.contains("\nSHA1: "));
    assert!(!index.contains("SHA512") && !index.contains("BLAKE2B"));
}

// inject reads the index back through _readpkgindex, which keeps only
// _pkgindex_allowed_pkg_keys (getbinpkg.py:114-115), so only the package
// just injected keeps REPO_REVISIONS.
#[test]
fn only_the_injected_entry_keeps_repo_revisions() {
    let root = tempfile::tempdir().unwrap();
    let options = BinpkgEmitOptions::default();
    emit(root.path(), "first-1", &[], &options);
    emit(root.path(), "second-1", &[], &options);

    let stanzas = stanzas(root.path());
    let revisions = |cpv: &str| {
        stanzas
            .iter()
            .find(|stanza| stanza.iter().any(|line| line == &format!("CPV: {cpv}")))
            .unwrap()
            .iter()
            .any(|line| line.starts_with("REPO_REVISIONS:"))
    };
    assert!(!revisions("app-misc/first-1"));
    assert!(revisions("app-misc/second-1"));
}

// The header update: an empty value removes a key, a default fills one the
// file lacks, and the file's own keys stay (bintree.py:2000-2011, 2360-2412).
#[test]
fn header_update_sets_and_removes_keys_and_keeps_the_rest() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("Packages"),
        "CHOST: x86_64-pc-linux-gnu\nTTL: 60\nVERSION: 0\nPACKAGES: 0\nTIMESTAMP: 1\n\n",
    )
    .unwrap();
    let options = BinpkgEmitOptions {
        index_header: BTreeMap::from([
            ("PROFILE".to_string(), "default/linux/x86".to_string()),
            ("TTL".to_string(), String::new()),
        ]),
        index_defaults: BTreeMap::from([("CHOST".to_string(), "i686-pc-linux-gnu".to_string())]),
        ..BinpkgEmitOptions::default()
    };
    emit(root.path(), "hello-1", &[], &options);

    assert_eq!(
        stanzas(root.path())[0],
        [
            "CHOST: x86_64-pc-linux-gnu",
            "PACKAGES: 1",
            "PROFILE: default/linux/x86",
            "VERSION: 0",
        ]
    );
}

// __dyn_package hands gpkg-helper.py the basename "${PF}${BUILD_ID:+-${BUILD_ID}}"
// (misc-functions.sh:634-637).
#[test]
fn a_multi_instance_gpkg_is_named_after_pf_and_build_id() {
    let root = tempfile::tempdir().unwrap();
    let options = BinpkgEmitOptions {
        multi_instance: true,
        ..BinpkgEmitOptions::default()
    };
    emit(root.path(), "hello-1", &[], &options);

    let package = root.path().join("app-misc/hello/hello-1-1.gpkg.tar");
    let mut archive = tar::Archive::new(fs::File::open(package).unwrap());
    let names: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().display().to_string())
        .collect();
    assert_eq!(names[0], "hello-1-1/gpkg-1");
}
