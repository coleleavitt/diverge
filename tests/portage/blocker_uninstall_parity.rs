//! Blockers resolved by uninstalling an installed package nothing replaces.
//!
//! References:
//! - `research/portage/lib/_emerge/depgraph.py` (`_validate_blockers`: a weak
//!   blocker against an installed package that no merge replaces schedules an
//!   uninstall unless the required sets still need it; `_serialize_tasks`)
//! - `research/portage/lib/portage/tests/resolver/test_blocker.py`

use diverge::dbapi::PackageMetadata;
use diverge::depgraph::{ResolveFailure, ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg, pkg_slot};

#[test]
fn weak_blocker_uninstalls_unreplaced_package_after_its_last_owner() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "!dev-libs/B app-misc/Z")]),
        ),
        ("app-misc/Z-1", pkg(&[("RDEPEND", "!dev-libs/B")])),
        ("app-misc/M-1", pkg(&[])),
        ("app-misc/Y-1", pkg(&[("RDEPEND", "app-misc/A")])),
    ]);
    let installed = db(&[("dev-libs/B-1", pkg(&[]))]);
    let outcome = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["app-misc/Y", "app-misc/M"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "app-misc/M-1",
            "app-misc/Z-1",
            "app-misc/A-1",
            "[uninstall]dev-libs/B-1",
            "!dev-libs/B",
            "app-misc/Y-1",
        ]
    );
}

