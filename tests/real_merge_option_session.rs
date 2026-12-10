use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn write_base(root: &Path) -> std::path::PathBuf {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    repo
}

/// Scheduler._failed_pkg_msg(failed_pkg, "emerge", "for") for a package
/// whose build failed under ROOT=`root` (not "/", so " for <ROOT>/"
/// follows). These builds fail before any phase writes a log, so
/// _locate_failure_log finds none and no ", Log file:" follows.
fn failed_build_line(root: &std::path::Path, cpv: &str) -> String {
    format!(
        "\n>>> Failed to {} {cpv} for {}/\n",
        diverge::cli::program_name(),
        root.display()
    )
}

/// What a real merge with nothing to merge prints when no merge list is
/// displayed: _resolve_in_process sets mergecount only in its display
/// branch (actions.py:347-363), so action_build's `if mergecount == 0`
/// (:912) does not return and Scheduler.merge runs on the empty list,
/// printing nothing. Only backtrack_depgraph's spinner notice and
/// _show_resolution_report (depgraph.py:12343-12351, :12265-12274) remain.
const EMPTY_MERGE_OUTPUT: &str =
    "Calculating dependencies ... done!\nDependency resolution took 0.00 s (backtrack: 0/20).\n\n";

/// Replaces the wall-clock figure in "Dependency resolution took N s" (it is
/// 0.01 s instead of 0.00 s on a loaded machine), as the parity harness does.
fn normalize_timing(stdout: &str) -> String {
    let Some(start) = stdout.find("took ") else {
        return stdout.to_string();
    };
    let rest = &stdout[start + 5..];
    let end = rest.find(" s").unwrap();
    format!("{}took ?{}", &stdout[..start], &rest[end..])
}

fn is_empty_merge_output(report: &str) -> bool {
    normalize_timing(report) == normalize_timing(EMPTY_MERGE_OUTPUT)
}

fn write_package(repo: &Path, cpv: &str, extra: &str) {
    let (cp, version) = cpv.rsplit_once('-').unwrap();
    let package = cp.rsplit_once('/').unwrap().1;
    let metadata = format!("EAPI=7\nSLOT=0\nKEYWORDS=amd64\n{extra}");
    write(
        &repo.join(cp).join(format!("{package}-{version}.ebuild")),
        &metadata,
    );
    write(&repo.join("metadata/md5-cache").join(cpv), &metadata);
}

fn record_installed(root: &Path, cpv: &str) {
    record_installed_with_metadata(root, cpv, PackageMetadata::default());
}

fn record_installed_with_metadata(root: &Path, cpv: &str, metadata: PackageMetadata) {
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            keywords: vec!["amd64".to_string()],
            ..metadata
        },
        &[],
    )
    .unwrap();
}

struct BadCompileFails;

struct BadPreinstFails;

struct GoodSpawner;

impl PhaseSpawner for GoodSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

impl PhaseSpawner for BadCompileFails {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        let pf = env.get("PF").map(String::as_str).unwrap_or_default();
        let success = !(pf == "bad-1" && phase == Phase::SrcCompile);
        PhaseOutcome {
            exit_code: None,
            phase,
            success,
            message: (!success).then(|| "bad compile failed".to_string()),
        }
    }
}

impl PhaseSpawner for BadPreinstFails {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        let pf = env.get("PF").map(String::as_str).unwrap_or_default();
        let success = !((pf == "bad-1" || pf == "better-1") && phase == Phase::PkgPreinst);
        PhaseOutcome {
            exit_code: None,
            phase,
            success,
            message: (!success).then(|| "bad preinst failed".to_string()),
        }
    }
}

fn seed_failed_resume(root: &Path) {
    let repo = write_base(root);
    for cpv in ["app-misc/bad-1", "app-misc/good-1", "app-misc/better-1"] {
        write_package(&repo, cpv, "");
    }
    let session = diverge::session::Session::load(root, root).unwrap();
    let better_image = root.join("image-better");
    let good_image = root.join("image-good");
    write(&better_image.join("usr/bin/better"), "better\n");
    write(&good_image.join("usr/bin/good"), "good\n");
    let request = diverge::parse(["--buildpkgonly", "app-misc/better", "app-misc/good"]).unwrap();
    let mut ok = GoodSpawner;
    session
        .merge_action(&request, &mut ok, |cpv| {
            if cpv == "app-misc/better-1" {
                Some(better_image.clone())
            } else if cpv == "app-misc/good-1" {
                Some(good_image.clone())
            } else {
                None
            }
        })
        .unwrap();

    let request = diverge::parse(["app-misc/bad", "app-misc/better", "app-misc/good"]).unwrap();
    let mut spawner = BadCompileFails;

    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(
        report.remaining,
        vec!["app-misc/better-1", "app-misc/good-1"]
    );
}

