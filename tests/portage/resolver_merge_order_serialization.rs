//! Order of ready packages in the merge list.
//!
//! References:
//! - `research/portage/lib/_emerge/depgraph.py` (`_resolve` adds every
//!   argument's package before `_create_graph` pops `_dep_stack` last in,
//!   first out; `_add_pkg_deps` meets RDEPEND, PDEPEND, DEPEND, BDEPEND in
//!   that order; `_serialize_tasks` sorts the digraph by
//!   `cmp_merge_preference` (more parents first), keeps non-root nomerge
//!   nodes and lists `leaf_nodes` in digraph order, popping all of them
//!   at once except in --tree mode)
//! - `research/portage/lib/_emerge/digraph.py` (`leaf_nodes` follows
//!   insertion order)
//! - `research/portage/lib/_emerge/DepPriorityNormalRange.py` and
//!   `DepPrioritySatisfiedRange.py` (the ignore levels `_serialize_tasks`
//!   retries leaf selection with)
//!
//! Every expectation below was checked against emerge.

use diverge::dbapi::PackageDb;
use diverge::depgraph::{ResolveFailure, ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg, pkg_slot};

fn mergelist(available: &PackageDb, targets: &[&str], params: ResolveParams) -> Vec<String> {
    let outcome = Resolver::new(available, &PackageDb::new(), params).resolve(targets);
    assert_eq!(outcome.error, None);
    outcome.mergelist
}

#[test]
fn ready_packages_follow_argument_order() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[])),
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(
            &available,
            &["dev-libs/C", "dev-libs/A", "dev-libs/B"],
            ResolveParams::default()
        ),
        ["dev-libs/C-1", "dev-libs/A-1", "dev-libs/B-1"]
    );
}

#[test]
fn dependencies_follow_atom_order_and_dependency_kind_order() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/C dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(&available, &["dev-libs/A"], ResolveParams::default()),
        ["dev-libs/C-1", "dev-libs/B-1", "dev-libs/A-1"]
    );

    let available = db(&[
        (
            "dev-libs/A-1",
            pkg(&[
                ("BDEPEND", "dev-libs/E"),
                ("DEPEND", "dev-libs/C"),
                ("RDEPEND", "dev-libs/B"),
                ("PDEPEND", "dev-libs/D"),
            ]),
        ),
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/C-1", pkg(&[])),
        ("dev-libs/D-1", pkg(&[])),
        ("dev-libs/E-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(&available, &["dev-libs/A"], ResolveParams::default()),
        [
            "dev-libs/B-1",
            "dev-libs/D-1",
            "dev-libs/C-1",
            "dev-libs/E-1",
            "dev-libs/A-1",
        ]
    );
}

/// `depgraph._minimize_children` (depgraph.py:4792-4870) yields the atoms of
/// a dependency string grouped by the cp of their package (`cp_pkg_map`, in
/// the order the cps are first reached), so a later atom of a cp joins the
/// digraph before an atom of another cp listed between them. Inside a cp with
/// several packages the atoms come in the order Python iterates the
/// `cp_atoms` set of atom strings. Checked against emerge for both atom
/// orders.
#[test]
fn atoms_of_one_cp_are_yielded_together_at_its_first_place() {
    for rdepend in [
        "dev-libs/B:1 dev-libs/C dev-libs/B:2",
        "dev-libs/B:2 dev-libs/C >=dev-libs/C-1 dev-libs/B:1",
    ] {
        let available = db(&[
            ("dev-libs/A-1", pkg(&[("RDEPEND", rdepend)])),
            ("dev-libs/B-1", pkg_slot("1", &[])),
            ("dev-libs/B-2", pkg_slot("2", &[])),
            ("dev-libs/C-1", pkg(&[])),
        ]);
        assert_eq!(
            mergelist(&available, &["dev-libs/A"], ResolveParams::default()),
            [
                "dev-libs/B-2",
                "dev-libs/B-1",
                "dev-libs/C-1",
                "dev-libs/A-1"
            ],
            "{rdepend}"
        );
    }
}

#[test]
fn the_dependency_stack_is_last_in_first_out() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B dev-libs/C")])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/D")])),
        ("dev-libs/C-1", pkg(&[("RDEPEND", "dev-libs/E")])),
        ("dev-libs/D-1", pkg(&[])),
        ("dev-libs/E-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(&available, &["dev-libs/A"], ResolveParams::default()),
        [
            "dev-libs/E-1",
            "dev-libs/D-1",
            "dev-libs/B-1",
            "dev-libs/C-1",
            "dev-libs/A-1",
        ]
    );

    let available = db(&[
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/X")])),
        ("dev-libs/C-1", pkg(&[("RDEPEND", "dev-libs/Y")])),
        ("dev-libs/X-1", pkg(&[])),
        ("dev-libs/Y-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(
            &available,
            &["dev-libs/B", "dev-libs/C"],
            ResolveParams::default()
        ),
        [
            "dev-libs/Y-1",
            "dev-libs/X-1",
            "dev-libs/B-1",
            "dev-libs/C-1"
        ]
    );
}

