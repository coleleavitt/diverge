//! Keyword changes recorded before a failure, in Portage's selection order.
//!
//! depgraph._resolve selects a package for every argument, and
//! _add_pkg_deps -> _add_dep selects a package for every atom of a popped
//! package, before _create_graph pops the next package from _dep_stack.
//! _select_pkg_highest_available_imp records a package only the
//! allow_unstable_keywords autounmask level makes visible in
//! _needed_unstable_keywords as soon as it selects it, so when another
//! argument's or sibling's dependency then fails, need_config_change()
//! (_have_autounmask_changes) stops _backtrack_depgraph and there is no merge
//! list (ResolverPlayground reports mergelist None).

use std::path::Path;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::session::Session;

fn package(keyword: &str, rdepend: &str) -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".to_string()),
        repo: Some("gentoo".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec![keyword.to_string()],
        deps: [("RDEPEND".to_string(), rdepend.to_string())]
            .into_iter()
            .collect(),
        ..PackageMetadata::default()
    }
}

fn session(root: &Path, packages: &[(&str, &str, &str)], installed: &[&str]) -> Session {
    let mut available = PackageDb::new();
    for (cpv, keyword, rdepend) in packages {
        available.insert(*cpv, package(keyword, rdepend));
    }
    let mut installed_db = PackageDb::new();
    for cpv in installed {
        let (_, keyword, rdepend) = packages
            .iter()
            .find(|(available_cpv, _, _)| available_cpv == cpv)
            .unwrap();
        installed_db.insert(*cpv, package(keyword, rdepend));
    }
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed: installed_db,
        profile: None,
        repos: Vec::new(),
    }
}

const FIRST_AND_SECOND: &[(&str, &str, &str)] = &[
    ("net-misc/first-1", "amd64", ""),
    ("net-misc/first-2", "amd64", "net-misc/missing"),
    ("net-misc/second-1", "~amd64", ""),
];

fn assert_halted_on_keyword_change(args: &[&str], packages: &[(&str, &str, &str)]) {
    let root = tempfile::tempdir().unwrap();
    let session = session(root.path(), packages, &[]);
    let outcome = session.resolve(&diverge::parse(args.iter().copied()).unwrap());
    assert!(!outcome.is_success(), "{args:?}: {outcome:?}");
    assert_eq!(
        outcome.unstable_keywords,
        ["net-misc/second-1"],
        "{args:?}: {outcome:?}"
    );
    assert!(outcome.mergelist.is_empty(), "{args:?}: {outcome:?}");
}

/// The first argument's dependency fails after _resolve has selected the
/// later ~arch argument (and an argument only ~arch makes visible is not a
/// missing argument while the allow_unstable_keywords level is on).
#[test]
fn later_argument_keyword_change_stops_backtracking() {
    assert_halted_on_keyword_change(
        &["--autounmask=y", "net-misc/first", "net-misc/second"],
        FIRST_AND_SECOND,
    );
}

/// _create_graph pops the last argument first, but _resolve selected the
/// earlier ~arch argument before that pop's dependency failed.
#[test]
fn earlier_argument_keyword_change_stops_backtracking() {
    assert_halted_on_keyword_change(
        &["--autounmask=y", "net-misc/second", "net-misc/first"],
        FIRST_AND_SECOND,
    );
}

/// _add_pkg_deps selects the ~arch sibling before the other sibling's own
/// dependency fails.
#[test]
fn sibling_keyword_change_stops_backtracking() {
    let mut packages = FIRST_AND_SECOND.to_vec();
    packages.push(("net-misc/top-1", "amd64", "net-misc/first net-misc/second"));
    assert_halted_on_keyword_change(&["--autounmask=y", "net-misc/top"], &packages);
}

/// An installed sibling satisfies its atom: _select_package returns the
/// installed package, records no keyword change, and the missing dependency
/// backtracks to the older parent version.
#[test]
fn installed_sibling_records_no_keyword_change() {
    let mut packages = FIRST_AND_SECOND.to_vec();
    packages.push(("net-misc/top-1", "amd64", "net-misc/first net-misc/second"));
    let root = tempfile::tempdir().unwrap();
    let session = session(root.path(), &packages, &["net-misc/second-1"]);
    let outcome = session.resolve(&diverge::parse(["--autounmask=y", "net-misc/top"]).unwrap());
    assert!(outcome.unstable_keywords.is_empty(), "{outcome:?}");
    assert!(
        outcome
            .mergelist
            .iter()
            .any(|cpv| cpv == "net-misc/first-1"),
        "{outcome:?}"
    );
}
