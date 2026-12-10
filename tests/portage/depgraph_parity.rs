//! Integration tests for the real dependency-graph resolver.
//!
//! These build an in-memory available/installed package set (as `fakedbapi`
//! does in upstream's ResolverPlayground) and assert merge-list outcomes.
//!
//! Reference:
//! - `research/portage/lib/portage/tests/resolver/test_simple.py`
//! - `research/portage/lib/portage/tests/resolver/test_or_choices.py`
//! - `research/portage/lib/portage/tests/resolver/test_blocker.py`
//! - `research/portage/lib/portage/tests/resolver/test_merge_order.py`
//! - `research/portage/lib/portage/tests/resolver/test_circular_dependencies.py`
//! - `research/portage/lib/portage/tests/resolver/test_keywords.py`
//! - `research/portage/lib/portage/tests/resolver/test_required_use.py`
//! - `research/portage/lib/portage/tests/resolver/test_with_test_deps.py`

use diverge::dbapi::PackageDb;
use diverge::depgraph::{ResolveFailure, ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg, pkg_slot};

#[test]
fn resolves_simple_dependency_chain() {
    // A depends on B depends on C: merge order must be C, B, A.
    let available = db(&[
        ("app-a/A-1", pkg(&[("RDEPEND", "app-a/B")])),
        ("app-a/B-1", pkg(&[("RDEPEND", "app-a/C")])),
        ("app-a/C-1", pkg(&[])),
    ]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());

    let outcome = resolver.resolve(&["app-a/A"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(
        outcome.mergelist,
        vec!["app-a/C-1", "app-a/B-1", "app-a/A-1"]
    );
}

#[test]
fn picks_highest_visible_version() {
    let available = db(&[("dev-libs/A-1", pkg(&[])), ("dev-libs/A-2", pkg(&[]))]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert_eq!(outcome.mergelist, vec!["dev-libs/A-2"]);
}

#[test]
fn unstable_keyword_is_filtered_unless_accepted() {
    let mut unstable = pkg(&[]);
    unstable.keywords = vec!["~x86".to_string()];
    let available = db(&[("dev-libs/A-2", unstable)]);
    let installed = PackageDb::new();

    // Default params (x86 only): the ~x86 package is invisible -> unsatisfied.
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Unsatisfied(_))
    ));

    // Accepting ~x86 makes it visible.
    let params = ResolveParams::default().accept_keyword("~x86");
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert_eq!(outcome.mergelist, vec!["dev-libs/A-2"]);
}

#[test]
fn installed_dependency_is_not_remerged() {
    let available = db(&[
        ("app-a/A-1", pkg(&[("RDEPEND", "app-a/B")])),
        ("app-a/B-1", pkg(&[])),
    ]);
    // B already installed: only A should be in the merge list.
    let mut installed = PackageDb::new();
    installed.insert("app-a/B-1", pkg(&[]));
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());

    let outcome = resolver.resolve(&["app-a/A"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["app-a/A-1"]);
}

