//! Where emerge writes an ambiguous short name and a failed real merge.
//!
//! depgraph._select_files (_emerge/depgraph.py:5316-5341): a category-less
//! argument that `_dep_expand` expands into more than one category (after
//! dropping virtual, acct-group and acct-user expansions when exactly one
//! other is left) goes to `ambiguous_package_name` (:12173-12213). That
//! cancels the spinner notice (stdout_spinner.py:141-159, STATIC mode writes
//! "\n"), writes the `search` output of the candidates to stdout
//! (writemsg_stdout, search.py:372-382; no "Searching..." line, since addCP
//! specified the results) and the two `!!!` lines to stderr. Under --quiet
//! everything goes to stderr with writemsg.
//!
//! _resolve_in_process (actions.py:342-345): a real merge whose graph fails
//! runs display_problems just as --pretend does, so its report goes to
//! stderr and stdout holds only the resolution preamble.

use std::fs;
use std::path::Path;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn session(root: &Path, cpvs: &[&str]) -> diverge::session::Session {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    let metadata = "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n";
    for cpv in cpvs {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let pn = cp.rsplit('/').next().unwrap();
        write(&repo.join(format!("{cp}/{pn}-{version}.ebuild")), metadata);
        write(&repo.join(format!("metadata/md5-cache/{cpv}")), metadata);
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

fn search_entry(cp: &str) -> String {
    format!(
        "*  {cp}\n      Latest version available: 1\n      \
         Latest version installed: [ Not Installed ]\n      Size of files: 0 KiB\n      \
         Homepage:      \n      Description:   \n      License:       \n\n"
    )
}

#[test]
fn ambiguous_name_search_goes_to_stdout_and_the_error_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(dir.path(), &["dev-libs/foo-1", "app-misc/foo-1"]);

    let (stdout, stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["-p", "foo"]).unwrap());
    assert_eq!(status, Some(1));
    assert_eq!(
        stdout,
        format!(
            "\nThese are the packages that would be merged, in order:\n\n\
             Calculating dependencies ...\n\
             \x08\x08  \n[ Results for search key : foo ]\n{}{}\
             [ Applications found : 2 ]\n\n",
            search_entry("app-misc/foo"),
            search_entry("dev-libs/foo"),
        )
    );
    assert_eq!(
        stderr,
        "!!! The short ebuild name \"foo\" is ambiguous. Please specify\n\
         !!! one of the above fully-qualified ebuild names instead.\n\n"
    );
}

#[test]
fn ambiguous_name_under_quiet_is_written_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(dir.path(), &["dev-libs/foo-1", "app-misc/foo-1"]);

    let (stdout, stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["-pq", "foo"]).unwrap());
    assert_eq!(status, Some(1));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "\n\n!!! The short ebuild name \"foo\" is ambiguous. Please specify\n\
         !!! one of the following fully-qualified ebuild names instead:\n\n\
         \x20   app-misc/foo\n    dev-libs/foo\n"
    );
}

/// depgraph.py:5316-5330: of a virtual and one other category, the other
/// one is used, so there is no ambiguity.
#[test]
fn a_virtual_expansion_yields_to_the_one_other_category() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(dir.path(), &["dev-libs/foo-1", "virtual/foo-1"]);

    let (stdout, stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["-p", "foo"]).unwrap());
    assert_eq!(status, Some(0), "{stderr}");
    assert!(stdout.contains("dev-libs/foo-1"), "{stdout}");
    assert!(!stdout.contains("virtual/foo"), "{stdout}");
}

/// _resolve_in_process (actions.py:342-345): the real merge's failed graph
/// is reported by display_problems on stderr; nothing is merged.
#[test]
fn a_failed_real_merge_reports_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(dir.path(), &["dev-libs/foo-1", "app-misc/foo-1"]);

    let (stdout, stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["dev-libs/nope"]).unwrap());
    assert_eq!(status, Some(1));
    assert!(!stdout.contains("!!!"), "{stdout}");
    assert!(
        stderr.starts_with("\nemerge: there are no ebuilds to satisfy \"dev-libs/nope\".\n"),
        "{stderr}"
    );

    let (stdout, stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["foo"]).unwrap());
    assert_eq!(status, Some(1));
    assert!(
        stdout.starts_with(
            "Calculating dependencies ...\n\x08\x08  \n[ Results for search key : foo ]\n"
        ),
        "{stdout}"
    );
    assert_eq!(
        stderr,
        "!!! The short ebuild name \"foo\" is ambiguous. Please specify\n\
         !!! one of the above fully-qualified ebuild names instead.\n\n"
    );
}