#[test]
fn packages_with_more_parents_come_first() {
    let available = db(&[
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/X")])),
        ("dev-libs/C-1", pkg(&[("RDEPEND", "dev-libs/X")])),
        ("dev-libs/D-1", pkg(&[("RDEPEND", "dev-libs/Y")])),
        ("dev-libs/X-1", pkg(&[])),
        ("dev-libs/Y-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(
            &available,
            &["dev-libs/B", "dev-libs/C", "dev-libs/D"],
            ResolveParams::default()
        ),
        [
            "dev-libs/X-1",
            "dev-libs/Y-1",
            "dev-libs/B-1",
            "dev-libs/C-1",
            "dev-libs/D-1",
        ]
    );

    // A package that is also an argument has no extra parent for it.
    let available = db(&[
        ("dev-libs/Q-1", pkg(&[("RDEPEND", "dev-libs/C")])),
        ("dev-libs/C-1", pkg(&[])),
        ("dev-libs/X-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(
            &available,
            &["dev-libs/X", "dev-libs/Q"],
            ResolveParams::default()
        ),
        ["dev-libs/C-1", "dev-libs/X-1", "dev-libs/Q-1"]
    );
}

#[test]
fn an_argument_that_is_also_a_dependency_keeps_its_argument_position() {
    let available = db(&[
        ("app-misc/A-1", pkg(&[])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "app-misc/A dev-libs/C")])),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(
            &available,
            &["dev-libs/B", "dev-libs/C"],
            ResolveParams::default()
        ),
        ["dev-libs/C-1", "app-misc/A-1", "dev-libs/B-1"]
    );
}

#[test]
fn an_installed_argument_orders_its_dependencies_by_dependency_kind() {
    // The argument's installed package is a digraph root too: its RDEPEND
    // child enters the digraph before its DEPEND child, even when the
    // RDEPEND child is in DEPEND too (checked against
    // emerge --pretend --update --deep @world).
    let deps = [
        ("DEPEND", "dev-libs/B sys-libs/D"),
        ("RDEPEND", "sys-libs/D"),
    ];
    let available = db(&[
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/C-1", pkg(&deps)),
        ("sys-libs/D-1", pkg(&[])),
        ("sys-libs/D-2", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/C-1", pkg(&deps)), ("sys-libs/D-1", pkg(&[]))]);
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_update(true)
            .with_deep(true)
            .with_dynamic_deps(true),
    )
    .resolve(&["dev-libs/C"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["sys-libs/D-2", "dev-libs/B-1"]);
}

#[test]
fn tree_mode_pops_one_package_with_a_parent_at_a_time() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B dev-libs/C")])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/D")])),
        ("dev-libs/C-1", pkg(&[("RDEPEND", "dev-libs/E")])),
        ("dev-libs/D-1", pkg(&[])),
        ("dev-libs/E-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(
            &available,
            &["dev-libs/A"],
            ResolveParams::default().with_tree_mode(true)
        ),
        [
            "dev-libs/E-1",
            "dev-libs/C-1",
            "dev-libs/D-1",
            "dev-libs/B-1",
            "dev-libs/A-1",
        ]
    );
}

