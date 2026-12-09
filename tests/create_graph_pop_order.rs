//! The order in which `emerge --pretend` walks the graph, as Portage's
//! `_emerge/depgraph.py` does it:
//!
//! - `_resolve` selects every argument first: `for arg in
//!   self._expand_set_args(args, add_to_digraph=True)`: `for atom in
//!   sorted(arg.pset.getAtoms())`, nested sets taken from `arg_stack` last in,
//!   first out. Each newly added package is pushed on `_dep_stack`.
//! - `_create_graph` pops `_dep_stack` last in, first out, and
//!   `_add_pkg_deps` adds (and pushes) all of the popped package's children
//!   in RDEPEND, PDEPEND, DEPEND, BDEPEND order before the next pop, for an
//!   ebuild and an installed (nomerge) parent alike.
//! - `|| ( )` groups and `virtual/` atoms wait on `_dep_disjunctive_stack`,
//!   one entry per dependency string; `_create_graph` pops one entry only
//!   when `_dep_stack` is empty, and drains `_dep_stack` again before the
//!   next.
//!
//! So the last sibling's subtree is walked, and its missing dependency
//! reported, first; and the digraph meets set members in sorted order, which
//! `_serialize_tasks`' leaf order follows. Each case was checked against
//! emerge.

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

fn ebuild(root: &Path, cpv: &str, rdepend: &str) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

fn ebuild_with(root: &Path, cpv: &str, deps: &[(&str, &str)]) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    let mut text = String::from("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n");
    for (key, value) in deps {
        text.push_str(&format!("{key}=\"{value}\"\n"));
    }
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &text,
    );
}

/// The `[ebuild ...]` merge lines of a `-p` run, in order.
fn new_merges(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("[ebuild  N     ] "))
        .map(str::trim_end)
        .collect()
}

fn installed(root: &Path, cpv: &str, rdepend: &str) {
    let dir = root.join("var/db/pkg").join(cpv);
    for (key, value) in [
        ("EAPI", "7"),
        ("SLOT", "0"),
        ("KEYWORDS", "amd64"),
        ("repository", "gentoo"),
        ("RDEPEND", rdepend),
        ("BUILD_TIME", "0"),
    ] {
        write(&dir.join(key), &format!("{value}\n"));
    }
    write(&dir.join("CONTENTS"), "");
    let pf = cpv.rsplit_once('/').unwrap().1;
    write(
        &dir.join(format!("{pf}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

fn world(root: &Path, atoms: &[&str]) {
    write(
        &root.join("var/lib/portage/world"),
        &format!("{}\n", atoms.join("\n")),
    );
}

fn streams(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

/// The first "no ebuilds to satisfy" line of the report.
fn missing_atom(stderr: &str) -> &str {
    let start = stderr.find("no ebuilds to satisfy \"").expect(stderr) + 23;
    let end = stderr[start..].find('"').unwrap();
    &stderr[start..start + end]
}

/// `_add_pkg_deps` pushes cat/a then cat/b; `_create_graph` pops cat/b
/// first, so cat/b's missing cat/y is reported, not cat/a's cat/x.
#[test]
fn last_sibling_subtree_fails_first() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "cat/p-1", "cat/a cat/b");
    ebuild(dir.path(), "cat/a-1", "cat/x");
    ebuild(dir.path(), "cat/b-1", "cat/y");

    let (_, stderr) = streams(dir.path(), &["-p", "cat/p"]);
    assert_eq!(missing_atom(&stderr), "cat/y", "{stderr}");
    assert!(
        stderr.contains(
            "(dependency required by \"cat/b-1::gentoo\" [ebuild])\n\
             (dependency required by \"cat/p-1::gentoo\" [ebuild])\n\
             (dependency required by \"cat/p\" [argument])\n"
        ),
        "{stderr}"
    );
}

/// The reverse sibling order reports the other missing atom: the choice
/// follows the push order, not the package names.
#[test]
fn reversed_siblings_report_the_other_subtree() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "cat/p-1", "cat/b cat/a");
    ebuild(dir.path(), "cat/a-1", "cat/x");
    ebuild(dir.path(), "cat/b-1", "cat/y");

    let (_, stderr) = streams(dir.path(), &["-p", "cat/p"]);
    assert_eq!(missing_atom(&stderr), "cat/x", "{stderr}");
}

/// An installed (nomerge) parent's children are popped the same way: under
/// -uD the installed cat/b is walked before the installed cat/a, so its
/// update is the one skipped and its missing cat/y is reported.
#[test]
fn installed_parent_children_pop_last_first() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "cat/p-1", "cat/a cat/b");
    ebuild(dir.path(), "cat/a-1", "cat/x");
    ebuild(dir.path(), "cat/b-1", "cat/y");
    installed(dir.path(), "cat/p-1", "cat/a cat/b");
    installed(dir.path(), "cat/a-1", "cat/x");
    installed(dir.path(), "cat/b-1", "cat/y");
    world(dir.path(), &["cat/p"]);

    let (_, stderr) = streams(dir.path(), &["-puD", "@world"]);
    // The tree is ROOT: `f" for {pkg.root}"` follows the slot atom.
    assert!(
        stderr.contains(&format!(
            "!!! The following update has been skipped due to unsatisfied dependencies:\n\
             \n\
             cat/b:0 for {}/\n",
            dir.path().display()
        )),
        "{stderr}"
    );
    assert_eq!(missing_atom(&stderr), "cat/y", "{stderr}");
}

