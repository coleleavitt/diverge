//! Visibility-policy parity tests.
//!
//! References:
//! - `research/portage/lib/portage/package/ebuild/_config/MaskManager.py`
//! - `research/portage/lib/portage/package/ebuild/config.py`
//! - `research/portage/lib/_emerge/Package.py`

use std::path::Path;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{ResolveFailure, ResolveParams, Resolver};
use diverge::profile::StackedProfile;
use diverge::repository::Repository;

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, body).expect("write fixture");
}

fn package(eapi: &str) -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".into()),
        eapi: Some(eapi.into()),
        keywords: vec!["x86".into()],
        ..PackageMetadata::default()
    }
}

fn with_metadata(mut package: PackageMetadata, key: &str, value: &str) -> PackageMetadata {
    package.deps.insert(key.into(), value.into());
    package
}

#[test]
fn profile_stacks_package_unmask_and_use_expand_values() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(
        &root.join("base/make.defaults"),
        "USE_EXPAND=\"VIDEO_CARDS PYTHON_TARGETS\"\nVIDEO_CARDS=\"intel\"\nPYTHON_TARGETS=\"python3_12\"\n",
    );
    write(&root.join("base/package.mask"), "dev-libs/A\n");
    write(&root.join("leaf/parent"), "../base\n");
    write(
        &root.join("leaf/make.defaults"),
        "VIDEO_CARDS=\"-intel amdgpu\"\nPYTHON_TARGETS=\"python3_13\"\n",
    );
    write(&root.join("leaf/package.unmask"), "dev-libs/A\n");

    let profile = StackedProfile::from_dir(root.join("leaf")).expect("profile");

    assert_eq!(profile.package_mask, vec!["dev-libs/A"]);
    assert_eq!(profile.package_unmask, vec!["dev-libs/A"]);
    assert_eq!(
        profile.use_expand_flags(),
        vec![
            "video_cards_amdgpu",
            "python_targets_python3_12",
            "python_targets_python3_13",
        ]
    );
}

#[test]
fn repository_preserves_visibility_metadata_from_raw_and_cache() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(&root.join("profiles/repo_name"), "test_repo\n");
    write(
        &root.join("dev-libs/A/A-1.ebuild"),
        "EAPI=9\nSLOT=0\nKEYWORDS=x86\nIUSE=\"+default optional\"\nCHOST=x86_64-pc-linux-gnu\nLICENSE=GPL-2\nPROPERTIES=interactive\nRESTRICT=mirror\n",
    );
    write(&root.join("dev-libs/B/B-1.ebuild"), "EAPI=9\n");
    write(
        &root.join("metadata/md5-cache/dev-libs/B-1"),
        "EAPI=9\nSLOT=0\nKEYWORDS=x86\nIUSE=+cached\nCHOST=aarch64-unknown-linux-gnu\nLICENSE=BSD\nPROPERTIES=live\nRESTRICT=fetch\n",
    );

    let repo = Repository::load(root).expect("repository");
    let raw = repo.db.metadata("dev-libs/A-1").expect("raw metadata");
    assert_eq!(raw.use_enabled, vec!["default"]);
    assert_eq!(raw.aux("CHOST").as_deref(), Some("x86_64-pc-linux-gnu"));
    assert_eq!(raw.aux("LICENSE").as_deref(), Some("GPL-2"));
    assert_eq!(raw.aux("PROPERTIES").as_deref(), Some("interactive"));
    assert_eq!(raw.aux("RESTRICT").as_deref(), Some("mirror"));

    let cached = repo.db.metadata("dev-libs/B-1").expect("cached metadata");
    assert_eq!(cached.use_enabled, vec!["cached"]);
    assert_eq!(
        cached.aux("CHOST").as_deref(),
        Some("aarch64-unknown-linux-gnu")
    );
    assert_eq!(cached.aux("LICENSE").as_deref(), Some("BSD"));
    assert_eq!(cached.aux("PROPERTIES").as_deref(), Some("live"));
    assert_eq!(cached.aux("RESTRICT").as_deref(), Some("fetch"));
}

