//! The USE string of installed packages in the merge list: `[uninstall]`
//! tasks and installed `[nomerge]` --tree parents.
//!
//! resolver/output.py `Display.__call__` calls `_display_use` for every
//! package (:822), whatever its type, so:
//! - `forced_flags = pkg.use.force | pkg.use.mask` (:194-196) parenthesizes
//!   the profile's use.force/use.mask flags of an installed package too
//!   (Package.py:675-684 reads them from the profile for any package);
//! - the string is gated only by `_create_use_string`'s `print_use_string`
//!   (`verbosity != 1 or "--verbose" in myopts`, output_helpers.py:197-199,
//!   273-274), with `all_flags = verbosity == 3 or quiet` (:196), so
//!   `-pqv` shows it, `-pq` and `-p` (nothing changed) do not.
//!
//! Expected lines checked against emerge with local_check.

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

fn tree(root: &Path) {
    let repo = root.join("var/db/repos/test_repo");
    write(&repo.join("profiles/repo_name"), "test_repo\n");
    write(&repo.join("profiles/categories"), "app-misc\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[DEFAULT]\nmain-repo = test_repo\n[test_repo]\nlocation = {}\n",
            repo.display()
        ),
    );
    let profile = root.join("etc/portage/make.profile");
    write(
        &profile.join("make.defaults"),
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\n",
    );
    // ResolverPlayground's test_profile forces the arch flag.
    write(&profile.join("use.force"), "x86\n");
    write(&root.join("etc/portage/make.conf"), "");
}

fn ebuild(root: &Path, cp: &str, ver: &str, body: &str) {
    let pn = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/test_repo")
            .join(cp)
            .join(format!("{pn}-{ver}.ebuild")),
        &format!("EAPI=\"5\"\nSLOT=\"0\"\nKEYWORDS=\"x86\"\n{body}"),
    );
}

fn installed(root: &Path, cpv: &str, iuse: &str, used: &str, rdepend: &str) {
    let pkg = root.join("var/db/pkg").join(cpv);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "5\n");
    write(&pkg.join("KEYWORDS"), "x86\n");
    write(&pkg.join("repository"), "test_repo\n");
    write(&pkg.join("IUSE"), &format!("{iuse}\n"));
    write(&pkg.join("USE"), &format!("{used}\n"));
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
}

fn stdout(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    session
        .pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
        .0
}

/// An `[uninstall]` task's forced flags are parenthesized at -v, and its
/// USE string shows under -q -v (all_flags from quiet) but not under -q.
#[test]
fn uninstall_use_string_has_forced_flags_and_follows_print_use_string() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    tree(root);
    ebuild(root, "app-misc/a", "1", "RDEPEND=\"!app-misc/b\"\n");
    installed(root, "app-misc/b-1", "x86 foo", "x86", "");

    let out = stdout(root, &["-pv", "app-misc/a"]);
    assert!(
        out.contains(
            "[uninstall     ] app-misc/b-1::test_repo  USE=\"(x86) -foo\" \n\
             [blocks b      ] app-misc/b (\"app-misc/b\" is soft blocking app-misc/a-1)\n"
        ),
        "{out}"
    );

    let out = stdout(root, &["-pqv", "app-misc/a"]);
    assert!(
        out.contains("[uninstall    ] app-misc/b-1  USE=\"(x86) -foo\" \n"),
        "{out}"
    );

    let out = stdout(root, &["-pq", "app-misc/a"]);
    assert!(out.contains("[uninstall    ] app-misc/b-1 \n"), "{out}");

    let out = stdout(root, &["-p", "app-misc/a"]);
    assert!(out.contains("[uninstall     ] app-misc/b-1 \n"), "{out}");
}

/// An installed `[nomerge]` parent that `_tree_display` shows above a merge
/// parenthesizes its forced flags too.
#[test]
fn installed_tree_parent_use_string_has_forced_flags() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    tree(root);
    ebuild(
        root,
        "app-misc/a",
        "1",
        "IUSE=\"x86\"\nRDEPEND=\"app-misc/c\"\n",
    );
    ebuild(root, "app-misc/c", "1", "");
    ebuild(root, "app-misc/c", "2", "");
    installed(root, "app-misc/a-1", "x86", "x86", "app-misc/c");
    installed(root, "app-misc/c-1", "", "", "");
    write(&root.join("var/lib/portage/world"), "app-misc/a\n");

    let out = stdout(root, &["-pvtuD", "@world"]);
    assert!(
        out.contains(
            "[nomerge       ] app-misc/a-1::test_repo  USE=\"(x86)\" \n\
             [ebuild     U  ]  app-misc/c-2::test_repo [1::test_repo] 0 KiB\n"
        ),
        "{out}"
    );
}
