//! Resolutions Portage completes where the port used to fail.
//!
//! - A built package's recorded USE flags count as IUSE when a USE dependency
//!   is matched (`config._iuse_implicit_cnstr`, used by
//!   `Package.iuse.is_valid_flag` in `match_from_list` and depgraph's
//!   `atom.unevaluated_atom.use.required` check).
//! - An unbuilt `:=` dependency below the --deep limit keeps the installed
//!   child (`depgraph._want_update_pkg` / `_too_deep`), unless
//!   `_slot_change_probe` sees a slot change without revbump.
//! - `_backtrack_depgraph`: a "missing dependency" masks the parent and the
//!   rerun that succeeds (keeping the installed version) is the result
//!   (`portage/tests/resolver/test_backtracking.py`,
//!   `test_unsatisfied_dep` style skipped updates).

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn base(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("var/db/repos/gentoo/profiles/repo_name"),
        "gentoo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn add_installed(root: &Path, cat_pkg_ver: &str, iuse: &str, use_flags: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("IUSE"), &format!("{iuse}\n"));
    write(&pkg.join("USE"), &format!("{use_flags}\n"));
    write(&pkg.join("repository"), "gentoo\n");
}

fn resolve(root: &Path, args: &[&str]) -> diverge::depgraph::ResolveOutcome {
    let session = Session::load(root, root).unwrap();
    session.resolve(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

#[test]
fn a_built_package_matches_a_use_dep_on_a_flag_recorded_only_in_its_use() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/client-1", "", "net-misc/server[tls]");
    add_ebuild(dir.path(), "net-misc/server-2", "", "");
    add_installed(dir.path(), "net-misc/server-1", "", "tls");

    let outcome = resolve(dir.path(), &["net-misc/client"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["net-misc/client-1"]);
}

#[test]
fn a_flag_neither_in_iuse_nor_in_the_built_use_stays_invalid() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/client-1", "", "net-misc/server[-tls]");
    add_ebuild(dir.path(), "net-misc/server-2", "", "");
    add_installed(dir.path(), "net-misc/server-1", "", "");

    let outcome = resolve(dir.path(), &["net-misc/client"]);
    assert!(outcome.error.is_some(), "{:?}", outcome.mergelist);
}

#[test]
fn a_blocker_with_a_use_dep_matches_the_built_use_outside_iuse() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/client-1", "", "!net-misc/server[tls]");
    add_ebuild(dir.path(), "net-misc/server-2", "", "");
    add_installed(dir.path(), "net-misc/server-1", "", "tls");

    let outcome = resolve(dir.path(), &["net-misc/client"]);
    assert_eq!(outcome.error, None);
    assert!(
        outcome
            .mergelist
            .iter()
            .any(|entry| entry.contains("uninstall") && entry.contains("net-misc/server-1")),
        "{:?}",
        outcome.mergelist
    );
}

#[test]
fn an_unbuilt_slot_operator_dep_below_the_deep_limit_keeps_the_installed_child() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/client-2", "", "net-misc/server:0=");
    add_ebuild(dir.path(), "net-misc/server-1", "", "");
    add_ebuild(dir.path(), "net-misc/server-2", "", "");
    add_installed(dir.path(), "net-misc/client-1", "", "");
    add_installed(dir.path(), "net-misc/server-1", "", "");

    let outcome = resolve(dir.path(), &["--update", "net-misc/client"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["net-misc/client-2"]);

    // With --deep the child is within depth and is updated.
    let outcome = resolve(dir.path(), &["--update", "--deep", "net-misc/client"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["net-misc/server-2", "net-misc/client-2"]
    );
}

#[test]
fn a_missing_dependency_of_an_update_falls_back_to_the_installed_version() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "net-misc/client-2", "", "net-misc/absent");
    add_installed(dir.path(), "net-misc/client-1", "", "");
    write(
        &dir.path().join("var/lib/portage/world"),
        "net-misc/client\n",
    );

    let outcome = resolve(dir.path(), &["--update", "@world"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);

    // An --update argument is selective too: the installed version is kept.
    let outcome = resolve(dir.path(), &["--update", "net-misc/client"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);

    // Nothing installed to fall back to: the first run's failure stays.
    add_ebuild(dir.path(), "net-misc/fresh-1", "", "net-misc/absent");
    let outcome = resolve(dir.path(), &["--update", "net-misc/fresh"]);
    assert!(outcome.error.is_some(), "{:?}", outcome.mergelist);
}

/// `_backtrack_depgraph` stops on need_config_change after the run that
/// recorded the USE change in `_needed_use_config_changes`, but
/// `_select_files` has already serialized that completed graph, so the
/// failed depgraph has the relaxed run's merge list rather than none.
#[test]
fn a_needed_use_change_keeps_the_relaxed_runs_merge_list() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "media-gfx/viewer-1",
        "",
        "media-gfx/codec[webp]",
    );
    add_ebuild(dir.path(), "media-gfx/codec-1", "webp", "");

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let request = EmergeRequest::parse(["media-gfx/viewer"]).unwrap();
    let (outcome, has_mergelist) = session.resolve_with_mergelist_state(&request);
    assert!(outcome.error.is_some());
    assert!(has_mergelist);
    assert_eq!(
        outcome.mergelist,
        ["media-gfx/codec-1", "media-gfx/viewer-1"]
    );
    assert_eq!(session.resolve(&request).mergelist, outcome.mergelist);

    // --autounmask=n records no USE change, so nothing is serialized.
    let request = EmergeRequest::parse(["--autounmask=n", "media-gfx/viewer"]).unwrap();
    let (outcome, has_mergelist) = session.resolve_with_mergelist_state(&request);
    assert!(outcome.error.is_some());
    assert!(!has_mergelist, "{:?}", outcome.mergelist);
}
