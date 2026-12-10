//! `_show_unsatisfied_blockers` (`_emerge/depgraph.py`:10652-10766) lists
//! every package of `_blocked_pkgs.child_nodes(blocker)` and
//! `_blocker_parents.parent_nodes(blocker)` with its `_parent_atoms`
//! (`_parent_atoms.get(pkg)`, :10687), the (parent, atom) pairs `_add_pkg`
//! recorded against the package each atom selected (`_add_parent_atom`,
//! :4151-4156). `_validate_blockers` adds every installed package
//! (`blocked_initial`, :9196-9214) and every graph package
//! (`blocked_final`, :9224-9240) the blocker matches to `_blocked_pkgs`,
//! and `_add_pkg` adds the `_iter_atoms_for_pkg` argument pairs on every
//! call (:3789-3793). Each expected text is emerge's own for the same tree,
//! run at the same path (`Package._hash_key` holds EROOT, and these are
//! Python sets).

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

/// A test_repo tree like ResolverPlayground's (ARCH=x86): EAPI 7 ebuilds
/// with the given SLOT and RDEPEND, installed packages with their SLOT, and
/// the world file.
fn tree(root: &Path, ebuilds: &[(&str, &str, &str)], installed: &[(&str, &str)], world: &[&str]) {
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
    for (cpv, slot, rdepend) in ebuilds {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let name = cp.rsplit_once('/').unwrap().1;
        write(
            &repo.join(cp).join(format!("{name}-{version}.ebuild")),
            &format!("EAPI=\"7\"\nSLOT=\"{slot}\"\nKEYWORDS=\"x86\"\nRDEPEND=\"{rdepend}\"\n"),
        );
    }
    for (cpv, slot) in installed {
        let dir = root.join("var/db/pkg").join(cpv);
        write(&dir.join("repository"), "test_repo\n");
        write(&dir.join("EAPI"), "7\n");
        write(&dir.join("SLOT"), &format!("{slot}\n"));
        write(&dir.join("KEYWORDS"), "x86\n");
        write(&dir.join("USE"), "\n");
    }
    write(
        &root.join("var/lib/portage/world"),
        &world
            .iter()
            .map(|atom| format!("{atom}\n"))
            .collect::<String>(),
    );
}

/// The tree path theseus gave the same case (`case_root` in
/// theseus/legacy/portage_adapter.py). Removed on drop.
struct FixedRoot(std::path::PathBuf);

impl FixedRoot {
    fn new(key: &str) -> Self {
        let root = std::env::temp_dir().join("theseus-trees").join(key);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for FixedRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn streams(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr) =
        session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    let stdout = match stdout.find("took ") {
        Some(start) => {
            let rest = &stdout[start + 5..];
            let end = rest.find(" s ").unwrap();
            format!("{}took ?{}", &stdout[..start], &rest[end..])
        }
        None => stdout,
    };
    (stdout, stderr)
}

/// A blocker between merges matches two slots of dev-libs/foo, and both
/// are in `blocked_final`, so both are listed. Each lists only the parent
/// whose atom selected it: p2's plain `dev-libs/foo` selected foo-2, so it
/// is not shown under foo-1 although the atom matches foo-1 too.
#[test]
fn every_blocked_slot_lists_only_the_parent_that_selected_it() {
    let dir = FixedRoot::new("a63a4257630a56b9");
    tree(
        dir.path(),
        &[
            ("dev-libs/foo-1", "1", ""),
            ("dev-libs/foo-2", "2", ""),
            ("app-misc/p1-1", "0", "dev-libs/foo:1"),
            ("app-misc/p2-1", "0", "dev-libs/foo"),
            ("app-misc/blk-1", "0", "!dev-libs/foo"),
        ],
        &[],
        &[],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "app-misc/p1", "app-misc/p2", "app-misc/blk"],
    );
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 0/20).

