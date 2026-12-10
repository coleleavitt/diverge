//! The installed package `_wrapped_select_pkg_highest_available_imp` keeps
//! for an atom is the one that ends its descending walk of the installed
//! matches (`break` at `_emerge/depgraph.py:8331/8385`): once an ebuild is
//! in matched_packages, `--update` passes over an installed package whose
//! ebuild is not visible (`_equiv_ebuild_visible`, :8016-8116), unless the
//! parent does not want it updated (`_want_update_pkg`, :7332-7362). Each
//! expected output is emerge's own for the same tree.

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

/// `-puD @world`: zlib-2-r1 (slot 0) is installed with no ebuild, so the
/// walk passes over it (`_equiv_ebuild_visible`, depgraph.py:8059-8075) and
/// ends at the installed zlib-1 (slot 2), whose cpv the ebuild zlib-1 also
/// has: the installed zlib-1 is kept (:8510-8536). zlib-2-r1's missing
/// RDEPEND is never walked, so there is no backtrack.
#[test]
fn update_passes_over_an_installed_version_without_a_visible_ebuild() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[(
            "media-libs/zlib-1",
            &[("EAPI", "8"), ("SLOT", "0"), ("KEYWORDS", "x86")],
        )],
        &[
            ("media-libs/zlib-1", &[("EAPI", "8"), ("SLOT", "2")]),
            (
                "media-libs/zlib-2-r1",
                &[
                    ("EAPI", "7"),
                    (
                        "RDEPEND",
                        ">=media-libs/qux-1.5 media-libs/util media-libs/util",
                    ),
                    ("SLOT", "0"),
                ],
            ),
        ],
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "media-libs/zlib\n",
    );
    let (stdout, stderr) = streams(dir.path(), &["-p", "--update", "--deep", "@world"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n"
    );
    assert_eq!(stderr, "");
}

/// The same walk for a dependency of a world package: `_want_update_pkg(
/// parent, inst)` holds at depth 1 under --deep (depgraph.py:7358-7362), so
/// the visibility checks run (:8016-8024).
#[test]
fn an_updated_dependency_keeps_the_installed_package_ending_the_walk() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "media-libs/zlib-1",
                &[("EAPI", "8"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app/top-1",
                &[
                    ("EAPI", "8"),
                    ("RDEPEND", "media-libs/zlib"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[
            ("media-libs/zlib-1", &[("EAPI", "8"), ("SLOT", "2")]),
            (
                "media-libs/zlib-2-r1",
                &[
                    ("EAPI", "7"),
                    (
                        "RDEPEND",
                        ">=media-libs/qux-1.5 media-libs/util media-libs/util",
                    ),
                    ("SLOT", "0"),
                ],
            ),
            (
                "app/top-1",
                &[("EAPI", "8"), ("RDEPEND", "media-libs/zlib"), ("SLOT", "0")],
            ),
        ],
    );
    write(&dir.path().join("var/lib/portage/world"), "app/top\n");
    let (stdout, stderr) = streams(dir.path(), &["-p", "--update", "--deep", "@world"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n"
    );
    assert_eq!(stderr, "");
}

/// With --deep=1 the dependency is too deep for `_want_update_pkg`
/// (`_too_deep`, depgraph.py:7358-7362): the walk skips the visibility
/// checks (`pass`, :8016-8023) and ends at the highest installed match,
/// whose dependencies are beyond the depth.
#[test]
fn a_dependency_beyond_deep_keeps_the_highest_installed_package() {
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        &[
            (
                "media-libs/zlib-1",
                &[("EAPI", "8"), ("SLOT", "0"), ("KEYWORDS", "x86")],
            ),
            (
                "app/top-1",
                &[
                    ("EAPI", "8"),
                    ("RDEPEND", "media-libs/zlib"),
                    ("SLOT", "0"),
                    ("KEYWORDS", "x86"),
                ],
            ),
        ],
        &[
            ("media-libs/zlib-1", &[("EAPI", "8"), ("SLOT", "2")]),
            (
                "media-libs/zlib-2-r1",
                &[
                    ("EAPI", "7"),
                    (
                        "RDEPEND",
                        ">=media-libs/qux-1.5 media-libs/util media-libs/util",
                    ),
                    ("SLOT", "0"),
                ],
            ),
            (
                "app/top-1",
                &[("EAPI", "8"), ("RDEPEND", "media-libs/zlib"), ("SLOT", "0")],
            ),
        ],
    );
    write(&dir.path().join("var/lib/portage/world"), "app/top\n");
    let (stdout, stderr) = streams(
        dir.path(),
        &["-p", "--update", "--deep", "--deep=1", "@world"],
    );
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in order:\n\nCalculating dependencies ... done!\nDependency resolution took ? s (backtrack: 0/20).\n\n"
    );
    assert_eq!(stderr, "");
}
