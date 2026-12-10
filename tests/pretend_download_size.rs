//! The download sizes `emerge --pretend --verbose` shows, from
//! `portdbapi.getfetchsizes` (`lib/portage/dbapi/porttree.py:956-1034`).
//! Checked against emerge 3.0.83 on this fixture.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn dist(name: &str, size: u64) -> String {
    let digest = "0".repeat(128);
    format!("DIST {name} {size} BLAKE2B {digest} SHA512 {digest}\n")
}

/// getFetchMap evaluates SRC_URI with `use_reduce(uselist=useflags)`
/// (porttree.py:1730-1736), so an ARCH conditional like thunderbird-bin's
/// `amd64? ( ... )` counts when the profile forces the arch flag, though
/// the flag is implicit IUSE rather than declared. A DISTDIR file whose
/// size is not the Manifest's counts as nothing, a `.__download__` partial
/// file counts as downloaded bytes (porttree.py:991-1030).
#[test]
fn sizes_follow_getfetchsizes_for_arch_conditionals_and_partial_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/test");
    write(&repo.join("profiles/repo_name"), b"test\n");
    write(&repo.join("profiles/categories"), b"app-misc\n");
    write(
        &repo.join("app-misc/a/a-1.ebuild"),
        b"EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"-* amd64\"\n\
          SRC_URI=\"amd64? ( https://example.org/a.tar -> a_x86_64-1.tar )\"\n",
    );
    write(
        &repo.join("app-misc/a/Manifest"),
        dist("a_x86_64-1.tar", 2_048_000).as_bytes(),
    );
    write(
        &repo.join("app-misc/b/b-1.ebuild"),
        b"EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"-* amd64\"\n\
          SRC_URI=\"https://example.org/b.tar https://example.org/c.tar\"\n",
    );
    write(
        &repo.join("app-misc/b/Manifest"),
        (dist("b.tar", 2_048_000) + &dist("c.tar", 4_096_000)).as_bytes(),
    );
    write(
        &root.join("etc/portage/repos.conf"),
        format!(
            "[DEFAULT]\nmain-repo = test\n[test]\nlocation = {}\n",
            repo.display()
        )
        .as_bytes(),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        b"ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nUSE_EXPAND_UNPREFIXED=\"ARCH\"\n\
          USE_EXPAND_IMPLICIT=\"ARCH\"\nUSE_EXPAND_VALUES_ARCH=\"amd64 x86\"\n",
    );
    write(&root.join("etc/portage/make.profile/use.force"), b"amd64\n");
    write(
        &root.join("etc/portage/make.conf"),
        b"DISTDIR=\"/var/cache/distfiles\"\n",
    );
    let distdir = root.join("var/cache/distfiles");
    write(&distdir.join("b.tar"), &vec![b'x'; 1_024_000]);
    write(&distdir.join("c.tar.__download__"), &vec![b'x'; 1_024_000]);

    let session = Session::load(root, root).unwrap();
    let (stdout, _) = session
        .pretend_streams(&EmergeRequest::parse(["-pv", "app-misc/a", "app-misc/b"]).unwrap());
    assert!(stdout.contains("app-misc/a-1::test  2000 KiB"), "{stdout}");
    assert!(stdout.contains("app-misc/b-1::test  5000 KiB"), "{stdout}");
    assert!(stdout.contains("Size of downloads: 7000 KiB"), "{stdout}");
}
