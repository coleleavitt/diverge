//! dep_zapdeps (portage/dep/dep_check.py) counts an `|| ( )` choice as
//! all_available only when the depgraph's `_dep_check_composite_db` finds a
//! package for each atom, through `_select_pkg_highest_available`. Under
//! --update, `_wrapped_select_pkg_highest_available_imp`'s
//! higher_version_rejected check passes over an installed package that
//! satisfies the atom's USE deps when a higher ebuild fails them only on its
//! USE, and the composite db never takes that ebuild with a USE change. So
//! the choice is unavailable and dep_zapdeps takes the next one, at any depth
//! and autounmask setting. Without --update, `avoid_update` returns the
//! installed package and the first choice stays.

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
    for (path, body) in [
        (
            "app-misc/top/top-1",
            "RDEPEND=\"|| ( app-misc/mid[beta] app-misc/alt )\"\n",
        ),
        ("app-misc/mid/mid-2", "IUSE=\"beta\"\n"),
        ("app-misc/alt/alt-1", ""),
    ] {
        write(
            &repo.join(format!("{path}.ebuild")),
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
        "app-misc/mid-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            iuse: vec!["beta".to_string()],
            use_enabled: vec!["beta".to_string()],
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
    assert!(outcome.error.is_none(), "{args:?}: {:?}", outcome.error);
    outcome.mergelist
}

fn has(list: &[String], cpv: &str) -> bool {
    list.iter().any(|entry| entry.contains(cpv))
}

#[test]
fn update_passes_over_use_rejected_installed_choice() {
    for args in [
        vec!["--pretend", "--update", "app-misc/top"],
        vec!["--pretend", "--update", "--deep", "app-misc/top"],
        vec!["--pretend", "--autounmask=n", "--update", "app-misc/top"],
        vec![
            "--pretend",
            "--autounmask=n",
            "--update",
            "--deep",
            "app-misc/top",
        ],
    ] {
        let list = mergelist(&args);
        assert!(has(&list, "app-misc/alt-1"), "{args:?}: {list:?}");
        assert!(!has(&list, "app-misc/mid-"), "{args:?}: {list:?}");
    }
}

#[test]
fn without_update_installed_choice_stays() {
    let list = mergelist(&["--pretend", "app-misc/top"]);
    assert!(!has(&list, "app-misc/alt-1"), "{list:?}");
    assert!(!has(&list, "app-misc/mid-"), "{list:?}");
    assert!(has(&list, "app-misc/top-1"), "{list:?}");
}
