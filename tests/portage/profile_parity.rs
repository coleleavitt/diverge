//! Integration tests for profile parent-chain resolution and stacked settings.
//!
//! Reference:
//! - `research/portage/lib/portage/package/ebuild/_config/LocationsManager.py`
//!   (`_addProfile` parent-chain ordering)
//! - `research/portage/lib/portage/package/ebuild/config.py` (incremental
//!   stacking of `make.defaults`, `package.use`, `package.mask`)
//! - `research/portage/lib/portage/tests/ebuild/test_use_expand_incremental.py`
//! - `research/portage/lib/portage/tests/env/config/test_PackageKeywordsFile.py`
//! - `research/portage/lib/portage/tests/env/config/test_PackageMaskFile.py`
//! - `research/portage/lib/portage/tests/env/config/test_PackageUseFile.py`

use diverge::profile::{ProfileStack, StackedProfile};

use crate::fs_fixture::write;

/// Builds a base <- middle <- leaf profile chain in a tempdir and returns the
/// leaf directory path along with the tempdir guard.
fn three_level_tree() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    // base profile.
    write(
        &root.join("base/make.defaults"),
        "USE=\"foo bar\"\nARCH=\"x86\"\n",
    );
    write(&root.join("base/packages"), "*sys-apps/portage\n");
    write(&root.join("base/package.use"), "dev-libs/A foo\n");
    write(&root.join("base/package.mask"), "dev-libs/evil\n");

    // middle profile inherits base.
    write(&root.join("middle/parent"), "../base\n");
    write(&root.join("middle/make.defaults"), "USE=\"baz\"\n");
    write(&root.join("middle/package.use"), "dev-libs/A bar\n");

    // leaf profile inherits middle, removes a USE flag and unmasks.
    write(&root.join("leaf/parent"), "../middle\n");
    write(&root.join("leaf/make.defaults"), "USE=\"-bar qux\"\n");
    write(&root.join("leaf/package.mask"), "-dev-libs/evil\n");

    let leaf = root.join("leaf");
    (dir, leaf)
}

#[test]
fn parent_chain_orders_parents_before_children() {
    let (_guard, leaf) = three_level_tree();
    let stack = ProfileStack::resolve(&leaf).expect("resolve chain");
    let names: Vec<String> = stack
        .profiles
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["base", "middle", "leaf"]);
}

#[test]
fn make_defaults_use_is_incrementally_stacked() {
    let (_guard, leaf) = three_level_tree();
    let profile = StackedProfile::from_dir(&leaf).expect("load profile");
    // USE accumulates across the chain (incremental) and `-bar` removes bar.
    let resolved = profile.incremental_tokens("USE");
    let flags: std::collections::BTreeSet<&str> = resolved.iter().map(String::as_str).collect();
    assert!(flags.contains("foo"), "foo retained: {resolved:?}");
    assert!(flags.contains("baz"), "baz from middle: {resolved:?}");
    assert!(flags.contains("qux"), "qux from leaf: {resolved:?}");
    assert!(!flags.contains("bar"), "bar removed by -bar: {resolved:?}");
    // Non-incremental var: leaf chain keeps base's ARCH.
    assert_eq!(
        profile.variables.get("ARCH").map(String::as_str),
        Some("x86")
    );
}

#[test]
fn package_use_and_mask_stack_across_profiles() {
    let (_guard, leaf) = three_level_tree();
    let profile = StackedProfile::from_dir(&leaf).expect("load profile");

    // package.use for dev-libs/A accumulates foo (base) + bar (middle).
    let a_flags = profile
        .package_use
        .get("dev-libs/A")
        .expect("dev-libs/A use");
    assert!(a_flags.contains(&"foo".to_string()));
    assert!(a_flags.contains(&"bar".to_string()));

    // package.mask: base masks dev-libs/evil, leaf unmasks it -> empty.
    assert!(
        !profile.package_mask.contains(&"dev-libs/evil".to_string()),
        "mask removed by -dev-libs/evil: {:?}",
        profile.package_mask
    );

    // system set picks up the *-prefixed packages line.
    assert!(profile.system_set.contains(&"sys-apps/portage".to_string()));
}

