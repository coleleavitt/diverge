//! `_slot_conflict_backtrack_abi` probes a built parent's `:=` dependency
//! through `_slot_operator_update_probe_slot_conflict` (Portage
//! `_emerge/depgraph.py:2468-2483`): the probe without an autounmask level
//! first, then, with autounmask on, once per `_autounmask_levels` level.
//! At a level, `_iter_similar_available` (:3030-3072) runs
//! `_pkg_visibility_check(pkg, autounmask_level)`, which records the keyword
//! or package.mask change of every replacement parent it reaches
//! (:7670-7682) even when that parent is no update. The change goes into
//! `_backtrack_infos["config"]`, so every later run carries it
//! (`Backtracker._feedback_config`), and the reported run lists it, while
//! `_display_autounmask` shows only changes of packages in the graph
//! (:10841-10843). Each case was checked against emerge with local_check.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::depgraph::ResolveOutcome;
use diverge::session::Session;

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn ebuild(root: &Path, cpv: &str, slot: &str, keywords: &str, rdepend: &str) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let pn = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pn}-{ver}.ebuild")),
        &format!("EAPI=\"5\"\nSLOT=\"{slot}\"\nKEYWORDS=\"{keywords}\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

fn installed(root: &Path, cpv: &str, slot: &str, rdepend: &str) {
    let pkg = root.join("var/db/pkg").join(cpv);
    write(&pkg.join("SLOT"), &format!("{slot}\n"));
    write(&pkg.join("EAPI"), "5\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
    write(&pkg.join("repository"), "gentoo\n");
}

/// Installed A-1 (world) was built against B's sub-slot 1 and wants
/// `<B-2`; `emerge B` pulls B-2 (sub-slot 2), so B:0 conflicts. A-2 is the
/// only A that could take B-2, and only ~arch (`a2_keywords`) or
/// package.mask'ed (`mask_a2`) hides it.
fn tree(a2_keywords: &str, mask_a2: bool, stable_replacement: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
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
    if mask_a2 {
        write(&root.join("etc/portage/package.mask"), "=dev-libs/A-2\n");
    }
    ebuild(root, "dev-libs/A-1", "0", "amd64", "<dev-libs/B-2:=");
    if stable_replacement {
        ebuild(root, "dev-libs/A-1.5", "0", "amd64", "dev-libs/B:=");
    }
    ebuild(root, "dev-libs/A-2", "0", a2_keywords, "dev-libs/B:=");
    ebuild(root, "dev-libs/B-1", "0/1", "amd64", "");
    ebuild(root, "dev-libs/B-2", "0/2", "amd64", "");
    installed(root, "dev-libs/A-1", "0/0", "<dev-libs/B-2:0/1=");
    installed(root, "dev-libs/B-1", "0/1", "");
    write(&root.join("var/lib/portage/world"), "dev-libs/A\n");
    dir
}

fn resolve(root: &Path) -> (ResolveOutcome, bool) {
    let session = Session::load(root, root).unwrap();
    session.resolve_with_mergelist_state(
        &EmergeRequest::parse(["--autounmask=y", "dev-libs/B"]).unwrap(),
    )
}

/// Only the keyword level unmasks A-2, which still finds no update (B-2 is
/// A's child already). Its change is recorded and carried, the conflict
/// backtracking goes on (A-2 never joins the graph, so need_config_change
/// stays false) to `[ebuild R] dev-libs/B-1` at backtrack 3/20, and the
/// change is not displayed.
#[test]
fn a_replacement_parent_the_keyword_level_reaches_is_recorded() {
    let dir = tree("~amd64", false, false);
    let (outcome, has_mergelist) = resolve(dir.path());
    assert!(has_mergelist);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, vec!["dev-libs/B-1".to_string()]);
    assert_eq!(outcome.unstable_keywords, vec!["dev-libs/A-2".to_string()]);
    assert_eq!(outcome.graph_unstable_keywords().count(), 0);

    let session = Session::load(dir.path(), dir.path()).unwrap();
    let (stdout, _) = session
        .pretend_streams(&EmergeRequest::parse(["-p", "--autounmask=y", "dev-libs/B"]).unwrap());
    assert!(stdout.contains("(backtrack: 3/20)"), "{stdout}");
    assert!(!stdout.contains("keyword changes"), "{stdout}");
}

/// The same through the package.mask levels (`_needed_p_mask_changes`).
#[test]
fn a_replacement_parent_the_mask_level_reaches_is_recorded() {
    let dir = tree("amd64", true, false);
    let (outcome, _) = resolve(dir.path());
    assert_eq!(outcome.mergelist, vec!["dev-libs/B-1".to_string()]);
    assert_eq!(outcome.p_mask_changes, vec!["dev-libs/A-2".to_string()]);
    assert!(outcome.unstable_keywords.is_empty());
}

/// A visible A-1.5 lets the level-less probe find the update, so the
/// levels never run and A-2's keyword change is never recorded.
#[test]
fn the_levels_do_not_run_when_the_level_less_probe_finds_an_update() {
    let dir = tree("~amd64", false, true);
    let (outcome, _) = resolve(dir.path());
    assert!(outcome.unstable_keywords.is_empty(), "{outcome:?}");
}

/// --autounmask-keep-keywords=y leaves the keyword levels out
/// (`_autounmask_levels`, :7512-7520), so nothing is recorded.
#[test]
fn keep_keywords_records_no_probe_keyword_change() {
    let dir = tree("~amd64", false, false);
    let session = Session::load(dir.path(), dir.path()).unwrap();
    let (outcome, _) = session.resolve_with_mergelist_state(
        &EmergeRequest::parse([
            "--autounmask=y",
            "--autounmask-keep-keywords=y",
            "dev-libs/B",
        ])
        .unwrap(),
    );
    assert!(outcome.unstable_keywords.is_empty(), "{outcome:?}");
    assert_eq!(outcome.mergelist, vec!["dev-libs/B-1".to_string()]);
}
