//! Remaining slot/sub-slot and candidate-validity resolver parity ports.
//!
//! References:
//! - `research/portage/lib/portage/tests/resolver/test_multislot.py`
//! - `research/portage/lib/portage/tests/resolver/test_missed_update.py`
//! - `research/portage/lib/portage/tests/resolver/test_missing_iuse_and_evaluated_atoms.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_exclusive_slots.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_missed_update.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_required_use.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_unsatisfied.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_unsolved.py`
//! - `research/portage/lib/portage/tests/resolver/test_slot_operator_update_probe_parent_downgrade.py`

use std::collections::BTreeSet;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{
    BinaryPackageCandidate,
    BinarySelectionMode,
    BinarySelectionPolicy,
    ConflictDiagnostic,
    ResolveFailure,
    ResolveParams,
    Resolver,
    ResolverPlanItem,
};

use crate::resolver_fixture::{db, pkg, pkg_slot};

fn metadata(slot: &str, iuse: &[&str], enabled: &[&str], deps: &[(&str, &str)]) -> PackageMetadata {
    let mut metadata = pkg_slot(slot, deps);
    metadata.iuse = iuse.iter().map(|flag| (*flag).to_string()).collect();
    metadata.use_enabled = enabled.iter().map(|flag| (*flag).to_string()).collect();
    metadata
}

fn merge_cpvs(plan: &[ResolverPlanItem]) -> Vec<&str> {
    plan.iter()
        .filter_map(|item| match item {
            ResolverPlanItem::Merge(item) => Some(item.cpv.as_str()),
            ResolverPlanItem::Uninstall { .. } | ResolverPlanItem::SolvedBlocker { .. } => None,
        })
        .collect()
}

fn uninstall_cpvs(plan: &[ResolverPlanItem]) -> BTreeSet<&str> {
    plan.iter()
        .filter_map(|item| match item {
            ResolverPlanItem::Uninstall { cpv, .. } => Some(cpv.as_str()),
            ResolverPlanItem::Merge(_) | ResolverPlanItem::SolvedBlocker { .. } => None,
        })
        .collect()
}

#[test]
fn selective_multislot_does_not_reinstall_or_depclean_the_same_cpv() {
    let available = db(&[
        ("sys-devel/gcc-4.4.4", pkg_slot("4.4", &[])),
        (
            "dev-util/nvidia-cuda-toolkit-4.0",
            pkg(&[("RDEPEND", "sys-devel/gcc:4.4")]),
        ),
    ]);
    let installed = db(&[
        (
            "sys-devel/gcc-4.4.4",
            pkg_slot("i686-pc-linux-gnu-4.4.4", &[]),
        ),
        (
            "dev-util/nvidia-cuda-toolkit-4.0",
            pkg(&[("RDEPEND", "sys-devel/gcc:4.4")]),
        ),
    ]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_selective(true);
    let resolver = Resolver::new(&available, &installed, params);

    let outcome = resolver.resolve(&["sys-devel/gcc:4.4"]);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty());
    assert!(
        resolver
            .depclean(&["dev-util/nvidia-cuda-toolkit"])
            .is_empty()
    );
}

#[test]
fn unevaluated_conditional_use_deps_still_require_provider_iuse() {
    let available = db(&[
        (
            "dev-libs/A-1",
            metadata("0", &["foo", "bar"], &[], &[("DEPEND", "dev-libs/B[foo?]")]),
        ),
        (
            "dev-libs/A-2",
            metadata(
                "0",
                &["foo", "bar"],
                &[],
                &[("DEPEND", "dev-libs/B[foo?,bar]")],
            ),
        ),
        ("dev-libs/B-1", metadata("0", &["bar"], &[], &[])),
    ]);

    for target in ["=dev-libs/A-1", "=dev-libs/A-2"] {
        let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
            .resolve(&[target]);
        assert!(
            matches!(outcome.error, Some(ResolveFailure::Unsatisfied(ref atom)) if atom.starts_with("dev-libs/B")),
            "{target} must reject B because B does not declare foo: {:?}",
            outcome.error
        );
    }
}