#[test]
fn resolver_filters_unsupported_and_deprecated_eapis() {
    let mut available = PackageDb::new();
    available.insert("dev-libs/A-1", package("9"));
    available.insert("dev-libs/A-2", package("999"));
    available.insert("dev-libs/B-1", package("9-pre1"));
    available.insert("dev-libs/B-2", package("5_pre1"));
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());

    assert_eq!(
        resolver.resolve(&["dev-libs/A"]).mergelist,
        ["dev-libs/A-1"]
    );
    assert_eq!(
        resolver.resolve(&["dev-libs/B"]).mergelist,
        ["dev-libs/B-1"]
    );

    for (target, expected) in [
        ("=dev-libs/A-2", "unsupported EAPI 999"),
        ("=dev-libs/B-2", "deprecated EAPI 5_pre1"),
    ] {
        let outcome = resolver.resolve(&[target]);
        match outcome.error {
            Some(ResolveFailure::PolicyRejected { reason, .. }) => {
                assert_eq!(reason, expected);
            }
            other => panic!("expected policy rejection for {target}, got {other:?}"),
        }
    }
}

#[test]
fn package_unmask_cancels_matching_package_mask() {
    let mut available = PackageDb::new();
    available.insert("dev-libs/A-1", package("9"));
    available.insert("dev-libs/A-2", package("9"));
    let installed = PackageDb::new();

    let masked = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_masks([">=dev-libs/A-2"]),
    )
    .resolve(&["dev-libs/A"]);
    assert_eq!(masked.mergelist, ["dev-libs/A-1"]);

    let unmasked = Resolver::new(
        &available,
        &installed,
        ResolveParams::default()
            .with_masks([">=dev-libs/A-2"])
            .with_unmasks(["=dev-libs/A-2"]),
    )
    .resolve(&["dev-libs/A"]);
    assert_eq!(unmasked.mergelist, ["dev-libs/A-2"]);
}

#[test]
fn resolver_rejects_incompatible_package_chost() {
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/A-1",
        with_metadata(package("9"), "CHOST", "x86_64-pc-linux-gnu"),
    );
    available.insert(
        "dev-libs/A-2",
        with_metadata(package("9"), "CHOST", "aarch64-unknown-linux-gnu"),
    );
    let installed = PackageDb::new();
    let resolver = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_chost("x86_64-pc-linux-gnu"),
    );

    assert_eq!(
        resolver.resolve(&["dev-libs/A"]).mergelist,
        ["dev-libs/A-1"]
    );
    match resolver.resolve(&["=dev-libs/A-2"]).error {
        Some(ResolveFailure::PolicyRejected { reason, .. }) => assert_eq!(
            reason,
            "CHOST aarch64-unknown-linux-gnu is incompatible with x86_64-pc-linux-gnu"
        ),
        other => panic!("expected CHOST rejection, got {other:?}"),
    }
}

#[test]
fn resolver_applies_license_properties_and_restrict_acceptance() {
    let accepted = with_metadata(
        with_metadata(
            with_metadata(package("9"), "LICENSE", "|| ( GPL-2 BSD )"),
            "PROPERTIES",
            "interactive",
        ),
        "RESTRICT",
        "mirror",
    );
    let mut available = PackageDb::new();
    available.insert("dev-libs/A-1", accepted.clone());
    available.insert(
        "dev-libs/A-2",
        with_metadata(accepted.clone(), "LICENSE", "EULA"),
    );
    available.insert(
        "dev-libs/B-1",
        with_metadata(accepted.clone(), "PROPERTIES", "live"),
    );
    available.insert("dev-libs/C-1", with_metadata(accepted, "RESTRICT", "fetch"));
    let installed = PackageDb::new();
    let params = ResolveParams::default()
        .with_accept_license(["BSD"])
        .with_accept_properties(["interactive"])
        .with_accept_restrict(["mirror"]);
    let resolver = Resolver::new(&available, &installed, params);

    assert_eq!(
        resolver.resolve(&["dev-libs/A"]).mergelist,
        ["dev-libs/A-1"]
    );
    for (target, expected) in [
        ("=dev-libs/A-2", "LICENSE requires EULA"),
        ("dev-libs/B", "PROPERTIES requires live"),
        ("dev-libs/C", "RESTRICT requires fetch"),
    ] {
        match resolver.resolve(&[target]).error {
            Some(ResolveFailure::PolicyRejected { reason, .. }) => assert_eq!(reason, expected),
            other => panic!("expected policy rejection for {target}, got {other:?}"),
        }
    }
}

