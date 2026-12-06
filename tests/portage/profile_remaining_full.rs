//! Direct ports of the remaining profile-driven resolver cases.

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{ResolveParams, Resolver};
use diverge::profile::{PackageRule, ProfileStack, RepositoryPolicySet, StackedProfile};

fn write(path: impl AsRef<std::path::Path>, contents: &str) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn metadata(eapi: &str, keywords: &[&str], iuse: &[&str], rdepend: &str) -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".into()),
        eapi: Some(eapi.into()),
        keywords: keywords.iter().map(|value| (*value).to_string()).collect(),
        iuse: iuse.iter().map(|value| (*value).to_string()).collect(),
        deps: if rdepend.is_empty() {
            Default::default()
        } else {
            [("RDEPEND".to_string(), rdepend.to_string())]
                .into_iter()
                .collect()
        },
        ..PackageMetadata::default()
    }
}

fn rule_rows(rules: &[PackageRule]) -> Vec<(String, String)> {
    rules
        .iter()
        .map(|rule| (rule.atom.to_string(), rule.values.join(" ")))
        .collect()
}

// Portage source:
// research/portage/lib/portage/tests/resolver/test_profile_default_eapi.py
#[test]
fn profile_default_eapi_and_package_keywords_apply_across_parents() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let profiles = repo.join("profiles");
    let linux = profiles.join("default/linux");
    let selected = linux.join("x86");
    let user_profile = root.path().join("etc/portage/profile");
    write(profiles.join("repo_name"), "test_repo\n");
    write(
        repo.join("metadata/layout.conf"),
        "profile-formats = profile-default-eapi\nprofile_eapi_when_unspecified = 5\n",
    );
    write(profiles.join("package.mask"), "sys-libs/A:1\n");
    write(profiles.join("package.use"), "sys-libs/A:1 flag\n");
    write(linux.join("package.mask"), "sys-libs/B:1\n");
    write(linux.join("package.use"), "sys-libs/B:1 flag\n");
    write(linux.join("package.keywords"), "sys-libs/B:1 x86\n");
    write(selected.join("parent"), "..\n");
    write(selected.join("package.mask"), "sys-libs/C:1\n");
    write(selected.join("package.use"), "sys-libs/C:1 flag\n");
    write(selected.join("package.keywords"), "sys-libs/C:1 x86\n");
    write(user_profile.join("package.mask"), "sys-libs/D:1\n");
    write(user_profile.join("package.use"), "sys-libs/D:1 flag\n");
    write(
        user_profile.join("package.accept_keywords"),
        "sys-libs/D:1 x86\n",
    );

    let stack = ProfileStack::resolve(&selected).unwrap();
    assert_eq!(
        stack.profiles,
        [
            linux.canonicalize().unwrap(),
            selected.canonicalize().unwrap()
        ]
    );
    let profile = StackedProfile::load(&stack)
        .unwrap()
        .with_user_config(&user_profile)
        .unwrap();
    let repositories = RepositoryPolicySet::load([&repo]).unwrap();

    assert_eq!(profile.profile_eapis, ["5", "5"]);
    assert_eq!(
        profile.package_mask,
        ["sys-libs/B:1", "sys-libs/C:1", "sys-libs/D:1"]
    );
    assert_eq!(profile.package_use.len(), 3);
    assert_eq!(profile.package_use["sys-libs/B:1"], ["flag"]);
    assert_eq!(profile.package_use["sys-libs/C:1"], ["flag"]);
    assert_eq!(profile.package_use["sys-libs/D:1"], ["flag"]);
    assert_eq!(
        rule_rows(&profile.package_accept_keywords),
        [
            ("sys-libs/B:1".into(), "x86".into()),
            ("sys-libs/C:1".into(), "x86".into()),
            ("sys-libs/D:1".into(), "x86".into()),
        ]
    );

    let repository = repositories.get("test_repo").unwrap();
    assert_eq!(repository.package_mask, ["sys-libs/A:1"]);
    assert_eq!(repository.use_policy.len(), 1);
    assert_eq!(
        rule_rows(&repository.use_policy[0].package_use),
        [("sys-libs/A:1".into(), "flag".into())]
    );
    assert_eq!(
        repositories
            .effective_masks("test_repo", &profile.policy())
            .unwrap()
            .package_mask,
        [
            "sys-libs/A:1",
            "sys-libs/B:1",
            "sys-libs/C:1",
            "sys-libs/D:1",
        ]
    );

    write(repo.join("metadata/layout.conf"), "");
    write(profiles.join("eapi"), "9-pre1\n");
    let profile = StackedProfile::from_dir(&selected).unwrap();
    assert_eq!(profile.profile_eapis, ["9-pre1", "9-pre1"]);
}