[ebuild  N     ] dev-libs/foo-2 
[ebuild  N     ] dev-libs/foo-1 
[ebuild  N     ] app-misc/blk-1 
[ebuild  N     ] app-misc/p1-1 
[ebuild  N     ] app-misc/p2-1 
[blocks B      ] dev-libs/foo ("dev-libs/foo" is soft blocking app-misc/blk-1)
"#
    );
    assert_eq!(
        stderr,
        r#"
 * Error: The above package list contains packages which cannot be
 * installed at the same time on the same system.

  (dev-libs/foo-1:1/1::test_repo, ebuild scheduled for merge) pulled in by
    dev-libs/foo:1 required by (app-misc/p1-1:0/0::test_repo, ebuild scheduled for merge) USE=""

  (dev-libs/foo-2:2/2::test_repo, ebuild scheduled for merge) pulled in by
    dev-libs/foo required by (app-misc/p2-1:0/0::test_repo, ebuild scheduled for merge) USE=""

  (app-misc/blk-1:0/0::test_repo, ebuild scheduled for merge) pulled in by
    app-misc/blk


For more information about Blocked Packages, please refer to the following
section of the Gentoo Linux x86 Handbook (architecture is irrelevant):

https://wiki.gentoo.org/wiki/Handbook:X86/Working/Portage#Blocked_packages

"#
    );
}

/// An installed package that satisfied p3's `dev-libs/bar:1` (nothing is
/// merged into its slot) is in `blocked_initial`, so it is listed with the
/// parent that selected it, next to the merge of the other slot.
#[test]
fn an_installed_package_the_blocker_matches_keeps_its_parent() {
    let dir = FixedRoot::new("915e3b8dbaa87f28");
    tree(
        dir.path(),
        &[
            ("dev-libs/bar-1", "1", ""),
            ("dev-libs/bar-2", "2", ""),
            ("app-misc/p3-1", "0", "dev-libs/bar:1"),
            ("app-misc/blk-1", "0", "!dev-libs/bar"),
        ],
        &[("dev-libs/bar-1", "1")],
        &[],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "app-misc/p3", "dev-libs/bar:2", "app-misc/blk"],
    );
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 0/20).

[ebuild  NS    ] dev-libs/bar-2 [1]
[ebuild  N     ] app-misc/blk-1 
[ebuild  N     ] app-misc/p3-1 
[blocks B      ] dev-libs/bar ("dev-libs/bar" is soft blocking app-misc/blk-1)
"#
    );
    assert_eq!(
        stderr,
        r#"
 * Error: The above package list contains packages which cannot be
 * installed at the same time on the same system.

  (dev-libs/bar-1:1/1::test_repo, installed) pulled in by
    dev-libs/bar:1 required by (app-misc/p3-1:0/0::test_repo, ebuild scheduled for merge) USE=""

  (dev-libs/bar-2:2/2::test_repo, ebuild scheduled for merge) pulled in by
    dev-libs/bar:2

  (app-misc/blk-1:0/0::test_repo, ebuild scheduled for merge) pulled in by
    app-misc/blk


For more information about Blocked Packages, please refer to the following
section of the Gentoo Linux x86 Handbook (architecture is irrelevant):

https://wiki.gentoo.org/wiki/Handbook:X86/Working/Portage#Blocked_packages

"#
    );
}

/// dev-libs/blk is an atom argument and a @world member: `_add_pkg`
/// records the `_iter_atoms_for_pkg` pairs of both arguments, the AtomArg
/// (shown as the bare atom) and the SetArg of @selected, besides w-1's
/// dependency.
#[test]
fn an_atom_argument_and_a_set_argument_are_both_parents() {
    let dir = FixedRoot::new("920b3b49e92165c6");
    tree(
        dir.path(),
        &[
            ("dev-libs/foo-1", "0", ""),
            ("app-misc/blk-1", "0", "!dev-libs/foo"),
            ("app-misc/w-1", "0", "app-misc/blk"),
        ],
        &[],
        &["app-misc/blk", "app-misc/w"],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "app-misc/blk", "@world", "dev-libs/foo"],
    );
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 0/20).

[ebuild  N     ] app-misc/blk-1 
[ebuild  N     ] dev-libs/foo-1 
[ebuild  N     ] app-misc/w-1 
[blocks B      ] dev-libs/foo ("dev-libs/foo" is soft blocking app-misc/blk-1)
"#
    );
    assert_eq!(
        stderr,
        r#"
 * Error: The above package list contains packages which cannot be
 * installed at the same time on the same system.

  (dev-libs/foo-1:0/0::test_repo, ebuild scheduled for merge) pulled in by
    dev-libs/foo

  (app-misc/blk-1:0/0::test_repo, ebuild scheduled for merge) pulled in by
    app-misc/blk
    app-misc/blk required by (app-misc/w-1:0/0::test_repo, ebuild scheduled for merge) USE=""
    app-misc/blk required by @selected 


For more information about Blocked Packages, please refer to the following
section of the Gentoo Linux x86 Handbook (architecture is irrelevant):

https://wiki.gentoo.org/wiki/Handbook:X86/Working/Portage#Blocked_packages

"#
    );
}
