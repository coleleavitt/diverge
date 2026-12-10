//! `--exclude` on argument atoms, as Portage's `depgraph._resolve` and
//! `_want_installed_pkg` handle it (`_emerge/depgraph.py`):
//!
//! - `_wrapped_select_pkg_highest_available_imp` never selects an excluded
//!   ebuild (:7932-7938). When `_select_package` then finds nothing for an
//!   argument (`if not pkg:`, :5581), an argument any of whose matches
//!   (`_iter_match_pkgs_any`) `--exclude` names is skipped (:5597-5607)
//!   before a non-set argument fails (:5609-5616) or a @selected/@world
//!   member goes to `_missing_args` (:5618-5619).
//! - `_want_installed_pkg` accepts an excluded installed package
//!   (:7314-7317), so an excluded argument's installed package is kept
//!   outside selective mode too, and under --deep its deps are walked.

use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn resolve(
    ebuilds: &[(&str, &str)],
    installed: &[(&str, &str)],
    world: &[&str],
    args: &[&str],
) -> Result<Vec<String>, String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (path, body) in ebuilds {
        write(
            &repo.join(format!("{path}.ebuild")),
            &format!("EAPI=\"7\"\nKEYWORDS=\"amd64\"\n{body}"),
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
    let mut world_file = String::new();
    for atom in world {
        world_file.push_str(atom);
        world_file.push('\n');
    }
    write(&root.join("var/lib/portage/world"), &world_file);
    for (cpv, rdepend) in installed {
        let mut deps = std::collections::BTreeMap::new();
        if !rdepend.is_empty() {
            deps.insert("RDEPEND".to_string(), rdepend.to_string());
        }
        diverge::vardb::record_install(
            &diverge::vardb::vdb_path(root),
            cpv,
            &PackageMetadata {
                slot: Some("0".to_string()),
                eapi: Some("7".to_string()),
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
    match outcome.error {
        None => Ok(outcome.mergelist),
        Some(error) => Err(format!("{error:?}")),
    }
}

// depgraph.py:5597-5607: the excluded argument has no package, and the
// excluded ebuild is one of its matches, so `_resolve` skips it and the
// other argument is merged alone. Without --exclude both are merged.
#[test]
fn an_excluded_argument_without_a_package_is_skipped() {
    let ebuilds = [("dev-libs/a/a-1", ""), ("dev-libs/d/d-1", "")];
    assert_eq!(
        resolve(
            &ebuilds,
            &[],
            &[],
            &[
                "--pretend",
                "--exclude",
                "dev-libs/a",
                "dev-libs/a",
                "dev-libs/d"
            ]
        ),
        Ok(vec!["dev-libs/d-1".to_string()])
    );
    assert_eq!(
        resolve(&ebuilds, &[], &[], &["--pretend", "dev-libs/a"]),
        Ok(vec!["dev-libs/a-1".to_string()])
    );
    // A wildcard --exclude naming every package, the argument included.
    assert_eq!(
        resolve(
            &ebuilds,
            &[],
            &[],
            &[
                "--pretend",
                "--exclude",
                "dev-libs/*",
                "--update",
                "dev-libs/a"
            ]
        ),
        Ok(Vec::new())
    );
}

// depgraph.py:7314-7317: `_want_installed_pkg` keeps the excluded installed
// a-1 for the argument, and --deep walks its deps (c-1). Without --exclude
// the argument merges a-2.
#[test]
fn an_excluded_argument_keeps_its_installed_package() {
    let ebuilds = [
        ("dev-libs/a/a-2", "RDEPEND=\"dev-libs/c\"\n"),
        ("dev-libs/c/c-1", ""),
    ];
    let installed = [("dev-libs/a-1", "dev-libs/c")];
    assert_eq!(
        resolve(
            &ebuilds,
            &installed,
            &[],
            &[
                "--pretend",
                "--exclude",
                "dev-libs/a",
                "--deep",
                "dev-libs/a"
            ]
        ),
        Ok(vec!["dev-libs/c-1".to_string()])
    );
    assert_eq!(
        resolve(&ebuilds, &installed, &[], &["--pretend", "dev-libs/a"]),
        Ok(vec!["dev-libs/c-1".to_string(), "dev-libs/a-2".to_string()])
    );
}

// The skip is under `if not pkg:` (depgraph.py:5581): an argument or a
// @world member with a visible ebuild --exclude does not name still selects
// it. Here --exclude names only slot 2, so a-1 is merged.
#[test]
fn an_excluded_match_does_not_skip_a_selectable_argument() {
    let ebuilds = [
        ("dev-libs/a/a-1", "SLOT=\"1\"\n"),
        ("dev-libs/a/a-2", "SLOT=\"2\"\n"),
    ];
    for args in [
        &["--pretend", "--exclude", "dev-libs/a:2", "dev-libs/a"][..],
        &["--pretend", "--exclude", "dev-libs/a:2", "@world"][..],
    ] {
        assert_eq!(
            resolve(&ebuilds, &[], &["dev-libs/a"], args),
            Ok(vec!["dev-libs/a-1".to_string()]),
            "{args:?}"
        );
    }
}
