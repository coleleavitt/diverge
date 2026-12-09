//! `emerge --pretend` merge lists where an installed package a blocker
//! matches is replaced by a merge in its own slot.
//!
//! Portage `_emerge/depgraph.py` `_validate_blockers` (:9193-9289) gives the
//! blocked installed package an uninstall task even when a new version in
//! its slot is in the graph. `_serialize_tasks` takes that task out of the
//! graph when it selects the merge in the same slot (:10344-10377). When the
//! task had been scheduled to break a deadlock (:10215-10258, which also
//! makes the merges in its slot wait for it), the solved blocker is listed
//! right after that merge (:10381-10388) and no `[uninstall]` entry appears.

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

fn base(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("var/db/repos/gentoo/profiles/repo_name"),
        "gentoo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

fn add_installed(root: &Path, cat_pkg_ver: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "8\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("repository"), "gentoo\n");
}

/// The merge list lines: after the resolution timing, up to the first
/// blank line.
fn merge_list(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    let (stdout, _) = session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    let list = stdout.split_once("/20).\n\n").unwrap().1;
    list.split("\n\n").next().unwrap().to_string()
}

/// app-misc/A-2 blocks the installed B-1 and B-2 needs A-2 first, so no
/// node is a leaf until the uninstall of B-1 is scheduled; B-2 then waits
/// for it too, and merging B-2 replaces the uninstall: the solved blocker
/// follows B-2 (depgraph.py:10240-10252, :10344-10388).
#[test]
fn scheduled_uninstall_replaced_by_its_slot_merge_lists_the_solved_blocker() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/A-2", "!<app-misc/B-2");
    add_ebuild(dir.path(), "app-misc/B-2", "=app-misc/A-2");
    add_installed(dir.path(), "app-misc/A-1");
    add_installed(dir.path(), "app-misc/B-1");

    assert_eq!(
        merge_list(dir.path(), &["-p", "app-misc/A", "app-misc/B"]),
        "[ebuild     U  ] app-misc/A-2 [1]\n\
         [ebuild     U  ] app-misc/B-2 [1]\n\
         [blocks b      ] <app-misc/B-2 (\"<app-misc/B-2\" is soft blocking app-misc/A-2)\n"
    );
}

/// --tree (output_helpers.py `_tree_display`): the uninstall did not run,
/// so "display Blocker -> Upgrade edges" hangs B-2 under the solved
/// blocker, which hangs under A-2 (:389-398).
#[test]
fn tree_shows_the_replacing_merge_under_its_solved_blocker() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/A-2", "!<app-misc/B-2");
    add_ebuild(dir.path(), "app-misc/B-2", "=app-misc/A-2");
    add_installed(dir.path(), "app-misc/A-1");
    add_installed(dir.path(), "app-misc/B-1");

    assert_eq!(
        merge_list(dir.path(), &["-pt", "app-misc/A", "app-misc/B"]),
        "[nomerge       ] app-misc/A-2 [1]\n\
         [blocks b      ]  <app-misc/B-2 (\"<app-misc/B-2\" is soft blocking app-misc/A-2)\n\
         [ebuild     U  ]   app-misc/B-2 [1]\n\
         [ebuild     U  ]    app-misc/A-2 [1]\n"
    );
}

/// Without the dependency, B-2 is a leaf and A-2 waits for the pending
/// uninstall of B-1: merging B-2 first takes the task out of the graph
/// unscheduled (depgraph.py:10344-10377), so nothing is listed for it.
#[test]
fn pending_uninstall_replaced_by_its_slot_merge_lists_nothing() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/A-2", "!<app-misc/B-2");
    add_ebuild(dir.path(), "app-misc/B-2", "");
    add_installed(dir.path(), "app-misc/A-1");
    add_installed(dir.path(), "app-misc/B-1");

    assert_eq!(
        merge_list(dir.path(), &["-p", "app-misc/A", "app-misc/B"]),
        "[ebuild     U  ] app-misc/B-2 [1]\n\
         [ebuild     U  ] app-misc/A-2 [1]\n"
    );
}
