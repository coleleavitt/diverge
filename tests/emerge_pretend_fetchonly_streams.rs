//! `--pretend` together with `--fetchonly`/`--fetch-all-uri`.
//!
//! Portage's `_emerge/actions.py` `action_build` displays the merge list
//! for `--pretend` only when neither fetch option is given; otherwise a
//! successful graph goes to the Scheduler, which (with no SRC_URI to list)
//! prints nothing after the header and the dependency spinner.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn tree(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("var/db/repos/gentoo/profiles/repo_name"),
        "gentoo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
    for (cp, rdepend) in [("app-misc/top", "app-misc/lib"), ("app-misc/lib", "")] {
        let pkg = cp.rsplit_once('/').unwrap().1;
        write(
            &root
                .join("var/db/repos/gentoo")
                .join(cp)
                .join(format!("{pkg}-1.ebuild")),
            &format!(
                "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"ssl\"\nRDEPEND=\"{rdepend}\"\n"
            ),
        );
    }
}

fn stdout(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr) =
        session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    assert_eq!(stderr, "");
    stdout
}

#[test]
fn pretend_fetch_shows_no_merge_list() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());

    for args in [
        &["-p", "--fetchonly", "app-misc/top"][..],
        &["-p", "--verbose", "--fetchonly", "app-misc/top"][..],
        &["-p", "--fetch-all-uri", "app-misc/top"][..],
    ] {
        let out = stdout(dir.path(), args);
        assert!(
            out.starts_with("\nThese are the packages that would be fetched, in order:\n\n"),
            "{out}"
        );
        assert!(out.ends_with("/20).\n\n"), "{out}");
        assert!(!out.contains("app-misc/"), "{out}");
    }

    // Without a fetch option the merge list is still shown.
    let out = stdout(dir.path(), &["-p", "app-misc/top"]);
    assert!(out.contains("app-misc/lib-1"), "{out}");
}
