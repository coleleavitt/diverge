//! Repository/profile policy stacking parity.
//!
//! References:
//! - `research/portage/lib/portage/package/ebuild/_config/MaskManager.py`
//! - `research/portage/lib/portage/package/ebuild/_config/UseManager.py`
//! - `research/portage/lib/portage/package/ebuild/_config/helper.py`
//! - `research/portage/lib/portage/package/ebuild/_config/LicenseManager.py`

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{ResolveParams, Resolver};
use diverge::profile::{
    LicenseGroupError,
    ProfilePolicy,
    RepositoryPolicyError,
    RepositoryPolicySet,
    StackedProfile,
};

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, body).expect("write fixture");
}

fn repository(root: &Path, name: &str, masters: &[&str]) {
    write(&root.join("profiles/repo_name"), &format!("{name}\n"));
    if !masters.is_empty() {
        write(
            &root.join("metadata/layout.conf"),
            &format!("masters = {}\n", masters.join(" ")),
        );
    }
}

#[test]
fn repository_master_masks_stack_before_profile_and_user_policy() {
    // Portage's MaskManager stacks repository masters for the target repo,
    // then the active profile, then raw user removals. Profile removals do not
    // cancel repository masks, while user removals do.
    let dir = tempfile::tempdir().expect("tempdir");
    let master = dir.path().join("master");
    let middle = dir.path().join("middle");
    let overlay = dir.path().join("overlay");
    repository(&master, "master", &[]);
    repository(&middle, "middle", &["master"]);
    repository(&overlay, "overlay", &["middle"]);
    write(
        &master.join("profiles/package.mask"),
        "dev-libs/A\ndev-libs/C\n",
    );
    write(
        &middle.join("profiles/package.mask"),
        "-dev-libs/A\ndev-libs/B\n",
    );
    write(
        &overlay.join("profiles/package.mask"),
        "-dev-libs/B\ndev-libs/E\n",
    );
    write(&master.join("profiles/package.unmask"), "dev-libs/U\n");
    write(
        &overlay.join("profiles/package.unmask"),
        "-dev-libs/U\ndev-libs/V\n",
    );

    let profile_dir = dir.path().join("profile");
    let user_dir = dir.path().join("etc/portage");
    write(
        &profile_dir.join("package.mask"),
        "-dev-libs/C\ndev-libs/D\n",
    );
    write(
        &user_dir.join("package.mask"),
        "-dev-libs/C\n-dev-libs/D\ndev-libs/F\n",
    );
    write(
        &user_dir.join("package.unmask"),
        "-dev-libs/V\ndev-libs/W\n",
    );
    let profile = StackedProfile::from_dir(&profile_dir)
        .expect("profile")
        .with_user_config(&user_dir)
        .expect("user config")
        .policy();

    let repositories =
        RepositoryPolicySet::load([&master, &middle, &overlay]).expect("repository policy");
    let masks = repositories
        .effective_masks("overlay", &profile)
        .expect("overlay policy");

    assert_eq!(masks.package_mask, ["dev-libs/E", "dev-libs/F"]);
    assert_eq!(masks.package_unmask, ["dev-libs/W"]);
}

#[test]
fn repository_master_chains_apply_use_policy_and_reject_invalid_graphs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let master = dir.path().join("master");
    let overlay = dir.path().join("overlay");
    repository(&master, "master", &[]);
    repository(&overlay, "overlay", &["master"]);
    write(
        &master.join("profiles/package.use.force"),
        "dev-libs/A inherited replaced\n",
    );
    write(
        &overlay.join("profiles/use.force"),
        "-inherited\nchild_global\n",
    );
    write(
        &overlay.join("profiles/package.use.force"),
        "dev-libs/A -replaced child_package\n",
    );
    let repositories = RepositoryPolicySet::load([&master, &overlay]).expect("repository policy");

    let metadata = PackageMetadata {
        slot: Some("0".into()),
        repo: Some("overlay".into()),
        eapi: Some("9".into()),
        keywords: vec!["x86".into()],
        iuse: ["inherited", "replaced", "child_global", "child_package"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        ..PackageMetadata::default()
    };
    let mut available = PackageDb::new();
    available.insert("dev-libs/A-1", metadata);
    let installed = PackageDb::new();
    let resolver = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_repository_policy(repositories),
    );
    assert_eq!(
        resolver.selected_use("dev-libs/A-1").expect("selected USE"),
        ["child_global", "child_package"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );

    write(&master.join("metadata/layout.conf"), "masters = overlay\n");
    match RepositoryPolicySet::load([&master, &overlay]) {
        Err(RepositoryPolicyError::MasterCycle(path)) => {
            assert_eq!(path, ["master", "overlay", "master"]);
        }
        other => panic!("expected master cycle, got {other:?}"),
    }
}

