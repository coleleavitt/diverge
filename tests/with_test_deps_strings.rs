//! `--with-test-deps` dependency strings, as `depgraph._add_pkg_deps` adds
//! them (research/portage/lib/_emerge/depgraph.py:4328-4418): for each key
//! the test reduction (`subset={"test"}`) is its own dependency string, added
//! before the key's plain string with `self._priority(cross=...,
//! runtime_post=True)`, neither buildtime nor optional, also for a built
//! (installed) argument package whose own DEPEND atoms are optional.
//! Upstream: lib/portage/tests/resolver/test_with_test_deps.py.

use std::path::Path;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::session::Session;

fn package(keywords: &str, iuse: &[&str], deps: &[(&str, &str)]) -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".to_string()),
        repo: Some("gentoo".to_string()),
        eapi: Some("5".to_string()),
        iuse: iuse.iter().map(|flag| flag.to_string()).collect(),
        keywords: vec![keywords.to_string()],
        deps: deps
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        ..PackageMetadata::default()
    }
}

fn session(
    root: &Path,
    available: &[(&str, PackageMetadata)],
    installed: &[(&str, PackageMetadata)],
) -> Session {
    let mut available_db = PackageDb::new();
    for (cpv, metadata) in available {
        available_db.insert(*cpv, metadata.clone());
    }
    let mut installed_db = PackageDb::new();
    for (cpv, metadata) in installed {
        installed_db.insert(*cpv, metadata.clone());
    }
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available: available_db,
        installed: installed_db,
        profile: None,
        repos: Vec::new(),
    }
}

/// An installed -uD argument whose DEPEND test string names a package that
/// does not exist: the test string's runtime_post priority is not optional
/// (depgraph.py:4356-4365), so `_add_dep` fails the run instead of dropping
/// it as "an unnecessary build-time dep", and there is no merge list.
#[test]
fn an_installed_arguments_missing_test_dependency_fails() {
    let a = package("amd64", &["test"], &[("DEPEND", "test? ( dev-libs/T )")]);
    let root = tempfile::tempdir().unwrap();
    let session = session(
        root.path(),
        &[("dev-libs/A-1", a.clone())],
        &[("dev-libs/A-1", a)],
    );
    let outcome = session.resolve(
        &diverge::parse(["--with-test-deps", "--update", "--deep", "dev-libs/A"]).unwrap(),
    );
    assert!(!outcome.is_success(), "{outcome:?}");
    assert!(outcome.mergelist.is_empty(), "{outcome:?}");
}

/// With --with-bdeps=n a built package's DEPEND is emptied
/// (`edepend["DEPEND"] = ""`, depgraph.py:4258-4262) before the loop, and
/// `if not dep_string: continue` (:4311-4312) skips the key's test string
/// with it: the same installed argument resolves.
#[test]
fn an_emptied_depend_skips_its_test_string() {
    let a = package("amd64", &["test"], &[("DEPEND", "test? ( dev-libs/T )")]);
    let root = tempfile::tempdir().unwrap();
    let session = session(
        root.path(),
        &[("dev-libs/A-1", a.clone())],
        &[("dev-libs/A-1", a)],
    );
    let outcome = session.resolve(
        &diverge::parse([
            "--with-test-deps",
            "--with-bdeps=n",
            "--update",
            "--deep",
            "dev-libs/A",
        ])
        .unwrap(),
    );
    assert!(outcome.is_success(), "{outcome:?}");
}

/// A test dependency that depends back on its parent: the parent's edge to
/// it is runtime_post (like PDEPEND), so the cycle is broken there and the
/// parent merges before its test dependency, where a DEPEND edge would be a
/// circular dependency.
#[test]
fn a_test_dependency_cycle_merges_the_parent_first() {
    let root = tempfile::tempdir().unwrap();
    let session = session(
        root.path(),
        &[
            (
                "dev-libs/A-1",
                package(
                    "amd64",
                    &["test"],
                    &[("DEPEND", "test? ( dev-libs/T ) dev-libs/M")],
                ),
            ),
            (
                "dev-libs/T-1",
                package("amd64", &[], &[("RDEPEND", "dev-libs/A")]),
            ),
            ("dev-libs/M-1", package("amd64", &[], &[])),
        ],
        &[],
    );
    let outcome = session.resolve(&diverge::parse(["--with-test-deps", "dev-libs/A"]).unwrap());
    assert!(outcome.is_success(), "{outcome:?}");
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/M-1", "dev-libs/A-1", "dev-libs/T-1"]
    );
}

