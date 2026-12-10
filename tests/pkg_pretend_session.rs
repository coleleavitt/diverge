//! `_emerge.Scheduler._run_pkg_pretend` (Scheduler.py:938-1350): before any
//! task starts, a real merge runs pkg_pretend for every merge-list package
//! whose EAPI is not 0-3 and whose DEFINED_PHASES has "pretend"; a failure
//! makes `Scheduler._merge` return FAILURE before anything is built
//! (:1949-1969), and with --keep-going Scheduler.merge drops the failed
//! package and runs `_merge`, pkg_pretend included, again (:1483-1519).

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

/// Each package: (cpv, EAPI, DEFINED_PHASES, extra metadata lines).
fn repo(root: &Path, packages: &[(&str, &str, &str, &str)]) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (cpv, eapi, phases, extra) in packages {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let package = cp.rsplit_once('/').unwrap().1;
        let metadata =
            format!("EAPI={eapi}\nSLOT=0\nKEYWORDS=amd64\nDEFINED_PHASES={phases}\n{extra}");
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

/// Records every (PF, phase) it runs, with the pretend environment; the
/// pkg_pretend of `bad-1` fails.
#[derive(Default)]
struct Recorder {
    runs: Vec<(String, Phase)>,
    pretend_environments: Vec<BTreeMap<String, String>>,
}

impl PhaseSpawner for Recorder {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        let pf = env.get("PF").cloned().unwrap_or_default();
        let success = !(pf == "bad-1" && phase == Phase::PkgPretend);
        if phase == Phase::PkgPretend {
            self.pretend_environments.push(env.clone());
        }
        self.runs.push((pf, phase));
        PhaseOutcome {
            exit_code: None,
            phase,
            success,
            message: (!success).then(|| "pretend failed".to_string()),
        }
    }
}

impl Recorder {
    fn count(&self, pf: &str, phase: Phase) -> usize {
        self.runs
            .iter()
            .filter(|run| run.0 == pf && run.1 == phase)
            .count()
    }
}

fn pretended(report: &diverge::session::MergeReport) -> Vec<(&str, bool)> {
    report
        .pretended
        .iter()
        .map(|result| (result.cpv.as_str(), result.failed.is_some()))
        .collect()
}

#[test]
fn failed_pkg_pretend_stops_the_merge_before_any_build() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(
        root,
        &[
            ("app-misc/good-1", "7", "install pretend", ""),
            ("app-misc/bad-1", "8", "pretend", ""),
        ],
    );
    let image = root.join("image");
    write(&image.join("usr/bin/payload"), "payload\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["app-misc/good", "app-misc/bad"]).unwrap();
    let mut spawner = Recorder::default();

    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    // Every pretend phase runs (failures are counted, :996-1005); only a
    // successful one is followed by the clean phase (:1339-1347).
    assert_eq!(spawner.count("good-1", Phase::PkgPretend), 1);
    assert_eq!(spawner.count("bad-1", Phase::PkgPretend), 1);
    assert_eq!(spawner.count("good-1", Phase::Clean), 1);
    assert_eq!(spawner.count("bad-1", Phase::Clean), 0);
    assert!(
        spawner
            .runs
            .iter()
            .all(|(_, phase)| matches!(phase, Phase::PkgPretend | Phase::Clean)),
        "runs: {:?}",
        spawner.runs
    );
    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(report.failed_stage, diverge::session::FailedStage::Pretend);
    assert!(report.merged.is_empty());
    assert!(!root.join("var/db/pkg/app-misc/good-1").exists());
    assert_eq!(
        pretended(&report),
        [("app-misc/good-1", false), ("app-misc/bad-1", true)]
    );

    // _save_resume_list ran before: the resume list keeps the whole list.
    let mtimedb = diverge::executor::mtimedb::MtimeDb::load(root).unwrap();
    let mut resume: Vec<&str> = mtimedb
        .resume()
        .unwrap()
        .mergelist()
        .iter()
        .map(|task| task.cpv())
        .collect();
    resume.sort_unstable();
    assert_eq!(resume, ["app-misc/bad-1", "app-misc/good-1"]);
}

#[test]
fn keep_going_drops_the_failed_package_and_runs_pkg_pretend_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(
        root,
        &[
            ("app-misc/good-1", "7", "install pretend", ""),
            ("app-misc/bad-1", "8", "pretend", ""),
        ],
    );
    let image = root.join("image");
    write(&image.join("usr/bin/payload"), "payload\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--keep-going", "app-misc/good", "app-misc/bad"]).unwrap();
    let mut spawner = Recorder::default();

    let report = session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert_eq!(
        pretended(&report),
        [
            ("app-misc/good-1", false),
            ("app-misc/bad-1", true),
            ("app-misc/good-1", false),
        ]
    );
    assert_eq!(report.failed.as_deref(), Some("app-misc/bad-1"));
    assert_eq!(report.merged, ["app-misc/good-1"]);
    assert!(root.join("var/db/pkg/app-misc/good-1").is_dir());
}

#[test]
fn pkg_pretend_runs_only_where_eapi_and_defined_phases_allow() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(
        root,
        &[
            // EAPI 0-3 never run pkg_pretend, even when it is defined.
            ("app-misc/old-1", "3", "pretend", ""),
            // No "pretend" in DEFINED_PHASES.
            ("app-misc/plain-1", "8", "install", ""),
            ("app-misc/checked-1", "7", "pretend", ""),
        ],
    );
    let images = root.join("images");
    for cpv in ["app-misc/old-1", "app-misc/plain-1", "app-misc/checked-1"] {
        let package = cpv.split('/').next_back().unwrap();
        write(&images.join(cpv).join("usr/bin").join(package), "payload\n");
    }
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["app-misc/old", "app-misc/plain", "app-misc/checked"]).unwrap();
    let mut spawner = Recorder::default();

    let report = session
        .merge_action(&request, &mut spawner, |cpv| Some(images.join(cpv)))
        .unwrap();

    assert_eq!(spawner.count("old-1", Phase::PkgPretend), 0);
    assert_eq!(spawner.count("plain-1", Phase::PkgPretend), 0);
    assert_eq!(spawner.count("checked-1", Phase::PkgPretend), 1);
    assert!(report.failed.is_none());
    assert_eq!(pretended(&report), [("app-misc/checked-1", false)]);
    assert_eq!(report.merged.len(), 3);
}

/// REPLACING_VERSIONS (Scheduler.py:1296-1302): the versions of installed
/// packages in the slot or with the same cpv; empty for a new package.
#[test]
fn pkg_pretend_gets_the_replaced_versions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repo(root, &[("app-misc/checked-2", "8", "pretend", "")]);
    let vdb = root.join("var/db/pkg/app-misc/checked-1");
    for (key, value) in [
        ("SLOT", "0"),
        ("EAPI", "8"),
        ("repository", "gentoo"),
        ("COUNTER", "1"),
        ("CONTENTS", ""),
    ] {
        write(&vdb.join(key), &format!("{value}\n"));
    }
    let image = root.join("image");
    write(&image.join("usr/bin/payload"), "payload\n");
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["app-misc/checked"]).unwrap();
    let mut spawner = Recorder::default();

    session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert_eq!(
        spawner.pretend_environments[0]
            .get("REPLACING_VERSIONS")
            .map(String::as_str),
        Some("1")
    );
}
