//! Blockers resolved by uninstalling an installed package nothing replaces.
//!
//! References:
//! - `research/portage/lib/_emerge/depgraph.py` (`_validate_blockers`: a weak
//!   blocker against an installed package that no merge replaces schedules an
//!   uninstall unless the required sets still need it; `_serialize_tasks`)
//! - `research/portage/lib/portage/tests/resolver/test_blocker.py`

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

/// An installed package's blockers leave with it: when a slot-operator
/// rebuild replaces it with the same version, whose ebuild no longer blocks,
/// Portage merges the formerly blocked package.
#[test]
fn rebuilt_installed_package_drops_its_old_blockers() {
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
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_protected_atoms(["app-misc/Q"]);
    let outcome =
        Resolver::new(&available, &installed, params).resolve(&["app-misc/Q", "dev-libs/X"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/C-2", "dev-libs/X-1", "app-misc/Q-1"]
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
