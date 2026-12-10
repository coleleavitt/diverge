//! `emerge --pretend` for a resolution `_serialize_tasks` stops on a cycle no
//! priority level breaks: `display_problems` runs `_show_circular_deps`
//! first (`_emerge/depgraph.py`:11269-11270, 10455-10576), which displays
//! `circular_dependency_handler`'s reduced merge list with --tree and
//! --verbose forced, then writes the shortest cycle and the handler's hints
//! (`_emerge/resolver/circular_dependency.py`). Each expected text is
//! emerge's own for the same tree, run at the same path (`Package._hash_key`
//! holds EROOT, and the handler iterates sets of packages).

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

/// A test_repo tree like ResolverPlayground's: ARCH=x86, the ebuilds with
/// their metadata variables, `make_conf` added to make.conf and the
/// package.accept_keywords lines.
fn tree(
    root: &Path,
    ebuilds: &[(&str, &[(&str, &str)])],
    make_conf: &str,
    accept_keywords: &[&str],
) {
    write(
        &root.join("etc/portage/make.conf"),
        &format!("ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\n{make_conf}\n"),
    );
    if !accept_keywords.is_empty() {
        write(
            &root.join("etc/portage/package.accept_keywords"),
            &format!("{}\n", accept_keywords.join("\n")),
        );
    }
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
    for (cpv, vars) in ebuilds {
        let (cp, version) = split(cpv);
        let name = cp.rsplit_once('/').unwrap().1;
        // EAPI goes first: the ebuild sets it before anything else.
        let mut vars = vars.to_vec();
        vars.sort_by_key(|(key, _)| *key != "EAPI");
        let body: String = vars
            .iter()
            .map(|(key, value)| format!("{key}=\"{value}\"\n"))
            .collect();
        write(
            &repo.join(cp).join(format!("{name}-{version}.ebuild")),
            &body,
        );
    }
}

/// [`tree`] plus installed packages (their vdb entries), package.mask lines
/// and the world file.
fn installed_tree(
    root: &Path,
    installed: &[(&str, &[(&str, &str)])],
    package_mask: &[&str],
    world: &[&str],
) {
    for (cpv, vars) in installed {
        let dir = root.join("var/db/pkg").join(cpv);
        write(&dir.join("repository"), "test_repo\n");
        for (key, value) in *vars {
            write(&dir.join(key), &format!("{value}\n"));
        }
    }
    if !package_mask.is_empty() {
        write(
            &root.join("etc/portage/package.mask"),
            &format!("{}\n", package_mask.join("\n")),
        );
    }
    write(
        &root.join("var/lib/portage/world"),
        &format!("{}\n", world.join("\n")),
    );
}

/// A PKGDIR Packages index (var/cache/binpkgs/Packages) holding `entries`,
/// each `KEY: value` lines starting with CPV.
fn binary_index(root: &Path, entries: &[&str]) {
    let mut index = format!("PACKAGES: {}\nVERSION: 0\n\n", entries.len());
    for entry in entries {
        index.push_str(entry);
        index.push_str("\n\n");
    }
    write(&root.join("var/cache/binpkgs/Packages"), &index);
}

/// `cat/pkg-1.2` -> (`cat/pkg`, `1.2`).
fn split(cpv: &str) -> (&str, &str) {
    let bytes = cpv.as_bytes();
    let mut index = cpv.len();
    while let Some(dash) = cpv[..index].rfind('-') {
        if bytes.get(dash + 1).is_some_and(u8::is_ascii_digit) {
            return (&cpv[..dash], &cpv[dash + 1..]);
        }
        index = dash;
    }
    panic!("no version in {cpv}");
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

/// Replaces the measured time in "took <n> s" with "?".
fn normalize_timing(stdout: &str) -> String {
    let Some(start) = stdout.find("took ") else {
        return stdout.to_string();
    };
    let rest = &stdout[start + 5..];
    let end = rest.find(" s ").unwrap();
    format!("{}took ?{}", &stdout[..start], &rest[end..])
}

fn streams(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr) =
        session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    (normalize_timing(&stdout), stderr)
}