/// `_serialize_tasks` schedules the uninstall of x-1 (y blocks it, and x-2
/// needs y, so nothing else is a leaf) and makes the merge in x-1's slot a
/// child of the uninstall task (`mygraph.add(slot_node, uninst_task, ...)`,
/// depgraph.py:10244-10252). In --tree mode only one leaf with a parent is
/// popped ("Removing a root node ... will not produce a leaf node, so avoid
/// it", :9809-9833), so x-2, whose parent is the uninstall task, goes before
/// the parentless argument w. Without that edge w is popped first (checked
/// against emerge -pt).
#[test]
fn tree_mode_counts_a_scheduled_uninstall_as_the_parent_of_its_slot_merge() {
    let available = db(&[
        ("dev-libs/x-1", pkg(&[])),
        ("dev-libs/x-2", pkg(&[("RDEPEND", "dev-libs/y")])),
        ("dev-libs/y-1", pkg(&[("RDEPEND", "!<dev-libs/x-2")])),
        ("dev-libs/w-1", pkg(&[("RDEPEND", "dev-libs/y")])),
    ]);
    let installed = db(&[("dev-libs/x-1", pkg(&[]))]);
    let targets = ["dev-libs/w", "dev-libs/x"];
    assert_eq!(
        mergelist_with(
            &available,
            &installed,
            &targets,
            ResolveParams::default().with_tree_mode(true)
        ),
        [
            "dev-libs/y-1",
            "dev-libs/x-2",
            "!<dev-libs/x-2",
            "dev-libs/w-1"
        ]
    );
}

fn mergelist_with(
    available: &PackageDb,
    installed: &PackageDb,
    targets: &[&str],
    params: ResolveParams,
) -> Vec<String> {
    let outcome = Resolver::new(available, installed, params).resolve(targets);
    assert_eq!(outcome.error, None);
    outcome.mergelist
}

#[test]
fn one_pending_asap_node_makes_the_ready_leaves_pop_one_at_a_time() {
    // _serialize_tasks: after A is popped by ignoring its PDEPEND on B,
    // B is an asap node ("Merge PDEPEND asap for bug #180045"). The leaves
    // C, D and E are ready with nothing ignored, but while an asap node is
    // pending only one node is popped, the one with an asap parent (C, which
    // B needs at build time); once B is merged, D and E are popped together
    // in digraph order.
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("PDEPEND", "dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[("BDEPEND", "dev-libs/C")])),
        ("dev-libs/C-1", pkg(&[("RDEPEND", "dev-libs/A")])),
        ("dev-libs/D-1", pkg(&[("RDEPEND", "dev-libs/A")])),
        ("dev-libs/E-1", pkg(&[("RDEPEND", "dev-libs/A")])),
    ]);
    assert_eq!(
        mergelist(
            &available,
            &["dev-libs/D", "dev-libs/E", "dev-libs/C", "dev-libs/B"],
            ResolveParams::default()
        ),
        [
            "dev-libs/A-1",
            "dev-libs/C-1",
            "dev-libs/B-1",
            "dev-libs/D-1",
            "dev-libs/E-1",
        ]
    );
}

#[test]
fn a_parentless_leaf_is_popped_when_it_is_the_only_one_at_the_runtime_post_level() {
    // _serialize_tasks "Only pop one node": with no node that has a parent,
    // nodes[0] is popped, here the argument B whose PDEPEND leads into the
    // E <-> D runtime cycle.
    let available = db(&[
        ("dev-libs/B-1", pkg(&[("PDEPEND", "dev-libs/E")])),
        ("dev-libs/E-1", pkg(&[("RDEPEND", "dev-libs/D")])),
        ("dev-libs/D-1", pkg(&[("RDEPEND", "dev-libs/E")])),
    ]);
    assert_eq!(
        mergelist(&available, &["dev-libs/B"], ResolveParams::default()),
        ["dev-libs/B-1", "dev-libs/E-1", "dev-libs/D-1"]
    );
}

