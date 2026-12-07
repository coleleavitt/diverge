//! `--prune --pretend` output. run_action sends --prune (without --nodeps)
//! to `action_depclean` with action "prune" (_emerge/actions.py), so it
//! shares `_calc_depclean` and `_unmerge_display` with depclean, with the
//! prune protections: the highest installed version of each cat/pn and,
//! with arguments, every package no argument matches; with --deselect (the
//! default) the selected set starts empty.

use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::PackageMetadata;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, contents).expect("write fixture");
}

fn installed(root: &Path, cpv: &str, slot: &str, rdepend: &str) {
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some(slot.into()),
            eapi: Some("7".into()),
            ..Default::default()
        },
        &[],
    )
    .expect("record install");
    if !rdepend.is_empty() {
        write(
            &diverge::vardb::vdb_path(root).join(cpv).join("RDEPEND"),
            &format!("{rdepend}\n"),
        );
    }
}

fn tree(world: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        &dir.path().join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    let mut contents = String::new();
    for atom in world {
        contents.push_str(atom);
        contents.push('\n');
    }
    write(&dir.path().join("var/lib/portage/world"), &contents);
    dir
}

fn run(root: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let session = Session::load(root, root).expect("session");
    let request = EmergeRequest::parse(args.iter().copied()).expect("request");
    session.dispatch_streams_status(&request)
}

const NO_SYSTEM: &str = "!!! You have no system list.\n";
const CALCULATING: &str = "\nCalculating dependencies  \u{8}\u{8}... done!\n";

/// calc_depclean (prune with arguments): a package no argument matches is
/// protected ("=cpv"), so the lower slot it depends on stays; with nothing
/// selected prune adds the --nodeps hint.
#[test]
fn a_dependency_of_a_package_outside_the_arguments_is_kept() {
    let dir = tree(&["app-text/beta"]);
    installed(dir.path(), "app-text/alpha-1", "1", "");
    installed(dir.path(), "app-text/alpha-2", "2", "");
    installed(dir.path(), "app-text/beta-1", "1", "app-text/alpha:1");
    installed(dir.path(), "app-text/beta-2", "2", "");
    let (stdout, stderr, status) = run(dir.path(), &["--prune", "--pretend", "app-text/alpha"]);
    assert_eq!(
        stdout,
        format!(
            "{CALCULATING}>>> No packages selected for removal by prune\n\
             >>> To see reverse dependencies, use --verbose\n\
             >>> To ignore dependencies, use --nodeps\n"
        )
    );
    assert_eq!(stderr, NO_SYSTEM);
    assert_eq!(status, Some(0));
}

/// calc_depclean (prune without arguments): every package but the highest
/// version of its cat/pn is a candidate, the world file's slot atom does not
/// protect (the selected set starts empty under --deselect), and prune
/// returns after the unmerge preview without the package counts.
#[test]
fn without_arguments_lower_versions_are_pruned_without_counts() {
    let dir = tree(&["app-text/alpha:1"]);
    installed(dir.path(), "app-text/alpha-1", "1", "");
    installed(dir.path(), "app-text/alpha-2", "2", "");
    let (stdout, stderr, status) = run(dir.path(), &["--prune", "--pretend", "--quiet"]);
    assert_eq!(
        stdout,
        "app-text/alpha: 1 none 2 \n\nAll selected packages: =app-text/alpha-1\n"
    );
    assert_eq!(stderr, NO_SYSTEM);
    assert_eq!(status, Some(0));
}

/// With --deselect=n the selected set is kept, so its slot atom protects
/// the lower version.
#[test]
fn deselect_no_keeps_the_world_slot() {
    let dir = tree(&["app-text/alpha:1"]);
    installed(dir.path(), "app-text/alpha-1", "1", "");
    installed(dir.path(), "app-text/alpha-2", "2", "");
    let (stdout, _, status) = run(dir.path(), &["--prune", "--pretend", "--deselect=n"]);
    assert!(
        stdout.ends_with(
            ">>> No packages selected for removal by prune\n\
             >>> To see reverse dependencies, use --verbose\n\
             >>> To ignore dependencies, use --nodeps\n"
        ),
        "{stdout}"
    );
    assert_eq!(status, Some(0));
}

/// unresolved_deps(): a global prune with a missing runtime dependency
/// aborts like depclean, with prune's extra --nodeps line.
#[test]
fn a_missing_dependency_report_ends_with_the_nodeps_hint() {
    let dir = tree(&["app-text/beta"]);
    installed(dir.path(), "app-text/beta-1", "0", "app-text/absent");
    let (stdout, stderr, status) = run(dir.path(), &["--prune", "--pretend"]);
    assert_eq!(stdout, CALCULATING);
    assert!(
        stderr.contains(" *   app-text/absent pulled in by:\n"),
        "{stderr}"
    );
    assert!(
        stderr.ends_with(
            " * be possible to satisfy their dependencies.\n * \n\
             \x20* If you would like to ignore dependencies then use --nodeps.\n"
        ),
        "{stderr}"
    );
    assert_eq!(status, Some(1));
}

/// action_depclean: run_action dep_expands a short name against the vardb;
/// one installed match supplies the category, none leaves `null/`, which
/// the "Couldn't find" message strips.
#[test]
fn short_names_are_expanded_against_the_installed_packages() {
    let dir = tree(&["app-text/beta"]);
    installed(dir.path(), "app-text/alpha-1", "1", "");
    installed(dir.path(), "app-text/alpha-2", "2", "");
    installed(dir.path(), "app-text/beta-1", "0", "");
    let (stdout, _, status) = run(dir.path(), &["--prune", "--pretend", "--quiet", "alpha"]);
    assert_eq!(
        stdout,
        "app-text/alpha: 1 none 2 \n\nAll selected packages: =app-text/alpha-1\n"
    );
    assert_eq!(status, Some(0));

    let (stdout, stderr, status) = run(dir.path(), &["--prune", "--pretend", "absent"]);
    assert_eq!(stdout, ">>> No packages selected for removal by prune\n");
    assert_eq!(stderr, "--- Couldn't find 'absent' to prune.\n");
    assert_eq!(status, Some(1));
}