#[test]
fn or_choice_prefers_installed_branch() {
    // systemd-ui needs || ( vala:0.20 vala:0.18 ); vala-0.18 is installed.
    let mut vala_20 = pkg(&[]);
    vala_20.slot = Some("0.20".to_string());
    let mut vala_18 = pkg(&[]);
    vala_18.slot = Some("0.18".to_string());

    let available = db(&[
        ("dev-lang/vala-0.20.0", vala_20),
        ("dev-lang/vala-0.18.0", vala_18.clone()),
        (
            "sys-apps/systemd-ui-2",
            pkg(&[("RDEPEND", "|| ( dev-lang/vala:0.20 dev-lang/vala:0.18 )")]),
        ),
    ]);
    let mut installed = PackageDb::new();
    installed.insert("dev-lang/vala-0.18.0", vala_18);
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());

    let outcome = resolver.resolve(&["sys-apps/systemd-ui"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    // vala-0.18 satisfied by installed -> only systemd-ui merges.
    assert_eq!(outcome.mergelist, vec!["sys-apps/systemd-ui-2"]);
}

#[test]
fn or_choice_falls_back_to_first_available() {
    let available = db(&[
        ("app-a/X-1", pkg(&[])),
        ("app-a/Y-1", pkg(&[])),
        ("app-a/Z-1", pkg(&[("RDEPEND", "|| ( app-a/X app-a/Y )")])),
    ]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["app-a/Z"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    // First branch (X) is chosen; X before Z.
    assert_eq!(outcome.mergelist, vec!["app-a/X-1", "app-a/Z-1"]);
}

#[test]
fn use_conditional_dependency_is_evaluated() {
    // Portage Package._validate_deps masks a package whose `foo? ( )` group
    // names a flag outside IUSE, so the conditional flag is declared here.
    let mut a = pkg(&[("RDEPEND", "foo? ( app-a/B )")]);
    a.iuse = vec!["foo".to_string()];
    let available = db(&[("app-a/A-1", a), ("app-a/B-1", pkg(&[]))]);
    let installed = PackageDb::new();

    // foo disabled: B not pulled in.
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["app-a/A"]);
    assert_eq!(outcome.mergelist, vec!["app-a/A-1"]);

    // foo enabled: B pulled in before A.
    let params = ResolveParams::default().with_use(["foo"]);
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["app-a/A"]);
    assert_eq!(outcome.mergelist, vec!["app-a/B-1", "app-a/A-1"]);
}

#[test]
fn strong_blocker_conflicts_are_reported() {
    // A blocks B (!!app-a/B) but B is pulled in as another dep -> conflict.
    let available = db(&[
        ("app-a/A-1", pkg(&[("RDEPEND", "!!app-a/B app-a/C")])),
        ("app-a/B-1", pkg(&[])),
        ("app-a/C-1", pkg(&[("RDEPEND", "app-a/B")])),
    ]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["app-a/A"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::Blocked { .. })),
        "expected blocker conflict, got {:?}",
        outcome
    );
}

#[test]
fn unsatisfiable_dependency_errors() {
    let available = db(&[("app-a/A-1", pkg(&[("RDEPEND", "app-a/missing")]))]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["app-a/A"]);
    match outcome.error {
        Some(ResolveFailure::Unsatisfied(atom)) => assert!(atom.contains("app-a/missing")),
        other => panic!("expected unsatisfied, got {other:?}"),
    }
}

#[test]
fn circular_build_dependency_is_detected() {
    // A (DEPEND B) and B (DEPEND A): a build-time cycle.
    let available = db(&[
        ("app-a/A-1", pkg(&[("DEPEND", "app-a/B")])),
        ("app-a/B-1", pkg(&[("DEPEND", "app-a/A")])),
    ]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["app-a/A"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::CircularDependency(_))),
        "expected circular dependency, got {:?}",
        outcome
    );
}

#[test]
fn unsatisfiable_build_dependency_of_installed_package_is_dropped() {
    // Portage's _add_pkg_deps (lib/_emerge/depgraph.py) gives a built
    // package's DEPEND/BDEPEND an optional priority, and _add_dep returns
    // early for an optional dependency nothing can satisfy ("This is an
    // unnecessary build-time dep"), so --deep traversal of the installed X
    // does not fail on its missing build dependency.
    let available = db(&[("app-misc/Y-1", pkg(&[("RDEPEND", "app-misc/X")]))]);
    let mut installed = PackageDb::new();
    installed.insert("app-misc/X-1", pkg(&[("DEPEND", ">=dev-libs/D-2")]));
    let mut params = ResolveParams::default();
    params.update = true;
    params.deep = true;
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["app-misc/Y"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["app-misc/Y-1"]);
}