/// A runtime/build-time cycle with no USE flag behind it: `circular_dependency_handler` finds the cycle at ignore_medium_soft
/// (`_find_cycles`, resolver/circular_dependency.py:63-79) and has no
/// suggestion, so `_show_circular_deps` ends with the note about USE flags
/// (depgraph.py:10563-10576). The reduced merge list is shown under the
/// --tree --verbose it forces (:10465-10469).
#[test]
fn a_cycle_without_use_flags_shows_the_reduced_list_and_the_note() {
    let dir = FixedRoot::new("2c71ce4abd78e9fc");
    tree(
        dir.path(),
        &[
            (
                "app-misc/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app-misc/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/b-1",
                &[
                    ("EAPI", "7"),
                    ("DEPEND", "app-misc/a"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/a"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[nomerge       ] app-misc/a-1::test_repo 
[ebuild  N     ]  app-misc/b-1::test_repo  0 KiB
[ebuild  N     ]   app-misc/a-1::test_repo  0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (app-misc/a-1:0/0::test_repo, ebuild scheduled for merge) (buildtime)
  (app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) (runtime)

 * Note that circular dependencies can often be avoided by temporarily
 * disabling USE flags that trigger optional dependencies.
"#
    );
}

/// The same cycle under --columns: `_show_circular_deps` forces --tree, which run_action otherwise refuses
/// with --columns, so `_set_root_columns` indents the entries and shows the
/// parent `add_parents` walked to as `[nomerge ]` (resolver/output.py:478-512).
#[test]
fn the_cycle_list_keeps_its_tree_under_columns() {
    let dir = FixedRoot::new("71f1ae749c453977");
    tree(
        dir.path(),
        &[
            (
                "app-misc/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app-misc/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/b-1",
                &[
                    ("EAPI", "7"),
                    ("DEPEND", "app-misc/a"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--columns", "app-misc/a"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[nomerge       ] app-misc/a                                            [1::test_repo]               
[ebuild  N     ]  app-misc/b                                           [1::test_repo]                0 KiB
[ebuild  N     ]   app-misc/a                                          [1::test_repo]                0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (app-misc/a-1:0/0::test_repo, ebuild scheduled for merge) (buildtime)
  (app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) (runtime)

 * Note that circular dependencies can often be avoided by temporarily
 * disabling USE flags that trigger optional dependencies.
"#
    );
}

/// A cycle a USE change breaks: `_find_suggestions` (resolver/circular_dependency.py:385-570) tries every
/// setting of the flags behind `foo? ( !bar? ( dev-libs/Y ) )` and keeps the
/// minimal ones that drop the atom, in the order of the `solutions` set of
/// frozensets; the edge description names the responsible flags
/// (`_affecting_use`, :123-165). From portage/tests/resolver/
/// test_circular_dependencies.py.
#[test]
fn a_cycle_a_use_change_breaks_lists_each_minimal_change() {
    let dir = FixedRoot::new("7a2f9d09f89b7870");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/Y-1",
                &[
                    ("DEPEND", "dev-libs/Z"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-1",
                &[
                    ("DEPEND", "foo? ( !bar? ( dev-libs/Y ) )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "=dev-libs/Z-1"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[nomerge       ] dev-libs/Z-1::test_repo  USE="foo -bar" 
[ebuild  N     ]  dev-libs/Y-1::test_repo  0 KiB
[ebuild  N     ]   dev-libs/Z-1::test_repo  USE="foo -bar" 0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (dev-libs/Z-1:0/0::test_repo, ebuild scheduled for merge) (buildtime)
  (dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=-bar foo)

It might be possible to break this cycle
by applying any of the following changes:
- dev-libs/Z-1 (Change USE: -foo)
- dev-libs/Z-1 (Change USE: +bar)

Note that this change can be reverted, once the package has been installed.
"#
    );
}

/// A cycle through test dependencies: `_find_test_dep_parents` (resolver/circular_dependency.py:203-221) lists
/// the packages whose `test` flag pulls in the next cycle member, before the
/// suggestions (depgraph.py:10518-10536).
#[test]
fn a_cycle_through_test_dependencies_names_the_no_test_parents() {
    let dir = FixedRoot::new("1069c3d96f6551e4");
    tree(
        dir.path(),
        &[
            (
                "app-misc/F-0",
                &[
                    ("DEPEND", "test? ( app-misc/G )"),
                    ("EAPI", "5"),
                    ("IUSE", "+test"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/G-0",
                &[
                    ("DEPEND", "test? ( app-misc/F )"),
                    ("EAPI", "5"),
                    ("IUSE", "+test"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "FEATURES=test",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/F"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[nomerge       ] app-misc/F-0::test_repo  USE="test" 
[ebuild  N     ]  app-misc/G-0::test_repo  USE="test" 0 KiB
[ebuild  N     ]   app-misc/F-0::test_repo  USE="test" 0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(app-misc/G-0:0/0::test_repo, ebuild scheduled for merge) depends on
 (app-misc/F-0:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=test)
  (app-misc/G-0:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=test)

 * This cycle involves test dependencies. If you do not
 * need to run the test suites of the packages listed below,
 * disable FEATURES=test for them. Put FEATURES="-test" in
 * /etc/portage/env/no-test.conf, then add the following to
 * /etc/portage/package.env (see "package.env" in the
 * portage(5) man page for more details):

=app-misc/F-0 no-test.conf
=app-misc/G-0 no-test.conf


It might be possible to break this cycle
by applying any of the following changes:
- app-misc/F-0 (Change USE: -test)
- app-misc/G-0 (Change USE: -test)

Note that this change can be reverted, once the package has been installed.
"#
    );
}

/// A cycle a masked || ( ) alternative avoids: `_find_masked_alternatives` (resolver/circular_dependency.py:254-312): the
/// self-dependency's parent atom is recorded because it is an unsatisfied
/// build-time one (depgraph.py:3780-3787), and the other choice of its
/// `|| ( )` group is only keyword-masked. From portage/tests/resolver/
/// test_circular_dependency_display.py.
#[test]
fn a_cycle_with_a_masked_alternative_names_it() {
    let dir = FixedRoot::new("4b0bb591f439ccbb");
    tree(
        dir.path(),
        &[
            (
                "dev-lang/go-2",
                &[
                    ("BDEPEND", "|| ( dev-lang/go[cgo?] dev-lang/go-bootstrap )"),
                    ("EAPI", "8"),
                    ("IUSE", "+cgo"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-lang/go-bootstrap-1",
                &[("EAPI", "8"), ("KEYWORDS", ""), ("SLOT", "0")],
            ),
        ],
        "",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-lang/go"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[ebuild  N     ] dev-lang/go-2::test_repo  USE="cgo" 0 KiB

Total: 1 package (1 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(dev-lang/go-2:0/0::test_repo, ebuild scheduled for merge) depends on
 (dev-lang/go-2:0/0::test_repo, ebuild scheduled for merge) (buildtime)

 * The following masked packages could be used instead of a
 * package in the cycle. Unmasking them, for example via
 * /etc/portage/package.accept_keywords, might solve it:
- dev-lang/go-bootstrap-1 (instead of dev-lang/go-2)


 * Note that circular dependencies can often be avoided by temporarily
 * disabling USE flags that trigger optional dependencies.
"#
    );
}

/// A run shown for its cycle shows the updates backtracking skipped: `display_problems` runs `_show_missed_update` after `_show_circular_deps`
/// when no conflict is left unresolved (depgraph.py:11269-11286), with the
/// package tracker of the failed run choosing the slot's package.
#[test]
fn a_cycle_run_also_shows_its_missed_updates() {
    let dir = FixedRoot::new("2d366b9e681aad69");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/ncurses-2",
                &[
                    ("BDEPEND", "media-libs/zlib media-libs/core:="),
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/ncurses-2-r1",
                &[
                    ("DEPEND", "media-libs/core"),
                    ("EAPI", "8"),
                    ("IUSE", "-qt"),
                    ("PDEPEND", "=media-libs/core-1.5:0="),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "media-libs/core-1",
                &[
                    ("EAPI", "8"),
                    ("RDEPEND", "dev-libs/ncurses:0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "media-libs/zlib-2",
                &[("EAPI", "6"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "media-libs/zlib-3",
                &[("EAPI", "6"), ("KEYWORDS", "~x86"), ("SLOT", "0")],
            ),
        ],
        "",
        &["dev-libs/ncurses ~x86"],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--oneshot", "dev-libs/ncurses"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 2/20).

[nomerge       ] dev-libs/ncurses-2::test_repo 
[ebuild  N     ]  media-libs/core-1::test_repo  0 KiB
[ebuild  N     ]   dev-libs/ncurses-2::test_repo  0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    // The test root is ROOT, so `_show_missed_update_unsatisfied_dep` adds
    // " for {pkg.root}" after the slot atom (depgraph.py:1661-1662); emerge
    // ran the case with ROOT=/ under EPREFIX.
    let root = format!("dev-libs/ncurses:0 for {}/\n", dir.path().display());
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(media-libs/core-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (dev-libs/ncurses-2:0/0::test_repo, ebuild scheduled for merge) (runtime)
  (media-libs/core-1:0/0::test_repo, ebuild scheduled for merge) (buildtime_slot_op)

 * Note that circular dependencies can often be avoided by temporarily
 * disabling USE flags that trigger optional dependencies.

!!! The following update has been skipped due to unsatisfied dependencies:

dev-libs/ncurses:0

  selected: (dev-libs/ncurses-2:0/0::test_repo, ebuild scheduled for merge)
  skipped: (dev-libs/ncurses-2-r1:0/0::test_repo, ebuild scheduled for merge) (see unsatisfied dependency below)

emerge: there are no ebuilds to satisfy "=media-libs/core-1.5:0=".
(dependency required by "dev-libs/ncurses-2-r1::test_repo" [ebuild])

"#
        .replace("dev-libs/ncurses:0\n", &root)
    );
}

/// A cycle in a run that also recorded an autounmask USE change:
/// `display_problems` shows the cycle first (depgraph.py:11269-11270), then
/// `_display_autounmask` (:11296) and the note `need_config_change` set
/// (:11865-11883, :11249-11258); the reduced list shows the changed USE.
/// From portage/tests/resolver/test_circular_dependencies.py.
#[test]
fn a_cycle_with_a_use_change_shows_the_cycle_before_the_change() {
    let dir = FixedRoot::new("f116283c5eb0b8fd");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/W-1",
                &[
                    ("DEPEND", "dev-libs/Z[foo] dev-libs/Y"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/W-2",
                &[
                    ("DEPEND", "dev-libs/Z[foo=] dev-libs/Y"),
                    ("EAPI", "2"),
                    ("IUSE", "+foo"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/W-3",
                &[
                    ("DEPEND", "dev-libs/Z[bar] dev-libs/Y"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Y-1",
                &[
                    ("DEPEND", "dev-libs/Z"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-1",
                &[
                    ("DEPEND", "foo? ( !bar? ( dev-libs/Y ) )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-2",
                &[
                    ("DEPEND", "foo? ( dev-libs/Y ) !bar? ( dev-libs/Y )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-3",
                &[
                    (
                        "DEPEND",
                        "foo? ( !bar? ( dev-libs/Y ) ) foo? ( dev-libs/Y ) !bar? ( dev-libs/Y )",
                    ),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "=dev-libs/W-3"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 0/20).

[ebuild  N     ] dev-libs/W-3::test_repo  0 KiB
[ebuild  N     ]  dev-libs/Y-1::test_repo  0 KiB
[ebuild  N     ]   dev-libs/Z-3::test_repo  USE="bar foo" 0 KiB

Total: 3 packages (3 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (dev-libs/Z-3:0/0::test_repo, ebuild scheduled for merge) (buildtime)
  (dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=foo)

It might be possible to break this cycle
by applying the following change:
- dev-libs/Z-3 (Change USE: -foo)

Note that this change can be reverted, once the package has been installed.

The following USE changes are necessary to proceed:
 (see "package.use" in the portage(5) man page for more details)
# required by dev-libs/W-3::test_repo
# required by =dev-libs/W-3 (argument)
>=dev-libs/Z-3 bar

 * In order to avoid wasting time, backtracking has terminated early
 * due to the above autounmask change(s). The --autounmask-backtrack=y
 * option can be used to force further backtracking, but there is no
 * guarantee that it will produce a solution.
"#
    );
}

/// `_find_suggestions` drops a solution that changes a flag a parent atom
/// of the changed package requires, the argument's `[foo]` included
/// (`if flag in atom.use.enabled or flag in atom.use.disabled:
/// ignore_solution = True`, resolver/circular_dependency.py:527-553).
#[test]
fn an_argument_requiring_a_flag_drops_the_suggestion_that_changes_it() {
    let dir = FixedRoot::new("6671006c9c396a50");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/Y-1",
                &[
                    ("DEPEND", "dev-libs/Z"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-1",
                &[
                    ("DEPEND", "foo? ( !bar? ( dev-libs/Y ) )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "=dev-libs/Z-1[foo]"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[nomerge       ] dev-libs/Z-1::test_repo  USE="foo -bar" 
[ebuild  N     ]  dev-libs/Y-1::test_repo  0 KiB
[ebuild  N     ]   dev-libs/Z-1::test_repo  USE="foo -bar" 0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (dev-libs/Z-1:0/0::test_repo, ebuild scheduled for merge) (buildtime)
  (dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=-bar foo)

It might be possible to break this cycle
by applying the following change:
- dev-libs/Z-1 (Change USE: +bar)

Note that this change can be reverted, once the package has been installed.
"#
    );
}

/// A parent atom with a conditional USE dep on a changed flag (`[foo=]`)
/// keeps the solution but appends the follow-up note after its line
/// (`followup_change`, resolver/circular_dependency.py:543-565); the two
/// changes print in the frozenset's order. From portage/tests/resolver/
/// test_circular_dependencies.py.
#[test]
fn a_conditional_parent_use_dep_marks_the_suggestion() {
    let dir = FixedRoot::new("f0632567c14d9948");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/W-1",
                &[
                    ("DEPEND", "dev-libs/Z[foo] dev-libs/Y"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/W-2",
                &[
                    ("DEPEND", "dev-libs/Z[foo=] dev-libs/Y"),
                    ("EAPI", "2"),
                    ("IUSE", "+foo"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/W-3",
                &[
                    ("DEPEND", "dev-libs/Z[bar] dev-libs/Y"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Y-1",
                &[
                    ("DEPEND", "dev-libs/Z"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-1",
                &[
                    ("DEPEND", "foo? ( !bar? ( dev-libs/Y ) )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-2",
                &[
                    ("DEPEND", "foo? ( dev-libs/Y ) !bar? ( dev-libs/Y )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-3",
                &[
                    (
                        "DEPEND",
                        "foo? ( !bar? ( dev-libs/Y ) ) foo? ( dev-libs/Y ) !bar? ( dev-libs/Y )",
                    ),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "=dev-libs/W-2"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[ebuild  N     ] dev-libs/W-2::test_repo  USE="foo" 0 KiB
[ebuild  N     ]  dev-libs/Y-1::test_repo  0 KiB
[ebuild  N     ]   dev-libs/Z-3::test_repo  USE="foo -bar" 0 KiB

Total: 3 packages (3 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (dev-libs/Z-3:0/0::test_repo, ebuild scheduled for merge) (buildtime)
  (dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=-bar foo)

It might be possible to break this cycle
by applying the following change:
- dev-libs/Z-3 (Change USE: +bar -foo)
 (This change might require USE changes on parent packages.)
Note that this change can be reverted, once the package has been installed.
"#
    );
}

/// `_find_suggestions` keeps only the enabled flags when more than
/// PORTAGE_CIRCULAR_MAX_USE_FLAGS affect the edge, and gives the search up
/// for the parent when that is still too many (resolver/
/// circular_dependency.py:460-475); `_show_circular_deps` lists it
/// (depgraph.py:10482-10497).
#[test]
fn too_many_affecting_flags_give_up_the_search() {
    let dir = FixedRoot::new("6018526f63ed22d7");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/Y-1",
                &[
                    ("DEPEND", "dev-libs/Z"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-1",
                &[
                    ("DEPEND", "foo? ( bar? ( dev-libs/Y ) )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo +bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "PORTAGE_CIRCULAR_MAX_USE_FLAGS=1",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "=dev-libs/Z-1"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[nomerge       ] dev-libs/Z-1::test_repo  USE="bar foo" 
[ebuild  N     ]  dev-libs/Y-1::test_repo  0 KiB
[ebuild  N     ]   dev-libs/Z-1::test_repo  USE="bar foo" 0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (dev-libs/Z-1:0/0::test_repo, ebuild scheduled for merge) (buildtime)
  (dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=bar foo)

 * The search for USE changes was given up on for the following
 * packages, because they have too many USE flags that affect the
 * dependency. Raise PORTAGE_CIRCULAR_MAX_USE_FLAGS (currently 1)
 * to search harder:
- dev-libs/Z-1


 * Note that circular dependencies can often be avoided by temporarily
 * disabling USE flags that trigger optional dependencies.
"#
    );
}

/// `_get_max_affecting_use` (resolver/circular_dependency.py:361-383)
/// reports a PORTAGE_CIRCULAR_MAX_USE_FLAGS that is not a positive integer
/// and searches with the default of 10.
#[test]
fn an_invalid_max_use_flags_value_is_reported() {
    let dir = FixedRoot::new("ffe3a1c58cd5ec2b");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/Y-1",
                &[
                    ("DEPEND", "dev-libs/Z"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-1",
                &[
                    ("DEPEND", "foo? ( !bar? ( dev-libs/Y ) )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "PORTAGE_CIRCULAR_MAX_USE_FLAGS=abc",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "=dev-libs/Z-1"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[nomerge       ] dev-libs/Z-1::test_repo  USE="foo -bar" 
[ebuild  N     ]  dev-libs/Y-1::test_repo  0 KiB
[ebuild  N     ]   dev-libs/Z-1::test_repo  USE="foo -bar" 0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"!!! Invalid PORTAGE_CIRCULAR_MAX_USE_FLAGS: abc
!!! Expected an integer greater than zero, using 10 instead.



 * Error: circular dependencies:

(dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (dev-libs/Z-1:0/0::test_repo, ebuild scheduled for merge) (buildtime)
  (dev-libs/Y-1:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=-bar foo)

It might be possible to break this cycle
by applying any of the following changes:
- dev-libs/Z-1 (Change USE: -foo)
- dev-libs/Z-1 (Change USE: +bar)

Note that this change can be reverted, once the package has been installed.
"#
    );
}

/// `--circular-deps-report=json`: `_show_circular_deps_json`
/// (depgraph.py:10578-10642) writes the cycles, the shortest cycle's edges,
/// the solutions and the truncated searches to stdout as JSON, and nothing
/// else of the text report.
#[test]
fn the_json_report_replaces_the_text() {
    let dir = FixedRoot::new("f0c8f65f7a19afed");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/Y-1",
                &[
                    ("DEPEND", "dev-libs/Z"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-1",
                &[
                    ("DEPEND", "foo? ( bar? ( dev-libs/Y ) )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo +bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "PORTAGE_CIRCULAR_MAX_USE_FLAGS=1",
        &[],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "--circular-deps-report=json", "=dev-libs/Z-1"],
    );
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

{
  "cycles": [
    [
      "dev-libs/Y-1",
      "dev-libs/Z-1"
    ],
    [
      "dev-libs/Z-1",
      "dev-libs/Y-1"
    ]
  ],
  "shortest_cycle": [
    {
      "parent": "dev-libs/Z-1",
      "child": "dev-libs/Y-1",
      "priority": "buildtime",
      "affecting_use": [
        "bar",
        "foo"
      ]
    },
    {
      "parent": "dev-libs/Y-1",
      "child": "dev-libs/Z-1",
      "priority": "buildtime",
      "affecting_use": []
    }
  ],
  "solutions": [],
  "test_dep_parents": [],
  "masked_alternatives": [],
  "search_truncated": [
    "dev-libs/Z-1"
  ],
  "max_affecting_use": 1
}
"#
    );
    assert_eq!(stderr, r#""#);
}

/// The JSON report's solutions: `handler.parent_solutions` sorted by cpv,
/// each solution `dict(solution)` in its frozenset's order.
#[test]
fn the_json_report_lists_each_solution_as_an_object() {
    let dir = FixedRoot::new("15accc58f5ae25d2");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/W-1",
                &[
                    ("DEPEND", "dev-libs/Z[foo] dev-libs/Y"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/W-2",
                &[
                    ("DEPEND", "dev-libs/Z[foo=] dev-libs/Y"),
                    ("EAPI", "2"),
                    ("IUSE", "+foo"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/W-3",
                &[
                    ("DEPEND", "dev-libs/Z[bar] dev-libs/Y"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Y-1",
                &[
                    ("DEPEND", "dev-libs/Z"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-1",
                &[
                    ("DEPEND", "foo? ( !bar? ( dev-libs/Y ) )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-2",
                &[
                    ("DEPEND", "foo? ( dev-libs/Y ) !bar? ( dev-libs/Y )"),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/Z-3",
                &[
                    (
                        "DEPEND",
                        "foo? ( !bar? ( dev-libs/Y ) ) foo? ( dev-libs/Y ) !bar? ( dev-libs/Y )",
                    ),
                    ("EAPI", "1"),
                    ("IUSE", "+foo bar"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "",
        &[],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "--circular-deps-report=json", "=dev-libs/W-2"],
    );
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

{
  "cycles": [
    [
      "dev-libs/Y-1",
      "dev-libs/Z-3"
    ],
    [
      "dev-libs/Z-3",
      "dev-libs/Y-1"
    ]
  ],
  "shortest_cycle": [
    {
      "parent": "dev-libs/Z-3",
      "child": "dev-libs/Y-1",
      "priority": "buildtime",
      "affecting_use": [
        "bar",
        "foo"
      ]
    },
    {
      "parent": "dev-libs/Y-1",
      "child": "dev-libs/Z-3",
      "priority": "buildtime",
      "affecting_use": []
    }
  ],
  "solutions": [
    {
      "package": "dev-libs/Z-3",
      "use_changes": [
        {
          "bar": true,
          "foo": false
        }
      ]
    }
  ],
  "test_dep_parents": [],
  "masked_alternatives": [],
  "search_truncated": [],
  "max_affecting_use": 10
}
"#
    );
    assert_eq!(stderr, r#""#);
}

/// Under --quiet the resolution preamble is not written, but
/// `_show_circular_deps` drops --quiet and sets --verbose and --tree before
/// displaying the reduced list (depgraph.py:10465-10469).
#[test]
fn quiet_is_dropped_for_the_cycle_display() {
    let dir = FixedRoot::new("8eaf45576c69cf8e");
    tree(
        dir.path(),
        &[
            (
                "app-misc/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app-misc/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/b-1",
                &[
                    ("EAPI", "7"),
                    ("DEPEND", "app-misc/a"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "",
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-pq", "app-misc/a"]);
    assert_eq!(
        stdout,
        r#"[nomerge       ] app-misc/a-1::test_repo 
[ebuild  N     ]  app-misc/b-1::test_repo  0 KiB
[ebuild  N     ]   app-misc/a-1::test_repo  0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (app-misc/a-1:0/0::test_repo, ebuild scheduled for merge) (buildtime)
  (app-misc/b-1:0/0::test_repo, ebuild scheduled for merge) (runtime)

 * Note that circular dependencies can often be avoided by temporarily
 * disabling USE flags that trigger optional dependencies.
"#
    );
}

/// A cycle in complete mode: `_complete_graph` added the world package
/// sys-apps/libpng-3 (installed, package.mask'ed), its dynamic deps make it
/// a parent of every cycle member, and `_serialize_tasks` keeps it in the
/// graph it gives up on, so the reduced list shows it as an ordered nomerge
/// root (output_helpers.py:434-494, with the @selected member in
/// `_set_nodes`); `_masked_installed` is reported after the cycle
/// (depgraph.py:11414-11433).
#[test]
fn a_complete_mode_cycle_shows_the_world_package_and_its_mask() {
    let dir = FixedRoot::new("56a4c4dbe42bf3bc");
    tree(
        dir.path(),
        &[
            (
                "media-libs/bar-1.5",
                &[
                    (
                        "DEPEND",
                        "media-libs/zlib !X? ( >=media-libs/zlib-1.5 ) >=media-libs/baz-3:0=",
                    ),
                    ("EAPI", "6"),
                    ("IUSE", "-X static-libs"),
                    ("SLOT", "2"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "media-libs/bar-3",
                &[
                    ("EAPI", "6"),
                    ("IUSE", "-X doc"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "media-libs/baz-1",
                &[
                    ("DEPEND", "!<media-libs/ncurses-2:* media-libs/ncurses:0="),
                    ("EAPI", "8"),
                    ("IUSE", "ipv6"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "media-libs/baz-2",
                &[
                    ("DEPEND", "<sys-apps/libpng-1"),
                    ("EAPI", "8"),
                    ("RDEPEND", "<media-libs/glib-1 !sys-apps/libpng:0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "media-libs/baz-2-r1",
                &[("EAPI", "6"), ("KEYWORDS", "~x86"), ("SLOT", "0")],
            ),
            (
                "media-libs/glib-1.5",
                &[
                    ("EAPI", "8"),
                    ("RDEPEND", "=media-libs/baz-1"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "media-libs/glib-2",
                &[
                    ("EAPI", "6"),
                    ("KEYWORDS", "~x86"),
                    ("RDEPEND", "!=media-libs/baz-1.5:="),
                    ("SLOT", "0"),
                ],
            ),
            (
                "media-libs/glib-3",
                &[
                    ("EAPI", "7"),
                    ("IUSE", "static-libs -X"),
                    ("KEYWORDS", "~x86"),
                    (
                        "PDEPEND",
                        "media-libs/ncurses || ( =media-libs/zlib-1 media-libs/bar )",
                    ),
                    ("SLOT", "0"),
                ],
            ),
            (
                "media-libs/ncurses-2",
                &[
                    ("EAPI", "8"),
                    ("PDEPEND", "sys-apps/libpng"),
                    ("RDEPEND", "media-libs/glib"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "media-libs/ncurses-2-r1",
                &[
                    ("DEPEND", "<media-libs/glib-1"),
                    ("EAPI", "7"),
                    ("KEYWORDS", "~x86"),
                    (
                        "PDEPEND",
                        "!!media-libs/bar =media-libs/bar-1.5 media-libs/zlib",
                    ),
                    ("SLOT", "1"),
                ],
            ),
            (
                "media-libs/ncurses-3",
                &[
                    ("EAPI", "8"),
                    ("IUSE", "-test"),
                    ("KEYWORDS", "~x86"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "media-libs/zlib-1",
                &[
                    ("DEPEND", "media-libs/bar[gtk]"),
                    ("EAPI", "8"),
                    ("KEYWORDS", "~x86"),
                    ("RDEPEND", "=sys-apps/libpng-2"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "media-libs/zlib-1.5",
                &[
                    ("EAPI", "8"),
                    ("IUSE", "+test -qt"),
                    ("RDEPEND", "!media-libs/ncurses:0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-apps/libpng-2-r1",
                &[
                    ("BDEPEND", "<media-libs/bar-3"),
                    ("DEPEND", "media-libs/baz:2"),
                    ("EAPI", "8"),
                    ("RDEPEND", "media-libs/ncurses"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-apps/libpng-3",
                &[
                    (
                        "BDEPEND",
                        "!static-libs? ( <media-libs/ncurses-1:* ) media-libs/ncurses:0= media-libs/glib",
                    ),
                    ("EAPI", "7"),
                    ("IUSE", "X -static-libs"),
                    ("KEYWORDS", "~x86"),
                    (
                        "RDEPEND",
                        "media-libs/baz[static-libs(+)] <media-libs/zlib-1:* <media-libs/baz-3",
                    ),
                    ("SLOT", "0"),
                ],
            ),
        ],
        "USE=\"X ipv6\"",
        &[],
    );
    installed_tree(
        dir.path(),
        &[
            (
                "media-libs/bar-1.5",
                &[
                    ("COUNTER", "3"),
                    (
                        "DEPEND",
                        "media-libs/zlib !X? ( >=media-libs/zlib-1.5 ) >=media-libs/baz-3:0=",
                    ),
                    ("EAPI", "6"),
                    ("IUSE", "-X static-libs"),
                    ("SLOT", "2"),
                    ("USE", "static-libs"),
                ],
            ),
            (
                "media-libs/ncurses-2-r1",
                &[
                    ("COUNTER", "2"),
                    ("DEPEND", "<media-libs/glib-1"),
                    ("EAPI", "7"),
                    ("SLOT", "1"),
                ],
            ),
            (
                "sys-apps/libpng-3",
                &[
                    ("COUNTER", "1"),
                    ("EAPI", "7"),
                    ("IUSE", "X -static-libs"),
                    (
                        "RDEPEND",
                        "media-libs/baz[static-libs(+)] <media-libs/zlib-1:* <media-libs/baz-3",
                    ),
                    ("USE", "X static-libs"),
                    ("SLOT", "0"),
                ],
            ),
        ],
        &[">=sys-apps/libpng-2"],
        &["sys-apps/libpng"],
    );
    let (stdout, stderr) = streams(dir.path(), &["-pf", "media-libs/glib", "media-libs/bar"]);
    assert_eq!(
        stdout,
        r#"
These are the packages that would be fetched, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[nomerge       ] sys-apps/libpng-3::test_repo  USE="X static-libs" 
[ebuild  NS    ]  media-libs/ncurses-2:0::test_repo [2-r1:1::test_repo] 0 KiB
[ebuild  N     ]  media-libs/baz-1::test_repo  USE="ipv6" 0 KiB
[ebuild  N     ]  media-libs/glib-1.5::test_repo  0 KiB

Total: 3 packages (2 new, 1 in new slot), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(media-libs/baz-1:0/0::test_repo, ebuild scheduled for merge) depends on
 (media-libs/ncurses-2:0/0::test_repo, ebuild scheduled for merge) (buildtime_slot_op)
  (media-libs/glib-1.5:0/0::test_repo, ebuild scheduled for merge) (runtime)
   (media-libs/baz-1:0/0::test_repo, ebuild scheduled for merge) (runtime)

 * Note that circular dependencies can often be avoided by temporarily
 * disabling USE flags that trigger optional dependencies.

!!! The following installed packages are masked:
- sys-apps/libpng-3::test_repo (masked by: package.mask)
For more information, see the MASKED PACKAGES section in the emerge
man page or refer to the Gentoo Handbook.

"#
    );
}

/// From portage/tests/resolver/test_slot_operator_unsolved.py: the binary
/// webkit-gtk the `@__auto_slot_operator_replace_installed__` rerun selects
/// has a built `:0/50=` dependency nothing satisfies. `_add_dep` appends it
/// to `_unsatisfied_deps_for_display` and returns 1 through the
/// `_slot_operator_unsatisfied_probe` backtrack (depgraph.py:3455-3470), so
/// the run goes on to the test-dependency cycle, and display_problems shows
/// the dependency after the cycle (:11435-11436), its chain ending at the
/// SetArg.
#[test]
fn a_cycle_run_shows_the_dependencies_it_went_past() {
    let dir = FixedRoot::new("b57067f6a09973e1");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/icu-50.1.2",
                &[("EAPI", "5"), ("SLOT", "0/50.1.2"), ("KEYWORDS", "x86")],
            ),
            (
                "dev-ruby/hoe-2.13.0",
                &[
                    ("DEPEND", "test? ( >=dev-ruby/rdoc-3.10 )"),
                    ("EAPI", "5"),
                    ("IUSE", "test"),
                    ("RDEPEND", "test? ( >=dev-ruby/rdoc-3.10 )"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-ruby/rdoc-3.12.1",
                &[
                    ("DEPEND", "test? ( >=dev-ruby/hoe-2.7.0 )"),
                    ("EAPI", "5"),
                    ("IUSE", "test"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "net-libs/webkit-gtk-1.10.2-r300",
                &[
                    ("DEPEND", ">=dev-libs/icu-3.8.1-r1:="),
                    ("EAPI", "5"),
                    ("RDEPEND", ">=dev-libs/icu-3.8.1-r1:="),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        "FEATURES=test",
        &[],
    );
    installed_tree(
        dir.path(),
        &[
            (
                "dev-libs/icu-50.1.2",
                &[("EAPI", "5"), ("SLOT", "0/50.1.2")],
            ),
            (
                "net-libs/webkit-gtk-1.10.2-r300",
                &[
                    ("DEPEND", ">=dev-libs/icu-3.8.1-r1:0/50="),
                    ("EAPI", "5"),
                    ("RDEPEND", ">=dev-libs/icu-3.8.1-r1:0/50="),
                    ("SLOT", "0"),
                ],
            ),
        ],
        &[],
        &["net-libs/webkit-gtk", "dev-ruby/hoe"],
    );
    binary_index(
        dir.path(),
        &[
            "CPV: net-libs/webkit-gtk-1.10.2-r300\nBUILD_ID: 1\nBUILD_TIME: 1\nDEPEND: >=dev-libs/icu-3.8.1-r1:0/50=\nEAPI: 5\nKEYWORDS: x86\nRDEPEND: >=dev-libs/icu-3.8.1-r1:0/50=\nREPO: test_repo\nSLOT: 0",
        ],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &["-pv", "--update", "--deep", "--usepkg", "@world"],
    );
    assert_eq!(
        stdout,
        r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[nomerge       ] dev-ruby/hoe-2.13.0::test_repo  USE="test" 
[ebuild  N     ]  dev-ruby/rdoc-3.12.1::test_repo  USE="test" 0 KiB
[ebuild  N     ]   dev-ruby/hoe-2.13.0::test_repo  USE="test" 0 KiB

Total: 2 packages (2 new), Size of downloads: 0 KiB
"#
    );
    assert_eq!(
        stderr,
        r#"


 * Error: circular dependencies:

(dev-ruby/rdoc-3.12.1:0/0::test_repo, ebuild scheduled for merge) depends on
 (dev-ruby/hoe-2.13.0:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=test)
  (dev-ruby/rdoc-3.12.1:0/0::test_repo, ebuild scheduled for merge) (buildtime, USE=test)

 * This cycle involves test dependencies. If you do not
 * need to run the test suites of the packages listed below,
 * disable FEATURES=test for them. Put FEATURES="-test" in
 * /etc/portage/env/no-test.conf, then add the following to
 * /etc/portage/package.env (see "package.env" in the
 * portage(5) man page for more details):

=dev-ruby/hoe-2.13.0 no-test.conf
=dev-ruby/rdoc-3.12.1 no-test.conf


It might be possible to break this cycle
by applying any of the following changes:
- dev-ruby/hoe-2.13.0 (Change USE: -test)
- dev-ruby/rdoc-3.12.1 (Change USE: -test)

Note that this change can be reverted, once the package has been installed.

emerge: there are no ebuilds to satisfy ">=dev-libs/icu-3.8.1-r1:0/50=".
(dependency required by "net-libs/webkit-gtk-1.10.2-r300::test_repo" [binary])
(dependency required by "@__auto_slot_operator_replace_installed__" [argument])
"#
    );
}
