//! SONAME and same-CPV sub-slot resolver parity.
//!
//! Representative cases from:
//! - `resolver/soname/test_autounmask.py`
//! - `resolver/soname/test_depclean.py`
//! - `resolver/soname/test_downgrade.py`
//! - `resolver/soname/test_or_choices.py`
//! - `resolver/soname/test_reinstall.py`
//! - `resolver/soname/test_skip_update.py`
//! - `resolver/soname/test_slot_conflict_reinstall.py`
//! - `resolver/soname/test_slot_conflict_update.py`
//! - `resolver/soname/test_unsatisfied.py`
//! - `resolver/test_complete_if_new_subslot_without_revbump.py`

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{ResolveFailure, ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg, pkg_slot, playground_resolve};

fn soname_params() -> ResolveParams {
    ResolveParams::default().with_soname_deps(true)
}

fn unstable(mut metadata: PackageMetadata) -> PackageMetadata {
    metadata.keywords = vec!["~x86".to_string()];
    metadata
}

#[test]
// Upstream: research/portage/lib/portage/tests/resolver/soname/test_autounmask.py
// SonameAutoUnmaskTestCase::testSonameAutoUnmask.
fn provider_upgrade_reports_the_masked_reverse_rebuild_for_autounmask() {
    let available = db(&[
        (
            "dev-libs/icu-49",
            pkg(&[("PROVIDES", "x86_32: libicu.so.49")]),
        ),
        (
            "dev-libs/icu-4.8",
            pkg(&[("PROVIDES", "x86_32: libicu.so.48")]),
        ),
        (
            "dev-libs/libxml2-2.7.8",
            unstable(pkg(&[
                ("RDEPEND", "dev-libs/icu"),
                ("REQUIRES", "x86_32: libicu.so.49"),
            ])),
        ),
    ]);
    let installed = db(&[
        (
            "dev-libs/icu-4.8",
            pkg(&[("PROVIDES", "x86_32: libicu.so.48")]),
        ),
        (
            "dev-libs/libxml2-2.7.8",
            pkg(&[
                ("RDEPEND", "dev-libs/icu"),
                ("REQUIRES", "x86_32: libicu.so.48"),
            ]),
        ),
    ]);

    let outcome = Resolver::new(
        &available,
        &installed,
        soname_params().with_autounmask(true),
    )
    .resolve(&["dev-libs/icu"]);

    assert_eq!(outcome.error, Some(ResolveFailure::AutounmaskRequired));
    assert_eq!(outcome.unstable_keywords, ["dev-libs/libxml2-2.7.8"]);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/icu-49", "dev-libs/libxml2-2.7.8"]
    );

    let ignored = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_autounmask(true),
    )
    .resolve(&["dev-libs/icu"]);
    assert_eq!(ignored.error, None);
    assert_eq!(ignored.unstable_keywords, Vec::<String>::new());
    assert_eq!(ignored.mergelist, ["dev-libs/icu-49"]);

    // The upstream @world case passes no --autounmask, so
    // create_depgraph_params never adds the allow_unstable_keywords
    // autounmask level (the session's autounmask_keep_keywords). With that
    // level on, the first run would select the ~x86 libxml2 rebuild, record
    // it in _needed_unstable_keywords and stop backtracking
    // (need_config_change) instead of skipping the icu update.
    let world_update = Resolver::new(
        &available,
        &installed,
        soname_params()
            .with_autounmask(true)
            .with_autounmask_keep_keywords(true)
            .with_update(true)
            .with_deep(true),
    )
    .resolve(&["dev-libs/libxml2"]);
    assert_eq!(world_update.error, None);
    assert!(world_update.mergelist.is_empty());
}

#[test]
// Upstream: research/portage/lib/portage/tests/resolver/soname/test_depclean.py
// SonameDepcleanTestCase::testSonameDepclean.
fn depclean_keeps_soname_only_providers_when_enabled() {
    let installed = db(&[
        (
            "app-misc/A-1",
            pkg(&[
                ("RDEPEND", "dev-libs/B"),
                ("REQUIRES", "x86_32: libB.so.1 libc.so.6"),
            ]),
        ),
        ("dev-libs/B-1", pkg(&[("PROVIDES", "x86_32: libB.so.1")])),
        (
            "sys-libs/glibc-2.19-r1",
            pkg(&[("PROVIDES", "x86_32: libc.so.6")]),
        ),
    ]);

    assert!(
        Resolver::new(&PackageDb::new(), &installed, soname_params())
            .depclean(&["app-misc/A"])
            .is_empty()
    );
    assert_eq!(
        Resolver::new(&PackageDb::new(), &installed, ResolveParams::default())
            .depclean(&["app-misc/A"]),
        ["sys-libs/glibc-2.19-r1"]
    );
}

