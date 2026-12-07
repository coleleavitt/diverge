//! The stdout/stderr split of a failed `emerge --pretend` resolution.
//!
//! Portage (`_emerge/actions.py` `action_build`, `_emerge/depgraph.py`
//! `_spinner_start`/`_spinner_stop`/`_backtrack_depgraph`) prints the
//! "These are the packages that would be merged" header, the spinner's
//! "... done!" and the resolution timing with its backtrack count on stdout
//! before `display_problems` reports the failure on stderr. Each unsatisfied
//! dependency of a selected package masks that parent and reruns, counting one
//! backtrack (the "missing dependency" cases of
//! `portage/tests/resolver/test_backtracking.py`), unless the atom without its
//! USE deps still selects a package (`_add_dep`: "Do not backtrack if only USE
//! have to be changed").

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

fn base(root: &Path) {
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
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

/// Replaces the measured time in "took <n> s" with "?".
fn normalize_timing(stdout: &str) -> String {
    let Some(start) = stdout.find("took ") else {
        return stdout.to_string();
    };
    let rest = &stdout[start + 5..];
    let end = rest.find(" s ").unwrap();
    format!("{}took ?{}", &stdout[..start], &rest[end..])
}

fn streams(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr) = session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    (normalize_timing(&stdout), stderr)
}

const HEADER: &str = "\nThese are the packages that would be merged, in order:\n\n";

#[test]
fn failed_pretend_prints_the_preamble_and_reports_problems_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "app-misc/middle");
    add_ebuild(dir.path(), "app-misc/middle-1", "app-misc/missing");

    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies  ... done!\n\
             Dependency resolution took ? s (backtrack: 2/20).\n\n"
        )
    );
    assert!(
        stderr.contains("emerge: there are no ebuilds to satisfy \"app-misc/missing\"."),
        "{stderr}"
    );

    let (stdout, _) = streams(dir.path(), &["-p", "--backtrack=1", "app-misc/top"]);
    assert!(stdout.ends_with("(backtrack: 1/1).\n\n"), "{stdout}");

    let (stdout, _) = streams(dir.path(), &["-p", "--nodeps", "app-misc/nothing"]);
    assert_eq!(stdout, HEADER);

    let (stdout, stderr) = streams(dir.path(), &["-pq", "app-misc/nothing"]);
    assert_eq!(stdout, "");
    assert!(stderr.contains("no ebuilds to satisfy"), "{stderr}");
}

#[test]
fn a_missing_argument_does_not_backtrack() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "");

    let (stdout, _) = streams(dir.path(), &["-pt", "app-misc/nothing"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in reverse order:\n\n\
         Calculating dependencies  ... done!\n\
         Dependency resolution took ? s (backtrack: 0/20).\n\n"
    );
}

#[test]
fn a_dependency_failing_only_on_use_deps_does_not_backtrack() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "app-misc/middle");
    add_ebuild(
        dir.path(),
        "app-misc/middle-1",
        "|| ( app-misc/lib:0[foo] app-misc/lib:2[foo] )",
    );
    // app-misc/lib-1 exists but has no IUSE foo, so only a USE change could
    // satisfy the dependency: Portage records no "missing dependency".
    add_ebuild(dir.path(), "app-misc/lib-1", "");

    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies  ... done!\n\
             Dependency resolution took ? s (backtrack: 0/20).\n\n"
        )
    );
    // `_show_unsatisfied_dep`'s show_missing_use branch, then the parents.
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds built with USE flags to satisfy \"app-misc/lib:0[foo]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - app-misc/lib-1::gentoo (Missing IUSE: foo)\n\
         (dependency required by \"app-misc/middle-1::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/top-1::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/top\" [argument])\n"
    );
}

#[test]
fn a_use_only_failure_keeps_the_newest_parent_instead_of_trying_an_older_one() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "app-misc/missing");
    add_ebuild(dir.path(), "app-misc/top-2", "app-misc/lib[foo]");
    add_ebuild(dir.path(), "app-misc/lib-1", "");

    // `_add_dep` records no "missing dependency" for top-2's app-misc/lib[foo]
    // (app-misc/lib selects a package), so Portage never masks top-2 to try
    // top-1: it reports top-2's dependency after zero backtracks.
    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies  ... done!\n\
             Dependency resolution took ? s (backtrack: 0/20).\n\n"
        )
    );
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds built with USE flags to satisfy \"app-misc/lib[foo]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - app-misc/lib-1::gentoo (Missing IUSE: foo)\n\
         (dependency required by \"app-misc/top-2::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/top\" [argument])\n"
    );
}

#[test]
fn an_unsatisfied_dependency_names_its_parents_and_the_argument_as_typed() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "app-misc/missing");

    // Portage reports the first run's problem even after backtracking, and
    // names the argument as typed (`AtomArg`), not its expansion.
    let (_, stderr) = streams(dir.path(), &["-p", "top"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds to satisfy \"app-misc/missing\".\n\
         (dependency required by \"app-misc/top-1::gentoo\" [ebuild])\n\
         (dependency required by \"top\" [argument])\n"
    );
}
