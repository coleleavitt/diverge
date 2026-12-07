//! Portage `_emerge/create_depgraph_params.py`: `--noreplace` (like
//! `--reinstall`) puts "selective" into the depgraph params, so an argument
//! an installed package already satisfies is not merged again, and
//! `--selective=n` takes that behaviour away again.

use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn tree(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (cpv, body) in [
        ("app-misc/leaf/leaf-1", "RDEPEND=\"app-misc/dep\"\n"),
        ("app-misc/leaf/leaf-2", "RDEPEND=\"app-misc/dep\"\n"),
        ("app-misc/dep/dep-1", ""),
    ] {
        write(
            &repo.join(format!("{cpv}.ebuild")),
            &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n{body}"),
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
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/leaf-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            iuse: vec!["foo".to_string()],
            keywords: vec!["amd64".to_string()],
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();
}

fn mergelist(args: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(args.iter().copied()).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome.mergelist
}

#[test]
fn noreplace_keeps_installed_argument() {
    assert!(mergelist(&["--pretend", "--noreplace", "app-misc/leaf"]).is_empty());
}

#[test]
fn selective_n_undoes_noreplace() {
    assert_eq!(
        mergelist(&["--pretend", "--noreplace", "--selective=n", "app-misc/leaf"]),
        vec!["app-misc/dep-1", "app-misc/leaf-2"]
    );
}
