//! `_calc_depclean`'s removal order (_emerge/actions.py:1879-2018): the
//! clean set's dependency digraph with UnmergeDepPriority edges
//! (_emerge/UnmergeDepPriority.py: installtime 0, runtime_slot_op -1,
//! runtime -2, runtime_post -3, buildtime -4), popped as root nodes over
//! `[None] + range(UnmergeDepPriority.MIN, UnmergeDepPriority.MAX + 1)`,
//! each batch sorted `nodes.sort(reverse=True)`. Each expectation is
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

const COUNTS_TAIL: &str =
    "Packages in world:    1\nPackages in system:   0\nRequired packages:    1\n";

/// x and z both need y: the first root batch is [x, z], which
/// `nodes.sort(reverse=True)` (Package.__lt__: cp, then version) pops as
/// z, x before y.
#[test]
fn root_nodes_are_removed_in_descending_package_order() {
    let packages: &[(&str, &[(&str, &str)])] = &[
        ("app-misc/keep-1", &[("EAPI", "8")]),
        ("dev-libs/x-1", &[("EAPI", "8"), ("RDEPEND", "dev-libs/y")]),
        ("dev-libs/z-1", &[("EAPI", "8"), ("RDEPEND", "dev-libs/y")]),
        ("dev-libs/y-1", &[("EAPI", "8")]),
    ];
    let dir = tree(packages, packages, &["app-misc/keep"]);
    let (stdout, _, status) = run(dir.path(), &["--depclean", "--pretend", "--quiet"]);
    assert_eq!(
        stdout,
        format!(
            "dev-libs/z: 1 none none \ndev-libs/x: 1 none none \ndev-libs/y: 1 none none \n\n\
             All selected packages: =dev-libs/y-1 =dev-libs/x-1 =dev-libs/z-1\n\
             Packages installed:   4\n{COUNTS_TAIL}Number to remove:     3\n"
        )
    );
    assert_eq!(status, Some(0));
}

/// a's `dev-libs/b:0/1=` is a runtime slot-operator edge (-1) and b's
/// IDEPEND on a an installtime edge (0): the cycle has no root until the
/// ignore level -1, which frees b first.
#[test]
fn a_slot_operator_edge_is_ignored_before_an_install_time_edge() {
    let installed: &[(&str, &[(&str, &str)])] = &[
        ("app-misc/keep-1", &[("EAPI", "8")]),
        (
            "dev-libs/a-1",
            &[("EAPI", "8"), ("RDEPEND", "dev-libs/b:0/1=")],
        ),
        (
            "dev-libs/b-1",
            &[("EAPI", "8"), ("SLOT", "0/1"), ("IDEPEND", "dev-libs/a")],
        ),
    ];
    let ebuilds: &[(&str, &[(&str, &str)])] = &[
        ("app-misc/keep-1", &[("EAPI", "8")]),
        (
            "dev-libs/a-1",
            &[("EAPI", "8"), ("RDEPEND", "dev-libs/b:=")],
        ),
        (
            "dev-libs/b-1",
            &[("EAPI", "8"), ("SLOT", "0/1"), ("IDEPEND", "dev-libs/a")],
        ),
    ];
    let dir = tree(ebuilds, installed, &["app-misc/keep"]);
    let (stdout, _, status) = run(dir.path(), &["--depclean", "--pretend", "--quiet"]);
    assert_eq!(
        stdout,
        format!(
            "dev-libs/b: 1 none none \ndev-libs/a: 1 none none \n\n\
             All selected packages: =dev-libs/b-1 =dev-libs/a-1\n\
             Packages installed:   3\n{COUNTS_TAIL}Number to remove:     2\n"
        )
    );
    assert_eq!(status, Some(0));
}
