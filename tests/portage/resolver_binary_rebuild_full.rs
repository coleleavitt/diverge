//! Binary selection and build-time rebuild parity.
//!
//! References:
//! - `research/portage/lib/portage/tests/resolver/binpkg_multi_instance/test_build_id_profile_format.py`
//! - `research/portage/lib/portage/tests/resolver/binpkg_multi_instance/test_rebuilt_binaries.py`
//! - `research/portage/lib/portage/tests/resolver/test_binary_pkg_ebuild_visibility.py`
//! - `research/portage/lib/portage/tests/resolver/test_binpackage_downgrades_slot_dep.py`
//! - `research/portage/lib/portage/tests/resolver/test_binpackage_selection.py`
//! - `research/portage/lib/portage/tests/resolver/test_buildpkg.py`
//! - `research/portage/lib/portage/tests/resolver/test_changed_deps.py`
//! - `research/portage/lib/portage/tests/resolver/test_emptytree_reinstall_unsatisfiability.py`
//! - `research/portage/lib/portage/tests/resolver/test_perl_rebuild_bug.py`
//! - `research/portage/lib/portage/tests/resolver/test_rebuild.py`
//! - `research/portage/lib/portage/tests/resolver/test_rebuild_ghostscript.py`

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{
    BinaryChangedDeps,
    BinaryPackageCandidate,
    BinarySelectionMode,
    BinarySelectionPolicy,
    EbuildVisibility,
    RebuildPolicy,
    ResolveFailure,
    ResolveParams,
    ResolvedPackageSource,
    Resolver,
};

use crate::resolver_fixture::{db, pkg, pkg_slot};

fn metadata(values: &[(&str, &str)]) -> PackageMetadata {
    let mut metadata = pkg(&[]);
    for (key, value) in values {
        match *key {
            "IUSE" => {
                metadata.iuse = value
                    .split_whitespace()
                    .map(|flag| flag.trim_start_matches(['+', '-']).to_string())
                    .collect();
            }
            "USE" => {
                metadata.use_enabled = value
                    .split_whitespace()
                    .filter(|flag| !flag.starts_with('-'))
                    .map(str::to_string)
                    .collect();
            }
            "SLOT" => {
                let mut split = value.splitn(2, '/');
                metadata.slot = split.next().map(str::to_string);
                metadata.sub_slot = split.next().map(str::to_string);
            }
            "KEYWORDS" => {
                metadata.keywords = value.split_whitespace().map(str::to_string).collect();
            }
            "EAPI" => metadata.eapi = Some((*value).to_string()),
            key => {
                metadata.deps.insert(key.to_string(), (*value).to_string());
            }
        }
    }
    metadata
}

fn binary(cpv: &str, values: &[(&str, &str)]) -> BinaryPackageCandidate {
    BinaryPackageCandidate::new(cpv, metadata(values))
}

fn binary_policy(
    mode: BinarySelectionMode,
    candidates: Vec<BinaryPackageCandidate>,
) -> BinarySelectionPolicy {
    BinarySelectionPolicy::new(mode, candidates)
}

fn source_cpvs(outcome: &diverge::depgraph::CandidateResolveOutcome) -> Vec<&str> {
    outcome
        .mergelist
        .iter()
        .filter(|item| item.source == ResolvedPackageSource::Source)
        .map(|item| item.cpv.as_str())
        .collect()
}