/// The test string's use_reduce takes `uselist=use_enabled | {"test"}`
/// (depgraph.py:4334-4342) with token_class=Atom, which evaluates each
/// atom's conditional USE deps with that uselist
/// (portage/dep/__init__.py:984-985), while the plain string keeps
/// `use_enabled`. So inside `test? ( )` `B[test?]` needs B[test] (an
/// autounmask USE change, the run fails), while the plain string's
/// `C[test?]` needs nothing.
#[test]
fn a_test_strings_conditional_use_deps_see_test_enabled() {
    let root = tempfile::tempdir().unwrap();
    let resolve = |a_deps: &[(&str, &str)]| {
        let session = session(
            root.path(),
            &[
                ("dev-libs/A-1", package("amd64", &["test"], a_deps)),
                ("dev-libs/B-1", package("amd64", &["test"], &[])),
                ("dev-libs/C-1", package("amd64", &["test"], &[])),
            ],
            &[],
        );
        session.resolve_with_autounmask_state(
            &diverge::parse(["--with-test-deps", "dev-libs/A"]).unwrap(),
        )
    };
    // `B[test?]` in the test string: B[test].
    let outcome = resolve(&[
        ("DEPEND", "test? ( dev-libs/B[test?] )"),
        ("RDEPEND", "dev-libs/C[test?]"),
    ]);
    assert!(!outcome.outcome.is_success(), "{outcome:?}");
    assert!(
        format!("{:?}", outcome.use_changes).contains("dev-libs/B-1"),
        "{outcome:?}"
    );
    assert!(
        !format!("{:?}", outcome.use_changes).contains("dev-libs/C-1"),
        "{outcome:?}"
    );
    // Without the test reduction (no --with-test-deps) the same deps
    // resolve: `test?` is off and nothing needs B[test].
    let session = session(
        root.path(),
        &[
            (
                "dev-libs/A-1",
                package(
                    "amd64",
                    &["test"],
                    &[
                        ("DEPEND", "test? ( dev-libs/B[test?] )"),
                        ("RDEPEND", "dev-libs/C[test?]"),
                    ],
                ),
            ),
            ("dev-libs/C-1", package("amd64", &["test"], &[])),
        ],
        &[],
    );
    let outcome = session.resolve(&diverge::parse(["dev-libs/A"]).unwrap());
    assert!(outcome.is_success(), "{outcome:?}");
}

/// The test string is added before the key's plain string and is complete
/// on its own, so `_add_dep` puts its ~arch package in the graph (recording
/// `_needed_unstable_keywords`) before the plain string's missing atom ends
/// the run; need_config_change then stops backtracking, so the older
/// dev-libs/A-0 is not tried and there is no merge list.
#[test]
fn a_test_strings_keyword_change_is_recorded_before_the_plain_string_fails() {
    let root = tempfile::tempdir().unwrap();
    let session = session(
        root.path(),
        &[
            (
                "dev-libs/A-1",
                package(
                    "amd64",
                    &["test"],
                    &[("DEPEND", "test? ( dev-libs/T ) dev-libs/missing")],
                ),
            ),
            ("dev-libs/A-0", package("amd64", &[], &[])),
            ("dev-libs/T-1", package("~amd64", &[], &[])),
        ],
        &[],
    );
    let outcome = session
        .resolve(&diverge::parse(["--autounmask=y", "--with-test-deps", "dev-libs/A"]).unwrap());
    assert!(!outcome.is_success(), "{outcome:?}");
    assert_eq!(outcome.unstable_keywords, ["dev-libs/T-1"], "{outcome:?}");
    assert!(outcome.mergelist.is_empty(), "{outcome:?}");
}