#[test]
fn a_runtime_cycle_is_merged_as_one_group() {
    // _serialize_tasks gathers the runtime cycle X -> Y -> Z -> X with
    // gather_deps and merges the whole group before T, which only needs X.
    let available = db(&[
        ("dev-libs/T-1", pkg(&[("RDEPEND", "dev-libs/X")])),
        ("dev-libs/X-1", pkg(&[("RDEPEND", "dev-libs/Y")])),
        ("dev-libs/Y-1", pkg(&[("RDEPEND", "dev-libs/Z")])),
        ("dev-libs/Z-1", pkg(&[("RDEPEND", "dev-libs/X")])),
    ]);
    assert_eq!(
        mergelist(&available, &["dev-libs/T"], ResolveParams::default()),
        [
            "dev-libs/X-1",
            "dev-libs/Z-1",
            "dev-libs/Y-1",
            "dev-libs/T-1"
        ]
    );
}

#[test]
fn a_runtime_edge_back_into_a_satisfied_build_dependency_is_ignored() {
    // C builds against the installed A, so A's runtime dependency on C is
    // the edge _serialize_tasks ignores (ignore_medium): A merges first.
    let available = db(&[
        ("dev-libs/C-1", pkg(&[("DEPEND", "dev-libs/A")])),
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/C")])),
    ]);
    let installed = db(&[("dev-libs/A-1", pkg(&[]))]);
    assert_eq!(
        mergelist_with(
            &available,
            &installed,
            &["dev-libs/C"],
            ResolveParams::default().with_emptytree(true)
        ),
        ["dev-libs/A-1", "dev-libs/C-1"]
    );
}

#[test]
fn a_runtime_edge_back_into_an_unsatisfied_build_dependency_is_a_circular_dependency() {
    // Without an installed A, C needs A (with its runtime dependencies) at
    // build time, so no priority level frees a node and emerge reports a
    // circular dependency.
    let available = db(&[
        ("dev-libs/C-1", pkg(&[("DEPEND", "dev-libs/A")])),
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/C")])),
    ]);
    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["dev-libs/C"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::CircularDependency(_))),
        "{:?}",
        outcome.error
    );
}

#[test]
fn drop_satisfied_pops_the_ready_nodes_in_cpv_order() {
    // P needs Z at build time (unsatisfied); Z and A build against the
    // installed A and P. Under drop_satisfied (DepPrioritySatisfiedRange)
    // both Z and A are ready, and emerge takes them in cpv order.
    let installed_names = |a: &str, p: &str| db(&[(a, pkg(&[])), (p, pkg(&[]))]);
    let available = db(&[
        ("dev-libs/P-1", pkg(&[("DEPEND", "dev-libs/Z")])),
        ("dev-libs/Z-1", pkg(&[("DEPEND", "dev-libs/A")])),
        ("dev-libs/A-1", pkg(&[("DEPEND", "dev-libs/P")])),
    ]);
    assert_eq!(
        mergelist_with(
            &available,
            &installed_names("dev-libs/A-1", "dev-libs/P-1"),
            &["dev-libs/P"],
            ResolveParams::default().with_emptytree(true)
        ),
        ["dev-libs/A-1", "dev-libs/Z-1", "dev-libs/P-1"]
    );

    // The same graph with the names swapped: C needs D, D builds against
    // the installed E, E against the installed C.
    let available = db(&[
        ("dev-libs/C-1", pkg(&[("DEPEND", "dev-libs/D")])),
        ("dev-libs/D-1", pkg(&[("DEPEND", "dev-libs/E")])),
        ("dev-libs/E-1", pkg(&[("DEPEND", "dev-libs/C")])),
    ]);
    assert_eq!(
        mergelist_with(
            &available,
            &installed_names("dev-libs/E-1", "dev-libs/C-1"),
            &["dev-libs/C"],
            ResolveParams::default().with_emptytree(true)
        ),
        ["dev-libs/D-1", "dev-libs/C-1", "dev-libs/E-1"]
    );
}