#[test]
fn slot_operator_rebuild_selection_enforces_required_use() {
    let available = db(&[
        ("app-misc/A-1", pkg_slot("0/1", &[])),
        ("app-misc/A-2", pkg_slot("0/2", &[])),
        (
            "app-misc/B-0",
            metadata(
                "0",
                &["x", "y"],
                &[],
                &[("RDEPEND", "app-misc/A:="), ("REQUIRED_USE", "|| ( x y )")],
            ),
        ),
    ]);
    let installed = db(&[
        ("app-misc/A-1", pkg_slot("0/1", &[])),
        (
            "app-misc/B-0",
            metadata("0", &["x", "y"], &["x"], &[("RDEPEND", "app-misc/A:0/1=")]),
        ),
    ]);

    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/A"]);

    assert_eq!(
        outcome.error,
        Some(ResolveFailure::RequiredUseUnsatisfied {
            cpv: "app-misc/B-0".to_string(),
            required_use: "|| ( x y )".to_string(),
        })
    );
}

#[test]
fn broken_recorded_slot_binding_rebuilds_only_in_complete_update_mode() {
    let available = db(&[
        ("app-misc/A-1", pkg_slot("0/1", &[])),
        ("app-misc/A-2", pkg_slot("0/2", &[])),
        (
            "app-misc/B-0",
            pkg(&[("DEPEND", "app-misc/A:="), ("RDEPEND", "app-misc/A:=")]),
        ),
    ]);
    let installed = db(&[
        ("app-misc/A-2", pkg_slot("0/2", &[])),
        (
            "app-misc/B-0",
            pkg(&[
                ("DEPEND", "app-misc/A:0/1="),
                ("RDEPEND", "app-misc/A:0/1="),
            ]),
        ),
    ]);

    let complete = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_update(true).with_deep(true),
    )
    .resolve(&["app-misc/B"]);
    assert_eq!(complete.error, None);
    assert_eq!(complete.mergelist, ["app-misc/B-0"]);

    let oneshot =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/A"]);
    assert_eq!(oneshot.error, None);
    assert_eq!(oneshot.mergelist, ["app-misc/A-2"]);
}

