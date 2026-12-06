//! Session coverage for Portage's local custom profile layer.
//!
//! Reference:
//! - `research/portage/lib/portage/package/ebuild/_config/LocationsManager.py`
//! - `research/portage/lib/portage/package/ebuild/config.py` (`package.provided`)

use std::fs;
use std::path::{Path, PathBuf};

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: impl AsRef<Path>, contents: &str) {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn add_ebuild(repo: &Path, cp: &str, version: &str, metadata: &str) {
    let (category, package) = cp.split_once('/').unwrap();
    write(
        repo.join(category)
            .join(package)
            .join(format!("{package}-{version}.ebuild")),
        metadata,
    );
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    write(repo.join("profiles/repo_name"), "gentoo\n");
    write(
        root.path().join("etc/portage/repos.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = gentoo\n[gentoo]\nlocation = {}\n",
            repo.display()
        ),
    );
    write(root.path().join("etc/portage/make.profile/eapi"), "6\n");
    write(
        root.path().join("etc/portage/make.profile/make.defaults"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );
    (root, repo)
}

#[test]
fn custom_profile_stacks_use_force_and_mask_after_selected_profile() {
    let (root, repo) = fixture();
    let selected = root.path().join("etc/portage/make.profile");
    let custom = root.path().join("etc/portage/profile");
    write(selected.join("use.force"), "base-force\nremoved-force\n");
    write(selected.join("use.mask"), "base-mask\nremoved-mask\n");
    write(
        custom.join("use.force/00-local"),
        "-removed-force\n-ordered-force\ncustom-force\n",
    );
    write(custom.join("use.force/10-local"), "ordered-force\n");
    write(
        custom.join("use.mask/00-local"),
        "-removed-mask\ncustom-mask\n",
    );
    write(
        custom.join("package.use.force/local/00-local"),
        "app-misc/consumer package-force\n",
    );
    write(
        custom.join("package.use.mask/00-local"),
        "app-misc/consumer package-mask\n",
    );
    write(
        root.path().join("etc/portage/make.conf"),
        "USE=\"base-mask removed-mask custom-mask package-mask\"\n",
    );

    add_ebuild(
        &repo,
        "app-misc/consumer",
        "1",
        r#"EAPI=8
SLOT=0
KEYWORDS="amd64"
IUSE="base-force removed-force base-mask removed-mask custom-force custom-mask ordered-force package-force package-mask"
RDEPEND="
    base-force? ( dev-libs/base-force )
    removed-force? ( dev-libs/removed-force )
    base-mask? ( dev-libs/base-mask )
    removed-mask? ( dev-libs/removed-mask )
    custom-force? ( dev-libs/custom-force )
    custom-mask? ( dev-libs/custom-mask )
    ordered-force? ( dev-libs/ordered-force )
    package-force? ( dev-libs/package-force )
    package-mask? ( dev-libs/package-mask )
"
"#,
    );
    for package in [
        "base-force",
        "removed-force",
        "base-mask",
        "removed-mask",
        "custom-force",
        "custom-mask",
        "ordered-force",
        "package-force",
        "package-mask",
    ] {
        add_ebuild(
            &repo,
            &format!("dev-libs/{package}"),
            "1",
            "EAPI=8\nSLOT=0\nKEYWORDS=\"amd64\"\n",
        );
    }

    let session = Session::load(root.path(), root.path()).unwrap();
    let profile = session.profile.as_ref().unwrap();
    assert_eq!(profile.profile_eapis, ["6", "0"]);
    assert_eq!(
        profile.use_force,
        ["base-force", "custom-force", "ordered-force"]
    );
    assert_eq!(profile.use_mask, ["base-mask", "custom-mask"]);

    let request = EmergeRequest::parse(["app-misc/consumer"]).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert!(outcome.mergelist.contains(&"dev-libs/base-force-1".into()));
    assert!(
        outcome
            .mergelist
            .contains(&"dev-libs/custom-force-1".into())
    );
    assert!(
        outcome
            .mergelist
            .contains(&"dev-libs/removed-mask-1".into())
    );
    assert!(
        outcome
            .mergelist
            .contains(&"dev-libs/ordered-force-1".into())
    );
    assert!(
        outcome
            .mergelist
            .contains(&"dev-libs/package-force-1".into())
    );
    assert!(
        !outcome
            .mergelist
            .contains(&"dev-libs/removed-force-1".into())
    );
    assert!(!outcome.mergelist.contains(&"dev-libs/base-mask-1".into()));
    assert!(!outcome.mergelist.contains(&"dev-libs/custom-mask-1".into()));
    assert!(
        !outcome
            .mergelist
            .contains(&"dev-libs/package-mask-1".into())
    );
}

#[test]
fn custom_profile_package_provided_satisfies_update_dependencies() {
    let (root, repo) = fixture();
    write(
        root.path()
            .join("etc/portage/make.profile/package.provided"),
        "dev-libs/removed-provider-1\n",
    );
    write(
        root.path()
            .join("etc/portage/profile/package.provided/00-local"),
        "-dev-libs/removed-provider-1\ndev-libs/external-1\n",
    );
    add_ebuild(
        &repo,
        "app-misc/consumer",
        "1",
        "EAPI=8\nSLOT=0\nKEYWORDS=\"amd64\"\nRDEPEND=\">=dev-libs/external-1\"\n",
    );
    add_ebuild(
        &repo,
        "dev-libs/external",
        "2",
        "EAPI=8\nSLOT=0\nKEYWORDS=\"amd64\"\n",
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    assert_eq!(
        session.profile.as_ref().unwrap().package_provided(),
        ["dev-libs/external-1"]
    );

    let request =
        EmergeRequest::parse(["--update", "--deep", "--newuse", "app-misc/consumer"]).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, ["app-misc/consumer-1"]);
}
