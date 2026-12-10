//! `_pkg_use_enabled` records an autounmask USE change and sets
//! `_need_restart` when `want_restart_for_use_change` holds
//! (`_emerge/depgraph.py`:7747-7787, :7823-7824): the package is in the
//! graph and the change breaks a parent atom's USE dep. Then:
//! - `_select_pkg_highest_available` returns `(None, None)` for the atom
//!   whose selection recorded it (:7553-7581), so `_minimize_children`
//!   yields that atom without a child (:4783-4785) and `_add_dep` selects
//!   again, now matching the package with the change: the (parent, atom)
//!   pair is recorded on that package, which the merge list shows with the
//!   change (`USE="-x"`);
//! - the run does not succeed, so `need_config_change` reaches its
//!   autounmask branch (:11865-11883) instead of `_success_without_autounmask`
//!   (:11843-11847) and `_display_autounmask` prints the "backtracking has
//!   terminated early" note (:11249-11258).
//!
//! Without the restart (the change recorded before p2's `foo[x]` joined
//! the graph) autounmask breakage reruns without autounmask (:12441-12459).
//! Each expected text is emerge's own, at the same tree path.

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

/// EAPI 7 ebuilds (cpv, SLOT, IUSE, RDEPEND) in test_repo, ARCH=x86, and
/// `dev-libs/foo:2 x` in package.use.
fn tree(root: &Path, ebuilds: &[(&str, &str, &str, &str)]) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\n",
    );
    write(&root.join("etc/portage/package.use"), "dev-libs/foo:2 x\n");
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
    for (cpv, slot, iuse, rdepend) in ebuilds {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let name = cp.rsplit_once('/').unwrap().1;
        write(
            &repo.join(cp).join(format!("{name}-{version}.ebuild")),
            &format!(
                "EAPI=\"7\"\nSLOT=\"{slot}\"\nIUSE=\"{iuse}\"\nKEYWORDS=\"x86\"\nRDEPEND=\"{rdepend}\"\n"
            ),
        );
    }
    write(&root.join("var/lib/portage/world"), "");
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
}

impl Drop for FixedRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn streams(key: &str, ebuilds: &[(&str, &str, &str, &str)], args: &[&str]) -> (String, String) {
    let dir = FixedRoot::new(key);
    tree(&dir.0, ebuilds);
    let session = Session::load(&dir.0, &dir.0).unwrap();
    let (stdout, stderr) =
        session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    let start = stdout.find("took ").unwrap();
    let rest = &stdout[start + 5..];
    let end = rest.find(" s ").unwrap();
    (
        format!("{}took ?{}", &stdout[..start], &rest[end..]),
        stderr,
    )
}

/// p2's `foo[x]` adds foo-2 first (the arguments are popped last in,
/// first out); p1's `foo[-x]` then records `-x` on foo-2, which breaks
/// p2's atom: the run restarts, so the note is printed.
#[test]
fn a_restarting_use_change_stops_with_the_note_and_moves_the_pair() {
    let (stdout, stderr) = streams(
        "0751bd9d62e4f71b",
        &[
            ("dev-libs/foo-1", "1", "x", ""),
            ("dev-libs/foo-2", "2", "x", ""),
            ("app-misc/p1-1", "0", "", "dev-libs/foo:1 dev-libs/foo[-x]"),
            ("app-misc/p2-1", "0", "", "dev-libs/foo[x]"),
        ],
        &["-p", "app-misc/p1", "app-misc/p2"],
    );
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 0/20).

[ebuild  N     ] dev-libs/foo-2  USE="-x" 
[ebuild  N     ] dev-libs/foo-1  USE="-x" 
[ebuild  N     ] app-misc/p1-1 
[ebuild  N     ] app-misc/p2-1 
"#
    );
    assert_eq!(
        stderr,
        r#"
The following USE changes are necessary to proceed:
 (see "package.use" in the portage(5) man page for more details)
# required by app-misc/p1-1::test_repo
# required by app-misc/p1 (argument)
>=dev-libs/foo-2 -x

 * In order to avoid wasting time, backtracking has terminated early
 * due to the above autounmask change(s). The --autounmask-backtrack=y
 * option can be used to force further backtracking, but there is no
 * guarantee that it will produce a solution.
"#
    );
}

/// The same with a blocker on dev-libs/foo: the blocked merge list shows
/// foo-2 with the change, and the blocker report lists p1's `foo[-x]`
/// under foo-2, the package `_add_dep` selected after the restart flag was
/// set, not under foo-1.
#[test]
fn a_blocked_run_shows_the_change_and_the_pair_on_the_changed_package() {
    let (stdout, stderr) = streams(
        "3b2366b87f1af8a0",
        &[
            ("dev-libs/foo-1", "1", "x", ""),
            ("dev-libs/foo-2", "2", "x", ""),
            ("app-misc/p1-1", "0", "", "dev-libs/foo:1 dev-libs/foo[-x]"),
            ("app-misc/p2-1", "0", "", "dev-libs/foo[x]"),
            ("app-misc/blk-1", "0", "", "!dev-libs/foo"),
        ],
        &["-p", "app-misc/p1", "app-misc/p2", "app-misc/blk"],
    );
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 0/20).

[ebuild  N     ] dev-libs/foo-2  USE="-x" 
[ebuild  N     ] dev-libs/foo-1  USE="-x" 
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
    dev-libs/foo[x] required by (app-misc/p2-1:0/0::test_repo, ebuild scheduled for merge) USE=""
    dev-libs/foo[-x] required by (app-misc/p1-1:0/0::test_repo, ebuild scheduled for merge) USE=""

  (app-misc/blk-1:0/0::test_repo, ebuild scheduled for merge) pulled in by
    app-misc/blk


For more information about Blocked Packages, please refer to the following
section of the Gentoo Linux x86 Handbook (architecture is irrelevant):

https://wiki.gentoo.org/wiki/Handbook:X86/Working/Portage#Blocked_packages


The following USE changes are necessary to proceed:
 (see "package.use" in the portage(5) man page for more details)
# required by app-misc/p1-1::test_repo
# required by app-misc/p1 (argument)
>=dev-libs/foo-2 -x

 * In order to avoid wasting time, backtracking has terminated early
 * due to the above autounmask change(s). The --autounmask-backtrack=y
 * option can be used to force further backtracking, but there is no
 * guarantee that it will produce a solution.
"#
    );
}

/// p1 first: `-x` is recorded on foo-2 before p2's `foo[x]` reaches it, so
/// no restart; p2's atom then fails only on the change, and autounmask
/// breakage reruns without autounmask.
#[test]
fn a_change_recorded_before_the_breaking_atom_does_not_restart() {
    let (stdout, stderr) = streams(
        "565e4cb775c3eaea",
        &[
            ("dev-libs/foo-1", "1", "x", ""),
            ("dev-libs/foo-2", "2", "x", ""),
            ("app-misc/p1-1", "0", "", "dev-libs/foo:1 dev-libs/foo[-x]"),
            ("app-misc/p2-1", "0", "", "dev-libs/foo[x]"),
        ],
        &["-p", "app-misc/p2", "app-misc/p1"],
    );
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 0/20).

"#
    );
    assert_eq!(
        stderr,
        r#"
emerge: there are no ebuilds built with USE flags to satisfy "dev-libs/foo[-x]".
!!! One of the following packages is required to complete your request:
- dev-libs/foo-2::test_repo (Change USE: -x)
(dependency required by "app-misc/p1-1::test_repo" [ebuild])
(dependency required by "app-misc/p1" [argument])
"#
    );
}