#[test]
fn blocker_owner_is_merged_after_independent_packages() {
    let available = db(&[
        ("app-misc/A-1", pkg(&[("RDEPEND", "!dev-libs/B")])),
        ("app-misc/Z-1", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/B-1", pkg(&[]))]);
    let outcome = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["app-misc/A", "app-misc/Z"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "app-misc/Z-1",
            "app-misc/A-1",
            "[uninstall]dev-libs/B-1",
            "!dev-libs/B",
        ]
    );
}

#[test]
fn replaced_world_package_no_longer_protects_its_old_dependency() {
    let available = db(&[("app-misc/A-2", pkg(&[("RDEPEND", "!dev-libs/B")]))]);
    let installed = db(&[
        ("dev-libs/B-1", pkg(&[])),
        ("app-misc/A-1", pkg(&[("RDEPEND", "dev-libs/B")])),
    ]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_protected_atoms(["app-misc/A"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["app-misc/A-2", "[uninstall]dev-libs/B-1", "!dev-libs/B"]
    );
}

#[test]
fn required_sets_strong_blockers_and_kept_any_of_choices_leave_the_block() {
    let available = db(&[
        ("app-misc/A-1", pkg(&[("RDEPEND", "!dev-libs/B")])),
        ("app-misc/S-1", pkg(&[("RDEPEND", "!!dev-libs/B")])),
    ]);
    let blocked = |resolver: &Resolver<'_>, target: &str| {
        matches!(
            resolver.resolve(&[target]).error,
            Some(ResolveFailure::Blocked { .. })
        )
    };

    // A world entry protects the blocked package itself.
    let installed = db(&[("dev-libs/B-1", pkg(&[]))]);
    let params = ResolveParams::default().with_protected_atoms(["dev-libs/B"]);
    assert!(blocked(
        &Resolver::new(&available, &installed, params),
        "app-misc/A"
    ));

    // A strong blocker is never resolved by an uninstall.
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    assert!(blocked(&resolver, "app-misc/S"));

    // A world package keeps the first satisfied branch of its any-of group.
    let installed = db(&[
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/C-1", pkg(&[])),
        (
            "app-misc/X-1",
            pkg(&[("RDEPEND", "|| ( dev-libs/B dev-libs/C )")]),
        ),
    ]);
    let params = ResolveParams::default().with_protected_atoms(["app-misc/X"]);
    assert!(blocked(
        &Resolver::new(&available, &installed, params),
        "app-misc/A"
    ));
}

/// Portage's `_validate_blockers` leaves such a blocker unsolved: it does not
/// backtrack to an older (or the installed) version of the blocking package,
/// and `_serialize_tasks` still lists the merges followed by the blocker.
/// Installed packages an argument reaches stay in the graph like those of the
/// required sets.
#[test]
fn unsolvable_blocker_fails_without_backtracking_to_older_versions() {
    let available = db(&[
        ("app-misc/A-1", pkg(&[])),
        ("app-misc/A-2", pkg(&[("RDEPEND", "!dev-libs/B")])),
        ("app-misc/U-1", pkg(&[("RDEPEND", "dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[])),
    ]);
    let installed = db(&[
        ("app-misc/A-1", pkg(&[])),
        ("app-misc/U-1", pkg(&[("RDEPEND", "dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[])),
    ]);

    // B is a world entry.
    let params = ResolveParams::default()
        .with_update(true)
        .with_protected_atoms(["app-misc/A", "dev-libs/B"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(outcome.mergelist, ["app-misc/A-2", "!dev-libs/B"]);

    // B is needed by the installed package an argument selects.
    let params = ResolveParams::default().with_update(true);
    let outcome =
        Resolver::new(&available, &installed, params).resolve(&["app-misc/A", "app-misc/U"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(outcome.mergelist, ["app-misc/A-2", "!dev-libs/B"]);

    // Two packages selected for merge block each other.
    let installed = db(&[]);
    let outcome = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["app-misc/A", "dev-libs/B"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
}

/// `_validate_blockers` skips a weak blocker's matches in its owner's own
/// slot (`pkg.slot_atom == parent.slot_atom`), so a package whose `!atom`
/// matches itself is not blocked; a strong blocker still is.
#[test]
fn weak_blocker_does_not_block_its_owners_slot() {
    let installed = db(&[]);
    let available = db(&[("app-misc/A-2", pkg(&[("RDEPEND", "!<app-misc/A-3")]))]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/A"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/A-2"]);

    let available = db(&[("app-misc/A-2", pkg(&[("RDEPEND", "!!<app-misc/A-3")]))]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/A"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
}

/// `--onlydeps` argument packages are never merged, so Portage's
/// `_validate_blockers` has none of their blockers to resolve: an installed
/// world package they block neither fails the resolution nor is uninstalled.
#[test]
fn onlydeps_argument_blockers_are_ignored() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "app-misc/C !dev-libs/B")]),
        ),
        ("app-misc/C-1", pkg(&[])),
        ("dev-libs/B-1", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/B-1", pkg(&[]))]);
    let params = ResolveParams::default()
        .with_onlydeps(true)
        .with_protected_atoms(["dev-libs/B"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);
    assert_eq!(outcome.error, None);
    assert!(
        outcome
            .mergelist
            .iter()
            .all(|entry| !entry.contains("dev-libs/B"))
    );

    // A dependency's blocker still applies.
    let available = db(&[
        ("app-misc/A-1", pkg(&[("RDEPEND", "app-misc/C")])),
        ("app-misc/C-1", pkg(&[("RDEPEND", "!dev-libs/B")])),
    ]);
    let params = ResolveParams::default()
        .with_onlydeps(true)
        .with_protected_atoms(["dev-libs/B"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
}

/// depgraph._add_pkg keeps an `--onlydeps` node out of the package tracker
/// (`if not pkg.onlydeps:` ... `_package_tracker.add_pkg(pkg)`,
/// depgraph.py:3675-3751), and `_validate_blockers` matches blockers against
/// the tracker (blocked_final, :9174-9180). So a dependency's blocker against
/// the --onlydeps argument itself blocks nothing, unless another package's
/// dependency pulls the argument in as a merge node (`_select_package(...,
/// onlydeps=dep.onlydeps)`, :3396-3398), and the node replaces no installed
/// package, so an installed version of the argument stays blocked.
#[test]
fn onlydeps_argument_is_not_in_the_package_tracker() {
    let none = db(&[]);
    let available = db(&[
        ("app-misc/A-2", pkg(&[("RDEPEND", "app-misc/D")])),
        ("app-misc/D-1", pkg(&[("RDEPEND", "!app-misc/A")])),
        ("app-misc/E-1", pkg(&[("RDEPEND", "app-misc/A")])),
    ]);
    let params = ResolveParams::default().with_onlydeps(true);
    let outcome = Resolver::new(&available, &none, params).resolve(&["app-misc/A"]);
    assert_eq!(outcome.error, None);
    // The resolver's list still names the argument; Session drops it for
    // --onlydeps. No blocker is left unsolved.
    assert_eq!(
        outcome.mergelist,
        vec!["app-misc/D-1".to_string(), "app-misc/A-2".to_string()]
    );

    // E's dependency pulls A in as a merge, which D blocks.
    let params = ResolveParams::default().with_onlydeps(true);
    let outcome = Resolver::new(&available, &none, params).resolve(&["app-misc/E"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));

    // The installed A-1 is not replaced by the --onlydeps A-2 node, so D's
    // blocker hits it; the argument keeps it in the graph and it stays
    // unsolved.
    let installed = db(&[("app-misc/A-1", pkg(&[]))]);
    let params = ResolveParams::default().with_onlydeps(true);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
}

/// An installed package's blockers leave with it: when a slot-operator
/// rebuild replaces it with the same version, whose ebuild no longer blocks,
/// Portage merges the formerly blocked package.
/// A rebuilt installed package's blockers are read like any installed
/// package's (`_validate_blockers`, depgraph.py:8983-9118), through the
/// FakeVartree, so with dynamic deps they come from the ebuild, which no
/// longer has `!dev-libs/X`. With --dynamic-deps=n the installed Q-1 keeps
/// it: the X-1 merge waits for Q-1's uninstall task (:9247-9249,
/// :9269-9289), which the rebuilt Q-1 removes when it is merged
/// (:10345-10377), so X-1 follows Q-1. Both orders are emerge's (checked
/// with the theseus resolve adapter).
#[test]
fn rebuilt_installed_package_blocks_until_it_is_replaced() {
    let available = db(&[
        ("app-misc/Q-1", pkg(&[("RDEPEND", "dev-libs/C:=")])),
        ("dev-libs/C-2", pkg_slot("0/2", &[])),
        ("dev-libs/X-1", pkg(&[])),
    ]);
    let installed = db(&[
        (
            "app-misc/Q-1",
            pkg(&[("RDEPEND", "!dev-libs/X dev-libs/C:0/1=")]),
        ),
        ("dev-libs/C-1", pkg_slot("0/1", &[])),
    ]);
    let params = |dynamic_deps: bool| {
        ResolveParams::default()
            .with_update(true)
            .with_deep(true)
            .with_dynamic_deps(dynamic_deps)
            .with_protected_atoms(["app-misc/Q"])
    };
    let outcome =
        Resolver::new(&available, &installed, params(true)).resolve(&["app-misc/Q", "dev-libs/X"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/C-2", "dev-libs/X-1", "app-misc/Q-1"]
    );
    let outcome =
        Resolver::new(&available, &installed, params(false)).resolve(&["app-misc/Q", "dev-libs/X"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/C-2", "app-misc/Q-1", "dev-libs/X-1"]
    );
}

/// Portage `dep_zapdeps` promotes an any-of choice that upgrades a package
/// shared with an earlier choice, so `|| ( B:1 B:2 )` pulls B:2; a blocker
/// against B:2 is then left unsolved rather than avoided with B:1.
#[test]
fn any_of_prefers_upgraded_slot_even_when_it_is_blocked() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "|| ( dev-libs/B:1 dev-libs/B:2 ) app-misc/D")]),
        ),
        ("app-misc/D-1", pkg(&[("RDEPEND", "!dev-libs/B:2")])),
        ("dev-libs/B-1", pkg_slot("1", &[])),
        ("dev-libs/B-2", pkg_slot("2", &[])),
    ]);
    let installed = db(&[]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/A"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));

    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "|| ( dev-libs/B:1 dev-libs/B:2 )")]),
        ),
        ("dev-libs/B-1", pkg_slot("1", &[])),
        ("dev-libs/B-2", pkg_slot("2", &[])),
    ]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/A"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/B-2", "app-misc/A-1"]);
}

/// Portage `dep_zapdeps` sorts a choice whose atoms all match a package
/// already in the graph (`preferred_in_graph`) before one that is only
/// installed (`preferred_installed`), so `|| ( B C )` with B installed and C
/// pulled in by an earlier argument uses C, and --update --deep does not
/// upgrade B.
#[test]
fn any_of_prefers_a_choice_in_the_graph_over_an_installed_one() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "|| ( dev-libs/B dev-libs/C )")]),
        ),
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/B-2", pkg(&[])),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/B-1", pkg(&[]))]);
    let outcome = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["dev-libs/C", "app-misc/A"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/C-1", "app-misc/A-1"]);

    let mut params = ResolveParams::default();
    params.update = true;
    params.deep = true;
    params.selective = true;
    let outcome =
        Resolver::new(&available, &installed, params).resolve(&["dev-libs/C", "app-misc/A"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/C-1", "app-misc/A-1"]);
}

/// Portage `dep_zapdeps`: when no choice of an `|| ( ... )` group is
/// all_available (here --emptytree with no ebuilds, or a version range no
/// ebuild meets), its allow_masked pass returns the first choice of the first
/// non-empty bin among other_installed (every atom matches the vardb),
/// other_installed_some (some atom does), other_installed_any_slot (only
/// `Atom(atom.cp)` matches) and other. `vardb.match(atom)` keeps the USE
/// deps, so an installed package that misses a USE dep only counts for
/// other_installed_any_slot. The failure names the chosen atom.
#[test]
fn unavailable_any_of_choices_prefer_installed_packages() {
    fn unsatisfied(
        rdepend: &str,
        installed: &[(&str, diverge::dbapi::PackageMetadata)],
        emptytree: bool,
    ) -> Option<ResolveFailure> {
        let available = db(&[("app-misc/A-1", pkg(&[("RDEPEND", rdepend)]))]);
        let installed = db(installed);
        let mut params = ResolveParams::default();
        params.emptytree = emptytree;
        Resolver::new(&available, &installed, params)
            .resolve(&["app-misc/A"])
            .error
    }
    let missing = |atom: &str| Some(ResolveFailure::Unsatisfied(atom.to_string()));

    // (a) other_installed: the later choice is installed, the first is not.
    assert_eq!(
        unsatisfied(
            "|| ( dev-libs/M dev-libs/N )",
            &[("dev-libs/N-1", pkg(&[]))],
            true
        ),
        missing("dev-libs/N")
    );
    // (b) other_installed_some: one atom of the later choice is installed.
    assert_eq!(
        unsatisfied(
            "|| ( ( dev-libs/M dev-libs/P ) ( dev-libs/N dev-libs/Q ) )",
            &[("dev-libs/N-1", pkg(&[]))],
            true,
        ),
        missing("dev-libs/N")
    );
    // (c) other_installed_any_slot: only another version of N is installed.
    assert_eq!(
        unsatisfied(
            "|| ( dev-libs/M >=dev-libs/N-2 )",
            &[("dev-libs/N-1", pkg(&[]))],
            false
        ),
        missing(">=dev-libs/N-2")
    );
    // (d) N is installed without the USE flag the atom needs, so that choice
    // is only other_installed_any_slot and the installed P wins.
    let mut n = pkg(&[]);
    n.iuse = vec!["foo".to_string()];
    assert_eq!(
        unsatisfied(
            "|| ( dev-libs/N[foo] dev-libs/P )",
            &[("dev-libs/N-1", n), ("dev-libs/P-1", pkg(&[]))],
            true,
        ),
        missing("dev-libs/P")
    );
}

/// Portage `_queue_disjunctive_deps` queues every `|| ( ... )` group and
/// `_create_graph` pops it (`_pop_disjunction`, last queued first) only
/// once its `_dep_stack` is empty, after `_resolve` added every argument.
/// So the choice sees, as dep_zapdeps' preferred_in_graph, a package pulled
/// in by the owner's plain atoms, by a sibling's dependencies, or by a later
/// argument, and does not pull the first choice in as well.
#[test]
fn any_of_choices_are_resolved_after_the_plain_dependencies() {
    let cases: [(&str, &[(&str, &str)], &[&str], &[&str]); 4] = [
        (
            "|| ( dev-libs/B dev-libs/C ) dev-libs/C",
            &[],
            &["app-misc/A"],
            &["dev-libs/C-1", "app-misc/A-1"],
        ),
        (
            "|| ( dev-libs/B dev-libs/C ) dev-libs/D",
            &[("dev-libs/D-1", "dev-libs/C")],
            &["app-misc/A"],
            &["dev-libs/C-1", "dev-libs/D-1", "app-misc/A-1"],
        ),
        (
            "|| ( dev-libs/B dev-libs/C ) dev-libs/D",
            &[("dev-libs/D-1", "|| ( dev-libs/C dev-libs/B )")],
            &["app-misc/A"],
            &["dev-libs/C-1", "dev-libs/D-1", "app-misc/A-1"],
        ),
        (
            "|| ( dev-libs/B dev-libs/C )",
            &[],
            &["app-misc/A", "dev-libs/C"],
            &["dev-libs/C-1", "app-misc/A-1"],
        ),
    ];
    for (rdepend, extra, targets, expected) in cases {
        let mut packages = vec![
            ("app-misc/A-1", pkg(&[("RDEPEND", rdepend)])),
            ("dev-libs/B-1", pkg(&[])),
            ("dev-libs/C-1", pkg(&[])),
            ("dev-libs/D-1", pkg(&[])),
        ];
        for (cpv, deps) in extra {
            packages.retain(|(existing, _)| existing != cpv);
            packages.push((cpv, pkg(&[("RDEPEND", deps)])));
        }
        let available = db(&packages);
        let installed = db(&[]);
        let outcome =
            Resolver::new(&available, &installed, ResolveParams::default()).resolve(targets);
        assert_eq!(outcome.error, None, "{rdepend} {targets:?}");
        assert_eq!(outcome.mergelist, expected, "{rdepend} {targets:?}");
    }
}

/// `_validate_blockers` reads the blockers of every installed package (not
/// only those the graph traversed) from its runtime keys
/// (`Package._runtime_keys`). A weak blocker of an installed package nothing
/// needs against a merge uninstalls that installed package after the merge;
/// build-time blockers of installed packages are ignored; when a required
/// set still needs the owner, or the blocker is strong, it stays unsolved.
#[test]
fn installed_owner_blocking_a_merge_is_uninstalled_unless_needed() {
    let available = db(&[("dev-libs/B-1", pkg(&[]))]);
    let installed = db(&[("app-misc/A-1", pkg(&[("RDEPEND", "!dev-libs/B")]))]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["dev-libs/B"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/B-1", "[uninstall]app-misc/A-1", "!dev-libs/B"]
    );

    let installed = db(&[("app-misc/A-1", pkg(&[("DEPEND", "!dev-libs/B")]))]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["dev-libs/B"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/B-1"]);

    let installed = db(&[("app-misc/A-1", pkg(&[("RDEPEND", "!dev-libs/B")]))]);
    let params = ResolveParams::default().with_protected_atoms(["app-misc/A"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/B"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(outcome.mergelist, ["dev-libs/B-1", "!dev-libs/B"]);

    let installed = db(&[("app-misc/A-1", pkg(&[("RDEPEND", "!!dev-libs/B")]))]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["dev-libs/B"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(outcome.mergelist, ["dev-libs/B-1", "!!dev-libs/B"]);
}

/// Only a merge into the blocked package's own slot replaces it
/// (`_validate_blockers` compares slot atoms): a blocked installed package
/// in another slot a required set needs stays, and the blocker is unsolved.
#[test]
fn merge_in_another_slot_does_not_replace_a_blocked_needed_package() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "!dev-libs/B:1 dev-libs/B:2")]),
        ),
        ("dev-libs/B-2", pkg_slot("2", &[])),
    ]);
    let installed = db(&[("dev-libs/B-1", pkg_slot("1", &[]))]);
    let params = ResolveParams::default().with_protected_atoms(["dev-libs/B:1"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/B-2", "app-misc/A-1", "!dev-libs/B:1"]
    );

    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/A"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/B-2",
            "app-misc/A-1",
            "[uninstall]dev-libs/B-1",
            "!dev-libs/B:1"
        ]
    );
}

/// A required-set atom keeps only the package it puts in the graph.
/// `_serialize_tasks` lets a blocker uninstall an @selected member when
/// another graph_db package still matches its atom (`for pkg in
/// graph_db.match_pkgs(atom): if pkg == inst_pkg: continue`), and in complete
/// mode the SetArg selects the merge in the other slot. A slotted world atom,
/// or any matching `@system` atom ("For packages in the system set, don't
/// take any chances"), still refuses the uninstall.
#[test]
fn required_set_atom_satisfied_by_another_slot_allows_the_uninstall() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "!dev-libs/B:1 dev-libs/B:2")]),
        ),
        ("dev-libs/B-1", pkg_slot("1", &[])),
        ("dev-libs/B-2", pkg_slot("2", &[])),
    ]);
    let installed = db(&[("dev-libs/B-1", pkg_slot("1", &[]))]);
    let params = ResolveParams::default().with_protected_atoms(["dev-libs/B"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/B-2",
            "app-misc/A-1",
            "[uninstall]dev-libs/B-1",
            "!dev-libs/B:1"
        ]
    );

    let params = ResolveParams::default()
        .with_protected_atoms(["dev-libs/B"])
        .with_system_atoms(["dev-libs/B"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/B-2", "app-misc/A-1", "!dev-libs/B:1"]
    );
}

