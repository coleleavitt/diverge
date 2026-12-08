//! Portage reinstalls a command-line argument unless "selective" is in the
//! depgraph params (`_emerge/create_depgraph_params.py`: --update,
//! --noreplace, ...). An argument that only an installed package satisfies
//! (its ebuild is gone or masked) therefore has nothing to select, and emerge
//! reports "there are no ebuilds to satisfy" (or the masked-packages list)
//! even with --nodeps; with --update the installed package is kept.

use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn tree(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (cpv, keywords) in [
        ("app-misc/other/other-1", "amd64"),
        ("app-misc/gone/gone-2", "~amd64"),
    ] {
        write(
            &repo.join(format!("{cpv}.ebuild")),
            &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"{keywords}\"\n"),
        );
    }
    write(
        &repo.join("app-misc/needy/needy-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"app-misc/absent\"\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    for cpv in ["app-misc/gone-1", "app-misc/orphan-1"] {
        diverge::vardb::record_install(
            &diverge::vardb::vdb_path(root),
            cpv,
            &PackageMetadata {
                slot: Some("0".to_string()),
                eapi: Some("7".to_string()),
                keywords: vec!["amd64".to_string()],
                ..PackageMetadata::default()
            },
            &[],
        )
        .unwrap();
    }
}

fn resolve(args: &[&str]) -> diverge::depgraph::ResolveOutcome {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());
    let session = diverge::session::Session::load(dir.path(), dir.path()).unwrap();
    let request = diverge::parse(args.iter().copied()).unwrap();
    session.resolve(&request)
}

#[test]
fn installed_only_argument_fails_without_selective() {
    for target in ["app-misc/orphan", "app-misc/gone", "=app-misc/gone-1"] {
        for args in [
            vec!["--pretend", "--nodeps", "app-misc/other", target],
            vec!["--pretend", target],
        ] {
            assert!(resolve(&args).error.is_some(), "{args:?} should fail");
        }
    }
}

/// depgraph._resolve selects every argument before _create_graph adds any
/// dependency, and _want_installed_pkg refuses the installed package for an
/// argument outside selective mode. So with an installed-only later argument
/// the run fails on that argument, before the earlier argument's missing
/// dependency is reached; with --update the installed package selects the
/// argument and the missing dependency is what fails.
#[test]
fn installed_only_argument_fails_before_earlier_argument_deps() {
    let plain = resolve(&["--pretend", "app-misc/needy", "app-misc/orphan"]);
    let plain_error = format!("{:?}", plain.error.expect("must fail"));
    assert!(plain_error.contains("app-misc/orphan"), "{plain_error}");
    assert!(!plain_error.contains("app-misc/absent"), "{plain_error}");

    let update = resolve(&["--pretend", "--update", "app-misc/needy", "app-misc/orphan"]);
    let update_error = format!("{:?}", update.error.expect("must fail"));
    assert!(update_error.contains("app-misc/absent"), "{update_error}");
}

#[test]
fn installed_only_argument_kept_with_update() {
    let outcome = resolve(&["--pretend", "--update", "app-misc/orphan"]);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.mergelist.is_empty());
}
