//! `_complete_graph`'s pass over `_unsatisfied_deps` (Portage
//! `_emerge/depgraph.py:8797-8837`).
//!
//! In complete mode (`complete_if_new_use` / `complete_if_new_ver` /
//! `rebuild_if_new_slot`, all "y" by default, turn it on when a merge
//! changes an installed package), `_select_pkg_from_graph` picks the
//! dependencies of the installed "world" packages from the graph. A
//! dependency nothing in the graph satisfies is appended to
//! `_unsatisfied_deps` (`_add_dep(..., allow_unsatisfied=True)`); when the
//! vdb still has a match ("An scheduled installation broke a deep
//! dependency"), `_add_pkg` puts that installed package in the graph next to
//! the package replacing it, and `_resolve` reports the slot conflict.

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
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, iuse: &str, rdepend: &str) {
    add_slotted_ebuild(root, cat_pkg_ver, "0", iuse, rdepend);
}

fn add_slotted_ebuild(root: &Path, cat_pkg_ver: &str, slot: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = diverge::version::split_cpv(cat_pkg_ver);
    let ver = ver.unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(&cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"8\"\nSLOT=\"{slot}\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn add_installed(root: &Path, cat_pkg_ver: &str, iuse: &str, use_flags: &str, rdepend: &str) {
    add_slotted_installed(root, cat_pkg_ver, "0", iuse, use_flags, rdepend);
}

fn add_slotted_installed(
    root: &Path,
    cat_pkg_ver: &str,
    slot: &str,
    iuse: &str,
    use_flags: &str,
    rdepend: &str,
) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), &format!("{slot}\n"));
    write(&pkg.join("EAPI"), "8\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("repository"), "gentoo\n");
    write(&pkg.join("IUSE"), &format!("{iuse}\n"));
    write(&pkg.join("USE"), &format!("{use_flags}\n"));
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
}

/// The reinstall of dev-libs/smtp drops USE=a, which the installed world
/// package app-misc/ruby requires.
fn use_change_tree(root: &Path) {
    base(root);
    add_ebuild(root, "dev-libs/smtp-1", "a", "");
    add_ebuild(root, "app-misc/ruby-1", "", "dev-libs/smtp[a]");
    add_installed(root, "dev-libs/smtp-1", "a", "a", "");
    add_installed(root, "app-misc/ruby-1", "", "", "dev-libs/smtp[a]");
    write(&root.join("var/lib/portage/world"), "app-misc/ruby\n");
}

/// The pretend streams, and whether the resolution failed.
fn pretend(root: &Path, args: &[&str]) -> (String, String, bool) {
    let session = Session::load(root, root).unwrap();
    let request = EmergeRequest::parse(args.iter().copied()).unwrap();
    let (stdout, stderr) = session.pretend_streams(&request);
    (stdout, stderr, session.resolve(&request).error.is_some())
}

/// `complete_if_new_use`: the USE change turns complete mode on, the world
/// package's `dev-libs/smtp[a]` finds nothing in the graph, and the
/// installed dev-libs/smtp-1 joins it: emerge exits 1 on the slot conflict
/// between the reinstall and the installed instance (checked against
/// emerge 3.0.83).
#[test]
fn a_broken_world_dependency_pulls_in_the_installed_package_as_a_slot_conflict() {
    let dir = tempfile::tempdir().unwrap();
    use_change_tree(dir.path());

    let (stdout, stderr, failed) = pretend(dir.path(), &["-p", "--oneshot", "dev-libs/smtp"]);
    assert!(failed);
    assert!(
        stdout.ends_with("[ebuild   R    ] dev-libs/smtp-1  USE=\"-a*\" \n"),
        "{stdout}"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n\
         !!! into the dependency graph, resulting in a slot conflict:\n\
         \n\
         dev-libs/smtp:0\n\
         \n  \
         (dev-libs/smtp-1:0/0::gentoo, ebuild scheduled for merge) USE=\"-a\" pulled in by\n    \
         dev-libs/smtp (Argument)\n\
         \n  \
         (dev-libs/smtp-1:0/0::gentoo, installed) USE=\"a\" pulled in by\n    \
         dev-libs/smtp[a] required by (app-misc/ruby-1:0/0::gentoo, installed) USE=\"\"\n                  \
         ^                                                              \n\
         \n\
         \n\
         It might be possible to solve this slot collision\n\
         by applying all of the following changes:\n   \
         - dev-libs/smtp-1 (Change USE: +a)\n\
         \n"
    );
}

