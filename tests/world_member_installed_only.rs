//! depgraph._resolve for a @selected/@world member no visible ebuild
//! satisfies (_emerge/depgraph.py:5541-5652): `_select_package` returns the
//! installed package, which outside selective mode goes to
//! `_missing_args` and `_unsatisfied_deps_for_display` and stays in the
//! graph, so --deep still walks its dependencies; `_show_unsatisfied_dep`
//! names the SetArg chain (:7095-7107).

use std::fs;
use std::path::Path;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn session(root: &Path) -> diverge::session::Session {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (cpv, metadata) in [
        (
            "app-misc/bar-2",
            "EAPI=8\nSLOT=0\nKEYWORDS=~amd64\nRDEPEND=app-misc/dep\n",
        ),
        ("app-misc/dep-1", "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n"),
    ] {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let package = cp.rsplit_once('/').unwrap().1;
        write(
            &repo.join(cp).join(format!("{package}-{version}.ebuild")),
            metadata,
        );
        write(&repo.join("metadata/md5-cache").join(cpv), metadata);
    }
    let vdb = root.join("var/db/pkg/app-misc/bar-2");
    for (key, value) in [
        ("SLOT", "0"),
        ("EAPI", "8"),
        ("repository", "gentoo"),
        ("COUNTER", "1"),
        ("CONTENTS", ""),
        ("RDEPEND", "app-misc/dep"),
    ] {
        write(&vdb.join(key), &format!("{value}\n"));
    }
    write(&root.join("var/lib/portage/world"), "app-misc/bar\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    diverge::session::Session::load(root, root).unwrap()
}

#[test]
fn a_world_member_without_a_visible_ebuild_keeps_its_installed_package() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(dir.path());

    let (stdout, stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["-p", "--deep", "@world"]).unwrap());

    assert_eq!(status, Some(0));
    assert!(
        stdout.contains("[ebuild  N     ] app-misc/dep-1"),
        "{stdout}"
    );
    assert!(
        stderr.contains(
            "!!! Ebuilds for the following packages are either all\n\
             !!! masked or don't exist:\napp-misc/bar\n"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "- app-misc/bar-2::gentoo (masked by: ~amd64 keyword)\n\n\
             (dependency required by \"@selected\" [set])\n\
             (dependency required by \"@world\" [argument])\n"
        ),
        "{stderr}"
    );
}

#[test]
fn without_deep_the_installed_world_member_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(dir.path());

    let (stdout, stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["-p", "@world"]).unwrap());

    assert_eq!(status, Some(0));
    assert!(!stdout.contains("app-misc/dep-1"), "{stdout}");
    assert!(
        stderr.contains("(dependency required by \"@selected\" [set])"),
        "{stderr}"
    );
}

/// depgraph.py:5541-5575: with no ebuild at all for the @selected member,
/// `_select_package` still returns the installed package; the atom goes to
/// `_missing_args` and the installed package enters the graph, so
/// `--update --deep` walks its (USE-conditional, built USE) dependencies.
/// Only `if not pkg:` (:5581, :5618-5619) skips the graph.
#[test]
fn a_world_member_without_any_ebuild_still_walks_its_installed_deps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    let metadata = "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n";
    write(&repo.join("app-misc/dep/dep-1.ebuild"), metadata);
    write(&repo.join("metadata/md5-cache/app-misc/dep-1"), metadata);
    let vdb = root.join("var/db/pkg/app-misc/bar-2");
    for (key, value) in [
        ("SLOT", "0"),
        ("EAPI", "8"),
        ("repository", "gentoo"),
        ("COUNTER", "1"),
        ("CONTENTS", ""),
        ("IUSE", "foo"),
        ("USE", "foo"),
        ("RDEPEND", "foo? ( app-misc/dep )"),
    ] {
        write(&vdb.join(key), &format!("{value}\n"));
    }
    write(&root.join("var/lib/portage/world"), "app-misc/bar\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    let session = diverge::session::Session::load(root, root).unwrap();

    let (stdout, stderr, status) = session
        .dispatch_streams_status(&diverge::parse(["-p", "--update", "--deep", "@world"]).unwrap());

    assert_eq!(status, Some(0));
    assert!(
        stdout.contains("[ebuild  N     ] app-misc/dep-1"),
        "{stdout}"
    );
    assert!(
        stderr.contains(
            "!!! Ebuilds for the following packages are either all\n\
             !!! masked or don't exist:\napp-misc/bar\n"
        ),
        "{stderr}"
    );
}

/// find_existing_node (depgraph.py:8223-8260): app-misc/core's
/// `media-libs/libpng` is satisfied by the libpng-2 node already in the
/// graph (slot 0, the highest visible ebuild's slot), not by the installed
/// libpng-2-r1 in slot 2, so --deep never walks libpng-2-r1's dependencies.
#[test]
fn a_graph_node_in_another_slot_wins_over_the_installed_match() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (cpv, metadata) in [
        ("media-libs/libpng-2", "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n"),
        (
            "media-libs/libpng-2-r1",
            "EAPI=8\nSLOT=2\nKEYWORDS=~amd64\nRDEPEND=sys-apps/qux\n",
        ),
        (
            "app-misc/core-2",
            "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nRDEPEND=media-libs/libpng\n",
        ),
        ("sys-apps/qux-3", "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n"),
    ] {
        let (cp, _) = cpv
            .split_once("-2")
            .or_else(|| cpv.split_once("-3"))
            .unwrap();
        let package = cp.rsplit_once('/').unwrap().1;
        let version = &cpv[cp.len() + 1..];
        write(
            &repo.join(cp).join(format!("{package}-{version}.ebuild")),
            metadata,
        );
        write(&repo.join("metadata/md5-cache").join(cpv), metadata);
    }
    let vdb = root.join("var/db/pkg/media-libs/libpng-2-r1");
    for (key, value) in [
        ("SLOT", "2"),
        ("EAPI", "8"),
        ("repository", "gentoo"),
        ("COUNTER", "1"),
        ("CONTENTS", ""),
        ("RDEPEND", "sys-apps/qux"),
    ] {
        write(&vdb.join(key), &format!("{value}\n"));
    }
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    let session = diverge::session::Session::load(root, root).unwrap();

    let (stdout, _, status) = session.dispatch_streams_status(
        &diverge::parse(["-p", "--deep", "media-libs/libpng:0", "app-misc/core"]).unwrap(),
    );

    assert_eq!(status, Some(0));
    assert!(stdout.contains("media-libs/libpng-2 [2-r1]"), "{stdout}");
    assert!(stdout.contains("app-misc/core-2"), "{stdout}");
    assert!(!stdout.contains("sys-apps/qux"), "{stdout}");
}
