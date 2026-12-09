//! Autounmask keyword and package.mask changes of thread T14, checked
//! against emerge 3.0.83 with `theseus check`: which `_autounmask_levels`
//! level selects a package, what `_pkg_visibility_check` records on the way
//! (depgraph.py:7540-7695), and which recorded changes a run reports.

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
    if !lines.iter().any(|(key, _)| *key == "KEYWORDS") {
        text.push_str("KEYWORDS=\"amd64\"\n");
    }
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &text,
    );
}

/// An installed package: its vdb entry, with the given files.
fn installed(root: &Path, cpv: &str, files: &[(&str, &str)]) {
    let dir = root.join("var/db/pkg").join(cpv);
    let has = |name: &str| files.iter().any(|(key, _)| *key == name);
    for (key, value) in files {
        write(&dir.join(key), &format!("{value}\n"));
    }
    if !has("SLOT") {
        write(&dir.join("SLOT"), "0\n");
    }
    if !has("repository") {
        write(&dir.join("repository"), "gentoo\n");
    }
    if !has("KEYWORDS") {
        write(&dir.join("KEYWORDS"), "amd64\n");
    }
    write(&dir.join("CONTENTS"), "");
    write(&dir.join("BUILD_TIME"), "0\n");
    let pf = cpv.rsplit_once('/').unwrap().1;
    let ebuild: String = files
        .iter()
        .map(|(key, value)| format!("{key}=\"{value}\"\n"))
        .collect();
    write(&dir.join(format!("{pf}.ebuild")), &ebuild);
}

/// The run's outcome and its merge list, with `--autounmask=y` added.
fn resolve(root: &Path, args: &[&str]) -> diverge::depgraph::ResolveOutcome {
    let session = Session::load(root, root).unwrap();
    let mut all = vec!["--autounmask=y"];
    all.extend_from_slice(args);
    session
        .resolve_with_mergelist_state(&EmergeRequest::parse(all).unwrap())
        .0
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

#[test]
fn installed_package_is_kept_before_any_autounmask_level() {
    // _select_pkg_highest_available_imp's level-less call (depgraph.py:
    // 7543-7545) sees no visible ebuild for dev-libs/q and accepts the
    // installed q-1 without a visibility check (:8024); `pkg is not None`
    // ends the level loop (:7559-7560), so q-2's ~amd64 is never recorded.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/p-1",
        &[("EAPI", "8"), ("RDEPEND", "dev-libs/q")],
    );
    ebuild(
        dir.path(),
        "dev-libs/q-2",
        &[("EAPI", "8"), ("KEYWORDS", "~amd64")],
    );
    installed(
        dir.path(),
        "dev-libs/q-1",
        &[("EAPI", "8"), ("COUNTER", "1")],
    );

    let outcome = resolve(dir.path(), &["dev-libs/p"]);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, strings(&["dev-libs/p-1"]));
    assert!(outcome.unstable_keywords.is_empty());

    // Counter-case: nothing installed, so the unstable keywords level
    // selects q-2 and records its keyword.
    fs::remove_dir_all(dir.path().join("var/db/pkg/dev-libs/q-1")).unwrap();
    let outcome = resolve(dir.path(), &["dev-libs/p"]);
    assert_eq!(outcome.unstable_keywords, strings(&["dev-libs/q-2"]));
}

#[test]
fn a_sibling_that_keeps_its_installed_package_records_no_keyword() {
    // _minimize_children selects every atom (depgraph.py:4776-4786) before
    // dev-libs/missing fails; dev-libs/q keeps the installed q-1 at the
    // level-less call, so no keyword change is recorded for q-2.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/p-1",
        &[("EAPI", "8"), ("RDEPEND", "dev-libs/q dev-libs/missing")],
    );
    ebuild(
        dir.path(),
        "dev-libs/q-2",
        &[("EAPI", "8"), ("KEYWORDS", "~amd64")],
    );
    installed(
        dir.path(),
        "dev-libs/q-1",
        &[("EAPI", "8"), ("COUNTER", "1")],
    );

    let outcome = resolve(dir.path(), &["dev-libs/p"]);
    assert!(outcome.error.is_some());
    assert!(outcome.unstable_keywords.is_empty());

    fs::remove_dir_all(dir.path().join("var/db/pkg/dev-libs/q-1")).unwrap();
    let outcome = resolve(dir.path(), &["dev-libs/p"]);
    assert_eq!(outcome.unstable_keywords, strings(&["dev-libs/q-2"]));
}

#[test]
fn update_replaces_an_installed_package_whose_ebuild_needs_a_keyword() {
    // With --update the level-less call checks the installed u-1.5 with
    // `_equiv_ebuild_visible` at no autounmask level (depgraph.py:8059-8075):
    // its ~amd64 ebuild is not visible there, so the stable u-1 is selected
    // and no keyword change is recorded.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "dev-libs/u-1", &[("EAPI", "8")]);
    ebuild(
        dir.path(),
        "dev-libs/u-1.5",
        &[("EAPI", "8"), ("KEYWORDS", "~amd64")],
    );
    installed(
        dir.path(),
        "dev-libs/u-1.5",
        &[("EAPI", "8"), ("COUNTER", "1")],
    );

    let outcome = resolve(dir.path(), &["--update", "dev-libs/u"]);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, strings(&["dev-libs/u-1"]));
    assert!(outcome.unstable_keywords.is_empty());
}