#[test]
fn profile_build_id_selects_the_matching_usable_binary_instance() {
    let available = db(&[
        ("app-misc/A-1", metadata(&[("RDEPEND", "dev-libs/B[foo]")])),
        ("dev-libs/B-1", metadata(&[("IUSE", "foo")])),
    ]);
    let binaries = vec![
        binary(
            "app-misc/A-1",
            &[
                ("BUILD_ID", "1"),
                ("BUILD_TIME", "1"),
                ("RDEPEND", "dev-libs/B[foo]"),
            ],
        ),
        binary(
            "app-misc/A-1",
            &[
                ("BUILD_ID", "2"),
                ("BUILD_TIME", "2"),
                ("RDEPEND", "dev-libs/B[foo]"),
            ],
        ),
        binary(
            "dev-libs/B-1",
            &[("BUILD_ID", "1"), ("BUILD_TIME", "1"), ("IUSE", "foo")],
        ),
        binary(
            "dev-libs/B-1",
            &[
                ("BUILD_ID", "2"),
                ("BUILD_TIME", "2"),
                ("IUSE", "foo"),
                ("USE", "foo"),
            ],
        ),
        binary(
            "dev-libs/B-1",
            &[("BUILD_ID", "3"), ("BUILD_TIME", "3"), ("IUSE", "foo")],
        ),
    ];
    let params = ResolveParams::default()
        .with_use(["foo"])
        .with_emptytree(true)
        .with_binary_policy(binary_policy(BinarySelectionMode::Only, binaries));

    let outcome = Resolver::new(&available, &PackageDb::new(), params)
        .resolve_candidates(&["=app-misc/A-1-2"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist.len(), 2);
    assert_eq!(outcome.mergelist[0].cpv, "dev-libs/B-1");
    assert_eq!(outcome.mergelist[0].source.build_id(), Some(2));
    assert_eq!(outcome.mergelist[1].cpv, "app-misc/A-1");
    assert_eq!(outcome.mergelist[1].source.build_id(), Some(2));
}

#[test]
fn rebuilt_binaries_choose_the_newest_build_after_the_timestamp_floor() {
    let installed = db(&[(
        "app-misc/A-1",
        metadata(&[("BUILD_ID", "1"), ("BUILD_TIME", "10")]),
    )]);
    let binaries = vec![
        binary("app-misc/A-1", &[("BUILD_ID", "2"), ("BUILD_TIME", "20")]),
        binary("app-misc/A-1", &[("BUILD_ID", "3"), ("BUILD_TIME", "30")]),
    ];
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_rebuilt_binaries(Some(25))
        .with_binary_policy(binary_policy(BinarySelectionMode::Only, binaries));

    let outcome =
        Resolver::new(&PackageDb::new(), &installed, params).resolve_candidates(&["app-misc/A"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist.len(), 1);
    assert_eq!(outcome.mergelist[0].source.build_id(), Some(3));
}

#[test]
fn automatic_ebuild_visibility_prefers_a_visible_binary_but_exact_atoms_can_fallback() {
    let available = db(&[("app-misc/foo-1", pkg(&[])), ("app-misc/foo-2", pkg(&[]))]);
    let binaries = vec![
        binary("app-misc/foo-1", &[]),
        binary("app-misc/foo-2", &[]),
        binary("app-misc/foo-3", &[]),
    ];
    let policy = binary_policy(BinarySelectionMode::Prefer, binaries.clone());

    let generic = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default().with_binary_policy(policy),
    )
    .resolve_candidates(&["app-misc/foo"]);
    assert_eq!(generic.mergelist[0].cpv, "app-misc/foo-2");
    assert!(generic.mergelist[0].source.is_binary());

    let exact = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default()
            .with_binary_policy(binary_policy(BinarySelectionMode::Prefer, binaries.clone())),
    )
    .resolve_candidates(&["=app-misc/foo-3"]);
    assert!(exact.is_success(), "{:?}", exact.error);
    assert_eq!(exact.mergelist[0].cpv, "app-misc/foo-3");

    let enforced = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default().with_binary_policy(
            binary_policy(BinarySelectionMode::Only, binaries)
                .with_ebuild_visibility(EbuildVisibility::Enforce),
        ),
    )
    .resolve_candidates(&["=app-misc/foo-3"]);
    assert!(matches!(
        enforced.error,
        Some(ResolveFailure::Unsatisfied(_))
    ));
}

