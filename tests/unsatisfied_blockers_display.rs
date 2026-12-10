//! `emerge --pretend` output for a resolution that fails on unsolvable
//! blockers.
//!
//! `depgraph._serialize_tasks` caches the serialized tasks with the
//! unsolvable blockers appended before it raises (`_emerge/depgraph.py`
//! :10425-10445), and `display_problems` runs `_show_unsatisfied_blockers`
//! (:11277-11281, :10652-10766): it displays that merge list on stdout
//! (`Display.get_display_list` puts the unsatisfied blockers last,
//! `_emerge/resolver/output.py`:573-591, and `_blockers` formats them,
//! :75-123), then writes the error, each conflict package with the parents
//! that pulled it in, and unless --quiet the blocker docs link to stderr.
//! Expected texts were measured against emerge with local_check.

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

fn base(root: &Path, world: &str) {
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
    write(&root.join("var/lib/portage/world"), world);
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

fn add_installed(root: &Path, cat_pkg_ver: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("USE"), "\n");
    write(&pkg.join("repository"), "gentoo\n");
}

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

const PREAMBLE: &str = "\nThese are the packages that would be merged, in order:\n\n\
                        Calculating dependencies ... done!\n\
                        Dependency resolution took ? s (backtrack: 0/20).\n\n";

const ERROR: &str = "\n * Error: The above package list contains packages which cannot be\n \
                     * installed at the same time on the same system.\n";

const DOCS: &str = "\nFor more information about Blocked Packages, please refer to the following\n\
                    section of the Gentoo Linux x86 Handbook (architecture is irrelevant):\n\n\
                    https://wiki.gentoo.org/wiki/Handbook:X86/Working/Portage#Blocked_packages\n\n";

/// A weak blocker against an installed @selected package nothing else
/// satisfies: `_serialize_tasks`' world check refuses the uninstall and
/// records `_blocked_world_pkgs[inst_pkg] = atom` (:10137-10159), so the
/// installed package is listed as pulled in by `@selected` (a str parent,
/// with an empty use_display after its space). Under --quiet the merge
/// list still shows (without the preamble) and the docs link is dropped.
#[test]
fn a_world_package_a_merge_blocks_is_shown_with_its_selected_atom() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "dev-libs/C\n");
    add_ebuild(dir.path(), "dev-libs/A-1", "!dev-libs/C");
    add_ebuild(dir.path(), "dev-libs/C-1", "");
    add_installed(dir.path(), "dev-libs/C-1");
    let report = "\n  (dev-libs/C-1:0/0::gentoo, installed) pulled in by\n    \
                  dev-libs/C required by @selected \n\n  \
                  (dev-libs/A-1:0/0::gentoo, ebuild scheduled for merge) pulled in by\n    \
                  dev-libs/A\n\n";

    let (stdout, stderr) = streams(dir.path(), &["-pq", "dev-libs/A"]);
    assert_eq!(
        stdout,
        "[ebuild  N    ] dev-libs/A-1 \n\
         [blocks B     ] dev-libs/C (\"dev-libs/C\" is soft blocking dev-libs/A-1)\n"
    );
    assert_eq!(stderr, format!("{ERROR}{report}"));

    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-libs/A"]);
    assert_eq!(
        stdout,
        format!(
            "{PREAMBLE}[ebuild  N     ] dev-libs/A-1 \n\
             [blocks B      ] dev-libs/C (\"dev-libs/C\" is soft blocking dev-libs/A-1)\n"
        )
    );
    assert_eq!(stderr, format!("{ERROR}{report}{DOCS}"));
}

/// Under --tree the cached list is shown through `_tree_display` like a
/// successful one (depgraph.py:10774-10779), the unsatisfied blocker after
/// the tree (resolver/output.py:585-590).
#[test]
fn the_tree_display_nests_the_failed_list_and_ends_with_the_blocker() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "dev-libs/C\n");
    add_ebuild(dir.path(), "dev-libs/A-1", "dev-libs/B !dev-libs/C");
    add_ebuild(dir.path(), "dev-libs/B-1", "");
    add_ebuild(dir.path(), "dev-libs/C-1", "");
    add_installed(dir.path(), "dev-libs/C-1");

    let (stdout, _) = streams(dir.path(), &["-pt", "dev-libs/A"]);
    assert!(
        stdout.ends_with(
            "(backtrack: 0/20).\n\n\
             [ebuild  N     ] dev-libs/A-1 \n\
             [ebuild  N     ]  dev-libs/B-1 \n\
             [blocks B      ] dev-libs/C (\"dev-libs/C\" is soft blocking dev-libs/A-1)\n"
        ),
        "{stdout}"
    );
}