/// `_resolve` takes a set's atoms sorted, whatever the world file order:
/// cat/c (the argument) is pushed first, then cat/a and cat/b, so cat/b's
/// missing cat/y is reported.
#[test]
fn set_atoms_are_selected_sorted() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "cat/a-1", "cat/x");
    ebuild(dir.path(), "cat/b-1", "cat/y");
    ebuild(dir.path(), "cat/c-1", "cat/z");
    world(dir.path(), &["cat/b", "cat/a", "cat/c"]);

    let (_, stderr) = streams(dir.path(), &["-p", "cat/c", "@world"]);
    assert_eq!(missing_atom(&stderr), "cat/y", "{stderr}");
    assert!(
        stderr.contains(
            "(dependency required by \"cat/b-1::gentoo\" [ebuild])\n\
             (dependency required by \"@selected\" [set])\n\
             (dependency required by \"@world\" [argument])\n"
        ),
        "{stderr}"
    );
}

/// `_add_pkg_deps` queues one `_dep_disjunctive_stack` entry per dependency
/// string (`_queue_disjunctive_deps` -> `_queue_disjunction`), RDEPEND
/// first. `_create_graph` pops the DEPEND entry first and drains `_dep_stack`
/// (cat/c pulls in cat/b) before it pops the RDEPEND entry, whose
/// `|| ( cat/a cat/b )` then finds cat/b in the graph (dep_zapdeps'
/// preferred_in_graph): cat/a is never pulled in.
#[test]
fn later_string_disjunction_is_popped_first() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild_with(
        dir.path(),
        "cat/p-1",
        &[
            ("RDEPEND", "|| ( cat/a cat/b )"),
            ("DEPEND", "|| ( cat/c cat/d )"),
        ],
    );
    ebuild(dir.path(), "cat/a-1", "");
    ebuild(dir.path(), "cat/b-1", "");
    ebuild(dir.path(), "cat/c-1", "cat/b");
    ebuild(dir.path(), "cat/d-1", "");

    let (stdout, _) = streams(dir.path(), &["-p", "cat/p"]);
    assert_eq!(
        new_merges(&stdout),
        ["cat/b-1", "cat/c-1", "cat/p-1"],
        "{stdout}"
    );
}

/// The same for an installed (nomerge) parent walked under --deep: its
/// `|| ( cat/a cat/b )` waits until its plain cat/c (which needs cat/b) is
/// in the graph.
#[test]
fn installed_parent_disjunction_waits_for_plain_deps() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "cat/p-1", "|| ( cat/a cat/b ) cat/c");
    ebuild(dir.path(), "cat/a-1", "");
    ebuild(dir.path(), "cat/b-1", "");
    ebuild(dir.path(), "cat/c-1", "cat/b");
    installed(dir.path(), "cat/p-1", "|| ( cat/a cat/b ) cat/c");
    world(dir.path(), &["cat/p"]);

    let (stdout, _) = streams(dir.path(), &["-puD", "@world"]);
    assert_eq!(new_merges(&stdout), ["cat/b-1", "cat/c-1"], "{stdout}");
}

/// One string's groups are one entry: `_add_pkg_dep_string` adds cat/a and
/// cat/b to the digraph in that order, so `_serialize_tasks` lists the two
/// leaves cat/a, cat/b.
#[test]
fn one_string_disjunctions_join_the_graph_in_order() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "cat/p-1",
        "|| ( cat/a cat/x ) || ( cat/b cat/y )",
    );
    for leaf in ["cat/a-1", "cat/b-1", "cat/x-1", "cat/y-1"] {
        ebuild(dir.path(), leaf, "");
    }

    let (stdout, _) = streams(dir.path(), &["-p", "cat/p"]);
    assert_eq!(
        new_merges(&stdout),
        ["cat/a-1", "cat/b-1", "cat/p-1"],
        "{stdout}"
    );
}

/// The digraph meets the @world members in sorted order, so
/// `_serialize_tasks` lists the ready leaves cat/a, cat/c in that order
/// (after cat/d, which cat/b needs), not in world file order.
#[test]
fn set_members_enter_the_merge_list_sorted() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "cat/a-1", "");
    ebuild(dir.path(), "cat/b-1", "cat/d");
    ebuild(dir.path(), "cat/c-1", "");
    ebuild(dir.path(), "cat/d-1", "");
    world(dir.path(), &["cat/c", "cat/b", "cat/a"]);

    let (stdout, _) = streams(dir.path(), &["-p", "@world"]);
    let merges: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("[ebuild  N     ] "))
        .collect();
    assert_eq!(
        merges,
        ["cat/d-1 ", "cat/a-1 ", "cat/c-1 ", "cat/b-1 "],
        "{stdout}"
    );
}
