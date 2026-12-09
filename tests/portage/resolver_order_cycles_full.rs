//! Resolver ordering and cycle ports from:
//! - `research/portage/lib/portage/tests/resolver/test_alternatives_gzip.py`
//! - `research/portage/lib/portage/tests/resolver/test_bootstrap_deps.py`
//! - `research/portage/lib/portage/tests/resolver/test_cross_dep_priority.py`
//! - `research/portage/lib/portage/tests/resolver/test_disjunctive_depend_order.py`
//! - `research/portage/lib/portage/tests/resolver/test_imagemagick_graphicsmagick.py`
//! - `research/portage/lib/portage/tests/resolver/test_installkernel.py`
//! - `research/portage/lib/portage/tests/resolver/test_runtime_cycle_merge_order.py`
//! - `research/portage/lib/portage/tests/resolver/test_tar_merge_order.py`
//! - `research/portage/lib/portage/tests/resolver/test_virtual_cycle.py`

use std::collections::BTreeSet;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{
    BinaryPackageCandidate,
    BinarySelectionMode,
    BinarySelectionPolicy,
    ResolveFailure,
    ResolveParams,
    Resolver,
};

use crate::resolver_fixture::{db, pkg};

fn metadata(fields: &[(&str, &str)]) -> PackageMetadata {
    let mut metadata = pkg(&[]);
    for (key, value) in fields {
        match *key {
            "IUSE" => {
                metadata.iuse = value
                    .split_whitespace()
                    .map(|flag| flag.trim_start_matches(['+', '-']).to_string())
                    .collect();
            }
            "USE" => {
                metadata.use_enabled = value.split_whitespace().map(str::to_string).collect();
            }
            "SLOT" => {
                let mut slot = value.splitn(2, '/');
                metadata.slot = slot.next().map(str::to_string);
                metadata.sub_slot = slot.next().map(str::to_string);
            }
            "EAPI" => metadata.eapi = Some((*value).to_string()),
            key => {
                metadata.deps.insert(key.to_string(), (*value).to_string());
            }
        }
    }
    metadata
}

fn assert_before(mergelist: &[String], first: &str, second: &str) {
    let position = |cpv: &str| mergelist.iter().position(|item| item == cpv).unwrap();
    assert!(
        position(first) < position(second),
        "expected {first} before {second}: {mergelist:?}"
    );
}

#[test]
fn alternatives_gzip_installs_the_runtime_provider_before_switching() {
    let available = db(&[
        (
            "app-alternatives/gzip-1",
            metadata(&[
                ("IUSE", "reference pigz"),
                ("RDEPEND", "pigz? ( app-arch/pigz[-symlink(-)] )"),
            ]),
        ),
        (
            "app-arch/pigz-2.8",
            metadata(&[
                ("DEPEND", "sys-libs/zlib"),
                ("RDEPEND", "sys-libs/zlib"),
                ("PDEPEND", "app-alternatives/gzip"),
            ]),
        ),
        ("sys-libs/zlib-1.3-r1", pkg(&[])),
    ]);

    let outcome = Resolver::new(
        &available,
        &PackageDb::new(),
        ResolveParams::default().with_use(["pigz"]),
    )
    .resolve(&["app-alternatives/gzip", "sys-libs/zlib"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "sys-libs/zlib-1.3-r1",
            "app-arch/pigz-2.8",
            "app-alternatives/gzip-1",
        ]
    );
}

#[test]
fn bootstrap_shortcuts_avoid_the_selected_packages_build_cycle() {
    let installed = db(&[(
        "dev-libs/A-4",
        metadata(&[("SLOT", "4"), ("IUSE", "B C"), ("USE", "C")]),
    )]);
    let cases = [
        "B? ( || ( =dev-libs/B-4 dev-libs/A:4[B] ) ) C? ( dev-libs/A:4[C] )",
        "B? ( || ( dev-libs/A:4[B] =dev-libs/B-4 ) ) C? ( dev-libs/A:4[C] )",
        "B? ( || ( dev-libs/A:4[B] =dev-libs/B-4 ) ) C? ( || ( dev-libs/A:4[C] dev-libs/A:4[C] ) )",
    ];

    for bdepend in cases {
        let available = db(&[
            (
                "dev-libs/A-4",
                metadata(&[
                    ("EAPI", "8"),
                    ("SLOT", "4"),
                    ("IUSE", "B C"),
                    ("BDEPEND", bdepend),
                ]),
            ),
            ("dev-libs/B-4", pkg(&[])),
        ]);
        let outcome = Resolver::new(
            &available,
            &installed,
            ResolveParams::default().with_use(["B", "C"]),
        )
        .resolve(&["dev-libs/A:4", "=dev-libs/B-4"]);

        assert_eq!(outcome.error, None, "{bdepend}");
        assert_eq!(outcome.mergelist, ["dev-libs/B-4", "dev-libs/A-4"]);
    }
}

