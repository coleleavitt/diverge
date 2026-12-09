//! Circular-dependency backtracking, as `_emerge/depgraph.py`
//! `_serialize_tasks` (:10293-10324), `_emerge/resolver/backtracking.py`
//! (`_feedback_config`, `get_best_run`) and `portage/dep/dep_check.py`
//! `dep_zapdeps` (:673-692) do it:
//! - a cycle no priority level breaks records, for every node of every
//!   `get_cycles(ignore_medium_soft)` cycle, the member whose edge leads to
//!   it (`circular_child`), and restarts as a config step (one counted
//!   backtrack, no parent masked, no `||` choice rejected);
//! - the rerun's dep_zapdeps bins an `||` choice whose atom (not satisfied by
//!   an installed package) matches a recorded child of the parent in `other`;
//! - a cycle through a node already recorded is an unsolved_cycle: no
//!   restart, and the run is shown as it is (need_display_problems);
//! - the config node is terminal while no mask was taken before it, so
//!   get_best_run shows its run when later masks run out.
//!
//! Checked against emerge with the theseus harness (`local_check`): the
//! `|| ( x y )` / `x DEPEND a` cases below give `backtrack: 1/20` (success
//! via y), `backtrack: 2/20` showing y-2's missing `x/m`, and `backtrack:
//! 2/20` showing the cycle.

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{
    CircularDependency,
    CircularNode,
    ResolveFailure,
    ResolveParams,
    Resolver,
};

fn pkg(deps: &[(&str, &str)]) -> PackageMetadata {
    let mut meta = PackageMetadata {
        slot: Some("0".to_string()),
        sub_slot: None,
        repo: Some("test_repo".to_string()),
        eapi: Some("7".to_string()),
        iuse: Vec::new(),
        use_enabled: Vec::new(),
        keywords: vec!["x86".to_string()],
        deps: Default::default(),
    };
    for (key, value) in deps {
        meta.deps.insert((*key).to_string(), (*value).to_string());
    }
    meta
}

fn db(entries: &[(&str, PackageMetadata)]) -> PackageDb {
    let mut db = PackageDb::new();
    for (cpv, meta) in entries {
        db.insert(*cpv, meta.clone());
    }
    db
}

fn node(cpv: &str) -> CircularNode {
    CircularNode {
        cpv: cpv.to_string(),
        installed: false,
    }
}

/// `a DEPEND || ( x y )` with `x DEPEND a`, plus the given y versions.
fn or_cycle(ys: &[(&str, PackageMetadata)]) -> PackageDb {
    let mut entries = vec![
        ("x/a-1", pkg(&[("DEPEND", "|| ( x/x x/y )")])),
        ("x/x-1", pkg(&[("DEPEND", "x/a")])),
    ];
    entries.extend(ys.iter().cloned());
    db(&entries)
}

#[test]
fn cycle_records_circular_children_and_restarts_as_a_config_step() {
    let available = or_cycle(&[("x/y-1", pkg(&[]))]);
    let installed = PackageDb::new();
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve_plan(&["x/a"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(
        outcome.mergelist,
        vec!["x/y-1".to_string(), "x/a-1".to_string()]
    );
    // One restart (`backtracked += 1`), counted as a config step.
    assert_eq!(outcome.config_steps, 1);
    assert_eq!(outcome.mask_steps, 0);
    // cycle [x-1, a-1] from node a-1 and [a-1, x-1] from node x-1: each
    // node's circular_child is the member whose edge leads to it.
    let expected: CircularDependency = [
        (node("x/a-1"), [node("x/x-1")].into()),
        (node("x/x-1"), [node("x/a-1")].into()),
    ]
    .into();
    assert_eq!(outcome.circular_dependency, expected);
}

#[test]
fn best_run_is_the_terminal_config_node_after_masks_run_out() {
    // cycle -> config node: a takes y-2, whose x/m is missing -> mask y-2
    // (non-terminal) -> a takes y-1, which blocks a: unsolved, no restart.
    // get_best_run picks the config node, so y-2's missing x/m is shown.
    let available = or_cycle(&[
        ("x/y-2", pkg(&[("DEPEND", "x/m")])),
        ("x/y-1", pkg(&[("RDEPEND", "!x/a")])),
    ]);
    let installed = PackageDb::new();
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve_plan(&["x/a"]);
    assert_eq!(
        outcome.error,
        Some(ResolveFailure::Unsatisfied("x/m".to_string()))
    );
    assert_eq!(
        outcome
            .missing_parent
            .as_ref()
            .map(|parent| parent.cpv.as_str()),
        Some("x/y-2")
    );
    assert!(!outcome.circular_deps_for_display);
    assert_eq!(outcome.config_steps, 1);
    // No merge list: _serialized_tasks_cache is never filled.
    assert!(outcome.mergelist.is_empty());
}

#[test]
fn unsolved_cycle_is_shown_with_every_step_counted() {
    // cycle -> config node: a takes y-1, whose x/m is missing -> y-1 masked
    // (its || choice is left without a package) -> a takes x again: the
    // cycle runs through recorded nodes (unsolved_cycle), so the run is
    // shown as it is after one config and one mask step.
    let available = or_cycle(&[("x/y-1", pkg(&[("DEPEND", "x/m")]))]);
    let installed = PackageDb::new();
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve_plan(&["x/a"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::CircularDependency(_))),
        "{:?}",
        outcome.error
    );
    assert!(outcome.circular_deps_for_display);
    assert_eq!(outcome.config_steps, 1);
    assert_eq!(outcome.mask_steps + outcome.missing_dep_masks.len(), 1);
}

#[test]
fn cycle_without_any_choice_restarts_once_then_is_unsolved() {
    let available = db(&[
        ("x/a-1", pkg(&[("DEPEND", "x/x")])),
        ("x/x-1", pkg(&[("DEPEND", "x/a")])),
    ]);
    let installed = PackageDb::new();
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve_plan(&["x/a"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::CircularDependency(_))
    ));
    assert!(outcome.circular_deps_for_display);
    assert_eq!(outcome.config_steps, 1);
    assert_eq!(outcome.mask_steps, 0);
}

