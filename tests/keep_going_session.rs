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

fn repo_with_bad_and_good(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for cpv in ["app-misc/bad-1", "app-misc/good-1"] {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let package = cp.rsplit_once('/').unwrap().1;
        let metadata = "EAPI=7\nSLOT=0\nKEYWORDS=amd64\n";
        write(
            &repo.join(cp).join(format!("{package}-{version}.ebuild")),
            metadata,
        );
        write(&repo.join("metadata/md5-cache").join(cpv), metadata);
    }
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
}

fn repo_with_bad_dependent_and_good(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    let packages = [
        ("app-misc/bad-1", ""),
        (
            "app-misc/choice-1",
            "RDEPEND=|| ( app-misc/bad app-misc/good )\n",
        ),
        ("app-misc/good-1", ""),
        ("app-misc/needsbad-1", "RDEPEND=app-misc/bad\n"),
        ("app-misc/needsneedsbad-1", "RDEPEND=app-misc/needsbad\n"),
    ];
    for (cpv, extra) in packages {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let package = cp.rsplit_once('/').unwrap().1;
        let metadata = format!("EAPI=7\nSLOT=0\nKEYWORDS=amd64\n{extra}");
        write(
            &repo.join(cp).join(format!("{package}-{version}.ebuild")),
            &metadata,
        );
        write(&repo.join("metadata/md5-cache").join(cpv), &metadata);
    }
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
}

struct BadCompileFails;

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

#[test]
fn default_merge_stops_after_first_failed_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo_with_bad_and_good(root);
    let image = root.join("image");
    write(&image.join("usr/bin/payload"), "payload\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["app-misc/bad", "app-misc/good"]).unwrap();
    let mut spawner = BadCompileFails;

    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(report.remaining, vec!["app-misc/good-1"]);
    assert!(report.merged.is_empty());
    assert!(!root.join("var/db/pkg/app-misc/good-1").exists());

    let mtimedb = diverge::executor::mtimedb::MtimeDb::load(root).unwrap();
    let mtimedb_cpvs: Vec<&str> = mtimedb
        .resume()
        .unwrap()
        .mergelist()
        .iter()
        .map(|task| task.cpv())
        .collect();
    assert_eq!(mtimedb_cpvs, ["app-misc/bad-1", "app-misc/good-1"]);

    let resume = diverge::parse(["--resume", "--pretend"]).unwrap();
    let resume_report = session.dispatch(&resume);
    assert!(
        resume_report.contains("app-misc/bad-1"),
        "resume: {resume_report}"
    );
    assert!(
        resume_report.contains("app-misc/good-1"),
        "resume: {resume_report}"
    );
}

#[test]
fn keep_going_merge_continues_after_failed_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo_with_bad_and_good(root);
    let image = root.join("image");
    write(&image.join("usr/bin/payload"), "payload\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--keep-going", "app-misc/bad", "app-misc/good"]).unwrap();
    let mut spawner = BadCompileFails;

    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert!(report.remaining.is_empty());
    assert_eq!(report.merged, vec!["app-misc/good-1"]);
    assert!(root.join("var/db/pkg/app-misc/good-1/CONTENTS").exists());
}

#[test]
fn keep_going_skips_packages_that_depend_on_failed_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo_with_bad_dependent_and_good(root);
    let images = root.join("images");
    for cpv in [
        "app-misc/bad-1",
        "app-misc/choice-1",
        "app-misc/good-1",
        "app-misc/needsbad-1",
        "app-misc/needsneedsbad-1",
    ] {
        let package = cpv.split('/').next_back().unwrap();
        write(&images.join(cpv).join("usr/bin").join(package), "payload\n");
    }
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse([
        "--keep-going",
        "app-misc/bad",
        "app-misc/choice",
        "app-misc/good",
        "app-misc/needsbad",
        "app-misc/needsneedsbad",
    ])
    .unwrap();
    let mut spawner = BadCompileFails;

    let report = session
        .merge_action(&request, &mut spawner, |cpv| Some(images.join(cpv)))
        .unwrap();

    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(report.merged, vec!["app-misc/good-1", "app-misc/choice-1"]);
    assert_eq!(
        report.remaining,
        vec!["app-misc/needsbad-1", "app-misc/needsneedsbad-1"]
    );
    assert!(root.join("var/db/pkg/app-misc/good-1/CONTENTS").exists());
    assert!(root.join("var/db/pkg/app-misc/choice-1/CONTENTS").exists());
    assert!(!root.join("var/db/pkg/app-misc/needsbad-1").exists());
    assert!(!root.join("var/db/pkg/app-misc/needsneedsbad-1").exists());
}

#[test]
fn keep_going_fetchonly_is_not_reported_as_unwired() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo_with_bad_and_good(root);
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "--keep-going", "app-misc/good"]).unwrap();

    let report = session.dispatch(&request);

    assert!(!report.contains("not yet wired"), "report: {report}");
    assert!(
        report.contains(">>> Fetched app-misc/good-1."),
        "report: {report}"
    );
}