#[test]
fn installed_cross_dependency_cycles_keep_slot_operator_order() {
    let available = db(&[
        (
            "dev-lang/python-3.11.6",
            metadata(&[
                ("DEPEND", "sys-apps/util-linux:="),
                ("RDEPEND", "sys-apps/util-linux:="),
            ]),
        ),
        (
            "sys-apps/util-linux-2.38.1-r2",
            metadata(&[
                ("IUSE", "selinux"),
                ("DEPEND", "selinux? ( sys-libs/libselinux )"),
                ("RDEPEND", "selinux? ( sys-libs/libselinux )"),
            ]),
        ),
        (
            "sys-libs/libselinux-3.5-r1",
            metadata(&[
                ("IUSE", "python"),
                ("DEPEND", "python? ( dev-lang/python )"),
                ("RDEPEND", "python? ( dev-lang/python )"),
            ]),
        ),
        (
            "dev-libs/gmp-6.3.0",
            metadata(&[
                ("SLOT", "0/10.4"),
                ("IUSE", "cxx"),
                ("DEPEND", "cxx? ( sys-devel/gcc )"),
                ("RDEPEND", "cxx? ( sys-devel/gcc )"),
            ]),
        ),
        (
            "sys-devel/gcc-13.2.1_p20230826",
            metadata(&[
                ("DEPEND", "dev-libs/gmp:0="),
                ("RDEPEND", "dev-libs/gmp:0="),
            ]),
        ),
    ]);
    let installed = db(&[
        (
            "dev-lang/python-3.11.6",
            metadata(&[
                ("DEPEND", "sys-apps/util-linux:0/0="),
                ("RDEPEND", "sys-apps/util-linux:0/0="),
            ]),
        ),
        (
            "sys-apps/util-linux-2.38.1-r2",
            metadata(&[
                ("IUSE", "selinux"),
                ("USE", "selinux"),
                ("DEPEND", "sys-libs/libselinux"),
                ("RDEPEND", "sys-libs/libselinux"),
            ]),
        ),
        (
            "sys-libs/libselinux-3.5-r1",
            metadata(&[
                ("IUSE", "python"),
                ("USE", "python"),
                ("DEPEND", "dev-lang/python"),
                ("RDEPEND", "dev-lang/python"),
            ]),
        ),
        (
            "dev-libs/gmp-6.3.0",
            metadata(&[
                ("SLOT", "0/10.4"),
                ("IUSE", "cxx"),
                ("USE", "cxx"),
                ("DEPEND", "sys-devel/gcc"),
                ("RDEPEND", "sys-devel/gcc"),
            ]),
        ),
        (
            "sys-devel/gcc-13.2.1_p20230826",
            metadata(&[
                ("DEPEND", "dev-libs/gmp:0/10.4="),
                ("RDEPEND", "dev-libs/gmp:0/10.4="),
            ]),
        ),
    ]);
    let params = ResolveParams::default()
        .with_emptytree(true)
        .with_use(["cxx", "python", "selinux"]);

    let outcome = Resolver::new(&available, &installed, params)
        .resolve(&["sys-apps/util-linux", "sys-devel/gcc"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/gmp-6.3.0",
            "sys-devel/gcc-13.2.1_p20230826",
            "sys-apps/util-linux-2.38.1-r2",
            "dev-lang/python-3.11.6",
            "sys-libs/libselinux-3.5-r1",
        ]
    );
}

