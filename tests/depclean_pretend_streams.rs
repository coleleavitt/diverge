//! `--depclean --pretend` output, split into stdout, stderr and the exit
//! status the way Portage's `action_depclean` / `_calc_depclean`
//! (_emerge/actions.py) and `_unmerge_display` (_emerge/unmerge.py) write it.

use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::dbapi::PackageMetadata;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, contents).expect("write fixture");
}

fn installed(root: &Path, cpv: &str, rdepend: &str) {
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some("0".into()),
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
const BANNER_START: &str = "\n * Always study the list of packages to be cleaned for any obvious\n";
const CALCULATING: &str = "\nCalculating dependencies ... done!\n";

/// _calc_depclean: with @world empty (no selected atoms, no system or
/// profile set) the set check aborts after the bare depclean's banner.
#[test]
fn an_empty_world_aborts_after_the_banner() {
    let dir = tree(&[]);
    installed(dir.path(), "app-text/alpha-1", "");
    let (stdout, stderr, status) = run(dir.path(), &["--depclean", "--pretend"]);
    assert!(stdout.starts_with(BANNER_START), "{stdout}");
    assert!(stdout.ends_with(" prior to depclean.\n"), "{stdout}");
    assert_eq!(
        stderr,
        format!(
            "{NO_SYSTEM}!!! You have no world file.\n!!! Your @world set is empty.\n\
             !!! Aborting due to set configuration errors displayed above.\n"
        )
    );
    assert_eq!(status, Some(1));
}

/// create_cleanlist + _unmerge_display: an unreferenced package is listed
/// per cat/pn (no edge between removals, so unordered), then the counts.
#[test]
fn an_orphan_is_shown_in_the_unmerge_preview_with_the_counts() {
    let dir = tree(&["app-text/alpha"]);
    installed(dir.path(), "app-text/alpha-1", "app-text/beta");
    installed(dir.path(), "app-text/beta-1", "");
    installed(dir.path(), "app-text/gamma-2", "");
    let (stdout, stderr, status) = run(dir.path(), &["--depclean", "--pretend"]);
    assert!(stdout.starts_with(BANNER_START), "{stdout}");
    let tail = format!(
        "{CALCULATING}>>> Calculating removal order...\n\
         \n>>> These are the packages that would be unmerged:\n\
         \n app-text/gamma\n    selected: 2 \n   protected: none \n     omitted: none \n\
         \nAll selected packages: =app-text/gamma-2\n\
         \n>>> 'Selected' packages are slated for removal.\n\
         >>> 'Protected' and 'omitted' packages will not be removed.\n\n\
         Packages installed:   3\nPackages in world:    1\nPackages in system:   0\n\
         Required packages:    2\nNumber to remove:     1\n"
    );
    assert!(stdout.ends_with(&tail), "{stdout}");
    assert_eq!(stderr, NO_SYSTEM);
    assert_eq!(status, Some(0));
}

/// unresolved_deps(): a missing runtime dependency of a required package
/// stops a global depclean with the report on stderr and exit status 1.
#[test]
fn a_missing_runtime_dependency_aborts_with_the_report() {
    let dir = tree(&["app-text/alpha"]);
    installed(dir.path(), "app-text/alpha-1", "app-text/absent");
    let (stdout, stderr, status) = run(dir.path(), &["--depclean", "--pretend"]);
    assert!(stdout.ends_with(CALCULATING), "{stdout}");
    assert!(
        stderr.starts_with(&format!(
            "{NO_SYSTEM} * Dependencies could not be completely resolved due to\n\
             \x20* the following required packages not being installed:\n * \n\
             \x20*   app-text/absent pulled in by:\n *     app-text/alpha-1\n * \n"
        )),
        "{stderr}"
    );
    assert_eq!(status, Some(1));
}

/// --quiet drops the banner, the spinner and, with nothing to remove, the
/// counts (`if not cleanlist and "--quiet" in myopts: return`).
#[test]
fn quiet_with_nothing_to_remove_prints_nothing() {
    let dir = tree(&["app-text/alpha"]);
    installed(dir.path(), "app-text/alpha-1", "");
    let (stdout, _, status) = run(dir.path(), &["--depclean", "--pretend", "--quiet"]);
    assert_eq!(stdout, "");
    assert_eq!(status, Some(0));
}

/// show_parents (--verbose): each kept package with the set or package that
/// requires it; a package's dependency on itself records no parent.
#[test]
fn verbose_shows_what_pulls_each_package_in() {
    let dir = tree(&["app-text/alpha"]);
    installed(
        dir.path(),
        "app-text/alpha-1",
        "app-text/beta app-text/alpha",
    );
    installed(dir.path(), "app-text/beta-1", "");
    let (stdout, _, _) = run(dir.path(), &["--depclean", "--pretend", "--verbose"]);
    assert!(
        stdout.contains(&format!(
            "{CALCULATING}  app-text/alpha-1 pulled in by:\n    @selected requires app-text/alpha\n\n\
             \x20 app-text/beta-1 pulled in by:\n    app-text/alpha-1 requires app-text/beta\n\n\
             >>> No packages selected for removal by depclean\n"
        )),
        "{stdout}"
    );
}

/// action_depclean: an argument no installed package matches is reported,
/// and when none matches nothing is selected.
#[test]
fn an_argument_matching_nothing_selects_nothing() {
    let dir = tree(&["app-text/alpha"]);
    installed(dir.path(), "app-text/alpha-1", "");
    let (stdout, stderr, status) = run(dir.path(), &["--depclean", "--pretend", "app-text/omega"]);
    assert_eq!(stdout, ">>> No packages selected for removal by depclean\n");
    assert_eq!(stderr, "--- Couldn't find 'app-text/omega' to depclean.\n");
    assert_eq!(status, Some(1));
}

/// dep_zapdeps in the remove-mode graph asks `_dep_check_composite_db`
/// whether a choice is available (_emerge/depgraph.py:806-811): these
/// installed packages carry a KEYWORDS mask and have no ebuild
/// (`_equiv_ebuild_visible` fails, :12054-12072), so no choice is available
/// and the first choice of the first bin, other_installed, is taken
/// (portage/dep/dep_check.py:713-736, 812-816): beta stays. Checked with
/// emerge on this tree (no ebuilds): nothing is removed.
/// tests/depclean_remove_mode_graph.rs covers the in-graph choice with
/// visible ebuilds.
#[test]
fn without_ebuilds_the_first_any_of_choice_is_kept() {
    let dir = tree(&["app-text/alpha", "app-text/delta"]);
    installed(
        dir.path(),
        "app-text/alpha-1",
        "|| ( app-text/beta app-text/gamma )",
    );
    installed(dir.path(), "app-text/beta-1", "");
    installed(dir.path(), "app-text/gamma-1", "");
    installed(dir.path(), "app-text/delta-1", "app-text/gamma");
    let (stdout, _, _) = run(dir.path(), &["--depclean", "--pretend", "--quiet"]);
    assert_eq!(stdout, "");
}

/// The removal order of dependent removals (ordered unmerge, one block per
/// package): parents before the packages they depend on.
#[test]
fn dependent_removals_are_listed_parents_first() {
    let dir = tree(&["app-text/alpha"]);
    installed(dir.path(), "app-text/alpha-1", "");
    installed(dir.path(), "app-text/beta-1", "app-text/gamma");
    installed(dir.path(), "app-text/gamma-1", "");
    let (stdout, _, _) = run(dir.path(), &["--depclean", "--pretend", "--quiet"]);
    assert!(
        stdout.starts_with("app-text/beta: 1 none none \napp-text/gamma: 1 none none \n\n"),
        "{stdout}"
    );
}

/// _unmerge_display protects a PORTAGE_PACKAGE_ATOM match only when
/// `root_config.root == "/"`. RootConfig.root is settings["EROOT"], so in a
/// tree under its own EPREFIX (the oracle's PORTAGE_OVERRIDE_EPREFIX=<tree>)
/// an unneeded sys-apps/portage is selected like any other package, with no
/// eerror (legacy output: "sys-apps/portage: 3.0 none none").
#[test]
fn portage_itself_is_only_protected_on_the_live_root() {
    let dir = tree(&["app-text/alpha"]);
    installed(dir.path(), "app-text/alpha-1", "");
    installed(dir.path(), "sys-apps/portage-3.0", "");
    let (stdout, stderr, status) = run(dir.path(), &["--depclean", "--pretend", "--quiet"]);
    assert_eq!(
        stdout,
        "sys-apps/portage: 3.0 none none \n\nAll selected packages: =sys-apps/portage-3.0\n\
         Packages installed:   2\nPackages in world:    1\nPackages in system:   0\n\
         Required packages:    1\nNumber to remove:     1\n"
    );
    assert_eq!(stderr, NO_SYSTEM);
    assert_eq!(status, Some(0));
}

/// FakeVartree._sync keeps one package per slot, the highest COUNTER
/// (_emerge/FakeVartree.py:328-367): of two versions recorded in one slot,
/// the one with the higher COUNTER is the one whose dependency is missing.
#[test]
fn a_damaged_slot_keeps_the_highest_counter() {
    let dir = tree(&["app-text/alpha"]);
    installed(dir.path(), "app-text/alpha-2", ">=app-text/beta-3");
    installed(dir.path(), "app-text/alpha-3", "app-text/gamma");
    let vdb = diverge::vardb::vdb_path(dir.path());
    write(&vdb.join("app-text/alpha-2/COUNTER"), "2\n");
    write(&vdb.join("app-text/alpha-3/COUNTER"), "1\n");
    let (_, stderr, status) = run(dir.path(), &["--depclean", "--pretend"]);
    assert_eq!(status, Some(1));
    assert!(
        stderr.contains(" *   >=app-text/beta-3 pulled in by:\n *     app-text/alpha-2\n"),
        "{stderr}"
    );
    assert!(!stderr.contains("app-text/gamma"), "{stderr}");
}

/// dep_zapdeps with no available choice (dep_check.py:713-736, 812-816):
/// other_installed_any_slot (a choice whose cp is installed in another
/// version) comes before other, whatever the order in the || group.
#[test]
fn an_unsatisfied_any_of_reports_the_choice_whose_cp_is_installed() {
    let dir = tree(&["app-text/alpha"]);
    installed(
        dir.path(),
        "app-text/alpha-1",
        "|| ( app-text/nowhere <app-text/beta-1.5 )",
    );
    installed(dir.path(), "app-text/beta-3", "");
    let (_, stderr, status) = run(dir.path(), &["--depclean", "--pretend"]);
    assert_eq!(status, Some(1));
    assert!(
        stderr.contains(" *   <app-text/beta-1.5 pulled in by:\n *     app-text/alpha-1\n"),
        "{stderr}"
    );
}
