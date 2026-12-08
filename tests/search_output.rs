//! `emerge --search` / `--searchdesc` output, ported from
//! research/portage/lib/_emerge/search.py (`search._iter_search` and
//! `search.output`) and actions.py `action_search`.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

/// A repository with app-misc/bar-2, dev-libs/foo-1 and app-misc/zed-1, and
/// an installed sys-apps/gone-1 that has no ebuild.
fn tree(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (cpv, description) in [
        ("app-misc/bar-2", "bar tool using FOO"),
        ("dev-libs/foo-1", "a library"),
        ("app-misc/zed-1", "unrelated"),
    ] {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let name = cp.rsplit('/').next().unwrap();
        write(
            &repo.join(format!("{cp}/{name}-{version}.ebuild")),
            &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nDESCRIPTION=\"{description}\"\n"),
        );
    }
    let vdb = root.join("var/db/pkg/sys-apps/gone-1");
    for (key, value) in [
        ("SLOT", "0"),
        ("EAPI", "7"),
        ("repository", "gentoo"),
        ("DESCRIPTION", "gone foo pkg"),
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
}

fn search(args: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());
    let session = Session::load(dir.path(), dir.path()).unwrap();
    let request = EmergeRequest::parse(args.iter().copied()).unwrap();
    let (stdout, stderr, _) = session.dispatch_streams_status(&request);
    assert_eq!(stderr, "");
    stdout
}

const HEADER: &str = "\u{8}\u{8}  \n[ Results for search key : foo ]\nSearching...\n\n";

/// _iter_search matches the DESCRIPTION (case-insensitively) of the porttree's
/// highest version, else the vartree's, and yields the matches in _cp_all
/// order; output() prints a vartree-only package without "Latest version
/// available" or "Size of files".
#[test]
fn searchdesc_lists_description_matches_in_cp_order() {
    let expected = format!(
        "{HEADER}\
*  app-misc/bar
      Latest version available: 2
      Latest version installed: [ Not Installed ]
      Size of files: 0 KiB
      Homepage:      \n      Description:   bar tool using FOO
      License:       \n
*  dev-libs/foo
      Latest version available: 1
      Latest version installed: [ Not Installed ]
      Size of files: 0 KiB
      Homepage:      \n      Description:   a library
      License:       \n
*  sys-apps/gone
      Latest version installed: 1
      Homepage:      \n      Description:   gone foo pkg
      License:       \n
[ Applications found : 3 ]

"
    );
    assert_eq!(search(&["--searchdesc", "foo"]), expected);
    // `verbose` is `"--quiet" not in myopts`: names only.
    assert_eq!(
        search(&["-S", "--quiet", "foo"]),
        format!(
            "{HEADER}*  app-misc/bar\n*  dev-libs/foo\n*  sys-apps/gone\n[ Applications found : 3 ]\n\n"
        )
    );
}

/// Without --searchdesc only package (and set) names match.
#[test]
fn search_matches_names_only() {
    assert_eq!(
        search(&["-s", "--quiet", "foo"]),
        format!("{HEADER}*  dev-libs/foo\n[ Applications found : 1 ]\n\n")
    );
}

/// A leading `@` is part of the search key (match on category/package), not a
/// set argument: run_action expands sets only for other actions.
#[test]
fn at_prefixed_key_matches_the_category() {
    let out = search(&["-s", "--quiet", "@dev-libs/fo"]);
    assert_eq!(
        out,
        "\u{8}\u{8}  \n[ Results for search key : @dev-libs/fo ]\nSearching...\n\n*  dev-libs/foo\n[ Applications found : 1 ]\n\n"
    );
}

/// --searchdesc also searches the sets' DESCRIPTION metadata.
#[test]
fn searchdesc_matches_set_descriptions() {
    let out = search(&["-S", "--quiet", "%directly installed"]);
    assert!(
        out.ends_with(
            "*  selected\n*  selected-packages\n*  selected-sets\n[ Applications found : 3 ]\n\n"
        ),
        "{out:?}"
    );
}
