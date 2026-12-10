//! Session execution coverage for typed resolver uninstall operations.
//!
//! Reference: `research/portage/lib/portage/tests/resolver/
//! test_slot_operator_exclusive_slots.py` and `_emerge/depgraph.py`
//! (`_validate_blockers`, `_serialize_tasks`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use diverge::dbapi::PackageMetadata;
use diverge::executor::{ContentEntry, Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::Session;

const OLD: &str = "dev-libs/provider-1";
const NEW: &str = "dev-libs/provider-2";
const APP: &str = "app-misc/consumer-1";

struct ObservingSpawner {
    root: PathBuf,
    consumer_started_before_uninstall: bool,
}

impl PhaseSpawner for ObservingSpawner {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        if phase == Phase::PkgSetup
            && env.get("CATEGORY").map(String::as_str) == Some("app-misc")
            && env.get("PF").map(String::as_str) == Some("consumer-1")
        {
            self.consumer_started_before_uninstall =
                self.root.join("var/db/pkg/dev-libs/provider-1").exists()
                    && self.root.join("var/db/pkg/dev-libs/provider-2").is_dir();
        }
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

/// A weak blocker against an installed package nothing replaces becomes an
/// uninstall task the blocking merge waits for (depgraph.py:9216-9220,
/// 9269-9289); `_serialize_tasks` schedules it and lists it after that merge
/// (:10215-10238), and the session unmerges at that plan point. A strong
/// blocker forbids the overlap: the task is never scheduled
/// (forbid_overlap, :10064-10073), so it is dropped and the blocker stays
/// unsolved (:10271-10291). Both merge lists are emerge's (checked with the
/// theseus resolve adapter).
#[test]
fn session_executes_blocker_uninstall_at_its_resolver_plan_point() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    package(&repo, NEW, "SLOT=1\n");
    let consumer_ebuild = |blocker: &str| {
        package(
            &repo,
            APP,
            &format!("SLOT=0\nRDEPEND=\"dev-libs/provider:1 {blocker}dev-libs/provider:0\"\n"),
        );
    };
    consumer_ebuild("!!");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );

    let old_file = root.join("usr/lib/provider-1");
    write(&old_file, "old\n");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        OLD,
        &metadata("0", None),
        &[ContentEntry::File {
            path: "usr/lib/provider-1".to_string(),
            protected: false,
        }],
    )
    .unwrap();

    let provider_image = root.join("images/provider");
    let consumer_image = root.join("images/consumer");
    write(&provider_image.join("usr/lib/provider-2"), "new\n");
    write(&consumer_image.join("usr/bin/consumer"), "consumer\n");

    let request = diverge::parse(["app-misc/consumer"]).unwrap();
    let session = Session::load(root, root).unwrap();
    let strong = session.resolve(&request);
    assert!(strong.error.is_some());
    assert_eq!(strong.mergelist, [NEW, APP, "!!dev-libs/provider:0"]);

    consumer_ebuild("!");
    let session = Session::load(root, root).unwrap();
    let legacy = session.resolve(&request);
    assert_eq!(legacy.error, None);
    assert_eq!(
        legacy.mergelist,
        [
            NEW,
            APP,
            &format!("[uninstall]{OLD}"),
            "!dev-libs/provider:0",
        ]
    );

    let pretend = session.pretend(&diverge::parse(["--pretend", "app-misc/consumer"]).unwrap());
    let dependency = pretend.find(NEW).unwrap();
    let uninstall = pretend.find(&format!("[uninstall     ] {OLD}")).unwrap();
    let dependent = pretend.find(APP).unwrap();
    assert!(dependency < dependent && dependent < uninstall, "{pretend}");

    let mut spawner = ObservingSpawner {
        root: root.to_path_buf(),
        consumer_started_before_uninstall: false,
    };
    let report = session
        .merge_action(&request, &mut spawner, |cpv| match cpv {
            NEW => Some(provider_image.clone()),
            APP => Some(consumer_image.clone()),
            _ => None,
        })
        .unwrap();

    assert_eq!(report.merged, [NEW, APP]);
    assert_eq!(report.unmerged, [OLD]);
    assert!(spawner.consumer_started_before_uninstall);
    assert!(!old_file.exists());
    assert!(!root.join("var/db/pkg/dev-libs/provider-1").exists());
    assert!(root.join("var/db/pkg/dev-libs/provider-2").is_dir());
    assert!(root.join("var/db/pkg/app-misc/consumer-1").is_dir());
}

fn package(repo: &Path, cpv: &str, extra: &str) {
    let (cp, _) = diverge::version::split_cpv(cpv);
    let (category, package) = cp.split_once('/').unwrap();
    let pf = cpv.split_once('/').unwrap().1;
    let body = format!("EAPI=8\nKEYWORDS=amd64\n{extra}");
    write(
        &repo
            .join(category)
            .join(package)
            .join(format!("{pf}.ebuild")),
        &body,
    );
    write(
        &repo.join("metadata/md5-cache").join(cpv),
        &body.replace('"', ""),
    );
}

fn metadata(slot: &str, rdepend: Option<&str>) -> PackageMetadata {
    let mut metadata = PackageMetadata {
        eapi: Some("8".to_string()),
        slot: Some(slot.to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    };
    if let Some(rdepend) = rdepend {
        metadata
            .deps
            .insert("RDEPEND".to_string(), rdepend.to_string());
    }
    metadata
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}
