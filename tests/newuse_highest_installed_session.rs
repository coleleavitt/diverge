//! Portage `depgraph._select_pkg_highest_available_imp`
//! (`_emerge/depgraph.py`) compares USE/IUSE for `--newuse` at two points
//! only: the selected ebuild against the installed package of the same cpv
//! (:8354-8373), and otherwise the selected ebuild (myeb) against the first
//! installed match of the descending installed walk (:7162-7164,
//! :8276-8331), whatever slot either is in. Under `--update` that walk
//! skips installed packages that fail _pkg_visibility_check or
//! _equiv_ebuild_visible (:8024-8076), unless the package is a dependency
//! `_want_update_pkg` refuses (:8016-8023); an --exclude'd package ends the
//! walk uncompared (:8280-8285). An installed package in the ebuild's slot
//! that does not end the walk is never compared.

use std::fs;
use std::path::Path;

use diverge::dbapi::PackageMetadata;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

struct Installed<'a> {
    cpv: &'a str,
    slot: &'a str,
    iuse: &'a [&'a str],
    rdepend: &'a str,
}

fn mergelist(ebuilds: &[(&str, &str)], installed: &[Installed<'_>], args: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for (path, body) in ebuilds {
        write(
            &repo.join(format!("{path}.ebuild")),
            &format!("EAPI=\"5\"\n{body}"),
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
    for package in installed {
        let mut deps = std::collections::BTreeMap::new();
        if !package.rdepend.is_empty() {
            deps.insert("RDEPEND".to_string(), package.rdepend.to_string());
        }
        diverge::vardb::record_install(
            &diverge::vardb::vdb_path(root),
            package.cpv,
            &PackageMetadata {
                slot: Some(package.slot.to_string()),
                eapi: Some("5".to_string()),
                iuse: package.iuse.iter().map(|flag| flag.to_string()).collect(),
                keywords: vec!["amd64".to_string()],
                repo: Some("gentoo".to_string()),
                deps,
                ..PackageMetadata::default()
            },
            &[],
        )
        .unwrap();
    }
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(args.iter().copied()).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome.mergelist
}

const B1: (&str, &str) = (
    "app-misc/b/b-1",
    "SLOT=\"1\"\nKEYWORDS=\"amd64\"\nIUSE=\"bar\"\n",
);
const B2_UNSTABLE: (&str, &str) = (
    "app-misc/b/b-2",
    "SLOT=\"2\"\nKEYWORDS=\"~amd64\"\nIUSE=\"bar\"\n",
);

// :8276-8331 compares myeb (b-1) with the highest installed match (b-2,
// same IUSE), so the lower installed b-0.5 in b-1's slot never counts and
// avoid_update returns the installed package (:8503-8508).
#[test]
fn lower_installed_in_ebuild_slot_is_not_compared() {
    let installed = [
        Installed {
            cpv: "app-misc/b-0.5",
            slot: "1",
            iuse: &[],
            rdepend: "",
        },
        Installed {
            cpv: "app-misc/b-2",
            slot: "2",
            iuse: &["bar"],
            rdepend: "",
        },
    ];
    assert!(
        mergelist(
            &[B1, B2_UNSTABLE],
            &installed,
            &["--pretend", "--newuse", "app-misc/b"]
        )
        .is_empty()
    );
}

// The same walk for a dependency within --deep (:8016-8023 only skips
// the visibility checks for it).
#[test]
fn lower_installed_in_ebuild_slot_is_not_compared_for_a_dependency() {
    let installed = [
        Installed {
            cpv: "app-misc/a-1",
            slot: "0",
            iuse: &[],
            rdepend: "app-misc/b",
        },
        Installed {
            cpv: "app-misc/b-0.5",
            slot: "1",
            iuse: &[],
            rdepend: "",
        },
        Installed {
            cpv: "app-misc/b-2",
            slot: "2",
            iuse: &["bar"],
            rdepend: "",
        },
    ];
    let a = (
        "app-misc/a/a-1",
        "SLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"app-misc/b\"\n",
    );
    assert!(
        mergelist(
            &[a, B1, B2_UNSTABLE],
            &installed,
            &["--pretend", "--newuse", "--deep", "app-misc/a"]
        )
        .is_empty()
    );
}

// The highest installed match (b-2, no IUSE) differs from myeb (b-1) in
// another slot: `break` at :8331 leaves only myeb, so b-1 is merged.
#[test]
fn highest_installed_in_another_slot_is_compared() {
    let installed = [Installed {
        cpv: "app-misc/b-2",
        slot: "2",
        iuse: &[],
        rdepend: "",
    }];
    assert_eq!(
        mergelist(
            &[B1, B2_UNSTABLE],
            &installed,
            &["--pretend", "--newuse", "app-misc/b"]
        ),
        vec!["app-misc/b-1"]
    );
}

// Same-cpv comparison (:8354-8373): the installed b-1 lacks IUSE bar.
#[test]
fn installed_package_of_the_same_cpv_is_compared() {
    let installed = [Installed {
        cpv: "app-misc/b-1",
        slot: "1",
        iuse: &[],
        rdepend: "",
    }];
    assert_eq!(
        mergelist(&[B1], &installed, &["--pretend", "--newuse", "app-misc/b"]),
        vec!["app-misc/b-1"]
    );
}

// An --exclude'd installed package still ends the walk, but `not
// (installed and excluded_pkgs.findAtomForPackage(pkg, ...))` (:8280-8285)
// keeps it from being compared, so avoid_update returns it (:8503-8508);
// without --exclude it is compared and b-1 is merged.
#[test]
fn excluded_highest_installed_ends_the_walk_uncompared() {
    let installed = [Installed {
        cpv: "app-misc/b-2",
        slot: "2",
        iuse: &[],
        rdepend: "",
    }];
    assert!(
        mergelist(
            &[B1],
            &installed,
            &[
                "--pretend",
                "--newuse",
                "--exclude",
                "app-misc/b:2",
                "app-misc/b"
            ]
        )
        .is_empty()
    );
    assert_eq!(
        mergelist(&[B1], &installed, &["--pretend", "--newuse", "app-misc/b"]),
        vec!["app-misc/b-1"]
    );
}

// Under --update, _want_update_pkg(parent, pkg) is False for an
// --exclude'd package (:7333-7336), so `pass` (:8016-8023) skips the
// visibility checks for the dependency: the excluded b-2 without an ebuild
// ends the walk uncompared instead of being passed over, and `not
// self._want_update_pkg(parent, inst_pkg)` returns it (:8496-8501). Without
// --exclude, b-2 is passed over (:8073-8076) and the lower b-0.5 is compared
// with b-1. (A dependency, not an argument: --update's _greedy_slots would
// add app-misc/b:1 for an argument.)
#[test]
fn update_excluded_highest_installed_is_not_passed_over() {
    let installed = [
        Installed {
            cpv: "app-misc/a-1",
            slot: "0",
            iuse: &[],
            rdepend: "app-misc/b",
        },
        Installed {
            cpv: "app-misc/b-0.5",
            slot: "1",
            iuse: &[],
            rdepend: "",
        },
        Installed {
            cpv: "app-misc/b-2",
            slot: "2",
            iuse: &["bar"],
            rdepend: "",
        },
    ];
    let a = (
        "app-misc/a/a-1",
        "SLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"app-misc/b\"\n",
    );
    let b05 = ("app-misc/b/b-0.5", "SLOT=\"1\"\nKEYWORDS=\"amd64\"\n");
    assert!(
        mergelist(
            &[a, b05, B1],
            &installed,
            &[
                "--pretend",
                "--update",
                "--newuse",
                "--deep",
                "--exclude",
                "app-misc/b:2",
                "app-misc/a"
            ]
        )
        .is_empty()
    );
    assert_eq!(
        mergelist(
            &[a, b05, B1],
            &installed,
            &["--pretend", "--update", "--newuse", "--deep", "app-misc/a"]
        ),
        vec!["app-misc/b-1"]
    );
}

// Under --update the walk skips the installed b-2 whose ebuild is gone
// (_equiv_ebuild_visible, :8073-8076) and compares b-1 with its own
// ebuild; without --update b-2 is the compared package (:8024).
#[test]
fn update_skips_a_highest_installed_without_a_visible_ebuild() {
    let installed = [
        Installed {
            cpv: "app-misc/b-1",
            slot: "1",
            iuse: &["bar"],
            rdepend: "",
        },
        Installed {
            cpv: "app-misc/b-2",
            slot: "2",
            iuse: &[],
            rdepend: "",
        },
    ];
    assert_eq!(
        mergelist(
            &[B1],
            &installed,
            &["--pretend", "--update", "--newuse", "app-misc/b"]
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        mergelist(&[B1], &installed, &["--pretend", "--newuse", "app-misc/b"]),
        vec!["app-misc/b-1"]
    );
}
