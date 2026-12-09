//! `_show_unsatisfied_dep` (_emerge/depgraph.py) judges IUSE by the
//! dependency's unevaluated atom: "Use the unevaluated atom here, because
//! some flags might have gone lost during evaluation" (:6738-6749), and a
//! package missing it is a `missing_use` package, never a masked one
//! (:6623-6638). Each expectation is emerge's output for the same tree.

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

/// bar-3's `>=sys-apps/ncurses-1.5[ipv6?]` evaluates to
/// `>=sys-apps/ncurses-1.5` with ipv6 off, but ncurses-2-r1 lacks ipv6 in
/// IUSE, so emerge reports the missing IUSE rather than a masked package.
#[test]
fn a_flag_lost_in_evaluation_is_reported_as_missing_iuse() {
    let ebuilds: &[(&str, &[(&str, &str)])] = &[
        (
            "sys-apps/bar-3",
            &[
                ("EAPI", "7"),
                ("IUSE", "-ipv6"),
                ("DEPEND", ">=sys-apps/ncurses-1.5[ipv6?]"),
            ],
        ),
        ("sys-apps/ncurses-2-r1", &[("EAPI", "8")]),
    ];
    let dir = tree(ebuilds, &[], &[]);
    let (_, stderr, status) = run(dir.path(), &["--pretend", "sys-apps/bar"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds built with USE flags to satisfy \
         \">=sys-apps/ncurses-1.5[ipv6?]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - sys-apps/ncurses-2-r1::test_repo (Missing IUSE: ipv6)\n\
         (dependency required by \"sys-apps/bar-3::test_repo\" [ebuild])\n\
         (dependency required by \"sys-apps/bar\" [argument])\n"
    );
    assert_eq!(status, Some(1));
}