#[test]
fn build_cycle_breaks_at_dependency_installed_package_satisfies() {
    // Portage's DepPrioritySatisfiedRange (lib/_emerge/DepPrioritySatisfiedRange.py)
    // ranks a build-time dependency an installed package satisfies as soft, so
    // _serialize_tasks merges B before A even though A's DEPEND on B is hard.
    let available = db(&[
        ("dev-libs/A-2", pkg(&[("DEPEND", "dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[("DEPEND", "dev-libs/A")])),
    ]);
    let mut installed = PackageDb::new();
    installed.insert("dev-libs/A-1", pkg(&[]));
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["dev-libs/B-1", "dev-libs/A-2"]);
}

#[test]
fn unsolvable_blocker_in_satisfied_build_cycle_keeps_merge_list() {
    // With an unsolvable blocker Portage still serializes the graph (merges,
    // then the blocker); the satisfied build-time edge breaks the A/B cycle.
    let available = db(&[
        (
            "dev-libs/A-2",
            pkg(&[("DEPEND", "dev-libs/B"), ("RDEPEND", "dev-libs/C")]),
        ),
        (
            "dev-libs/B-1",
            pkg(&[("DEPEND", "dev-libs/A"), ("RDEPEND", "!dev-libs/C")]),
        ),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    let mut installed = PackageDb::new();
    installed.insert("dev-libs/A-1", pkg(&[]));
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::Blocked { .. })),
        "{:?}",
        outcome.error
    );
    assert_eq!(
        outcome.mergelist,
        vec![
            "dev-libs/C-1",
            "dev-libs/B-1",
            "dev-libs/A-2",
            "!dev-libs/C"
        ]
    );
}

#[test]
fn build_cycle_breaks_at_runtime_dependency_installed_package_satisfies() {
    // DepPrioritySatisfiedRange also ranks a satisfied runtime dependency as
    // soft: B's RDEPEND on A (installed A-1) breaks the A -DEPEND-> B cycle,
    // so Portage merges C, B, A and then reports the unsolvable blocker.
    let available = db(&[
        (
            "dev-libs/A-2",
            pkg(&[("DEPEND", "dev-libs/B"), ("RDEPEND", "dev-libs/C")]),
        ),
        (
            "dev-libs/B-1",
            pkg(&[("RDEPEND", "dev-libs/A !dev-libs/C")]),
        ),
        ("dev-libs/C-1", pkg(&[])),
    ]);
    let mut installed = PackageDb::new();
    installed.insert("dev-libs/A-1", pkg(&[]));
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert_eq!(
        outcome.mergelist,
        vec![
            "dev-libs/C-1",
            "dev-libs/B-1",
            "dev-libs/A-2",
            "!dev-libs/C"
        ]
    );
}

#[test]
fn unsolvable_blocker_does_not_hide_a_cycle_an_or_choice_closes() {
    // _validate_blockers only records the unsolvable !media-libs/kb; the
    // graph is still serialized (altlist -> _serialize_tasks), the build
    // cycle kd -BDEPEND-> ke -RDEPEND-> kd found there makes the backtracker
    // rerun with _circular_dependency, and dep_zapdeps then takes ke's other
    // || ( ) choice. The rerun keeps the merge list with the blocker.
    let available = db(&[
        ("media-libs/kb-1", pkg(&[])),
        ("media-libs/kc-3", pkg(&[])),
        (
            "media-libs/kd-2",
            pkg(&[("RDEPEND", "media-libs/kb"), ("BDEPEND", "media-libs/ke")]),
        ),
        (
            "media-libs/ke-1",
            pkg(&[(
                "RDEPEND",
                "!media-libs/kb || ( media-libs/kd media-libs/kc )",
            )]),
        ),
    ]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["media-libs/kd"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::Blocked { .. })),
        "{:?}",
        outcome.error
    );
    assert_eq!(
        outcome.mergelist,
        vec![
            "media-libs/kb-1",
            "media-libs/kc-3",
            "media-libs/ke-1",
            "media-libs/kd-2",
            "!media-libs/kb",
        ]
    );
}

#[test]
fn unsolvable_blocker_in_an_unbreakable_cycle_reports_the_cycle() {
    // Without a || ( ) choice to retry, _serialize_tasks' circular
    // dependency is what emerge reports ("Error: circular dependencies"),
    // not the unsolvable blocker _validate_blockers recorded before it.
    let available = db(&[
        ("media-libs/kb-1", pkg(&[])),
        (
            "media-libs/kd-2",
            pkg(&[("RDEPEND", "media-libs/kb"), ("BDEPEND", "media-libs/ke")]),
        ),
        (
            "media-libs/ke-1",
            pkg(&[("RDEPEND", "!media-libs/kb media-libs/kd")]),
        ),
    ]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["media-libs/kd"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::CircularDependency(_))),
        "{:?}",
        outcome.error
    );
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
}

#[test]
fn build_cycle_with_unsatisfied_runtime_edge_is_circular() {
    // Without an installed A, B's runtime dependency on A is needed when A
    // builds, so Portage cannot break the cycle and the resolution fails.
    let available = db(&[
        ("dev-libs/A-2", pkg(&[("DEPEND", "dev-libs/B")])),
        ("dev-libs/B-1", pkg(&[("RDEPEND", "dev-libs/A")])),
    ]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::CircularDependency(_))),
        "{:?}",
        outcome
    );
}

