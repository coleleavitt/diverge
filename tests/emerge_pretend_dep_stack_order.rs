//! The order Portage's depgraph adds packages and their dependencies in, and
//! the decisions that order makes, as `emerge --pretend` shows them.
//!
//! `depgraph._resolve` selects every argument (each set's atoms sorted,
//! `_expand_set_args`), `_add_pkg` checks a package's REQUIRED_USE when it
//! selects it, `_add_pkg_deps` selects every dependency of a package before
//! `_create_graph` pops any of them off `_dep_stack` (last in, first out),
//! and `_select_pkg_highest_available_imp` takes the first visible copy of a
//! version across repositories (`_emerge/depgraph.py`). Each case was
//! checked against emerge.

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

/// A root whose repositories are `repos` (name, priority), the first the
/// main one, with an amd64 profile listing `system` in its packages file.
fn root_with(root: &Path, repos: &[(&str, i32)], system: &[&str]) {
    let mut repos_conf = format!("[DEFAULT]\nmain-repo = {}\n", repos[0].0);
    for (name, priority) in repos {
        let location = root.join("var/db/repos").join(name);
        write(&location.join("profiles/repo_name"), &format!("{name}\n"));
        write(
            &location.join("profiles/categories"),
            "app-misc\ndev-libs\nsys-apps\n",
        );
        repos_conf.push_str(&format!(
            "[{name}]\nlocation = {}\npriority = {priority}\n",
            location.display()
        ));
    }
    write(&root.join("etc/portage/repos.conf"), &repos_conf);
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    let packages: String = system.iter().map(|atom| format!("*{atom}\n")).collect();
    write(&root.join("etc/portage/make.profile/packages"), &packages);
}

/// An ebuild of `repo` with the given metadata lines (`KEY="value"`),
/// keyworded amd64 unless KEYWORDS is given.
fn ebuild(root: &Path, repo: &str, cpv: &str, lines: &[(&str, &str)]) {
    let (category, pf) = cpv.split_once('/').unwrap();
    let mut pn = pf.rsplit_once('-').unwrap().0;
    if pf.rsplit_once('-').unwrap().1.starts_with('r') {
        pn = pn.rsplit_once('-').unwrap().0;
    }
    let mut text = String::from("EAPI=\"7\"\nSLOT=\"0\"\n");
    for (key, value) in lines {
        text.push_str(&format!("{key}=\"{value}\"\n"));
    }
    if !lines.iter().any(|(key, _)| *key == "KEYWORDS") {
        text.push_str("KEYWORDS=\"amd64\"\n");
    }
    write(
        &root
            .join("var/db/repos")
            .join(repo)
            .join(category)
            .join(pn)
            .join(format!("{pf}.ebuild")),
        &text,
    );
}