#[test]
fn use_expand_force_and_mask_define_selected_package_use() {
    let mut selected = package("9");
    selected.iuse = vec!["video_cards_intel".into(), "forced".into(), "masked".into()];
    selected.use_enabled = vec!["masked".into()];
    selected.deps.insert(
        "RDEPEND".into(),
        "video_cards_intel? ( dev-libs/Video ) forced? ( dev-libs/Force ) masked? ( dev-libs/Masked )"
            .into(),
    );
    let mut available = PackageDb::new();
    available.insert("dev-libs/A-1", selected);
    available.insert("dev-libs/Video-1", package("9"));
    available.insert("dev-libs/Force-1", package("9"));
    available.insert("dev-libs/Masked-1", package("9"));
    let installed = PackageDb::new();
    let params = ResolveParams::default()
        .with_use_expand("VIDEO_CARDS", ["intel"])
        .with_use_force(["forced", "masked"])
        .with_use_mask(["masked"]);
    let resolver = Resolver::new(&available, &installed, params);

    let outcome = resolver.resolve(&["dev-libs/A"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert!(outcome.mergelist.contains(&"dev-libs/Video-1".into()));
    assert!(outcome.mergelist.contains(&"dev-libs/Force-1".into()));
    assert!(!outcome.mergelist.contains(&"dev-libs/Masked-1".into()));
    assert_eq!(
        resolver.selected_use("dev-libs/A-1").expect("selected USE"),
        ["forced".to_string(), "video_cards_intel".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn unsupported_or_unwired_policy_fails_explicitly() {
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/A-1",
        with_metadata(package("9"), "LICENSE", "GPL-2"),
    );
    let installed = PackageDb::new();

    match Resolver::new(&available, &installed, ResolveParams::default())
        .resolve(&["dev-libs/A"])
        .error
    {
        Some(ResolveFailure::PolicyRejected { reason, .. }) => {
            assert_eq!(reason, "ACCEPT_LICENSE policy is not configured");
        }
        other => panic!("expected unwired-policy rejection, got {other:?}"),
    }

    // An undefined license group stays a literal token that names no license
    // (LicenseManager.py:110-116), so ACCEPT_LICENSE="@FREE" without @FREE
    // accepts nothing: the package is refused for its license.
    match Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_accept_license(["@FREE"]),
    )
    .resolve(&["dev-libs/A"])
    .error
    {
        Some(ResolveFailure::PolicyRejected { reason, .. }) => {
            assert_eq!(reason, "LICENSE requires GPL-2");
        }
        other => panic!("expected a license rejection, got {other:?}"),
    }

    match Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_masks(["not-an-atom"]),
    )
    .resolve(&["dev-libs/A"])
    .error
    {
        Some(ResolveFailure::InvalidPolicy(_)) => {}
        other => panic!("expected invalid-policy failure, got {other:?}"),
    }
}

#[test]
fn effective_use_is_used_for_dependency_atom_matching() {
    let mut consumer = package("9");
    consumer.deps.insert(
        "RDEPEND".into(),
        "dev-libs/Provider[forced,-masked,video_cards_intel]".into(),
    );
    let mut provider = package("9");
    provider.iuse = vec!["forced".into(), "masked".into(), "video_cards_intel".into()];
    let mut available = PackageDb::new();
    available.insert("dev-libs/Consumer-1", consumer);
    available.insert("dev-libs/Provider-1", provider);
    let installed = PackageDb::new();
    let params = ResolveParams::default()
        .with_use_expand("VIDEO_CARDS", ["intel"])
        .with_use_force(["forced"])
        .with_use_mask(["masked"]);

    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/Consumer"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/Provider-1", "dev-libs/Consumer-1"]
    );
}