#[test]
fn required_use_violation_is_rejected() {
    // Ported from research/portage/lib/portage/tests/resolver/test_required_use.py:
    // a package with REQUIRED_USE="^^ ( foo bar )" (exactly one of) must have
    // exactly one of foo/bar enabled. With neither enabled the resolve fails.
    let mut meta = pkg(&[]);
    meta.iuse = vec!["foo".to_string(), "bar".to_string()];
    meta.deps
        .insert("REQUIRED_USE".to_string(), "^^ ( foo bar )".to_string());
    let available = db(&[("app-misc/A-1", meta.clone())]);
    let installed = PackageDb::new();

    // No USE flags enabled -> ^^ ( foo bar ) is violated.
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());
    let outcome = resolver.resolve(&["app-misc/A"]);
    assert!(
        matches!(
            outcome.error,
            Some(ResolveFailure::RequiredUseUnsatisfied { .. })
        ),
        "expected REQUIRED_USE failure, got {:?}",
        outcome
    );

    // Enabling exactly one (foo) satisfies ^^ ( foo bar ).
    let params = ResolveParams::default().with_use(["foo"]);
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["app-misc/A"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["app-misc/A-1"]);

    // Enabling both violates the exactly-one constraint.
    let params = ResolveParams::default().with_use(["foo", "bar"]);
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["app-misc/A"]);
    assert!(
        matches!(
            outcome.error,
            Some(ResolveFailure::RequiredUseUnsatisfied { .. })
        ),
        "expected REQUIRED_USE failure with both enabled, got {:?}",
        outcome
    );
}

#[test]
fn package_mask_makes_version_unselectable() {
    // Ported from research/portage/lib/portage/tests/resolver (package.mask):
    // a masked version is invisible; selection falls back to the unmasked one.
    let available = db(&[("dev-libs/A-1", pkg(&[])), ("dev-libs/A-2", pkg(&[]))]);
    let installed = PackageDb::new();

    // Mask A-2 -> resolve picks A-1.
    let params = ResolveParams::default().with_masks([">=dev-libs/A-2"]);
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["dev-libs/A-1"]);

    // Masking the whole cp -> unsatisfied.
    let params = ResolveParams::default().with_masks(["dev-libs/A"]);
    let resolver = Resolver::new(&available, &installed, params);
    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Unsatisfied(_))
    ));
}

#[test]
fn with_test_deps_adds_only_the_argument_packages_test_dependencies() {
    let mut target = pkg(&[("DEPEND", "app-misc/runtime test? ( app-misc/direct-test )")]);
    target.iuse = vec!["test".to_string()];
    let mut runtime = pkg(&[("DEPEND", "test? ( app-misc/transitive-test )")]);
    runtime.iuse = vec!["test".to_string()];
    let available = db(&[
        ("app-misc/target-1", target),
        ("app-misc/runtime-1", runtime),
        ("app-misc/direct-test-1", pkg(&[])),
        ("app-misc/transitive-test-1", pkg(&[])),
    ]);
    let installed = PackageDb::new();
    let resolver = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_test_deps(true)
            .with_argument_atoms([argument_atom("app-misc/target")]),
    );

    let outcome = resolver.resolve(&["app-misc/target"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert!(
        outcome
            .mergelist
            .contains(&"app-misc/direct-test-1".to_string())
    );
    assert!(
        !outcome
            .mergelist
            .contains(&"app-misc/transitive-test-1".to_string())
    );
}

fn argument_atom(text: &str) -> diverge::atom::Atom {
    diverge::atom::Atom::parse(text).expect("valid argument atom")
}

/// Portage `depgraph._add_pkg_deps` adds --with-test-deps test dependencies
/// only when `_is_argument(pkg)`, which counts AtomArg/PackageArg and not
/// SetArg: a package pulled in through a set (e.g. @world) gets none.
#[test]
fn with_test_deps_skips_set_member_packages() {
    let mut target = pkg(&[("DEPEND", "test? ( app-misc/missing-test )")]);
    target.iuse = vec!["test".to_string()];
    let available = db(&[("app-misc/target-1", target)]);
    let installed = PackageDb::new();
    // The atom reaches the resolver as a set member: no argument atoms.
    let set_member = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_test_deps(true),
    )
    .resolve(&["app-misc/target"]);
    assert!(set_member.is_success(), "{:?}", set_member.error);
    assert_eq!(set_member.mergelist, vec!["app-misc/target-1"]);

    let argument = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_test_deps(true)
            .with_argument_atoms([argument_atom("app-misc/target")]),
    )
    .resolve(&["app-misc/target"]);
    assert_eq!(
        unsatisfied_atom(&argument).as_deref(),
        Some("app-misc/missing-test")
    );
}