#[test]
fn stale_binary_slot_binding_falls_back_to_source_instead_of_downgrading() {
    let available = db(&[
        ("dev-libs/libxml2-2.13.9", pkg_slot("2", &[])),
        ("dev-libs/libxml2-2.14.6", pkg_slot("2/16", &[])),
        (
            "dev-libs/libxslt-1.1.43-r1",
            pkg(&[("RDEPEND", ">=dev-libs/libxml2-2.13:2=")]),
        ),
    ]);
    let installed = db(&[
        ("dev-libs/libxml2-2.14.6", pkg_slot("2/16", &[])),
        (
            "dev-libs/libxslt-1.1.43-r1",
            pkg(&[("RDEPEND", ">=dev-libs/libxml2-2.13:2/16=")]),
        ),
    ]);
    let stale = binary(
        "dev-libs/libxslt-1.1.43-r1",
        &[("RDEPEND", ">=dev-libs/libxml2-2.13:2/2=")],
    );
    let params = ResolveParams::default()
        .with_binary_policy(binary_policy(BinarySelectionMode::Prefer, vec![stale]));

    let outcome =
        Resolver::new(&available, &installed, params).resolve_candidates(&["dev-libs/libxslt"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(source_cpvs(&outcome), ["dev-libs/libxslt-1.1.43-r1"]);
    assert!(
        !outcome
            .mergelist
            .iter()
            .any(|item| item.cpv == "dev-libs/libxml2-2.13.9")
    );
}

#[test]
fn usepkg_filters_apply_to_targets_and_dependencies() {
    let available = db(&[
        ("app-misc/foo-1", pkg(&[("RDEPEND", "app-misc/bar")])),
        ("app-misc/bar-1", pkg(&[("RDEPEND", "app-misc/baz")])),
        ("app-misc/baz-1", pkg(&[])),
    ]);
    let binaries = available
        .iter()
        .map(|(cpv, metadata)| BinaryPackageCandidate::new(cpv, metadata.clone()))
        .collect();
    let policy = binary_policy(BinarySelectionMode::Prefer, binaries)
        .with_include(["foo bar"])
        .with_exclude(["bar"]);

    let outcome = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default().with_binary_policy(policy),
    )
    .resolve_candidates(&["app-misc/foo"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist[0].source, ResolvedPackageSource::Source);
    assert!(outcome.mergelist[1].source.is_binary());
    assert!(outcome.mergelist[2].source.is_binary());
}

#[test]
fn buildpkg_proactive_rebuilds_only_when_no_compatible_cached_binary_exists() {
    let available = db(&[
        ("dev-libs/missing-1", pkg(&[])),
        ("dev-libs/cached-1", pkg(&[])),
        ("dev-libs/use-1", metadata(&[("IUSE", "static")])),
        ("dev-libs/keyword-1", pkg(&[])),
    ]);
    let installed = available.clone();
    let binaries = vec![
        binary("dev-libs/cached-1", &[]),
        binary("dev-libs/use-1", &[("IUSE", "static")]),
        binary("dev-libs/keyword-1", &[("KEYWORDS", "~x86")]),
    ];
    let policy = binary_policy(BinarySelectionMode::Disabled, binaries)
        .with_buildpkg_proactive(true)
        .with_respect_use(true);
    let params = ResolveParams::default()
        .with_update(true)
        .with_use(["static"])
        .with_binary_policy(policy);

    let missing = Resolver::new(&available, &installed, params.clone())
        .resolve_candidates(&["dev-libs/missing"]);
    let cached = Resolver::new(&available, &installed, params.clone())
        .resolve_candidates(&["dev-libs/cached"]);
    let use_mismatch =
        Resolver::new(&available, &installed, params.clone()).resolve_candidates(&["dev-libs/use"]);
    let keyword_mismatch =
        Resolver::new(&available, &installed, params).resolve_candidates(&["dev-libs/keyword"]);

    assert_eq!(source_cpvs(&missing), ["dev-libs/missing-1"]);
    assert!(cached.mergelist.is_empty());
    assert_eq!(source_cpvs(&use_mismatch), ["dev-libs/use-1"]);
    assert_eq!(source_cpvs(&keyword_mismatch), ["dev-libs/keyword-1"]);
}

#[test]
fn changed_deps_rebuilds_installed_packages_and_rejects_stale_preferred_binaries() {
    let available = db(&[
        ("app-misc/A-0", pkg(&[("RDEPEND", "app-misc/B")])),
        ("app-misc/B-0", pkg(&[])),
    ]);
    let installed = db(&[("app-misc/A-0", pkg(&[]))]);
    let stale = binary("app-misc/A-0", &[]);
    let policy = binary_policy(BinarySelectionMode::Prefer, vec![stale])
        .with_changed_deps(BinaryChangedDeps::Enforce);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_changed_deps(true)
        .with_binary_policy(policy);

    let outcome = Resolver::new(&available, &installed, params).resolve_candidates(&["app-misc/A"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.outcome.mergelist, ["app-misc/B-0", "app-misc/A-0"]);
    assert_eq!(source_cpvs(&outcome), ["app-misc/B-0", "app-misc/A-0"]);

    let malformed = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default().with_binary_policy(binary_policy(
            BinarySelectionMode::Prefer,
            vec![binary("app-misc/A-0", &[("RDEPEND", "(")])],
        )),
    )
    .resolve_candidates(&["app-misc/A"]);
    assert_eq!(source_cpvs(&malformed), ["app-misc/B-0", "app-misc/A-0"]);
}

#[test]
fn usepkgonly_can_keep_a_stale_binary_when_changed_deps_are_ignored() {
    let available = db(&[("app-misc/A-0", pkg(&[("RDEPEND", "app-misc/B")]))]);
    let installed = db(&[("app-misc/A-0", pkg(&[]))]);
    let policy = binary_policy(BinarySelectionMode::Only, vec![binary("app-misc/A-0", &[])])
        .with_changed_deps(BinaryChangedDeps::Ignore);
    let params = ResolveParams::default()
        .with_changed_deps(true)
        .with_binary_policy(policy);

    let outcome = Resolver::new(&available, &installed, params).resolve_candidates(&["app-misc/A"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist.len(), 1);
    assert!(outcome.mergelist[0].source.is_binary());
}

#[test]
fn dynamic_deps_can_pull_new_dependencies_without_reinstalling_the_parent() {
    let available = db(&[
        ("app-misc/A-0", pkg(&[("RDEPEND", "app-misc/B")])),
        ("app-misc/B-0", pkg(&[])),
    ]);
    let installed = db(&[("app-misc/A-0", pkg(&[]))]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_dynamic_deps(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["app-misc/A"]);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/B-0"]);
}

#[test]
fn emptytree_does_not_use_installed_use_or_masked_packages_to_hide_failure() {
    let available = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B[foo]")])),
        ("dev-libs/B-1", metadata(&[("IUSE", "foo")])),
        ("dev-libs/X-1", pkg(&[("RDEPEND", "dev-libs/Y")])),
        ("dev-libs/Y-1", pkg(&[])),
    ]);
    let installed = db(&[
        ("dev-libs/A-1", pkg(&[("RDEPEND", "dev-libs/B[foo]")])),
        ("dev-libs/B-1", metadata(&[("IUSE", "foo"), ("USE", "foo")])),
        ("dev-libs/X-1", pkg(&[("RDEPEND", "dev-libs/Y")])),
        ("dev-libs/Y-1", pkg(&[])),
    ]);

    let use_failure = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_emptytree(true),
    )
    .resolve(&["dev-libs/A"]);
    let mask_failure = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_emptytree(true)
            .with_masks(["dev-libs/Y"]),
    )
    .resolve(&["dev-libs/X"]);

    assert!(matches!(
        use_failure.error,
        Some(ResolveFailure::Unsatisfied(_))
    ));
    assert!(matches!(
        mask_failure.error,
        Some(ResolveFailure::Unsatisfied(_))
    ));
}

