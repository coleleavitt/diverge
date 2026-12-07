//! Portage `_emerge/depgraph.py` `select_files`: every argument, the atoms
//! of an `@set` argument (SetArg) included, carries the `--onlydeps` flag,
//! so none of those argument packages is merged; only the dependencies the
//! selected argument versions pull in are. An argument satisfied by its
//! installed package, or a version the resolver did not select, pulls in
//! nothing. When autounmask stops the resolution, Portage still has a (here
//! empty) merge list rather than none.

use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn tree(root: &Path, ebuilds: &[(&str, &str)], world: &str, installed: &[(&str, &str)]) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (cpv, body) in ebuilds {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let name = cp.rsplit('/').next().unwrap();
        let keywords = if body.contains("KEYWORDS") {
            ""
        } else {
            "KEYWORDS=\"amd64\"\n"
        };
        write(
            &repo.join(format!("{cp}/{name}-{version}.ebuild")),
            &format!("EAPI=\"7\"\nSLOT=\"0\"\n{keywords}{body}"),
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
    write(&root.join("var/lib/portage/world"), world);
    for (cpv, rdepend) in installed {
        diverge::vardb::record_install(
            &diverge::vardb::vdb_path(root),
            cpv,
            &PackageMetadata {
                slot: Some("0".to_string()),
                eapi: Some("7".to_string()),
                keywords: vec!["amd64".to_string()],
                deps: [("RDEPEND".to_string(), rdepend.to_string())].into(),
                ..PackageMetadata::default()
            },
            &[],
        )
        .unwrap();
    }
}

fn resolve(
    ebuilds: &[(&str, &str)],
    world: &str,
    installed: &[(&str, &str)],
    args: &[&str],
) -> (diverge::depgraph::ResolveOutcome, bool) {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), ebuilds, world, installed);
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(args.iter().copied()).unwrap();
    session.resolve_with_mergelist_state(&request)
}

#[test]
fn onlydeps_world_members_are_not_merged() {
    let (outcome, has_mergelist) = resolve(
        &[
            ("sys-apps/top-1", "RDEPEND=\"sys-apps/lib\"\n"),
            ("sys-apps/lib-1", ""),
        ],
        "sys-apps/top\n",
        &[],
        &["--pretend", "--onlydeps", "@world"],
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(has_mergelist);
    assert_eq!(outcome.mergelist, vec!["sys-apps/lib-1"]);
}

#[test]
fn onlydeps_world_member_pulled_by_another_member_is_merged() {
    let (outcome, _) = resolve(
        &[
            ("sys-apps/top-1", "RDEPEND=\"sys-apps/lib\"\n"),
            ("sys-apps/lib-1", ""),
        ],
        "sys-apps/top\nsys-apps/lib\n",
        &[],
        &["--pretend", "--onlydeps", "@world"],
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["sys-apps/lib-1"]);
}

#[test]
fn onlydeps_unselected_argument_version_pulls_in_nothing() {
    let (outcome, _) = resolve(
        &[
            ("sys-apps/top-1", "RDEPEND=\"sys-apps/lib\"\n"),
            (
                "sys-apps/top-2",
                "KEYWORDS=\"~amd64\"\nRDEPEND=\"sys-apps/extra\"\n",
            ),
            ("sys-apps/lib-1", ""),
            ("sys-apps/extra-1", ""),
        ],
        "",
        &[],
        &["--pretend", "--onlydeps", "sys-apps/top", "sys-apps/extra"],
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["sys-apps/lib-1"]);
}

#[test]
fn onlydeps_installed_argument_pulls_in_nothing() {
    let (outcome, _) = resolve(
        &[
            ("sys-apps/top-1", "RDEPEND=\"sys-apps/lib\"\n"),
            ("sys-apps/lib-1", ""),
        ],
        "",
        &[("sys-apps/top-1", "sys-apps/lib")],
        &[
            "--pretend",
            "--onlydeps",
            "--noreplace",
            "sys-apps/top",
            "sys-apps/lib",
        ],
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
}

#[test]
fn onlydeps_autounmask_stop_keeps_an_empty_merge_list() {
    let (outcome, has_mergelist) = resolve(
        &[("sys-apps/top-1", "KEYWORDS=\"~amd64\"\n")],
        "",
        &[],
        &["--pretend", "--onlydeps", "--autounmask", "sys-apps/top"],
    );
    assert!(outcome.error.is_some());
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
    assert!(has_mergelist);
}

#[test]
fn missing_dependency_failure_has_no_merge_list() {
    // Portage serializes no tasks when a dependency is missing, so the merge
    // list is None, with or without --onlydeps.
    for args in [
        &["--pretend", "sys-apps/top"][..],
        &["--pretend", "--onlydeps", "sys-apps/top"][..],
    ] {
        let (outcome, has_mergelist) = resolve(
            &[("sys-apps/top-1", "RDEPEND=\"sys-apps/absent\"\n")],
            "",
            &[],
            args,
        );
        assert!(outcome.error.is_some());
        assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
        assert!(!has_mergelist);
    }
}