#[test]
fn ordered_global_use_tokens_override_iuse_defaults() {
    let metadata = PackageMetadata {
        iuse: vec!["telemetry".into(), "explicit".into(), "restored".into()],
        use_enabled: vec!["telemetry".into(), "restored".into()],
        ..package("9")
    };

    let selected = ResolveParams::default()
        .with_use_tokens(["-telemetry", "-*", "explicit", "restored", "-restored"])
        .effective_use(&metadata);

    assert_eq!(selected, ["explicit".to_string()].into_iter().collect());
}

// config.setcpv: with EAPI 5's iuse_effective, USE (and the PORTAGE_USE the
// setup header prints) is IUSE_EFFECTIVE intersected with the configured
// flags, so an IUSE-less package whose profile has no implicit IUSE gets no
// flags at all; a declared flag still comes through.
#[test]
fn empty_iuse_effective_leaves_no_configured_use_from_eapi_5() {
    let params = ResolveParams::default().with_use_tokens(["x86", "telemetry"]);

    assert!(params.effective_use(&package("8")).is_empty());
    assert!(params.effective_use(&package("5")).is_empty());
    let declared = PackageMetadata {
        iuse: vec!["telemetry".into()],
        ..package("8")
    };
    assert_eq!(
        params.effective_use(&declared),
        ["telemetry".to_string()].into_iter().collect()
    );
}

#[test]
fn metadata_only_effective_use_skips_package_specific_rules() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("use.force"), "global\n");
    write(
        &dir.path().join("package.use.force"),
        "dev-libs/Provider package_specific\n",
    );
    let profile = StackedProfile::from_dir(dir.path()).expect("profile");
    let metadata = PackageMetadata {
        iuse: vec!["global".into(), "package_specific".into()],
        ..package("9")
    };

    let selected = ResolveParams::default()
        .with_profile_policy(profile.policy())
        .effective_use(&metadata);

    assert!(selected.contains("global"));
    assert!(!selected.contains("package_specific"));
}

#[test]
fn package_policy_rules_extend_global_acceptance_for_matching_versions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join("etc/portage");
    let profile_dir = dir.path().join("profile");
    std::fs::create_dir_all(&profile_dir).expect("profile");
    write(
        &config.join("package.accept_keywords"),
        "=dev-libs/Keywords-2 ~x86\ndev-libs/DefaultKeywords\n",
    );
    write(
        &config.join("package.license"),
        "=dev-libs/License-2 EULA\n",
    );
    write(
        &config.join("package.properties"),
        "=dev-libs/Properties-2 live\n",
    );
    write(
        &config.join("package.accept_restrict"),
        "=dev-libs/Restrict-2 fetch\n",
    );
    let profile = StackedProfile::from_dir(&profile_dir)
        .expect("profile")
        .with_user_config(&config)
        .expect("user policy");

    let mut available = PackageDb::new();
    available.insert("dev-libs/Keywords-1", package("9"));
    let mut testing = package("9");
    testing.keywords = vec!["~x86".into()];
    available.insert("dev-libs/Keywords-2", testing);
    let mut default_testing = package("9");
    default_testing.keywords = vec!["~x86".into()];
    available.insert("dev-libs/DefaultKeywords-1", default_testing);
    available.insert(
        "dev-libs/License-1",
        with_metadata(package("9"), "LICENSE", "GPL-2"),
    );
    available.insert(
        "dev-libs/License-2",
        with_metadata(package("9"), "LICENSE", "EULA"),
    );
    available.insert(
        "dev-libs/Properties-1",
        with_metadata(package("9"), "PROPERTIES", "interactive"),
    );
    available.insert(
        "dev-libs/Properties-2",
        with_metadata(package("9"), "PROPERTIES", "live"),
    );
    available.insert(
        "dev-libs/Restrict-1",
        with_metadata(package("9"), "RESTRICT", "mirror"),
    );
    available.insert(
        "dev-libs/Restrict-2",
        with_metadata(package("9"), "RESTRICT", "fetch"),
    );
    let installed = PackageDb::new();
    let params = ResolveParams::default()
        .with_accept_license(["GPL-2"])
        .with_accept_properties(["interactive"])
        .with_accept_restrict(["mirror"])
        .with_profile_policy(profile.policy());
    let resolver = Resolver::new(&available, &installed, params);

    for target in [
        "dev-libs/Keywords",
        "dev-libs/DefaultKeywords",
        "dev-libs/License",
        "dev-libs/Properties",
        "dev-libs/Restrict",
    ] {
        let outcome = resolver.resolve(&[target]);
        assert!(outcome.is_success(), "{target}: {:?}", outcome.error);
        let expected = if target == "dev-libs/DefaultKeywords" {
            "-1"
        } else {
            "-2"
        };
        assert!(
            outcome.mergelist[0].ends_with(expected),
            "{target}: {:?}",
            outcome.mergelist
        );
    }
}

