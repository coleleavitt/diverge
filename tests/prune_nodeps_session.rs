//! `emerge --prune --nodeps`: run_action hands "prune" to action_uninstall,
//! which unmerges instead of running action_depclean when --nodeps is given
//! (`research/portage/lib/_emerge/actions.py:2956-2969`), so the report is
//! `_emerge/unmerge.py` `_unmerge_display`'s "prune" branch (:245-272).

use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::PackageMetadata;
use diverge::executor::ContentEntry;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, contents).expect("write fixture");
}

/// Records `cpv` in the vdb; each call gets the next COUNTER.
fn record(root: &Path, cpv: &str, slot: &str) {
    let installed_path = format!("usr/share/{cpv}");
    write(&root.join(&installed_path), cpv);
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some(slot.into()),
            eapi: Some("8".into()),
            ..Default::default()
        },
        &[ContentEntry::File {
            path: installed_path,
            protected: false,
        }],
    )
    .expect("record install");
}

fn fixture(installed: &[(&str, &str)], world: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(&root.join("etc/portage/make.conf"), "ARCH=\"amd64\"\n");
    for (cpv, slot) in installed {
        record(root, cpv, slot);
    }
    write(&root.join("var/lib/portage/world"), world);
    dir
}

const LEGEND: &str = "\n>>> 'Selected' packages are slated for removal.\n\
                      >>> 'Protected' and 'omitted' packages will not be removed.\n\n";

// The best version is protected and every other match is selected, across
// slots (unmerge.py:245-272, "since we're pruning, we don't care about
// slots"); entries are merged per cp (unordered); a candidate matching
// nothing prints "Couldn't find ... to prune" (:229-236); a single match
// selects nothing (:246-247).
#[test]
fn prune_nodeps_pretend_protects_the_best_version_across_slots() {
    let dir = fixture(
        &[
            ("dev-libs/a-1", "1"),
            ("dev-libs/a-1.5", "1"),
            ("dev-libs/a-2", "2"),
            ("app-misc/b-1", "0"),
        ],
        "dev-libs/a\n",
    );
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse([
        "-p",
        "--prune",
        "--nodeps",
        "dev-libs/a",
        "app-misc/b",
        "x/y",
    ])
    .expect("request");
    let (stdout, stderr, status) = session.dispatch_streams_status(&request);
    assert_eq!(
        stdout,
        format!(
            "\n>>> These are the packages that would be unmerged:\n\
             \n dev-libs/a\n    selected: 1 1.5 \n   protected: 2 \n     omitted: none \n\
             \nAll selected packages: =dev-libs/a-1.5 =dev-libs/a-1\n{LEGEND}"
        )
    );
    assert_eq!(stderr, "\n--- Couldn't find 'x/y' to prune.\n");
    assert_eq!(status, Some(0));

    // --quiet: one line per cp, no header or legend.
    let request =
        EmergeRequest::parse(["-pq", "--prune", "--nodeps", "dev-libs/a"]).expect("request");
    let (stdout, _, _) = session.dispatch_streams_status(&request);
    assert_eq!(
        stdout,
        "dev-libs/a: 1 1.5 2 none \n\nAll selected packages: =dev-libs/a-1.5 =dev-libs/a-1\n"
    );
}

// "On slot collision, keep the one with the highest counter since it is the
// most recently installed" (unmerge.py:254-262): a lower version installed
// later in the same slot is protected, the higher one selected.
#[test]
fn prune_nodeps_keeps_the_highest_counter_in_a_slot() {
    let dir = fixture(&[("dev-libs/a-2", "0"), ("dev-libs/a-1", "0")], "");
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["-p", "--prune", "--nodeps"]).expect("request");
    let (stdout, _, status) = session.dispatch_streams_status(&request);
    assert_eq!(
        stdout,
        format!(
            "\n>>> These are the packages that would be unmerged:\n\
             \n dev-libs/a\n    selected: 2 \n   protected: 1 \n     omitted: none \n\
             \nAll selected packages: =dev-libs/a-2\n{LEGEND}"
        )
    );
    assert_eq!(status, Some(0));
}

// Without arguments prune is a global unmerge over every installed cp; with
// nothing to prune it prints "No outdated packages were found on your
// system." and returns 1 (unmerge.py:113-119, :316-320). Unlike unmerge,
// prune has no "can remove important packages" ewarn (actions.py:2918-2931).
#[test]
fn prune_nodeps_global_unmerge_without_outdated_packages() {
    let dir = fixture(&[("dev-libs/a-1", "0"), ("app-misc/b-1", "0")], "");
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["-p", "--prune", "--nodeps"]).expect("request");
    assert_eq!(
        session.dispatch_streams_status(&request),
        (
            "\n>>> These are the packages that would be unmerged:\n\
             \n>>> No outdated packages were found on your system.\n"
                .to_string(),
            String::new(),
            Some(1)
        )
    );
}

// action_uninstall checks prune's arguments itself (no ignore_missing_eq,
// actions.py:2775), and expands cat/pkg wildcards against the vardb
// (:2837-2873).
#[test]
fn prune_nodeps_takes_action_uninstall_arguments() {
    let dir = fixture(&[("dev-libs/a-1", "0"), ("dev-libs/a-2", "2")], "");
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request =
        EmergeRequest::parse(["-pq", "--prune", "--nodeps", "dev-libs/*"]).expect("request");
    let (stdout, stderr, status) = session.dispatch_streams_status(&request);
    assert_eq!(
        stdout,
        "dev-libs/a: 1 2 none \n\nAll selected packages: =dev-libs/a-1\n"
    );
    assert_eq!((stderr.as_str(), status), ("", Some(0)));

    let request =
        EmergeRequest::parse(["-p", "--prune", "--nodeps", "dev-libs/a-1"]).expect("request");
    assert_eq!(
        session.dispatch_streams_status(&request),
        (
            String::new(),
            "!!! 'dev-libs/a-1' is not a valid package atom.\n\
             !!! Please check ebuild(5) for full details.\n"
                .to_string(),
            Some(1)
        )
    );
}

// unmerge() calls the world set's cleanPackage after each removal
// (unmerge.py:676-685), which keeps an atom while another installed version
// still matches it (portage/_sets/files.py:336-361) and drops it once none
// is left.
#[test]
fn real_prune_nodeps_keeps_world_atoms_other_versions_match() {
    let dir = fixture(
        &[("dev-libs/a-1", "1"), ("dev-libs/a-2", "2")],
        "dev-libs/a\n",
    );
    let root = dir.path();
    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["--prune", "--nodeps", "dev-libs/a"]).expect("request");
    let (stdout, stderr, status) = session.dispatch_streams_status(&request);
    assert_eq!(status, Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains(">>> Unmerging (1 of 1) dev-libs/a-1...\n"),
        "{stdout}"
    );
    assert!(!root.join("var/db/pkg/dev-libs/a-1").exists());
    assert!(root.join("var/db/pkg/dev-libs/a-2").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("var/lib/portage/world")).unwrap(),
        "dev-libs/a\n"
    );

    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(["-C", "dev-libs/a"]).expect("request");
    let (_, _, status) = session.dispatch_streams_status(&request);
    assert_eq!(status, Some(0));
    assert_eq!(
        std::fs::read_to_string(root.join("var/lib/portage/world")).unwrap(),
        ""
    );
}
