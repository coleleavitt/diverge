//! `emerge --pretend --tree`: the merge list as a dependency tree.
//!
//! Portage `_emerge/depgraph.py` `_tree_display` reverses the merge list,
//! shows each entry one column deeper than the previous entry it is a
//! child of (in a copy of the digraph where each uninstall task hangs under
//! the blockers it solves, and each blocker under its parent packages), and
//! otherwise first shows a chain of its parents (`add_parents`, stopping at
//! the argument packages in `_set_nodes`) as unordered "nomerge" entries.
//! `_prune_tree_display` then drops what leads to no merge, and
//! `resolver/output.py` `Display` puts `" " * depth` after the bracket
//! column.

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
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

fn add_installed(root: &Path, cat_pkg_ver: &str, rdepend: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("repository"), "gentoo\n");
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
}

/// The merge list lines: after the resolution timing, up to the first
/// blank line.
fn merge_list(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    let (stdout, _) = session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    assert!(
        stdout.starts_with("\nThese are the packages that would be merged, in reverse order:\n"),
        "{stdout}"
    );
    let list = stdout.split_once("/20).\n\n").unwrap().1;
    list.split("\n\n").next().unwrap().to_string()
}

/// `_tree_display`: each entry sits under the previous entry it is a child
/// of in the reversed merge list.
#[test]
fn tree_nests_each_dependency_under_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "sci-misc/head-1", "sci-libs/link sci-libs/core");
    add_ebuild(dir.path(), "sci-libs/link-1", "sci-libs/core");
    add_ebuild(dir.path(), "sci-libs/core-1", "");

    assert_eq!(
        merge_list(dir.path(), &["-pt", "sci-misc/head"]),
        "[ebuild  N     ] sci-misc/head-1 \n\
         [ebuild  N     ]  sci-libs/link-1 \n\
         [ebuild  N     ]   sci-libs/core-1 \n"
    );
}

/// `_tree_display`'s `add_parents`: an update whose parents are installed
/// packages is shown under them, as unordered "nomerge" entries, up to the
/// package the @world argument selected (`_set_nodes`).
#[test]
fn tree_shows_installed_parents_as_nomerge() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "sci-misc/host-1", "sci-libs/link");
    add_ebuild(dir.path(), "sci-libs/link-1", "sci-libs/core");
    add_ebuild(dir.path(), "sci-libs/core-1", "");
    add_ebuild(dir.path(), "sci-libs/core-2", "sci-libs/extra");
    add_ebuild(dir.path(), "sci-libs/extra-1", "");
    add_installed(dir.path(), "sci-misc/host-1", "sci-libs/link");
    add_installed(dir.path(), "sci-libs/link-1", "sci-libs/core");
    add_installed(dir.path(), "sci-libs/core-1", "");
    write(&dir.path().join("var/lib/portage/world"), "sci-misc/host\n");

    assert_eq!(
        merge_list(dir.path(), &["-ptuD", "@world"]),
        "[nomerge       ] sci-misc/host-1 \n\
         [nomerge       ]  sci-libs/link-1 \n\
         [ebuild     U  ]   sci-libs/core-2 [1]\n\
         [ebuild  N     ]    sci-libs/extra-1 \n"
    );
}

/// `_tree_display` hangs an uninstall task under the blocker it solves and
/// the blocker under the package that holds it; the blocker comes first in
/// the reversed list, so `add_parents` shows that package unordered first.
#[test]
fn tree_shows_blocker_and_uninstall_under_the_blocking_package() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "sci-misc/head-1",
        "sci-libs/extra !sci-libs/stale",
    );
    add_ebuild(dir.path(), "sci-libs/extra-1", "");
    add_installed(dir.path(), "sci-libs/stale-1", "");

    assert_eq!(
        merge_list(dir.path(), &["-pvt", "sci-misc/head"]),
        "[nomerge       ] sci-misc/head-1::gentoo \n\
         [blocks b      ]  sci-libs/stale (\"sci-libs/stale\" is soft blocking sci-misc/head-1)\n\
         [uninstall     ]   sci-libs/stale-1::gentoo \n\
         [ebuild  N     ] sci-misc/head-1::gentoo  0 KiB\n\
         [ebuild  N     ]  sci-libs/extra-1::gentoo  0 KiB"
    );
}

/// --unordered-display (output_helpers.py:400-403, `_unordered_tree_display`
/// :410-431): the graph walked depth-first from its root nodes, each node
/// once, every entry ordered; `_prune_tree_display` then drops the
/// installed (nomerge) entry, which is no merge and leads to none. The
/// header has no ", in reverse order".
#[test]
fn unordered_display_walks_the_graph_from_its_roots() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "app-misc/mid app-misc/leaf2");
    add_ebuild(dir.path(), "app-misc/mid-1", "app-misc/leaf");
    add_ebuild(dir.path(), "app-misc/leaf-1", "");
    add_ebuild(dir.path(), "app-misc/leaf2-1", "app-misc/leaf");
    add_installed(dir.path(), "app-misc/mid-1", "app-misc/leaf");
    let session = Session::load(dir.path(), dir.path()).unwrap();

    let (stdout, _) = session.pretend_streams(
        &EmergeRequest::parse(["-pt", "--unordered-display", "app-misc/top"]).unwrap(),
    );

    assert!(
        stdout.starts_with("\nThese are the packages that would be merged:\n"),
        "{stdout}"
    );
    let list = stdout.split_once("/20).\n\n").unwrap().1;
    assert_eq!(
        list.split("\n\n").next().unwrap(),
        "[ebuild  N     ] app-misc/top-1 \n\
         [ebuild  N     ]  app-misc/leaf2-1 \n\
         [ebuild  N     ]   app-misc/leaf-1 \n"
    );
}

/// run_action refuses --tree with --columns (actions.py:4166-4168), so the
/// columns layout never shows a tree.
#[test]
fn tree_with_columns_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "");
    let session = Session::load(dir.path(), dir.path()).unwrap();

    let (stdout, _, status) = session.dispatch_streams_status(
        &EmergeRequest::parse(["-pt", "--columns", "app-misc/top"]).unwrap(),
    );

    assert_eq!(status, Some(1));
    assert_eq!(
        stdout,
        "emerge: can't specify both of \"--tree\" and \"--columns\".\n"
    );
}
