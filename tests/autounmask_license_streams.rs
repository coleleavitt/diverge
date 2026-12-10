//! The license level of `depgraph._autounmask_levels` ("1. USE + license",
//! `_emerge/depgraph.py:7509-7511`), which `--autounmask-license=y` and
//! `--autounmask=y` enable (create_depgraph_params.py:61-89):
//! `_pkg_visibility_check` lets an ebuild whose only mask is its LICENSE
//! through at that level and records the missing licenses in
//! `_needed_license_changes` (:7628-7629, :7684-7693), and
//! `_display_autounmask` lists them, after the keyword changes, as
//! package.license lines (:10966-10990, :11118-11132). Each expected output
//! is emerge's own for the same tree.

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
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\nACCEPT_LICENSE=\"-* GPL-2\"\n",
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

/// `--autounmask=y` enables the license level (`autounmask_license` defaults
/// to "y" when `autounmask is True`, create_depgraph_params.py:61-63, 89):
/// the level selects b-1, `_pkg_visibility_check` records TEST in
/// `_needed_license_changes` (depgraph.py:7684-7693), and need_config_change
/// stops `_backtrack_depgraph` on `_have_autounmask_changes` (:11887-11904)
/// with no backtrack. `check_if_latest` finds no newer b, so the line is
/// `>=cpv` (:10979-10982).
#[test]
fn a_license_masked_dependency_is_selected_at_the_license_level() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-1",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "TEST"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N     ] app/b-1 \n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n>=app/b-1 TEST\n"
    );
}

/// `--autounmask-license=y` alone sets `autounmask_keep_license` False and
/// turns autounmask on (create_depgraph_params.py:72-76, 89).
#[test]
fn autounmask_license_alone_enables_the_license_level() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-1",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "TEST"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask-license=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N     ] app/b-1 \n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n>=app/b-1 TEST\n"
    );
}

/// The keyword section of `_display_autounmask` (depgraph.py:10839-10878,
/// 11118-11120): `writemsg` to stderr, the `_get_dep_chain_as_comment(pkg)`
/// chain above the `=cpv ~arch` line.
#[test]
fn keyword_changes_are_listed_on_stderr_with_their_dep_chain() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-1",
                &[("EAPI", "7"), ("KEYWORDS", "~x86"), ("SLOT", "0")],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N    ~] app/b-1 \n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following keyword changes are necessary to proceed:\n (see \"package.accept_keywords\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n=app/b-1 ~x86\n"
    );
}

/// `_getMaskedLicenses` (LicenseManager.py:210-240): with no choice of
/// `|| ( TEST EULA )` accepted, every masked choice is missing; the display
/// sorts them (depgraph.py:10981).
#[test]
fn an_any_of_license_lists_every_masked_choice() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-1",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "|| ( TEST EULA ) GPL-2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N     ] app/b-1 \n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n>=app/b-1 EULA TEST\n"
    );
}

/// An ~x86 ebuild with an unaccepted LICENSE passes at "2. USE + ~arch +
/// license" (depgraph.py:7513-7515, 7655-7668), which records both
/// changes; the keyword section comes before the license one (:11118-11132).
#[test]
fn keyword_and_license_changes_of_one_package_both_show() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-1",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "TEST"),
                    ("KEYWORDS", "~x86"),
                    ("SLOT", "0"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N    ~] app/b-1 \n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following keyword changes are necessary to proceed:\n (see \"package.accept_keywords\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n=app/b-1 ~x86\n\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n>=app/b-1 TEST\n"
    );
}

/// `check_if_latest(pkg)` (depgraph.py:10805-10834) without the visibility
/// check: the newer b-2 in the same slot makes the line `=cpv` (:10987-10990).
#[test]
fn a_license_line_uses_the_exact_cpv_when_a_newer_version_exists() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "<app/b-2"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-1",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "TEST"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-2",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "TEST"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N     ] app/b-1 \n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n=app/b-1 TEST\n"
    );
}

/// The license level ("1. USE + license") comes before "4. USE + license +
/// masks" (depgraph.py:7503-7529), so b-1 is selected with a license
/// change and the package.mask'ed b-2 is not unmasked; `check_if_latest`
/// still sees b-2, so the line is `=cpv`.
#[test]
fn the_license_level_comes_before_the_package_mask_level() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-1",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "TEST"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-2",
                &[("EAPI", "7"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
        ],
        &[],
    );
    write(&dir.path().join("etc/portage/package.mask"), "=app/b-2\n");
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N     ] app/b-1 \n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n=app/b-1 TEST\n"
    );
}

/// getMissingLicenses reduces LICENSE with the package's USE
/// (LicenseManager.py:197-207): `ssl? ( TEST )` with ssl on needs TEST.
#[test]
fn a_use_conditional_license_is_reduced_with_the_package_use() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-1",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "ssl? ( TEST ) GPL-2"),
                    ("IUSE", "+ssl"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N     ] app/b-1  USE=\"ssl\" \n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n>=app/b-1 TEST\n"
    );
}

/// An argument is selected through the same `_select_pkg_highest_available`
/// levels (depgraph.py:7549-7586); its chain is the argument alone.
#[test]
fn a_license_masked_argument_is_selected_at_the_license_level() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[(
            "app/b-1",
            &[
                ("EAPI", "7"),
                ("LICENSE", "TEST"),
                ("SLOT", "0"),
                ("KEYWORDS", "x86"),
            ],
        )],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/b"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N     ] app/b-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/b (argument)\n>=app/b-1 TEST\n"
    );
}

/// "1. USE + license" is tried before "2. USE + ~arch + license"
/// (depgraph.py:7509-7515): the stable b-2 with an unaccepted LICENSE is
/// selected, not the ~x86 b-3 with an accepted one.
#[test]
fn the_license_level_comes_before_the_unstable_keyword_level() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app/b"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-2",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "TEST"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-3",
                &[("EAPI", "7"), ("KEYWORDS", "~x86"), ("SLOT", "0")],
            ),
        ],
        &[],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  N     ] app/b-2 \n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n=app/b-2 TEST\n"
    );
}

/// `check_if_latest` walks the installed packages too (depgraph.py:
/// 10811-10829): the installed b-2 in slot 2 is newer but in another slot,
/// so the line is `>=cpv:slot` (:10983-10986).
#[test]
fn an_installed_newer_version_in_another_slot_gives_a_slot_atom() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app/a-1",
                &[
                    ("EAPI", "7"),
                    ("RDEPEND", "app/b:1"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "app/b-1",
                &[
                    ("EAPI", "7"),
                    ("LICENSE", "TEST"),
                    ("SLOT", "1"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[("app/b-2", &[("EAPI", "7"), ("SLOT", "2")])],
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--autounmask=y", "app/a"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n[ebuild  NS    ] app/b-1 [2]\n[ebuild  N     ] app/a-1 \n"
    );
    assert_eq!(
        stderr,
        "\nThe following license changes are necessary to proceed:\n (see \"package.license\" in the portage(5) man page for more details)\n# required by app/a-1::test_repo\n# required by app/a (argument)\n>=app/b-1:1 TEST\n"
    );
}