/// Complete mode selects each dependency with `_select_pkg_from_graph`
/// (depgraph.py:8538-8559): the highest match already in the digraph, and
/// only when none is, the installed one. A dependency on `dev-libs/c` that the
/// merged `c-1:1` satisfies does not pull in the installed `c-2:2` a blocker
/// hits, even though c-2 is the higher version, so `_validate_blockers`
/// uninstalls c-2 (the dependency's parent or a world package alike). When
/// no graph package matches, the installed c-2 is selected, has a parent
/// (`digraph.parent_nodes(inst_pkg)`, depgraph.py:9262-9267) and the blocker
/// stays unsolved.
#[test]
fn complete_mode_dependency_prefers_the_package_in_the_graph() {
    let available = db(&[
        (
            "app-misc/a-1",
            pkg(&[("RDEPEND", "dev-libs/c:1 dev-libs/c !dev-libs/c:2")]),
        ),
        (
            "app-misc/b-1",
            pkg(&[("RDEPEND", "dev-libs/c !dev-libs/c:2")]),
        ),
        ("dev-libs/c-1", pkg_slot("1", &[])),
    ]);
    let installed = db(&[
        ("dev-libs/c-2", pkg_slot("2", &[])),
        ("app-misc/w-1", pkg(&[("RDEPEND", "dev-libs/c")])),
    ]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/a"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/c-1",
            "app-misc/a-1",
            "[uninstall]dev-libs/c-2",
            "!dev-libs/c:2"
        ]
    );

    let params = ResolveParams::default().with_protected_atoms(["app-misc/w"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/a"]);
    assert_eq!(outcome.error, None);

    // Only the world package's dependency reaches dev-libs/c.
    let available = db(&[
        (
            "app-misc/a-1",
            pkg(&[("RDEPEND", "dev-libs/c:1 !dev-libs/c:2")]),
        ),
        (
            "app-misc/b-1",
            pkg(&[("RDEPEND", "dev-libs/c !dev-libs/c:2")]),
        ),
        ("dev-libs/c-1", pkg_slot("1", &[])),
    ]);
    let params = ResolveParams::default().with_protected_atoms(["app-misc/w"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/a"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/c-1",
            "app-misc/a-1",
            "[uninstall]dev-libs/c-2",
            "!dev-libs/c:2"
        ]
    );

    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/b"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(outcome.mergelist, ["app-misc/b-1", "!dev-libs/c:2"]);
}

/// An uninstall task makes `_serialize_tasks` retry in complete mode
/// (depgraph.py:10400-10416), and `_complete_graph` traverses the world
/// set's installed packages through the FakeVartree, whose
/// `_apply_dynamic_deps` gives them their repository ebuild's deps. So a
/// world package whose vdb RDEPEND names the blocked package, but whose
/// ebuild no longer does, does not keep it: `[uninstall]` is scheduled. With
/// `--dynamic-deps=n` the vdb deps keep it in the graph
/// (`digraph.contains(inst_pkg) and digraph.parent_nodes(inst_pkg)`,
/// depgraph.py:9262-9267), and the blocker stays unsolved.
#[test]
fn final_graph_needs_reads_installed_dynamic_deps() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[])),
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/C-1", pkg(&[("RDEPEND", "!dev-libs/B")])),
    ]);
    let installed = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[])),
    ]);
    let params = ResolveParams::default()
        .with_dynamic_deps(true)
        .with_protected_atoms(["dev-libs/A"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/C"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/C-1", "[uninstall]dev-libs/B-1", "!dev-libs/B"]
    );

    let params = ResolveParams::default()
        .with_dynamic_deps(false)
        .with_protected_atoms(["dev-libs/A"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/C"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(outcome.mergelist, ["dev-libs/C-1", "!dev-libs/B"]);
}

/// `--complete-graph` checks the installed packages' deps as
/// `_complete_graph` reads them, through the FakeVartree's
/// `_apply_dynamic_deps`: a vdb `<dev-libs/B-2` the ebuild has since dropped
/// does not hold back the update.
#[test]
fn complete_graph_reads_installed_dynamic_deps() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[])),
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/B-2", pkg(&[])),
    ]);
    let installed = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "<dev-libs/B-2")])),
        ("dev-libs/B-1", pkg(&[])),
    ]);
    let params = ResolveParams::default()
        .with_dynamic_deps(true)
        .with_complete_graph(true)
        .with_update(true)
        .with_protected_atoms(["dev-libs/A"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/B"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/B-2"]);
}