fn seed_failed_usepkgonly_resume(root: &Path) {
    let repo = write_base(root);
    for cpv in ["app-misc/bad-1", "app-misc/good-1", "app-misc/better-1"] {
        write_package(&repo, cpv, "");
    }
    let session = diverge::session::Session::load(root, root).unwrap();
    let bad_image = root.join("image-bad");
    let better_image = root.join("image-better");
    let good_image = root.join("image-good");
    write(&bad_image.join("usr/bin/bad"), "bad\n");
    write(&better_image.join("usr/bin/better"), "better\n");
    write(&good_image.join("usr/bin/good"), "good\n");

    let request = diverge::parse([
        "--buildpkgonly",
        "app-misc/bad",
        "app-misc/better",
        "app-misc/good",
    ])
    .unwrap();
    let mut ok = GoodSpawner;
    session
        .merge_action(&request, &mut ok, |cpv| match cpv {
            "app-misc/bad-1" => Some(bad_image.clone()),
            "app-misc/better-1" => Some(better_image.clone()),
            "app-misc/good-1" => Some(good_image.clone()),
            _ => None,
        })
        .unwrap();

    let request = diverge::parse([
        "--usepkgonly",
        "app-misc/bad",
        "app-misc/better",
        "app-misc/good",
    ])
    .unwrap();
    let mut spawner = BadPreinstFails;
    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(
        report.remaining,
        vec!["app-misc/better-1", "app-misc/good-1"]
    );
}

/// Independent arguments merge in argument order: depgraph._resolve adds
/// each argument's package to the digraph in order, and _serialize_tasks
/// takes leaf nodes in digraph order, so with "good" given before "better"
/// the packages left after "bad" fails are good, then better.
#[test]
fn failed_merge_leaves_independent_arguments_in_argument_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    for cpv in ["app-misc/bad-1", "app-misc/good-1", "app-misc/better-1"] {
        write_package(&repo, cpv, "");
    }
    let session = diverge::session::Session::load(root, root).unwrap();

    let request = diverge::parse(["app-misc/bad", "app-misc/good", "app-misc/better"]).unwrap();
    let mut spawner = BadCompileFails;
    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();
    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(
        report.remaining,
        vec!["app-misc/good-1", "app-misc/better-1"]
    );
}

/// The same argument order holds for a --usepkgonly merge of built packages.
#[test]
fn failed_usepkgonly_merge_leaves_independent_arguments_in_argument_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    for cpv in ["app-misc/bad-1", "app-misc/good-1", "app-misc/better-1"] {
        write_package(&repo, cpv, "");
    }
    let session = diverge::session::Session::load(root, root).unwrap();
    let images: Vec<(&str, std::path::PathBuf)> = ["bad", "good", "better"]
        .into_iter()
        .map(|name| {
            let image = root.join(format!("image-{name}"));
            write(&image.join(format!("usr/bin/{name}")), &format!("{name}\n"));
            (name, image)
        })
        .collect();
    let image_for = |cpv: &str| {
        images
            .iter()
            .find(|(name, _)| cpv == format!("app-misc/{name}-1"))
            .map(|(_, image)| image.clone())
    };

    let request = diverge::parse([
        "--buildpkgonly",
        "app-misc/bad",
        "app-misc/good",
        "app-misc/better",
    ])
    .unwrap();
    let mut ok = GoodSpawner;
    session.merge_action(&request, &mut ok, image_for).unwrap();

    let request = diverge::parse([
        "--usepkgonly",
        "app-misc/bad",
        "app-misc/good",
        "app-misc/better",
    ])
    .unwrap();
    let mut spawner = BadPreinstFails;
    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();
    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(
        report.remaining,
        vec!["app-misc/good-1", "app-misc/better-1"]
    );
}

