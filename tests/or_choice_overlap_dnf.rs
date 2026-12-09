//! dep_check (portage/dep/dep_check.py) runs `_overlap_dnf` on each
//! dependency string: `|| ( )` groups sharing a cp are deduplicated by text
//! and, when several remain, replaced by `_dnf_convert`'s product of their
//! choices. When the string changed (`dnf = mysplit is not orig_split`),
//! dep_zapdeps gets `minimize_slots=True` and sorts every bin of every group
//! in that string by `new_slot_count` (slots matched by neither the
//! installed packages nor the graph) before its promotion loop. A string
//! without overlapping groups keeps the plain bin order.

use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn mergelist(top: &[(&str, &str)], installed: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    let mut body = String::new();
    for (key, value) in top {
        body.push_str(&format!("{key}=\"{value}\"\n"));
    }
    write(
        &repo.join("sci-libs/root/root-1.ebuild"),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n{body}"),
    );
    for pn in ["p", "q", "r", "s", "t", "u"] {
        write(
            &repo.join(format!("sci-libs/{pn}/{pn}-1.ebuild")),
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
        );
    }
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    for cpv in installed {
        diverge::vardb::record_install(
            &diverge::vardb::vdb_path(root),
            cpv,
            &PackageMetadata {
                slot: Some("0".to_string()),
                eapi: Some("7".to_string()),
                keywords: vec!["amd64".to_string()],
                ..PackageMetadata::default()
            },
            &[],
        )
        .unwrap();
    }
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--pretend", "sci-libs/root"]).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let mut merged: Vec<String> = outcome
        .mergelist
        .iter()
        .filter(|entry| !entry.contains("root-1"))
        .cloned()
        .collect();
    merged.sort();
    merged
}

/// `_overlap_dnf` drops a repeated group (one `paren_enclose` text), so the
/// installed choice of the remaining group is kept; the first listed choice
/// is not pulled in for the repeat.
#[test]
fn repeated_group_keeps_installed_choice() {
    let list = mergelist(
        &[(
            "RDEPEND",
            "|| ( sci-libs/p sci-libs/q ) || ( sci-libs/p sci-libs/q )",
        )],
        &["sci-libs/q-1"],
    );
    assert!(list.is_empty(), "{list:?}");
}

/// bug #632026: `|| ( p q ) || ( r q )` becomes `|| ( ( p r ) ( p q ) ( q r )
/// ( q q ) )`; with nothing installed `( q q )` has one new slot and wins.
#[test]
fn overlapping_groups_share_one_package() {
    let list = mergelist(
        &[(
            "RDEPEND",
            "|| ( sci-libs/p sci-libs/q ) || ( sci-libs/r sci-libs/q )",
        )],
        &[],
    );
    assert_eq!(list.len(), 1, "{list:?}");
    assert!(list[0].contains("sci-libs/q-1"), "{list:?}");
}

/// With r installed, `( p r )` has one new slot like `( q q )` and comes
/// first in product order (the sort is stable).
#[test]
fn installed_slot_is_not_new() {
    let list = mergelist(
        &[(
            "RDEPEND",
            "|| ( sci-libs/p sci-libs/q ) || ( sci-libs/r sci-libs/q )",
        )],
        &["sci-libs/r-1"],
    );
    assert_eq!(list.len(), 1, "{list:?}");
    assert!(list[0].contains("sci-libs/p-1"), "{list:?}");
}

/// A slot another dependency string already put in the graph (graph_db) is
/// not new either.
#[test]
fn graph_slot_is_not_new() {
    let list = mergelist(
        &[
            (
                "RDEPEND",
                "|| ( sci-libs/p sci-libs/q ) || ( sci-libs/r sci-libs/q )",
            ),
            ("DEPEND", "sci-libs/r"),
        ],
        &[],
    );
    assert_eq!(list.len(), 2, "{list:?}");
    assert!(
        list.iter().any(|entry| entry.contains("sci-libs/p-1")),
        "{list:?}"
    );
    assert!(
        list.iter().any(|entry| entry.contains("sci-libs/r-1")),
        "{list:?}"
    );
}

/// minimize_slots covers every group of a string `_overlap_dnf` rewrote,
/// so a non-overlapping `|| ( ( s t ) u )` there takes u ...
#[test]
fn minimize_slots_covers_the_whole_string() {
    let list = mergelist(
        &[(
            "RDEPEND",
            "|| ( sci-libs/p sci-libs/q ) || ( sci-libs/r sci-libs/q ) || ( ( sci-libs/s sci-libs/t ) sci-libs/u )",
        )],
        &[],
    );
    assert_eq!(list.len(), 2, "{list:?}");
    assert!(
        list.iter().any(|entry| entry.contains("sci-libs/q-1")),
        "{list:?}"
    );
    assert!(
        list.iter().any(|entry| entry.contains("sci-libs/u-1")),
        "{list:?}"
    );
}

/// ... while the same group in a string without overlap keeps ( s t ).
#[test]
fn no_overlap_keeps_bin_order() {
    let list = mergelist(
        &[("RDEPEND", "|| ( ( sci-libs/s sci-libs/t ) sci-libs/u )")],
        &[],
    );
    assert_eq!(list.len(), 2, "{list:?}");
    assert!(
        list.iter().any(|entry| entry.contains("sci-libs/s-1")),
        "{list:?}"
    );
    assert!(
        list.iter().any(|entry| entry.contains("sci-libs/t-1")),
        "{list:?}"
    );
}
