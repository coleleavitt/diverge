//! `_show_missed_update_slot_conflicts` (Portage `_emerge/depgraph.py:1665-1725`)
//! for the updates `_get_missed_updates` (:1544-1579) finds in
//! `_conflict_missed_update`, which `_solve_non_slot_operator_slot_conflicts`
//! records for the conflict packages it removes (:2102-2121), and in
//! `runtime_pkg_mask` "slot conflict" masks (`Backtracker._feedback_slot_conflict`).
//! Expected outputs are emerge 3.0.83's on the same trees.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

/// A directory at the path the parity harness gives a case's tree
/// (`/tmp/theseus-trees/<sha256 of the case>[:16]`). The
/// `_conflict_missed_update` set iterates in hash order, and
/// `Package._hash_key` holds EROOT, so a report with several parents is
/// pinned at the path emerge ran it at. Removed on drop.
struct FixedRoot(std::path::PathBuf);

impl FixedRoot {
    fn new(key: &str) -> Self {
        let root = std::env::temp_dir().join("theseus-trees").join(key);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}

impl Drop for FixedRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A tree whose only repository is `test_repo`; `ebuilds` are
/// `(cpv, SLOT, IUSE, RDEPEND)`.
fn tree(root: &Path, ebuilds: &[(&str, &str, &str, &str)]) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("var/db/repos/test_repo/profiles/repo_name"),
        "test_repo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[test_repo]\nlocation = {}\n",
            root.join("var/db/repos/test_repo").display()
        ),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    for (cpv, slot, iuse, rdepend) in ebuilds {
        let (cp, version) = diverge::version::split_cpv(cpv);
        let version = version.unwrap();
        let name = cp.rsplit_once('/').unwrap().1;
        write(
            &root
                .join("var/db/repos/test_repo")
                .join(&cp)
                .join(format!("{name}-{version}.ebuild")),
            &format!(
                "EAPI=\"8\"\nSLOT=\"{slot}\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
            ),
        );
    }
}

/// The pretend stderr with the tree's path as `${ROOT}`, and whether the
/// resolution failed. The tree is ROOT, so each slot atom gets
/// `f" for {pkg.root}"` (`if pkg.root_config.settings["ROOT"] != "/"`).
fn pretend_stderr(root: &Path, args: &[&str]) -> (String, bool) {
    let session = Session::load(root, root).unwrap();
    let request = EmergeRequest::parse(args.iter().copied()).unwrap();
    let (_, stderr) = session.pretend_streams(&request);
    let root = format!("{}/", root.display());
    (
        stderr.replace(&root, "${ROOT}/"),
        session.resolve(&request).error.is_some(),
    )
}

/// app-misc/a pulls dev-ml/cmd-2.1.0 before app-misc/b's `<dev-ml/cmd-2.0.0`
/// pulls 1.3.0: `_solve_non_slot_operator_slot_conflicts` keeps 1.3.0, which
/// only it matches, removes 2.1.0, and records b's atom as the missed
/// update's conflict.
#[test]
fn an_in_run_solved_conflict_reports_the_removed_update() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            ("app-misc/top-1", "0", "", "app-misc/b app-misc/a"),
            ("app-misc/a-1", "0", "", "dev-ml/cmd"),
            ("app-misc/b-1", "0", "", "<dev-ml/cmd-2.0.0:="),
            ("dev-ml/cmd-1.3.0", "0/1.3.0", "", ""),
            ("dev-ml/cmd-2.1.0", "0/2.1.0", "", ""),
        ],
    );
    let (stderr, failed) = pretend_stderr(dir.path(), &["-p", "app-misc/top"]);
    assert!(!failed);
    assert_eq!(
        stderr,
        "\nWARNING: One or more updates/rebuilds have been skipped due to a dependency conflict:\n\
         \n\
         dev-ml/cmd:0 for ${ROOT}/\n\
         \n  \
         (dev-ml/cmd-2.1.0:0/2.1.0::test_repo, ebuild scheduled for merge) USE=\"\" conflicts with\n    \
         <dev-ml/cmd-2.0.0:= required by (app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    \
         ^           ^^^^^  \n\
         \n"
    );
}

/// Every parent of the kept package whose atom misses the removed one is
/// listed, in the order the `(parent, atom)` set iterates; the marker
/// covers the operator and version.
#[test]
fn every_parent_atom_the_removed_package_misses_is_listed() {
    let root = FixedRoot::new("eb91aed61efa2fea");
    tree(
        &root.0,
        &[
            (
                "app-misc/top-1",
                "0",
                "",
                "app-misc/b app-misc/c app-misc/a",
            ),
            ("app-misc/a-1", "0", "", "dev-ml/cmd"),
            ("app-misc/b-1", "0", "", "<dev-ml/cmd-2"),
            ("app-misc/c-1", "0", "", "~dev-ml/cmd-1.3.0"),
            ("dev-ml/cmd-1.3.0", "0", "", ""),
            ("dev-ml/cmd-2.1.0", "0", "", ""),
        ],
    );
    let (stderr, _) = pretend_stderr(&root.0, &["-pv", "app-misc/top"]);
    assert_eq!(
        stderr,
        "\nWARNING: One or more updates/rebuilds have been skipped due to a dependency conflict:\n\
         \n\
         dev-ml/cmd:0 for ${ROOT}/\n\
         \n  \
         (dev-ml/cmd-2.1.0:0/0::test_repo, ebuild scheduled for merge) USE=\"\" conflicts with\n    \
         ~dev-ml/cmd-1.3.0 required by (app-misc/c-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    \
         ^           ^^^^^\n    \
         <dev-ml/cmd-2 required by (app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    \
         ^           ^\n\
         \n"
    );
}

