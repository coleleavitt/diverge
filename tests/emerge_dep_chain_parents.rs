//! The `(dependency required by ...)` chain `_show_unsatisfied_dep` prints:
//! `depgraph._get_dep_chain(myparent, atom)` (_emerge/depgraph.py:6272-6470)
//! walks the graph's parents from the package whose dependency failed. Each
//! expectation is emerge's output for the same tree.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::PackageMetadata;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, contents).expect("write fixture");
}

/// A tree laid out like the parity cases (ResolverPlayground defaults):
/// ARCH and ACCEPT_KEYWORDS x86, one repository `test_repo`, ebuilds
/// defaulting to EAPI 0, SLOT 0 and KEYWORDS x86, installed packages to
/// KEYWORDS ~x86.
fn tree(
    ebuilds: &[(&str, &[(&str, &str)])],
    installed: &[(&str, &[(&str, &str)])],
    world: &[&str],
) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let repo = root.join("var/db/repos/test_repo");
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\n",
    );
    write(&repo.join("profiles/repo_name"), "test_repo\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[test_repo]\nlocation = {}\n", repo.display()),
    );
    for (cpv, keys) in ebuilds {
        let (cp, version) = cpv.rsplit_once('-').expect("version");
        let (cp, version) = if version.starts_with('r') {
            let (cp, base) = cp.rsplit_once('-').expect("version");
            (cp, format!("{base}-{version}"))
        } else {
            (cp, version.to_string())
        };
        let name = cp.rsplit_once('/').expect("category").1;
        let mut text = String::new();
        for (key, default) in [("EAPI", "0"), ("SLOT", "0"), ("KEYWORDS", "x86")] {
            let value = keys
                .iter()
                .find(|(k, _)| *k == key)
                .map_or(default, |(_, v)| *v);
            text.push_str(&format!("{key}=\"{value}\"\n"));
        }
        for (key, value) in keys
            .iter()
            .filter(|(k, _)| !["EAPI", "SLOT", "KEYWORDS"].contains(k))
        {
            text.push_str(&format!("{key}=\"{value}\"\n"));
        }
        write(
            &repo.join(cp).join(format!("{name}-{version}.ebuild")),
            &text,
        );
    }
    let vdb = diverge::vardb::vdb_path(root);
    for (cpv, keys) in installed {
        let value = |key: &str, default: &'static str| {
            keys.iter()
                .find(|(k, _)| *k == key)
                .map_or(default.to_string(), |(_, v)| (*v).to_string())
        };
        diverge::vardb::record_install(
            &vdb,
            cpv,
            &PackageMetadata {
                slot: Some(value("SLOT", "0")),
                eapi: Some(value("EAPI", "0")),
                ..Default::default()
            },
            &[],
        )
        .expect("record install");
        write(
            &vdb.join(cpv).join("KEYWORDS"),
            &format!("{}\n", value("KEYWORDS", "~x86")),
        );
        write(&vdb.join(cpv).join("repository"), "test_repo\n");
        write(
            &vdb.join(cpv).join("USE"),
            &format!("{}\n", value("USE", "")),
        );
        for (key, text) in keys
            .iter()
            .filter(|(k, _)| !["SLOT", "EAPI", "KEYWORDS", "USE"].contains(k))
        {
            write(&vdb.join(cpv).join(key), &format!("{text}\n"));
        }
    }
    let mut contents = String::new();
    for atom in world {
        contents.push_str(atom);
        contents.push('\n');
    }
    write(&root.join("var/lib/portage/world"), &contents);
    dir
}

fn run(root: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(args.iter().copied()).expect("request");
    session.dispatch_streams_status(&request)
}

/// bar-2-r1 is pulled in by the installed glib-1.5 (`sys-apps/bar`) and by
/// qux-1 (`>=sys-apps/bar-1.5`). The first step takes the parents of the
/// best matching atom among bar's parent atoms (`best_match_to_list`,
/// :6327-6356), qux-1's; from qux-1 the walk goes to glib-1.5 and its sets.
#[test]
fn the_first_step_follows_the_best_matching_parent_atom() {
    let ebuilds: &[(&str, &[(&str, &str)])] = &[
        (
            "media-libs/qux-1",
            &[("EAPI", "7"), ("DEPEND", ">=sys-apps/bar-1.5")],
        ),
        (
            "sys-apps/bar-2-r1",
            &[("EAPI", "8"), ("RDEPEND", "sys-apps/glib[static-libs]")],
        ),
        (
            "sys-apps/glib-1.5",
            &[
                ("EAPI", "6"),
                ("RDEPEND", "sys-apps/bar"),
                ("DEPEND", "<media-libs/qux-1.5"),
            ],
        ),
    ];
    let installed: &[(&str, &[(&str, &str)])] = &[(
        "sys-apps/glib-1.5",
        &[
            ("EAPI", "6"),
            ("RDEPEND", "sys-apps/bar"),
            ("DEPEND", "<media-libs/qux-1.5"),
        ],
    )];
    let dir = tree(ebuilds, installed, &["sys-apps/glib"]);
    let (_, stderr, status) = run(dir.path(), &["-p", "--update", "--deep", "@world"]);
    assert_eq!(
        stderr,
        concat!(
            "\nemerge: there are no ebuilds built with USE flags to satisfy ",
            "\"sys-apps/glib[static-libs]\".\n",
            "!!! One of the following packages is required to complete your request:\n",
            "- sys-apps/glib-1.5::test_repo (Missing IUSE: static-libs)\n",
            "(dependency required by \"sys-apps/bar-2-r1::test_repo\" [ebuild])\n",
            "(dependency required by \"media-libs/qux-1::test_repo\" [ebuild])\n",
            "(dependency required by \"sys-apps/glib-1.5::test_repo\" [installed])\n",
            "(dependency required by \"@selected\" [set])\n",
            "(dependency required by \"@world\" [argument])\n",
        )
    );
    assert_eq!(status, Some(1));
}

