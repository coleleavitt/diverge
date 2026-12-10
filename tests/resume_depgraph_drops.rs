//! `emerge --resume --skipfirst`: action_build deletes the first merge task
//! of the saved resume list, then `resume_depgraph` (_emerge/depgraph.py)
//! loads the rest with skip_unsatisfied. A package whose dependency neither
//! the remaining list nor an installed package satisfies is dropped, and so
//! is every parent in the list that needed a dropped package, unless an
//! installed package satisfies that parent's atom
//! (`_select_pkg_from_installed`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use diverge::dbapi::PackageMetadata;
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::{DroppedResumeTask, Session};

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn tree(root: &Path, packages: &[(&str, &str)]) {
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
    for (cpv, extra) in packages {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let name = cp.rsplit_once('/').unwrap().1;
        let metadata = format!("EAPI=7\nSLOT=0\nKEYWORDS=amd64\n{extra}");
        write(
            &repo.join(cp).join(format!("{name}-{version}.ebuild")),
            &metadata,
        );
        write(&repo.join("metadata/md5-cache").join(cpv), &metadata);
    }
}

fn record_installed(root: &Path, cpv: &str) {
    record_installed_with_deps(root, cpv, &[]);
}

fn record_installed_with_deps(root: &Path, cpv: &str, deps: &[(&str, &str)]) {
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("7".to_string()),
            keywords: vec!["amd64".to_string()],
            repo: Some("gentoo".to_string()),
            deps: deps
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();
}

/// Fails src_compile of dev-util/gamma-1, runs every other phase.
struct GammaCompileFails;

impl PhaseSpawner for GammaCompileFails {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        let pf = env.get("PF").map(String::as_str).unwrap_or_default();
        let success = !(pf == "gamma-1" && phase == Phase::SrcCompile);
        PhaseOutcome {
            exit_code: None,
            phase,
            success,
            message: (!success).then(|| "gamma compile failed".to_string()),
        }
    }
}

fn images(root: &Path, cpvs: &[&str]) -> BTreeMap<String, PathBuf> {
    cpvs.iter()
        .map(|cpv| {
            let name = cpv.rsplit_once('/').unwrap().1;
            let image = root.join("images").join(name);
            write(&image.join("usr/share").join(name).join("version"), "1\n");
            (cpv.to_string(), image)
        })
        .collect()
}

fn dropped(cpv: &str, atoms: &[&str]) -> DroppedResumeTask {
    DroppedResumeTask {
        cpv: cpv.to_string(),
        atoms: atoms.iter().map(|atom| atom.to_string()).collect(),
    }
}

/// resume_depgraph: beta needs the skipped gamma, so it is dropped; alpha
/// needs beta (pulled in through _parent_atoms), so it is dropped too; the
/// unrelated delta still merges.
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

#[test]
fn skipfirst_drops_every_package_that_needed_the_skipped_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    tree(
        root,
        &[
            ("dev-util/alpha-1", "DEPEND=dev-util/beta\n"),
            ("dev-util/beta-1", "DEPEND=dev-util/gamma\n"),
            ("dev-util/gamma-1", ""),
            ("dev-util/delta-1", ""),
        ],
    );
    let images = images(
        root,
        &["dev-util/alpha-1", "dev-util/beta-1", "dev-util/delta-1"],
    );
    let image_for = |cpv: &str| images.get(cpv).cloned();

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["dev-util/alpha", "dev-util/delta"]).unwrap();
    let failed = session
        .merge_action(&request, &mut GammaCompileFails, image_for)
        .unwrap();
    assert_eq!(failed.failed.as_deref(), Some("dev-util/gamma-1"));
    let remaining = failed.remaining.clone();

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--skipfirst"]).unwrap();
    let report = session
        .merge_action(&request, &mut GammaCompileFails, image_for)
        .unwrap();

    assert_eq!(
        report.resume,
        Some(vec![
            dropped("dev-util/beta-1", &["dev-util/gamma"]),
            dropped("dev-util/alpha-1", &["dev-util/beta"]),
        ])
    );
    let kept: Vec<String> = remaining
        .into_iter()
        .filter(|cpv| cpv != "dev-util/alpha-1" && cpv != "dev-util/beta-1")
        .collect();
    assert_eq!(report.merged, kept);
    let vdb = diverge::vardb::vdb_path(root);
    assert!(vdb.join("dev-util/delta-1").is_dir());
    assert!(!vdb.join("dev-util/alpha-1").exists());
    assert!(!vdb.join("dev-util/beta-1").exists());
}