#[test]
fn any_of_groups_and_virtuals_enter_the_digraph_after_plain_dependencies() {
    // _add_pkg_deps queues || ( ) groups and virtual/ atoms on
    // _dep_disjunctive_stack (_queue_disjunctive_deps); _create_graph pops
    // them only once _dep_stack is empty, so B's DEPEND package E enters the
    // digraph (and merges) before its RDEPEND choice.
    for rdepend in ["|| ( dev-libs/G dev-libs/H )", "virtual/V"] {
        let available = db(&[
            (
                "dev-libs/B-1",
                pkg(&[("RDEPEND", rdepend), ("DEPEND", "dev-libs/E")]),
            ),
            ("dev-libs/G-1", pkg(&[])),
            ("virtual/V-1", pkg(&[])),
            ("dev-libs/E-1", pkg(&[])),
        ]);
        let chosen = if rdepend.starts_with("||") {
            "dev-libs/G-1"
        } else {
            "virtual/V-1"
        };
        assert_eq!(
            mergelist(&available, &["dev-libs/B"], ResolveParams::default()),
            ["dev-libs/E-1", chosen, "dev-libs/B-1"],
            "{rdepend}"
        );
    }
}

#[test]
fn an_unsatisfied_runtime_slot_operator_edge_is_never_ignored_on_the_same_root() {
    // A RDEPEND b:= and B RDEPEND a. A runtime_slot_op priority survives
    // DepPriorityNormalRange._ignore_runtime unless the root is cross, and
    // DepPrioritySatisfiedRange._ignore_runtime unless it is satisfied or
    // cross (DepPriorityNormalRange.py:39-49, DepPrioritySatisfiedRange.py:
    // 108-120), so no level frees A and emerge reports the cycle; the same
    // graph with a plain RDEPEND merges A first.
    let slot_op = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B:=")])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/A")])),
    ]);
    let outcome = Resolver::new(&slot_op, &PackageDb::new(), ResolveParams::default())
        .resolve(&["dev-libs/A"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::CircularDependency(_))),
        "{:?}",
        outcome.error
    );

    // depgraph._cross(pkg.root) (depgraph.py:4936-4941): on a cross root the
    // edge is ignorable like any runtime edge.
    assert_eq!(
        mergelist(
            &slot_op,
            &["dev-libs/A"],
            ResolveParams::default().with_cross_root(true)
        ),
        ["dev-libs/A-1", "dev-libs/B-1"]
    );

    let plain = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/A")])),
    ]);
    assert_eq!(
        mergelist(&plain, &["dev-libs/A"], ResolveParams::default()),
        ["dev-libs/A-1", "dev-libs/B-1"]
    );
}

#[test]
fn an_installed_package_in_the_childs_slot_satisfies_a_slot_operator_edge() {
    // mypriority.satisfied (depgraph.py:4559-4584): with B installed in the
    // slot of the B being merged, the edge is satisfied, so
    // DepPrioritySatisfiedRange.ignore_medium drops it once drop_satisfied
    // is set, and B merges before A.
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B:=")])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/A")])),
    ]);
    let installed = db(&[("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/A")]))]);
    assert_eq!(
        mergelist_with(
            &available,
            &installed,
            &["dev-libs/A"],
            ResolveParams::default().with_emptytree(true)
        ),
        ["dev-libs/B-1", "dev-libs/A-1"]
    );

    // "Do not allow slotted deps to be satisfied by wrong slots": an
    // installed B in another slot leaves the edge unsatisfied.
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B:=")])),
        ("dev-libs/B-2", pkg_slot("2", &[("RDEPEND", "dev-libs/A")])),
    ]);
    let installed = db(&[("dev-libs/B-1", pkg_slot("1", &[]))]);
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_emptytree(true),
    )
    .resolve(&["dev-libs/A"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::CircularDependency(_))),
        "{:?}",
        outcome.error
    );
}

