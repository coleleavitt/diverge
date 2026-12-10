//! An argument package whose REQUIRED_USE is unmet, selected for a SetArg.
//!
//! `depgraph._resolve` writes "Problem resolving dependencies for <atom>
//! from <arg.arg>" when `_add_pkg` fails for a SetArg's atom
//! (`_emerge/depgraph.py:5657-5671`), and `_show_unsatisfied_dep` prints the
//! `_get_dep_chain(myparent)` of every parent that is not an AtomArg
//! (:7095-7107), naming a SetArg without parent nodes `[argument]`
//! (:6365-6370). That holds for `@selected` given on the command line and for
//! the internal `@__auto_slot_operator_replace_installed__` set
//! (`_gen_reinstall_sets`, :5479-5498; upstream
//! `tests/resolver/test_slot_operator_required_use.py`, bug 523048). Each
//! case was checked against emerge.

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
        "app-misc\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

/// An EAPI 5 ebuild with the given metadata lines (`KEY="value"`).
fn ebuild(root: &Path, cpv: &str, lines: &[(&str, &str)]) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    let mut text = String::from("EAPI=\"5\"\n");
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

/// An installed EAPI 5 package: its vdb entry, with the given files.
fn installed(root: &Path, cpv: &str, files: &[(&str, &str)]) {
    let dir = root.join("var/db/pkg").join(cpv);
    let has = |name: &str| files.iter().any(|(key, _)| *key == name);
    write(&dir.join("EAPI"), "5\n");
    for (key, value) in files {
        write(&dir.join(key), &format!("{value}\n"));
    }
    if !has("SLOT") {
        write(&dir.join("SLOT"), "0\n");
    }
    write(&dir.join("repository"), "gentoo\n");
    write(&dir.join("KEYWORDS"), "amd64\n");
    write(&dir.join("CONTENTS"), "");
    write(&dir.join("BUILD_TIME"), "0\n");
    let pf = cpv.rsplit_once('/').unwrap().1;
    let mut ebuild = String::from("EAPI=\"5\"\n");
    for (key, value) in files {
        ebuild.push_str(&format!("{key}=\"{value}\"\n"));
    }
    write(&dir.join(format!("{pf}.ebuild")), &ebuild);
}

fn stderr(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    session
        .pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
        .1
}

#[test]
fn selected_argument_names_its_set_and_chain() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(
        dir.path(),
        "app-misc/B-0",
        &[("IUSE", "x y"), ("REQUIRED_USE", "|| ( x y )")],
    );
    write(&dir.path().join("var/lib/portage/world"), "app-misc/B\n");

    assert_eq!(
        stderr(dir.path(), &["-p", "@selected"]),
        "\n\n!!! Problem resolving dependencies for app-misc/B from @selected\n\
         \n!!! The ebuild selected to satisfy \"app-misc/B\" has unmet requirements.\n\
         - app-misc/B-0::gentoo USE=\"-x -y\"\n\
         \n  The following REQUIRED_USE flag constraints are unsatisfied:\n\
         \x20   any-of ( x y )\n\
         \n\
         (dependency required by \"@selected\" [argument])\n"
    );
}

#[test]
fn slot_operator_replace_installed_set_names_itself() {
    // A-2 changes A's sub-slot, so the installed B-0 (built against A:0/1=)
    // is pulled in by @__auto_slot_operator_replace_installed__, whose B-0
    // ebuild has no x or y enabled.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    ebuild(dir.path(), "app-misc/A-1", &[("SLOT", "0/1")]);
    ebuild(dir.path(), "app-misc/A-2", &[("SLOT", "0/2")]);
    ebuild(
        dir.path(),
        "app-misc/B-0",
        &[
            ("RDEPEND", "app-misc/A:="),
            ("IUSE", "x y"),
            ("REQUIRED_USE", "|| ( x y )"),
        ],
    );
    installed(dir.path(), "app-misc/A-1", &[("SLOT", "0/1")]);
    installed(
        dir.path(),
        "app-misc/B-0",
        &[
            ("RDEPEND", "app-misc/A:0/1="),
            ("IUSE", "x y"),
            ("USE", "x"),
        ],
    );
    write(&dir.path().join("var/lib/portage/world"), "app-misc/B\n");

    assert_eq!(
        stderr(dir.path(), &["-p", "app-misc/A"]),
        "\n\n!!! Problem resolving dependencies for app-misc/B:0 from \
         @__auto_slot_operator_replace_installed__\n\
         \n!!! The ebuild selected to satisfy \"app-misc/B:0\" has unmet requirements.\n\
         - app-misc/B-0::gentoo USE=\"-x -y\"\n\
         \n  The following REQUIRED_USE flag constraints are unsatisfied:\n\
         \x20   any-of ( x y )\n\
         \n\
         (dependency required by \"@__auto_slot_operator_replace_installed__\" [argument])\n"
    );
}