#[test]
fn package_policy_uses_atom_specificity_instead_of_file_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join("etc/portage");
    let profile_dir = dir.path().join("profile");
    std::fs::create_dir_all(&profile_dir).expect("profile");
    write(
        &config.join("package.license"),
        "=dev-libs/A-2 -* EULA\ndev-libs/A GPL-2\n",
    );
    let profile = StackedProfile::from_dir(&profile_dir)
        .expect("profile")
        .with_user_config(&config)
        .expect("user policy");
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/A-2",
        with_metadata(package("9"), "LICENSE", "EULA"),
    );
    let installed = PackageDb::new();
    let params = ResolveParams::default()
        .with_accept_license(["GPL-2"])
        .with_profile_policy(profile.policy());

    let outcome = Resolver::new(&available, &installed, params).resolve(&["dev-libs/A"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
}

#[test]
fn license_groups_expand_recursively_for_global_and_package_acceptance() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join("etc/portage");
    let profile_dir = dir.path().join("profile");
    write(
        &profile_dir.join("license_groups"),
        "FREE GPL-2 @FSF\nFSF LGPL-2.1\n",
    );
    write(&config.join("license_groups"), "LOCAL MIT\n");
    write(&config.join("package.license"), "dev-libs/B @LOCAL\n");
    let profile = StackedProfile::from_dir(&profile_dir)
        .expect("profile")
        .with_user_config(&config)
        .expect("user policy");
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/A-1",
        with_metadata(package("9"), "LICENSE", "LGPL-2.1"),
    );
    available.insert(
        "dev-libs/B-1",
        with_metadata(package("9"), "LICENSE", "MIT"),
    );
    let installed = PackageDb::new();
    let params = ResolveParams::default()
        .with_accept_license(["@FREE"])
        .with_profile_policy(profile.policy());
    let resolver = Resolver::new(&available, &installed, params);

    for target in ["dev-libs/A", "dev-libs/B"] {
        let outcome = resolver.resolve(&[target]);
        assert!(outcome.is_success(), "{target}: {:?}", outcome.error);
    }
}

#[test]
fn user_mask_removals_stack_after_profiles_and_unmask_matching_versions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(&root.join("base/package.mask"), ">=dev-libs/A-2\n");
    write(&root.join("base/package.unmask"), "=dev-libs/A-2\n");
    write(&root.join("leaf/parent"), "../base\n");
    write(
        &root.join("leaf/package.mask"),
        "->=dev-libs/A-2\n=dev-libs/A-3\n",
    );
    write(
        &root.join("etc/portage/package.mask"),
        "-=dev-libs/A-3\n>=dev-libs/A-2\n",
    );
    write(
        &root.join("etc/portage/package.unmask"),
        "-=dev-libs/A-2\n=dev-libs/A-3\n",
    );
    let profile = StackedProfile::from_dir(root.join("leaf"))
        .expect("profile")
        .with_user_config(root.join("etc/portage"))
        .expect("user policy");
    assert_eq!(profile.package_mask, [">=dev-libs/A-2"]);
    assert_eq!(profile.package_unmask, ["=dev-libs/A-3"]);

    let mut available = PackageDb::new();
    for version in 1..=3 {
        available.insert(format!("dev-libs/A-{version}"), package("9"));
    }
    let installed = PackageDb::new();
    let outcome = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_profile_policy(profile.policy()),
    )
    .resolve(&["dev-libs/A"]);
    assert_eq!(outcome.mergelist, ["dev-libs/A-3"]);
}

