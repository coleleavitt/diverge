//! Merging from binary packages (-k/-K): MergeListItem announces a binary
//! package as "Emerging binary" (_emerge/MergeListItem.py:60-63), and
//! Scheduler._check_manifests prints "Verifying ebuild manifests" only for a
//! merge list holding an ebuild, under FEATURES strict
//! (_emerge/Scheduler.py:837-881).

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use diverge::session::Session;

static EBUILD_ENV_LOCK: Mutex<()> = Mutex::new(());

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn package(repo: &Path, name: &str, rdepend: &str) {
    let metadata = format!("EAPI=8\nSLOT=0\nKEYWORDS=amd64\nRDEPEND={rdepend}\n");
    write(
        &repo.join(format!("app-misc/{name}/{name}-1.ebuild")),
        &format!("{metadata}S=\"${{WORKDIR}}\"\n"),
    );
    write(
        &repo.join(format!("metadata/md5-cache/app-misc/{name}-1")),
        &format!("{metadata}DEFINED_PHASES=-\n"),
    );
}

struct UnsafeEbuild;

impl UnsafeEbuild {
    fn enable() -> Self {
        // SAFETY: the tests of this binary hold EBUILD_ENV_LOCK while set.
        unsafe { std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1") };
        Self
    }
}

impl Drop for UnsafeEbuild {
    fn drop(&mut self) {
        // SAFETY: as in enable.
        unsafe { std::env::remove_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD") };
    }
}

/// A root whose app-misc/top-1 depends on app-misc/dep-1, with a binary
/// package of dep-1 built by `--buildpkgonly`.
fn binpkg_root(root: &Path, features: &str) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    package(&repo, "dep", "");
    package(&repo, "top", "app-misc/dep");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        &format!("ARCH=amd64\nACCEPT_KEYWORDS=amd64\nFEATURES=\"{features}\"\n"),
    );
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr, _) = session.dispatch_streams_status(
        &diverge::parse([
            "--quiet-build=y",
            "--buildpkgonly",
            "--nodeps",
            "app-misc/dep",
        ])
        .unwrap(),
    );
    assert!(
        root.join("var/cache/binpkgs/Packages").is_file(),
        "{stdout}{stderr}"
    );
}

fn merge(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr, _) =
        session.dispatch_streams_status(&diverge::parse(args.iter().copied()).unwrap());
    assert!(
        root.join("var/db/pkg/app-misc/dep-1").is_dir(),
        "{stdout}{stderr}"
    );
    stdout
}

#[cfg(unix)]
#[test]
fn usepkgonly_merge_of_a_binary_package_skips_the_manifest_check() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _allow = UnsafeEbuild::enable();
    binpkg_root(root, "strict -binpkg-signing");

    let stdout = merge(root, &["--quiet-build=y", "-K", "app-misc/dep"]);

    assert!(
        stdout.contains(">>> Emerging binary (1 of 1) app-misc/dep-1::gentoo\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("Verifying ebuild manifests"), "{stdout}");
    assert!(root.join("var/db/pkg/app-misc/dep-1").is_dir());
}

#[cfg(unix)]
#[test]
fn usepkg_merge_announces_binary_and_ebuild_packages_apart() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _allow = UnsafeEbuild::enable();
    binpkg_root(root, "strict -binpkg-signing");

    let stdout = merge(root, &["--quiet-build=y", "-k", "app-misc/top"]);

    assert!(
        stdout.contains(
            ">>> Verifying ebuild manifests\n\
             >>> Emerging binary (1 of 2) app-misc/dep-1::gentoo\n"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(">>> Emerging (2 of 2) app-misc/top-1::gentoo\n"),
        "{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn manifest_check_needs_features_strict() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _allow = UnsafeEbuild::enable();
    binpkg_root(root, "-binpkg-signing -strict");

    let stdout = merge(root, &["--quiet-build=y", "-k", "app-misc/top"]);

    assert!(!stdout.contains("Verifying ebuild manifests"), "{stdout}");
    assert!(
        stdout.contains(">>> Emerging binary (1 of 2) app-misc/dep-1::gentoo\n"),
        "{stdout}"
    );
}

// _resolve_in_process: `if not success: mydepgraph.display_problems();
// resolution.exit_code = 1` (actions.py:342-345): a real merge whose
// resolution fails prints what --pretend prints for it, and merges nothing.
#[test]
fn a_real_merge_that_fails_to_resolve_reports_like_pretend() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    package(&repo, "top", "app-misc/missing");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );
    let session = Session::load(root, root).unwrap();

    let merged = session
        .dispatch_streams_status(&diverge::parse(["--quiet-build=y", "app-misc/top"]).unwrap());
    let pretended =
        session.dispatch_streams_status(&diverge::parse(["-p", "app-misc/top"]).unwrap());

    assert!(
        merged
            .1
            .contains("emerge: there are no ebuilds to satisfy \"app-misc/missing\""),
        "{merged:?}"
    );
    assert!(
        merged
            .0
            .starts_with("Calculating dependencies ... done!\nDependency resolution took "),
        "{merged:?}"
    );
    assert_eq!(merged.1, pretended.1);
    assert!(!root.join("var/db/pkg/app-misc/top-1").exists());
}
