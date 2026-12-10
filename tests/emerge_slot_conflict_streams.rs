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
/// ebuild; the handler's solution enables foo on A and D. The installed A-1
/// and the A-1 ebuild are two digraph nodes (Package._hash_key holds the
/// type name, Package.py:276-325): C-1's edge goes to the installed one,
/// whose PDEPEND (USE=foo) pulls in B-1 once complete_if_new_use turns
/// complete mode on (depgraph.py:8635-8692), so B-1 has two parents and
/// cmp_merge_preference lists it first (depgraph.py:9330-9348), and C-1
/// waits for the installed node, which waits for B-1.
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
    let (stdout, stderr) = streams(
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
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild   R    ] dev-libs/B-1  USE=\"-foo*\" \n[ebuild   R    ] dev-libs/A-1  USE=\"-foo*\" \n[ebuild   R    ] dev-libs/D-1  USE=\"-foo*\" \n[ebuild   R    ] dev-libs/C-1 \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\ndev-libs/A:0\n\n  (dev-libs/A-1:0/0::test_repo, ebuild scheduled for merge) USE=\"-foo\" pulled in by\n    dev-libs/A (Argument)\n    dev-libs/A[foo=] required by (dev-libs/D-1:0/0::test_repo, ebuild scheduled for merge) USE=\"-foo\"\n               ^^^^                                                                                   \n\n  (dev-libs/A-1:0/0::test_repo, installed) USE=\"foo\" pulled in by\n    dev-libs/A[foo] required by (dev-libs/C-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n               ^^^                                                                               \n\n\nIt might be possible to solve this slot collision\nby applying all of the following changes:\n   - dev-libs/A-1 (Change USE: +foo)\n   - dev-libs/D-1 (Change USE: +foo)\n\n"
    );
}