/// `_validate_blockers` leaves an installed owner's strong blocker against
/// a merge unsolved (`blocker.atom.blocker.overlap.forbid`) even when nothing
/// needs the owner, and `_serialize_tasks` lists every unsolved blocker. So
/// when the resolution fails on a merge-owned blocker (two merges blocking
/// each other), the failure merge list holds both blockers.
#[test]
fn failure_merge_list_keeps_installed_owners_strong_blocker() {
    let available = db(&[
        ("app-misc/A-1", pkg(&[("RDEPEND", "!dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    let installed = db(&[(
        "app-misc/X-1",
        pkg(&[("EAPI", "2"), ("RDEPEND", "!!dev-libs/C")]),
    )]);
    let outcome = Resolver::new(&available, &installed, ResolveParams::default()).resolve(&[
        "app-misc/A",
        "dev-libs/B",
        "dev-libs/C",
    ]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(
        outcome.mergelist[..3],
        ["app-misc/A-1", "dev-libs/B-1", "dev-libs/C-1"]
    );
    // `_serialize_tasks` appends the unsolved blockers in the iteration
    // order of a Python set, which is not modelled here; check membership.
    let mut blockers = outcome.mergelist[3..].to_vec();
    blockers.sort();
    assert_eq!(blockers, ["!!dev-libs/C", "!dev-libs/B"]);
}

/// Every selected owner of a blocker that an uninstall resolves waits while
/// an unblocked package is ready, not only the owner the uninstall follows
/// (checked against emerge with local_check, in both argument orders).
/// _serialize_tasks merges the blocker owners after the independent package
/// and schedules the uninstall after the last of them.
#[test]
fn every_owner_of_a_blocker_resolved_by_an_uninstall_waits() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "!dev-libs/X")])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "!dev-libs/X")])),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/X-1", pkg(&[]))]);
    for (targets, owners) in [
        (
            ["dev-libs/A", "dev-libs/B", "dev-libs/C"],
            ["dev-libs/A-1", "dev-libs/B-1"],
        ),
        (
            ["dev-libs/C", "dev-libs/B", "dev-libs/A"],
            ["dev-libs/B-1", "dev-libs/A-1"],
        ),
    ] {
        let outcome =
            Resolver::new(&available, &installed, ResolveParams::default()).resolve(&targets);
        assert_eq!(outcome.error, None);
        assert_eq!(
            outcome.mergelist,
            [
                "dev-libs/C-1",
                owners[0],
                owners[1],
                "[uninstall]dev-libs/X-1",
                "!dev-libs/X",
            ]
        );
    }
}