/// `format_unmatched_atom` marks a slot/sub-slot the removed package does
/// not have.
#[test]
fn a_sub_slot_mismatch_marks_the_slot_part() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            ("app-misc/top-1", "0", "", "app-misc/b app-misc/a"),
            ("app-misc/a-1", "0", "", "dev-ml/cmd"),
            ("app-misc/b-1", "0", "", "dev-ml/cmd:0/1"),
            ("dev-ml/cmd-1.3.0", "0/1", "", ""),
            ("dev-ml/cmd-2.1.0", "0/2", "", ""),
        ],
    );
    let (stderr, _) = pretend_stderr(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(
        stderr,
        "\nWARNING: One or more updates/rebuilds have been skipped due to a dependency conflict:\n\
         \n\
         dev-ml/cmd:0 for ${ROOT}/\n\
         \n  \
         (dev-ml/cmd-2.1.0:0/2::test_repo, ebuild scheduled for merge) USE=\"\" conflicts with\n    \
         dev-ml/cmd:0/1 required by (app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n              \
         ^^^^\n\
         \n"
    );
}

/// `format_unmatched_atom` marks a USE flag missing from the removed
/// package's IUSE (`pkg.iuse.get_missing_iuse`).
#[test]
fn a_flag_missing_from_iuse_is_marked() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            ("app-misc/top-1", "0", "", "app-misc/b app-misc/a"),
            ("app-misc/a-1", "0", "", "dev-ml/cmd"),
            ("app-misc/b-1", "0", "", "dev-ml/cmd[foo]"),
            ("dev-ml/cmd-1.3.0", "0", "+foo", ""),
            ("dev-ml/cmd-2.1.0", "0", "", ""),
        ],
    );
    let (stderr, _) = pretend_stderr(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(
        stderr,
        "\nWARNING: One or more updates/rebuilds have been skipped due to a dependency conflict:\n\
         \n\
         dev-ml/cmd:0 for ${ROOT}/\n\
         \n  \
         (dev-ml/cmd-2.1.0:0/0::test_repo, ebuild scheduled for merge) USE=\"\" conflicts with\n    \
         dev-ml/cmd[foo] required by (app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n               \
         ^^^ \n\
         \n"
    );
}

/// `_show_missed_update` drops the "slot conflict" updates under --quiet
/// without --debug.
#[test]
fn quiet_drops_the_report() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            ("app-misc/top-1", "0", "", "app-misc/b app-misc/a"),
            ("app-misc/a-1", "0", "", "dev-ml/cmd"),
            ("app-misc/b-1", "0", "", "<dev-ml/cmd-2.0.0"),
            ("dev-ml/cmd-1.3.0", "0", "", ""),
            ("dev-ml/cmd-2.1.0", "0", "", ""),
        ],
    );
    let (stderr, _) = pretend_stderr(dir.path(), &["-pq", "app-misc/top"]);
    assert_eq!(stderr, "");
}

/// a-2's `>=dev-ml/cmd-2` and b's `<dev-ml/cmd-2` both force their package,
/// so the conflict stays; the backtracker masks 2.1.0 ("slot conflict"),
/// then a-2 ("missing dependency"). The successful run reports the first
/// as a dependency conflict and the second as an update skipped for an
/// unsatisfied dependency triggered by backtracking.
#[test]
fn a_backtracking_slot_conflict_mask_is_reported_too() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            ("app-misc/top-1", "0", "", "app-misc/b app-misc/a"),
            ("app-misc/a-1", "0", "", "dev-ml/cmd"),
            ("app-misc/a-2", "0", "", ">=dev-ml/cmd-2"),
            ("app-misc/b-1", "0", "", "<dev-ml/cmd-2"),
            ("dev-ml/cmd-1.3.0", "0", "", ""),
            ("dev-ml/cmd-2.1.0", "0", "", ""),
        ],
    );
    let (stderr, failed) = pretend_stderr(dir.path(), &["-p", "app-misc/top"]);
    assert!(!failed);
    assert_eq!(
        stderr,
        "\nWARNING: One or more updates/rebuilds have been skipped due to a dependency conflict:\n\
         \n\
         dev-ml/cmd:0 for ${ROOT}/\n\
         \n  \
         (dev-ml/cmd-2.1.0:0/0::test_repo, ebuild scheduled for merge) USE=\"\" conflicts with\n    \
         <dev-ml/cmd-2 required by (app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    \
         ^           ^\n\
         \n\
         \n\
         !!! The following update(s) have been skipped due to unsatisfied dependencies\n\
         !!! triggered by backtracking:\n\
         \n\
         app-misc/a:0 for ${ROOT}/\n"
    );
}