#[test]
fn deep_system_runtime_dependencies_are_listed_first() {
    // _merge_order_bias (depgraph.py:9317-9350) sorts the digraph with
    // cmp_merge_preference: a package in _find_deep_system_runtime_deps
    // (an @system package and its runtime dependencies) comes before the
    // others, so of A's two ready dependencies the @system one merges first.
    let available = db(&[
        ("app-misc/a-1", pkg(&[("RDEPEND", "app-misc/x app-misc/y")])),
        ("app-misc/x-1", pkg(&[])),
        ("app-misc/y-1", pkg(&[])),
    ]);
    assert_eq!(
        mergelist(&available, &["app-misc/a"], ResolveParams::default()),
        ["app-misc/x-1", "app-misc/y-1", "app-misc/a-1"]
    );
    assert_eq!(
        mergelist(
            &available,
            &["app-misc/a"],
            ResolveParams::default().with_system_atoms(["app-misc/y"])
        ),
        ["app-misc/y-1", "app-misc/x-1", "app-misc/a-1"]
    );
}

#[test]
fn a_parent_of_an_installed_package_the_conflict_solver_removed_counts_for_its_replacement() {
    // A's `b` selects the installed b-1 (USE=""), then C's `b[x]` selects
    // the b-1 ebuild with an autounmask USE change in the same slot (a slot
    // conflict). _solve_non_slot_operator_slot_conflicts
    // (depgraph.py:1789-2121) keeps the ebuild, removes the installed b-1
    // and re-walks A (`broken_packages`, :2073-2100). The conflict put the
    // run in complete mode (`_resolve_conflicts`, :9474-9480), so A's `b`
    // now selects the ebuild with `_select_pkg_from_graph` (:8538-8559),
    // which adds A's edge and pair to it. So the ebuild has two
    // parents and _merge_order_bias (:9317-9350) lists it before D, which
    // has one; without that edge D comes first (checked against emerge).
    let mut b = pkg(&[]);
    b.iuse = vec!["x".to_string()];
    let available = || {
        db(&[
            (
                "dev-libs/a-1",
                pkg(&[("RDEPEND", "dev-libs/b dev-libs/d dev-libs/c")]),
            ),
            ("dev-libs/b-1", b.clone()),
            ("dev-libs/c-1", pkg(&[("RDEPEND", "dev-libs/b[x]")])),
            ("dev-libs/d-1", pkg(&[])),
        ])
    };
    let outcome = crate::resolver_fixture::playground_resolve(
        available(),
        db(&[("dev-libs/b-1", b.clone())]),
        &[],
        &["--autounmask=y", "dev-libs/a"],
    );
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/b-1",
            "dev-libs/d-1",
            "dev-libs/c-1",
            "dev-libs/a-1"
        ]
    );

    // Without the installed b-1 there is no conflict: A's `b` selects the
    // ebuild itself, which comes first by its insertion order.
    let outcome = crate::resolver_fixture::playground_resolve(
        available(),
        PackageDb::new(),
        &[],
        &["--autounmask=y", "dev-libs/a"],
    );
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/b-1",
            "dev-libs/d-1",
            "dev-libs/c-1",
            "dev-libs/a-1"
        ]
    );

    // A version conflict solves the same way: A's `b` selects the installed
    // b-1, C's `>=b-2` the b-2 ebuild, and the solver keeps b-2.
    let outcome = crate::resolver_fixture::playground_resolve(
        db(&[
            (
                "dev-libs/a-1",
                pkg(&[("RDEPEND", "dev-libs/b dev-libs/d dev-libs/c")]),
            ),
            ("dev-libs/b-1", pkg(&[])),
            ("dev-libs/b-2", pkg(&[])),
            ("dev-libs/c-1", pkg(&[("RDEPEND", ">=dev-libs/b-2")])),
            ("dev-libs/d-1", pkg(&[])),
        ]),
        db(&[("dev-libs/b-1", pkg(&[]))]),
        &[],
        &["dev-libs/a"],
    );
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/b-2",
            "dev-libs/d-1",
            "dev-libs/c-1",
            "dev-libs/a-1"
        ]
    );

    // A higher version in another slot (b-2:2) is no match in the graph:
    // the re-walk's `_select_pkg_from_graph` takes the highest graph_db
    // match that is in the digraph (`for pkg in reversed(matches): if pkg in
    // self._dynamic_config.digraph`, :8552-8554), the b-1:1 ebuild.
    let mut b1 = pkg_slot("1", &[]);
    b1.iuse = vec!["x".to_string()];
    let outcome = crate::resolver_fixture::playground_resolve(
        db(&[
            (
                "dev-libs/a-1",
                pkg(&[("RDEPEND", "dev-libs/b dev-libs/d dev-libs/c")]),
            ),
            ("dev-libs/b-1", b1.clone()),
            ("dev-libs/b-2", pkg_slot("2", &[])),
            ("dev-libs/c-1", pkg(&[("RDEPEND", "dev-libs/b:1[x]")])),
            ("dev-libs/d-1", pkg(&[])),
        ]),
        db(&[("dev-libs/b-1", b1)]),
        &[],
        &["--autounmask=y", "dev-libs/a"],
    );
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/b-1",
            "dev-libs/d-1",
            "dev-libs/c-1",
            "dev-libs/a-1"
        ]
    );

    // Outside complete mode (no backtracking, no complete-graph trigger)
    // the re-walk selects with `_select_pkg_highest_available`, whose
    // find_existing_node pass (:8215-8260) re-uses the kept ebuild.
    let outcome = crate::resolver_fixture::playground_resolve(
        available(),
        db(&[("dev-libs/b-1", b.clone())]),
        &[],
        &[
            "--autounmask=y",
            "--backtrack=0",
            "--complete-graph-if-new-use=n",
            "--complete-graph-if-new-ver=n",
            "dev-libs/a",
        ],
    );
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/b-1",
            "dev-libs/d-1",
            "dev-libs/c-1",
            "dev-libs/a-1"
        ]
    );

    // When the kept ebuild does not match A's atom (`b[-x]`), the solver
    // keeps both packages (`matched` holds only the installed one for A,
    // depgraph.py:1929-1951), nothing is removed and the slot conflict
    // stays. A's edge stays on the installed b-1, so the ebuild has one
    // parent and D comes first in the list `_resolve` serialized.
    let outcome = crate::resolver_fixture::playground_resolve(
        db(&[
            (
                "dev-libs/a-1",
                pkg(&[("RDEPEND", "dev-libs/b[-x] dev-libs/d dev-libs/c")]),
            ),
            ("dev-libs/b-1", b.clone()),
            ("dev-libs/c-1", pkg(&[("RDEPEND", "dev-libs/b[x]")])),
            ("dev-libs/d-1", pkg(&[])),
        ]),
        db(&[("dev-libs/b-1", b)]),
        &[],
        &["--autounmask=y", "dev-libs/a"],
    );
    assert_eq!(outcome.error, Some(ResolveFailure::SlotConflict));
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/d-1",
            "dev-libs/b-1",
            "dev-libs/c-1",
            "dev-libs/a-1"
        ]
    );
}