#[test]
fn installed_build_cycle_is_broken_without_losing_slot_rebuild_order() {
    let available = db(&[
        (
            "dev-lang/perl-5.36.0-r2",
            pkg_slot(
                "0/5.36",
                &[("DEPEND", "sys-libs/zlib"), ("RDEPEND", "sys-libs/zlib")],
            ),
        ),
        (
            "dev-perl/Locale-gettext-1.70.0-r1",
            pkg(&[("DEPEND", "dev-lang/perl"), ("RDEPEND", "dev-lang/perl:=")]),
        ),
        (
            "sys-apps/help2man-1.49.3",
            pkg(&[("DEPEND", "dev-lang/perl dev-perl/Locale-gettext")]),
        ),
        (
            "sys-devel/automake-1.16.5",
            pkg(&[("DEPEND", "dev-lang/perl")]),
        ),
        (
            "sys-libs/zlib-1.2.13-r1",
            pkg(&[("DEPEND", "sys-devel/automake")]),
        ),
    ]);
    let installed = db(&[
        ("dev-lang/perl-5.34.0-r3", pkg_slot("0/5.34", &[])),
        (
            "dev-perl/Locale-gettext-1.70.0-r1",
            pkg(&[("RDEPEND", "dev-lang/perl:0/5.34=")]),
        ),
        ("sys-devel/automake-1.16.4", pkg(&[])),
    ]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_dynamic_deps(true);

    // Without an installed zlib, perl's build-time dependency on it is
    // unsatisfied, so the cycle is broken at automake (checked against
    // emerge with local_check).
    let outcome = Resolver::new(&available, &installed, params).resolve(&["sys-apps/help2man"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    let position = |cpv: &str| {
        outcome
            .mergelist
            .iter()
            .position(|item| item == cpv)
            .unwrap()
    };
    assert!(position("sys-devel/automake-1.16.5") < position("sys-libs/zlib-1.2.13-r1"));
    assert!(position("sys-libs/zlib-1.2.13-r1") < position("dev-lang/perl-5.36.0-r2"));
    assert!(position("dev-lang/perl-5.36.0-r2") < position("dev-perl/Locale-gettext-1.70.0-r1"));
}

#[test]
fn installed_build_cycle_with_every_build_dependency_installed_merges_as_one_group() {
    // With zlib installed, every edge of the perl -> zlib -> automake -> perl
    // cycle is a satisfied build-time dependency. _serialize_tasks then
    // gathers the cycle as one group (gather_deps) and merges it, starting
    // with perl, before the Locale-gettext rebuild (checked against emerge
    // with local_check).
    let available = db(&[
        (
            "dev-lang/perl-5.36.0-r2",
            pkg_slot(
                "0/5.36",
                &[("DEPEND", "sys-libs/zlib"), ("RDEPEND", "sys-libs/zlib")],
            ),
        ),
        (
            "dev-perl/Locale-gettext-1.70.0-r1",
            pkg(&[("DEPEND", "dev-lang/perl"), ("RDEPEND", "dev-lang/perl:=")]),
        ),
        (
            "sys-apps/help2man-1.49.3",
            pkg(&[("DEPEND", "dev-lang/perl dev-perl/Locale-gettext")]),
        ),
        (
            "sys-devel/automake-1.16.5",
            pkg(&[("DEPEND", "dev-lang/perl")]),
        ),
        (
            "sys-libs/zlib-1.2.13-r1",
            pkg(&[("DEPEND", "sys-devel/automake")]),
        ),
    ]);
    let installed = db(&[
        ("dev-lang/perl-5.34.0-r3", pkg_slot("0/5.34", &[])),
        (
            "dev-perl/Locale-gettext-1.70.0-r1",
            pkg(&[("RDEPEND", "dev-lang/perl:0/5.34=")]),
        ),
        ("sys-devel/automake-1.16.4", pkg(&[])),
        ("sys-libs/zlib-1.2.11-r4", pkg(&[])),
    ]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_dynamic_deps(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["sys-apps/help2man"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-lang/perl-5.36.0-r2",
            "sys-devel/automake-1.16.5",
            "sys-libs/zlib-1.2.13-r1",
            "dev-perl/Locale-gettext-1.70.0-r1",
            "sys-apps/help2man-1.49.3",
        ]
    );
}

#[test]
fn rebuild_if_unbuilt_rebuilds_direct_buildtime_consumers_with_filters() {
    let available = db(&[
        ("sys-libs/x-1", pkg(&[])),
        ("sys-libs/x-2", pkg(&[])),
        ("sys-apps/a-2", pkg(&[("DEPEND", "sys-libs/x")])),
        ("sys-apps/b-2", pkg(&[("RDEPEND", "sys-libs/x")])),
        ("sys-apps/c-2", pkg(&[("DEPEND", "sys-libs/x")])),
    ]);
    let installed = db(&[
        ("sys-libs/x-1", pkg(&[])),
        ("sys-apps/a-1", pkg(&[("DEPEND", "sys-libs/x")])),
        ("sys-apps/b-1", pkg(&[("RDEPEND", "sys-libs/x")])),
        ("sys-apps/c-1", pkg(&[("DEPEND", "sys-libs/x")])),
    ]);
    let rebuild = RebuildPolicy::default()
        .with_if_unbuilt(true)
        .with_exclude(["sys-apps/c"]);
    let params = ResolveParams::default().with_rebuild_policy(rebuild);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["sys-libs/x"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, ["sys-libs/x-2", "sys-apps/a-2"]);
}

#[test]
fn rebuild_revision_and_version_controls_distinguish_revision_only_changes() {
    let available = db(&[
        ("sys-libs/x-1", pkg(&[])),
        ("sys-libs/x-1-r1", pkg(&[])),
        ("sys-libs/x-2", pkg(&[])),
        ("sys-apps/a-1", pkg(&[("DEPEND", "sys-libs/x")])),
    ]);
    let installed = db(&[
        ("sys-libs/x-1", pkg(&[])),
        ("sys-apps/a-1", pkg(&[("DEPEND", "sys-libs/x")])),
    ]);

    let revision = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_rebuild_policy(RebuildPolicy::default().with_if_new_revision(true)),
    )
    .resolve(&["=sys-libs/x-1-r1"]);
    let version = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_rebuild_policy(RebuildPolicy::default().with_if_new_version(true)),
    )
    .resolve(&["=sys-libs/x-1-r1"]);

    assert_eq!(revision.mergelist, ["sys-libs/x-1-r1", "sys-apps/a-1"]);
    assert_eq!(version.mergelist, ["sys-libs/x-1-r1"]);
}

#[test]
fn rebuild_new_slot_control_rebuilds_a_buildtime_consumer() {
    let available = db(&[
        ("sys-libs/x-2", pkg_slot("2", &[])),
        ("sys-apps/a-1", pkg(&[("DEPEND", "sys-libs/x")])),
    ]);
    let installed = db(&[
        ("sys-libs/x-1", pkg_slot("1", &[])),
        ("sys-apps/a-1", pkg(&[("DEPEND", "sys-libs/x")])),
    ]);
    let params = ResolveParams::default()
        .with_rebuild_policy(RebuildPolicy::default().with_if_new_slot(true));

    let outcome = Resolver::new(&available, &installed, params).resolve(&["sys-libs/x"]);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["sys-libs/x-2", "sys-apps/a-1"]);
}

#[test]
fn slot_operator_rebuild_keeps_ghostscript_before_libspectre() {
    let available = db(&[
        ("app-text/ghostscript-gpl-10.01.2", pkg_slot("0/10.01", &[])),
        (
            "app-text/libspectre-0.2.12",
            pkg(&[("DEPEND", ">=app-text/ghostscript-gpl-9.53.0:=")]),
        ),
        (
            "x11-libs/goffice-0.10.55",
            pkg(&[("RDEPEND", ">=app-text/libspectre-0.2.6:=")]),
        ),
    ]);
    let installed = db(&[
        ("app-text/ghostscript-gpl-10.01.1", pkg_slot("0", &[])),
        (
            "app-text/libspectre-0.2.11",
            pkg(&[("RDEPEND", ">=app-text/ghostscript-gpl-9.53.0:0/0=")]),
        ),
        (
            "x11-libs/goffice-0.10.55",
            pkg(&[("RDEPEND", ">=app-text/libspectre-0.2.6:0/0=")]),
        ),
    ]);
    let params = ResolveParams::default()
        .with_update(true)
        .with_deep(true)
        .with_dynamic_deps(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["x11-libs/goffice"]);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    let ghostscript = outcome
        .mergelist
        .iter()
        .position(|item| item == "app-text/ghostscript-gpl-10.01.2")
        .unwrap();
    let libspectre = outcome
        .mergelist
        .iter()
        .position(|item| item == "app-text/libspectre-0.2.12")
        .unwrap();
    assert!(ghostscript < libspectre);
}
