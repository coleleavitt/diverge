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

#[test]
fn blocked_merge_list_leaves_out_an_onlydeps_argument_no_dependency_merges() {
    // `_serialize_tasks` skips `nomerge` nodes (depgraph.py:10333-10335) and
    // keeps the merge list it serialized before failing on the strong
    // blocker (:10425-10445). top's `|| ( ... )` takes the installed alt, so
    // nothing selects the merge node of the --onlydeps argument dev-libs/a.
    let ebuilds = [
        ("dev-libs/a-1", ""),
        ("sys-apps/alt-1", ""),
        ("sys-apps/x-1", ""),
        ("sys-apps/d-1", "RDEPEND=\"!!sys-apps/x\"\n"),
        (
            "sys-apps/top-1",
            "RDEPEND=\"|| ( sys-apps/alt dev-libs/a ) sys-apps/d\"\n",
        ),
    ];
    let (outcome, has_mergelist) = resolve(
        &ebuilds,
        "sys-apps/x\n",
        &[("sys-apps/alt-1", ""), ("sys-apps/x-1", "")],
        &["--pretend", "--onlydeps", "sys-apps/top", "dev-libs/a"],
    );
    assert!(outcome.error.is_some());
    assert!(has_mergelist);
    assert_eq!(outcome.mergelist, vec!["sys-apps/d-1", "!!sys-apps/x"]);
}

#[test]
fn an_installed_parents_dependency_merges_the_onlydeps_argument() {
    // Under --deep the installed mid's dependency on top selects a merge node
    // (`_select_package(dep.root, dep.atom, onlydeps=dep.onlydeps)`,
    // depgraph.py:3396-3398), so top is merged although it is the --onlydeps
    // argument.
    let (outcome, _) = resolve(
        &[
            ("sys-apps/top-1", "RDEPEND=\"sys-apps/mid sys-apps/lib\"\n"),
            ("sys-apps/mid-1", "RDEPEND=\"sys-apps/top\"\n"),
            ("sys-apps/lib-1", ""),
        ],
        "",
        &[
            ("sys-apps/top-1", "sys-apps/mid sys-apps/lib"),
            ("sys-apps/mid-1", "sys-apps/top"),
        ],
        &["--pretend", "--onlydeps", "--deep", "sys-apps/top"],
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["sys-apps/lib-1", "sys-apps/top-1"]);
}

#[test]
fn onlydeps_with_nodeps_merges_no_argument() {
    // depgraph._resolve gives every argument `onlydeps="--onlydeps" in
    // myopts` (depgraph.py:5505, :5516), with --nodeps too.
    let (outcome, _) = resolve(
        &[("sys-apps/top-1", ""), ("sys-apps/other-1", "")],
        "sys-apps/top\n",
        &[],
        &[
            "--pretend",
            "--onlydeps",
            "--nodeps",
            "sys-apps/other",
            "@world",
        ],
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
}
