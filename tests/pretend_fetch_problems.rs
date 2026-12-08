//! `emerge -p --fetch-all-uri` shows no merge list (action_build returns
//! before display() only without the fetch options), but display_problems
//! still runs, and its skipped-update report starts with _show_merge_list
//! (_emerge/depgraph.py:1606-1610, 10644-10650), which displays the
//! serialized merge list.

use std::fs;
use std::path::Path;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn session(root: &Path, packages: &[(&str, &str)]) -> diverge::session::Session {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (cpv, extra) in packages {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let (cp, version) = if version.starts_with('r') {
            let (cp, base) = cp.rsplit_once('-').unwrap();
            (cp, format!("{base}-{version}"))
        } else {
            (cp, version.to_string())
        };
        let package = cp.rsplit_once('/').unwrap().1;
        let metadata = format!("EAPI=8\nSLOT=0\nKEYWORDS=amd64\n{extra}");
        write(
            &repo.join(cp).join(format!("{package}-{version}.ebuild")),
            &metadata,
        );
        write(&repo.join("metadata/md5-cache").join(cpv), &metadata);
    }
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
fn a_skipped_update_shows_the_merge_list_under_fetch_all_uri() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(
        dir.path(),
        &[
            ("app-misc/baz-1.5", ""),
            ("app-misc/baz-3", "DEPEND==app-misc/core-1.5\n"),
        ],
    );

    let (stdout, stderr, status) = session.dispatch_streams_status(
        &diverge::parse(["-p", "--fetch-all-uri", "app-misc/baz"]).unwrap(),
    );

    assert_eq!(status, Some(0));
    assert!(
        stdout.contains("[ebuild  N     ] app-misc/baz-1.5"),
        "{stdout}"
    );
    assert!(
        stderr.contains("The following update has been skipped"),
        "{stderr}"
    );
}

#[test]
fn without_a_problem_fetch_all_uri_shows_no_merge_list() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(dir.path(), &[("app-misc/baz-1.5", "")]);

    let (stdout, _, status) = session.dispatch_streams_status(
        &diverge::parse(["-p", "--fetch-all-uri", "app-misc/baz"]).unwrap(),
    );

    assert_eq!(status, Some(0));
    assert!(!stdout.contains("app-misc/baz-1.5"), "{stdout}");
}
