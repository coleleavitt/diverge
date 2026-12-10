//! Binhosts named by a file:// URI (bintree.py, BinpkgFetcher.py,
//! binrepo/config.py): read directly whatever FETCHCOMMAND says, kept in
//! ${EPREFIX}/var/cache/binhost/<name> without PORTAGE_BINHOST, with the
//! global binrepos.conf's verify-signature default, whose gpkg-only rule
//! leaves remote XPAK packages out.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use diverge::binrepo::{acquire_package, in_emerge_run, load_binrepos, populate_remote_index};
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

// Binpkg._unpack_metadata verifies the package after it is fetched: an
// unsigned gpkg from a binhost that verifies signatures fails there, with
// gpkg's checksum_helper.show_gpg_error report on stderr (gpkg.py:540-588)
// and ">>> Extracting info" / "!!! Error extracting '<path>', GnuPG
// verification failed" in the package's build log (Binpkg.py:345-349,
// 458-470), which Scheduler.merge shows for the one failed package in
// background mode.
#[cfg(unix)]
#[test]
fn an_unsigned_package_from_a_verifying_binhost_fails_to_extract() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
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
    let gpg_home = root.join("gnupg");
    fs::create_dir_all(&gpg_home).unwrap();
    fs::set_permissions(
        &gpg_home,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    write(
        &root.join("etc/portage/make.conf"),
        format!(
            "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nFEATURES=\"-binpkg-signing\"\nBINPKG_GPG_VERIFY_GPG_HOME={}\n",
            gpg_home.display()
        )
        .as_bytes(),
    );
    let binhost = root.join("binhost");
    diverge::binrepo::emit_gpkg(
        &binhost,
        diverge::gpkg::Gpkg::new(
            std::collections::BTreeMap::from([
                ("CATEGORY".to_string(), b"app-misc\n".to_vec()),
                ("PF".to_string(), b"hello-1\n".to_vec()),
                ("SLOT".to_string(), b"0\n".to_vec()),
                ("EAPI".to_string(), b"8\n".to_vec()),
                ("KEYWORDS".to_string(), b"amd64\n".to_vec()),
            ]),
            image_tar(),
        ),
        &diverge::binrepo::BinpkgEmitOptions::default(),
    )
    .unwrap();
    write(
        &root.join("usr/share/portage/config/binrepos.conf"),
        b"[DEFAULT]\nverify-signature = true\n",
    );
    write(
        &root.join("etc/portage/binrepos.conf"),
        format!("[test_binhost]\nsync-uri = file://{}\n", binhost.display()).as_bytes(),
    );
    let session = Session::load(root, root).unwrap();

    let (stdout, stderr, status) = session.dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "-G", "app-misc/hello"]).unwrap(),
    );

    let package = root.join("var/cache/binhost/test_binhost/app-misc/hello-1.gpkg.tar");
    assert!(
        stdout.contains(&format!(
            ">>> Emerging binary (1 of 1) app-misc/hello-1::gentoo\n\
             >>> Failed to emerge app-misc/hello-1 for {}/, Log file:\n",
            root.display()
        )),
        "{stdout}"
    );
    assert!(
        stdout.ends_with(&format!(
            ">>> Extracting info\n!!! Error extracting '{}', GnuPG verification failed\n",
            package.display()
        )),
        "{stdout}"
    );
    assert!(
        stderr.starts_with(
            " * Binary package is not usable (verification failed):\n * \x20Summary:\n\
             \x20* \tbinpkg appears unsigned (missing any signature)\n * \n * \x20Raw GnuPG output:\n"
        ),
        "{stderr}"
    );
    assert!(stderr.contains(" * \t[GNUPG:] NODATA"), "{stderr}");
    assert_eq!(status, Some(1));
    assert!(!root.join("var/db/pkg/app-misc/hello-1").exists());
}

fn image_tar() -> Vec<u8> {
    let mut image = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut image);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        header.set_cksum();
        builder
            .append_data(&mut header, "image", std::io::empty())
            .unwrap();
        builder.finish().unwrap();
    }
    image
}

// _populate_remote_repo: a frozen binhost uses its cached index only when
// that has a TIMESTAMP (bintree.py:1500, 1510-1513); with none cached the
// index is read from the binhost.
#[test]
fn a_frozen_binhost_without_a_cached_index_reads_the_binhost() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    write_binhost(&binhost, b"package\n");
    write(
        &root.path().join("etc/portage/binrepos.conf"),
        format!(
            "[DEFAULT]\nfrozen = yes\n\n[local]\nsync-uri = {}\n",
            binhost.display()
        )
        .as_bytes(),
    );
    let repos = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap();
    assert!(repos[0].frozen);

    let index = diverge::binrepo::load_repository_index(
        &repos[0],
        diverge::binrepo::IndexRefresh::IfExpired,
    )
    .unwrap();

    assert_eq!(index.packages.len(), 1);
}

// _populate_remote_repo reads an http(s) index itself, with
// If-Modified-Since, when the binrepos.conf entry has no fetchcommand
// (`repo.fetchcommand is None`, bintree.py:1544-1561); make.conf's
// FETCHCOMMAND is used for the index only when it cannot (:1658-1666), and
// for the packages.
#[test]
fn only_a_binrepos_conf_fetchcommand_fetches_the_index() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("etc/portage/binrepos.conf"),
        b"[plain]\nsync-uri = https://binhost.invalid/a\n\n\
          [own]\nsync-uri = https://binhost.invalid/b\nfetchcommand = curl -o ${DISTDIR}/${FILE} ${URI}\n",
    );
    let variables = HashMap::from([(
        "FETCHCOMMAND".to_string(),
        "wget -O ${DISTDIR}/${FILE} ${URI}".to_string(),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let repo = |name: &str| repos.iter().find(|repo| repo.name == name).unwrap();

    assert_eq!(repo("plain").index_fetch_command, None);
    assert_eq!(
        repo("plain")
            .fetch_command
            .as_ref()
            .map(|argv| argv[0].as_str()),
        Some("wget")
    );
    assert_eq!(
        repo("own")
            .index_fetch_command
            .as_ref()
            .map(|argv| argv[0].as_str()),
        Some("curl")
    );
    assert_eq!(repo("own").fetch_command, repo("own").index_fetch_command);
}

// run_action populates the bintree once per emerge (actions.py:3997-4029,
// bintree.populate's `_populating` guard, bintree.py:893-894): within one
// run a binhost's index is read once, however many resolutions read it.
#[test]
fn a_binhost_index_is_read_once_per_emerge_run() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    write_binhost(&binhost, b"package\n");
    write(
        &root.path().join("etc/portage/binrepos.conf"),
        format!("[local]\nsync-uri = file://{}\n", binhost.display()).as_bytes(),
    );
    let repos = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap();
    let packages = || {
        populate_remote_index(&repos[0], true)
            .index
            .map(|index| index.packages.len())
    };
    let empty_index = || {
        write(
            &binhost.join("Packages"),
            b"VERSION: 0\nTIMESTAMP: 1710000001\nPACKAGES: 0\n\n",
        )
    };

    in_emerge_run(|| {
        assert_eq!(packages(), Some(1));
        empty_index();
        assert_eq!(packages(), Some(1));
    });
    assert_eq!(packages(), Some(0));
}
