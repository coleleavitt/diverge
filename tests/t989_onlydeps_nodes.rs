//! `--onlydeps` argument packages in the graph (thread T989), checked
//! against emerge 3.0.83 with `theseus check`. `depgraph._resolve` adds each
//! argument with `Dependency(..., onlydeps=True)`, so its package is a
//! `nomerge` Package that `_add_pkg` keeps out of the package tracker (`if
//! not pkg.onlydeps:`, depgraph.py:3675-3756); a dependency on the same cp
//! selects a separate `merge` Package.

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
        &root.join("var/db/repos/gentoo/profiles/categories"),
        "dev-libs\nmedia-libs\nsys-apps\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

/// An ebuild with the given metadata lines (`KEY="value"`).
fn ebuild(root: &Path, cpv: &str, lines: &[(&str, &str)]) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let (cp, ver) = if ver.starts_with('r') {
        let (cp2, v2) = cp.rsplit_once('-').unwrap();
        (cp2, format!("{v2}-{ver}"))
    } else {
        (cp, ver.to_string())
    };
    let pkg = cp.rsplit_once('/').unwrap().1;
    // EAPI is set first, as in any ebuild (the lines start with it).
    let mut text = String::new();
    for (key, value) in lines {
        text.push_str(&format!("{key}=\"{value}\"\n"));
    }
    if !lines.iter().any(|(key, _)| *key == "SLOT") {
        text.push_str("SLOT=\"0\"\n");
    }
    text.push_str("KEYWORDS=\"amd64\"\n");
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &text,
    );
}

fn mergelist(root: &Path) -> Vec<String> {
    let session = Session::load(root, root).unwrap();
    let request = EmergeRequest::parse(["--onlydeps", "dev-libs/foo"]).unwrap();
    let (outcome, _) = session.resolve_with_mergelist_state(&request);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome.mergelist
}

/// foo-3 (the argument) needs lib-1, whose RDEPEND is `rdepend`; foo-1 is
/// the lower version in the same slot.
fn tree(root: &Path, rdepend: &str) {
    base(root);
    ebuild(
        root,
        "dev-libs/foo-3",
        &[("EAPI", "8"), ("DEPEND", "dev-libs/lib")],
    );
    ebuild(root, "dev-libs/foo-1", &[("EAPI", "8")]);
    ebuild(
        root,
        "dev-libs/lib-1",
        &[("EAPI", "8"), ("RDEPEND", rdepend)],
    );
    ebuild(root, "dev-libs/qux-1", &[("EAPI", "8")]);
}

fn expected() -> Vec<String> {
    vec!["dev-libs/foo-1".to_string(), "dev-libs/lib-1".to_string()]
}

#[test]
fn a_dependency_below_the_onlydeps_argument_is_merged_in_its_slot() {
    // `<dev-libs/foo-2` selects foo-1. The argument's foo-3 is not in the
    // package tracker, so the slot holds no conflict.
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "<dev-libs/foo-2");
    assert_eq!(mergelist(dir.path()), expected());
}

#[test]
fn minimize_children_adds_the_child_it_kept() {
    // `dev-libs/foo` alone would select foo-3, but _minimize_children
    // (depgraph.py:4766-4870) keeps foo-1, which both atoms match, and
    // `_add_dep` adds that child: lib-1 depends on foo-1, not on the
    // argument's foo-3.
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "dev-libs/foo <dev-libs/foo-2");
    assert_eq!(mergelist(dir.path()), expected());
}

#[test]
fn an_any_of_choice_ignores_the_onlydeps_argument_node() {
    // dep_zapdeps reads the graph through the package tracker, and its
    // `installed_downgrade` test (`highest_in_slot in graph`,
    // dep_check.py:531-541) never finds the `nomerge` foo-3, so
    // `dev-libs/foo` (foo-1) is not a downgrade and is chosen over qux.
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        "|| ( dev-libs/foo dev-libs/qux ) <dev-libs/foo-2",
    );
    assert_eq!(mergelist(dir.path()), expected());
}

#[test]
fn a_dependency_on_the_argument_cp_does_not_merge_the_onlydeps_node() {
    // foo-1 (merged for `<dev-libs/foo-2`) needs lib-1 too, so lib-1's
    // `dev-libs/foo` is reached from a merged package; it was matched to
    // foo-1, not to the argument's nomerge foo-3, which stays unmerged.
    let dir = tempfile::tempdir().unwrap();
    tree(
        dir.path(),
        "|| ( dev-libs/foo dev-libs/qux ) <dev-libs/foo-2",
    );
    ebuild(
        dir.path(),
        "dev-libs/foo-1",
        &[("EAPI", "8"), ("RDEPEND", "dev-libs/lib")],
    );
    assert_eq!(
        mergelist(dir.path()),
        vec!["dev-libs/lib-1".to_string(), "dev-libs/foo-1".to_string()]
    );
}