#[test]
// Upstream: research/portage/lib/portage/tests/resolver/soname/test_downgrade.py
// SonameDowngradeTestCase::testSingleSlot.
fn provider_downgrade_rebuilds_its_installed_consumer() {
    let available = db(&[
        (
            "dev-libs/icu-49",
            pkg(&[("PROVIDES", "x86_32: libicu.so.49")]),
        ),
        (
            "dev-libs/icu-4.8",
            pkg(&[("PROVIDES", "x86_32: libicu.so.48")]),
        ),
        (
            "dev-libs/libxml2-2.7.8",
            pkg(&[
                ("RDEPEND", "dev-libs/icu"),
                ("REQUIRES", "x86_32: libicu.so.48"),
            ]),
        ),
    ]);
    let installed = db(&[
        (
            "dev-libs/icu-49",
            pkg(&[("PROVIDES", "x86_32: libicu.so.49")]),
        ),
        (
            "dev-libs/libxml2-2.7.8",
            pkg(&[
                ("RDEPEND", "dev-libs/icu"),
                ("REQUIRES", "x86_32: libicu.so.49"),
            ]),
        ),
    ]);

    let outcome = Resolver::new(
        &available,
        &installed,
        soname_params().with_masks([">=dev-libs/icu-49"]),
    )
    .resolve(&["dev-libs/icu"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/icu-4.8", "dev-libs/libxml2-2.7.8"]
    );

    let ignored = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_masks([">=dev-libs/icu-49"]),
    )
    .resolve(&["dev-libs/icu"]);
    assert_eq!(ignored.error, None);
    assert_eq!(ignored.mergelist, ["dev-libs/icu-4.8"]);
}

#[test]
// Upstream: research/portage/lib/portage/tests/resolver/soname/test_or_choices.py
// SonameOrChoicesTestCase::testSonameConflictMissedUpdate.
fn provider_upgrade_reconsiders_an_installed_or_branch() {
    let available = db(&[
        (
            "dev-lang/ocaml-4.02.1",
            pkg(&[("PROVIDES", "x86_32: libocaml-4.02.1.so")]),
        ),
        (
            "dev-lang/ocaml-4.01.0",
            pkg(&[("PROVIDES", "x86_32: libocaml-4.01.0.so")]),
        ),
        (
            "dev-ml/lablgl-1.05",
            pkg(&[
                (
                    "RDEPEND",
                    ">=dev-lang/ocaml-3.10.2 || ( dev-ml/labltk <dev-lang/ocaml-4.02 )",
                ),
                ("REQUIRES", "x86_32: libocaml-4.02.1.so"),
            ]),
        ),
        (
            "dev-ml/labltk-8.06.0",
            pkg(&[("RDEPEND", ">=dev-lang/ocaml-4.02")]),
        ),
    ]);
    let installed = db(&[
        (
            "dev-lang/ocaml-4.01.0",
            pkg(&[("PROVIDES", "x86_32: libocaml-4.01.0.so")]),
        ),
        (
            "dev-ml/lablgl-1.05",
            pkg(&[
                (
                    "RDEPEND",
                    ">=dev-lang/ocaml-3.10.2 || ( dev-ml/labltk <dev-lang/ocaml-4.02 )",
                ),
                ("REQUIRES", "x86_32: libocaml-4.01.0.so"),
            ]),
        ),
    ]);

    let outcome = Resolver::new(
        &available,
        &installed,
        soname_params().with_update(true).with_deep(true),
    )
    .resolve(&["dev-lang/ocaml"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-lang/ocaml-4.02.1",
            "dev-ml/labltk-8.06.0",
            "dev-ml/lablgl-1.05",
        ]
    );
}

#[test]
// Upstream: research/portage/lib/portage/tests/resolver/soname/test_reinstall.py
// SonameReinstallTestCase::testSonameReinstall.
fn provider_upgrade_reinstalls_reverse_consumer() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "dev-libs/B"), ("REQUIRES", "x86_32: libB.so.2")]),
        ),
        ("dev-libs/B-2", pkg(&[("PROVIDES", "x86_32: libB.so.2")])),
        ("dev-libs/B-1", pkg(&[("PROVIDES", "x86_32: libB.so.1")])),
    ]);
    let installed = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "dev-libs/B"), ("REQUIRES", "x86_32: libB.so.1")]),
        ),
        ("dev-libs/B-1", pkg(&[("PROVIDES", "x86_32: libB.so.1")])),
    ]);

    let outcome = Resolver::new(&available, &installed, soname_params()).resolve(&["dev-libs/B"]);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["dev-libs/B-2", "app-misc/A-1"]);

    let ignored =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["dev-libs/B"]);
    assert_eq!(ignored.error, None);
    assert_eq!(ignored.mergelist, ["dev-libs/B-2"]);
}