/// resume_depgraph skips a parent whose atom `_select_pkg_from_installed`
/// satisfies: alpha keeps the installed beta-0, so only beta is dropped and
/// alpha merges, recorded in the world file from the saved favorites
/// (Scheduler's _args_set on --resume).
#[test]
fn an_installed_package_keeps_the_parent_of_a_dropped_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    tree(
        root,
        &[
            ("dev-util/alpha-1", "DEPEND=dev-util/beta\n"),
            ("dev-util/beta-1", "DEPEND=dev-util/gamma\n"),
            ("dev-util/gamma-1", ""),
        ],
    );
    record_installed(root, "dev-util/beta-0");
    let images = images(root, &["dev-util/alpha-1", "dev-util/beta-1"]);
    let image_for = |cpv: &str| images.get(cpv).cloned();

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["-uD", "dev-util/alpha"]).unwrap();
    let failed = session
        .merge_action(&request, &mut GammaCompileFails, image_for)
        .unwrap();
    assert_eq!(failed.failed.as_deref(), Some("dev-util/gamma-1"));
    assert_eq!(
        failed.remaining,
        vec!["dev-util/beta-1", "dev-util/alpha-1"]
    );

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--skipfirst"]).unwrap();
    let report = session
        .merge_action(&request, &mut GammaCompileFails, image_for)
        .unwrap();

    assert_eq!(
        report.resume,
        Some(vec![dropped("dev-util/beta-1", &["dev-util/gamma"])])
    );
    assert_eq!(report.merged, vec!["dev-util/alpha-1"]);
    assert_eq!(
        fs::read_to_string(root.join("var/lib/portage/world")).unwrap(),
        "dev-util/alpha\n"
    );
}

/// `--resume --skipfirst --pretend`: action_build writes the dropped tasks
/// (`Package.__str__` and the atoms) to stderr, displays the rest under
/// the resume timing line (no backtrack count), and exits 0.
#[test]
fn skipfirst_pretend_reports_the_dropped_tasks_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    tree(
        root,
        &[
            ("dev-util/alpha-1", "DEPEND=dev-util/beta\n"),
            ("dev-util/beta-1", "DEPEND=dev-util/gamma\n"),
            ("dev-util/gamma-1", ""),
            ("dev-util/delta-1", ""),
        ],
    );
    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["dev-util/delta", "dev-util/alpha"]).unwrap();
    let failed = session
        .merge_action(&request, &mut GammaCompileFails, |_| None)
        .unwrap();
    assert_eq!(failed.failed.as_deref(), Some("dev-util/gamma-1"));

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--skipfirst", "--pretend"]).unwrap();
    let (stdout, stderr, status) = session.dispatch_streams_status(&request);

    assert_eq!(status, Some(0), "{stdout}{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 6, "{stderr}");
    assert_eq!(
        lines[0],
        "!!! One or more packages have been dropped due to"
    );
    assert_eq!(lines[1], "!!! masking or unsatisfied dependencies:");
    assert_eq!(lines[2], "");
    assert!(
        lines[3].starts_with("  (dev-util/beta-1:0/0::gentoo, ebuild scheduled ")
            && lines[3].ends_with(") requires dev-util/gamma"),
        "{stderr}"
    );
    assert!(
        lines[4].starts_with("  (dev-util/alpha-1:0/0::gentoo, ebuild scheduled ")
            && lines[4].ends_with(") requires dev-util/beta"),
        "{stderr}"
    );
    assert_eq!(lines[5], "");
    assert!(
        normalize_timing(&stdout).contains("Dependency resolution took ? s.\n\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("backtrack"), "{stdout}");
    assert!(!stdout.contains("dev-util/alpha-1"), "{stdout}");
    assert!(!stdout.contains("dev-util/beta-1"), "{stdout}");
}

/// An `|| ( )` parent: `_loadResumeCommand` selects its atoms with
/// `_select_atoms_from_graph` (dep_zapdeps over `_graph_trees`). A choice
/// satisfied by the installed kappa-0 and one satisfied by the mergelist's
/// lambda-1 share the first bin, and the promotion loop puts the all_in_graph
/// lambda in front whatever the listed order. So `_parent_atoms` links omega
/// to lambda, and dropping lambda (it needs the skipped gamma) drops omega.
#[test]
fn an_any_of_parent_drops_with_its_mergelist_choice_in_either_order() {
    for any_of in [
        "|| ( dev-util/kappa dev-util/lambda )",
        "|| ( dev-util/lambda dev-util/kappa )",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        tree(
            root,
            &[
                ("dev-util/omega-1", &format!("DEPEND={any_of}\n")),
                ("dev-util/lambda-1", "DEPEND=dev-util/gamma\n"),
                ("dev-util/kappa-0", ""),
                ("dev-util/gamma-1", ""),
            ],
        );
        record_installed(root, "dev-util/kappa-0");

        let session = Session::load(root, root).unwrap();
        let request = diverge::parse(["dev-util/lambda", "dev-util/omega"]).unwrap();
        let failed = session
            .merge_action(&request, &mut GammaCompileFails, |_| None)
            .unwrap();
        assert_eq!(
            failed.failed.as_deref(),
            Some("dev-util/gamma-1"),
            "{any_of}"
        );
        assert_eq!(
            failed.remaining,
            vec!["dev-util/lambda-1", "dev-util/omega-1"],
            "{any_of}"
        );

        let session = Session::load(root, root).unwrap();
        let request = diverge::parse(["--resume", "--skipfirst"]).unwrap();
        let report = session
            .merge_action(&request, &mut GammaCompileFails, |_| None)
            .unwrap();

        assert_eq!(
            report.resume,
            Some(vec![
                dropped("dev-util/lambda-1", &["dev-util/gamma"]),
                dropped("dev-util/omega-1", &["dev-util/lambda"]),
            ]),
            "{any_of}"
        );
        assert!(report.merged.is_empty(), "{any_of}");
    }
}

/// With the "deep" param restored from the saved --deep, `_add_pkg` puts
/// the installed beta-0 that alpha's atom selects on `_dep_stack`, so its
/// RDEPEND on the skipped gamma is an unsatisfied dep of a nomerge parent in
/// the subgraph of a scheduled merge. beta-0 has no task to prune, alpha's
/// atom is satisfied by the installed beta-0, so the list does not shrink:
/// resume_depgraph re-raises and action_build reports it and returns 1
/// before anything merges.
#[test]
fn an_installed_parent_missing_the_skipped_package_stops_a_deep_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    tree(
        root,
        &[
            ("dev-util/alpha-1", "DEPEND=dev-util/beta\n"),
            ("dev-util/beta-0", "RDEPEND=dev-util/gamma\n"),
            ("dev-util/gamma-1", ""),
        ],
    );
    record_installed_with_deps(root, "dev-util/beta-0", &[("RDEPEND", "dev-util/gamma")]);

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["-uD", "dev-util/alpha"]).unwrap();
    let failed = session
        .merge_action(&request, &mut GammaCompileFails, |_| None)
        .unwrap();
    assert_eq!(failed.failed.as_deref(), Some("dev-util/gamma-1"));
    assert_eq!(failed.remaining, vec!["dev-util/alpha-1"]);

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--skipfirst"]).unwrap();
    let (stdout, stderr, status) = session.dispatch_streams_status(&request);

    assert_eq!(status, Some(1), "{stdout}{stderr}");
    assert_eq!(
        normalize_timing(&stdout),
        "Calculating dependencies ... done!\nDependency resolution took ? s.\n\n"
    );
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines,
        vec![
            " * One or more packages are either masked or have missing dependencies:",
            " * ",
            " *   dev-util/gamma pulled in by:",
            " *     (dev-util/beta-0:0/0::gentoo, installed)",
            " * ",
            " * The resume list contains packages that are either masked or have",
            " * unsatisfied dependencies. Please restart/continue the operation",
            " * manually, or use --skipfirst to skip the first package in the list and",
            " * any other packages that may be masked or have missing dependencies.",
        ]
    );
    assert!(
        !diverge::vardb::vdb_path(root)
            .join("dev-util/alpha-1")
            .exists()
    );
}

