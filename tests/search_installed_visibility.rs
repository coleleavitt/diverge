//! `emerge --search` judges an installed package with Package.visible
//! (_emerge/search.py `_visible`, `_xmatch("bestmatch-visible")`), and
//! Package._validate_deps (_emerge/Package.py:336-342) validates an
//! installed package's dependencies with `dep_eapi = None` and
//! `dep_valid_flag = None`: "Ignore EAPI.incompatible and conditionals
//! missing from IUSE for installed packages". Each expectation is emerge's
//! output for the same tree.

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

/// The ebuild's `static-libs? ( ... )` names a flag outside its IUSE, so the
/// ebuild is invalid and masked; the installed copy is not, so it is the
/// best visible match and the entry has no `[ Masked ]` tag.
#[test]
fn an_installed_package_with_a_conditional_outside_iuse_is_not_masked() {
    let packages: &[(&str, &[(&str, &str)])] = &[(
        "sys-apps/qux-1.5",
        &[("EAPI", "7"), ("RDEPEND", "static-libs? ( dev-libs/zlib )")],
    )];
    let dir = tree(packages, packages, &[]);
    let (stdout, _, _) = run(dir.path(), &["--search", "qux"]);
    assert!(
        stdout.contains(
            "\n*  sys-apps/qux\n      Latest version available: 1.5\n      \
             Latest version installed: 1.5\n"
        ),
        "{stdout}"
    );
}