/// `_serialize_tasks` starts with the libc merges as asap nodes: "Merge libc
/// asap, in order to account for implicit dependencies. See bug #303567."
/// (depgraph.py:9639-9668): the merges an
/// `_expand_virt_from_graph(root, LIBC_PACKAGE_ATOM)` atom matches whose cpv
/// is not installed, after the os-headers merges found the same way when
/// there are any. Without it the ready packages pop in digraph order
/// (dev-libs/a, the first @world member, first). Every merge list below is
/// emerge's on the same tree (ARCH=x86, the installed virtual/libc pruned as
/// a nomerge root node).
#[test]
fn libc_upgrade_merges_first() {
    use crate::resolver_fixture::playground_resolve;
    let libc = || pkg(&[("RDEPEND", "sys-libs/glibc")]);
    let os_headers = || pkg(&[("RDEPEND", "sys-kernel/linux-headers")]);
    let installed = |extra: &[(&str, diverge::dbapi::PackageMetadata)]| {
        let mut entries = vec![("virtual/libc-1", libc()), ("dev-libs/a-1", pkg(&[]))];
        entries.extend(extra.iter().cloned());
        db(&entries)
    };
    let world = ["dev-libs/a", "virtual/os-headers", "virtual/libc"];
    let args = ["-puDN", "@world"];

    // A glibc upgrade merges before the dev-libs/a upgrade.
    let available = db(&[
        ("virtual/libc-1", libc()),
        ("sys-libs/glibc-1", pkg(&[])),
        ("sys-libs/glibc-2", pkg(&[])),
        ("dev-libs/a-1", pkg(&[])),
        ("dev-libs/a-2", pkg(&[])),
    ]);
    let outcome = playground_resolve(
        available,
        installed(&[("sys-libs/glibc-1", pkg(&[]))]),
        &["dev-libs/a", "virtual/libc"],
        &args,
    );
    assert_eq!(outcome.mergelist, ["sys-libs/glibc-2", "dev-libs/a-2"]);

    // "If there's also an os-headers upgrade, we need to pull that in
    // first. See bug #328317."
    let with_headers = |glibc_upgrade: bool| {
        let mut entries = vec![
            ("virtual/libc-1", libc()),
            ("virtual/os-headers-0", os_headers()),
            ("sys-kernel/linux-headers-1", pkg(&[])),
            ("sys-kernel/linux-headers-2", pkg(&[])),
            ("sys-libs/glibc-1", pkg(&[])),
            ("dev-libs/a-1", pkg(&[])),
            ("dev-libs/a-2", pkg(&[])),
        ];
        if glibc_upgrade {
            entries.push(("sys-libs/glibc-2", pkg(&[])));
        }
        db(&entries)
    };
    let headers_installed = || {
        installed(&[
            ("virtual/os-headers-0", os_headers()),
            ("sys-kernel/linux-headers-1", pkg(&[])),
            ("sys-libs/glibc-1", pkg(&[])),
        ])
    };
    let outcome = playground_resolve(with_headers(true), headers_installed(), &world, &args);
    assert_eq!(
        outcome.mergelist,
        [
            "sys-kernel/linux-headers-2",
            "sys-libs/glibc-2",
            "dev-libs/a-2"
        ]
    );
    // os-headers merges are asap only along with a libc merge.
    let outcome = playground_resolve(with_headers(false), headers_installed(), &world, &args);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/a-2", "sys-kernel/linux-headers-2"]
    );

    // A rebuild of the installed glibc cpv (--newuse) is no libc asap node
    // (`not vardb.cpv_exists(pkg.cpv)`).
    let mut glibc_foo = pkg(&[]);
    glibc_foo.iuse = vec!["+foo".to_string()];
    let mut glibc_installed = pkg(&[]);
    glibc_installed.iuse = vec!["foo".to_string()];
    let available = db(&[
        ("virtual/libc-1", libc()),
        ("sys-libs/glibc-2", glibc_foo),
        ("dev-libs/a-1", pkg(&[])),
        ("dev-libs/a-2", pkg(&[])),
    ]);
    let outcome = playground_resolve(
        available,
        installed(&[("sys-libs/glibc-2", glibc_installed)]),
        &["dev-libs/a", "virtual/libc"],
        &args,
    );
    assert_eq!(outcome.mergelist, ["dev-libs/a-2", "sys-libs/glibc-2"]);
}
