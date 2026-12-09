//! A blocked installed package that an `|| ( )` group could satisfy is not
//! kept when the graph satisfies that group through another choice.
//!
//! `_validate_blockers` keeps a blocked installed package only when
//! `digraph.contains(inst_pkg) and digraph.parent_nodes(inst_pkg)`
//! (research/portage/lib/_emerge/depgraph.py:9262-9267), after the uninstall
//! task's `_serialize_tasks_retry` into complete mode (:10400-10416).
//! `_complete_graph` selects atoms with `_select_atoms_from_graph`
//! (:6009-6016), so each `|| ( )` group keeps the choice dep_zapdeps picks
//! over the graph: one satisfied by packages already in the digraph before one
//! only installed packages satisfy. Under --update an installed package with
//! masks whose ebuild is gone is not visible to `|| ( )` choices
//! (`_dep_check_composite_db._visible`, :12054-12072), so the main graph
//! merges the other choice, and the installed package has no parent left.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::depgraph::ResolveFailure;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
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

fn add_ebuild(root: &Path, cat_pkg_ver: &str, rdepend: &str, depend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"{rdepend}\"\nDEPEND=\"{depend}\"\n"
        ),
    );
}

/// An installed package keyworded `~amd64`, like the ResolverPlayground's
/// installed default (`KEYWORDS=~x86`), so `pkg.masks` holds a keyword mask.
fn add_installed(root: &Path, cat_pkg_ver: &str, rdepend: &str) {
    let pkg = root.join("var/db/pkg").join(cat_pkg_ver);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "~amd64\n");
    write(&pkg.join("USE"), "\n");
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
    write(&pkg.join("repository"), "gentoo\n");
}

fn resolve(root: &Path, args: &[&str]) -> diverge::depgraph::ResolveOutcome {
    let session = Session::load(root, root).unwrap();
    session.resolve(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

/// The installed parent's `|| ( c d )` was satisfied through the merged `d`
/// in the main graph, so the installed `c` that `e` blocks is uninstalled.
#[test]
fn any_of_satisfied_by_a_merge_does_not_keep_the_blocked_package() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/a-1",
        "|| ( dev-libs/c dev-libs/d )",
        "dev-libs/e",
    );
    add_ebuild(dir.path(), "dev-libs/d-1", "", "");
    add_ebuild(dir.path(), "dev-libs/e-1", "!dev-libs/c", "");
    add_installed(dir.path(), "dev-libs/a-1", "|| ( dev-libs/c dev-libs/d )");
    add_installed(dir.path(), "dev-libs/c-1", "");

    let outcome = resolve(dir.path(), &["--deep", "--update", "dev-libs/a"]);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.mergelist,
        [
            "dev-libs/d-1",
            "dev-libs/e-1",
            "[uninstall]dev-libs/c-1",
            "!dev-libs/c"
        ]
    );
}

/// With a visible ebuild, the installed `c` satisfies the group in the main
/// graph and stays its child there, so the blocker stays unsolved.
#[test]
fn any_of_kept_through_the_installed_package_leaves_the_block() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/a-1",
        "|| ( dev-libs/c dev-libs/d )",
        "dev-libs/e",
    );
    add_ebuild(dir.path(), "dev-libs/c-1", "", "");
    add_ebuild(dir.path(), "dev-libs/d-1", "", "");
    add_ebuild(dir.path(), "dev-libs/e-1", "!dev-libs/c", "");
    add_installed(dir.path(), "dev-libs/a-1", "|| ( dev-libs/c dev-libs/d )");
    add_installed(dir.path(), "dev-libs/c-1", "");

    let outcome = resolve(dir.path(), &["--deep", "--update", "dev-libs/a"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
}

/// A world package only complete mode traverses: its `|| ( c d )` takes the
/// merged `d`, already in the digraph, over the installed `c`; without that
/// merge it keeps `c`, and the blocker stays unsolved.
#[test]
fn complete_mode_any_of_prefers_the_choice_in_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-libs/a-1",
        "|| ( dev-libs/c dev-libs/d )",
        "",
    );
    add_ebuild(dir.path(), "dev-libs/d-1", "", "");
    add_ebuild(dir.path(), "dev-libs/e-1", "!dev-libs/c", "");
    add_ebuild(
        dir.path(),
        "dev-libs/w-1",
        "|| ( dev-libs/c dev-libs/d )",
        "",
    );
    add_installed(dir.path(), "dev-libs/a-1", "|| ( dev-libs/c dev-libs/d )");
    add_installed(dir.path(), "dev-libs/c-1", "");
    add_installed(dir.path(), "dev-libs/w-1", "|| ( dev-libs/c dev-libs/d )");
    write(&dir.path().join("var/lib/portage/world"), "dev-libs/w\n");

    let outcome = resolve(
        dir.path(),
        &["--deep", "--update", "dev-libs/a", "dev-libs/e"],
    );
    assert_eq!(outcome.error, None);
    assert!(
        outcome
            .mergelist
            .iter()
            .any(|item| item == "[uninstall]dev-libs/c-1"),
        "{:?}",
        outcome.mergelist
    );

    let outcome = resolve(dir.path(), &["dev-libs/e"]);
    assert!(matches!(
        outcome.error,
        Some(ResolveFailure::Blocked { .. })
    ));
}