#[test]
fn reverse_slot_operator_rebuilds_close_over_all_consumers() {
    let available = db(&[
        ("dev-lang/python-2.7.18-r2", pkg_slot("2.7", &[])),
        (
            "dev-python/pypy3-7.3.2_rc2_p37-r1",
            pkg_slot("0/pypy37-pp73", &[]),
        ),
        ("dev-python/pypy3-7.3.1-r3", pkg_slot("0/pypy36-pp73", &[])),
        (
            "dev-python/setuptools-50.3.0",
            metadata(
                "0",
                &["python_targets_pypy3"],
                &[],
                &[("RDEPEND", "python_targets_pypy3? ( dev-python/pypy3:= )")],
            ),
        ),
        (
            "dev-python/setuptools-50.2.0",
            metadata(
                "0",
                &["python_targets_pypy3"],
                &[],
                &[("RDEPEND", "python_targets_pypy3? ( dev-python/pypy3:= )")],
            ),
        ),
        (
            "dev-python/setuptools-50.1.0",
            metadata(
                "0",
                &["python_targets_pypy3"],
                &[],
                &[("RDEPEND", "python_targets_pypy3? ( dev-python/pypy3:= )")],
            ),
        ),
        (
            "dev-python/setuptools-49.6.0",
            metadata(
                "0",
                &["python_targets_pypy3"],
                &[],
                &[("RDEPEND", "python_targets_pypy3? ( dev-python/pypy3:= )")],
            ),
        ),
        (
            "dev-python/setuptools-46.4.0-r2",
            metadata(
                "0",
                &["python_targets_pypy3", "python_targets_python2_7"],
                &["python_targets_pypy3", "python_targets_python2_7"],
                &[("RDEPEND", "python_targets_pypy3? ( dev-python/pypy3:= )")],
            ),
        ),
        (
            "dev-vcs/mercurial-5.5.1",
            metadata(
                "0",
                &["python_targets_pypy3", "python_targets_python2_7"],
                &["python_targets_pypy3", "python_targets_python2_7"],
                &[(
                    "RDEPEND",
                    "dev-python/setuptools[python_targets_pypy3?,python_targets_python2_7?] python_targets_python2_7? ( dev-lang/python:2.7 ) python_targets_pypy3? ( dev-python/pypy3:= )",
                )],
            ),
        ),
    ]);
    let installed = db(&[
        ("dev-lang/python-2.7.18-r2", pkg_slot("2.7", &[])),
        ("dev-python/pypy3-7.3.1-r3", pkg_slot("0/pypy36-pp73", &[])),
        (
            "dev-python/setuptools-46.4.0-r2",
            metadata(
                "0",
                &["python_targets_pypy3", "python_targets_python2_7"],
                &["python_targets_pypy3", "python_targets_python2_7"],
                &[("RDEPEND", "dev-python/pypy3:0/pypy36-pp73=")],
            ),
        ),
        (
            "dev-vcs/mercurial-5.5.1",
            metadata(
                "0",
                &["python_targets_pypy3", "python_targets_python2_7"],
                &["python_targets_pypy3", "python_targets_python2_7"],
                &[(
                    "RDEPEND",
                    "dev-python/setuptools[python_targets_pypy3,python_targets_python2_7] dev-python/pypy3:0/pypy36-pp73=",
                )],
            ),
        ),
    ]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_backtrack_limit(4);

    let outcome = Resolver::new(&available, &installed, params)
        .resolve(&[">=dev-python/pypy3-7.3.2_rc", "dev-vcs/mercurial"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-python/pypy3-7.3.2_rc2_p37-r1",
            "dev-python/setuptools-46.4.0-r2",
            "dev-vcs/mercurial-5.5.1",
        ]
    );
}

#[test]
fn slot_update_probe_does_not_downgrade_its_parent() {
    let available = db(&[
        (
            "net-nds/openldap-2.4.40-r3",
            pkg(&[(
                "RDEPEND",
                "<sys-libs/db-6.0:= || ( sys-libs/db:5.3 sys-libs/db:5.1 )",
            )]),
        ),
        (
            "net-nds/openldap-2.4.40",
            pkg(&[("RDEPEND", "sys-libs/db")]),
        ),
        ("sys-libs/db-6.0", pkg_slot("6.0", &[])),
        ("sys-libs/db-5.3", pkg_slot("5.3", &[])),
    ]);
    let installed = db(&[
        (
            "net-nds/openldap-2.4.40-r3",
            pkg(&[(
                "RDEPEND",
                "<sys-libs/db-6.0:5.3/5.3= || ( sys-libs/db:5.3 sys-libs/db:5.1 )",
            )]),
        ),
        ("sys-libs/db-6.0", pkg_slot("6.0", &[])),
        ("sys-libs/db-5.3", pkg_slot("5.3", &[])),
    ]);
    let params = ResolveParams::default().with_update(true).with_deep(true);
    assert_eq!(
        available.match_str("<sys-libs/db-6.0:=").unwrap(),
        ["sys-libs/db-5.3"]
    );

    let outcome = Resolver::new(&available, &installed, params).resolve(&["net-nds/openldap"]);

    assert_eq!(outcome.error, None);
    assert!(
        outcome.mergelist.is_empty(),
        "update probe selected {:?}",
        outcome.mergelist
    );
}

fn exclusive_slot_fixture() -> (PackageDb, PackageDb) {
    let available = db(&[
        (
            "media-libs/mesa-17.0.1",
            pkg(&[("RDEPEND", "<sys-devel/llvm-5:=")]),
        ),
        (
            "sys-devel/clang-4.0.0",
            pkg_slot(
                "4",
                &[(
                    "RDEPEND",
                    "~sys-devel/llvm-4.0.0:4= !sys-devel/llvm:0 !sys-devel/clang:0",
                )],
            ),
        ),
        (
            "sys-devel/clang-3.9.1-r100",
            pkg_slot("0/3.9.1", &[("RDEPEND", "~sys-devel/llvm-3.9.1")]),
        ),
        (
            "sys-devel/llvm-4.0.0",
            pkg_slot("4", &[("RDEPEND", "!sys-devel/llvm:0")]),
        ),
        (
            "sys-devel/llvm-3.9.1",
            pkg_slot(
                "0/3.91",
                &[
                    ("RDEPEND", "!sys-devel/llvm:0"),
                    ("PDEPEND", "=sys-devel/clang-3.9.1-r100"),
                ],
            ),
        ),
    ]);
    let installed = db(&[
        (
            "media-libs/mesa-17.0.1",
            pkg(&[("RDEPEND", "<sys-devel/llvm-5:0/3.9.1=")]),
        ),
        (
            "sys-devel/clang-3.9.1-r100",
            pkg_slot("0/3.9.1", &[("RDEPEND", "~sys-devel/llvm-3.9.1")]),
        ),
        (
            "sys-devel/llvm-3.9.1",
            pkg_slot(
                "0/3.9.1",
                &[
                    ("RDEPEND", "!sys-devel/llvm:0"),
                    ("PDEPEND", "=sys-devel/clang-3.9.1-r100"),
                ],
            ),
        ),
    ]);
    (available, installed)
}

#[test]
fn exclusive_slots_emit_typed_uninstall_replacements() {
    let (available, installed) = exclusive_slot_fixture();
    let params = ResolveParams::default().with_update(true).with_deep(true);
    let outcome = Resolver::new(&available, &installed, params)
        .resolve_plan(&["sys-devel/clang", "media-libs/mesa"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        merge_cpvs(&outcome.plan),
        [
            "sys-devel/llvm-4.0.0",
            "media-libs/mesa-17.0.1",
            "sys-devel/clang-4.0.0",
        ]
    );
    assert_eq!(
        uninstall_cpvs(&outcome.plan),
        BTreeSet::from(["sys-devel/clang-3.9.1-r100", "sys-devel/llvm-3.9.1",])
    );
    assert!(outcome.plan.iter().any(|item| matches!(
        item,
        ResolverPlanItem::Uninstall {
            cpv,
            blocker,
            replacement,
            ..
        } if cpv == "sys-devel/llvm-3.9.1"
            && blocker == "!sys-devel/llvm:0"
            && replacement == "sys-devel/llvm-4.0.0"
    )));
    assert!(
        outcome
            .mergelist
            .iter()
            .any(|item| item == "[uninstall]sys-devel/llvm-3.9.1")
    );
    assert!(
        outcome
            .mergelist
            .iter()
            .any(|item| item == "!sys-devel/llvm:0")
    );
}

#[test]
fn exclusive_slot_update_from_a_reverse_dep_keeps_orphaned_clang_out_of_the_plan() {
    let (available, installed) = exclusive_slot_fixture();
    let params = ResolveParams::default().with_update(true).with_deep(true);
    let outcome = Resolver::new(&available, &installed, params).resolve_plan(&["media-libs/mesa"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        merge_cpvs(&outcome.plan),
        ["sys-devel/llvm-4.0.0", "media-libs/mesa-17.0.1"]
    );
    assert_eq!(
        uninstall_cpvs(&outcome.plan),
        BTreeSet::from(["sys-devel/llvm-3.9.1"])
    );
}

#[test]
fn missed_qt_update_xfail_material_expectation_is_solved() {
    // Upstream marks this method with pytest.xfail, but its material assertion
    // is still the successful upgrade plan below (bug 968228).
    let available = db(&[
        (
            "dev-qt/qtbase-6.9.3",
            metadata(
                "6",
                &["nls"],
                &["nls"],
                &[
                    (
                        "RDEPEND",
                        "!<dev-qt/qtconnectivity-6.9.3:6 !<dev-qt/qtsvg-6.9.3:6 !<dev-qt/qttools-6.9.3:6",
                    ),
                    ("PDEPEND", "nls? ( ~dev-qt/qttranslations-6.9.3:6 )"),
                ],
            ),
        ),
        (
            "dev-qt/qtbase-6.10.1",
            metadata(
                "6",
                &["nls"],
                &["nls"],
                &[
                    (
                        "RDEPEND",
                        "!<dev-qt/qtconnectivity-6.10.1:6 !<dev-qt/qtsvg-6.10.1:6 !<dev-qt/qttools-6.10.1:6",
                    ),
                    ("PDEPEND", "nls? ( ~dev-qt/qttranslations-6.10.1:6 )"),
                ],
            ),
        ),
        (
            "dev-qt/qtconnectivity-6.9.3",
            pkg_slot("6", &[("DEPEND", "~dev-qt/qtbase-6.9.3:6")]),
        ),
        (
            "dev-qt/qtconnectivity-6.10.1",
            pkg_slot("6", &[("DEPEND", "~dev-qt/qtbase-6.10.1:6")]),
        ),
        (
            "dev-qt/qttranslations-6.9.3",
            pkg_slot(
                "6",
                &[
                    ("DEPEND", "~dev-qt/qtbase-6.9.3:6"),
                    ("BDEPEND", "~dev-qt/qttools-6.9.3:6"),
                ],
            ),
        ),
        (
            "dev-qt/qttranslations-6.10.1",
            pkg_slot(
                "6",
                &[
                    ("DEPEND", "~dev-qt/qtbase-6.10.1:6"),
                    ("BDEPEND", "~dev-qt/qttools-6.10.1:6"),
                ],
            ),
        ),
        (
            "dev-qt/qtsvg-6.9.3",
            pkg_slot(
                "6",
                &[
                    ("DEPEND", "~dev-qt/qtbase-6.9.3:6"),
                    ("RDEPEND", "~dev-qt/qtbase-6.9.3:6"),
                ],
            ),
        ),
        (
            "dev-qt/qtsvg-6.10.1",
            pkg_slot(
                "6",
                &[
                    ("DEPEND", "~dev-qt/qtbase-6.10.1:6"),
                    ("RDEPEND", "~dev-qt/qtbase-6.10.1:6"),
                ],
            ),
        ),
        (
            "dev-qt/qttools-6.9.3",
            pkg_slot(
                "6",
                &[
                    ("DEPEND", "~dev-qt/qtbase-6.9.3:6"),
                    ("RDEPEND", "~dev-qt/qtbase-6.9.3:6"),
                ],
            ),
        ),
        (
            "dev-qt/qttools-6.10.1",
            pkg_slot(
                "6",
                &[
                    ("DEPEND", "~dev-qt/qtbase-6.10.1:6"),
                    ("RDEPEND", "~dev-qt/qtbase-6.10.1:6"),
                ],
            ),
        ),
        (
            "dev-python/pyside-6.9.3",
            pkg_slot(
                "6/6.9.3",
                &[
                    (
                        "DEPEND",
                        "=dev-qt/qtbase-6.9.3*:6 =dev-qt/qttools-6.9.3*:6 =dev-qt/qtconnectivity-6.9.3*:6",
                    ),
                    (
                        "RDEPEND",
                        "=dev-qt/qtbase-6.9.3*:6 =dev-qt/qttools-6.9.3*:6 =dev-qt/qtconnectivity-6.9.3*:6",
                    ),
                ],
            ),
        ),
        (
            "dev-python/pyside-6.10.1",
            pkg_slot(
                "6/6.10.1",
                &[
                    (
                        "DEPEND",
                        "=dev-qt/qtbase-6.10.1*:6 =dev-qt/qtconnectivity-6.10.1*:6",
                    ),
                    (
                        "RDEPEND",
                        "=dev-qt/qtbase-6.10.1*:6 =dev-qt/qtconnectivity-6.10.1*:6",
                    ),
                ],
            ),
        ),
        (
            "media-gfx/freecad-1.0.1-r2",
            pkg_slot(
                "6",
                &[
                    (
                        "DEPEND",
                        "dev-qt/qtbase:6 dev-qt/qtsvg:6 dev-python/pyside:6=",
                    ),
                    (
                        "RDEPEND",
                        "dev-qt/qtbase:6 dev-qt/qtsvg:6 dev-python/pyside:6=",
                    ),
                ],
            ),
        ),
    ]);
    let installed = db(&[
        (
            "dev-qt/qtbase-6.9.3",
            metadata(
                "6",
                &["nls"],
                &["nls"],
                &[("PDEPEND", "nls? ( ~dev-qt/qttranslations-6.9.3:6 )")],
            ),
        ),
        (
            "dev-qt/qtconnectivity-6.9.3",
            pkg_slot("6", &[("DEPEND", "~dev-qt/qtbase-6.9.3:6")]),
        ),
        (
            "dev-qt/qttranslations-6.9.3",
            pkg_slot(
                "6",
                &[
                    ("DEPEND", "~dev-qt/qtbase-6.9.3:6"),
                    ("BDEPEND", "~dev-qt/qttools-6.9.3:6"),
                ],
            ),
        ),
        (
            "dev-qt/qtsvg-6.9.3",
            pkg_slot(
                "6",
                &[
                    ("DEPEND", "~dev-qt/qtbase-6.9.3:6"),
                    ("RDEPEND", "~dev-qt/qtbase-6.9.3:6"),
                ],
            ),
        ),
        (
            "dev-qt/qttools-6.9.3",
            pkg_slot(
                "6",
                &[
                    ("DEPEND", "~dev-qt/qtbase-6.9.3:6"),
                    ("RDEPEND", "~dev-qt/qtbase-6.9.3:6"),
                ],
            ),
        ),
        (
            "dev-python/pyside-6.9.3",
            pkg_slot(
                "6/6.9.3",
                &[
                    (
                        "DEPEND",
                        "=dev-qt/qtbase-6.9.3*:6 =dev-qt/qtconnectivity-6.9.3*:6",
                    ),
                    (
                        "RDEPEND",
                        "=dev-qt/qtbase-6.9.3*:6 =dev-qt/qtconnectivity-6.9.3*:6",
                    ),
                ],
            ),
        ),
        (
            "media-gfx/freecad-1.0.1-r2",
            pkg_slot(
                "6",
                &[
                    (
                        "DEPEND",
                        "dev-qt/qtbase:6 dev-qt/qtsvg:6 dev-python/pyside:6/6.9.3=",
                    ),
                    (
                        "RDEPEND",
                        "dev-qt/qtbase:6 dev-qt/qtsvg:6 dev-python/pyside:6/6.9.3=",
                    ),
                ],
            ),
        ),
    ]);
    let params = ResolveParams::default().with_update(true).with_deep(true);

    let outcome =
        Resolver::new(&available, &installed, params).resolve_plan(&["media-gfx/freecad"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        merge_cpvs(&outcome.plan),
        [
            "dev-qt/qtbase-6.10.1",
            "dev-qt/qttools-6.10.1",
            // qtbase's PDEPEND is merged as soon as its own dependency
            // (qttools) is, as emerge orders the same graph without the
            // slot-operator rebuild.
            "dev-qt/qttranslations-6.10.1",
            "dev-qt/qtsvg-6.10.1",
            "dev-qt/qtconnectivity-6.10.1",
            "dev-python/pyside-6.10.1",
            "media-gfx/freecad-1.0.1-r2",
        ]
    );
}

#[test]
fn unsolved_slot_rebuild_and_build_cycle_report_structured_conflicts() {
    let available = db(&[
        ("dev-libs/icu-50.1.2", pkg_slot("0/50.1.2", &[])),
        (
            "net-libs/webkit-gtk-1.10.2-r300",
            pkg(&[
                ("DEPEND", ">=dev-libs/icu-3.8.1-r1:="),
                ("RDEPEND", ">=dev-libs/icu-3.8.1-r1:="),
            ]),
        ),
        (
            "dev-ruby/rdoc-3.12.1",
            metadata(
                "0",
                &["test"],
                &[],
                &[("DEPEND", "test? ( >=dev-ruby/hoe-2.7.0 )")],
            ),
        ),
        (
            "dev-ruby/hoe-2.13.0",
            metadata(
                "0",
                &["test"],
                &[],
                &[
                    ("DEPEND", "test? ( >=dev-ruby/rdoc-3.10 )"),
                    ("RDEPEND", "test? ( >=dev-ruby/rdoc-3.10 )"),
                ],
            ),
        ),
    ]);
    let binary = BinaryPackageCandidate::new(
        "net-libs/webkit-gtk-1.10.2-r300",
        pkg(&[
            ("DEPEND", ">=dev-libs/icu-3.8.1-r1:0/50="),
            ("RDEPEND", ">=dev-libs/icu-3.8.1-r1:0/50="),
        ]),
    );
    let installed = db(&[
        ("dev-libs/icu-50.1.2", pkg_slot("0/50.1.2", &[])),
        (
            "net-libs/webkit-gtk-1.10.2-r300",
            pkg(&[
                ("DEPEND", ">=dev-libs/icu-3.8.1-r1:0/50="),
                ("RDEPEND", ">=dev-libs/icu-3.8.1-r1:0/50="),
            ]),
        ),
    ]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_use(["test"])
        .with_binary_policy(BinarySelectionPolicy::new(
            BinarySelectionMode::Prefer,
            vec![binary],
        ));

    let outcome = Resolver::new(&available, &installed, params)
        .resolve(&["net-libs/webkit-gtk", "dev-ruby/hoe"]);

    let Some(ResolveFailure::Unsolved { conflicts }) = outcome.error else {
        panic!(
            "expected structured unsolved conflicts, got {:?}",
            outcome.error
        );
    };
    assert!(conflicts.iter().any(|conflict| matches!(
        conflict,
        ConflictDiagnostic::CircularDependency { cycle }
            if cycle.iter().any(|cpv| cpv == "dev-ruby/hoe-2.13.0")
                && cycle.iter().any(|cpv| cpv == "dev-ruby/rdoc-3.12.1")
    )));
    assert!(conflicts.iter().any(|conflict| matches!(
        conflict,
        ConflictDiagnostic::SlotOperatorRebuild { dependent, dependency, .. }
            if dependent == "net-libs/webkit-gtk-1.10.2-r300"
                && dependency == "dev-libs/icu"
    )));
}