#[test]
fn empty_parent_file_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let leaf = dir.path().join("leaf");
    write(&leaf.join("parent"), "\n# only a comment\n");
    let err = ProfileStack::resolve(&leaf).expect_err("empty parent must error");
    assert!(format!("{err}").contains("empty parent"), "got: {err}");
}

#[test]
fn missing_parent_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let leaf = dir.path().join("leaf");
    write(&leaf.join("parent"), "../does-not-exist\n");
    let err = ProfileStack::resolve(&leaf).expect_err("missing parent must error");
    assert!(format!("{err}").contains("not found"), "got: {err}");
}

#[test]
fn symlinked_profile_resolves_parents_from_target() {
    // Regression: make.profile is a symlink; its `parent` entries are relative
    // to the link TARGET, not the link path. (Reproduces the host crash where
    // parents resolved against /etc/portage/make.profile.)
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    // Real profile tree: repo/profiles/{base, default}.
    write(
        &root.join("repo/profiles/base/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    write(&root.join("repo/profiles/default/parent"), "../base\n");
    write(
        &root.join("repo/profiles/default/make.defaults"),
        "USE=\"x\"\n",
    );
    // The symlink an admin would have at /etc/portage/make.profile.
    let link = root.join("make.profile");
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("repo/profiles/default"), &link)
        .expect("symlink make.profile");

    let stack = ProfileStack::resolve(&link).expect("resolve via symlink");
    // base (the parent, resolved relative to the link target) is present.
    assert!(
        stack
            .profiles
            .iter()
            .any(|p| p.file_name().unwrap() == "base"),
        "parent resolved from target: {:?}",
        stack.profiles
    );
    let prof = StackedProfile::from_dir(&link).expect("stack via symlink");
    assert_eq!(
        prof.variables.get("ARCH").map(String::as_str),
        Some("amd64")
    );
}

#[test]
fn use_expand_values_stack_incrementally_across_profile_parents() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(
        &root.join("base/make.defaults"),
        "USE_EXPAND=PYTHON_TARGETS\nPYTHON_TARGETS=\"python2_7 python3_3\"\n",
    );
    write(
        &root.join("python34/make.defaults"),
        "PYTHON_TARGETS=python3_4\n",
    );
    write(&root.join("leaf/parent"), "../base\n../python34\n");
    write(
        &root.join("leaf/make.defaults"),
        "PYTHON_TARGETS=-python3_3\n",
    );

    let flags = StackedProfile::from_dir(root.join("leaf"))
        .expect("profile")
        .use_expand_flags();

    assert!(flags.contains(&"python_targets_python2_7".to_string()));
    assert!(flags.contains(&"python_targets_python3_4".to_string()));
    assert!(!flags.contains(&"python_targets_python3_3".to_string()));
}

#[test]
fn user_package_policy_files_load_atoms_and_values() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile_dir = dir.path().join("profile");
    let config_dir = dir.path().join("etc/portage");
    std::fs::create_dir_all(&profile_dir).unwrap();
    write(
        &config_dir.join("package.use"),
        "sys-apps/portage cdrom far boo flag blat\n",
    );
    write(
        &config_dir.join("package.mask"),
        "sys-apps/portage\ndev-libs/A\n",
    );
    write(
        &config_dir.join("package.accept_keywords"),
        "sys-apps/portage ~x86 amd64 -mips\n",
    );

    let profile = StackedProfile::from_dir(&profile_dir)
        .expect("profile")
        .with_user_config(&config_dir)
        .expect("user config");

    assert_eq!(
        profile.package_use.get("sys-apps/portage").unwrap(),
        &["cdrom", "far", "boo", "flag", "blat"]
    );
    assert_eq!(profile.package_mask, ["sys-apps/portage", "dev-libs/A"]);
    let keywords = &profile.package_accept_keywords[0];
    assert_eq!(keywords.atom.category, "sys-apps");
    assert_eq!(keywords.atom.package, "portage");
    assert_eq!(keywords.values, ["~x86", "amd64", "-mips"]);
}
