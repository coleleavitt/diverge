//! Portage `depgraph._wrapped_select_pkg_highest_available_imp`
//! (`_emerge/depgraph.py:7919-7930`) skips installed packages under
//! --emptytree unless an --exclude atom matches them: "we allow installed
//! packages to satisfy dependency requirements if they're explicitly
//! excluded". create_depgraph_params.py:176-178 sets `deep` for
//! --emptytree, so the kept installed package's own deps are walked and
//! (under --emptytree) merged. Upstream: tests/resolver/test_depth.py, the
//! `["@world"], {"--emptytree": True, "--exclude": ["dev-libs/B"]}` case.

use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn mergelist(args: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (path, body) in [
        ("dev-libs/A/A-1", "RDEPEND=\"dev-libs/B\"\n"),
        ("dev-libs/A/A-2", "RDEPEND=\"dev-libs/B\"\n"),
        ("dev-libs/B/B-1", "RDEPEND=\"dev-libs/C\"\n"),
        ("dev-libs/B/B-2", "RDEPEND=\"dev-libs/C\"\n"),
        ("dev-libs/C/C-1", ""),
        ("dev-libs/C/C-2", ""),
    ] {
        write(
            &repo.join(format!("{path}.ebuild")),
            &format!("EAPI=\"5\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n{body}"),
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
    write(&root.join("var/lib/portage/world"), "dev-libs/A\n");
    for (cpv, rdepend) in [
        ("dev-libs/A-1", "dev-libs/B"),
        ("dev-libs/B-1", "dev-libs/C"),
        ("dev-libs/C-1", ""),
    ] {
        let mut deps = std::collections::BTreeMap::new();
        if !rdepend.is_empty() {
            deps.insert("RDEPEND".to_string(), rdepend.to_string());
        }
        diverge::vardb::record_install(
            &diverge::vardb::vdb_path(root),
            cpv,
            &PackageMetadata {
                slot: Some("0".to_string()),
                eapi: Some("5".to_string()),
                keywords: vec!["amd64".to_string()],
                repo: Some("gentoo".to_string()),
                deps,
                ..PackageMetadata::default()
            },
            &[],
        )
        .unwrap();
    }
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(args.iter().copied()).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome.mergelist
}

// The excluded installed B-1 satisfies A-2's dev-libs/B, and its own
// dev-libs/C is walked and merged (C-2) under --emptytree.
#[test]
fn emptytree_selects_excluded_installed_package_and_walks_its_deps() {
    assert_eq!(
        mergelist(&[
            "--pretend",
            "--emptytree",
            "--exclude",
            "dev-libs/B",
            "@world"
        ]),
        vec!["dev-libs/C-2", "dev-libs/A-2"]
    );
}

// --deep=<n> does not limit --emptytree: create_depgraph_params sets
// `myparams["deep"] = True` after reading --deep (:157-159, :176-178).
#[test]
fn emptytree_deep_overrides_deep_depth() {
    assert_eq!(
        mergelist(&[
            "--pretend",
            "--emptytree",
            "--deep=0",
            "--exclude",
            "dev-libs/B",
            "@world"
        ]),
        vec!["dev-libs/C-2", "dev-libs/A-2"]
    );
}

// Without --exclude, --emptytree ignores every installed package.
#[test]
fn emptytree_without_exclude_merges_every_ebuild() {
    assert_eq!(
        mergelist(&["--pretend", "--emptytree", "@world"]),
        vec!["dev-libs/C-2", "dev-libs/B-2", "dev-libs/A-2"]
    );
}
