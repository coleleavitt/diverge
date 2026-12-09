//! Resolver backtracking ports from upstream Portage.
//!
//! References:
//! - `research/portage/lib/portage/tests/resolver/test_circular_choices.py`
//! - `research/portage/lib/portage/tests/resolver/test_or_downgrade_installed.py`
//! - `research/portage/lib/portage/tests/resolver/test_or_upgrade_installed.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_conflict_update.py`
//! - `research/portage/lib/portage/tests/resolver/test_solve_non_slot_operator_slot_conflicts.py`

use diverge::atom::Atom;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg, pkg_slot};

fn pkg_use(iuse: &[&str], enabled: &[&str], deps: &[(&str, &str)]) -> PackageMetadata {
    let mut metadata = pkg(deps);
    metadata.iuse = iuse.iter().map(|flag| (*flag).to_string()).collect();
    metadata.use_enabled = enabled.iter().map(|flag| (*flag).to_string()).collect();
    metadata
}

#[test]
fn circular_or_choice_uses_the_non_circular_provider() {
    let available = db(&[
        (
            "dev-lang/gwydion-dylan-2.4.0",
            pkg(&[(
                "DEPEND",
                "|| ( dev-lang/gwydion-dylan dev-lang/gwydion-dylan-bin )",
            )]),
        ),
        ("dev-lang/gwydion-dylan-bin-2.4.0", pkg(&[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["dev-lang/gwydion-dylan"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-lang/gwydion-dylan-bin-2.4.0",
            "dev-lang/gwydion-dylan-2.4.0",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn indirect_circular_or_choice_uses_the_binary_provider() {
    let available = db(&[
        (
            "dev-python/pypy-7.3.0",
            pkg_slot(
                "0/73",
                &[(
                    "DEPEND",
                    "|| ( dev-python/pypy-exe dev-python/pypy-exe-bin )",
                )],
            ),
        ),
        (
            "dev-python/pypy-exe-7.3.0",
            pkg_use(
                &["low-memory"],
                &[],
                &[("BDEPEND", "!low-memory? ( dev-python/pypy )")],
            ),
        ),
        ("dev-python/pypy-exe-bin-7.3.0", pkg_slot("7.3.0", &[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["dev-python/pypy"]);

    assert_eq!(
        outcome.mergelist,
        ["dev-python/pypy-exe-bin-7.3.0", "dev-python/pypy-7.3.0"]
    );
    assert_eq!(outcome.error, None);
}

fn glibc_or_fixture() -> (PackageDb, PackageDb) {
    let available = db(&[
        (
            "net-misc/foo-1",
            pkg(&[("RDEPEND", "|| ( sys-libs/glibc[rpc(-)] net-libs/libtirpc )")]),
        ),
        ("net-libs/libtirpc-1", pkg(&[])),
        ("sys-libs/glibc-2.26", pkg_use(&[], &[], &[])),
        ("sys-libs/glibc-2.24", pkg_use(&["rpc"], &["rpc"], &[])),
    ]);
    let installed = db(&[("sys-libs/glibc-2.26", pkg_use(&[], &[], &[]))]);
    (available, installed)
}

#[test]
fn or_choice_avoids_downgrading_an_unmasked_installed_package() {
    let (available, installed) = glibc_or_fixture();

    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["net-misc/foo"]);

    assert_eq!(outcome.mergelist, ["net-libs/libtirpc-1", "net-misc/foo-1"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn or_choice_allows_downgrading_a_masked_installed_package() {
    let (available, installed) = glibc_or_fixture();
    let params = ResolveParams::default().with_masks([">=sys-libs/glibc-2.26"]);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["net-misc/foo"]);

    assert_eq!(outcome.mergelist, ["sys-libs/glibc-2.24", "net-misc/foo-1"]);
    assert_eq!(outcome.error, None);
}

#[test]
fn or_choice_retries_when_a_target_upgrade_invalidates_the_installed_branch() {
    let (available, _) = glibc_or_fixture();
    let installed = db(&[("sys-libs/glibc-2.24", pkg_use(&["rpc"], &["rpc"], &[]))]);
    let params = ResolveParams::default().with_update(true).with_deep(true);

    let outcome =
        Resolver::new(&available, &installed, params).resolve(&["net-misc/foo", "sys-libs/glibc"]);

    assert_eq!(
        outcome.mergelist,
        [
            "net-libs/libtirpc-1",
            "sys-libs/glibc-2.26",
            "net-misc/foo-1",
        ]
    );
    assert_eq!(outcome.error, None);
}

/// dep_zapdeps' `installed_downgrade` (portage/dep/dep_check.py:531-541)
/// holds when the higher package of the choice's slot is already in the
/// graph (`highest_in_slot in graph`), not only when it is installed: the
/// `=dev-libs/b-1` choice (the installed b-1) goes to `other` because c's
/// `>=dev-libs/b-2` put b-2 in the graph, so the next choice is taken.
#[test]
fn or_choice_below_the_graph_package_of_its_slot_goes_to_other() {
    let available = db(&[
        (
            "dev-libs/a-1",
            pkg(&[("RDEPEND", "dev-libs/c || ( =dev-libs/b-1 dev-libs/e )")]),
        ),
        ("dev-libs/b-1", pkg(&[])),
        ("dev-libs/b-2", pkg(&[])),
        ("dev-libs/c-1", pkg(&[("RDEPEND", ">=dev-libs/b-2")])),
        ("dev-libs/e-1", pkg(&[])),
    ]);
    let installed = db(&[("dev-libs/b-1", pkg(&[]))]);

    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["dev-libs/a"]);

    assert_eq!(outcome.error, None);
    assert!(
        outcome.mergelist.iter().any(|cpv| cpv == "dev-libs/e-1"),
        "{:?}",
        outcome.mergelist
    );
    assert!(
        outcome.mergelist.iter().any(|cpv| cpv == "dev-libs/b-2"),
        "{:?}",
        outcome.mergelist
    );
}

/// `_will_replace_child` (_emerge/depgraph.py:7364-7385): a parent whose
/// slot holds the installed child it replaces skips the downgrade checks
/// (dep_check.py:461-466, `if not replacing`), so rust-1.47's
/// `=dev-lang/rust-1.46*` choice keeps the installed rust-1.46 although
/// rust-1.47 of the same slot is in the graph (test_circular_choices.py).
#[test]
fn or_choice_of_the_replaced_child_is_no_downgrade() {
    let available = db(&[
        (
            "dev-lang/rust-1.47.0",
            pkg_slot(
                "stable/1.47",
                &[(
                    "BDEPEND",
                    "|| ( =dev-lang/rust-1.46* =dev-lang/rust-bin-1.46* )",
                )],
            ),
        ),
        ("dev-lang/rust-1.46.0", pkg_slot("stable/1.46", &[])),
        ("dev-lang/rust-bin-1.46.0", pkg(&[])),
    ]);
    let installed = db(&[("dev-lang/rust-1.46.0", pkg_slot("stable/1.46", &[]))]);

    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["dev-lang/rust"]);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-lang/rust-1.47.0"]);
}

#[test]
fn slot_conflict_reconsiders_the_parent_version() {
    let available = db(&[
        (
            "app-misc/parent-1",
            pkg(&[("RDEPEND", "=dev-libs/provider-1")]),
        ),
        (
            "app-misc/parent-2",
            pkg(&[("RDEPEND", "=dev-libs/provider-2")]),
        ),
        (
            "app-misc/constraint-1",
            pkg(&[("RDEPEND", "=dev-libs/provider-1")]),
        ),
        ("dev-libs/provider-1", pkg(&[])),
        ("dev-libs/provider-2", pkg(&[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/constraint", "app-misc/parent"]);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/provider-1",
            "app-misc/constraint-1",
            "app-misc/parent-1",
        ]
    );
    assert_eq!(outcome.error, None);

    // Ready packages keep the arguments' order (`_serialize_tasks` lists
    // `digraph.leaf_nodes` in insertion order), checked against emerge.
    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/parent", "app-misc/constraint"]);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/provider-1",
            "app-misc/parent-1",
            "app-misc/constraint-1",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn slot_conflict_update_rebuilds_the_slot_operator_parent() {
    // test_slot_conflict_update.py's world.
    let available = db(&[
        (
            "dev-cpp/libcmis-0.3.1",
            pkg(&[("RDEPEND", "dev-libs/boost:=")]),
        ),
        (
            "dev-libs/boost-1.53.0",
            pkg_slot("0/1.53", &[("RDEPEND", "=dev-util/boost-build-1.53.0")]),
        ),
        (
            "dev-libs/boost-1.52.0",
            pkg_slot("0/1.52", &[("RDEPEND", "=dev-util/boost-build-1.52.0")]),
        ),
        ("dev-util/boost-build-1.53.0", pkg(&[])),
        ("dev-util/boost-build-1.52.0", pkg(&[])),
        (
            "app-text/podofo-0.9.2",
            pkg(&[("RDEPEND", "dev-util/boost-build")]),
        ),
    ]);
    let installed = db(&[
        (
            "app-text/podofo-0.9.2",
            pkg(&[("RDEPEND", "dev-util/boost-build")]),
        ),
        (
            "dev-cpp/libcmis-0.3.1",
            pkg(&[("RDEPEND", "dev-libs/boost:0/1.52=")]),
        ),
        (
            "dev-libs/boost-1.52.0",
            pkg_slot("0/1.52", &[("RDEPEND", "=dev-util/boost-build-1.52.0")]),
        ),
        ("dev-util/boost-build-1.52.0", pkg(&[])),
    ]);
    let params = ResolveParams::default().with_update(true).with_deep(true);

    // `emerge -uD @world`: the world atoms are the (set) arguments.
    let world = ["dev-cpp/libcmis", "dev-libs/boost", "app-text/podofo"];
    let outcome = Resolver::new(
        &available,
        &installed,
        params.with_protected_atoms(world).with_set_argument_atoms(
            world.map(|atom| (Atom::parse(atom).unwrap(), "selected".to_string())),
        ),
    )
    .resolve(&world);

    assert_eq!(
        outcome.mergelist,
        [
            "dev-util/boost-build-1.53.0",
            "dev-libs/boost-1.53.0",
            "dev-cpp/libcmis-0.3.1",
        ]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn non_slot_operator_conflict_keeps_the_world_parent_update() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg_slot("0/1", &[("PDEPEND", "app-misc/B")]),
        ),
        (
            "app-misc/A-2",
            pkg_slot("0/2", &[("PDEPEND", "app-misc/B")]),
        ),
        ("app-misc/B-0", pkg(&[("RDEPEND", "app-misc/A:=")])),
    ]);
    let installed = db(&[
        (
            "app-misc/A-1",
            pkg_slot("0/1", &[("PDEPEND", "app-misc/B")]),
        ),
        ("app-misc/B-0", pkg(&[("RDEPEND", "app-misc/A:0/1=")])),
    ]);
    let params = ResolveParams::default().with_update(true).with_deep(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);

    assert_eq!(outcome.mergelist, ["app-misc/A-2", "app-misc/B-0"]);
    assert_eq!(outcome.error, None);
}

// portage/dep/dep_check.py dep_zapdeps: `preferred_installed` and
// `preferred_any_slot` alias `preferred_in_graph`, and "The 'all installed'
// criterion is not version or slot specific" (vardb.match(Atom(atom.cp))).
// A choice whose cp is installed shares the first bin with one already
// satisfied by an installed package, and the ebuild's order decides.
#[test]
fn or_choice_with_an_installed_cp_keeps_the_ebuild_order() {
    let available = db(&[
        (
            "app-office/suite-1",
            pkg(&[("RDEPEND", "|| ( >=media-libs/codec-2 sys-apps/helper )")]),
        ),
        ("media-libs/codec-1", pkg(&[])),
        ("media-libs/codec-2", pkg(&[])),
        ("sys-apps/helper-1", pkg(&[])),
    ]);
    let installed = db(&[
        ("media-libs/codec-1", pkg(&[])),
        ("sys-apps/helper-1", pkg(&[])),
    ]);

    let outcome = Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["app-office/suite"]);

    assert_eq!(
        outcome.mergelist,
        ["media-libs/codec-2", "app-office/suite-1"]
    );
    assert_eq!(outcome.error, None);
}

// dep_zapdeps' promotion loop: a choice whose slots are all installed moves in
// front of an earlier one only when the earlier choice does not want an
// update (_want_update_pkg: --update and not _too_deep). So -u without --deep
// keeps the installed slot of a dependency, and -uD pulls the new slot
// (bug 706278).
#[test]
fn or_choice_prefers_an_installed_slot_unless_the_other_slot_wants_an_update() {
    let available = db(&[
        (
            "app-office/suite-1",
            pkg(&[("RDEPEND", "|| ( media-libs/codec:2 media-libs/codec:1 )")]),
        ),
        ("media-libs/codec-1", pkg_slot("1", &[])),
        ("media-libs/codec-2", pkg_slot("2", &[])),
    ]);
    let installed = db(&[("media-libs/codec-1", pkg_slot("1", &[]))]);
    let resolve = |params: ResolveParams| {
        Resolver::new(&available, &installed, params).resolve(&["app-office/suite"])
    };

    let plain = resolve(ResolveParams::default());
    assert_eq!(plain.mergelist, ["app-office/suite-1"]);
    let update = resolve(ResolveParams::default().with_update(true));
    assert_eq!(update.mergelist, ["app-office/suite-1"]);
    let deep = resolve(ResolveParams::default().with_update(true).with_deep(true));
    assert_eq!(deep.mergelist, ["media-libs/codec-2", "app-office/suite-1"]);
    assert_eq!(deep.error, None);
}

// dep_zapdeps asks _dep_check_composite_db.match_pkgs, which selects through
// _select_pkg_highest_available. Under --update that passes over an installed
// package whose ebuild exists but is not visible (_equiv_ebuild_visible), so
// the choice it would satisfy is not available and the next choice is
// taken. Without --update, or when the ebuild is gone, the installed package
// still satisfies the choice.
#[test]
fn or_choice_under_update_skips_an_installed_package_with_a_masked_ebuild() {
    let mut masked = pkg(&[]);
    masked.keywords = vec!["~x86".to_string()];
    let suite = (
        "app-office/suite-1",
        pkg(&[("RDEPEND", "|| ( <media-libs/codec-2 sys-apps/helper )")]),
    );
    let helper = ("sys-apps/helper-1", pkg(&[]));
    let with_ebuild = db(&[
        suite.clone(),
        ("media-libs/codec-1", masked),
        helper.clone(),
    ]);
    let without_ebuild = db(&[suite, helper]);
    let installed = db(&[("media-libs/codec-1", pkg(&[]))]);
    let resolve = |available: &PackageDb, params: ResolveParams| {
        Resolver::new(available, &installed, params).resolve(&["app-office/suite"])
    };

    let update = resolve(&with_ebuild, ResolveParams::default().with_update(true));
    assert_eq!(
        update.mergelist,
        ["sys-apps/helper-1", "app-office/suite-1"]
    );
    assert_eq!(update.error, None);
    let plain = resolve(&with_ebuild, ResolveParams::default());
    assert_eq!(plain.mergelist, ["app-office/suite-1"]);
    let gone = resolve(&without_ebuild, ResolveParams::default().with_update(true));
    assert_eq!(gone.mergelist, ["app-office/suite-1"]);
}