#[test]
fn depend_choices_suppress_redundant_rdepend_providers() {
    let available = db(&[
        (
            "virtual/jre-1.8",
            metadata(&[
                ("SLOT", "1.8"),
                (
                    "RDEPEND",
                    "|| ( dev-java/oracle-jre-bin:1.8 virtual/jdk:1.8 )",
                ),
            ]),
        ),
        (
            "virtual/jdk-1.8",
            metadata(&[
                ("SLOT", "1.8"),
                (
                    "RDEPEND",
                    "|| ( dev-java/icedtea:8 dev-java/oracle-jdk-bin:1.8 )",
                ),
            ]),
        ),
        ("dev-java/icedtea-3.6", metadata(&[("SLOT", "8")])),
        ("dev-java/oracle-jdk-bin-1.8", metadata(&[("SLOT", "1.8")])),
        ("dev-java/oracle-jre-bin-1.8", metadata(&[("SLOT", "1.8")])),
        (
            "dev-db/hsqldb-1.8",
            metadata(&[("DEPEND", "virtual/jdk"), ("RDEPEND", "virtual/jre")]),
        ),
    ]);

    let source = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["dev-db/hsqldb"]);
    assert_eq!(source.error, None);
    assert_eq!(
        source.mergelist,
        [
            "dev-java/icedtea-3.6",
            "virtual/jdk-1.8",
            "virtual/jre-1.8",
            "dev-db/hsqldb-1.8",
        ]
    );

    let binary = BinaryPackageCandidate::new(
        "dev-db/hsqldb-1.8",
        metadata(&[("DEPEND", "virtual/jdk"), ("RDEPEND", "virtual/jre")]),
    );
    // test_disjunctive_depend_order.py runs this with `--usepkg`, which
    // leaves the bdeps param unset (create_depgraph_params.py:97-103), so
    // the binary package's DEPEND is ignored (depgraph.py:4209-4221).
    let params = ResolveParams::default()
        .with_built_build_deps(false)
        .with_binary_policy(BinarySelectionPolicy::new(
            BinarySelectionMode::Prefer,
            vec![binary],
        ));
    let binary =
        Resolver::new(&available, &PackageDb::new(), params).resolve_candidates(&["dev-db/hsqldb"]);
    assert_eq!(binary.error, None);
    assert_eq!(
        binary.outcome.mergelist,
        [
            "dev-java/oracle-jre-bin-1.8",
            "virtual/jre-1.8",
            "dev-db/hsqldb-1.8",
        ]
    );
    assert!(binary.mergelist.last().unwrap().source.is_binary());
}

#[test]
fn imagemagick_update_keeps_the_already_satisfied_or_branch() {
    let available = db(&[
        (
            "media-gfx/imagemagick-6.9.7.0",
            metadata(&[("SLOT", "0/6.9.7.0")]),
        ),
        (
            "media-gfx/imagemagick-6.9.6.6",
            metadata(&[("SLOT", "0/6.9.6.6")]),
        ),
        (
            "media-gfx/inkscape-0.91-r3",
            metadata(&[
                ("DEPEND", "media-gfx/imagemagick:="),
                ("RDEPEND", "media-gfx/imagemagick:="),
            ]),
        ),
        (
            "media-video/dvdrip-0.98.11-r3",
            metadata(&[
                (
                    "DEPEND",
                    "|| ( media-gfx/graphicsmagick[imagemagick] media-gfx/imagemagick )",
                ),
                (
                    "RDEPEND",
                    "|| ( media-gfx/graphicsmagick[imagemagick] media-gfx/imagemagick )",
                ),
            ]),
        ),
        (
            "media-gfx/graphicsmagick-1.3.25",
            metadata(&[
                ("SLOT", "0/1.3"),
                ("IUSE", "imagemagick"),
                ("RDEPEND", "imagemagick? ( !media-gfx/imagemagick )"),
            ]),
        ),
    ]);
    let installed = db(&[
        (
            "media-gfx/imagemagick-6.9.6.6",
            metadata(&[("SLOT", "0/6.9.6.6")]),
        ),
        (
            "media-gfx/inkscape-0.91-r3",
            metadata(&[
                ("DEPEND", "media-gfx/imagemagick:0/6.9.6.6="),
                ("RDEPEND", "media-gfx/imagemagick:0/6.9.6.6="),
            ]),
        ),
        (
            "media-video/dvdrip-0.98.11-r3",
            metadata(&[("RDEPEND", "media-gfx/imagemagick")]),
        ),
        (
            "media-gfx/graphicsmagick-1.3.25",
            metadata(&[("SLOT", "0/1.3"), ("IUSE", "imagemagick")]),
        ),
    ]);
    let params = ResolveParams::default().with_update(true).with_deep(true);

    let outcome = Resolver::new(&available, &installed, params).resolve(&[
        "media-gfx/imagemagick",
        "media-gfx/inkscape",
        "media-video/dvdrip",
        "media-gfx/graphicsmagick",
    ]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "media-gfx/imagemagick-6.9.7.0",
            "media-gfx/inkscape-0.91-r3",
        ]
    );
}