/// Without the "deep" param the installed beta-0's dependencies go to
/// `_ignored_deps`, so its missing gamma is never an unsatisfied dep and
/// alpha resumes.
#[test]
fn without_deep_an_installed_parent_is_not_traversed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    tree(
        root,
        &[
            ("dev-util/alpha-1", "DEPEND=dev-util/beta\n"),
            ("dev-util/beta-0", "RDEPEND=dev-util/gamma\n"),
            ("dev-util/gamma-1", ""),
        ],
    );
    record_installed_with_deps(root, "dev-util/beta-0", &[("RDEPEND", "dev-util/gamma")]);
    let images = images(root, &["dev-util/alpha-1"]);
    let image_for = |cpv: &str| images.get(cpv).cloned();

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["dev-util/gamma", "dev-util/alpha"]).unwrap();
    let failed = session
        .merge_action(&request, &mut GammaCompileFails, image_for)
        .unwrap();
    assert_eq!(failed.failed.as_deref(), Some("dev-util/gamma-1"));
    assert_eq!(failed.remaining, vec!["dev-util/alpha-1"]);

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--skipfirst"]).unwrap();
    let report = session
        .merge_action(&request, &mut GammaCompileFails, image_for)
        .unwrap();

    assert_eq!(report.resume, Some(Vec::new()));
    assert_eq!(report.merged, vec!["dev-util/alpha-1"]);
}

/// Without a dependency on the skipped package nothing is dropped.
#[test]
fn skipfirst_without_dependents_drops_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    tree(root, &[("dev-util/gamma-1", ""), ("dev-util/delta-1", "")]);
    let images = images(root, &["dev-util/delta-1"]);
    let image_for = |cpv: &str| images.get(cpv).cloned();

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["dev-util/gamma", "dev-util/delta"]).unwrap();
    let failed = session
        .merge_action(&request, &mut GammaCompileFails, image_for)
        .unwrap();
    assert_eq!(failed.failed.as_deref(), Some("dev-util/gamma-1"));
    assert_eq!(failed.remaining, vec!["dev-util/delta-1"]);

    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(["--resume", "--skipfirst"]).unwrap();
    let report = session
        .merge_action(&request, &mut GammaCompileFails, image_for)
        .unwrap();

    assert_eq!(report.resume, Some(Vec::new()));
    assert_eq!(report.merged, vec!["dev-util/delta-1"]);
}
