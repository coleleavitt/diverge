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

/// The gpkg --buildpkgonly made of app-misc/dep-1, decoded.
fn built_package(root: &Path) -> diverge::gpkg::Gpkg {
    let package = fs::read_dir(root.join("var/cache/binpkgs/app-misc"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().ends_with(".gpkg.tar"))
        .unwrap();
    diverge::gpkg::Gpkg::decode(&fs::read(package).unwrap()).unwrap()
}

// A binary package's metadata is its build-info directory
// (misc-functions.sh:597-645): what __dyn_install wrote
// (phase-functions.sh:731-784, FEATURES as config.features holds them,
// sorted, with "buildpkg" for --buildpkgonly, actions.py:3047-3051,
// 3978-3979), what _post_src_install_write_metadata adds (doebuild.py:
// 2734-2817: IUSE even when empty, BUILD_TIME) and SIZE (:3032-3041).
#[cfg(unix)]
#[test]
fn buildpkgonly_packs_the_build_info_directory() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _allow = UnsafeEbuild::enable();
    binpkg_root(root, "strict -binpkg-signing");

    let package = built_package(root);
    let value = |key: &str| package.metadata_str(key);
    assert_eq!(value("CATEGORY").as_deref(), Some("app-misc\n"));
    assert_eq!(value("PF").as_deref(), Some("dep-1\n"));
    assert_eq!(value("EAPI").as_deref(), Some("8\n"));
    assert_eq!(value("IUSE").as_deref(), Some("\n"));
    assert_eq!(value("USE").as_deref(), Some("\n"));
    assert_eq!(value("repository").as_deref(), Some("gentoo\n"));
    let features = value("FEATURES").unwrap();
    let features: Vec<&str> = features.split_whitespace().collect();
    let mut sorted = features.clone();
    sorted.sort_unstable();
    assert_eq!(features, sorted);
    assert!(features.contains(&"buildpkg"));
    for key in ["dep-1.ebuild", "environment.bz2", "SIZE", "BUILD_TIME"] {
        assert!(package.metadata.contains_key(key), "{key}");
    }
    assert!(!package.metadata.contains_key("CPV"));
}

// gpkg's tarfile writes only the permission bits as a member's mode
// (tarfile's _create_header: `info["mode"] & 0o7777`).
#[cfg(unix)]
#[test]
fn the_image_archive_holds_permission_bits_only() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _allow = UnsafeEbuild::enable();
    binpkg_root(root, "-binpkg-signing");

    let package = built_package(root);
    let mut archive = tar::Archive::new(package.image.as_slice());
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        assert_eq!(
            entry.header().mode().unwrap() & !0o7777,
            0,
            "{:?}",
            entry.path()
        );
    }
}

// --buildpkgonly packs what it builds: MergeListItem shows "Emerging" and
// PackageMerge shows nothing (PackageMerge._should_show_status,
// PackageMerge.py:13-18); the Packages header has no settings without a
// profile's IUSE_IMPLICIT (bintree.py:2372-2374).
#[cfg(unix)]
#[test]
fn buildpkgonly_shows_only_the_build() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _allow = UnsafeEbuild::enable();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    package(&repo, "dep", "");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nFEATURES=\"strict -binpkg-signing\"\n",
    );
    let session = Session::load(root, root).unwrap();

    let (stdout, _, _) = session.dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "--buildpkgonly", "app-misc/dep"]).unwrap(),
    );

    assert!(
        stdout.contains(
            ">>> Verifying ebuild manifests\n>>> Emerging (1 of 1) app-misc/dep-1::gentoo\n"
        ),
        "{stdout}"
    );
    assert!(!stdout.contains("Installing"), "{stdout}");
    assert!(!stdout.contains("Completed"), "{stdout}");
    assert!(!stdout.contains("built as binary"), "{stdout}");
    let index = fs::read_to_string(root.join("var/cache/binpkgs/Packages")).unwrap();
    let header = index.split("\n\n").next().unwrap();
    assert!(!header.contains("FEATURES"), "{header}");
    assert!(!header.contains("ACCEPT_KEYWORDS"), "{header}");
}