/// `Display._blockers` joins the set of the blocker's parents' cpv strings
/// (resolver/output.py:103-105), in Python's set order, and verbosity 3
/// counts the blocker as unsatisfied (`get_display_list`, :576-582).
#[test]
fn a_blocker_held_by_two_merges_names_both_in_set_order() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "dev-libs/C\n");
    add_ebuild(dir.path(), "dev-libs/A-1", "!dev-libs/C");
    add_ebuild(dir.path(), "dev-libs/F-1", "!dev-libs/C");
    add_ebuild(dir.path(), "dev-libs/C-1", "");
    add_installed(dir.path(), "dev-libs/C-1");

    let (stdout, _) = streams(dir.path(), &["-pv", "dev-libs/A", "dev-libs/F"]);
    assert!(
        stdout.ends_with(
            "[blocks B      ] dev-libs/C (\"dev-libs/C\" is soft blocking dev-libs/F-1, \
             dev-libs/A-1)\n\n\
             Total: 2 packages (2 new), Size of downloads: 0 KiB\n\
             Conflict: 1 block (1 unsatisfied)\n"
        ),
        "{stdout}"
    );
}

/// An installed world package with IUSE="foo", built with USE="foo", whose
/// RDEPEND is `rdepend` (the same in its ebuild, which dynamic deps read).
fn add_world_parent(root: &Path, cat_pkg_ver: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"foo\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
    let vdb = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&vdb.join("SLOT"), "0\n");
    write(&vdb.join("EAPI"), "7\n");
    write(&vdb.join("KEYWORDS"), "amd64\n");
    write(&vdb.join("IUSE"), "foo\n");
    write(&vdb.join("USE"), "foo\n");
    write(&vdb.join("RDEPEND"), &format!("{rdepend}\n"));
    write(&vdb.join("repository"), "gentoo\n");
}

/// Without complete mode the first `_serialize_tasks` schedules the
/// uninstall of dev-libs/C (no @selected atom names it, nothing in the graph
/// needs it), so it sets myparams["complete"] and raises
/// `_serialize_tasks_retry` (depgraph.py:10400-10416). `_complete_graph`
/// then adds the world package W and its dependency on C
/// (`_add_parent_atom`, :3784-3787), C is in the graph, its blocker stays
/// unsolved, and `_show_unsatisfied_blockers` lists C as pulled in by W.
#[test]
fn the_uninstall_retry_lists_the_parents_complete_mode_adds() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "dev-libs/W\n");
    add_ebuild(dir.path(), "dev-libs/A-1", "!dev-libs/C");
    add_ebuild(dir.path(), "dev-libs/C-1", "");
    add_installed(dir.path(), "dev-libs/C-1");
    add_world_parent(dir.path(), "dev-libs/W-1", "foo? ( dev-libs/C )");

    let (_, stderr) = streams(dir.path(), &["-pq", "dev-libs/A"]);
    assert_eq!(
        stderr,
        format!(
            "{ERROR}\n  (dev-libs/C-1:0/0::gentoo, installed) pulled in by\n    \
             dev-libs/C required by (dev-libs/W-1:0/0::gentoo, installed) USE=\"foo\"\n\n  \
             (dev-libs/A-1:0/0::gentoo, ebuild scheduled for merge) pulled in by\n    \
             dev-libs/A\n\n"
        )
    );
}

/// A merge that changes an installed version (A-0 -> A-1) puts
/// `_complete_graph` in complete mode from the start (complete_if_new_ver,
/// depgraph.py:8621-8694), so W's dependency on C is a `_parent_atoms`
/// pair of C, shown with its unevaluated atom (:10749-10756).
#[test]
fn complete_mode_parents_of_a_blocked_package_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "dev-libs/A\ndev-libs/W\n");
    add_ebuild(dir.path(), "dev-libs/A-1", "dev-libs/B");
    add_ebuild(dir.path(), "dev-libs/B-1", "!dev-libs/C");
    add_installed(dir.path(), "dev-libs/A-0");
    add_world_parent(dir.path(), "dev-libs/C-1", "");
    add_world_parent(dir.path(), "dev-libs/W-1", "dev-libs/C[foo?]");

    let (_, stderr) = streams(dir.path(), &["-pq", "dev-libs/A"]);
    assert_eq!(
        stderr,
        format!(
            "{ERROR}\n  (dev-libs/C-1:0/0::gentoo, installed) pulled in by\n    \
             dev-libs/C[foo?] (dev-libs/C[foo]) required by \
             (dev-libs/W-1:0/0::gentoo, installed) USE=\"foo\"\n\n  \
             (dev-libs/B-1:0/0::gentoo, ebuild scheduled for merge) pulled in by\n    \
             dev-libs/B required by (dev-libs/A-1:0/0::gentoo, ebuild scheduled for merge) \
             USE=\"\"\n\n"
        )
    );
}