#[test]
fn target_root_plans_running_dependencies_but_real_execution_fails_closed() {
    let config = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let repo = write_base(config.path());
    write_package(&repo, "dev-libs/build-tool-1", "");
    write_package(&repo, "app-misc/target-1", "BDEPEND=dev-libs/build-tool\n");
    let session = diverge::session::Session::load(config.path(), target.path()).unwrap();
    let request = diverge::parse(["--root-deps", "app-misc/target"]).unwrap();

    let identities = session.resolve_identities(&request).unwrap();
    assert!(identities.iter().any(|identity| {
        identity.cpv == "dev-libs/build-tool-1"
            && identity.root == diverge::dbapi::RootRole::Running
    }));
    let pretend = session.pretend(&request);
    assert!(!pretend.contains("not yet wired"), "{pretend}");

    let error = session
        .merge_action(&request, &mut GoodSpawner, |_| None)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("multi-root execution is not available"),
        "{error}"
    );
}

// select_files gives every argument, SetArg included, the same treatment,
// so a package named by an @set argument is a requested package of the
// target root and its BDEPEND goes to the running root, as for an atom
// argument (depgraph.py _add_pkg_deps / --root-deps).
#[test]
fn target_root_set_argument_plans_running_dependencies() {
    let config = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let repo = write_base(config.path());
    write_package(&repo, "dev-libs/build-tool-1", "");
    write_package(&repo, "app-misc/target-1", "BDEPEND=dev-libs/build-tool\n");
    let sets = config.path().join("etc/portage/sets");
    std::fs::create_dir_all(&sets).unwrap();
    std::fs::write(sets.join("mine"), "app-misc/target\n").unwrap();
    let session = diverge::session::Session::load(config.path(), target.path()).unwrap();
    let request = diverge::parse(["--root-deps", "@mine"]).unwrap();

    let identities = session.resolve_identities(&request).unwrap();
    assert!(
        identities.iter().any(|identity| {
            identity.cpv == "dev-libs/build-tool-1"
                && identity.root == diverge::dbapi::RootRole::Running
        }),
        "{identities:?}"
    );
}

#[test]
fn emptytree_fetchonly_treats_installed_dependencies_as_absent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "RDEPEND=app-misc/dep\n");
    write_package(&repo, "app-misc/dep-1", "");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/dep-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            keywords: vec!["amd64".to_string()],
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--emptytree", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/dep-1."),
        "report: {report}"
    );
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn default_fetchonly_keeps_installed_dependencies_satisfied() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "RDEPEND=app-misc/dep\n");
    write_package(&repo, "app-misc/dep-1", "");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/dep-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            keywords: vec!["amd64".to_string()],
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("app-misc/dep-1"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn explicit_with_bdeps_fetchonly_is_wired_and_follows_build_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "BDEPEND=app-misc/builddep\n");
    write_package(&repo, "app-misc/builddep-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--with-bdeps=y", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/builddep-1."),
        "report: {report}"
    );
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn complete_graph_fetchonly_is_wired_when_installed_db_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--complete-graph", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn complete_graph_fetchonly_is_wired_with_installed_packages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/installed-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            keywords: vec!["amd64".to_string()],
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--complete-graph", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn complete_graph_real_merge_is_wired_when_installed_packages_have_no_deps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/installed-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            keywords: vec!["amd64".to_string()],
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--complete-graph", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(&failed_build_line(root, "app-misc/leaf-1")),
        "report: {report}"
    );
}

#[test]
fn complete_graph_real_merge_is_wired_with_unrelated_installed_dependency_edges() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    write_package(&repo, "app-misc/dep-1", "");
    let mut metadata = PackageMetadata::default();
    metadata
        .deps
        .insert("RDEPEND".to_string(), "app-misc/dep".to_string());
    record_installed_with_metadata(root, "app-misc/installed-1", metadata);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--complete-graph", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(&failed_build_line(root, "app-misc/leaf-1")),
        "report: {report}"
    );
}