fn streams(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

fn backtracks(stdout: &str) -> &str {
    let start = stdout.find("(backtrack: ").expect(stdout) + "(backtrack: ".len();
    let end = stdout[start..].find('/').unwrap();
    &stdout[start..start + end]
}

fn merge_lines(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter(|line| line.starts_with("[ebuild"))
        .collect()
}

#[test]
fn a_masked_copy_in_a_higher_priority_repository_leaves_the_visible_copy() {
    // _iter_match_pkgs yields each repository's dev-libs/A-1; the overlay's
    // ~amd64 copy is not visible, so the main repository's copy is taken
    // without a keyword change.
    let dir = tempfile::tempdir().unwrap();
    root_with(dir.path(), &[("gentoo", -1000), ("overlay", 0)], &[]);
    ebuild(dir.path(), "gentoo", "dev-libs/A-1", &[]);
    ebuild(
        dir.path(),
        "overlay",
        "dev-libs/A-1",
        &[("KEYWORDS", "~amd64")],
    );

    let (stdout, stderr) = streams(dir.path(), &["-pv", "dev-libs/A"]);
    let lines = merge_lines(&stdout);
    assert_eq!(lines.len(), 1, "{stdout}{stderr}");
    assert!(
        lines[0].starts_with("[ebuild  N     ] dev-libs/A-1::gentoo "),
        "{stdout}"
    );
    assert_eq!(backtracks(&stdout), "0");
}

#[test]
fn an_unmet_required_use_ends_the_run_before_a_sibling_backtracks() {
    // top-2 selects dev-libs/r-1 (whose REQUIRED_USE fails in _add_pkg)
    // before m-2 is popped and found to miss a dependency: the run stops
    // with _required_use_unsatisfied (need_config_change), so top-1 is
    // never tried.
    let dir = tempfile::tempdir().unwrap();
    root_with(dir.path(), &[("gentoo", 0)], &[]);
    ebuild(
        dir.path(),
        "gentoo",
        "app-misc/top-2",
        &[("RDEPEND", "dev-libs/r dev-libs/m")],
    );
    ebuild(dir.path(), "gentoo", "app-misc/top-1", &[]);
    ebuild(
        dir.path(),
        "gentoo",
        "dev-libs/r-1",
        &[("IUSE", "a b"), ("REQUIRED_USE", "^^ ( a b )")],
    );
    ebuild(
        dir.path(),
        "gentoo",
        "dev-libs/m-2",
        &[("RDEPEND", "dev-libs/missing")],
    );
    ebuild(dir.path(), "gentoo", "dev-libs/m-1", &[]);

    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(backtracks(&stdout), "0", "{stdout}");
    assert_eq!(
        stderr,
        "\n!!! The ebuild selected to satisfy \"dev-libs/r\" has unmet requirements.\n\
         - dev-libs/r-1::gentoo USE=\"-a -b\"\n\
         \n  The following REQUIRED_USE flag constraints are unsatisfied:\n\
         \x20   exactly-one-of ( a b )\n\
         \n\
         (dependency required by \"app-misc/top-2::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/top\" [argument])\n"
    );
}

#[test]
fn world_set_atoms_are_selected_in_resolve_order() {
    // _expand_set_args pops @world's nested sets off a stack (@system before
    // @selected) and _resolve takes each set's atoms sorted, so the
    // packages enter the graph, and leave it as leaves, in that order.
    let dir = tempfile::tempdir().unwrap();
    root_with(dir.path(), &[("gentoo", 0)], &["sys-apps/s"]);
    for cpv in [
        "sys-apps/s-1",
        "app-misc/z-1",
        "app-misc/a-1",
        "dev-libs/m-1",
    ] {
        ebuild(dir.path(), "gentoo", cpv, &[]);
    }
    write(
        &dir.path().join("var/lib/portage/world"),
        "app-misc/z\ndev-libs/m\napp-misc/a\n",
    );

    let (stdout, stderr) = streams(dir.path(), &["-puDN", "@world"]);
    assert_eq!(
        merge_lines(&stdout),
        [
            "[ebuild  N     ] sys-apps/s-1 ",
            "[ebuild  N     ] app-misc/a-1 ",
            "[ebuild  N     ] app-misc/z-1 ",
            "[ebuild  N     ] dev-libs/m-1 ",
        ],
        "{stdout}{stderr}"
    );
}

#[test]
fn the_last_selected_sibling_is_walked_first() {
    // Both of top's dependencies are selected before either is popped, and
    // the last one pushed (y) is popped first: its missing dependency is
    // the one reported.
    let dir = tempfile::tempdir().unwrap();
    root_with(dir.path(), &[("gentoo", 0)], &[]);
    ebuild(
        dir.path(),
        "gentoo",
        "app-misc/top-1",
        &[("RDEPEND", "dev-libs/x dev-libs/y")],
    );
    ebuild(
        dir.path(),
        "gentoo",
        "dev-libs/x-1",
        &[("RDEPEND", "dev-libs/gone-x")],
    );
    ebuild(
        dir.path(),
        "gentoo",
        "dev-libs/y-1",
        &[("RDEPEND", "dev-libs/gone-y")],
    );

    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(backtracks(&stdout), "2", "{stdout}");
    assert!(
        stderr.starts_with(
            "\nemerge: there are no ebuilds to satisfy \"dev-libs/gone-y\".\n\
             (dependency required by \"dev-libs/y-1::gentoo\" [ebuild])\n\
             (dependency required by \"app-misc/top-1::gentoo\" [ebuild])\n\
             (dependency required by \"app-misc/top\" [argument])\n"
        ),
        "{stderr}"
    );
}

#[test]
fn an_argument_naming_the_masked_copys_repository_reports_it_masked() {
    // The ::overlay atom only sees the overlay's copy (cp_list(mytree=...)),
    // which is ~amd64: _show_unsatisfied_dep lists it as masked although
    // the main repository's copy of the cpv is visible.
    let dir = tempfile::tempdir().unwrap();
    root_with(dir.path(), &[("gentoo", -1000), ("overlay", 0)], &[]);
    ebuild(dir.path(), "gentoo", "dev-libs/A-1", &[]);
    ebuild(
        dir.path(),
        "overlay",
        "dev-libs/A-1",
        &[("KEYWORDS", "~amd64")],
    );

    let (stdout, stderr) = streams(dir.path(), &["-p", "=dev-libs/A-1::overlay"]);
    assert_eq!(backtracks(&stdout), "0", "{stdout}");
    assert_eq!(
        stderr,
        "\n!!! All ebuilds that could satisfy \"=dev-libs/A-1::overlay\" have been masked.\n\
         !!! One of the following masked packages is required to complete your request:\n\
         - dev-libs/A-1::overlay (masked by: ~amd64 keyword)\n\
         \n\
         For more information, see the MASKED PACKAGES section in the emerge\n\
         man page or refer to the Gentoo Handbook.\n\
         \n"
    );
}

#[test]
fn an_argument_naming_a_repository_selects_that_repositorys_copy() {
    // dev-libs/A::gentoo matches the gentoo copy of A-1 although the
    // higher-priority overlay also provides (a visible) A-1, and A-2 is
    // ~amd64: the gentoo copy of A-1 is merged.
    let dir = tempfile::tempdir().unwrap();
    root_with(dir.path(), &[("gentoo", -1000), ("overlay", 0)], &[]);
    ebuild(dir.path(), "gentoo", "dev-libs/A-1", &[]);
    ebuild(dir.path(), "overlay", "dev-libs/A-1", &[]);
    ebuild(
        dir.path(),
        "gentoo",
        "dev-libs/A-2",
        &[("KEYWORDS", "~amd64")],
    );

    let (stdout, stderr) = streams(dir.path(), &["-pv", "dev-libs/A::gentoo"]);
    let lines = merge_lines(&stdout);
    assert_eq!(lines.len(), 1, "{stdout}{stderr}");
    assert!(
        lines[0].starts_with("[ebuild  N     ] dev-libs/A-1::gentoo "),
        "{stdout}"
    );
}

#[test]
fn an_unmet_required_use_is_shown_after_the_missing_world_atoms() {
    // _resolve reports the failed _add_pkg of a set argument at once;
    // display_problems then lists the missing world atoms before the
    // _unsatisfied_deps_for_display entry (show_req_use).
    let dir = tempfile::tempdir().unwrap();
    root_with(dir.path(), &[("gentoo", 0)], &[]);
    ebuild(
        dir.path(),
        "gentoo",
        "dev-libs/r-1",
        &[("IUSE", "a b"), ("REQUIRED_USE", "^^ ( a b )")],
    );
    write(
        &dir.path().join("var/lib/portage/world"),
        "dev-libs/r\ndev-libs/gone\n",
    );

    let (_, stderr) = streams(dir.path(), &["-p", "@world"]);
    assert_eq!(
        stderr,
        "\n\n!!! Problem resolving dependencies for dev-libs/r from @selected\n\
         \n!!! Problems have been detected with your world file\n\
         !!! Please run emaint --check world\n\
         \n\
         \n!!! Ebuilds for the following packages are either all\n\
         !!! masked or don't exist:\n\
         dev-libs/gone\n\
         \n!!! The ebuild selected to satisfy \"dev-libs/r\" has unmet requirements.\n\
         - dev-libs/r-1::gentoo USE=\"-a -b\"\n\
         \n  The following REQUIRED_USE flag constraints are unsatisfied:\n\
         \x20   exactly-one-of ( a b )\n\
         \n\
         (dependency required by \"@selected\" [set])\n\
         (dependency required by \"@world\" [argument])\n"
    );
}