#[test]
fn the_package_mask_level_respects_keywords_again() {
    // `_autounmask_levels` (depgraph.py:7522-7529): "USE + license + masks"
    // turns allow_unstable_keywords off again, so the masked stable n-2 is
    // selected with a package.mask change before the masked ~amd64 n-2-r1.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "dev-libs/n-2", &[("EAPI", "8")]);
    ebuild(
        dir.path(),
        "dev-libs/n-2-r1",
        &[("EAPI", "8"), ("KEYWORDS", "~amd64")],
    );
    // The user package.mask applies on top of a profile.
    write(
        &dir.path().join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
    write(
        &dir.path().join("etc/portage/package.mask"),
        ">=dev-libs/n-2\n",
    );

    let outcome = resolve(dir.path(), &["dev-libs/n"]);
    assert_eq!(outcome.mergelist, strings(&["dev-libs/n-2"]));
    assert!(outcome.unstable_keywords.is_empty());
    assert_eq!(outcome.p_mask_changes, strings(&["dev-libs/n-2"]));
}

/// a-1's DEPEND: both atoms of dev-libs/q, in the given order; q-1.5 and
/// q-2 (SLOT 2) are ~amd64.
fn already_unmasked_tree(root: &Path, depend: &str) {
    base(root);
    ebuild(root, "dev-libs/a-1", &[("EAPI", "8"), ("DEPEND", depend)]);
    ebuild(
        root,
        "dev-libs/q-1.5",
        &[("EAPI", "8"), ("KEYWORDS", "~amd64")],
    );
    ebuild(
        root,
        "dev-libs/q-2",
        &[("EAPI", "8"), ("KEYWORDS", "~amd64"), ("SLOT", "2")],
    );
}

#[test]
fn a_package_already_unmasked_is_selected_at_the_use_level() {
    // `=q-1.5` is selected first and records q-1.5's keyword. For
    // `dev-libs/q` the USE level refuses q-2 but accepts q-1.5 ("Package
    // has already been unmasked", depgraph.py:7636-7653), so q-2's keyword
    // is never recorded.
    let dir = tempfile::tempdir().unwrap();
    already_unmasked_tree(dir.path(), "=dev-libs/q-1.5 dev-libs/q");
    let outcome = resolve(dir.path(), &["dev-libs/a"]);
    assert_eq!(outcome.unstable_keywords, strings(&["dev-libs/q-1.5"]));

    // In the other order `dev-libs/q` is selected first, at the unstable
    // keywords level, which takes q-2.
    let dir = tempfile::tempdir().unwrap();
    already_unmasked_tree(dir.path(), "dev-libs/q =dev-libs/q-1.5");
    let outcome = resolve(dir.path(), &["dev-libs/a"]);
    assert_eq!(
        outcome.unstable_keywords,
        strings(&["dev-libs/q-1.5", "dev-libs/q-2"])
    );
}

#[test]
fn a_keyword_change_carried_by_backtracking_is_reported() {
    // The first run selects y-2 (~amd64) for x-1's PDEPEND and records its
    // keyword before `=dev-libs/z-1` fails. `_feedback_config` copies the
    // change into the node the rerun starts from (backtracking.py), and the
    // rerun with x-1 masked succeeds with x-0. y-2 is not in that graph, so
    // need_config_change does not fail it (`_have_autounmask_changes`,
    // depgraph.py:11887-11904), but the change is still reported.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/x-1",
        &[("EAPI", "8"), ("PDEPEND", "dev-libs/y =dev-libs/z-1")],
    );
    ebuild(dir.path(), "dev-libs/x-0", &[("EAPI", "8")]);
    ebuild(
        dir.path(),
        "dev-libs/y-2",
        &[
            ("EAPI", "8"),
            ("KEYWORDS", "~amd64"),
            ("PDEPEND", "=dev-libs/z-3"),
        ],
    );

    let outcome = resolve(dir.path(), &["dev-libs/x"]);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, strings(&["dev-libs/x-0"]));
    assert_eq!(outcome.unstable_keywords, strings(&["dev-libs/y-2"]));
}

#[test]
fn a_use_dependency_only_a_keyword_change_can_select_does_not_backtrack() {
    // `>=q-2[-doc]`: q-3 lacks IUSE doc, and only its ~amd64 keyword makes
    // it visible. `_add_dep` selects `dep.atom.without_use` through the
    // autounmask levels (depgraph.py:3488-3499, 7549-7575), finds q-3 and
    // records no "missing dependency": the run fails without backtracking
    // to p-0, with q-3's keyword change recorded.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "dev-libs/p-1",
        &[("EAPI", "8"), ("RDEPEND", ">=dev-libs/q-2[-doc]")],
    );
    ebuild(dir.path(), "dev-libs/p-0", &[("EAPI", "8")]);
    ebuild(
        dir.path(),
        "dev-libs/q-3",
        &[("EAPI", "8"), ("KEYWORDS", "~amd64")],
    );

    let outcome = resolve(dir.path(), &["dev-libs/p"]);
    assert!(outcome.error.is_some());
    assert_eq!(outcome.unstable_keywords, strings(&["dev-libs/q-3"]));

    // With --autounmask=n no level runs: the dependency is missing, p-1 is
    // masked and p-0 is merged.
    let session = Session::load(dir.path(), dir.path()).unwrap();
    let outcome = session
        .resolve_with_autounmask_state(
            &EmergeRequest::parse(["--autounmask=n", "dev-libs/p"]).unwrap(),
        )
        .outcome;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, strings(&["dev-libs/p-0"]));
}
