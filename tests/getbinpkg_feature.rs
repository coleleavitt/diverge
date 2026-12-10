//! FEATURES=getbinpkg as `run_action` applies it (actions.py:3981-3992):
//! it sets --getbinpkg, which sets --usepkg, so the depgraph takes binary
//! packages, and `bintree.populate` with getbinpkgs and no binhost warns
//! that binrepos.conf is missing (bintree.py:950-958). Checked through the
//! built binary, which reads FEATURES from make.conf.

use std::fs;
use std::path::Path;
use std::process::Command;

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn run(features: &str, args: &[&str]) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/test");
    write(&repo.join("profiles/repo_name"), "test\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        "EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[test]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("etc/portage/make.conf"),
        &format!("FEATURES=\"{features}\"\n"),
    );
    diverge::binrepo::emit_gpkg(
        &root.join("var/cache/binpkgs"),
        diverge::gpkg::Gpkg::new(
            std::collections::BTreeMap::from([
                ("CATEGORY".to_string(), b"app-misc\n".to_vec()),
                ("PF".to_string(), b"hello-1\n".to_vec()),
                ("SLOT".to_string(), b"0\n".to_vec()),
                ("EAPI".to_string(), b"8\n".to_vec()),
                ("KEYWORDS".to_string(), b"amd64\n".to_vec()),
                ("repository".to_string(), b"test\n".to_vec()),
            ]),
            image_tar(),
        ),
        &diverge::binrepo::BinpkgEmitOptions::default(),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_diverge"))
        .args(args)
        .env("PORTAGE_CONFIGROOT", root)
        .env("ROOT", root)
        .env("NOCOLOR", "true")
        .output()
        .expect("spawn diverge");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn image_tar() -> Vec<u8> {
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

const MISSING_BINREPO: &str =
    "!!! binrepos.conf is missing (or PORTAGE_BINHOST is unset), but use is requested.\n";

#[test]
fn features_getbinpkg_selects_binary_packages() {
    let (stdout, stderr) = run("getbinpkg", &["-p", "app-misc/hello"]);
    assert!(
        stdout.contains("[binary  N     ] app-misc/hello-1 "),
        "{stdout}"
    );
    assert!(stderr.starts_with(MISSING_BINREPO), "{stderr}");
}

#[test]
fn getbinpkg_n_on_the_command_line_overrides_the_feature() {
    let (stdout, stderr) = run("getbinpkg", &["-p", "--getbinpkg=n", "app-misc/hello"]);
    assert!(
        stdout.contains("[ebuild  N     ] app-misc/hello-1"),
        "{stdout}"
    );
    assert!(!stderr.contains(MISSING_BINREPO), "{stderr}");
}