/// An ebuild of `cat_pkg_ver` with the given EAPI, SLOT 0, KEYWORDS amd64.
fn add_ebuild_eapi(root: &Path, cat_pkg_ver: &str, eapi: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"{eapi}\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

/// dev-libs/A-1 (EAPI `eapi`) weakly blocks the installed dev-libs/C-1,
/// which is in both @system (the profile's packages file) and @selected.
fn system_and_world_blocked(root: &Path, eapi: &str) {
    base(root, "dev-libs/C\n");
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("etc/portage/make.profile/packages"),
        "*dev-libs/C\n",
    );
    add_ebuild_eapi(root, "dev-libs/A-1", eapi, "!dev-libs/C");
    add_ebuild_eapi(root, "dev-libs/C-1", eapi, "");
    add_installed(root, "dev-libs/C-1");
}

const A_PULLED_IN: &str = "\n  (dev-libs/A-1:0/0::gentoo, ebuild scheduled for merge) pulled in by\n    \
                           dev-libs/A\n\n";

/// `_serialize_tasks`' uninstall selection (depgraph.py:10064-10159): the
/// @system check runs only inside `if heuristic_overlap` (a blocker whose
/// EAPI has no strong blocks, :10066-10068, :10075) and only under
/// implicit_system_deps (:10112-10118). An EAPI 5 blocker skips it, so the
/// world check records `_blocked_world_pkgs[inst_pkg] = atom`
/// (:10137-10159) and C is listed as required by @selected.
#[test]
fn a_strong_blocks_eapi_skips_the_system_check_and_reaches_the_world_check() {
    let dir = tempfile::tempdir().unwrap();
    system_and_world_blocked(dir.path(), "5");

    let (_, stderr) = streams(dir.path(), &["-pq", "dev-libs/A"]);
    assert_eq!(
        stderr,
        format!(
            "{ERROR}\n  (dev-libs/C-1:0/0::gentoo, installed) pulled in by\n    \
             dev-libs/C required by @selected \n{A_PULLED_IN}"
        )
    );
}

/// Under EAPI 0 the blocker sets heuristic_overlap, so the @system check
/// (depgraph.py:10108-10128) refuses the uninstall before the world check
/// (:10137-10159): nothing records C in `_blocked_world_pkgs` and only A is
/// listed.
#[test]
fn a_heuristic_overlap_blocker_is_refused_by_the_system_check() {
    let dir = tempfile::tempdir().unwrap();
    system_and_world_blocked(dir.path(), "0");

    let (stdout, stderr) = streams(dir.path(), &["-pq", "dev-libs/A"]);
    assert_eq!(
        stdout,
        "[ebuild  N    ] dev-libs/A-1 \n\
         [blocks B     ] dev-libs/C (\"dev-libs/C\" is soft blocking dev-libs/A-1)\n"
    );
    assert_eq!(stderr, format!("{ERROR}{A_PULLED_IN}"));
}

/// --implicit-system-deps=n turns the @system check off
/// (`self._dynamic_config.myparams["implicit_system_deps"] and ...`,
/// depgraph.py:10112-10118; create_depgraph_params.py:120), so the EAPI 0
/// blocker reaches the world check (:10137-10159) and C is listed as
/// required by @selected.
#[test]
fn without_implicit_system_deps_the_world_check_lists_the_package() {
    let dir = tempfile::tempdir().unwrap();
    system_and_world_blocked(dir.path(), "0");

    let (_, stderr) = streams(
        dir.path(),
        &["-pq", "--implicit-system-deps=n", "dev-libs/A"],
    );
    assert_eq!(
        stderr,
        format!(
            "{ERROR}\n  (dev-libs/C-1:0/0::gentoo, installed) pulled in by\n    \
             dev-libs/C required by @selected \n{A_PULLED_IN}"
        )
    );
}

