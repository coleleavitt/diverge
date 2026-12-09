//! The remove-mode graph `_calc_depclean` completes (_emerge/actions.py
//! with `depgraph._complete_graph(required_sets=...)`,
//! _emerge/depgraph.py): Portage's traversal order, its package selection
//! from the FakeVartree (`_select_pkg_from_installed`) and dep_zapdeps'
//! availability through `_dep_check_composite_db`. Each expectation is
//! emerge's output for the same tree.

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

/// The unresolved-dependency report's lines between its header and its
/// advice.
fn unresolved_lines(stderr: &str) -> &str {
    let start = stderr
        .find(" * the following required packages not being installed:\n")
        .expect("report header");
    let end = stderr.find(" * Have you forgotten").expect("report advice");
    &stderr[start..end]
}

/// action_depclean (actions.py:1087-1102) reports an argument nothing
/// installed matches before `_calc_depclean` runs, so an empty @world never
/// reaches the set check.
#[test]
fn prune_reports_an_unmatched_argument_before_the_set_check() {
    let dir = tree(
        &[("dev-libs/a-1", &[("EAPI", "8")])],
        &[("dev-libs/a-1", &[("EAPI", "8")])],
        &[],
    );
    let (stdout, stderr, status) = run(dir.path(), &["-pP", "dev-libs/b"]);
    assert_eq!(stdout, ">>> No packages selected for removal by prune\n");
    assert_eq!(stderr, "--- Couldn't find 'dev-libs/b' to prune.\n");
    assert_eq!(status, Some(1));
}

/// `_complete_graph` (depgraph.py:8803-8809) pops `_unsatisfied_deps` from
/// the end into `_initially_unsatisfied_deps`, and unresolved_deps()
/// (actions.py:1376-1386) builds a set of (atom, parent cpv): these two
/// tuples share a hash slot, so the set keeps the reversed discovery order.
/// The FakeVartree keeps baz-2 (the highest COUNTER of slot 0), so
/// ncurses-1's `=app-misc/baz-1.5` is unsatisfied.
#[test]
fn unresolved_dependencies_follow_the_reversed_discovery_order() {
    let packages: &[(&str, &[(&str, &str)])] = &[
        ("app-misc/baz-1.5", &[("EAPI", "6")]),
        (
            "app-misc/baz-2",
            &[("EAPI", "8"), ("RDEPEND", "=sys-apps/ncurses-3[qt(+)]")],
        ),
        (
            "sys-apps/ncurses-1",
            &[("EAPI", "7"), ("RDEPEND", "=app-misc/baz-1.5")],
        ),
    ];
    let dir = tree(packages, packages, &["app-misc/baz", "sys-apps/ncurses"]);
    let (_, stderr, status) = run(dir.path(), &["--depclean", "--pretend"]);
    assert_eq!(
        unresolved_lines(&stderr),
        concat!(
            " * the following required packages not being installed:\n * \n",
            " *   =sys-apps/ncurses-3[qt(+)] pulled in by:\n *     app-misc/baz-2\n * \n",
            " *   =app-misc/baz-1.5 pulled in by:\n *     sys-apps/ncurses-1\n * \n",
        )
    );
    assert_eq!(status, Some(1));
}

/// use_reduce evaluates `dev-libs/util[gtk?]` to `dev-libs/util` with the
/// parent's USE, but match_from_list (portage/dep/__init__.py:3204-3218)
/// still requires the unevaluated atom's flag as IUSE, which util-2 lacks,
/// so the dependency is unsatisfied and reported as the evaluated atom.
#[test]
fn an_atom_whose_unevaluated_flag_is_missing_iuse_is_unresolved() {
    let packages: &[(&str, &[(&str, &str)])] = &[
        ("dev-libs/util-2", &[("EAPI", "7"), ("IUSE", "ssl")]),
        (
            "media-libs/zlib-3",
            &[
                ("EAPI", "8"),
                ("RDEPEND", "dev-libs/util[gtk?] >=media-libs/core-1[-ssl]"),
            ],
        ),
    ];
    let dir = tree(packages, packages, &["dev-libs/util", "media-libs/zlib"]);
    let (_, stderr, status) = run(dir.path(), &["--depclean", "--pretend"]);
    assert_eq!(
        unresolved_lines(&stderr),
        concat!(
            " * the following required packages not being installed:\n * \n",
            " *   >=media-libs/core-1[-ssl] pulled in by:\n *     media-libs/zlib-3\n * \n",
            " *   dev-libs/util pulled in by:\n *     media-libs/zlib-3\n * \n",
        )
    );
    assert_eq!(status, Some(1));
}

