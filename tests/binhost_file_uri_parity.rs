//! Binhosts named by a file:// URI (bintree.py, BinpkgFetcher.py,
//! binrepo/config.py): read directly whatever FETCHCOMMAND says, kept in
//! ${EPREFIX}/var/cache/binhost/<name> without PORTAGE_BINHOST, with the
//! global binrepos.conf's verify-signature default, whose gpkg-only rule
//! leaves remote XPAK packages out.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use diverge::binrepo::{acquire_package, load_binrepos};
use diverge::manifest::checksum_str;
use diverge::session::Session;

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn write_binhost(root: &Path, package: &[u8]) {
    let relative = "app-misc/hello-1.gpkg.tar";
    write(&root.join(relative), package);
    write(
        &root.join("Packages"),
        format!(
            "VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 1\n\nCPV: app-misc/hello-1\nPATH: {relative}\nSIZE: {}\nSHA512: {}\n\n",
            package.len(),
            checksum_str(package, "SHA512").unwrap(),
        )
        .as_bytes(),
    );
}

// _populate_remote_repo opens a file:// index itself (bintree.py:1544-1554)
// and BinpkgFetcher copies a file:// package with a FileCopier
// (BinpkgFetcher.py:101-121): FETCHCOMMAND never runs for them.
#[test]
fn file_binhost_is_read_directly_whatever_fetchcommand_says() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    write_binhost(&binhost, b"local package\n");
    write(
        &root.path().join("etc/portage/binrepos.conf"),
        format!("[local]\nsync-uri = file://{}\n", binhost.display()).as_bytes(),
    );
    let variables = HashMap::from([
        (
            "FETCHCOMMAND".to_string(),
            "false ${URI} ${FILE}".to_string(),
        ),
        (
            "RESUMECOMMAND".to_string(),
            "false ${URI} ${FILE}".to_string(),
        ),
    ]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();

    let path = acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir"))
        .unwrap()
        .unwrap();

    assert_eq!(fs::read(path).unwrap(), b"local package\n");
}

// BinRepoConfigLoader (binrepo/config.py:161-168): only without
// PORTAGE_BINHOST does a repository with no location get
// ${EPREFIX}/var/cache/binhost/<name>; an explicit location stays.
#[test]
fn binrepos_get_the_binhost_cache_location_only_without_portage_binhost() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("etc/portage/binrepos.conf"),
        b"[plain]\nsync-uri = file:///srv/plain\n\n[placed]\nsync-uri = file:///srv/placed\nlocation = /srv/cache\n",
    );

    let repos = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap();
    let location = |name: &str| {
        repos
            .iter()
            .find(|repo| repo.name == name)
            .and_then(|repo| repo.location.clone())
    };
    assert_eq!(
        location("plain"),
        Some(root.path().join("var/cache/binhost/plain"))
    );
    assert_eq!(location("placed"), Some("/srv/cache".into()));

    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        "file:///srv/other".to_string(),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    assert!(
        repos
            .iter()
            .find(|repo| repo.name == "plain")
            .unwrap()
            .location
            .is_none()
    );
}

// get_local_repo_location (bintree.py:2742-2755): a location equal to
// PKGDIR behaves as unset, so the package goes into PKGDIR.
#[test]
fn a_binhost_location_equal_to_pkgdir_fetches_into_pkgdir() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    let pkgdir = root.path().join("pkgdir");
    write_binhost(&binhost, b"package\n");
    write(
        &root.path().join("etc/portage/binrepos.conf"),
        format!(
            "[local]\nsync-uri = file://{}\nlocation = {}/\n",
            binhost.display(),
            pkgdir.display()
        )
        .as_bytes(),
    );
    let repos = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap();

    let path = acquire_package(&repos, "app-misc/hello-1", &pkgdir)
        .unwrap()
        .unwrap();

    assert_eq!(path, pkgdir.join("app-misc/hello-1.gpkg.tar"));
}

// bintree.populate reads the global binrepos.conf before the user's
// (bintree.py:933-950); cnf/binrepos.conf sets verify-signature = true in
// [DEFAULT], which a repository's own setting overrides.
#[test]
fn global_binrepos_conf_defaults_apply_before_the_users() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("usr/share/portage/config/binrepos.conf"),
        b"[DEFAULT]\nverify-signature = true\n",
    );
    write(
        &root.path().join("etc/portage/binrepos.conf"),
        b"[signed]\nsync-uri = file:///srv/signed\n\n[open]\nsync-uri = file:///srv/open\nverify-signature = false\n",
    );

    let repos = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap();
    let verify = |name: &str| {
        repos
            .iter()
            .find(|repo| repo.name == name)
            .unwrap()
            .verify_signature
    };
    assert!(verify("signed"));
    assert!(!verify("open"));
}

fn xpak_binhost_root(root: &Path, verify_signature: &str) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), b"gentoo\n");
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()).as_bytes(),
    );
    write(
        &root.join("etc/portage/make.conf"),
        b"ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );
    write(
        &root.join("usr/share/portage/config/binrepos.conf"),
        b"[DEFAULT]\nverify-signature = true\n",
    );
    let binhost = root.join("binhost");
    write(
        &binhost.join("Packages"),
        b"VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 2\n\n\
          CPV: app-misc/hello-1\nPATH: app-misc/hello/hello-1-1.xpak\nBUILD_ID: 1\nSLOT: 0\nEAPI: 8\nKEYWORDS: amd64\n\n\
          CPV: app-misc/hello-1\nPATH: app-misc/hello/hello-1-2.xpak\nBUILD_ID: 2\nSLOT: 0\nEAPI: 8\nKEYWORDS: amd64\n\n",
    );
    write(
        &root.join("etc/portage/binrepos.conf"),
        format!(
            "[test_binhost]\nsync-uri = file://{}\n{verify_signature}",
            binhost.display()
        )
        .as_bytes(),
    );
}

// _populate_remote_repo with gpkg_only (bintree.py:1395, 1837-1859): a
// binhost that verifies signatures leaves its XPAK packages out and says so
// once, from run_action's bintree.populate, before the action
// (actions.py:3997-4035).
#[test]
fn a_verifying_binhost_ignores_its_xpak_packages_with_one_warning() {
    let root = tempfile::tempdir().unwrap();
    xpak_binhost_root(root.path(), "");
    let session = Session::load(root.path(), root.path()).unwrap();

    let (_, stderr, _) =
        session.dispatch_streams_status(&diverge::parse(["-p", "-g", "app-misc/hello"]).unwrap());

    let binhost = root.path().join("binhost");
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.contains("Remote XPAK binpkgs"))
            .collect::<Vec<_>>(),
        [format!(
            "[test_binhost] Remote XPAK binpkgs in 'file://{}' ignored: signatures are missing (FEATURES=binpkg-request-signature or verify-signature in binrepos.conf).",
            binhost.display()
        )]
    );
}

#[test]
fn a_binhost_without_signature_checks_keeps_its_xpak_packages() {
    let root = tempfile::tempdir().unwrap();
    xpak_binhost_root(root.path(), "verify-signature = false\n");
    let session = Session::load(root.path(), root.path()).unwrap();

    let (_, stderr, _) =
        session.dispatch_streams_status(&diverge::parse(["-p", "-g", "app-misc/hello"]).unwrap());

    assert!(!stderr.contains("Remote XPAK binpkgs"), "{stderr}");
}