/// b-1 is first pulled in by the installed z-1, then by m2-1, which z-1
/// also pulls in and which is popped first. From b-1 the walk prefers the
/// parent in the merge list (bug #354747, :6443-6461) over the installed
/// one, so the chain goes through m2-1 before z-1.
#[test]
fn a_later_step_prefers_a_parent_in_the_merge_list() {
    let z: &[(&str, &str)] = &[("EAPI", "8"), ("RDEPEND", "app-misc/b app-misc/m2")];
    let ebuilds: &[(&str, &[(&str, &str)])] = &[
        ("app-misc/m2-1", &[("EAPI", "8"), ("RDEPEND", "app-misc/b")]),
        ("app-misc/z-1", z),
        ("app-misc/b-1", &[("EAPI", "8"), ("RDEPEND", "app-misc/f")]),
        (
            "app-misc/f-1",
            &[("EAPI", "8"), ("RDEPEND", "app-misc/c[foo]")],
        ),
        ("app-misc/c-1", &[("EAPI", "8")]),
    ];
    let dir = tree(ebuilds, &[("app-misc/z-1", z)], &["app-misc/z"]);
    let (_, stderr, status) = run(dir.path(), &["-p", "--update", "--deep", "@world"]);
    assert_eq!(
        stderr,
        concat!(
            "\nemerge: there are no ebuilds built with USE flags to satisfy \"app-misc/c[foo]\".\n",
            "!!! One of the following packages is required to complete your request:\n",
            "- app-misc/c-1::test_repo (Missing IUSE: foo)\n",
            "(dependency required by \"app-misc/f-1::test_repo\" [ebuild])\n",
            "(dependency required by \"app-misc/b-1::test_repo\" [ebuild])\n",
            "(dependency required by \"app-misc/m2-1::test_repo\" [ebuild])\n",
            "(dependency required by \"app-misc/z-1::test_repo\" [installed])\n",
            "(dependency required by \"@selected\" [set])\n",
            "(dependency required by \"@world\" [argument])\n",
        )
    );
    assert_eq!(status, Some(1));
}

/// The installed a-1 recorded no dependency on d, but its ebuild now has
/// `foo? ( dev-libs/d[bar] )`. With dynamic deps (the default) the
/// FakeVartree gives the installed package the ebuild's dependency strings
/// (FakeVartree._apply_dynamic_deps), and `_get_dep_chain` reads the
/// affecting flags from `node._metadata` (depgraph.py:6296-6316), so the
/// installed parent is named with its built `[foo]`.
#[test]
fn an_installed_parent_shows_flags_from_its_dynamic_deps() {
    let ebuilds: &[(&str, &[(&str, &str)])] = &[
        (
            "app-misc/a-1",
            &[
                ("EAPI", "7"),
                ("IUSE", "foo"),
                ("RDEPEND", "foo? ( dev-libs/d[bar] )"),
            ],
        ),
        ("dev-libs/d-1", &[("EAPI", "7")]),
    ];
    let installed: &[(&str, &[(&str, &str)])] = &[(
        "app-misc/a-1",
        &[("EAPI", "7"), ("IUSE", "foo"), ("USE", "foo")],
    )];
    let dir = tree(ebuilds, installed, &["app-misc/a"]);
    let (_, stderr, status) = run(dir.path(), &["-p", "--update", "--deep", "@world"]);
    assert_eq!(
        stderr,
        concat!(
            "\nemerge: there are no ebuilds built with USE flags to satisfy \"dev-libs/d[bar]\".\n",
            "!!! One of the following packages is required to complete your request:\n",
            "- dev-libs/d-1::test_repo (Missing IUSE: bar)\n",
            "(dependency required by \"app-misc/a-1::test_repo[foo]\" [installed])\n",
            "(dependency required by \"@selected\" [set])\n",
            "(dependency required by \"@world\" [argument])\n",
        )
    );
    assert_eq!(status, Some(1));
}

/// core-1 is pulled in by the argument and by qux-1, its own build-time
/// dependency. From core-1 the walk prefers qux-1, the parent in the merge
/// list, over the argument (:6459-6461); qux-1's only parent, core-1, was
/// already traversed, so the walk ends there and no argument line is
/// printed.
#[test]
fn a_walk_that_runs_out_of_parents_prints_no_argument() {
    let ebuilds: &[(&str, &[(&str, &str)])] = &[
        (
            "app-misc/core-1",
            &[("EAPI", "7"), ("BDEPEND", "app-misc/bar app-misc/qux")],
        ),
        (
            "app-misc/bar-1",
            &[("EAPI", "8"), ("RDEPEND", "app-misc/missing")],
        ),
        (
            "app-misc/qux-1",
            &[("EAPI", "8"), ("BDEPEND", "app-misc/core")],
        ),
    ];
    let dir = tree(ebuilds, &[], &[]);
    let (_, stderr, status) = run(dir.path(), &["-p", "app-misc/core"]);
    assert_eq!(
        stderr,
        concat!(
            "\nemerge: there are no ebuilds to satisfy \"app-misc/missing\".\n",
            "(dependency required by \"app-misc/bar-1::test_repo\" [ebuild])\n",
            "(dependency required by \"app-misc/core-1::test_repo\" [ebuild])\n",
            "(dependency required by \"app-misc/qux-1::test_repo\" [ebuild])\n",
        )
    );
    assert_eq!(status, Some(1));
}