/// `depgraph._iter_atoms_for_pkg` (used by `_is_argument`) skips an argument
/// atom when `_visible_pkgs` holds a higher version of the atom's cp in
/// another slot (`higher_slot`): with argument `dev-libs/foo` selecting
/// foo-2 (SLOT 2), foo-1 (SLOT 1, pulled by app-misc/x) is no argument and
/// gets no test dependencies. The slot atom `dev-libs/foo:1` sees no higher
/// slot, so there foo-1 is an argument.
#[test]
fn with_test_deps_skips_a_package_below_a_visible_higher_slot() {
    let mut foo_1 = pkg_slot("1", &[("RDEPEND", "test? ( app-misc/missing-test )")]);
    foo_1.iuse = vec!["test".to_string()];
    let available = db(&[
        ("dev-libs/foo-1", foo_1),
        ("dev-libs/foo-2", pkg_slot("2", &[])),
        ("app-misc/x-1", pkg(&[("RDEPEND", "dev-libs/foo:1")])),
    ]);
    let installed = PackageDb::new();
    let resolve = |arguments: [&str; 2]| {
        Resolver::new(
            &available,
            &installed,
            ResolveParams::default()
                .with_test_deps(true)
                .with_argument_atoms(arguments.map(argument_atom)),
        )
        .resolve(&arguments)
    };

    let higher_slot = resolve(["dev-libs/foo", "app-misc/x"]);
    assert!(higher_slot.is_success(), "{:?}", higher_slot.error);
    assert!(
        higher_slot
            .mergelist
            .contains(&"dev-libs/foo-1".to_string())
    );

    let slot_atom = resolve(["dev-libs/foo:1", "app-misc/x"]);
    assert_eq!(
        unsatisfied_atom(&slot_atom).as_deref(),
        Some("app-misc/missing-test")
    );
}

/// `_iter_atoms_for_pkg` matches through `iterAtomsForPackage`, i.e.
/// `match_from_list(atom, [pkg])`, which checks the argument's USE deps
/// against the package's configured USE (`pkg.use.enabled`), not an
/// autounmask USE change: argument `dev-libs/foo[bar]` makes foo-1 an
/// argument only when bar is configured on.
#[test]
fn with_test_deps_matches_argument_use_deps_against_configured_use() {
    let mut foo = pkg(&[("RDEPEND", "test? ( app-misc/missing-test )")]);
    foo.iuse = vec!["test".to_string(), "bar".to_string()];
    let available = db(&[("dev-libs/foo-1", foo)]);
    let installed = PackageDb::new();
    let params = ResolveParams::default()
        .with_test_deps(true)
        .with_argument_atoms([argument_atom("dev-libs/foo[bar]")]);

    let configured = Resolver::new(
        &available,
        &installed,
        params.clone().with_use_tokens(["bar"]),
    )
    .resolve(&["dev-libs/foo[bar]"]);
    assert_eq!(
        unsatisfied_atom(&configured).as_deref(),
        Some("app-misc/missing-test")
    );

    let mut change = std::collections::BTreeMap::new();
    change.insert(
        "dev-libs/foo-1".to_string(),
        std::collections::BTreeMap::from([("bar".to_string(), true)]),
    );
    let autounmasked = Resolver::new(&available, &installed, params.with_use_overrides(&change))
        .resolve(&["dev-libs/foo[bar]"]);
    assert!(autounmasked.is_success(), "{:?}", autounmasked.error);
    assert_eq!(autounmasked.mergelist, vec!["dev-libs/foo-1"]);
}