#[test]
fn installkernel_post_dependency_cycle_keeps_both_prerequisites_before_kernel() {
    let available = db(&[
        (
            "sys-kernel/installkernel-systemd-boot-1",
            metadata(&[("RDEPEND", "!sys-kernel/installkernel-gentoo")]),
        ),
        (
            "sys-kernel/gentoo-kernel-bin-5.15.23",
            metadata(&[
                ("PDEPEND", ">=virtual/dist-kernel-5.15.23"),
                (
                    "RDEPEND",
                    "|| ( sys-kernel/installkernel-gentoo sys-kernel/installkernel-systemd-boot )",
                ),
            ]),
        ),
        (
            "virtual/dist-kernel-5.15.23",
            metadata(&[(
                "PDEPEND",
                "|| ( ~sys-kernel/gentoo-kernel-5.15.23 ~sys-kernel/gentoo-kernel-bin-5.15.23 )",
            )]),
        ),
    ]);

    let outcome =
        Resolver::new(&available, &PackageDb::new(), ResolveParams::default()).resolve(&[
            "sys-kernel/installkernel-systemd-boot",
            "sys-kernel/gentoo-kernel-bin",
        ]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome
            .mergelist
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "sys-kernel/gentoo-kernel-bin-5.15.23",
            "sys-kernel/installkernel-systemd-boot-1",
            "virtual/dist-kernel-5.15.23",
        ])
    );
    assert_before(
        &outcome.mergelist,
        "sys-kernel/installkernel-systemd-boot-1",
        "sys-kernel/gentoo-kernel-bin-5.15.23",
    );
    // Both PDEPEND each other: the argument comes first in the digraph and
    // is merged first, its PDEPEND right after (checked against emerge).
    assert_before(
        &outcome.mergelist,
        "sys-kernel/gentoo-kernel-bin-5.15.23",
        "virtual/dist-kernel-5.15.23",
    );
}

#[test]
fn runtime_cycles_merge_after_their_acyclic_dependencies() {
    let available = db(&[
        (
            "app-misc/plugins-consumer-1",
            metadata(&[
                ("DEPEND", "app-misc/plugin-b:="),
                ("RDEPEND", "app-misc/plugin-b:="),
            ]),
        ),
        (
            "app-misc/plugin-b-1",
            metadata(&[
                ("RDEPEND", "app-misc/runtime-cycle-b"),
                ("PDEPEND", "app-misc/plugins-consumer"),
            ]),
        ),
        (
            "app-misc/runtime-cycle-b-1",
            metadata(&[("RDEPEND", "app-misc/plugin-b app-misc/branch-b")]),
        ),
        (
            "app-misc/branch-b-1",
            metadata(&[("RDEPEND", "app-misc/leaf-b app-misc/branch-c")]),
        ),
        ("app-misc/leaf-b-1", pkg(&[])),
        (
            "app-misc/branch-c-1",
            metadata(&[("RDEPEND", "app-misc/runtime-cycle-c app-misc/runtime-c")]),
        ),
        (
            "app-misc/runtime-cycle-c-1",
            metadata(&[("RDEPEND", "app-misc/branch-c")]),
        ),
        (
            "app-misc/runtime-c-1",
            metadata(&[("RDEPEND", "app-misc/branch-d")]),
        ),
        (
            "app-misc/branch-d-1",
            metadata(&[("RDEPEND", "app-misc/leaf-d app-misc/branch-e")]),
        ),
        (
            "app-misc/branch-e-1",
            metadata(&[("RDEPEND", "app-misc/leaf-e")]),
        ),
        ("app-misc/leaf-d-1", pkg(&[])),
        ("app-misc/leaf-e-1", pkg(&[])),
    ]);

    let outcome = Resolver::new(&available, &PackageDb::new(), ResolveParams::default())
        .resolve(&["app-misc/plugin-b"]);

    assert_eq!(outcome.error, None);
    for (first, second) in [
        ("app-misc/leaf-d-1", "app-misc/branch-d-1"),
        ("app-misc/leaf-e-1", "app-misc/branch-e-1"),
        ("app-misc/branch-d-1", "app-misc/runtime-c-1"),
        ("app-misc/branch-e-1", "app-misc/runtime-c-1"),
        ("app-misc/runtime-c-1", "app-misc/branch-c-1"),
        ("app-misc/branch-c-1", "app-misc/branch-b-1"),
        ("app-misc/leaf-b-1", "app-misc/branch-b-1"),
        ("app-misc/branch-b-1", "app-misc/runtime-cycle-b-1"),
        ("app-misc/plugin-b-1", "app-misc/plugins-consumer-1"),
    ] {
        assert_before(&outcome.mergelist, first, second);
    }
}