#[test]
fn complete_graph_real_merge_is_wired_when_planned_cpv_satisfies_installed_dependency() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    let mut metadata = PackageMetadata::default();
    metadata
        .deps
        .insert("RDEPEND".to_string(), "app-misc/leaf".to_string());
    record_installed_with_metadata(root, "app-misc/installed-1", metadata);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--complete-graph", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(&failed_build_line(root, "app-misc/leaf-1")),
        "report: {report}"
    );
}

#[test]
fn complete_graph_ignores_a_preexisting_unsatisfied_installed_dependency() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    let mut metadata = PackageMetadata::default();
    metadata
        .deps
        .insert("RDEPEND".to_string(), ">=app-misc/leaf-2".to_string());
    record_installed_with_metadata(root, "app-misc/installed-1", metadata);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--complete-graph", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(&failed_build_line(root, "app-misc/leaf-1")),
        "report: {report}"
    );
}

#[test]
fn complete_graph_ignores_a_preexisting_conditional_dependency_breakage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    let mut metadata = PackageMetadata {
        use_enabled: vec!["foo".to_string()],
        ..PackageMetadata::default()
    };
    metadata.deps.insert(
        "RDEPEND".to_string(),
        "foo? ( >=app-misc/leaf-2 )".to_string(),
    );
    record_installed_with_metadata(root, "app-misc/installed-1", metadata);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--complete-graph", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(&failed_build_line(root, "app-misc/leaf-1")),
        "report: {report}"
    );
}

#[test]
fn nodeps_complete_graph_fetchonly_is_wired_even_with_installed_packages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "RDEPEND=app-misc/dep\n");
    write_package(&repo, "app-misc/dep-1", "");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/installed-1",
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            keywords: vec!["amd64".to_string()],
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse([
        "--fetchonly",
        "--nodeps",
        "--complete-graph",
        "app-misc/leaf",
    ])
    .unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
    assert!(!report.contains("app-misc/dep-1"), "report: {report}");
}

#[test]
fn jobs_one_fetchonly_is_wired_as_sequential_execution() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--jobs=1", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn parallel_jobs_fetchonly_is_wired_without_merge_scheduler_parallelism() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--jobs=2", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn parallel_jobs_single_package_real_merge_is_wired_without_parallelism() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--jobs=2", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(&failed_build_line(root, "app-misc/leaf-1")),
        "report: {report}"
    );
}

#[test]
fn parallel_jobs_multi_package_real_merge_is_wired_for_scheduler_parallelism() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    write_package(&repo, "app-misc/other-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--jobs=2", "app-misc/leaf", "app-misc/other"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(&failed_build_line(root, "app-misc/leaf-1")),
        "report: {report}"
    );
}

#[test]
fn parallel_jobs_empty_real_merge_is_wired_without_parallelism() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--jobs=2", "--onlydeps", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    // Nothing to merge: action_build runs the Scheduler on the empty list
    // (actions.py:912-931), so only the resolution preamble is printed.
    assert!(is_empty_merge_output(&report), "report: {report}");
}

#[test]
fn load_average_fetchonly_is_wired_without_scheduler_throttling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--load-average=1", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn load_average_single_package_real_merge_is_wired_without_scheduler_throttling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--load-average=1", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(&failed_build_line(root, "app-misc/leaf-1")),
        "report: {report}"
    );
}

#[test]
fn load_average_multi_package_real_merge_is_wired_for_scheduler_throttling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    write_package(&repo, "app-misc/other-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--load-average=1", "app-misc/leaf", "app-misc/other"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(&failed_build_line(root, "app-misc/leaf-1")),
        "report: {report}"
    );
}

#[test]
fn load_average_empty_real_merge_is_wired_without_scheduler_throttling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--load-average=1", "--onlydeps", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(is_empty_merge_output(&report), "report: {report}");
}

#[test]
fn update_with_nothing_to_merge_prints_only_the_resolution_preamble() {
    // actions.py:347-363 and :912-931: without --ask/--tree/--verbose no
    // merge list is shown, mergecount stays None, and the Scheduler runs on
    // the empty merge list; there is no "package(s) merged" summary.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    record_installed(root, "app-misc/leaf-1");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--oneshot", "--update", "app-misc/leaf"]).unwrap();
    assert_eq!(
        normalize_timing(&session.dispatch(&request)),
        normalize_timing(EMPTY_MERGE_OUTPUT)
    );

    // --quiet puts the spinner in QUIET mode (depgraph.py:12259-12260), so
    // nothing at all is printed.
    let request = diverge::parse(["--quiet", "--oneshot", "--update", "app-misc/leaf"]).unwrap();
    assert_eq!(session.dispatch(&request), "");
}