/// Under --update, select_files adds a `_greedy_slots` AtomArg
/// (`dev-libs/foo:1`) for the installed lower slot. `_iter_atoms_for_pkg`
/// skips `dev-libs/foo` for foo-1 (foo-2 is a visible higher slot) but yields
/// the slot atom, so `_is_argument` holds and the kept installed foo-1 gets
/// its test dependencies.
#[test]
fn with_test_deps_adds_test_deps_through_a_greedy_slot_atom() {
    let mut foo_1 = pkg_slot("1", &[("RDEPEND", "test? ( app-misc/missing-test )")]);
    foo_1.iuse = vec!["test".to_string()];
    let available = db(&[
        ("dev-libs/foo-1", foo_1.clone()),
        ("dev-libs/foo-2", pkg_slot("2", &[])),
    ]);
    let installed = db(&[("dev-libs/foo-1", foo_1)]);
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_update(true)
            .with_deep(true)
            .with_test_deps(true)
            .with_argument_atoms([argument_atom("dev-libs/foo")]),
    )
    .resolve(&["dev-libs/foo"]);
    assert_eq!(
        unsatisfied_atom(&outcome).as_deref(),
        Some("app-misc/missing-test")
    );
}

/// `_is_argument` also matches the installed (nomerge) package an --update
/// argument keeps, so `_add_pkg_deps` still adds its test dependencies.
#[test]
fn with_test_deps_adds_the_installed_argument_packages_test_dependencies() {
    // RDEPEND: a built package's build-time deps follow the bdeps param.
    let mut target = pkg(&[("RDEPEND", "test? ( app-misc/missing-test )")]);
    target.iuse = vec!["test".to_string()];
    let available = db(&[("app-misc/target-1", target.clone())]);
    let installed = db(&[("app-misc/target-1", target)]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_test_deps(true);

    let kept = Resolver::new(&available, &installed, params.clone()).resolve(&["app-misc/target"]);
    assert!(kept.is_success(), "{:?}", kept.error);
    assert!(kept.mergelist.is_empty(), "{:?}", kept.mergelist);

    let argument = Resolver::new(
        &available,
        &installed,
        params.with_argument_atoms([argument_atom("app-misc/target")]),
    )
    .resolve(&["app-misc/target"]);
    assert_eq!(
        unsatisfied_atom(&argument).as_deref(),
        Some("app-misc/missing-test")
    );
}

/// `_visible_pkgs` holds only what `_select_pkg_highest_available` returned
/// (`cpv_inject(pkg)`, depgraph.py:7285-7288). Under --noreplace (selective)
/// the argument `dev-libs/foo` keeps the installed foo-1 (SLOT 1;
/// `avoid_update`, :8503-8508), so foo-2 (SLOT 2) is never injected,
/// `_iter_atoms_for_pkg` (:4988-5012) finds no higher slot and `_is_argument`
/// holds: under --deep `_add_pkg_deps` (:4181-4189) adds foo-1's test
/// dependency and the run fails on it. Without --deep `_add_pkg` puts the
/// installed argument on `_ignored_deps` instead of `_dep_stack`
/// (`if pkg.installed and not recurse`, :3834-3842), so its dependencies,
/// test ones included, are never added and nothing is merged.
#[test]
fn with_test_deps_kept_installed_argument_ignores_an_unselected_higher_slot() {
    let mut foo_1 = pkg_slot("1", &[("RDEPEND", "test? ( app-misc/missing-test )")]);
    foo_1.iuse = vec!["test".to_string()];
    let installed = db(&[("dev-libs/foo-1", foo_1.clone())]);
    let available = db(&[
        ("dev-libs/foo-1", foo_1),
        ("dev-libs/foo-2", pkg_slot("2", &[])),
    ]);
    let resolve = |deep: bool| {
        Resolver::new(
            &available,
            &installed,
            ResolveParams::default()
                .with_selective(true)
                .with_deep(deep)
                .with_test_deps(true)
                .with_argument_atoms([argument_atom("dev-libs/foo")]),
        )
        .resolve(&["dev-libs/foo"])
    };

    let deep = resolve(true);
    assert_eq!(
        unsatisfied_atom(&deep).as_deref(),
        Some("app-misc/missing-test")
    );

    let shallow = resolve(false);
    assert!(shallow.is_success(), "{:?}", shallow.error);
    assert!(shallow.mergelist.is_empty(), "{:?}", shallow.mergelist);
}

/// Metadata with the given IUSE, for the dep_zapdeps unsat_use tests.
fn pkg_iuse(iuse: &[&str], deps: &[(&str, &str)]) -> diverge::dbapi::PackageMetadata {
    let mut meta = pkg(deps);
    meta.iuse = iuse.iter().map(|flag| (*flag).to_string()).collect();
    meta
}

fn unsatisfied_atom(outcome: &diverge::depgraph::ResolveOutcome) -> Option<String> {
    match &outcome.error {
        Some(ResolveFailure::Unsatisfied(atom)) => Some(atom.clone()),
        _ => None,
    }
}

// portage/dep/dep_check.py dep_zapdeps: a choice whose atoms only match
// with their USE deps ignored (atom.without_use) is all_available and goes
// to an unsat_use bin, which ranks before the choices with no package at all.
#[test]
fn or_choice_needing_use_change_beats_choice_with_no_package() {
    let available = db(&[
        (
            "app-b/top-1",
            pkg(&[("RDEPEND", "|| ( =app-b/gone-3 app-b/lib[alpha] )")]),
        ),
        ("app-b/lib-1", pkg_iuse(&["alpha"], &[])),
    ]);
    let installed = PackageDb::new();
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-b/top"]);
    assert_eq!(
        unsatisfied_atom(&outcome).as_deref(),
        Some("app-b/lib[alpha]")
    );
}

// dep_zapdeps: the unsat_use bins rank after every all_use_satisfied bin, so
// a later choice that is satisfied as configured wins.
#[test]
fn or_choice_satisfied_as_configured_beats_earlier_use_change() {
    let available = db(&[
        (
            "app-b/top-1",
            pkg(&[("RDEPEND", "|| ( app-b/lib[alpha] app-b/plain )")]),
        ),
        ("app-b/lib-1", pkg_iuse(&["alpha"], &[])),
        ("app-b/plain-1", pkg(&[])),
    ]);
    let installed = PackageDb::new();
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-b/top"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-b/plain-1", "app-b/top-1"]);
}