/// A root with app-misc/top-1 whose `key` names app-misc/dep (not
/// installed).
fn buildpkgonly_root(root: &Path, key: &str) -> Session {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    package(&repo, "dep", "");
    let metadata = format!("EAPI=8\nSLOT=0\nKEYWORDS=amd64\n{key}=app-misc/dep\n");
    write(
        &repo.join("app-misc/top/top-1.ebuild"),
        &format!("{metadata}S=\"${{WORKDIR}}\"\n"),
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/top-1"),
        &format!("{metadata}DEFINED_PHASES=-\n"),
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nFEATURES=\"-binpkg-signing\"\n",
    );
    Session::load(root, root).unwrap()
}

// _add_pkg_deps under --buildpkgonly without "deep": an ebuild's RDEPEND,
// PDEPEND and IDEPEND become "" (depgraph.py:4191-4198), so only the
// target is built and packed.
#[cfg(unix)]
#[test]
fn buildpkgonly_leaves_runtime_dependencies_out() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _allow = UnsafeEbuild::enable();
    let session = buildpkgonly_root(root, "RDEPEND");

    let (stdout, _, _) = session.dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "--buildpkgonly", "app-misc/top"]).unwrap(),
    );

    assert!(
        stdout.contains(">>> Emerging (1 of 1) app-misc/top-1::gentoo\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("app-misc/dep"), "{stdout}");

    // With --deep the runtime dependencies stay.
    let (stdout, _, _) = session.dispatch_streams_status(
        &diverge::parse(["-p", "--deep", "--buildpkgonly", "app-misc/top"]).unwrap(),
    );
    assert!(stdout.contains("app-misc/dep-1"), "{stdout}");
}

// _resolve's --buildpkgonly check (depgraph.py:5731-5746): a package to
// merge that a build-time dependency ties to another package to merge
// fails the run, which display_problems reports after the merge list
// (:11438-11447).
#[test]
fn buildpkgonly_refuses_build_dependencies_still_to_merge() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let session = buildpkgonly_root(root, "DEPEND");

    let (stdout, stderr, status) = session.dispatch_streams_status(
        &diverge::parse(["-p", "--buildpkgonly", "app-misc/top"]).unwrap(),
    );

    assert!(
        stdout.contains("[ebuild  N     ] app-misc/dep-1 \n[ebuild  N     ] app-misc/top-1 \n"),
        "{stdout}"
    );
    assert_eq!(
        stderr,
        "\n!!! --buildpkgonly requires all dependencies to be merged.\n\
         !!! Cannot merge requested packages. Merge deps and try again.\n\n"
    );
    assert_eq!(status, Some(1));
}

// Binpkg._unpack_metadata puts the package's metadata in its build-info
// (Binpkg.py:327-373) and its phases run build-info/<PF>.ebuild
// (:81-83), so a binary package merges without its ebuild; its vdb entry
// is that metadata, the repository and USE it was built with.
#[cfg(unix)]
#[test]
fn a_binary_package_merges_from_its_own_metadata() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _allow = UnsafeEbuild::enable();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    let metadata = "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nIUSE=ssl\n";
    let ebuild = repo.join("app-misc/dep/dep-1.ebuild");
    write(&ebuild, &format!("{metadata}S=\"${{WORKDIR}}\"\n"));
    write(
        &repo.join("metadata/md5-cache/app-misc/dep-1"),
        &format!("{metadata}DEFINED_PHASES=-\n"),
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    let make_conf = |use_flags: &str| {
        write(
            &root.join("etc/portage/make.conf"),
            &format!(
                "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nFEATURES=\"-binpkg-signing\"\nUSE=\"{use_flags}\"\n"
            ),
        );
    };
    make_conf("ssl");
    Session::load(root, root).unwrap().dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "--buildpkgonly", "app-misc/dep"]).unwrap(),
    );

    // --binpkg-respect-use=n takes the package as built, USE=ssl.
    make_conf("-ssl");
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr, status) = session.dispatch_streams_status(
        &diverge::parse([
            "--quiet-build=y",
            "-K",
            "--binpkg-respect-use=n",
            "app-misc/dep",
        ])
        .unwrap(),
    );
    assert_eq!(status, Some(0), "{stdout}{stderr}");
    let vdb = root.join("var/db/pkg/app-misc/dep-1");
    assert_eq!(fs::read_to_string(vdb.join("USE")).unwrap(), "ssl\n");
    fs::remove_dir_all(&vdb).unwrap();

    // Without the ebuild, the package's own metadata names its repository.
    fs::remove_file(&ebuild).unwrap();
    fs::remove_file(repo.join("metadata/md5-cache/app-misc/dep-1")).unwrap();
    make_conf("ssl");
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr, status) = session.dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "-K", "app-misc/dep"]).unwrap(),
    );
    assert_eq!(status, Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains(">>> Emerging binary (1 of 1) app-misc/dep-1::gentoo\n"),
        "{stdout}"
    );
    assert_eq!(
        fs::read_to_string(vdb.join("repository")).unwrap(),
        "gentoo\n"
    );
}