/// `_validate_blockers` adds each uninstall task to the digraph as a child
/// of the packages it waits for (`BlockerDepPriority`, which no priority
/// range ignores), in `_blocker_parents` order (the `_dep_stack` pop order
/// of the blockers' owners, last in, first out). `_serialize_tasks`
/// schedules one task at a time when nothing else is selectable, so each
/// owner merges just before its own uninstall (checked against emerge with
/// local_check).
#[test]
fn uninstall_tasks_are_scheduled_one_at_a_time_in_blocker_order() {
    let available = db(&[
        (
            "dev-libs/A-1",
            pkg(&[("RDEPEND", "dev-libs/B dev-libs/C dev-libs/D")]),
        ),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "!dev-libs/E")])),
        ("dev-libs/C-1", pkg(&[("RDEPEND", "!dev-libs/F")])),
        ("dev-libs/D-1", pkg(&[])),
        ("dev-libs/E-1", pkg(&[])),
        ("dev-libs/F-1", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/E-1", pkg(&[])), ("dev-libs/F-1", pkg(&[]))]);
    let params = ResolveParams::default()
        .with_emptytree(true)
        .with_update(true);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/A"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/D-1",
            "dev-libs/C-1",
            "[uninstall]dev-libs/F-1",
            "!dev-libs/F",
            "dev-libs/B-1",
            "[uninstall]dev-libs/E-1",
            "!dev-libs/E",
            "dev-libs/A-1",
        ]
    );
}

/// _serialize_tasks' uninstall selection takes the task whose parents have
/// the fewest remaining dependencies (`min_parent_deps`), not the first one:
/// C's uninstall of E comes first in blocker order but waits for X, whose
/// own uninstall of G is taken first (checked against emerge with
/// local_check).
#[test]
fn uninstall_whose_owners_have_the_fewest_dependencies_goes_first() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B dev-libs/C")])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "!dev-libs/F")])),
        (
            "dev-libs/C-1",
            pkg(&[("RDEPEND", "!dev-libs/E dev-libs/X")]),
        ),
        ("dev-libs/X-1", pkg(&[("RDEPEND", "!dev-libs/G")])),
    ]);
    let installed = db(&[
        ("dev-libs/E-1", pkg(&[])),
        ("dev-libs/F-1", pkg(&[])),
        ("dev-libs/G-1", pkg(&[])),
    ]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["dev-libs/A"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/X-1",
            "[uninstall]dev-libs/G-1",
            "!dev-libs/G",
            "dev-libs/C-1",
            "[uninstall]dev-libs/E-1",
            "!dev-libs/E",
            "dev-libs/B-1",
            "[uninstall]dev-libs/F-1",
            "!dev-libs/F",
            "dev-libs/A-1",
        ]
    );
}

/// An uninstall _serialize_tasks refuses (here the world check: the
/// blocked package is a world entry the graph does not hold) stays in the
/// graph, so its owner waits until no other node is selectable and the
/// task is dropped ("drop an uninstall task here in order to avoid the
/// circular deps code path"). D, a one-node runtime cycle, merges before the
/// owner B (checked against emerge with local_check).
#[test]
fn refused_uninstall_keeps_its_owner_waiting_until_it_is_dropped() {
    let available = db(&[
        (
            "dev-libs/A-1",
            pkg(&[("RDEPEND", "dev-libs/B"), ("DEPEND", "dev-libs/C")]),
        ),
        (
            "dev-libs/B-1",
            pkg(&[("RDEPEND", "dev-libs/C !dev-libs/E")]),
        ),
        ("dev-libs/C-1", pkg(&[("DEPEND", "dev-libs/D")])),
        ("dev-libs/D-1", pkg(&[("RDEPEND", "dev-libs/B")])),
        ("dev-libs/E-1", pkg(&[])),
    ]);
    let installed = db(&[
        ("dev-libs/E-1", pkg(&[])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/C")])),
        ("dev-libs/C-1", pkg(&[("DEPEND", "dev-libs/D")])),
    ]);
    let params = ResolveParams::default()
        .with_emptytree(true)
        .with_update(true)
        .with_protected_atoms(["dev-libs/E"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/A"]);

    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/D-1",
            "dev-libs/C-1",
            "dev-libs/B-1",
            "dev-libs/A-1",
            "!dev-libs/E",
        ]
    );
}

/// _serialize_tasks runs the uninstall selection ("if not selected_nodes and
/// myblocker_uninstalls") only after the runtime cycle search, so a runtime
/// cycle (X <-> Y) is merged before C's uninstall is scheduled (checked
/// against emerge with local_check).
#[test]
fn runtime_cycle_is_merged_before_an_uninstall_is_scheduled() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/X dev-libs/C")])),
        ("dev-libs/X-1", pkg(&[("RDEPEND", "dev-libs/Y")])),
        ("dev-libs/Y-1", pkg(&[("RDEPEND", "dev-libs/X")])),
        ("dev-libs/C-1", pkg(&[("RDEPEND", "!dev-libs/E")])),
    ]);
    let installed = db(&[("dev-libs/E-1", pkg(&[]))]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["dev-libs/A"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/X-1",
            "dev-libs/Y-1",
            "dev-libs/C-1",
            "[uninstall]dev-libs/E-1",
            "!dev-libs/E",
            "dev-libs/A-1",
        ]
    );
}

/// "If possible, drop an uninstall task here in order to avoid the circular
/// deps code path. The corresponding blocker will still be counted as an
/// unresolved conflict." (_serialize_tasks). A blocks E, F, G and H; E's
/// uninstall is scheduled, but A still waits for the uninstalls of F, G and
/// H, which the world check refuses. The first task still in the graph (E's,
/// though scheduled) is dropped, then the others, A merges, and every blocker
/// is listed as unsolvable, so the resolution fails (checked against emerge
/// with local_check).
///
/// _serialize_tasks lists them with `retlist.extend(unsolvable_blockers)`, a
/// set of Blocker nodes hashed by `_hash_key = ("blocks", root, atom, eapi)`,
/// so under PYTHONHASHSEED=0 the order is fixed by the EROOT, the atoms and
/// the EAPI: at a fixed EROOT it is the CPython set order below, and moving
/// EROOT reorders it.
#[test]
fn dropped_uninstall_task_leaves_its_blocker_unsolved() {
    let available = db(&[
        (
            "dev-libs/A-1",
            pkg(&[("RDEPEND", "!dev-libs/E !dev-libs/F !dev-libs/G !dev-libs/H")]),
        ),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    let installed = db(&[
        ("dev-libs/E-1", pkg(&[])),
        ("dev-libs/F-1", pkg(&[])),
        ("dev-libs/G-1", pkg(&[])),
        ("dev-libs/H-1", pkg(&[])),
    ]);
    let resolve = |eroot: &str| {
        let params = ResolveParams::default()
            .with_eroot(std::path::Path::new(eroot))
            .with_protected_atoms(["dev-libs/F", "dev-libs/G", "dev-libs/H"]);
        Resolver::new(&available, &installed, params).resolve(&["dev-libs/A", "dev-libs/C"])
    };
    let outcome = resolve("/var/tmp/theseus-tree");
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/C-1",
            "dev-libs/A-1",
            "!dev-libs/G",
            "!dev-libs/H",
            "!dev-libs/F",
            "!dev-libs/E",
        ]
    );
    assert_eq!(
        resolve("/").mergelist,
        [
            "dev-libs/C-1",
            "dev-libs/A-1",
            "!dev-libs/H",
            "!dev-libs/F",
            "!dev-libs/E",
            "!dev-libs/G",
        ]
    );
}