// Portage source:
// research/portage/lib/portage/tests/resolver/test_profile_use_stable.py
#[test]
fn stable_use_layers_apply_only_to_stable_candidates_in_order() {
    let root = tempfile::tempdir().unwrap();
    let profile_dir = root.path().join("profile");
    write(profile_dir.join("eapi"), "9-pre1\n");
    write(profile_dir.join("package.use"), "app-misc/A -a d\n");
    write(
        profile_dir.join("package.use.stable"),
        "app-misc/A a -b -c f\n",
    );
    write(profile_dir.join("use.stable"), "a\nb\nc\ne\n");
    let user_config = root.path().join("etc/portage");
    write(
        user_config.join("package.accept_keywords"),
        "=app-misc/A-2 ~x86\n",
    );
    let profile = StackedProfile::from_dir(&profile_dir)
        .unwrap()
        .with_user_config(&user_config)
        .unwrap();

    let mut available = PackageDb::new();
    available.insert(
        "app-misc/A-1",
        metadata("8", &["x86"], &["a", "b", "c", "d", "e", "f"], ""),
    );
    available.insert(
        "app-misc/A-2",
        metadata("8", &["~x86"], &["a", "b", "c", "d", "e", "f"], ""),
    );
    available.insert(
        "app-misc/B-1",
        metadata("8", &["x86"], &[], "=app-misc/A-1[a,-b,-c,d,e,f]"),
    );
    available.insert(
        "app-misc/C-1",
        metadata("8", &["x86"], &[], "=app-misc/A-2[-a,-b,-c,d,-e,-f]"),
    );
    let params = ResolveParams::default()
        .with_arch("x86")
        .with_profile_policy(profile.policy());
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, params);

    assert_eq!(
        resolver.selected_use("app-misc/A-1").unwrap(),
        ["a", "d", "e", "f"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert_eq!(
        resolver.selected_use("app-misc/A-2").unwrap(),
        ["d"].into_iter().map(str::to_string).collect()
    );
    let stable = resolver.resolve(&["app-misc/B"]);
    assert!(stable.is_success(), "{:?}", stable.error);
    assert_eq!(stable.mergelist, ["app-misc/A-1", "app-misc/B-1"]);
    let unstable = resolver.resolve(&["app-misc/C"]);
    assert!(unstable.is_success(), "{:?}", unstable.error);
    assert_eq!(unstable.mergelist, ["app-misc/A-2", "app-misc/C-1"]);
}

// Portage source:
// research/portage/lib/portage/tests/resolver/test_profile_package_set.py
#[test]
fn profile_set_format_stacks_removals_and_protects_depclean_roots() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let parent = repo.join("profiles/default/linux");
    let selected = parent.join("x86");
    write(
        repo.join("metadata/layout.conf"),
        "profile-formats = profile-set\n",
    );
    write(parent.join("eapi"), "5\n");
    write(
        parent.join("packages"),
        "*sys-libs/A\napp-misc/A\napp-misc/B\napp-misc/C\n",
    );
    write(selected.join("eapi"), "5\n");
    write(selected.join("parent"), "..\n");
    write(selected.join("packages"), "-app-misc/B\n");
    let profile = StackedProfile::from_dir(&selected).unwrap();

    assert_eq!(profile.system_set, ["sys-libs/A"]);
    assert_eq!(
        profile.profile_set,
        ["sys-libs/A", "app-misc/A", "app-misc/C"]
    );

    let mut available = PackageDb::new();
    let mut installed = PackageDb::new();
    for cpv in [
        "sys-libs/A-1",
        "app-misc/A-1",
        "app-misc/B-1",
        "app-misc/C-1",
    ] {
        available.insert(cpv, metadata("5", &["x86"], &[], ""));
        installed.insert(cpv, metadata("5", &["x86"], &[], ""));
    }
    let roots: Vec<&str> = profile.profile_set.iter().map(String::as_str).collect();
    let resolver = Resolver::new(
        &available,
        &installed,
        ResolveParams::default().with_update(true).with_deep(true),
    );
    let world = resolver.resolve(&roots);
    assert!(world.is_success(), "{:?}", world.error);
    assert!(world.mergelist.is_empty());
    assert_eq!(resolver.depclean(&roots), ["app-misc/B-1"]);
}
