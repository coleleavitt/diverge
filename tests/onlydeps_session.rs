use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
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

fn repo_with_leaf_and_dependency(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/leaf/leaf-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"app-misc/dep\"\n",
    );
    write(
        &repo.join("app-misc/dep/dep-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/leaf-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\nRDEPEND=app-misc/dep\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/dep-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
}

#[test]
fn onlydeps_merge_installs_dependencies_but_not_requested_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo_with_leaf_and_dependency(root);
    let image = root.join("image");
    write(&image.join("usr/bin/payload"), "payload\n");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--onlydeps", "app-misc/leaf"]).unwrap();
    let mut spawner = OkSpawner;
    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/dep-1"]);
    assert!(root.join("var/db/pkg/app-misc/dep-1").exists());
    assert!(!root.join("var/db/pkg/app-misc/leaf-1").exists());
    assert!(!root.join("var/lib/portage/world").exists());
}

#[test]
fn onlydeps_pretend_hides_requested_package_from_plan() {
    let dir = tempfile::tempdir().unwrap();
    repo_with_leaf_and_dependency(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(["--pretend", "--onlydeps", "app-misc/leaf"]).unwrap();

    let report = session.pretend(&request);

    assert!(report.contains("app-misc/dep-1"), "report: {report}");
    assert!(!report.contains("app-misc/leaf-1"), "report: {report}");
}

#[test]
fn onlydeps_rejects_versioned_short_names_and_resolves_bare_ones() {
    let dir = tempfile::tempdir().unwrap();
    repo_with_leaf_and_dependency(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    // Portage's is_valid_package_atom checks a name without a category as
    // "cat/leaf-1", which has a version but no operator, so emerge rejects
    // "leaf-1" ("'leaf-1' is not a valid package atom."). The unqualified name
    // itself resolves through cpv_expand.
    assert!(matches!(
        diverge::parse(["--pretend", "--onlydeps", "leaf-1"])
            .and_then(|request| request.validate_targets()),
        Err(diverge::cli::CliError::InvalidTarget { .. })
    ));
    let request = diverge::parse(["--pretend", "--onlydeps", "leaf"]).unwrap();

    let report = session.pretend(&request);

    assert!(report.contains("app-misc/dep-1"), "report: {report}");
    assert!(!report.contains("app-misc/leaf-1"), "report: {report}");
}