/// `_merge_order_bias` returns before sorting under --implicit-system-deps=n
/// (depgraph.py:9322-9323), so the leaves keep digraph insertion order (P
/// before Q); by default cmp_merge_preference puts Q, with two parents,
/// first (:9348-9350).
#[test]
fn without_implicit_system_deps_the_merge_order_is_not_biased() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "");
    add_ebuild(
        dir.path(),
        "dev-libs/X-1",
        "dev-libs/P dev-libs/Q dev-libs/W",
    );
    add_ebuild(dir.path(), "dev-libs/W-1", "dev-libs/Q");
    add_ebuild(dir.path(), "dev-libs/P-1", "");
    add_ebuild(dir.path(), "dev-libs/Q-1", "");

    let (stdout, _) = streams(
        dir.path(),
        &["-pq", "--implicit-system-deps=n", "dev-libs/X"],
    );
    assert_eq!(
        stdout,
        "[ebuild  N    ] dev-libs/P-1 \n[ebuild  N    ] dev-libs/Q-1 \n\
         [ebuild  N    ] dev-libs/W-1 \n[ebuild  N    ] dev-libs/X-1 \n"
    );
    let (stdout, _) = streams(dir.path(), &["-pq", "dev-libs/X"]);
    assert_eq!(
        stdout,
        "[ebuild  N    ] dev-libs/Q-1 \n[ebuild  N    ] dev-libs/P-1 \n\
         [ebuild  N    ] dev-libs/W-1 \n[ebuild  N    ] dev-libs/X-1 \n"
    );
}

/// A run with both a slot conflict and an unsolvable blocker:
/// `_serialize_tasks` raises on the blockers first (depgraph.py:10434-10445,
/// before the slot conflict check at :10447-10451), caching the list with
/// the blockers appended (:10425). display_problems then shows the slot
/// collision notice and `_show_unsatisfied_blockers` (:11274-11281), so the
/// list ends with the `[blocks B]` line and stderr ends with the blocker
/// report. The installed X built against D:0/1= has no visible ebuild to
/// rebuild with, so the update to D-2 leaves the conflict unsolved.
#[test]
fn a_slot_conflict_run_with_a_blocker_shows_the_blocker() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "dev-libs/X\ndev-libs/C\n");
    let repo = dir.path().join("var/db/repos/gentoo");
    write(
        &repo.join("dev-libs/A/A-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"+foo\"\n\
         RDEPEND=\">=dev-libs/D-2 foo? ( !dev-libs/C )\"\n",
    );
    write(
        &repo.join("dev-libs/D/D-2.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0/2\"\nKEYWORDS=\"amd64\"\n",
    );
    write(
        &repo.join("dev-libs/D/D-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0/1\"\nKEYWORDS=\"amd64\"\n",
    );
    add_ebuild(dir.path(), "dev-libs/C-1", "");
    write(
        &repo.join("dev-libs/X/X-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"~amd64\"\nRDEPEND=\"dev-libs/D:=\"\n",
    );
    add_installed(dir.path(), "dev-libs/C-1");
    let x = dir.path().join("var/db/pkg/dev-libs/X-1");
    add_installed(dir.path(), "dev-libs/X-1");
    write(&x.join("RDEPEND"), "dev-libs/D:0/1=\n");
    let d = dir.path().join("var/db/pkg/dev-libs/D-1");
    add_installed(dir.path(), "dev-libs/D-1");
    write(&d.join("SLOT"), "0/1\n");

    let (stdout, stderr) = streams(dir.path(), &["-pN", "dev-libs/A"]);
    assert!(
        stdout.ends_with(
            "[ebuild  N     ] dev-libs/A-1  USE=\"foo\" \n\
             [blocks B      ] dev-libs/C (\"dev-libs/C\" is soft blocking dev-libs/A-1)\n"
        ),
        "{stdout}"
    );
    assert!(!stdout.contains("] !dev-libs/C"), "{stdout}");
    assert!(
        stderr.contains(&format!(
            "{ERROR}\n  (dev-libs/C-1:0/0::gentoo, installed) pulled in by\n    \
             dev-libs/C required by @selected \n\n"
        )),
        "{stderr}"
    );
    assert!(stderr.ends_with(DOCS), "{stderr}");
}

/// A strong blocker is refused before the world check (forbid_overlap,
/// :10072-10073), so nothing records the installed package in
/// `_blocked_world_pkgs` and only the merge holding the blocker is listed.
#[test]
fn a_strong_blocker_lists_only_the_merge_that_holds_it() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path(), "dev-libs/H\n");
    add_ebuild(dir.path(), "dev-libs/G-1", "!!dev-libs/H");
    add_ebuild(dir.path(), "dev-libs/H-1", "");
    add_installed(dir.path(), "dev-libs/H-1");

    let (stdout, stderr) = streams(dir.path(), &["-pq", "dev-libs/G"]);
    assert_eq!(
        stdout,
        "[ebuild  N    ] dev-libs/G-1 \n\
         [blocks B     ] dev-libs/H (\"dev-libs/H\" is hard blocking dev-libs/G-1)\n"
    );
    assert_eq!(
        stderr,
        format!(
            "{ERROR}\n  (dev-libs/G-1:0/0::gentoo, ebuild scheduled for merge) pulled in by\n    \
             dev-libs/G\n\n"
        )
    );
}