#[test]
// Upstream: research/portage/lib/portage/tests/resolver/soname/test_skip_update.py
// SonameSkipUpdateTestCase::testSonameSkipUpdate.
fn incompatible_reverse_rebuild_skips_the_provider_update() {
    let available = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "dev-libs/B"), ("REQUIRES", "x86_32: libB.so.1")]),
        ),
        ("dev-libs/B-2", pkg(&[("PROVIDES", "x86_32: libB.so.2")])),
        ("dev-libs/B-1", pkg(&[("PROVIDES", "x86_32: libB.so.1")])),
    ]);
    let installed = db(&[
        (
            "app-misc/A-1",
            pkg(&[("RDEPEND", "dev-libs/B"), ("REQUIRES", "x86_32: libB.so.1")]),
        ),
        ("dev-libs/B-1", pkg(&[("PROVIDES", "x86_32: libB.so.1")])),
    ]);

    let outcome = Resolver::new(
        &available,
        &installed,
        soname_params().with_update(true).with_deep(true),
    )
    .resolve(&["app-misc/A"]);

    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty());

    let ignored = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_update(true).with_deep(true),
    )
    .resolve(&["app-misc/A"]);
    assert_eq!(ignored.error, None);
    assert_eq!(ignored.mergelist, ["dev-libs/B-2"]);
}

#[test]
// Upstream:
// research/portage/lib/portage/tests/resolver/soname/test_slot_conflict_reinstall.py
// SonameSlotConflictReinstallTestCase::testSonameSlotConflictReinstall.
fn one_soname_slot_conflict_does_not_trigger_its_rebuild() {
    let available = db(&[
        ("app-misc/A-1", pkg(&[("PROVIDES", "x86_32: libA-1.so")])),
        ("app-misc/A-2", pkg(&[("PROVIDES", "x86_32: libA-2.so")])),
        (
            "app-misc/B-0",
            pkg(&[("RDEPEND", "app-misc/A"), ("REQUIRES", "x86_32: libA-2.so")]),
        ),
        ("app-misc/C-0", pkg(&[("RDEPEND", "<app-misc/A-2")])),
        ("app-misc/D-1", pkg(&[("PROVIDES", "x86_32: libD-1.so")])),
        ("app-misc/D-2", pkg(&[("PROVIDES", "x86_32: libD-2.so")])),
        (
            "app-misc/E-0",
            pkg(&[("RDEPEND", "app-misc/D"), ("REQUIRES", "x86_32: libD-2.so")]),
        ),
    ]);
    let installed = db(&[
        ("app-misc/A-1", pkg(&[("PROVIDES", "x86_32: libA-1.so")])),
        (
            "app-misc/B-0",
            pkg(&[("RDEPEND", "app-misc/A"), ("REQUIRES", "x86_32: libA-1.so")]),
        ),
        ("app-misc/C-0", pkg(&[("RDEPEND", "<app-misc/A-2")])),
        ("app-misc/D-1", pkg(&[("PROVIDES", "x86_32: libD-1.so")])),
        (
            "app-misc/E-0",
            pkg(&[("RDEPEND", "app-misc/D"), ("REQUIRES", "x86_32: libD-1.so")]),
        ),
    ]);

    let outcome = Resolver::new(
        &available,
        &installed,
        soname_params().with_update(true).with_deep(true),
    )
    .resolve(&["app-misc/B", "app-misc/C", "app-misc/E"]);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/D-2", "app-misc/E-0"]);
}

#[test]
// Upstream: research/portage/lib/portage/tests/resolver/soname/test_slot_conflict_update.py
// SonameSlotConflictUpdateTestCase::testSonameSlotConflictUpdate.
fn soname_update_rebuilds_consumer_after_provider_dependencies() {
    let available = db(&[
        (
            "dev-cpp/libcmis-0.3.1",
            pkg(&[
                ("RDEPEND", "dev-libs/boost"),
                ("REQUIRES", "x86_32: libboost-1.53.so"),
            ]),
        ),
        (
            "app-text/podofo-0.9.2",
            pkg(&[("RDEPEND", "dev-util/boost-build")]),
        ),
        (
            "dev-libs/boost-1.53.0",
            pkg(&[
                ("PROVIDES", "x86_32: libboost-1.53.so"),
                ("RDEPEND", "=dev-util/boost-build-1.53.0"),
            ]),
        ),
        (
            "dev-libs/boost-1.52.0",
            pkg(&[
                ("PROVIDES", "x86_32: libboost-1.52.so"),
                ("RDEPEND", "=dev-util/boost-build-1.52.0"),
            ]),
        ),
        ("dev-util/boost-build-1.53.0", pkg(&[])),
        ("dev-util/boost-build-1.52.0", pkg(&[])),
    ]);
    let installed = db(&[
        (
            "dev-cpp/libcmis-0.3.1",
            pkg(&[
                ("RDEPEND", "dev-libs/boost"),
                ("REQUIRES", "x86_32: libboost-1.52.so"),
            ]),
        ),
        (
            "app-text/podofo-0.9.2",
            pkg(&[("RDEPEND", "dev-util/boost-build")]),
        ),
        (
            "dev-libs/boost-1.52.0",
            pkg(&[
                ("PROVIDES", "x86_32: libboost-1.52.so"),
                ("RDEPEND", "=dev-util/boost-build-1.52.0"),
            ]),
        ),
        ("dev-util/boost-build-1.52.0", pkg(&[])),
    ]);

    let targets = ["dev-cpp/libcmis", "dev-libs/boost", "app-text/podofo"];
    let outcome = Resolver::new(
        &available,
        &installed,
        soname_params().with_update(true).with_deep(true),
    )
    .resolve(&targets);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-util/boost-build-1.53.0",
            "dev-libs/boost-1.53.0",
            "dev-cpp/libcmis-0.3.1",
        ]
    );

    let ignored = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_update(true).with_deep(true),
    )
    .resolve(&targets);
    assert_eq!(ignored.error, None);
    assert_eq!(
        ignored.mergelist,
        ["dev-util/boost-build-1.53.0", "dev-libs/boost-1.53.0"]
    );
}