#[test]
fn tar_waits_for_the_real_acl_provider_across_satisfied_build_cycles() {
    let available = db(&[
        (
            "app-alternatives/tar-1",
            metadata(&[
                ("IUSE", "gnu libarchive"),
                ("RDEPEND", "gnu? ( app-arch/tar )"),
            ]),
        ),
        (
            "app-arch/tar-1.35",
            metadata(&[
                ("IUSE", "acl nls xattr"),
                ("RDEPEND", "acl? ( virtual/acl )"),
                ("DEPEND", "acl? ( virtual/acl ) xattr? ( sys-apps/attr )"),
                ("BDEPEND", "nls? ( sys-devel/gettext )"),
            ]),
        ),
        ("virtual/acl-0-r2", metadata(&[("RDEPEND", "sys-apps/acl")])),
        (
            "sys-devel/gettext-0.22.4",
            metadata(&[
                ("IUSE", "acl xattr"),
                ("RDEPEND", "acl? ( virtual/acl ) xattr? ( sys-apps/attr )"),
                ("DEPEND", "acl? ( virtual/acl ) xattr? ( sys-apps/attr )"),
            ]),
        ),
        (
            "sys-apps/attr-2.5.2-r1",
            metadata(&[("IUSE", "nls"), ("BDEPEND", "nls? ( sys-devel/gettext )")]),
        ),
        (
            "sys-apps/acl-2.3.2-r1",
            metadata(&[
                ("IUSE", "nls"),
                ("DEPEND", "sys-apps/attr"),
                ("RDEPEND", "sys-apps/attr"),
                ("BDEPEND", "nls? ( sys-devel/gettext )"),
            ]),
        ),
    ]);
    let installed = db(&[
        ("app-arch/tar-1.35", metadata(&[("IUSE", "acl nls xattr")])),
        (
            "sys-devel/gettext-0.22.4",
            metadata(&[("IUSE", "acl xattr"), ("USE", "xattr")]),
        ),
        ("sys-apps/attr-2.5.2-r1", metadata(&[("IUSE", "nls")])),
    ]);
    let params = ResolveParams::default()
        .with_emptytree(true)
        .with_use(["acl", "gnu", "nls", "xattr"]);

    let outcome = Resolver::new(&available, &installed, params)
        .resolve(&["app-arch/tar", "app-alternatives/tar"]);

    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "sys-apps/acl-2.3.2-r1",
            "virtual/acl-0-r2",
            "sys-apps/attr-2.5.2-r1",
            "sys-devel/gettext-0.22.4",
            "app-arch/tar-1.35",
            "app-alternatives/tar-1",
        ]
    );
}