#[test]
fn complete_graph_empty_real_merge_is_wired_without_installed_graph_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");
    record_installed(root, "app-misc/installed-1");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--complete-graph", "--onlydeps", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(is_empty_merge_output(&report), "report: {report}");
}

#[test]
fn ask_no_fetchonly_is_wired_as_noninteractive_execution() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--ask=n", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn ask_yes_fetchonly_requires_terminal_for_prompting() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--ask=y", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(
        report.contains("--ask\" should only be used in a terminal"),
        "report: {report}"
    );
    assert!(
        !report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn resume_with_no_saved_state_reports_nothing_to_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_base(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains("emerge: It seems we have nothing to resume"),
        "report: {report}"
    );
}

#[test]
fn resume_pretend_with_no_saved_state_reports_nothing_to_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_base(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--pretend"]).unwrap();

    let report = session.dispatch(&request);

    assert!(
        report.contains("emerge: It seems we have nothing to resume"),
        "report: {report}"
    );
    assert!(!report.contains("Total: 0 package"), "report: {report}");
}

#[test]
fn resume_fetchonly_uses_saved_remaining_packages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--fetchonly"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/better-1."),
        "report: {report}"
    );
    assert!(
        report.contains(">>> Fetched app-misc/good-1."),
        "report: {report}"
    );
    assert!(
        report.contains(">>> Fetched app-misc/bad-1."),
        "report: {report}"
    );
}

#[test]
fn resume_restores_saved_fetchonly_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);
    write(
        &root.join("var/cache/diverge/resume-options"),
        "fetchonly\n",
    );

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/better-1."),
        "report: {report}"
    );
    assert!(
        report.contains(">>> Fetched app-misc/good-1."),
        "report: {report}"
    );
    assert!(!report.contains(">>> Merged"), "report: {report}");
}

#[test]
fn skipfirst_fetchonly_drops_first_saved_resume_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--skipfirst", "--fetchonly"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(!report.contains("app-misc/bad-1"), "report: {report}");
    assert!(report.contains("app-misc/better-1"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/good-1."),
        "report: {report}"
    );
}

#[test]
fn resume_pretend_uses_saved_remaining_packages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--pretend"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(report.contains("app-misc/bad-1"), "report: {report}");
    assert!(report.contains("app-misc/better-1"), "report: {report}");
    assert!(report.contains("app-misc/good-1"), "report: {report}");
}

#[test]
fn skipfirst_pretend_drops_first_saved_resume_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--skipfirst", "--pretend"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(!report.contains("app-misc/bad-1"), "report: {report}");
    assert!(report.contains("app-misc/better-1"), "report: {report}");
    assert!(report.contains("app-misc/good-1"), "report: {report}");
}

#[test]
fn resume_usepkgonly_merges_saved_binary_packages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--skipfirst", "--usepkgonly"]).unwrap();
    let mut spawner = BadCompileFails;

    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/better-1", "app-misc/good-1"]);
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/better")).unwrap(),
        "better\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/good")).unwrap(),
        "good\n"
    );
}

#[test]
fn resume_restores_saved_usepkgonly_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_usepkgonly_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = BadCompileFails;

    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(
        report.merged,
        vec!["app-misc/bad-1", "app-misc/better-1", "app-misc/good-1"]
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/bad")).unwrap(),
        "bad\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/better")).unwrap(),
        "better\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/good")).unwrap(),
        "good\n"
    );
}

#[test]
fn resume_restores_saved_usepkg_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_usepkgonly_resume(root);
    write(&root.join("var/cache/diverge/resume-options"), "usepkg\n");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = BadCompileFails;

    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(
        report.merged,
        vec!["app-misc/bad-1", "app-misc/better-1", "app-misc/good-1"]
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/bad")).unwrap(),
        "bad\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/better")).unwrap(),
        "better\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/good")).unwrap(),
        "good\n"
    );
}

