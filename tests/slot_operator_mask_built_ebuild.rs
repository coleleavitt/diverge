//! `_slot_operator_update_backtrack` (`_emerge/depgraph.py:2415-2466`) masks
//! the child of a missed slot ABI update that is not installed ("mask
//! unwanted binary packages if necessary", :2438-2446: `if not
//! child.installed`, an ebuild as well as a binary package), and
//! `_feedback_config` puts that "slot_operator_mask_built" mask in the next
//! node's runtime_pkg_mask (`_emerge/resolver/backtracking.py:237-240`).
//! Each expected output is emerge's own for the same tree.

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

/// test_slot_operator_bdeps.py testSlotOperatorBdependAfterBreakage, with the
/// libpod ebuild gone: the installed libpod and buildah, built against
/// go:0/1.14.12, pull the go-1.14.12 ebuild through their optional BDEPEND.
/// The update probe finds buildah rebuilt against the installed go-1.15.5,
/// so the run backtracks once with go-1.14.12 masked and buildah replaced
/// (`@__auto_slot_operator_replace_installed__`); the rerun finds no
/// package for libpod's `dev-lang/go:0/1.14.12=`, an unnecessary build-time
/// dep (`_add_dep`, depgraph.py:3410-3413), and merges buildah alone.
#[test]
fn an_ebuild_child_of_a_missed_abi_update_is_masked_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "app-emulation/buildah-1.16.1",
                &[
                    ("BDEPEND", "dev-lang/go:="),
                    ("EAPI", "7"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
            (
                "dev-lang/go-1.14.12",
                &[("EAPI", "7"), ("SLOT", "0/1.14.12"), ("KEYWORDS", "x86")],
            ),
            (
                "dev-lang/go-1.15.5",
                &[("EAPI", "7"), ("SLOT", "0/1.15.5"), ("KEYWORDS", "x86")],
            ),
        ],
        &[
            (
                "app-emulation/buildah-1.16.1",
                &[
                    ("BDEPEND", "dev-lang/go:0/1.14.12="),
                    ("EAPI", "7"),
                    ("SLOT", "0"),
                ],
            ),
            (
                "app-emulation/libpod-2.1.0",
                &[
                    ("BDEPEND", "dev-lang/go:0/1.14.12="),
                    ("EAPI", "7"),
                    ("SLOT", "0"),
                ],
            ),
            ("dev-lang/go-1.15.5", &[("EAPI", "7"), ("SLOT", "0/1.15.5")]),
        ],
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "app-emulation/buildah\napp-emulation/libpod\n",
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--update", "--deep", "@world"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 1/20).\n\n[ebuild  rR    ] app-emulation/buildah-1.16.1 \n"
    );
    assert_eq!(
        stderr,
        "\n!!! Problems have been detected with your world file\n!!! Please run emaint --check world\n\n\n!!! Ebuilds for the following packages are either all\n!!! masked or don't exist:\napp-emulation/libpod\n"
    );
}