#[test]
fn package_use_precedence_honors_stable_slot_repo_force_and_mask_rules() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile_dir = dir.path().join("profile");
    write(
        &profile_dir.join("package.use"),
        ">=dev-libs/A-1 -slot_rank\n\
         dev-libs/A:1 slot_rank\n\
         dev-libs/A::overlay repo_default\n\
         dev-libs/A::other other_only\n",
    );
    write(
        &profile_dir.join("package.use.stable"),
        "dev-libs/A:1 stable_default\n",
    );
    write(
        &profile_dir.join("package.use.force"),
        "dev-libs/A:1 forced\n",
    );
    write(
        &profile_dir.join("package.use.stable.force"),
        "dev-libs/A::overlay stable_forced\n",
    );
    write(
        &profile_dir.join("package.use.mask"),
        "dev-libs/A:1 masked\n",
    );
    write(
        &profile_dir.join("package.use.stable.mask"),
        "dev-libs/A::overlay stable_masked\n",
    );
    let profile = StackedProfile::from_dir(&profile_dir).expect("profile");

    let mut metadata = PackageMetadata {
        slot: Some("1".into()),
        repo: Some("overlay".into()),
        eapi: Some("9".into()),
        keywords: vec!["x86".into()],
        ..PackageMetadata::default()
    };
    metadata.iuse = [
        "slot_rank",
        "repo_default",
        "other_only",
        "stable_default",
        "forced",
        "stable_forced",
        "masked",
        "stable_masked",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    metadata.use_enabled = ["masked", "stable_masked"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut available = PackageDb::new();
    available.insert("dev-libs/A-2", metadata);
    let installed = PackageDb::new();
    let resolver = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_profile_policy(profile.policy()),
    );

    assert_eq!(
        resolver.selected_use("dev-libs/A-2").expect("selected USE"),
        [
            "forced",
            "repo_default",
            "slot_rank",
            "stable_default",
            "stable_forced",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );
}

#[test]
fn license_groups_expand_nested_and_negated_members() {
    let policy = ProfilePolicy {
        license_groups: BTreeMap::from([
            ("FREE".into(), BTreeSet::from(["@FSF".into(), "MIT".into()])),
            ("FSF".into(), BTreeSet::from(["GPL-2".into()])),
        ]),
        ..ProfilePolicy::default()
    };

    assert_eq!(
        policy
            .expand_license_tokens(["@FREE", "-@FSF"])
            .expect("expanded groups"),
        ["GPL-2", "MIT", "-GPL-2"]
    );
}

#[test]
fn license_group_cycles_undefined_groups_and_negative_members_are_typed_errors() {
    let cycle = ProfilePolicy {
        license_groups: BTreeMap::from([
            ("A".into(), BTreeSet::from(["@B".into()])),
            ("B".into(), BTreeSet::from(["@A".into()])),
        ]),
        ..ProfilePolicy::default()
    };
    assert_eq!(
        cycle.expand_license_tokens(["@A"]),
        Err(LicenseGroupError::Cycle {
            path: vec!["A".into(), "B".into(), "A".into()]
        })
    );

    // LicenseManager.py:110-116: an undefined or empty group stays the
    // literal token (negated with its group), matching no license.
    assert_eq!(
        ProfilePolicy::default().expand_license_tokens(["@MISSING", "-@MISSING"]),
        Ok(vec!["@MISSING".to_string(), "-@MISSING".to_string()])
    );

    let empty = ProfilePolicy {
        license_groups: BTreeMap::from([("EMPTY".into(), BTreeSet::new())]),
        ..ProfilePolicy::default()
    };
    assert_eq!(
        empty.expand_license_tokens(["@EMPTY"]),
        Ok(vec!["@EMPTY".to_string()])
    );

    let invalid = ProfilePolicy {
        license_groups: BTreeMap::from([("BAD".into(), BTreeSet::from(["-GPL-2".into()]))]),
        ..ProfilePolicy::default()
    };
    assert_eq!(
        invalid.expand_license_tokens(["@BAD"]),
        Err(LicenseGroupError::NegativeMember {
            group: "BAD".into(),
            member: "-GPL-2".into(),
        })
    );
}