#[test]
fn resume_restores_saved_getbinpkg_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_usepkgonly_resume(root);
    write(
        &root.join("var/cache/diverge/resume-options"),
        "getbinpkg\n",
    );

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = BadCompileFails;

    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(
        report.merged,
        vec!["app-misc/bad-1", "app-misc/better-1", "app-misc/good-1"]
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/bad")).unwrap(),
        "bad\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/better")).unwrap(),
        "better\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/good")).unwrap(),
        "good\n"
    );
}

#[test]
fn resume_restores_saved_buildpkgonly_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);
    write(
        &root.join("var/cache/diverge/resume-options"),
        "buildpkgonly\n",
    );

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = GoodSpawner;
    let bad_image = root.join("image-bad");
    let better_image = root.join("image-better");
    let good_image = root.join("image-good");
    write(&bad_image.join("usr/bin/bad"), "bad\n");

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            if cpv == "app-misc/bad-1" {
                Some(bad_image.clone())
            } else if cpv == "app-misc/better-1" {
                Some(better_image.clone())
            } else if cpv == "app-misc/good-1" {
                Some(good_image.clone())
            } else {
                None
            }
        })
        .unwrap();

    assert_eq!(
        report.packaged,
        vec!["app-misc/bad-1", "app-misc/better-1", "app-misc/good-1"]
    );
    assert!(report.merged.is_empty(), "report: {report:?}");
    assert!(!root.join("usr/bin/better").exists());
    assert!(!root.join("usr/bin/good").exists());
}

#[test]
fn resume_restores_saved_buildpkg_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);
    write(&root.join("var/cache/diverge/resume-options"), "buildpkg\n");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = GoodSpawner;
    let bad_image = root.join("image-bad");
    let better_image = root.join("image-better");
    let good_image = root.join("image-good");
    write(&bad_image.join("usr/bin/bad"), "bad\n");

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            if cpv == "app-misc/bad-1" {
                Some(bad_image.clone())
            } else if cpv == "app-misc/better-1" {
                Some(better_image.clone())
            } else if cpv == "app-misc/good-1" {
                Some(good_image.clone())
            } else {
                None
            }
        })
        .unwrap();

    assert_eq!(
        report.packaged,
        vec!["app-misc/bad-1", "app-misc/better-1", "app-misc/good-1"]
    );
    assert_eq!(
        report.merged,
        vec!["app-misc/bad-1", "app-misc/better-1", "app-misc/good-1"]
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/better")).unwrap(),
        "better\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/good")).unwrap(),
        "good\n"
    );
}

#[test]
fn resume_restores_saved_keep_going_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);
    write(
        &root.join("var/cache/diverge/resume-options"),
        "keep-going\n",
    );

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = BadPreinstFails;
    let better_image = root.join("image-better");
    let good_image = root.join("image-good");

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            if cpv == "app-misc/better-1" {
                Some(better_image.clone())
            } else if cpv == "app-misc/good-1" {
                Some(good_image.clone())
            } else {
                None
            }
        })
        .unwrap();

    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(report.merged, vec!["app-misc/good-1"]);
    assert!(report.remaining.is_empty(), "report: {report:?}");
    assert!(!root.join("usr/bin/better").exists());
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/good")).unwrap(),
        "good\n"
    );
}

#[test]
fn resume_restores_saved_oneshot_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);
    write(&root.join("var/cache/diverge/resume-options"), "oneshot\n");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = GoodSpawner;
    let bad_image = root.join("image-bad");
    let better_image = root.join("image-better");
    let good_image = root.join("image-good");
    write(&bad_image.join("usr/bin/bad"), "bad\n");

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            if cpv == "app-misc/bad-1" {
                Some(bad_image.clone())
            } else if cpv == "app-misc/better-1" {
                Some(better_image.clone())
            } else if cpv == "app-misc/good-1" {
                Some(good_image.clone())
            } else {
                None
            }
        })
        .unwrap();

    assert_eq!(
        report.merged,
        vec!["app-misc/bad-1", "app-misc/better-1", "app-misc/good-1"]
    );
    assert!(!root.join("var/lib/portage/world").exists());
}