/// _serialize_tasks' heuristic_overlap: for a blocker from an EAPI without
/// strong blocks (0, 1), it never uninstalls sys-apps/portage
/// (PORTAGE_PACKAGE_ATOM) or an atom of the running portage's RDEPEND
/// (`_select_atoms_highest_available`, so an `|| ( )` group counts the choice
/// it picks) that only the blocked package satisfies; the task is dropped
/// and the blocker stays unsolved. An EAPI 5 blocker, or another installed
/// version satisfying the atom, lets the uninstall go ahead (each case checked
/// against emerge with local_check).
#[test]
fn portage_runtime_dep_is_not_uninstalled_for_an_eapi_0_blocker() {
    let resolve = |owner_eapi: &str, blocker: &str, installed: &[(&str, PackageMetadata)]| {
        let mut owner = pkg(&[("RDEPEND", blocker)]);
        owner.eapi = Some(owner_eapi.to_string());
        let available = db(&[("dev-libs/A-1", owner)]);
        let installed = db(installed);
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["dev-libs/A"])
    };
    let portage = |rdepend: &str| pkg(&[("RDEPEND", rdepend)]);

    let refused = resolve(
        "0",
        "!dev-libs/E",
        &[
            ("dev-libs/E-1", pkg(&[])),
            ("sys-apps/portage-3.0", portage("dev-libs/E")),
        ],
    );
    assert!(matches!(
        refused.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(refused.mergelist, ["dev-libs/A-1", "!dev-libs/E"]);

    let itself = resolve(
        "0",
        "!sys-apps/portage",
        &[("sys-apps/portage-3.0", portage(""))],
    );
    assert_eq!(itself.mergelist, ["dev-libs/A-1", "!sys-apps/portage"]);

    let strong_blocks_eapi = resolve(
        "5",
        "!dev-libs/E",
        &[
            ("dev-libs/E-1", pkg(&[])),
            ("sys-apps/portage-3.0", portage("dev-libs/E")),
        ],
    );
    assert_eq!(strong_blocks_eapi.error, None);
    assert_eq!(
        strong_blocks_eapi.mergelist,
        ["dev-libs/A-1", "[uninstall]dev-libs/E-1", "!dev-libs/E"]
    );

    let other_version = resolve(
        "0",
        "!=dev-libs/E-1*",
        &[
            ("dev-libs/E-1", pkg_slot("1", &[])),
            ("dev-libs/E-2", pkg_slot("2", &[])),
            (
                "sys-apps/portage-3.0",
                portage("|| ( dev-libs/F dev-libs/E )"),
            ),
        ],
    );
    assert_eq!(other_version.error, None);
    assert_eq!(
        other_version.mergelist,
        ["dev-libs/A-1", "[uninstall]dev-libs/E-1", "!=dev-libs/E-1*"]
    );
}

/// `_validate_blockers` plans the uninstalls of weak blockers against
/// installed packages even when another blocker (two merges blocking each
/// other) stays unsolvable, and `_serialize_tasks` serializes the graph as
/// usual: the owner waits, the uninstall and its solved blocker follow it,
/// and the unsolvable blockers come last (checked against emerge with
/// local_check).
#[test]
fn failure_merge_list_keeps_the_uninstalls_of_weak_blockers() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "!dev-libs/B !dev-libs/C")]),
        ),
        ("dev-libs/B-1", pkg(&[])),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/C-1", pkg(&[]))]);
    let outcome = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["app-misc/A", "dev-libs/B"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/B-1",
            "app-misc/A-1",
            "[uninstall]dev-libs/C-1",
            "!dev-libs/C",
            "!dev-libs/B",
        ]
    );
}