// dep_zapdeps: unsat_use_installed (every slot installed) ranks before
// unsat_use_non_installed.
#[test]
fn or_choice_unsat_use_installed_beats_non_installed() {
    let available = db(&[
        (
            "app-b/top-1",
            pkg(&[("RDEPEND", "|| ( app-b/lib[alpha] app-b/other[beta] )")]),
        ),
        ("app-b/lib-1", pkg_iuse(&["alpha"], &[])),
        ("app-b/other-1", pkg_iuse(&["beta"], &[])),
    ]);
    let installed = db(&[("app-b/other-1", pkg_iuse(&["beta"], &[]))]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-b/top"]);
    assert_eq!(
        unsatisfied_atom(&outcome).as_deref(),
        Some("app-b/other[beta]")
    );

    let nothing_installed = PackageDb::new();
    let outcome = Resolver::new(&available, &nothing_installed, ResolveParams::default())
        .resolve(&["app-b/top"]);
    assert_eq!(
        unsatisfied_atom(&outcome).as_deref(),
        Some("app-b/lib[alpha]")
    );
}

// dep_zapdeps tests all_use_unmasked on the flags
// `atom.violated_conditionals(pkg_use_enabled(avail_pkg),
// avail_pkg.iuse.is_valid_flag)` keeps (dep_check.py:500-523): a `foo(+)`
// on a package without foo in IUSE is satisfied by its default, so a
// use.mask on foo does not send the choice to `other`.
#[test]
fn or_choice_masked_flag_satisfied_by_its_default_stays_unsat_use() {
    let available = db(&[
        (
            "app-b/top-1",
            pkg(&[(
                "RDEPEND",
                "|| ( app-b/lib[alpha(+),beta] app-b/other[gamma] )",
            )]),
        ),
        ("app-b/lib-1", pkg_iuse(&["beta"], &[])),
        ("app-b/other-1", pkg_iuse(&["gamma"], &[])),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_use_mask(["alpha"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-b/top"]);
    assert_eq!(
        unsatisfied_atom(&outcome).as_deref(),
        Some("app-b/lib[alpha(+),beta]")
    );
}

// dep_zapdeps: when the unmet USE dep needs a flag in use.mask enabled,
// all_use_unmasked is False and the choice goes to the `other` bin.
#[test]
fn or_choice_needing_masked_flag_ranks_last() {
    let available = db(&[
        (
            "app-b/top-1",
            pkg(&[("RDEPEND", "|| ( app-b/lib[alpha] app-b/other[beta] )")]),
        ),
        ("app-b/lib-1", pkg_iuse(&["alpha"], &[])),
        ("app-b/other-1", pkg_iuse(&["beta"], &[])),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_use_mask(["alpha"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-b/top"]);
    assert_eq!(
        unsatisfied_atom(&outcome).as_deref(),
        Some("app-b/other[beta]")
    );
}

// dep_check (portage/dep/dep_check.py:914-935) only rewrites a string whose
// || groups share a cp (_overlap_dnf, :940-1020); groups that share none
// pass through, and dep_zapdeps picks each one on its own. No branch is
// preferred because the package it pulls in satisfies another group: here
// b's RDEPEND on c does not make dep_zapdeps take b, nor c in the second
// group.
#[test]
fn or_groups_sharing_no_cp_are_chosen_independently() {
    let available = db(&[
        (
            "app-b/top-1",
            pkg(&[("RDEPEND", "|| ( app-b/a app-b/b ) || ( app-b/d app-b/c )")]),
        ),
        ("app-b/a-1", pkg(&[])),
        ("app-b/b-1", pkg(&[("RDEPEND", "app-b/c")])),
        ("app-b/c-1", pkg(&[])),
        ("app-b/d-1", pkg(&[])),
    ]);
    let installed = PackageDb::new();
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-b/top"]);
    assert_eq!(outcome.error, None);
    let mut merged = outcome.mergelist.clone();
    merged.sort();
    assert_eq!(merged, ["app-b/a-1", "app-b/d-1", "app-b/top-1"]);
}

// dep_zapdeps' new_slot_count (portage/dep/dep_check.py:574-587) counts the
// slot of the package the atom's USE deps select (`avail_pkg =
// avail_pkg_use`, :524-529), not the USE-less match. q[foo] selects q-1
// (SLOT 1, already in the graph through DEPEND), while q without USE deps
// selects q-2 (SLOT 2). The DNF of the overlapping groups is ( q p ) ( q r )
// ( r p ) ( r r ); ( q p ) has one new slot, like ( r r ), and comes first.
#[test]
fn new_slot_count_uses_the_use_satisfying_slot() {
    let mut q1 = pkg_iuse(&["foo"], &[]);
    q1.slot = Some("1".to_string());
    let mut q2 = pkg(&[]);
    q2.slot = Some("2".to_string());
    let available = db(&[
        (
            "app-b/top-1",
            pkg(&[
                ("DEPEND", "app-b/q:1"),
                (
                    "RDEPEND",
                    "|| ( app-b/q[foo] app-b/r ) || ( app-b/p app-b/r )",
                ),
            ]),
        ),
        ("app-b/q-1", q1),
        ("app-b/q-2", q2),
        ("app-b/p-1", pkg(&[])),
        ("app-b/r-1", pkg(&[])),
    ]);
    let installed = PackageDb::new();
    let params = ResolveParams::default().with_use(["foo"]);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-b/top"]);
    assert_eq!(outcome.error, None);
    let mut merged = outcome.mergelist.clone();
    merged.sort();
    assert_eq!(merged, ["app-b/p-1", "app-b/q-1", "app-b/top-1"]);
}

// dep_zapdeps (portage/dep/dep_check.py:531-541, :634-635): a choice that
// pulls in a lower version than the installed package of its slot
// (installed_downgrade) goes to `other`, which choice_bins (:392-402) puts
// after the unsat_use bins, so the USE-change choice wins. With no other
// choice available as it is, the first pass (:812-816) still returns the
// all_available downgrade before an unavailable choice.
#[test]
fn or_choice_downgrade_ranks_after_unsat_use() {
    let installed = db(&[("app-b/lib-2", pkg(&[]))]);
    let available = db(&[
        (
            "app-b/top-1",
            pkg(&[("RDEPEND", "|| ( <app-b/lib-2 app-b/other[beta] )")]),
        ),
        ("app-b/lib-1", pkg(&[])),
        ("app-b/lib-2", pkg(&[])),
        ("app-b/other-1", pkg_iuse(&["beta"], &[])),
    ]);
    // --backtrack=0 shows the first run's choice by itself.
    let params = ResolveParams::default().with_backtrack_limit(0);
    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-b/top"]);
    assert_eq!(
        unsatisfied_atom(&outcome).as_deref(),
        Some("app-b/other[beta]")
    );

    let available = db(&[
        (
            "app-b/top-1",
            pkg(&[("RDEPEND", "|| ( app-b/missing <app-b/lib-2 )")]),
        ),
        ("app-b/lib-1", pkg(&[])),
        ("app-b/lib-2", pkg(&[])),
    ]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-b/top"]);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-b/lib-1", "app-b/top-1"]);
}