/// `--complete-graph-if-new-use=n`: complete mode stays off, nothing walks
/// the world package's dependencies, and the reinstall goes through.
#[test]
fn without_complete_mode_the_broken_world_dependency_is_not_seen() {
    let dir = tempfile::tempdir().unwrap();
    use_change_tree(dir.path());

    let (stdout, stderr, failed) = pretend(
        dir.path(),
        &[
            "-p",
            "--oneshot",
            "--complete-graph-if-new-use=n",
            "dev-libs/smtp",
        ],
    );
    assert!(!failed, "{stderr}");
    assert_eq!(stderr, "");
    assert!(
        stdout.ends_with("[ebuild   R    ] dev-libs/smtp-1  USE=\"-a*\" \n"),
        "{stdout}"
    );
}

/// `if not matches: self._dynamic_config._initially_unsatisfied_deps.append(dep)`:
/// a world dependency the vdb never satisfied is not a breakage.
#[test]
fn an_initially_unsatisfied_world_dependency_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    use_change_tree(dir.path());
    add_installed(
        dir.path(),
        "app-misc/ruby-1",
        "",
        "",
        "dev-libs/smtp dev-libs/gone",
    );
    add_ebuild(
        dir.path(),
        "app-misc/ruby-1",
        "",
        "dev-libs/smtp dev-libs/gone",
    );

    let (stdout, stderr, failed) = pretend(dir.path(), &["-p", "--oneshot", "dev-libs/smtp"]);
    assert!(!failed, "{stderr}");
    assert_eq!(stderr, "");
    assert!(
        stdout.ends_with("[ebuild   R    ] dev-libs/smtp-1  USE=\"-a*\" \n"),
        "{stdout}"
    );
}

/// A directory at the path the parity harness gives a case's tree
/// (`/tmp/theseus-trees/<sha256 of the case>[:16]`): `_parent_atoms` is a
/// set iterated in hash order, and `Package._hash_key` holds EROOT, so a
/// report listing several parent atoms is pinned at the path emerge ran it
/// at. Removed on drop.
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

/// The update of dev-qt/qtbase to 6/2 breaks the world package's
/// `~dev-qt/qtbase-1` (not a slot operator atom, so no
/// `_slot_operator_update_probe`): `_add_pkg` puts the installed qtbase-1
/// in the graph next to qtbase-2, `_create_graph(allow_unsatisfied=True)`
/// walks it, and the slot conflict stays after backtracking (emerge 3.0.83:
/// backtrack 4/20, exit 1).
#[test]
fn a_broken_non_slot_operator_world_dependency_ends_on_the_slot_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    base(root);
    add_slotted_ebuild(root, "app-misc/target-1", "0", "", ">=dev-qt/qtbase-2:6");
    add_slotted_ebuild(root, "dev-qt/qtbase-1", "6/1", "", "");
    add_slotted_ebuild(root, "dev-qt/qtbase-2", "6/2", "", "");
    add_ebuild(root, "dev-libs/lib-1", "", "~dev-qt/qtbase-1");
    add_slotted_installed(root, "dev-qt/qtbase-1", "6/1", "", "", "");
    add_installed(root, "dev-libs/lib-1", "", "", "~dev-qt/qtbase-1");
    write(&root.join("var/lib/portage/world"), "dev-libs/lib\n");

    let (stdout, stderr, failed) = pretend(root, &["-p", "app-misc/target"]);
    assert!(failed);
    assert!(
        stdout.ends_with(
            "(backtrack: 4/20).\n\n[ebuild     U  ] dev-qt/qtbase-2 [1]\n[ebuild  N     ] app-misc/target-1 \n"
        ),
        "{stdout}"
    );
    assert!(
        stderr.starts_with(
            "\n!!! Multiple package instances within a single package slot have been pulled\n\
             !!! into the dependency graph, resulting in a slot conflict:\n\
             \n\
             dev-qt/qtbase:6\n\
             \n  \
             (dev-qt/qtbase-2:6/2::gentoo, ebuild scheduled for merge) USE=\"\" pulled in by\n    \
             >=dev-qt/qtbase-2:6 required by (app-misc/target-1:0/0::gentoo, ebuild scheduled for merge) USE=\"\"\n    \
             ^^              ^^^                                                                                \n\
             \n  \
             (dev-qt/qtbase-1:6/1::gentoo, installed) USE=\"\" pulled in by\n    \
             ~dev-qt/qtbase-1 required by (dev-libs/lib-1:0/0::gentoo, installed) USE=\"\"\n    \
             ^              ^                                                            \n"
        ),
        "{stderr}"
    );
}