#[test]
fn virtual_and_hard_build_cycles_report_only_the_actual_cycle() {
    let available = db(&[
        ("app-misc/bar-1", metadata(&[("RDEPEND", "virtual/gzip")])),
        ("virtual/gzip-1", metadata(&[("RDEPEND", "virtual/gzip")])),
        ("app-misc/foo-1", metadata(&[("RDEPEND", "virtual/A")])),
        ("virtual/A-1", metadata(&[("RDEPEND", "virtual/B")])),
        ("virtual/B-1", metadata(&[("RDEPEND", "virtual/C")])),
        ("virtual/C-1", metadata(&[("RDEPEND", "virtual/A")])),
        ("app-misc/root-1", metadata(&[("DEPEND", "dev-libs/A")])),
        ("dev-libs/A-1", metadata(&[("DEPEND", "dev-libs/B")])),
        ("dev-libs/B-1", metadata(&[("DEPEND", "dev-libs/A")])),
    ]);
    let installed = PackageDb::new();

    let direct =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/bar"]);
    assert_eq!(
        direct.error,
        Some(ResolveFailure::CircularDependency(vec![
            "virtual/gzip-1".to_string(),
            "virtual/gzip-1".to_string(),
        ]))
    );

    let indirect =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/foo"]);
    assert_eq!(
        indirect.error,
        Some(ResolveFailure::CircularDependency(vec![
            "virtual/A-1".to_string(),
            "virtual/B-1".to_string(),
            "virtual/C-1".to_string(),
            "virtual/A-1".to_string(),
        ]))
    );

    let build =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/root"]);
    assert_eq!(
        build.error,
        Some(ResolveFailure::CircularDependency(vec![
            "dev-libs/A-1".to_string(),
            "dev-libs/B-1".to_string(),
            "dev-libs/A-1".to_string(),
        ]))
    );
}

/// A cycle of virtuals closed by a build-time or PDEPEND edge is not a
/// "virtual cycle" (emerge raises that only while it expands the virtuals'
/// RDEPEND), so _serialize_tasks breaks it like any other cycle: an
/// installed member satisfies the DEPEND/BDEPEND edge (soft at
/// DepPrioritySatisfiedRange.ignore_soft) and a PDEPEND edge is
/// runtime_post (DepPriorityNormalRange._ignore_runtime_post). Measured
/// with local_check against emerge; a cycle through RDEPEND alone still
/// fails (test_virtual_cycle.py).
#[test]
fn virtual_cycle_closed_by_a_soft_edge_is_ordered() {
    for kind in ["DEPEND", "BDEPEND"] {
        let available = db(&[
            (
                "app-misc/x-1",
                metadata(&[("EAPI", "7"), ("RDEPEND", "virtual/a")]),
            ),
            (
                "virtual/a-1",
                metadata(&[("EAPI", "7"), ("RDEPEND", "virtual/b")]),
            ),
            (
                "virtual/b-1",
                metadata(&[("EAPI", "7"), (kind, "virtual/a")]),
            ),
        ]);
        let installed = db(&[(
            "virtual/a-1",
            metadata(&[("EAPI", "7"), ("RDEPEND", "virtual/b")]),
        )]);
        let outcome = Resolver::new(&available, &installed, ResolveParams::default())
            .resolve(&["app-misc/x"]);
        assert_eq!(outcome.error, None, "{kind}");
        assert_eq!(outcome.mergelist, ["virtual/b-1", "app-misc/x-1"], "{kind}");
    }

    let available = db(&[
        (
            "app-misc/x-1",
            metadata(&[("EAPI", "7"), ("RDEPEND", "virtual/a")]),
        ),
        (
            "virtual/a-1",
            metadata(&[("EAPI", "7"), ("RDEPEND", "virtual/b")]),
        ),
        (
            "virtual/b-1",
            metadata(&[("EAPI", "7"), ("PDEPEND", "virtual/a")]),
        ),
    ]);
    let installed = PackageDb::new();
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/x"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        ["virtual/b-1", "virtual/a-1", "app-misc/x-1"]
    );

    let installed = db(&[(
        "virtual/a-1",
        metadata(&[("EAPI", "7"), ("RDEPEND", "virtual/b")]),
    )]);
    let available = db(&[
        (
            "app-misc/x-1",
            metadata(&[("EAPI", "7"), ("RDEPEND", "virtual/a")]),
        ),
        (
            "virtual/a-1",
            metadata(&[("EAPI", "7"), ("RDEPEND", "virtual/b")]),
        ),
        (
            "virtual/b-1",
            metadata(&[("EAPI", "7"), ("RDEPEND", "virtual/a")]),
        ),
    ]);
    let outcome =
        Resolver::new(&available, &installed, ResolveParams::default()).resolve(&["app-misc/x"]);
    assert!(
        matches!(outcome.error, Some(ResolveFailure::CircularDependency(_))),
        "{:?}",
        outcome.error
    );
}