#[test]
// Upstream: research/portage/lib/portage/tests/resolver/soname/test_unsatisfied.py
// SonameUnsatisfiedTestCase::testSonameUnsatisfied.
fn initially_unsatisfied_soname_does_not_force_an_unrelated_rebuild() {
    let available = db(&[
        ("app-misc/A-2", pkg(&[("PROVIDES", "x86_32: libA.so.2")])),
        (
            "app-misc/B-0",
            pkg(&[("RDEPEND", "app-misc/A"), ("REQUIRES", "x86_32: libA.so.2")]),
        ),
    ]);
    let installed = db(&[
        ("app-misc/A-2", pkg(&[("PROVIDES", "x86_32: libA.so.2")])),
        (
            "app-misc/B-0",
            pkg(&[("RDEPEND", "app-misc/A"), ("REQUIRES", "x86_32: libA.so.1")]),
        ),
    ]);

    let world_update = Resolver::new(
        &available,
        &installed,
        soname_params().with_update(true).with_deep(true),
    )
    .resolve(&["app-misc/B"]);
    assert_eq!(world_update.error, None);
    assert_eq!(world_update.mergelist, ["app-misc/B-0"]);

    let outcome = Resolver::new(&available, &installed, soname_params()).resolve(&["app-misc/A"]);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/A-2"]);
}

#[test]
// Upstream:
// research/portage/lib/portage/tests/resolver/test_complete_if_new_subslot_without_revbump.py
// CompeteIfNewSubSlotWithoutRevBumpTestCase::testCompeteIfNewSubSlotWithoutRevBump.
fn same_cpv_new_subslot_rebuilds_but_unchanged_subslot_does_not() {
    // test_complete_if_new_subslot_without_revbump.py's world.
    let available = db(&[
        ("media-libs/libpng-1.5.14", pkg_slot("0", &[])),
        (
            "x11-libs/gdk-pixbuf-2.26.5",
            pkg(&[("RDEPEND", ">=media-libs/libpng-1.4:=")]),
        ),
    ]);
    let installed = db(&[
        ("media-libs/libpng-1.5.14", pkg_slot("0/15", &[])),
        (
            "x11-libs/gdk-pixbuf-2.26.5",
            pkg(&[("RDEPEND", ">=media-libs/libpng-1.4:0/15=")]),
        ),
    ]);

    // `emerge media-libs/libpng` with world x11-libs/gdk-pixbuf, through
    // `_backtrack_depgraph` as emerge runs it.
    let changed = playground_resolve(
        available,
        installed.clone(),
        &["x11-libs/gdk-pixbuf"],
        &["media-libs/libpng"],
    );
    assert_eq!(changed.error, None);
    assert_eq!(
        changed.mergelist,
        ["media-libs/libpng-1.5.14", "x11-libs/gdk-pixbuf-2.26.5",]
    );

    let unchanged_available = db(&[
        ("media-libs/libpng-1.5.14", pkg_slot("0/15", &[])),
        (
            "x11-libs/gdk-pixbuf-2.26.5",
            pkg(&[("RDEPEND", ">=media-libs/libpng-1.4:=")]),
        ),
    ]);
    let unchanged = playground_resolve(
        unchanged_available,
        installed,
        &["x11-libs/gdk-pixbuf"],
        &["media-libs/libpng"],
    );
    assert_eq!(unchanged.error, None);
    assert_eq!(unchanged.mergelist, ["media-libs/libpng-1.5.14"]);
}