/// A built slot operator dependency (`dev-libs/c:0/1=[a]`) the USE change
/// breaks: `_slot_operator_update_probe` finds no replacement (the only
/// candidate has the child's own slot and sub-slot), so `_add_pkg` adds the
/// installed dev-libs/c-1, and the conflict lists both atoms of the world
/// package (`_parent_atoms`, hash order at the harness's path).
#[test]
fn a_built_slot_operator_dependency_without_an_update_joins_the_graph() {
    let root = FixedRoot::new("4ed1e2db949f8680");
    let root = root.0.as_path();
    base(root);
    add_slotted_ebuild(root, "dev-libs/c-1", "0/1", "a", "");
    add_ebuild(root, "app-misc/p-1", "", "dev-libs/c:=[a]");
    add_slotted_installed(root, "dev-libs/c-1", "0/1", "a", "a", "");
    add_installed(root, "app-misc/p-1", "", "", "dev-libs/c:0/1=[a]");
    write(&root.join("var/lib/portage/world"), "app-misc/p\n");

    let (stdout, stderr, failed) = pretend(root, &["-p1", "dev-libs/c"]);
    assert!(failed);
    assert!(
        stdout.ends_with("(backtrack: 0/20).\n\n[ebuild   R    ] dev-libs/c-1  USE=\"-a*\" \n"),
        "{stdout}"
    );
    assert!(
        stderr.contains(
            "  (dev-libs/c-1:0/1::gentoo, installed) USE=\"a\" pulled in by\n    \
             dev-libs/c:0/1=[a] required by (app-misc/p-1:0/0::gentoo, installed) USE=\"\"\n                    \
             ^                                                           \n    \
             dev-libs/c:=[a] required by (app-misc/p-1:0/0::gentoo, installed) USE=\"\"\n                 \
             ^                                                           \n"
        ),
        "{stderr}"
    );
}

/// test_complete_graph.py's version cases: with
/// `--complete-graph-if-new-ver=y`, the upgrade (or downgrade) breaks the
/// world package's `>=sys-libs/x-1 <sys-libs/x-2`, `_add_pkg` puts the
/// installed x-1 in the graph, and the slot conflict stays (emerge 3.0.83:
/// backtrack 3/20, exit 1).
#[test]
fn a_new_version_that_breaks_a_world_dependency_ends_on_the_slot_conflict() {
    for (target, merge, argument, broken) in [
        (
            ">=sys-libs/x-2",
            "[ebuild     U  ] sys-libs/x-2 [1]\n",
            "  (sys-libs/x-2:0/0::gentoo, ebuild scheduled for merge) USE=\"\" pulled in by\n    \
             >=sys-libs/x-2 (Argument)\n",
            "    <sys-libs/x-2 required by (sys-apps/a-1:0/0::gentoo, installed) USE=\"\"\n",
        ),
        (
            "<sys-libs/x-1",
            "[ebuild     UD ] sys-libs/x-0.1 [1]\n",
            "  (sys-libs/x-0.1:0/0::gentoo, ebuild scheduled for merge) USE=\"\" pulled in by\n    \
             <sys-libs/x-1 (Argument)\n",
            "    >=sys-libs/x-1 required by (sys-apps/a-1:0/0::gentoo, installed) USE=\"\"\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        base(root);
        for version in ["0.1", "1", "2"] {
            add_ebuild(root, &format!("sys-libs/x-{version}"), "", "");
        }
        add_ebuild(root, "sys-apps/a-1", "", ">=sys-libs/x-1 <sys-libs/x-2");
        add_installed(root, "sys-libs/x-1", "", "", "");
        add_installed(root, "sys-apps/a-1", "", "", ">=sys-libs/x-1 <sys-libs/x-2");
        write(&root.join("var/lib/portage/world"), "sys-apps/a\n");

        let (stdout, stderr, failed) =
            pretend(root, &["-p", "--complete-graph-if-new-ver=y", target]);
        assert!(failed, "{target}");
        assert!(
            stdout.ends_with(&format!("(backtrack: 3/20).\n\n{merge}")),
            "{stdout}"
        );
        assert!(stderr.contains(argument), "{stderr}");
        assert!(
            stderr.contains(&format!(
                "  (sys-libs/x-1:0/0::gentoo, installed) USE=\"\" pulled in by\n{broken}"
            )),
            "{stderr}"
        );
    }
}