#[test]
fn without_backtracking_the_cycle_is_shown_without_a_restart() {
    // `if unsolved_cycle or not self._dynamic_config._allow_backtracking:
    // self._dynamic_config._skip_restart = True` (depgraph.py:10319-10320).
    let available = or_cycle(&[("x/y-1", pkg(&[]))]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_allow_backtracking(false);
    let outcome = Resolver::new(&available, &installed, params).resolve_plan(&["x/a"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::CircularDependency(_))
    ));
    assert!(outcome.circular_deps_for_display);
    assert_eq!(outcome.config_steps, 0);
}

#[test]
fn a_node_parameter_demotes_the_choice_from_the_first_run() {
    // A backtrack node holding the cycle (`_dynamic_config.
    // _circular_dependency`, depgraph.py:705) makes dep_zapdeps bin the x
    // choice in `other` at once: no cycle, no further restart.
    let available = or_cycle(&[("x/y-1", pkg(&[]))]);
    let installed = PackageDb::new();
    let circular: CircularDependency = [(node("x/a-1"), [node("x/x-1")].into())].into();
    let params = ResolveParams::default().with_circular_dependency(&circular);
    let outcome = Resolver::new(&available, &installed, params).resolve_plan(&["x/a"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(
        outcome.mergelist,
        vec!["x/y-1".to_string(), "x/a-1".to_string()]
    );
    assert_eq!(outcome.config_steps, 0);
}

#[test]
fn a_recorded_node_met_again_is_an_unsolved_cycle_at_once() {
    // `if node in self._dynamic_config._circular_dependency: unsolved_cycle
    // = True` (depgraph.py:10309-10310): only the node keys count, so a
    // parameter keyed by x-1 alone leaves a's choice as it is, and the cycle
    // through x-1 is unsolved on the first run.
    let available = or_cycle(&[("x/y-1", pkg(&[]))]);
    let installed = PackageDb::new();
    let circular: CircularDependency = [(node("x/x-1"), [node("x/q-1")].into())].into();
    let params = ResolveParams::default().with_circular_dependency(&circular);
    let outcome = Resolver::new(&available, &installed, params).resolve_plan(&["x/a"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::CircularDependency(_))
    ));
    assert!(outcome.circular_deps_for_display);
    assert_eq!(outcome.config_steps, 0);
}

#[test]
fn the_installed_instance_is_another_parent() {
    // circular_dependency is keyed by Package: the installed a-1 is not the
    // ebuild a-1 the graph merges, so its entry demotes nothing for it; the
    // first run cycles and restarts once.
    let available = or_cycle(&[("x/y-1", pkg(&[]))]);
    let installed = PackageDb::new();
    let circular: CircularDependency = [(
        CircularNode {
            cpv: "x/a-1".to_string(),
            installed: true,
        },
        [node("x/x-1")].into(),
    )]
    .into();
    let params = ResolveParams::default().with_circular_dependency(&circular);
    let outcome = Resolver::new(&available, &installed, params).resolve_plan(&["x/a"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.config_steps, 1);
}

#[test]
fn an_atom_an_installed_package_satisfies_is_no_circular_atom() {
    // `if vardb.match(atom): continue` (dep_check.py:681-684): with x-1
    // installed the recorded child does not demote the x choice, which the
    // installed package satisfies, so y is never pulled in.
    let available = or_cycle(&[("x/y-1", pkg(&[]))]);
    let installed = db(&[("x/x-1", pkg(&[("DEPEND", "x/a")]))]);
    let circular: CircularDependency = [(node("x/a-1"), [node("x/x-1")].into())].into();
    let params = ResolveParams::default().with_circular_dependency(&circular);
    let outcome = Resolver::new(&available, &installed, params).resolve_plan(&["x/a"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["x/a-1".to_string()]);
}
