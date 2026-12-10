//! `emerge -pN` cases of thread T821: a `:=` dependency beyond the update
//! depth whose installed match --newuse rejects. Portage's
//! `_select_pkg_highest_available_imp` then returns myeb, the best ebuild
//! (depgraph.py:8302-8331, :8536), and `_wrapped_add_pkg_dep_string` counts
//! an installed package as satisfying a `:=` atom only in that child's slot
//! and sub-slot (depgraph.py:4566-4575), so a child in another slot or
//! sub-slot is merged. Each expected line was checked against emerge with
//! `theseus local_check`.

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
        "dev-libs\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

/// An ebuild with the given metadata lines (`KEY="value"`), EAPI first.
fn ebuild(root: &Path, cpv: &str, lines: &[(&str, &str)]) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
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

/// An installed package: its vdb entry.
fn installed(root: &Path, cpv: &str, files: &[(&str, &str)]) {
    let dir = root.join("var/db/pkg").join(cpv);
    let has = |name: &str| files.iter().any(|(key, _)| *key == name);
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
    let ebuild: String = files
        .iter()
        .map(|(key, value)| format!("{key}=\"{value}\"\n"))
        .collect();
    write(&dir.join(format!("{pf}.ebuild")), &ebuild);
}

fn merge_lines(root: &Path, args: &[&str]) -> Vec<String> {
    let session = Session::load(root, root).unwrap();
    let (stdout, _) = session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    stdout
        .lines()
        .filter(|line| line.starts_with('['))
        .map(str::to_string)
        .collect()
}

/// A-1 (`dev-libs/B:=`, built against B:1) and B-1:1 installed with
/// USE="", every ebuild with IUSE="+foo".
fn tree(root: &Path, b2_slot: &str, b1_installed_slot: &str) {
    base(root);
    ebuild(
        root,
        "dev-libs/A-1",
        &[("EAPI", "7"), ("IUSE", "+foo"), ("RDEPEND", "dev-libs/B:=")],
    );
    ebuild(
        root,
        "dev-libs/B-1",
        &[("EAPI", "7"), ("IUSE", "+foo"), ("SLOT", b1_installed_slot)],
    );
    ebuild(
        root,
        "dev-libs/B-2",
        &[("EAPI", "7"), ("IUSE", "+foo"), ("SLOT", b2_slot)],
    );
    installed(
        root,
        "dev-libs/A-1",
        &[
            ("EAPI", "7"),
            ("IUSE", "foo"),
            ("USE", ""),
            ("RDEPEND", &format!("dev-libs/B:{b1_installed_slot}=")),
            ("COUNTER", "1"),
        ],
    );
    installed(
        root,
        "dev-libs/B-1",
        &[
            ("EAPI", "7"),
            ("IUSE", "foo"),
            ("USE", ""),
            ("SLOT", b1_installed_slot),
            ("COUNTER", "2"),
        ],
    );
}

#[test]
fn newuse_merges_a_slot_operator_child_in_another_slot() {
    // myeb is B-2:2; the installed B-1 ends the walk with other flags, so
    // B-2 is the child and no installed package is in slot 2.
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "2", "1");
    assert_eq!(
        merge_lines(dir.path(), &["-pN", "dev-libs/A"]),
        [
            "[ebuild  NS    ] dev-libs/B-2 [1] USE=\"foo*\" ",
            "[ebuild   R    ] dev-libs/A-1  USE=\"foo*\" ",
        ]
    );
}

#[test]
fn newuse_merges_a_slot_operator_child_in_another_sub_slot() {
    // Same slot, new sub-slot: the installed B-1 (0/1) is not in the
    // child's sub-slot, so the dependency is not satisfied.
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "0/2", "0/1");
    assert_eq!(
        merge_lines(dir.path(), &["-pN", "dev-libs/A"]),
        [
            "[ebuild     U  ] dev-libs/B-2 [1] USE=\"foo*\" ",
            "[ebuild   R    ] dev-libs/A-1  USE=\"foo*\" ",
        ]
    );
}

#[test]
fn newuse_keeps_the_installed_child_when_flags_match() {
    // The installed B-1 has the flags myeb B-2 would have: it is matched,
    // and beyond the depth it is returned (depgraph.py:8496-8501).
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "2", "1");
    for cpv in ["dev-libs/A-1", "dev-libs/B-1"] {
        write(
            &dir.path().join("var/db/pkg").join(cpv).join("USE"),
            "foo\n",
        );
    }
    assert_eq!(
        merge_lines(dir.path(), &["-pN", "dev-libs/A"]),
        Vec::<String>::new()
    );
}

#[test]
fn newuse_ignores_a_child_an_installed_package_in_its_slot_satisfies() {
    // B-2:2 is installed too, with other flags: the same-cpv check rejects
    // it (depgraph.py:8354-8373) and B-2's ebuild is the child, but the
    // installed B-2 is in its slot and sub-slot, so the dependency is
    // satisfied and ignored (:4466-4478).
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "2", "1");
    installed(
        dir.path(),
        "dev-libs/B-2",
        &[
            ("EAPI", "7"),
            ("IUSE", "foo"),
            ("USE", ""),
            ("SLOT", "2"),
            ("COUNTER", "3"),
        ],
    );
    assert_eq!(
        merge_lines(dir.path(), &["-pN", "dev-libs/A"]),
        ["[ebuild   R    ] dev-libs/A-1  USE=\"foo*\" "]
    );
}

#[test]
fn newuse_child_is_the_graph_node_another_dependency_then_reuses() {
    // The thread's case: A's `<dev-libs/B-3:=` pulls B-2 (2/2), so E's
    // `>=dev-libs/B-2` finds that node in slot 2 instead of selecting B-3
    // (find_existing_node, depgraph.py:8215-8260).
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "2/2", "1");
    ebuild(
        dir.path(),
        "dev-libs/A-1",
        &[
            ("EAPI", "7"),
            ("IUSE", "+foo"),
            ("RDEPEND", "<dev-libs/B-3:="),
        ],
    );
    ebuild(
        dir.path(),
        "dev-libs/B-3",
        &[("EAPI", "7"), ("IUSE", "+foo"), ("SLOT", "2/3")],
    );
    ebuild(
        dir.path(),
        "dev-libs/E-1",
        &[
            ("EAPI", "7"),
            ("IUSE", "+foo"),
            ("RDEPEND", ">=dev-libs/B-2"),
        ],
    );
    assert_eq!(
        merge_lines(dir.path(), &["-pN", "dev-libs/E", "dev-libs/A"]),
        [
            "[ebuild  NS    ] dev-libs/B-2 [1] USE=\"foo*\" ",
            "[ebuild  N     ] dev-libs/E-1  USE=\"foo\" ",
            "[ebuild   R    ] dev-libs/A-1  USE=\"foo*\" ",
        ]
    );
}