/// test_slot_collisions.py's "Avoid duplicates" case (`--update
/// --complete-graph sci-libs/P sci-libs/Q:2`): the installed Q-2 argument's
/// PDEPEND `sci-libs/Q:1[bar?,foo?]` (built USE bar foo) keeps the installed
/// Q-1, which P-1's `sci-libs/Q:1[foo=]` replaces with the Q-1 ebuild. Both
/// Q-1 instances are in the graph, so the slot conflict `_resolve` fails on
/// still has its merge list (`_serialized_tasks_cache`, depgraph.py:
/// 10440-10449), the Q-1 reinstall before P-1.
#[test]
fn a_complete_graph_conflict_keeps_the_merge_list() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "sci-libs/Q-1",
                &[
                    ("SLOT", "1"),
                    ("IUSE", "+bar foo"),
                    ("EAPI", "1"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sci-libs/Q-2",
                &[
                    ("SLOT", "2"),
                    ("IUSE", "+bar +foo"),
                    ("EAPI", "2"),
                    ("PDEPEND", "sci-libs/Q:1[bar?,foo?]"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "sci-libs/P-1",
                &[
                    ("DEPEND", "sci-libs/Q:1[foo=]"),
                    ("IUSE", "foo"),
                    ("EAPI", "2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[
            (
                "sci-libs/Q-1",
                &[
                    ("SLOT", "1"),
                    ("IUSE", "+bar +foo"),
                    ("USE", "bar foo"),
                    ("EAPI", "1"),
                ],
            ),
            (
                "sci-libs/Q-2",
                &[
                    ("SLOT", "2"),
                    ("IUSE", "+bar +foo"),
                    ("USE", "bar foo"),
                    ("EAPI", "2"),
                    ("PDEPEND", "sci-libs/Q:1[bar?,foo?]"),
                ],
            ),
        ],
    );
    let (stdout, stderr) = streams(
        dir.path(),
        &[
            "-p",
            "--update",
            "--complete-graph",
            "--autounmask=n",
            "sci-libs/P",
            "sci-libs/Q:2",
        ],
    );
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild   R    ] sci-libs/Q-1  USE=\"-foo*\" \n[ebuild  N     ] sci-libs/P-1  USE=\"-foo\" \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Multiple package instances within a single package slot have been pulled\n!!! into the dependency graph, resulting in a slot conflict:\n\nsci-libs/Q:1\n\n  (sci-libs/Q-1:1/1::test_repo, ebuild scheduled for merge) USE=\"bar -foo\" pulled in by\n    sci-libs/Q:1[foo=] required by (sci-libs/P-1:0/0::test_repo, ebuild scheduled for merge) USE=\"-foo\"\n                 ^^^^                                                                                   \n\n  (sci-libs/Q-1:1/1::test_repo, installed) USE=\"bar foo\" pulled in by\n    sci-libs/Q:1[bar?,foo?] required by (sci-libs/Q-2:2/2::test_repo, installed) USE=\"bar foo\"\n                      ^^^^                                                                     \n\n\nIt might be possible to solve this slot collision\nby applying one of the following solutions:\n   - sci-libs/Q-1 (Change USE: +foo)\n   - sci-libs/P-1 (Change USE: +foo)\n\n"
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

/// `_process_slot_conflicts` (`_emerge/depgraph.py:2143-2144`) sends every
/// conflict of the package tracker to `_process_slot_conflict`, in the order
/// the tracker met them (`PackageTracker.conflicts`, the cps of
/// `_multi_pkgs` in the order each got its second package), and
/// `Backtracker._feedback_slot_conflicts` (`resolver/backtracking.py:178-183`)
/// creates nodes for the first one only. x-1's `>=app-misc/z-2` meets t-1's
/// `=app-misc/z-1` before its `>=app-misc/a-2` meets `=app-misc/a-1`, so the
/// z conflict is explored first: masking z-1 leaves t-1 missing, t-0.9
/// conflicts on a, and its two nodes and the z-2 node follow; emerge's own
/// run takes 8 backtracks (6 when the a conflict was taken first).
#[test]
fn several_slot_conflicts_backtrack_on_the_first_one_the_tracker_met() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app-misc/t-1",
                &[
                    ("EAPI", "8"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "app-misc/x =app-misc/a-1 =app-misc/z-1"),
                ],
            ),
            (
                "app-misc/t-0.9",
                &[
                    ("EAPI", "8"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "app-misc/x =app-misc/a-1"),
                ],
            ),
            (
                "app-misc/x-1",
                &[
                    ("EAPI", "8"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", ">=app-misc/z-2 >=app-misc/a-2"),
                ],
            ),
            ("app-misc/a-1", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
            ("app-misc/a-2", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
            ("app-misc/z-1", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
            ("app-misc/z-2", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/t"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 8/20).\n\n\
         [ebuild  N     ] app-misc/a-1 \n\
         [ebuild  N     ] app-misc/z-1 \n\
         [ebuild  N     ] app-misc/z-2 \n\
         [ebuild  N     ] app-misc/a-2 \n\
         [ebuild  N     ] app-misc/x-1 \n\
         [ebuild  N     ] app-misc/t-1 \n"
    );
    let z = stderr.find("app-misc/z:0\n").expect(&stderr);
    let a = stderr.find("app-misc/a:0\n").expect(&stderr);
    assert!(z < a, "{stderr}");
}

/// `_solve_non_slot_operator_slot_conflicts` (`_emerge/depgraph.py:1789-2121`)
/// keeps every package some parent atom matches alone (`forced`): p1-1's
/// `>=app-misc/c-2` matches only the c-3 ebuild and p2-1's `<app-misc/c-3`
/// only the installed c-1, so the run keeps both and backtracks, although
/// c-2 would satisfy both atoms. The node masking c-1 (with its installed
/// instance, `_iter_similar_available`) reruns with c-3 and c-2, which the
/// solver settles on c-2 (both atoms match it, p2-1's only it): 1 backtrack,
/// and c-3 is the update skipped for the conflict.
#[test]
fn a_slot_conflict_backtracks_unless_one_conflict_package_satisfies_every_parent() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app-misc/p1-1",
                &[
                    ("EAPI", "8"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", ">=app-misc/c-2"),
                ],
            ),
            (
                "app-misc/p2-1",
                &[
                    ("EAPI", "8"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "<app-misc/c-3"),
                ],
            ),
            ("app-misc/c-1", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
            ("app-misc/c-2", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
            ("app-misc/c-3", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
        ],
        &[(
            "app-misc/c-1",
            &[
                ("EAPI", "8"),
                ("SLOT", "0"),
                ("KEYWORDS", "x86"),
                ("COUNTER", "1"),
            ],
        )],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/p2", "app-misc/p1"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 1/20).\n\n\
         [ebuild     U  ] app-misc/c-2 [1]\n\
         [ebuild  N     ] app-misc/p2-1 \n\
         [ebuild  N     ] app-misc/p1-1 \n"
    );
    assert!(
        stderr.contains(
            "  (app-misc/c-3:0/0::test_repo, ebuild scheduled for merge) USE=\"\" conflicts with\n\
             \x20   <app-misc/c-3 required by (app-misc/p2-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"\n"
        ),
        "{stderr}"
    );
}

/// `_solve_non_slot_operator_slot_conflicts` with one conflict package
/// every parent accepts: x-1's `>=app-misc/c-2` matches c-3 and c-2 (an
/// `or_tuple`), y-1's `<app-misc/c-3` only c-2, which is forced and
/// satisfies the tuple (`_emerge/depgraph.py:2014-2021`). The run removes
/// c-3 and goes on without backtracking.
#[test]
fn a_slot_conflict_one_package_solves_is_settled_in_the_run() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app-misc/x-1",
                &[
                    ("EAPI", "8"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", ">=app-misc/c-2"),
                ],
            ),
            (
                "app-misc/y-1",
                &[
                    ("EAPI", "8"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "<app-misc/c-3"),
                ],
            ),
            ("app-misc/c-1", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
            ("app-misc/c-2", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
            ("app-misc/c-3", &[("EAPI", "8"), ("KEYWORDS", "x86")]),
        ],
        &[],
    );
    let (stdout, _) = streams(dir.path(), &["-p", "app-misc/x", "app-misc/y"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 0/20).\n\n\
         [ebuild  N     ] app-misc/c-2 \n\
         [ebuild  N     ] app-misc/x-1 \n\
         [ebuild  N     ] app-misc/y-1 \n"
    );
}

/// test_slot_operator_complete_graph.py through `_backtrack_depgraph`
/// (emerge 3.0.83: backtrack 5/9). Run 0's `_slot_conflict_backtrack_abi`
/// on the dev-libs/foo conflict schedules app-misc/D and dev-libs/foo
/// (`slot_operator_replace_installed`); app-misc/B-1's atoms do not count,
/// since `_solve_non_slot_operator_slot_conflicts` removed it
/// (`_remove_pkg`, `_emerge/depgraph.py:4094-4107`). Run 1 adds app-misc/B
/// with the app-misc/D conflict, whose node masks D-2; run 2 succeeds and
/// `_resolve`'s prune_rebuilds check (:5778-5789) restarts it
/// (`_feedback_config`, `resolver/backtracking.py:247-257`, clears the
/// rebuilds), and runs 3 and 4 schedule them again.
#[test]
fn prune_rebuilds_restarts_a_run_with_missed_updates_and_rebuilds_again() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app-misc/meta-pkg-2",
                &[
                    ("EAPI", "6"),
                    (
                        "DEPEND",
                        "=app-misc/B-2 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-2",
                    ),
                    (
                        "RDEPEND",
                        "=app-misc/B-2 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-2",
                    ),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/meta-pkg-1",
                &[
                    ("EAPI", "6"),
                    (
                        "DEPEND",
                        "=app-misc/B-1 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-1",
                    ),
                    (
                        "RDEPEND",
                        "=app-misc/B-1 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-1",
                    ),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/B-1",
                &[
                    ("EAPI", "6"),
                    ("DEPEND", "dev-libs/foo:="),
                    ("RDEPEND", "dev-libs/foo:="),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/B-2",
                &[
                    ("EAPI", "6"),
                    ("DEPEND", "dev-libs/foo:="),
                    ("RDEPEND", "dev-libs/foo:="),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/C-1",
                &[
                    ("EAPI", "6"),
                    ("DEPEND", "dev-libs/foo:= app-misc/B"),
                    ("RDEPEND", "dev-libs/foo:= app-misc/B"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/C-2",
                &[
                    ("EAPI", "6"),
                    ("DEPEND", "dev-libs/foo:= app-misc/B"),
                    ("RDEPEND", "dev-libs/foo:= app-misc/B"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/D-1",
                &[
                    ("EAPI", "6"),
                    ("DEPEND", "dev-libs/foo:="),
                    ("RDEPEND", "dev-libs/foo:="),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app-misc/D-2",
                &[
                    ("EAPI", "6"),
                    ("DEPEND", "dev-libs/foo:="),
                    ("RDEPEND", "dev-libs/foo:="),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-libs/foo-1",
                &[("EAPI", "6"), ("SLOT", "0/1"), ("KEYWORDS", "x86")],
            ),
            (
                "dev-libs/foo-2",
                &[("EAPI", "6"), ("SLOT", "0/2"), ("KEYWORDS", "x86")],
            ),
        ],
        &[
            (
                "app-misc/meta-pkg-1",
                &[
                    ("EAPI", "6"),
                    (
                        "DEPEND",
                        "=app-misc/B-1 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-1",
                    ),
                    (
                        "RDEPEND",
                        "=app-misc/B-1 =app-misc/C-1 =app-misc/D-1 =dev-libs/foo-1",
                    ),
                    ("COUNTER", "1"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "app-misc/B-1",
                &[
                    ("EAPI", "6"),
                    ("DEPEND", "dev-libs/foo:0/1="),
                    ("RDEPEND", "dev-libs/foo:0/1="),
                    ("COUNTER", "2"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "app-misc/C-1",
                &[
                    ("EAPI", "6"),
                    ("DEPEND", "dev-libs/foo:0/1= app-misc/B"),
                    ("RDEPEND", "dev-libs/foo:0/1= app-misc/B"),
                    ("COUNTER", "3"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "app-misc/D-1",
                &[
                    ("EAPI", "6"),
                    ("DEPEND", "dev-libs/foo:0/1="),
                    ("RDEPEND", "dev-libs/foo:0/1="),
                    ("COUNTER", "4"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "dev-libs/foo-1",
                &[("EAPI", "6"), ("SLOT", "0/1"), ("COUNTER", "5")],
            ),
        ],
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "app-misc/meta-pkg\n",
    );
    let (stdout, _) = streams(
        dir.path(),
        &["-p", "--backtrack=9", "=app-misc/meta-pkg-2", "app-misc/C"],
    );
    assert!(
        stdout.starts_with(
            "\nThese are the packages that would be merged, in order:\n\n\
             Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 5/9).\n\n\
             [ebuild  r  U  ] dev-libs/foo-2 [1]\n\
             [ebuild  r  U  ] app-misc/B-2 [1]\n\
             [ebuild  rR    ] app-misc/D-1 \n\
             [ebuild   R    ] app-misc/C-1 \n\
             [ebuild     U  ] app-misc/meta-pkg-2 [1]\n"
        ),
        "{stdout}"
    );
}

/// A slot conflict whose graph also holds an unsolvable blocker:
/// `_serialize_tasks` raises on the blocker first (depgraph.py:10434-10445)
/// with `_serialized_tasks_cache` holding the tasks and the blocker, which
/// `_show_slot_collision_notice` displays (`[blocks B]` from
/// resolver/output.py `_blockers`, :75-123), and `display_problems` writes
/// `_show_unsatisfied_blockers` after the notice (:11274-11281) without
/// repeating the merge list (`_show_merge_list`, :10644-10650). The
/// installed app-misc/plug-1 stays in the digraph (a @selected argument
/// pulls it in), so `_validate_blockers` gives its blocker no uninstall
/// (:9259-9267).
#[test]
fn slot_conflict_with_an_unsolvable_blocker_lists_it_and_reports_it_after_the_notice() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app-misc/base-1",
                &[("EAPI", "8"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app-misc/base-2",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "!<app-misc/plug-2"),
                ],
            ),
            (
                "app-misc/plug-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "~app-misc/base-1"),
                ],
            ),
            (
                "app-misc/plug-2",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "~app-misc/base-2"),
                ],
            ),
            (
                "app-misc/top-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", ">=app-misc/base-2"),
                ],
            ),
        ],
        &[
            (
                "app-misc/base-1",
                &[("EAPI", "8"), ("SLOT", "0"), ("COUNTER", "1")],
            ),
            (
                "app-misc/plug-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("RDEPEND", "~app-misc/base-1"),
                    ("COUNTER", "2"),
                ],
            ),
        ],
    );
    write(&dir.path().join("var/lib/portage/world"), "app-misc/plug\n");

    let (stdout, stderr) = streams(dir.path(), &["-p", "--oneshot", "app-misc/top"]);
    assert_eq!(
        stdout,
        "
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 4/20).

[ebuild     U  ] app-misc/base-2 [1]
[ebuild  N     ] app-misc/top-1 
[blocks B      ] <app-misc/plug-2 (\"<app-misc/plug-2\" is soft blocking app-misc/base-2)
"
    );
    assert_eq!(
        stderr,
        "
!!! Multiple package instances within a single package slot have been pulled
!!! into the dependency graph, resulting in a slot conflict:

app-misc/base:0

  (app-misc/base-2:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by
    >=app-misc/base-2 required by (app-misc/top-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"
    ^^              ^                                                                                

  (app-misc/base-1:0/0::test_repo, installed) USE=\"\" pulled in by
    ~app-misc/base-1 required by (app-misc/plug-1:0/0::test_repo, installed) USE=\"\"
    ^              ^                                                                


It may be possible to solve this problem by using package.mask to
prevent one of those packages from being selected. However, it is also
possible that conflicting dependencies exist such that they are
impossible to satisfy simultaneously.  If such a conflict exists in
the dependencies of two different packages, then those packages can
not be installed simultaneously. You may want to try a larger value of
the --backtrack option, such as --backtrack=30, in order to see if
that will solve this conflict automatically.

For more information, see MASKED PACKAGES section in the emerge man
page or refer to the Gentoo Handbook.


 * Error: The above package list contains packages which cannot be
 * installed at the same time on the same system.

  (app-misc/plug-1:0/0::test_repo, installed) pulled in by
    app-misc/plug required by @selected 


For more information about Blocked Packages, please refer to the following
section of the Gentoo Linux x86 Handbook (architecture is irrelevant):

https://wiki.gentoo.org/wiki/Handbook:X86/Working/Portage#Blocked_packages

"
    );
}

/// The util/zlib tree of the next two tests: glib-1 wants zlib[ssl] (zlib-2,
/// USE=ssl from make.conf), the installed world package util-1 was built
/// against zlib:0/1 with -ssl.
fn ssl_conflict_tree(root: &Path, glib_iuse: bool) {
    let glib: &[(&str, &str)] = if glib_iuse {
        &[
            ("EAPI", "7"),
            ("KEYWORDS", "x86"),
            ("IUSE", "ssl"),
            ("RDEPEND", "ssl? ( dev-libs/zlib[ssl] )"),
        ]
    } else {
        &[
            ("EAPI", "7"),
            ("KEYWORDS", "x86"),
            ("RDEPEND", "dev-libs/zlib[ssl]"),
        ]
    };
    tree(
        root,
        &[
            ("dev-libs/glib-1", glib),
            (
                "dev-libs/zlib-1",
                &[
                    ("EAPI", "7"),
                    ("KEYWORDS", "x86"),
                    ("SLOT", "0/1"),
                    ("IUSE", "ssl"),
                ],
            ),
            (
                "dev-libs/zlib-2",
                &[
                    ("EAPI", "7"),
                    ("KEYWORDS", "x86"),
                    ("SLOT", "0/2"),
                    ("IUSE", "ssl"),
                ],
            ),
            (
                "dev-libs/util-1",
                &[
                    ("EAPI", "7"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "dev-libs/zlib:=[-ssl]"),
                ],
            ),
        ],
        &[
            (
                "dev-libs/zlib-1",
                &[
                    ("EAPI", "7"),
                    ("SLOT", "0/1"),
                    ("IUSE", "ssl"),
                    ("USE", ""),
                    ("COUNTER", "2"),
                ],
            ),
            (
                "dev-libs/util-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "dev-libs/zlib:0/1=[-ssl]"),
                    ("COUNTER", "3"),
                ],
            ),
        ],
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\nUSE=\"ssl\"\n",
    );
    write(&root.join("var/lib/portage/world"), "dev-libs/util\n");
}

/// Run 1 ends on the zlib:0 conflict, and `_slot_conflict_backtrack_abi`
/// (depgraph.py:2297-2330) schedules util and zlib for replacement: a
/// config restart (`backtracked += 1`, :12414-12416). In run 2 the installed
/// zlib-1 is matched by the force_reinstall `@__auto_slot_operator_replace_installed__`
/// argument (:5487-5498), so `_select_pkg_highest_available_imp` drops it for
/// util's `zlib:=[-ssl]` (`not self._want_installed_pkg(pkg)`, :7549-7551)
/// and runs the autounmask levels. The USE level's walk records `-ssl` for
/// zlib-2 (`_pkg_use_enabled(pkg, target_use)`, :8148-8159), which glib's
/// `zlib[ssl]` contradicts; the level itself returns the installed zlib-1
/// (util's child at depth 1 is too deep, :8496-8501), which is discarded
/// again (:7570-7575), so `default_selection` keeps it (:7583-7586).
/// `autounmask_breakage_detected` (:12441-12459) then reruns with default
/// parameters and without autounmask: the conflict with the installed util
/// is shown, and the count stays at that one restart.
#[test]
fn an_autounmask_breakage_after_an_abi_restart_keeps_its_backtrack_count() {
    let dir = tempfile::tempdir().unwrap();
    ssl_conflict_tree(dir.path(), false);
    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-libs/glib"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 1/20).\n\n\
         [ebuild     U  ] dev-libs/zlib-2 [1] USE=\"ssl*\" \n\
         [ebuild  N     ] dev-libs/glib-1 \n"
    );
    assert!(
        stderr.contains(
            "    dev-libs/zlib:=[-ssl] required by (dev-libs/util-1:0/0::test_repo, installed) USE=\"\"\n"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("USE changes"), "{stderr}");
}

/// The same tree under --deep: util's child is within the update depth
/// (`_want_update_pkg(util, zlib-1)`, depgraph.py:7332-7362), so the USE
/// level's `_wrapped_select_pkg_highest_available_imp` drops the installed
/// zlib-1 for the replaced parent's `zlib:=` atom (:8416-8448) and returns
/// zlib-2 with the `-ssl` change (:7562-7568): the level selects the ebuild,
/// and the breakage rerun keeps the one restart as before.
#[test]
fn an_autounmask_level_selecting_the_ebuild_after_an_abi_restart_keeps_its_count() {
    let dir = tempfile::tempdir().unwrap();
    ssl_conflict_tree(dir.path(), false);
    let (stdout, stderr) = streams(dir.path(), &["-pD", "dev-libs/glib"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 1/20).\n\n\
         [ebuild     U  ] dev-libs/zlib-2 [1] USE=\"ssl*\" \n\
         [ebuild  N     ] dev-libs/glib-1 \n"
    );
    assert!(!stderr.contains("USE changes"), "{stderr}");
}

/// The --deep tree with zlib-2 keyworded ~x86 only, under --autounmask=y.
/// After the abi restart the refused installed zlib-1 (:7549-7551) sends
/// util's `zlib:=[-ssl]` through the levels: the USE level's walk skips
/// zlib-2 (`if not self._pkg_visibility_check(pkg, autounmask_level):
/// continue`, depgraph.py:8035), and the unstable-keyword level's
/// `_pkg_visibility_check` records its keyword change (:7655-7682) before
/// its USE deps are checked (:8139). The run stops on that change
/// (need_config_change) with zlib-2 merged as a keyword-masked update, as
/// emerge prints it.
#[test]
fn an_unstable_keyword_level_after_an_abi_restart_merges_the_masked_ebuild() {
    let dir = tempfile::tempdir().unwrap();
    ssl_conflict_tree(dir.path(), false);
    write(
        &dir.path()
            .join("var/db/repos/test_repo/dev-libs/zlib/zlib-2.ebuild"),
        "EAPI=\"7\"\nKEYWORDS=\"~x86\"\nSLOT=\"0/2\"\nIUSE=\"ssl\"\n",
    );
    let (stdout, stderr) = streams(dir.path(), &["-pD", "--autounmask=y", "dev-libs/glib"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 1/20).\n\n\
         [ebuild     U ~] dev-libs/zlib-2 [1] USE=\"ssl*\" \n\
         [ebuild  N     ] dev-libs/glib-1 \n"
    );
    assert!(
        stderr.starts_with(
            "\n!!! Multiple package instances within a single package slot have been pulled\n"
        ),
        "{stderr}"
    );
}

/// No autounmask level selects anything for util's `zlib:=[-ssl]` after the
/// abi restart: no zlib ebuild has `ssl` in IUSE, so the walks skip them
/// (`get_missing_iuse`, depgraph.py:8139-8146) and every level returns the
/// installed zlib-1 again, which is discarded (:7570-7575);
/// `default_selection` keeps it (:7583-7586). The slot conflict with
/// glib's zlib-2 stays, and backtracking goes on to its third run.
#[test]
fn an_autounmask_level_loop_selecting_nothing_keeps_the_installed_package() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "dev-libs/glib-1",
                &[
                    ("EAPI", "7"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", ">=dev-libs/zlib-2"),
                ],
            ),
            (
                "dev-libs/zlib-1",
                &[("EAPI", "7"), ("KEYWORDS", "x86"), ("SLOT", "0/1")],
            ),
            (
                "dev-libs/zlib-2",
                &[("EAPI", "7"), ("KEYWORDS", "x86"), ("SLOT", "0/2")],
            ),
            (
                "dev-libs/util-1",
                &[
                    ("EAPI", "7"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "dev-libs/zlib:=[-ssl]"),
                ],
            ),
        ],
        &[
            (
                "dev-libs/zlib-1",
                &[
                    ("EAPI", "7"),
                    ("SLOT", "0/1"),
                    ("IUSE", "ssl"),
                    ("USE", ""),
                    ("COUNTER", "2"),
                ],
            ),
            (
                "dev-libs/util-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "dev-libs/zlib:0/1=[-ssl]"),
                    ("COUNTER", "3"),
                ],
            ),
        ],
    );
    write(&dir.path().join("var/lib/portage/world"), "dev-libs/util\n");
    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-libs/glib"]);
    assert!(
        stdout.contains("Dependency resolution took ? s (backtrack: 3/20).\n"),
        "{stdout}"
    );
    assert!(
        stderr.contains(
            "  (dev-libs/zlib-1:0/1::test_repo, installed) USE=\"-ssl\" pulled in by\n\
             \x20   dev-libs/zlib:=[-ssl] required by (dev-libs/util-1:0/0::test_repo, "
        ),
        "{stderr}"
    );
}

/// A visible ebuild that matches util's `zlib:=[-ssl]` as it is (zlib-2,
/// no make.conf USE): after the abi restart, glib's `>=zlib-2` brings
/// zlib-2 into the graph and util is rebuilt against it, as emerge shows.
#[test]
fn an_abi_restart_with_a_visible_matching_ebuild_rebuilds_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    ssl_conflict_tree(dir.path(), false);
    write(
        &dir.path()
            .join("var/db/repos/test_repo/dev-libs/glib/glib-1.ebuild"),
        "EAPI=7\nSLOT=0\nKEYWORDS=x86\nRDEPEND=\">=dev-libs/zlib-2\"\n",
    );
    write(
        &dir.path().join("etc/portage/make.conf"),
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\n",
    );
    let (stdout, _) = streams(dir.path(), &["-p", "dev-libs/glib"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 1/20).\n\n\
         [ebuild  r  U  ] dev-libs/zlib-2 [1]\n\
         [ebuild  N     ] dev-libs/glib-1 \n\
         [ebuild  rR    ] dev-libs/util-1 \n\n\
         The following packages are causing rebuilds:\n\n\
         \x20 (dev-libs/zlib-2:0/2::test_repo, ebuild scheduled for merge) causes rebuilds for:\n\
         \x20   (dev-libs/util-1:0/0::test_repo, ebuild scheduled for merge)\n"
    );
}

/// The same tree under --newuse with glib's `ssl? ( zlib[ssl] )`: glib-1 is
/// reinstalled with ssl and the run takes the same restart.
#[test]
fn an_autounmask_breakage_after_an_abi_restart_under_newuse() {
    let dir = tempfile::tempdir().unwrap();
    ssl_conflict_tree(dir.path(), true);
    write(&dir.path().join("var/db/pkg/dev-libs/glib-1/IUSE"), "ssl\n");
    write(&dir.path().join("var/db/pkg/dev-libs/glib-1/USE"), "\n");
    write(&dir.path().join("var/db/pkg/dev-libs/glib-1/EAPI"), "7\n");
    write(
        &dir.path().join("var/db/pkg/dev-libs/glib-1/COUNTER"),
        "1\n",
    );
    write(
        &dir.path().join("var/db/pkg/dev-libs/glib-1/repository"),
        "test_repo\n",
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "dev-libs/glib\ndev-libs/util\n",
    );
    let (stdout, _) = streams(dir.path(), &["-pN", "dev-libs/glib"]);
    assert!(
        stdout.contains("Dependency resolution took ? s (backtrack: 1/20).\n"),
        "{stdout}"
    );
}

/// `_solve_non_slot_operator_slot_conflicts` (depgraph.py:1789-2121) keeps
/// the installed media-libs/foo-1 (bar's `foo[-gtk]` matches only it) and
/// removes the --newuse reinstall of the same cpv; under selective the
/// installed package is wanted, so nothing is merged and the skipped
/// update is reported. The kept package is the installed instance, not the
/// cpv (`Package._gen_hash_key`, Package.py:299-318): pinning the cpv
/// selected the ebuild again and left the conflict unsolved.
#[test]
fn a_newuse_reinstall_conflicting_with_its_installed_instance_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "media-libs/foo-1",
                &[("EAPI", "7"), ("KEYWORDS", "x86"), ("IUSE", "gtk")],
            ),
            (
                "media-libs/bar-1",
                &[
                    ("EAPI", "7"),
                    ("KEYWORDS", "x86"),
                    ("IUSE", "doc"),
                    ("RDEPEND", "media-libs/foo[-gtk]"),
                ],
            ),
        ],
        &[
            (
                "media-libs/foo-1",
                &[
                    ("EAPI", "7"),
                    ("IUSE", "gtk"),
                    ("USE", ""),
                    ("COUNTER", "1"),
                ],
            ),
            (
                "media-libs/bar-1",
                &[
                    ("EAPI", "7"),
                    ("IUSE", "doc"),
                    ("USE", ""),
                    ("RDEPEND", "media-libs/foo[-gtk]"),
                    ("COUNTER", "2"),
                ],
            ),
        ],
    );
    write(
        &dir.path().join("etc/portage/make.conf"),
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\nUSE=\"gtk\"\n",
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/bar\n",
    );
    let (stdout, stderr) = streams(dir.path(), &["-pN", "media-libs/foo"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 0/20).\n\n"
    );
    assert!(
        stderr.contains(
            "WARNING: One or more updates/rebuilds have been skipped due to a dependency conflict:\n"
        ),
        "{stderr}"
    );
    // This test's ROOT is the tree, so the slot line ends with " for <root>".
    assert!(
        stderr.contains(
            "  (media-libs/foo-1:0/0::test_repo, ebuild scheduled for merge) USE=\"gtk\" conflicts with\n\
             \x20   media-libs/foo[-gtk] required by (media-libs/bar-1:0/0::test_repo, installed) USE=\"-doc\"\n"
        ),
        "{stderr}"
    );
}

/// The tree of the two slot collision node tests: foo pulls bar[ssl]
/// (bar-2), then baz's `<dev-libs/bar-2` adds bar-1 to the same slot after
/// it, and bar-1 blocks qux, which foo pulls too.
fn slot_collision_node_tree(root: &Path, foo_bar_atom: &str) {
    let foo_rdepend = format!("sys-apps/baz {foo_bar_atom} ssl? ( sys-apps/qux )");
    tree(
        root,
        &[
            (
                "dev-libs/foo-1",
                &[
                    ("EAPI", "7"),
                    ("IUSE", "+ssl"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", &foo_rdepend),
                ],
            ),
            (
                "dev-libs/bar-1",
                &[
                    ("EAPI", "7"),
                    ("IUSE", "ssl"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "!sys-apps/qux"),
                ],
            ),
            (
                "dev-libs/bar-2",
                &[("EAPI", "7"), ("IUSE", "ssl"), ("KEYWORDS", "x86")],
            ),
            (
                "sys-apps/baz-1",
                &[
                    ("EAPI", "7"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "<dev-libs/bar-2"),
                ],
            ),
            (
                "sys-apps/qux-1",
                &[("EAPI", "7"), ("SLOT", "1"), ("KEYWORDS", "x86")],
            ),
        ],
        &[],
    );
}

/// "Slot collision nodes are not allowed to block other packages since
/// blocker validation is only able to account for one package per slot"
/// (`depgraph._add_dep`, depgraph.py:3367-3378): bar-1 joins dev-libs/bar:0
/// after bar-2 (`conflict.pkgs[1:]`) before its deps are added, so its
/// `!sys-apps/qux` makes no Blocker. Both bar packages stay
/// (`_solve_non_slot_operator_slot_conflicts` keeps each: foo's bar[ssl]
/// matches only bar-2 with its USE change, baz's atom only bar-1), and
/// `_serialize_tasks` lists the slot conflict's tasks without an unsolvable
/// blocker (:10434-10451). emerge's own output for the same tree.
#[test]
fn a_slot_collision_node_adds_no_blocker() {
    let dir = tempfile::tempdir().unwrap();
    slot_collision_node_tree(dir.path(), "dev-libs/bar[ssl]");
    let (stdout, _) = streams(dir.path(), &["-p", "--backtrack=0", "dev-libs/foo"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 0/0).\n\n\
         [ebuild  N     ] dev-libs/bar-2  USE=\"ssl\" \n\
         [ebuild  N     ] sys-apps/qux-1 \n\
         [ebuild  N     ] dev-libs/bar-1  USE=\"-ssl\" \n\
         [ebuild  N     ] sys-apps/baz-1 \n\
         [ebuild  N     ] dev-libs/foo-1  USE=\"ssl\" \n"
    );
}

/// The other side of `_add_dep`'s slot collision rule: when
/// `_solve_non_slot_operator_slot_conflicts` removes the first package of
/// the slot (foo's plain `dev-libs/bar` is an or_tuple bar-1 already
/// satisfies, so bar-2 is not forced and `_remove_pkg` drops it,
/// depgraph.py:2073-2080), the kept bar-1 goes back on `_dep_stack`
/// (`broken_packages |= forced`, :2082-2100) and `_create_graph` adds its
/// deps again, now as the only package of its slot, so its `!sys-apps/qux`
/// is an unsolvable blocker (emerge prints `[blocks B      ] sys-apps/qux`).
#[test]
fn a_kept_slot_collision_node_gets_its_blocker_back() {
    let dir = tempfile::tempdir().unwrap();
    slot_collision_node_tree(dir.path(), "dev-libs/bar");
    let (stdout, _) = streams(dir.path(), &["-p", "--backtrack=0", "dev-libs/foo"]);
    assert!(
        stdout.contains(
            "[blocks B      ] sys-apps/qux (\"sys-apps/qux\" is soft blocking dev-libs/bar-1)\n"
        ),
        "{stdout}"
    );
}

/// Slot conflicts left after backtracking, where base-2 blocks the older
/// modules: the installed instances stay digraph nodes (blocked or not),
/// so `_validate_blockers` leaves their blockers unsolved without an
/// uninstall task ("Make sure we don't unmerge any package that have been
/// pulled into the graph", depgraph.py:9259-9267), and the merge list is
/// `_serialize_tasks`' order over that graph (:9487-10453) with the
/// unsolvable blockers appended (:10425).
#[test]
fn slot_conflicts_with_blocked_installed_instances_keep_them_in_the_graph() {
    let dir = FixedRoot::new("eed44f984e6fb541");
    tree(
        dir.path(),
        &[
            (
                "app-misc/base-1",
                &[("EAPI", "8"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app-misc/base-2",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    (
                        "RDEPEND",
                        "!<app-misc/tool-2 !<app-misc/mod-2 !<app-misc/compat-2",
                    ),
                ],
            ),
            (
                "app-misc/tool-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "~app-misc/base-1"),
                ],
            ),
            (
                "app-misc/tool-2",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "~app-misc/base-2"),
                ],
            ),
            (
                "app-misc/mod-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "~app-misc/base-1"),
                ],
            ),
            (
                "app-misc/mod-2",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "~app-misc/base-2"),
                ],
            ),
            (
                "app-misc/compat-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", "~app-misc/base-1 ~app-misc/mod-1"),
                ],
            ),
            (
                "app-misc/app-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                    ("RDEPEND", ">=app-misc/base-2 >=app-misc/mod-2"),
                    ("BDEPEND", "app-misc/tool"),
                ],
            ),
        ],
        &[
            (
                "app-misc/base-1",
                &[("EAPI", "8"), ("SLOT", "0"), ("COUNTER", "1")],
            ),
            (
                "app-misc/tool-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("RDEPEND", "~app-misc/base-1"),
                    ("COUNTER", "2"),
                ],
            ),
            (
                "app-misc/mod-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("RDEPEND", "~app-misc/base-1"),
                    ("COUNTER", "3"),
                ],
            ),
            (
                "app-misc/compat-1",
                &[
                    ("EAPI", "8"),
                    ("SLOT", "0"),
                    ("RDEPEND", "~app-misc/base-1 ~app-misc/mod-1"),
                    ("COUNTER", "4"),
                ],
            ),
        ],
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "app-misc/compat\napp-misc/tool\n",
    );

    let (stdout, stderr) = streams(dir.path(), &["-p", "--oneshot", "app-misc/app"]);
    assert_eq!(
        stdout,
        "
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 4/20).

