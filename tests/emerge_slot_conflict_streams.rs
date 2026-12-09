//! `emerge --pretend`'s slot conflict report: `depgraph.display_problems`
//! writes `_show_slot_collision_notice` (`_emerge/depgraph.py:1727-1787`) first,
//! the text of `slot_conflict_handler` (`_emerge/resolver/slot_collision.py`),
//! after the merge list `_resolve` serialized before failing on the conflict.
//! The cases are those of `portage/tests/resolver/test_slot_collisions.py`;
//! each expected output is emerge's own for the same tree.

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
/// their metadata variables, and the installed packages' vdb entries.
fn tree(root: &Path, ebuilds: &[(&str, &[(&str, &str)])], installed: &[(&str, &[(&str, &str)])]) {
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
    for (cpv, vars) in installed {
        let dir = root.join("var/db/pkg").join(cpv);
        write(&dir.join("repository"), "test_repo\n");
        for (key, value) in *vars {
            write(&dir.join(key), &format!("{value}\n"));
        }
    }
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
/// theseus/legacy/portage_adapter.py: `/tmp/theseus-trees/<sha256 of the
/// case>[:16]`). Portage iterates `_parent_atoms` and the handler's sets in
/// hash order, and `Package._hash_key` holds EROOT, so a case whose parents
/// print in set order is pinned at the path emerge ran it at. Removed on drop.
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

/// `slot_conflict_handler` (`_emerge/resolver/slot_collision.py`): the K ebuild
/// (`[foo=]` from M) and the installed K (`[-foo]` from L) share sci-libs/K:0;
/// `_check_configuration` / `_check_solution` find one solution, and
/// `need_config_change` ends backtracking on it (`_emerge/depgraph.py:11849-11863`).
/// test_slot_collisions.py: sci-libs/L and sci-libs/M.
#[test]
fn a_use_conflict_with_an_installed_instance_suggests_use_changes() {
    let dir = FixedRoot::new("b47f3735c416c3bc");
    tree(
        dir.path(),
        &[
            (
                "sci-libs/K-1",
                &[
                    ("IUSE", "+foo"),
                    ("EAPI", "1"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sci-libs/L-1",
                &[
                    ("DEPEND", "sci-libs/K[-foo]"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sci-libs/M-1",
                &[
                    ("DEPEND", "sci-libs/K[foo=]"),
                    ("IUSE", "+foo"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[
            (
                "sci-libs/K-1",
                &[("IUSE", "foo"), ("USE", ""), ("EAPI", "0"), ("SLOT", "0")],
            ),
            (
                "sci-libs/L-1",
                &[("DEPEND", "sci-libs/K[-foo]"), ("EAPI", "0"), ("SLOT", "0")],
            ),
        ],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "sci-libs/L", "sci-libs/M"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild   R    ] sci-libs/K-1  USE=\"foo*\" \n[ebuild   R    ] sci-libs/L-1 \n[ebuild  N     ] sci-libs/M-1  USE=\"foo\" \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\nsci-libs/K:0\n\n  (sci-libs/K-1:0/0::test_repo, ebuild scheduled for merge) USE=\"foo\" pulled in by\n    sci-libs/K[foo=] required by (sci-libs/M-1:0/0::test_repo, ebuild scheduled for merge) USE=\"foo\"\n               ^^^^                                                                                  \n\n  (sci-libs/K-1:0/0::test_repo, installed) USE=\"-foo\" pulled in by\n    sci-libs/K[-foo] required by (sci-libs/L-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n               ^^^^                                                                               \n\n\nIt might be possible to solve this slot collision\nby applying all of the following changes:\n   - sci-libs/K-1 (Change USE: -foo)\n   - sci-libs/M-1 (Change USE: -foo)\n\n"
    );
}

/// test_slot_collisions.py's app-misc/E and app-misc/F: `dev-libs/E[foo?]` with
/// foo off and `=dev-libs/E-1` conflict; no USE change solves it
/// (`_check_configuration` rejects the version range), so the package.mask
/// advice and the --backtrack hint of a run that could not backtrack follow
/// (`_show_slot_collision_notice`, `_emerge/depgraph.py:1727-1787`).
#[test]
fn a_conditional_use_dep_conflict_backtracks_and_explains_without_a_solution() {
    let dir = FixedRoot::new("2b56d8bdabef77ba");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/E-1",
                &[("EAPI", "0"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "dev-libs/E-2",
                &[
                    ("IUSE", "foo"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/E-1",
                &[
                    ("RDEPEND", "dev-libs/E[foo?]"),
                    ("IUSE", "foo"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/F-1",
                &[
                    ("RDEPEND", "=dev-libs/E-1"),
                    ("IUSE", "foo"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "=app-misc/E-1", "=app-misc/F-1"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 3/20).\n\n[ebuild  N     ] dev-libs/E-1 \n[ebuild  N     ] dev-libs/E-2  USE=\"-foo\" \n[ebuild  N     ] app-misc/E-1  USE=\"-foo\" \n[ebuild  N     ] app-misc/F-1  USE=\"-foo\" \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\ndev-libs/E:0\n\n  (dev-libs/E-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    =dev-libs/E-1 required by (app-misc/F-1:0/0::test_repo, ebuild scheduled for merge) USE=\"-foo\"\n    ^           ^                                                                                  \n\n  (dev-libs/E-2:0/0::test_repo, ebuild scheduled for merge) USE=\"-foo\" pulled in by\n    dev-libs/E[foo?] required by (app-misc/E-1:0/0::test_repo, ebuild scheduled for merge) USE=\"-foo\"\n               ^^^^                                                                                   \n\n\nIt may be possible to solve this problem by using package.mask to\nprevent one of those packages from being selected. However, it is also\npossible that conflicting dependencies exist such that they are\nimpossible to satisfy simultaneously.  If such a conflict exists in\nthe dependencies of two different packages, then those packages can\nnot be installed simultaneously. You may want to try a larger value of\nthe --backtrack option, such as --backtrack=30, in order to see if\nthat will solve this conflict automatically.\n\nFor more information, see MASKED PACKAGES section in the emerge man\npage or refer to the Gentoo Handbook.\n\n"
    );
}

/// AtomArg parents print as `f"{atom} (Argument)"`
/// (`_prepare_conflict_msg_and_check_for_specificity`); the sub-slot atoms of
/// test_slot_collisions.py's dev-lang/perl case.
#[test]
fn argument_parents_are_listed_as_arguments() {
    let dir = FixedRoot::new("16523da0600596a2");
    tree(
        dir.path(),
        &[
            (
                "dev-lang/perl-5.12",
                &[("SLOT", "0/5.12"), ("EAPI", "5"), ("KEYWORDS", "x86")],
            ),
            (
                "dev-lang/perl-5.16",
                &[("SLOT", "0/5.16"), ("EAPI", "5"), ("KEYWORDS", "x86")],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &[
            "-p",
            "dev-lang/perl:0/5.12",
            "dev-lang/perl:0/5.16",
            "=dev-lang/perl-5.12*",
        ],
    );
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 2/20).\n\n[ebuild  N     ] dev-lang/perl-5.12 \n[ebuild  N     ] dev-lang/perl-5.16 \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\ndev-lang/perl:0\n\n  (dev-lang/perl-5.12:0/5.12::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    =dev-lang/perl-5.12* (Argument)\n    dev-lang/perl:0/5.12 (Argument)\n\n  (dev-lang/perl-5.16:0/5.16::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    dev-lang/perl:0/5.16 (Argument)\n\n\nIt may be possible to solve this problem by using package.mask to\nprevent one of those packages from being selected. However, it is also\npossible that conflicting dependencies exist such that they are\nimpossible to satisfy simultaneously.  If such a conflict exists in\nthe dependencies of two different packages, then those packages can\nnot be installed simultaneously. You may want to try a larger value of\nthe --backtrack option, such as --backtrack=30, in order to see if\nthat will solve this conflict automatically.\n\nFor more information, see MASKED PACKAGES section in the emerge man\npage or refer to the Gentoo Handbook.\n\n"
    );
}

/// test_slot_collisions.py's sys-libs/A..F: a "use" collision reason keeps every
/// parent (`selected_for_display`), unconditional USE deps first, and
/// `highlight_violations` marks the violated flags.
#[test]
fn use_violations_list_every_parent_and_mark_the_violated_flags() {
    let dir = FixedRoot::new("46d8ca65ca27849b");
    tree(
        dir.path(),
        &[
            (
                "sys-libs/A-1",
                &[
                    ("RDEPEND", "foo? ( sys-libs/J[foo=] )"),
                    ("IUSE", "+foo"),
                    ("EAPI", "4"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-libs/B-1",
                &[
                    ("RDEPEND", "bar? ( sys-libs/J[bar=] )"),
                    ("IUSE", "+bar"),
                    ("EAPI", "4"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-libs/C-1",
                &[
                    ("RDEPEND", "sys-libs/J[bar]"),
                    ("EAPI", "4"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-libs/D-1",
                &[
                    ("RDEPEND", "sys-libs/J[bar?]"),
                    ("IUSE", "bar"),
                    ("EAPI", "4"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-libs/E-1",
                &[
                    ("RDEPEND", "sys-libs/J[foo(+)?]"),
                    ("IUSE", "+foo"),
                    ("EAPI", "4"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-libs/F-1",
                &[
                    ("RDEPEND", "sys-libs/J[foo(+)]"),
                    ("EAPI", "4"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-libs/J-1",
                &[
                    ("IUSE", "+foo"),
                    ("EAPI", "4"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-libs/J-2",
                &[
                    ("IUSE", "+bar"),
                    ("EAPI", "4"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &[
            "-p",
            "--autounmask=n",
            "sys-libs/A",
            "sys-libs/B",
            "sys-libs/C",
            "sys-libs/D",
            "sys-libs/E",
            "sys-libs/F",
        ],
    );
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 2/20).\n\n[ebuild  N     ] sys-libs/J-2  USE=\"bar\" \n[ebuild  N     ] sys-libs/J-1  USE=\"foo\" \n[ebuild  N     ] sys-libs/A-1  USE=\"foo\" \n[ebuild  N     ] sys-libs/B-1  USE=\"bar\" \n[ebuild  N     ] sys-libs/C-1 \n[ebuild  N     ] sys-libs/D-1  USE=\"-bar\" \n[ebuild  N     ] sys-libs/E-1  USE=\"foo\" \n[ebuild  N     ] sys-libs/F-1 \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\nsys-libs/J:0\n\n  (sys-libs/J-2:0/0::test_repo, ebuild scheduled for merge) USE=\"bar\" pulled in by\n    sys-libs/J[bar?] required by (sys-libs/D-1:0/0::test_repo, ebuild scheduled for merge) USE=\"-bar\"\n               ^^^^                                                                                   \n    sys-libs/J[bar] required by (sys-libs/C-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n               ^^^                                                                               \n    sys-libs/J[bar=] required by (sys-libs/B-1:0/0::test_repo, ebuild scheduled for merge) USE=\"bar\"\n               ^^^^                                                                                  \n\n  (sys-libs/J-1:0/0::test_repo, ebuild scheduled for merge) USE=\"foo\" pulled in by\n    sys-libs/J[foo=] required by (sys-libs/A-1:0/0::test_repo, ebuild scheduled for merge) USE=\"foo\"\n               ^^^^                                                                                  \n\n\nIt may be possible to solve this problem by using package.mask to\nprevent one of those packages from being selected. However, it is also\npossible that conflicting dependencies exist such that they are\nimpossible to satisfy simultaneously.  If such a conflict exists in\nthe dependencies of two different packages, then those packages can\nnot be installed simultaneously. You may want to try a larger value of\nthe --backtrack option, such as --backtrack=30, in order to see if\nthat will solve this conflict automatically.\n\nFor more information, see MASKED PACKAGES section in the emerge man\npage or refer to the Gentoo Handbook.\n\n"
    );
}

/// test_slot_collisions.py's app-misc/X-1 / Y-1: a "version" collision reason
/// marks the operator and the version (`highlight_violations`); the
/// backtracker explores both `_slot_confict_backtrack` choices.
#[test]
fn a_version_conflict_marks_the_operator_and_version() {
    let dir = FixedRoot::new("bd35f9b5715d9610");
    tree(
        dir.path(),
        &[
            (
                "app-misc/Z-1",
                &[("EAPI", "0"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app-misc/Z-2",
                &[("EAPI", "0"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app-misc/X-1",
                &[
                    ("DEPEND", "=app-misc/Z-2"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/Y-1",
                &[
                    ("DEPEND", "=app-misc/Z-1"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "=app-misc/X-1", "=app-misc/Y-1"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 4/20).\n\n[ebuild  N     ] app-misc/Z-1 \n[ebuild  N     ] app-misc/Z-2 \n[ebuild  N     ] app-misc/X-1 \n[ebuild  N     ] app-misc/Y-1 \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\napp-misc/Z:0\n\n  (app-misc/Z-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    =app-misc/Z-1 required by (app-misc/Y-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    ^           ^                                                                              \n\n  (app-misc/Z-2:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    =app-misc/Z-2 required by (app-misc/X-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    ^           ^                                                                              \n\n\nIt may be possible to solve this problem by using package.mask to\nprevent one of those packages from being selected. However, it is also\npossible that conflicting dependencies exist such that they are\nimpossible to satisfy simultaneously.  If such a conflict exists in\nthe dependencies of two different packages, then those packages can\nnot be installed simultaneously. You may want to try a larger value of\nthe --backtrack option, such as --backtrack=30, in order to see if\nthat will solve this conflict automatically.\n\nFor more information, see MASKED PACKAGES section in the emerge man\npage or refer to the Gentoo Handbook.\n\n"
    );
}

/// The installed Z-1 (no ebuild) and the Z-2 ebuild conflict:
/// `_slot_confict_backtrack` records the installed Package instance
/// (`backtracking.py` `_feedback_slot_conflict` masks it, not an ebuild of the
/// same cpv), and the 4 backtracks match emerge.
#[test]
fn the_installed_instance_of_a_conflict_is_masked_by_the_backtracker() {
    let dir = FixedRoot::new("61ff08fe459110a1");
    tree(
        dir.path(),
        &[
            (
                "app-misc/Z-2",
                &[("EAPI", "7"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app-misc/Y-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "=app-misc/Z-1"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/X-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "=app-misc/Z-2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[("app-misc/Z-1", &[("EAPI", "7"), ("SLOT", "0")])],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "=app-misc/X-1", "=app-misc/Y-1"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 4/20).\n\n[ebuild     U  ] app-misc/Z-2 [1]\n[ebuild  N     ] app-misc/X-1 \n[ebuild  N     ] app-misc/Y-1 \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\napp-misc/Z:0\n\n  (app-misc/Z-1:0/0::test_repo, installed) USE=\"\" pulled in by\n    =app-misc/Z-1 required by (app-misc/Y-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    ^           ^                                                                              \n\n  (app-misc/Z-2:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    =app-misc/Z-2 required by (app-misc/X-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    ^           ^                                                                              \n\n\nIt may be possible to solve this problem by using package.mask to\nprevent one of those packages from being selected. However, it is also\npossible that conflicting dependencies exist such that they are\nimpossible to satisfy simultaneously.  If such a conflict exists in\nthe dependencies of two different packages, then those packages can\nnot be installed simultaneously. You may want to try a larger value of\nthe --backtrack option, such as --backtrack=30, in order to see if\nthat will solve this conflict automatically.\n\nFor more information, see MASKED PACKAGES section in the emerge man\npage or refer to the Gentoo Handbook.\n\n"
    );
}

/// `_show_slot_collision_notice`: `elif "--quiet" not in myopts` guards the
/// package.mask advice.
#[test]
fn quiet_drops_the_package_mask_advice() {
    let dir = FixedRoot::new("b94fe74404e8b1cb");
    tree(
        dir.path(),
        &[
            (
                "app-misc/Z-1",
                &[("EAPI", "0"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app-misc/Z-2",
                &[("EAPI", "0"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app-misc/X-1",
                &[
                    ("DEPEND", "=app-misc/Z-2"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/Y-1",
                &[
                    ("DEPEND", "=app-misc/Z-1"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-pq", "=app-misc/X-1", "=app-misc/Y-1"]);
    assert_eq!(
        stdout,
        "[ebuild  N    ] app-misc/Z-1 \n[ebuild  N    ] app-misc/Z-2 \n[ebuild  N    ] app-misc/X-1 \n[ebuild  N    ] app-misc/Y-1 \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\napp-misc/Z:0\n\n  (app-misc/Z-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    =app-misc/Z-1 required by (app-misc/Y-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    ^           ^                                                                              \n\n  (app-misc/Z-2:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    =app-misc/Z-2 required by (app-misc/X-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    ^           ^                                                                              \n\n\n"
    );
}

/// `backtrack_opt == 0` leaves out the --backtrack=30 hint
/// (`_show_slot_collision_notice`).
#[test]
fn backtrack_zero_drops_the_backtrack_hint() {
    let dir = FixedRoot::new("c2ce5e79b77f4ccb");
    tree(
        dir.path(),
        &[
            (
                "app-misc/Z-1",
                &[("EAPI", "0"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app-misc/Z-2",
                &[("EAPI", "0"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app-misc/X-1",
                &[
                    ("DEPEND", "=app-misc/Z-2"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/Y-1",
                &[
                    ("DEPEND", "=app-misc/Z-1"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "--backtrack=0", "=app-misc/X-1", "=app-misc/Y-1"],
    );
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/0).\n\n[ebuild  N     ] app-misc/Z-1 \n[ebuild  N     ] app-misc/Z-2 \n[ebuild  N     ] app-misc/X-1 \n[ebuild  N     ] app-misc/Y-1 \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\napp-misc/Z:0\n\n  (app-misc/Z-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    =app-misc/Z-1 required by (app-misc/Y-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    ^           ^                                                                              \n\n  (app-misc/Z-2:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by\n    =app-misc/Z-2 required by (app-misc/X-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n    ^           ^                                                                              \n\n\nIt may be possible to solve this problem by using package.mask to\nprevent one of those packages from being selected. However, it is also\npossible that conflicting dependencies exist such that they are\nimpossible to satisfy simultaneously.  If such a conflict exists in\nthe dependencies of two different packages, then those packages can\nnot be installed simultaneously.\n\nFor more information, see MASKED PACKAGES section in the emerge man\npage or refer to the Gentoo Handbook.\n\n"
    );
}

/// test_slot_collisions.py's dev-libs/A..D (bug 474264): the installed A-1
/// (USE=foo) pulled in by C's `dev-libs/A[foo]` conflicts with the A-1
/// ebuild; the handler's solution enables foo on A and D. Only stderr is
/// compared: the merge list order of this graph (an installed and an ebuild
/// instance of the same cpv) is not ported.
#[test]
fn an_installed_instance_with_another_use_is_reported_next_to_the_ebuild() {
    let dir = FixedRoot::new("d96db4cca2ac2781");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/A-1",
                &[
                    ("PDEPEND", "foo? ( dev-libs/B )"),
                    ("IUSE", "foo"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/B-1",
                &[
                    ("IUSE", "foo"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/C-1",
                &[
                    ("DEPEND", "dev-libs/A[foo]"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/D-1",
                &[
                    ("DEPEND", "dev-libs/A[foo=] dev-libs/B[foo=]"),
                    ("IUSE", "foo"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[
            (
                "dev-libs/A-1",
                &[
                    ("PDEPEND", "foo? ( dev-libs/B )"),
                    ("IUSE", "foo"),
                    ("USE", "foo"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "dev-libs/B-1",
                &[
                    ("IUSE", "foo"),
                    ("USE", "foo"),
                    ("EAPI", "0"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "dev-libs/C-1",
                &[("DEPEND", "dev-libs/A[foo]"), ("EAPI", "2"), ("SLOT", "0")],
            ),
            (
                "dev-libs/D-1",
                &[
                    ("DEPEND", "dev-libs/A[foo=] dev-libs/B[foo=]"),
                    ("IUSE", "foo"),
                    ("USE", "foo"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                ],
            ),
        ],
    );
    let (_, stderr) = streams(
        dir.path(),
        &[
            "-p",
            "--autounmask=n",
            "dev-libs/A",
            "dev-libs/B",
            "dev-libs/C",
            "dev-libs/D",
        ],
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\ndev-libs/A:0\n\n  (dev-libs/A-1:0/0::test_repo, ebuild scheduled for merge) USE=\"-foo\" pulled in by\n    dev-libs/A (Argument)\n    dev-libs/A[foo=] required by (dev-libs/D-1:0/0::test_repo, ebuild scheduled for merge) USE=\"-foo\"\n               ^^^^                                                                                   \n\n  (dev-libs/A-1:0/0::test_repo, installed) USE=\"foo\" pulled in by\n    dev-libs/A[foo] required by (dev-libs/C-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n               ^^^                                                                               \n\n\nIt might be possible to solve this slot collision\nby applying all of the following changes:\n   - dev-libs/A-1 (Change USE: +foo)\n   - dev-libs/D-1 (Change USE: +foo)\n\n"
    );
}

/// _backtrack_depgraph (depgraph.py:12420-12439): a failed run that
/// backtracked, even only through the resolver's own retries, is reported
/// from get_best_run's rerun with allow_backtracking=False, so the advice
/// suggests a larger --backtrack (depgraph.py:1765-1773).
#[test]
fn a_conflict_reached_by_backtracking_suggests_a_larger_backtrack() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "media-libs/core-2",
                &[
                    ("BDEPEND", "<media-libs/foo-1.5"),
                    ("EAPI", "7"),
                    ("IUSE", "+gtk"),
                    (
                        "RDEPEND",
                        "gtk? ( <media-libs/foo-2[ssl(+)] ) || ( =sys-apps/bar-2 >=sys-apps/bar-2[ipv6(+)] )",
                    ),
                    ("KEYWORDS", "x86"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "media-libs/foo-1",
                &[
                    ("EAPI", "8"),
                    ("KEYWORDS", "~x86"),
                    ("RDEPEND", "|| ( sys-apps/bar sys-apps/bar ) sys-apps/bar"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "media-libs/foo-2",
                &[
                    (
                        "BDEPEND",
                        "|| ( sys-apps/bar sys-apps/bar ) !!sys-apps/bar || ( >=media-libs/core-2:1 =sys-apps/bar-1.5 )",
                    ),
                    ("EAPI", "6"),
                    (
                        "RDEPEND",
                        "=media-libs/core-1.5 || ( sys-apps/bar media-libs/core[gtk?] ) || ( =media-libs/core-3 sys-apps/bar[-ssl] )",
                    ),
                    ("KEYWORDS", "x86"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "media-libs/foo-2-r1",
                &[
                    ("BDEPEND", "|| ( >=media-libs/core-2:= sys-apps/bar )"),
                    ("EAPI", "7"),
                    ("SLOT", "0/2"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-apps/bar-1",
                &[
                    ("EAPI", "8"),
                    ("PDEPEND", "<media-libs/core-1.5[qt]"),
                    ("SLOT", "0/1"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sys-apps/bar-1.5",
                &[
                    ("EAPI", "8"),
                    (
                        "RDEPEND",
                        "|| ( media-libs/foo =media-libs/foo-2 ) >=media-libs/foo-2 !media-libs/core:1",
                    ),
                    ("KEYWORDS", "x86"),
                    ("SLOT", "0"),
                ],
            ),
        ],
        &[(
            "media-libs/foo-1",
            &[
                ("COUNTER", "1"),
                ("EAPI", "8"),
                ("SLOT", "0"),
                ("RDEPEND", "|| ( sys-apps/bar sys-apps/bar ) sys-apps/bar"),
            ],
        )],
    );

    let (stdout, stderr) = streams(
        dir.path(),
        &["--pretend", "media-libs/foo", "media-libs/core"],
    );

    assert!(stdout.contains("(backtrack: 1/20)"), "{stdout}");
    assert!(
        stderr.contains(
            "the dependencies of two different packages, then those packages can\n\
             not be installed simultaneously. You may want to try a larger value of\n\
             the --backtrack option, such as --backtrack=30, in order to see if\n\
             that will solve this conflict automatically.\n"
        ),
        "{stderr}"
    );
}

/// An `|| ( dev-libs/b[x] dev-libs/e )` choice satisfied only by the
/// installed b-1 (USE=x) while c's `dev-libs/b[-x]` put the b-1 ebuild in
/// the graph: `_dep_check_composite_db._visible` (_emerge/depgraph.py:
/// 12123-12131) keeps the installed b-1 visible because the graph's b-1 does
/// not match the atom, so dep_zapdeps takes the choice and `_add_pkg` puts
/// both instances in b:0. `_solve_non_slot_operator_slot_conflicts`
/// (:1789-2097) cannot drop either (each has a parent only it matches), so
/// the run ends on the slot conflict: with --backtrack=0 it is reported,
/// otherwise `_feedback_slot_conflict` masks the installed b-1 and the
/// rerun takes dev-libs/e (backtrack: 1/20).
#[test]
fn an_or_choice_on_an_installed_instance_conflicts_and_backtracks() {
    let dir = FixedRoot::new("t60-or-installed-use-conflict");
    tree(
        dir.path(),
        &[
            (
                "dev-libs/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "|| ( dev-libs/b[x] dev-libs/e ) dev-libs/c"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/b-1",
                &[("EAPI", "7"), ("IUSE", "x"), ("KEYWORDS", "x86")],
            ),
            (
                "dev-libs/c-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "dev-libs/b[-x]"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            ("dev-libs/e-1", &[("EAPI", "7"), ("KEYWORDS", "x86")]),
        ],
        &[(
            "dev-libs/b-1",
            &[("EAPI", "7"), ("IUSE", "x"), ("USE", "x"), ("SLOT", "0")],
        )],
    );

    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-libs/a"]);
    assert!(
        stdout.ends_with(
            "Dependency resolution took ? s (backtrack: 1/20).\n\n\
             [ebuild   R    ] dev-libs/b-1  USE=\"-x*\" \n\
             [ebuild  N     ] dev-libs/e-1 \n\
             [ebuild  N     ] dev-libs/c-1 \n\
             [ebuild  N     ] dev-libs/a-1 \n"
        ),
        "{stdout}"
    );
    assert_eq!(stderr, "");

    let (stdout, stderr) = streams(dir.path(), &["-p", "--backtrack=0", "dev-libs/a"]);
    assert!(
        stdout.ends_with(
            "Dependency resolution took ? s (backtrack: 0/0).\n\n\
             [ebuild   R    ] dev-libs/b-1  USE=\"-x*\" \n\
             [ebuild  N     ] dev-libs/c-1 \n\
             [ebuild  N     ] dev-libs/a-1 \n"
        ),
        "{stdout}"
    );
    assert!(
        stderr.starts_with(
            "\n!!! Multiple package instances within a single package slot have been pulled\n\
             !!! into the dependency graph, resulting in a slot conflict:\n\ndev-libs/b:0\n"
        ),
        "{stderr}"
    );
}