#[test]
fn resume_restores_saved_onlydeps_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);
    write(&root.join("var/cache/diverge/resume-options"), "onlydeps\n");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = GoodSpawner;
    let bad_image = root.join("image-bad");
    let better_image = root.join("image-better");
    let good_image = root.join("image-good");
    write(&bad_image.join("usr/bin/bad"), "bad\n");

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            if cpv == "app-misc/bad-1" {
                Some(bad_image.clone())
            } else if cpv == "app-misc/better-1" {
                Some(better_image.clone())
            } else if cpv == "app-misc/good-1" {
                Some(good_image.clone())
            } else {
                None
            }
        })
        .unwrap();

    assert_eq!(
        report.merged,
        vec!["app-misc/bad-1", "app-misc/better-1", "app-misc/good-1"]
    );
    assert!(!root.join("var/lib/portage/world").exists());
}

#[test]
fn failed_resume_repersists_restored_usepkgonly_option() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_usepkgonly_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = BadPreinstFails;

    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(
        report.remaining,
        vec!["app-misc/better-1", "app-misc/good-1"]
    );
    assert_eq!(
        fs::read_to_string(root.join("var/cache/diverge/resume-options")).unwrap(),
        "usepkgonly\n"
    );
}

#[test]
fn skipfirst_usepkgonly_drops_first_saved_binary_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--skipfirst", "--usepkgonly"]).unwrap();
    let mut spawner = BadCompileFails;

    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/better-1", "app-misc/good-1"]);
    assert!(root.join("usr/bin/better").exists());
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/good")).unwrap(),
        "good\n"
    );
}

#[test]
fn resume_merge_uses_saved_remaining_packages_with_current_options() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume"]).unwrap();
    let mut spawner = GoodSpawner;
    let bad_image = root.join("image-bad");
    let better_image = root.join("image-better");
    let good_image = root.join("image-good");
    write(&bad_image.join("usr/bin/bad"), "bad\n");

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            if cpv == "app-misc/bad-1" {
                Some(bad_image.clone())
            } else if cpv == "app-misc/better-1" {
                Some(better_image.clone())
            } else if cpv == "app-misc/good-1" {
                Some(good_image.clone())
            } else {
                None
            }
        })
        .unwrap();

    assert_eq!(
        report.merged,
        vec!["app-misc/bad-1", "app-misc/better-1", "app-misc/good-1"]
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/bad")).unwrap(),
        "bad\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/better")).unwrap(),
        "better\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/good")).unwrap(),
        "good\n"
    );
}

#[test]
fn skipfirst_merge_drops_first_saved_remaining_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_failed_resume(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--skipfirst"]).unwrap();
    let mut spawner = GoodSpawner;
    let better_image = root.join("image-better");
    let good_image = root.join("image-good");

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            if cpv == "app-misc/better-1" {
                Some(better_image.clone())
            } else if cpv == "app-misc/good-1" {
                Some(good_image.clone())
            } else {
                None
            }
        })
        .unwrap();

    assert_eq!(report.merged, vec!["app-misc/better-1", "app-misc/good-1"]);
    assert!(root.join("usr/bin/better").exists());
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/good")).unwrap(),
        "good\n"
    );
}

#[test]
fn skipfirst_with_no_saved_state_reports_nothing_to_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_base(root);

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--skipfirst"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains("emerge: It seems we have nothing to resume"),
        "report: {report}"
    );
}

#[test]
fn resume_with_targets_reports_unexpected_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains("emerge: unexpected argument(s) for --resume: app-misc/leaf"),
        "report: {report}"
    );
    assert!(
        !report.contains(">>> Fetched app-misc/leaf-1."),
        "report: {report}"
    );
}

#[test]
fn resume_with_mixed_set_and_atom_arguments_preserves_cli_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "@world", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(
        report.contains("emerge: unexpected argument(s) for --resume: @world app-misc/leaf"),
        "report: {report}"
    );
}

#[test]
fn resume_with_targets_reports_unexpected_arguments_before_pretend() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = write_base(root);
    write_package(&repo, "app-misc/leaf-1", "");

    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--pretend", "app-misc/leaf"]).unwrap();

    let report = session.dispatch(&request);

    assert!(
        report.contains("emerge: unexpected argument(s) for --resume: app-misc/leaf"),
        "report: {report}"
    );
    assert!(!report.contains("app-misc/leaf-1"), "report: {report}");
}