/// In remove mode dep_zapdeps asks `_dep_check_composite_db` whether a
/// choice is available (depgraph.py:806-811): an installed package with
/// masks (here the ~x86 KEYWORDS installed packages carry) is available
/// only when its ebuild is visible (`_visible`, depgraph.py:12054-12072).
/// With x-1's ebuild keyword-masked the `|| ( x y )` group takes y, which
/// then stays installed; with it visible, x (in the graph through @selected)
/// is taken and y is removed.
#[test]
fn an_any_of_choice_whose_ebuild_is_masked_is_not_available() {
    let installed: &[(&str, &[(&str, &str)])] = &[
        ("app-misc/x-1", &[("EAPI", "8")]),
        ("app-misc/y-1", &[("EAPI", "8")]),
        (
            "app-misc/p-1",
            &[("EAPI", "8"), ("PDEPEND", "|| ( app-misc/x app-misc/y )")],
        ),
    ];
    let masked_x: &[(&str, &[(&str, &str)])] = &[
        ("app-misc/x-1", &[("EAPI", "8"), ("KEYWORDS", "~x86")]),
        ("app-misc/y-1", &[("EAPI", "8")]),
        (
            "app-misc/p-1",
            &[("EAPI", "8"), ("PDEPEND", "|| ( app-misc/x app-misc/y )")],
        ),
    ];
    let world = &["app-misc/p", "app-misc/x"];
    let dir = tree(masked_x, installed, world);
    let (stdout, _, status) = run(dir.path(), &["-pc", "app-misc/y"]);
    assert_eq!(
        stdout,
        "\nCalculating dependencies ... done!\n>>> No packages selected for removal by depclean\n\
         >>> To see reverse dependencies, use --verbose\nPackages installed:   3\n\
         Packages in world:    2\nPackages in system:   0\nRequired packages:    3\n\
         Number to remove:     0\n"
    );
    assert_eq!(status, Some(0));

    let dir = tree(installed, installed, world);
    let (stdout, _, _) = run(dir.path(), &["-pc", "app-misc/y"]);
    assert!(
        stdout.contains("All selected packages: =app-misc/y-1\n"),
        "{stdout}"
    );
    assert!(
        stdout.ends_with("Required packages:    2\nNumber to remove:     1\n"),
        "{stdout}"
    );
}

/// create_cleanlist (actions.py:1596-1612) runs show_cycle_suggestion
/// (:1534-1578) for each argument package the graph keeps: x and y are only
/// required inside the x -> y -> z -> x cycle (z is only protected), so
/// each gets the hint to pass every member at once.
#[test]
fn a_package_kept_only_by_its_own_cycle_gets_the_suggestion() {
    let packages: &[(&str, &[(&str, &str)])] = &[
        ("app-misc/keep-1", &[("EAPI", "8")]),
        ("dev-libs/x-1", &[("EAPI", "8"), ("RDEPEND", "dev-libs/y")]),
        ("dev-libs/y-1", &[("EAPI", "8"), ("PDEPEND", "dev-libs/z")]),
        ("dev-libs/z-1", &[("EAPI", "8"), ("RDEPEND", "dev-libs/x")]),
    ];
    let dir = tree(packages, packages, &["app-misc/keep"]);
    let (stdout, _, status) = run(dir.path(), &["-pc", "dev-libs/x", "dev-libs/y"]);
    let prog = diverge::cli::program_name();
    let hint = |cpv: &str| {
        format!(
            "  {cpv} is only required by packages that it requires\n  itself. Pass all of them \
             at once in order to remove them:\n    {prog} --depclean =dev-libs/x-1 =dev-libs/y-1 \
             =dev-libs/z-1\n\n"
        )
    };
    assert_eq!(
        stdout,
        format!(
            "\nCalculating dependencies ... done!\n{}{}>>> No packages selected for removal by \
             depclean\n>>> To see reverse dependencies, use --verbose\nPackages installed:   4\n\
             Packages in world:    1\nPackages in system:   0\nRequired packages:    4\n\
             Number to remove:     0\n",
            hint("dev-libs/x-1"),
            hint("dev-libs/y-1")
        )
    );
    assert_eq!(status, Some(0));
}