/// Scheduler._pkg_needs_pretend (Scheduler.py:938-944) reads the merge
/// task's own Package, so a binary package whose ebuild is gone still runs
/// its pkg_pretend, from its build-info with EMERGE_FROM and MERGE_TYPE
/// "binary" (_run_pkg_pretend_one, :1250-1263); --buildpkgonly runs it with
/// EMERGE_FROM=ebuild, MERGE_TYPE=buildonly (:1271-1273). A failure stops
/// the merge before any task (:1949-1969).
#[cfg(unix)]
#[test]
fn a_binary_package_without_its_ebuild_runs_its_pkg_pretend() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _allow = UnsafeEbuild::enable();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    let metadata = "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n";
    let ebuild = repo.join("app-misc/dep/dep-1.ebuild");
    write(
        &ebuild,
        &format!(
            "{metadata}S=\"${{WORKDIR}}\"\n\
             pkg_pretend() {{\n\
             \teinfo \"pretend ${{EMERGE_FROM}} ${{MERGE_TYPE}}\"\n\
             \t[[ ${{MERGE_TYPE}} == binary && -e \"${{EROOT}}/refuse\" ]] && die refused\n\
             }}\n"
        ),
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/dep-1"),
        &format!("{metadata}DEFINED_PHASES=pretend\n"),
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nFEATURES=\"-binpkg-signing\"\n",
    );
    let (stdout, stderr, status) = Session::load(root, root).unwrap().dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "--buildpkgonly", "app-misc/dep"]).unwrap(),
    );
    // pkg_pretend's own status (1, from the false `[[ ... ]]`) is dropped
    // by __ebuild_phase (phase-functions.sh:261-268): only die fails it.
    assert_eq!(status, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(" * pretend ebuild buildonly\n"), "{stdout}");
    fs::remove_file(&ebuild).unwrap();
    fs::remove_file(repo.join("metadata/md5-cache/app-misc/dep-1")).unwrap();

    // The binary's pkg_pretend runs and passes: the package merges.
    let (stdout, stderr, status) = Session::load(root, root).unwrap().dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "--oneshot", "-K", "app-misc/dep"]).unwrap(),
    );
    assert_eq!(status, Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains(
            ">>> Running pre-merge checks for app-misc/dep-1\n * pretend binary binary\n"
        ),
        "{stdout}"
    );
    let vdb = root.join("var/db/pkg/app-misc/dep-1");
    assert!(vdb.is_dir());
    fs::remove_dir_all(&vdb).unwrap();

    // It fails: nothing is merged and emerge exits 1.
    write(&root.join("refuse"), "");
    let (stdout, stderr, status) = Session::load(root, root).unwrap().dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "--oneshot", "-K", "app-misc/dep"]).unwrap(),
    );
    assert_eq!(status, Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("failed (pretend phase)"), "{stdout}");
    assert!(!vdb.exists());
}