#[test]
fn use_expand_implicit_unprefixed_hidden_and_stable_files_feed_effective_use() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile_dir = dir.path().join("profile");
    write(
        &profile_dir.join("make.defaults"),
        "USE_EXPAND=VIDEO_CARDS\n\
         USE_EXPAND_UNPREFIXED=ARCH\n\
         USE_EXPAND_IMPLICIT=\"VIDEO_CARDS ARCH\"\n\
         USE_EXPAND_HIDDEN=VIDEO_CARDS\n\
         USE_EXPAND_VALUES_VIDEO_CARDS=\"intel radeonsi\"\n\
         USE_EXPAND_VALUES_ARCH=\"amd64 arm64\"\n\
         VIDEO_CARDS=intel\n\
         ARCH=amd64\n\
         IUSE_IMPLICIT=implicit\n",
    );
    write(&profile_dir.join("use.stable.force"), "stable_force\n");
    write(&profile_dir.join("use.stable.mask"), "stable_mask\n");
    write(
        &profile_dir.join("package.use.stable.force"),
        "dev-libs/Stable package_force\n",
    );
    write(
        &profile_dir.join("package.use.stable.mask"),
        "dev-libs/Stable package_mask\n",
    );
    let profile = StackedProfile::from_dir(&profile_dir).expect("profile");
    let expand = profile.use_expand_config();
    assert_eq!(
        expand.enabled,
        ["amd64", "video_cards_intel"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert!(expand.implicit.contains("arm64"));
    assert!(expand.implicit.contains("video_cards_radeonsi"));
    assert!(expand.hidden.contains("video_cards_intel"));

    let mut stable = package("9");
    stable.iuse = [
        "stable_force",
        "stable_mask",
        "package_force",
        "package_mask",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    stable.use_enabled = ["stable_mask", "package_mask"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut unstable = stable.clone();
    unstable.keywords = vec!["~x86".into()];
    let mut implicit = package("9");
    implicit.iuse.clear();
    implicit.deps.insert(
        "RDEPEND".into(),
        "amd64? ( dev-libs/Arch ) video_cards_intel? ( dev-libs/Video )".into(),
    );
    let mut available = PackageDb::new();
    available.insert("dev-libs/Stable-1", stable);
    available.insert("dev-libs/Unstable-1", unstable);
    available.insert("dev-libs/Implicit-1", implicit);
    available.insert("dev-libs/Arch-1", package("9"));
    available.insert("dev-libs/Video-1", package("9"));
    let installed = PackageDb::new();
    // config.regenerate stacks the profile's USE_EXPAND values into USE
    // (the USE operations Session builds); the profile policy carries only
    // the masks, forces and implicit IUSE.
    let params = ResolveParams::default()
        .accept_keyword("~x86")
        .with_use_tokens(&expand.enabled)
        .with_profile_policy(profile.policy());
    let resolver = Resolver::new(&available, &installed, params);

    assert_eq!(
        resolver
            .selected_use("dev-libs/Stable-1")
            .expect("stable USE"),
        [
            "amd64",
            "package_force",
            "stable_force",
            "video_cards_intel",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );
    assert_eq!(
        resolver
            .selected_use("dev-libs/Unstable-1")
            .expect("unstable USE"),
        ["amd64", "package_mask", "stable_mask", "video_cards_intel",]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    let outcome = resolver.resolve(&["dev-libs/Implicit"]);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(
        outcome.mergelist,
        ["dev-libs/Arch-1", "dev-libs/Video-1", "dev-libs/Implicit-1"]
    );
}