/// `_validate_blockers` gives a merge whose blocker matches an installed
/// package nothing replaces an uninstall task (depends_on_order) even when
/// `_serialize_tasks` refuses it (a strong blocker, or a package a required
/// set needs). Such a merge waits until everything else, including the
/// owners of uninstalls that go ahead, is merged; a blocker between two
/// merges does not make its owner wait (checked against emerge with
/// local_check).
#[test]
fn owner_of_a_refused_uninstall_is_merged_last() {
    let available = db(&[
        (
            "app-misc/S-1",
            pkg(&[("EAPI", "2"), ("RDEPEND", "!!dev-libs/X")]),
        ),
        ("app-misc/W-1", pkg(&[("RDEPEND", "!dev-libs/X")])),
        ("app-misc/T-1", pkg(&[("RDEPEND", "!dev-libs/Y")])),
        ("app-misc/R-1", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/X-1", pkg(&[])), ("dev-libs/Y-1", pkg(&[]))]);

    // Strong blocker: refused, merged after T and its uninstall.
    let outcome = Resolver::new(&available, &installed, ResolveParams::default()).resolve(&[
        "app-misc/S",
        "app-misc/R",
        "app-misc/T",
    ]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(
        outcome.mergelist,
        [
            "app-misc/R-1",
            "app-misc/T-1",
            "[uninstall]dev-libs/Y-1",
            "!dev-libs/Y",
            "app-misc/S-1",
            "!!dev-libs/X",
        ]
    );

    // Weak blocker against a world package: refused the same way.
    let params = ResolveParams::default().with_protected_atoms(["dev-libs/X"]);
    let outcome =
        Resolver::new(&available, &installed, params).resolve(&["app-misc/W", "app-misc/R"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
    assert_eq!(
        outcome.mergelist,
        ["app-misc/R-1", "app-misc/W-1", "!dev-libs/X"]
    );

    // Two merges blocking each other: no wait.
    let available = db(&[
        ("app-misc/S-1", pkg(&[("RDEPEND", "!app-misc/R")])),
        ("app-misc/R-1", pkg(&[])),
    ]);
    let installed = db(&[]);
    let outcome = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["app-misc/S", "app-misc/R"]);
    assert_eq!(
        outcome.mergelist,
        ["app-misc/S-1", "app-misc/R-1", "!app-misc/R"]
    );
}

fn with_iuse(
    mut meta: diverge::dbapi::PackageMetadata,
    iuse: &[&str],
    used: &[&str],
) -> diverge::dbapi::PackageMetadata {
    meta.eapi = Some("5".to_string());
    meta.iuse = iuse.iter().map(|flag| flag.to_string()).collect();
    meta.use_enabled = used.iter().map(|flag| flag.to_string()).collect();
    meta
}

/// `_validate_blockers` reads an installed package's blockers through
/// `portage.dep_check(..., myuse=self._pkg_use_enabled(pkg))`, whose
/// `_expand_new_virtuals` evaluates conditional USE deps against the built
/// USE: `flag?` binds to `flag` or drops it, `!flag?` to `-flag` or
/// nothing, `flag=`/`!flag=` to `flag`/`-flag` (defaults kept). The
/// blocker is matched and listed in that evaluated form (checked against
/// emerge with local_check).
#[test]
fn installed_owner_blocker_use_conditionals_follow_its_built_use() {
    let available = db(&[("x/b-1", with_iuse(pkg(&[]), &["foo", "bar"], &[]))]);
    // (dependency, owner's built USE, expected blocker line or none)
    for (dep, built, expected) in [
        ("!x/b[foo?]", &["foo"][..], Some("!x/b[foo]")),
        ("!x/b[foo?]", &[][..], Some("!x/b")),
        ("!x/b[!foo?]", &["foo"][..], Some("!x/b")),
        ("!x/b[!foo=]", &[][..], Some("!x/b[foo]")),
        ("!x/b[!bar(-)?]", &["foo"][..], Some("!x/b[-bar(-)]")),
        (
            "!x/b[foo(-)?,bar(+)=]",
            &["foo"][..],
            Some("!x/b[foo(-),-bar(+)]"),
        ),
        // Evaluated to `!x/b[-foo]`, which the merged x/b (foo on) does not match.
        ("!x/b[!foo?]", &[][..], None),
    ] {
        let installed = db(&[(
            "x/a-1",
            with_iuse(pkg(&[("RDEPEND", dep)]), &["foo", "bar"], built),
        )]);
        let params = ResolveParams::default()
            .with_use(["foo"])
            .with_protected_atoms(["x/a"]);
        let outcome = Resolver::new(&available, &installed, params).resolve(&["x/b"]);
        let mut want = vec!["x/b-1".to_string()];
        want.extend(expected.map(str::to_string));
        assert_eq!(outcome.mergelist, want, "{dep} with USE {built:?}");
    }
}

/// A blocker of a package selected for merge is matched against the other
/// merges' configured USE (`_pkg_use_enabled`), not their IUSE defaults
/// (checked against emerge with local_check).
#[test]
fn merge_blocker_use_deps_match_configured_use() {
    for (dep, blocked) in [("!x/b[foo]", true), ("!x/b[-foo]", false)] {
        let available = db(&[
            ("x/a-1", with_iuse(pkg(&[("RDEPEND", dep)]), &["foo"], &[])),
            ("x/b-1", with_iuse(pkg(&[]), &["foo"], &[])),
        ]);
        let installed = db(&[]);
        let params = ResolveParams::default().with_use(["foo"]);
        let outcome = Resolver::new(&available, &installed, params).resolve(&["x/a", "x/b"]);
        let mut want = vec!["x/a-1".to_string(), "x/b-1".to_string()];
        if blocked {
            want.push(dep.to_string());
        }
        assert_eq!(outcome.mergelist, want, "{dep}");
        assert_eq!(outcome.error.is_some(), blocked, "{dep}");
    }
}

/// `_validate_blockers` reads an installed package's blockers through
/// `portage.dep_check` against the final graph db (portage/dep/dep_check.py):
/// dep_wordreduce makes a blocker False, an `|| ( )` group a choice of plain
/// atoms satisfies there adds no blocker, and an unsatisfied group keeps the
/// choice dep_zapdeps prefers (the first whose plain atoms are all available,
/// a blocker-only choice included, else the first).
#[test]
fn installed_any_of_blockers_follow_dep_check() {
    let available = db(&[("app-misc/B-1", pkg(&[])), ("sys-apps/E-2", pkg(&[]))]);
    // The installed owner is in @world, so a blocker that applies fails.
    let outcome = |rdepend: &str, with_e: bool, targets: &[&str]| {
        let mut entries = vec![("app-misc/A-3", pkg(&[("RDEPEND", rdepend)]))];
        if with_e {
            entries.push(("sys-apps/E-1", pkg(&[])));
        }
        let installed = db(&entries);
        let params = ResolveParams::default().with_protected_atoms(["app-misc/A"]);
        Resolver::new(&available, &installed, params).resolve(targets)
    };
    let blocked = |rdepend: &str, with_e: bool, targets: &[&str]| {
        matches!(
            outcome(rdepend, with_e, targets).error,
            Some(ResolveFailure::Blocked { .. })
        )
    };

    // A choice satisfied by an installed package, in either position.
    for rdepend in [
        "|| ( sys-apps/E !~app-misc/B-1 )",
        "|| ( !~app-misc/B-1 sys-apps/E )",
    ] {
        let result = outcome(rdepend, true, &["app-misc/B"]);
        assert_eq!(result.error, None, "{rdepend}");
        assert_eq!(result.mergelist, ["app-misc/B-1"], "{rdepend}");
    }
    // A choice satisfied by a package merged in the same graph.
    assert!(!blocked(
        "|| ( sys-apps/E !~app-misc/B-1 )",
        false,
        &["app-misc/B", "sys-apps/E"]
    ));
    // Unsatisfied: the first available choice is a blocker on a package
    // nothing merges, so the later blocker never applies.
    assert!(!blocked(
        "|| ( !~dev-libs/D-1 !~app-misc/B-1 )",
        false,
        &["app-misc/B"]
    ));
    // Unsatisfied: the blocker-only choice is the first available one.
    assert!(blocked(
        "|| ( sys-apps/E !~app-misc/B-1 )",
        false,
        &["app-misc/B"]
    ));
    assert!(blocked(
        "|| ( sys-apps/X !~app-misc/B-1 )",
        true,
        &["app-misc/B"]
    ));
    // A choice holding a blocker is never satisfied, and its plain atoms
    // being installed makes it the chosen one.
    assert!(blocked(
        "|| ( ( sys-apps/E !~app-misc/B-1 ) sys-apps/X )",
        true,
        &["app-misc/B"]
    ));
}

/// `_validate_blockers` reads the blockers of every installed package
/// (depgraph.py:8983-9118), the replaced ones too: the installed foo-2's
/// `!>=dev-libs/libpng-1` blocks the libpng merge (`parent.operation ==
/// "nomerge"`, :9247-9249), whose merge then waits for foo-2's uninstall
/// task (:9269-9289). `_serialize_tasks` removes that task when it pops
/// foo-3, the merge in foo-2's slot ("The package will be replaced by this
/// one", :10345-10377), so foo-3 goes first and no `[uninstall]` is listed.
/// When foo-3 needs libpng at build time, the task is scheduled instead
/// (:10028-10258) and foo-3 must precede it (:10240-10252); popping foo-3
/// removes it and lists the blocker it solved (:10381-10388).
#[test]
fn a_replaced_installed_packages_blocker_waits_for_the_replacement() {
    let installed = db(&[(
        "media-libs/foo-2",
        pkg(&[("RDEPEND", "!>=dev-libs/libpng-1")]),
    )]);
    let params = || ResolveParams::default().with_update(true);

    let available = db(&[
        ("dev-libs/libpng-1.5", pkg(&[])),
        ("media-libs/foo-3", pkg(&[])),
    ]);
    let outcome = Resolver::new(&available, &installed, params())
        .resolve(&["dev-libs/libpng", "media-libs/foo"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["media-libs/foo-3", "dev-libs/libpng-1.5"]
    );

    let available = db(&[
        ("dev-libs/libpng-1.5", pkg(&[])),
        ("media-libs/foo-3", pkg(&[("DEPEND", "dev-libs/libpng")])),
    ]);
    let outcome = Resolver::new(&available, &installed, params())
        .resolve(&["dev-libs/libpng", "media-libs/foo"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/libpng-1.5",
            "media-libs/foo-3",
            "!>=dev-libs/libpng-1"
        ]
    );
}

/// An uninstall task for an installed package that a merge in its slot
/// replaces: the blocking merge waits for it (depgraph.py:9216-9220,
/// 9269-9289), and the replacing merge removes it ("The package will be
/// replaced by this one", :10345-10377).
/// - Strong: never scheduled (forbid_overlap, :10064-10073). When the
///   replacement can merge first, the task goes away unseen; when the
///   replacement needs the blocking package, the task is dropped and the
///   blocker stays unsolved (:10271-10291, 10390-10393).
/// - Weak: scheduled (:10215-10238), so the replacement's merge lists the
///   blocker it solved after itself (:10381-10388); in another slot nothing
///   replaces the package and the uninstall is listed.
/// - A strong blocker that also matches a merge is unresolved and gives no
///   task (:9250-9252, 9269), and does not make another blocker's task
///   forbid the overlap.
///
/// Each merge list is emerge's (checked with the theseus resolve adapter).
#[test]
fn replaced_blocked_package_uninstall_task_is_removed_by_its_replacement() {
    let installed = db(&[("media-libs/qux-1", pkg(&[]))]);
    let resolve = |core: &str, qux: &[(&str, &str)], slot: &str, args: &[&str]| {
        let available = db(&[
            ("app-misc/core-3", pkg(&[("RDEPEND", core)])),
            ("media-libs/qux-2", pkg_slot(slot, qux)),
        ]);
        let params = ResolveParams::default().with_protected_atoms(["media-libs/qux"]);
        Resolver::new(&available, &installed, params).resolve(args)
    };
    let both = ["app-misc/core", "media-libs/qux"];
    let needs_core = [("RDEPEND", "app-misc/core")];

    let outcome = resolve("!!<media-libs/qux-1.5", &[], "0", &both);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["media-libs/qux-2", "app-misc/core-3"]);

    let outcome = resolve("!!<media-libs/qux-1.5", &needs_core, "0", &both);
    assert!(outcome.error.is_some());
    assert_eq!(
        outcome.mergelist,
        [
            "app-misc/core-3",
            "media-libs/qux-2",
            "!!<media-libs/qux-1.5"
        ]
    );

    let outcome = resolve("!<media-libs/qux-1.5", &needs_core, "0", &both);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "app-misc/core-3",
            "media-libs/qux-2",
            "!<media-libs/qux-1.5"
        ]
    );

    let outcome = resolve("!<media-libs/qux-1.5", &[], "2", &both);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "media-libs/qux-2",
            "app-misc/core-3",
            "[uninstall]media-libs/qux-1",
            "!<media-libs/qux-1.5",
        ]
    );

    let outcome = resolve(
        "!!media-libs/qux media-libs/qux !<media-libs/qux-1.5",
        &needs_core,
        "0",
        &both,
    );
    assert!(outcome.error.is_some());
    assert_eq!(
        outcome.mergelist,
        [
            "app-misc/core-3",
            "media-libs/qux-2",
            "!<media-libs/qux-1.5",
            "!!media-libs/qux",
        ]
    );
}

/// A Blocker is one node per (root, atom, eapi) in `_blocker_parents`: the
/// installed baz-3 (replaced by its reinstall) and the merged baz-3 share
/// `!sys-apps/util`. The installed parent's uninstall task is removed by the
/// reinstall, but the merge parent leaves the blocker in
/// `_unsolvable_blockers`, so it is not listed as solved
/// (depgraph.py:10376-10377); it is listed once, as unsolved.
#[test]
fn a_blocker_unsolved_for_one_parent_is_not_also_listed_as_solved() {
    let deps = [("RDEPEND", "!sys-apps/util sys-apps/util")];
    let available = db(&[
        ("sys-apps/baz-3", pkg(&deps)),
        ("sys-apps/util-3", pkg(&[])),
    ]);
    let installed = db(&[("sys-apps/baz-3", pkg(&deps))]);
    let params = ResolveParams::default().with_dynamic_deps(true);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["sys-apps/baz"]);
    assert!(outcome.error.is_some());
    assert_eq!(
        outcome.mergelist,
        ["sys-apps/util-3", "sys-apps/baz-3", "!sys-apps/util"]
    );
}