[ebuild     U  ] app-misc/base-2 [1]
[ebuild     U  ] app-misc/mod-2 [1]
[ebuild  N     ] app-misc/app-1 
[blocks B      ] <app-misc/tool-2 (\"<app-misc/tool-2\" is soft blocking app-misc/base-2)
[blocks B      ] <app-misc/mod-2 (\"<app-misc/mod-2\" is soft blocking app-misc/base-2)
[blocks B      ] <app-misc/compat-2 (\"<app-misc/compat-2\" is soft blocking app-misc/base-2)
"
    );
    assert_eq!(
        stderr,
        "
!!! Multiple package instances within a single package slot have been pulled
!!! into the dependency graph, resulting in a slot conflict:

app-misc/mod:0

  (app-misc/mod-2:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by
    >=app-misc/mod-2 required by (app-misc/app-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"
    ^^             ^                                                                                

  (app-misc/mod-1:0/0::test_repo, installed) USE=\"\" pulled in by
    ~app-misc/mod-1 required by (app-misc/compat-1:0/0::test_repo, installed) USE=\"\"
    ^             ^                                                                  

app-misc/base:0

  (app-misc/base-2:0/0::test_repo, ebuild scheduled for merge) USE=\"\" pulled in by
    >=app-misc/base-2 required by (app-misc/app-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"
    ^^              ^                                                                                
    ~app-misc/base-2 required by (app-misc/mod-2:0/0::test_repo, ebuild scheduled for merge) USE=\"\"
    ^              ^                                                                                

  (app-misc/base-1:0/0::test_repo, installed) USE=\"\" pulled in by
    ~app-misc/base-1 required by (app-misc/compat-1:0/0::test_repo, installed) USE=\"\"
    ^              ^                                                                  
    (and 2 more with the same problem)

NOTE: Use the '--verbose-conflicts' option to display parents omitted above

It may be possible to solve this problem by using package.mask to
prevent one of those packages from being selected. However, it is also
possible that conflicting dependencies exist such that they are
impossible to satisfy simultaneously.  If such a conflict exists in
the dependencies of two different packages, then those packages can
not be installed simultaneously. You may want to try a larger value of
the --backtrack option, such as --backtrack=30, in order to see if
that will solve this conflict automatically.

For more information, see MASKED PACKAGES section in the emerge man
page or refer to the Gentoo Handbook.


 * Error: The above package list contains packages which cannot be
 * installed at the same time on the same system.

  (app-misc/tool-1:0/0::test_repo, installed) pulled in by
    app-misc/tool required by (app-misc/app-1:0/0::test_repo, ebuild scheduled for merge) USE=\"\"
    app-misc/tool required by @selected 

  (app-misc/compat-1:0/0::test_repo, installed) pulled in by
    app-misc/compat required by @selected 


For more information about Blocked Packages, please refer to the following
section of the Gentoo Linux x86 Handbook (architecture is irrelevant):

https://wiki.gentoo.org/wiki/Handbook:X86/Working/Portage#Blocked_packages

"
    );
}
