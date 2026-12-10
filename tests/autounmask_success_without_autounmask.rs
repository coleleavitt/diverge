//! `depgraph.need_config_change` (`_emerge/depgraph.py`:11838-11885) returns
//! True first when `_success_without_autounmask` is set (:11843-11847):
//! `_resolve` sets it when the graph serialized with nothing wrong but the
//! autounmask changes of packages in it (:5806-5808). That ends
//! `_backtrack_depgraph` (:12407-12413) also under
//! --autounmask-backtrack=y, which only skips the autounmask branch
//! (:11865-11883).
//!
//! The tree is upstream's SlotConflictUnsatisfiedDeepDepsTestCase
//! (lib/portage/tests/resolver/test_slot_conflict_unsatisfied_deep_deps.py,
//! its "--deep = 1" case). The first run records the keyword change of
//! dev-libs/A-2 and backtracks on dev-libs/broken-1's missing dependency
//! (`--autounmask-backtrack=y`); the second run, with broken-1 in
//! runtime_pkg_mask, serializes A-2, B-1, C-1 and D-1 and only needs the
//! keyword change, so it is the result.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn tree(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\n",
    );
    let repo = root.join("var/db/repos/test_repo");
    write(&repo.join("profiles/repo_name"), "test_repo\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[test_repo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"x86\"\n",
    );
    for (cpv, keywords, depend) in [
        ("dev-libs/A-1", "x86", ""),
        ("dev-libs/A-2", "~x86", ""),
        ("dev-libs/B-1", "x86", "dev-libs/A"),
        ("dev-libs/C-1", "x86", ">=dev-libs/A-2"),
        ("dev-libs/D-1", "x86", "dev-libs/A"),
    ] {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let name = cp.rsplit_once('/').unwrap().1;
        write(
            &repo.join(cp).join(format!("{name}-{version}.ebuild")),
            &format!("EAPI=\"0\"\nSLOT=\"0\"\nKEYWORDS=\"{keywords}\"\nDEPEND=\"{depend}\"\n"),
        );
    }
    let broken = root.join("var/db/pkg/dev-libs/broken-1");
    write(&broken.join("repository"), "test_repo\n");
    write(&broken.join("SLOT"), "0\n");
    write(&broken.join("KEYWORDS"), "~x86\n");
    write(
        &broken.join("RDEPEND"),
        "dev-libs/A dev-libs/initially-unsatisfied\n",
    );
    write(
        &root.join("var/lib/portage/world"),
        "dev-libs/A\ndev-libs/B\ndev-libs/C\ndev-libs/D\ndev-libs/broken\n",
    );
}

#[test]
fn a_run_that_only_needs_autounmask_changes_ends_backtracking() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());
    let session = Session::load(dir.path(), dir.path()).unwrap();
    for args in [
        // `_success_without_autounmask` stops the second run.
        &[
            "--autounmask=y",
            "--autounmask-backtrack=y",
            "--complete-graph",
            "--deep=1",
            "@world",
        ][..],
        // The autounmask branch stops it the same way without
        // --autounmask-backtrack=y.
        &[
            "--autounmask=y",
            "--autounmask-backtrack=n",
            "--complete-graph",
            "--deep=1",
            "@world",
        ][..],
    ] {
        let outcome = session.resolve(&EmergeRequest::parse(args.iter().copied()).unwrap());
        assert!(outcome.error.is_some(), "{args:?}");
        assert_eq!(
            outcome.mergelist,
            [
                "dev-libs/A-2",
                "dev-libs/B-1",
                "dev-libs/C-1",
                "dev-libs/D-1"
            ],
            "{args:?}"
        );
        assert_eq!(outcome.unstable_keywords, ["dev-libs/A-2"], "{args:?}");
    }
}