/// The installed zlib-3's `!media-libs/bar` blocks the bar merge. The first,
/// incomplete serialization schedules zlib-3's uninstall task (zlib is in no
/// world atom), so `_serialize_tasks` turns complete mode on and serializes
/// again (depgraph.py:10400-10416); the completed graph holds zlib-3 with a
/// parent (the world package baz), so the blocker is unresolved and has no
/// task (:9259-9267). Nothing waits for an uninstall, and bar-2-r1 merges
/// first in digraph order.
#[test]
fn an_uninstall_task_of_the_first_serialization_goes_away_in_complete_mode() {
    let installed = db(&[
        ("media-libs/baz-1", pkg(&[("RDEPEND", "media-libs/zlib")])),
        ("media-libs/zlib-3", pkg(&[("RDEPEND", "!media-libs/bar")])),
    ]);
    let available = db(&[
        ("media-libs/bar-2-r1", pkg(&[])),
        ("media-libs/core-1", pkg(&[])),
    ]);
    let params = ResolveParams::default().with_protected_atoms(["media-libs/baz"]);
    let outcome = Resolver::new(&available, &installed, params)
        .resolve(&["media-libs/bar", "media-libs/core"]);
    assert!(outcome.error.is_some());
    assert_eq!(
        outcome.mergelist,
        [
            "media-libs/bar-2-r1",
            "media-libs/core-1",
            "!media-libs/bar"
        ]
    );

    // With `!!media-libs/core` between two merges unsolvable, there is no
    // retry (`not unsolvable_blockers`), so the first serialization stands:
    // the world check refuses nothing (zlib is in no world atom), the
    // uninstall is scheduled after the bar merge it waits for, and its
    // blocker is listed as solved.
    let available = db(&[
        (
            "media-libs/bar-2-r1",
            pkg(&[("RDEPEND", "!!media-libs/core")]),
        ),
        ("media-libs/core-1", pkg(&[])),
    ]);
    let params = ResolveParams::default().with_protected_atoms(["media-libs/baz"]);
    let outcome = Resolver::new(&available, &installed, params)
        .resolve(&["media-libs/bar", "media-libs/core"]);
    assert!(outcome.error.is_some());
    assert_eq!(
        outcome.mergelist,
        [
            "media-libs/core-1",
            "media-libs/bar-2-r1",
            "[uninstall]media-libs/zlib-3",
            "!media-libs/bar",
            "!!media-libs/core",
        ]
    );
}
