//! Resolver tests for keyword autounmask.
//!
//! Reference:
//! - `research/portage/lib/portage/tests/resolver/test_autounmask.py`
//!   (keyword-change cases: app-misc/Z -> app-misc/Y, both ~x86)

use diverge::dbapi::PackageDb;
use diverge::depgraph::{ResolveFailure, ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg};

/// Package metadata with explicit KEYWORDS.
fn pkg_kw(keywords: &[&str], deps: &[(&str, &str)]) -> diverge::dbapi::PackageMetadata {
    let mut meta = pkg(deps);
    meta.keywords = keywords.iter().map(|s| s.to_string()).collect();
    meta
}

#[test]
fn autounmask_off_fails_on_unstable_only_package() {
    // app-misc/Z is ~x86 only; without autounmask the request fails.
    let available = db(&[
        (
            "app-misc/Z-1",
            pkg_kw(&["~x86"], &[("DEPEND", "app-misc/Y")]),
        ),
        ("app-misc/Y-1", pkg_kw(&["~x86"], &[])),
    ]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["app-misc/Z"]);
    assert!(!outcome.is_success());
    assert!(outcome.unstable_keywords.is_empty());
}

#[test]
fn autounmask_proposes_keyword_changes() {
    // With autounmask, the unstable Z and its unstable dep Y are surfaced as
    // keyword changes; the merge list is computed but the outcome flags that
    // approval is required (matching emerge's success=False + unstable_keywords).
    let available = db(&[
        (
            "app-misc/Z-1",
            pkg_kw(&["~x86"], &[("DEPEND", "app-misc/Y")]),
        ),
        ("app-misc/Y-1", pkg_kw(&["~x86"], &[])),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_autounmask(true);
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["app-misc/Z"]);

    assert!(outcome.needs_autounmask(), "{:?}", outcome);
    assert_eq!(outcome.error, Some(ResolveFailure::AutounmaskRequired));
    // Both unstable packages are in the merge list and flagged.
    assert!(outcome.mergelist.contains(&"app-misc/Z-1".to_string()));
    assert!(outcome.mergelist.contains(&"app-misc/Y-1".to_string()));
    let mut flagged = outcome.unstable_keywords.clone();
    flagged.sort();
    assert_eq!(flagged, vec!["app-misc/Y-1", "app-misc/Z-1"]);
    // Dependency Y merges before Z.
    let pos = |c: &str| outcome.mergelist.iter().position(|x| x == c).unwrap();
    assert!(pos("app-misc/Y-1") < pos("app-misc/Z-1"));
}

#[test]
fn autounmask_prefers_stable_when_available() {
    // app-misc/V (~x86) deps >=app-misc/W-2; W-1 is stable, W-2 is ~x86.
    // Only V itself needs a keyword change for its own atom resolution; with a
    // stable W-1 present but not satisfying >=W-2, W-2 is also unmasked.
    let available = db(&[
        (
            "app-misc/V-1",
            pkg_kw(&["~x86"], &[("DEPEND", ">=app-misc/W-2")]),
        ),
        ("app-misc/W-1", pkg_kw(&["x86"], &[])),
        ("app-misc/W-2", pkg_kw(&["~x86"], &[])),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_autounmask(true);
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["app-misc/V"]);
    assert!(outcome.needs_autounmask(), "{:?}", outcome);
    assert!(outcome.mergelist.contains(&"app-misc/W-2".to_string()));
    assert!(!outcome.mergelist.contains(&"app-misc/W-1".to_string()));
}

#[test]
fn autounmask_keep_keywords_proposes_no_keyword_changes() {
    // `--autounmask-keep-keywords=y`: Portage's depgraph
    // (`_wrapped_select_pkg_highest_available_imp` autounmask levels) never
    // adds the allow_unstable_keywords level, so an unstable-only dependency
    // stays unsatisfied: success=False with no merge list and no keyword
    // changes (`test_autounmask_keep_keywords.py`).
    let available = db(&[
        (
            "app-misc/Z-1",
            pkg_kw(&["x86"], &[("DEPEND", "app-misc/Y")]),
        ),
        ("app-misc/Y-1", pkg_kw(&["~x86"], &[])),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default()
        .with_autounmask(true)
        .with_autounmask_keep_keywords(true);
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["app-misc/Z"]);
    assert!(!outcome.is_success());
    assert!(!outcome.needs_autounmask(), "{:?}", outcome);
    assert!(outcome.unstable_keywords.is_empty());
    assert!(outcome.mergelist.is_empty());
}

#[test]
fn autounmask_reports_keyword_change_when_resolution_still_fails() {
    // Portage's _pkg_visibility_check adds a package to
    // _needed_unstable_keywords as soon as autounmask selects it, so a ~x86
    // dependency is still reported when the resolution then fails on a
    // missing one (app-misc/Missing has no ebuild).
    let available = db(&[
        (
            "app-misc/A-1",
            pkg_kw(&["x86"], &[("RDEPEND", "app-misc/B app-misc/Missing")]),
        ),
        ("app-misc/B-1", pkg_kw(&["~x86"], &[])),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_autounmask(true);
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["app-misc/A"]);
    assert!(!outcome.is_success());
    assert!(
        matches!(outcome.error, Some(ResolveFailure::Unsatisfied(_))),
        "{:?}",
        outcome
    );
    assert_eq!(outcome.unstable_keywords, vec!["app-misc/B-1"]);
    assert!(!outcome.needs_autounmask());
}

/// Portage's first run already has the allow_unstable_keywords autounmask
/// level (_select_pkg_highest_available_imp tries it when nothing visible
/// matches), records the change in _needed_unstable_keywords when it selects
/// the package, and need_config_change stops _backtrack_depgraph after that
/// run. So the newest parent is kept with the keyword change; Portage never
/// backtracks to the older parent that needs none.
#[test]
fn keyword_change_in_the_first_run_is_not_backtracked_away() {
    let available = db(&[
        ("app-misc/A-1", pkg_kw(&["x86"], &[])),
        (
            "app-misc/A-2",
            pkg_kw(&["x86"], &[("RDEPEND", "app-misc/B")]),
        ),
        ("app-misc/B-1", pkg_kw(&["~x86"], &[])),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_autounmask(true);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);

    assert_eq!(outcome.error, Some(ResolveFailure::AutounmaskRequired));
    assert_eq!(outcome.mergelist, ["app-misc/B-1", "app-misc/A-2"]);
    assert_eq!(outcome.unstable_keywords, ["app-misc/B-1"]);

    // Without the keyword level (--autounmask-keep-keywords) the run records
    // nothing and backtracking masks A-2 as usual.
    let keep = ResolveParams::default()
        .with_autounmask(true)
        .with_autounmask_keep_keywords(true);
    let kept = Resolver::new(&available, &installed, keep).resolve(&["app-misc/A"]);
    assert_eq!(kept.error, None);
    assert_eq!(kept.mergelist, ["app-misc/A-1"]);
}

/// The keyword change stays reported when the run that recorded it then fails
/// on a missing dependency: need_config_change still stops _backtrack_depgraph,
/// so the older parent is not tried.
#[test]
fn keyword_change_is_reported_when_the_same_run_fails_on_a_missing_dependency() {
    let available = db(&[
        ("app-misc/A-1", pkg_kw(&["x86"], &[])),
        (
            "app-misc/A-2",
            pkg_kw(&["x86"], &[("RDEPEND", "app-misc/B")]),
        ),
        (
            "app-misc/B-1",
            pkg_kw(&["~x86"], &[("RDEPEND", "app-misc/D")]),
        ),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_autounmask(true);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);

    assert_eq!(
        outcome.error,
        Some(ResolveFailure::Unsatisfied("app-misc/D".to_string()))
    );
    assert_eq!(outcome.unstable_keywords, ["app-misc/B-1"]);
}

/// The keyword-relaxed run keeps its whole serialized graph
/// (_serialize_tasks): a weak blocker of the unmasked package schedules the
/// [uninstall] task _validate_blockers adds.
#[test]
fn keyword_change_keeps_the_uninstall_task_of_the_relaxed_run() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg_kw(&["x86"], &[("RDEPEND", "app-misc/B")]),
        ),
        (
            "app-misc/B-1",
            pkg_kw(&["~x86"], &[("RDEPEND", "!app-misc/C")]),
        ),
        ("app-misc/C-1", pkg_kw(&["x86"], &[])),
    ]);
    let installed = db(&[("app-misc/C-1", pkg_kw(&["x86"], &[]))]);
    let params = ResolveParams::default().with_autounmask(true);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);

    assert_eq!(outcome.error, Some(ResolveFailure::AutounmaskRequired));
    assert_eq!(outcome.unstable_keywords, ["app-misc/B-1"]);
    assert_eq!(
        outcome.mergelist,
        [
            "app-misc/B-1",
            "[uninstall]app-misc/C-1",
            "!app-misc/C",
            "app-misc/A-1",
        ]
    );
}

/// A slot conflict that one version settles for every parent is solved inside
/// the run (_solve_non_slot_operator_slot_conflicts, backtrack: 0), so a
/// keyword change recorded in that run does not stop it: every parent gets
/// the unmasked version.
#[test]
fn keyword_change_does_not_stop_an_in_run_slot_conflict_solution() {
    let available = db(&[
        ("dev-libs/A-1", pkg_kw(&["x86"], &[])),
        ("dev-libs/A-2", pkg_kw(&["~x86"], &[])),
        (
            "dev-libs/B-1",
            pkg_kw(&["x86"], &[("DEPEND", "dev-libs/A")]),
        ),
        (
            "dev-libs/C-1",
            pkg_kw(&["x86"], &[("DEPEND", ">=dev-libs/A-2")]),
        ),
        (
            "dev-libs/D-1",
            pkg_kw(&["x86"], &[("DEPEND", "dev-libs/A")]),
        ),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_autounmask(true);
    let outcome = Resolver::new(&available, &installed, params).resolve(&[
        "dev-libs/B",
        "dev-libs/C",
        "dev-libs/D",
    ]);

    assert_eq!(outcome.error, Some(ResolveFailure::AutounmaskRequired));
    assert_eq!(outcome.unstable_keywords, ["dev-libs/A-2"]);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/A-2",
            "dev-libs/B-1",
            "dev-libs/C-1",
            "dev-libs/D-1"
        ]
    );
}
