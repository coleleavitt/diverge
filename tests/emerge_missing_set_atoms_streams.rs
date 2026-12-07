//! The "Ebuilds for the following packages are either all masked or don't
//! exist" report for set atoms nothing provides.
//!
//! Portage's `depgraph.display_problems` writes it with `writemsg`, so it goes
//! to stderr after `display()` has printed the merge list on stdout, and it
//! does not make `action_build` fail: a successful graph still exits 0. The
//! "Problems have been detected with your world file" lines come first only
//! when the "world" set was requested (`"world" in
//! self._dynamic_config.sets[root].sets`) and the atom is in the world file.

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
    write(
        &root.join("var/db/repos/gentoo/app-misc/top/top-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("var/lib/portage/world"),
        "app-misc/top\napp-misc/gone\n",
    );
}

fn streams(root: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let session = Session::load(root, root).unwrap();
    session.dispatch_streams_status(&EmergeRequest::parse(args.iter().copied()).unwrap())
}

const MISSING: &str = "\n!!! Ebuilds for the following packages are either all\n!!! masked or don't exist:\napp-misc/gone\n";
const WORLD_PROBLEMS: &str = "\n!!! Problems have been detected with your world file\n!!! Please run emaint --check world\n\n";

#[test]
fn missing_set_atoms_go_to_stderr_and_keep_exit_zero() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());

    // @world requested: the world-file note, then the missing atoms.
    let (stdout, stderr, status) = streams(dir.path(), &["-p", "@world"]);
    assert!(stdout.contains("app-misc/top-1"), "{stdout}");
    assert!(!stdout.contains("!!!"), "{stdout}");
    assert_eq!(stderr, format!("{WORLD_PROBLEMS}{MISSING}"));
    assert_eq!(status, Some(0));

    // Only @selected: "world" is not among the requested sets, so no note.
    let (stdout, stderr, status) = streams(dir.path(), &["-p", "@selected"]);
    assert!(stdout.contains("app-misc/top-1"), "{stdout}");
    assert_eq!(stderr, MISSING);
    assert_eq!(status, Some(0));

    // With --fetchonly display() is skipped, display_problems still runs.
    let (stdout, stderr, status) = streams(dir.path(), &["-p", "--fetchonly", "@world"]);
    assert!(!stdout.contains("!!!"), "{stdout}");
    assert_eq!(stderr, format!("{WORLD_PROBLEMS}{MISSING}"));
    assert_eq!(status, Some(0));
}

/// depgraph._resolve puts a "selected"/"world" atom in `_missing_args`
/// when no visible ebuild matches it, even when the atom's package is
/// installed and the run is selective (--update, --noreplace): the installed
/// package does not stand in for a masked, keyword-masked or invalid ebuild.
/// A plain argument atom (AtomArg) in the same run keeps its installed
/// package and is not reported.
#[test]
fn installed_world_atoms_without_a_visible_ebuild_are_missing() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());
    let repo = dir.path().join("var/db/repos/gentoo");
    // gone-1: only a keyword-masked ebuild; bad-1: invalid metadata (IUSE
    // defaults are not allowed in EAPI 0); plain-1: keyword-masked, given as
    // a plain argument.
    write(
        &repo.join("app-misc/gone/gone-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"~amd64\"\n",
    );
    write(
        &repo.join("app-misc/bad/bad-1.ebuild"),
        "EAPI=\"0\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"+foo\"\n",
    );
    write(
        &repo.join("app-misc/plain/plain-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"~amd64\"\n",
    );
    for pkg in ["top-1", "gone-1", "bad-1", "plain-1"] {
        let vdb = dir.path().join("var/db/pkg/app-misc").join(pkg);
        write(&vdb.join("SLOT"), "0\n");
        write(&vdb.join("EAPI"), "7\n");
        write(&vdb.join("KEYWORDS"), "amd64\n");
        write(&vdb.join("repository"), "gentoo\n");
    }
    write(
        &dir.path().join("var/lib/portage/world"),
        "app-misc/top\napp-misc/gone\napp-misc/bad\n",
    );

    for args in [
        &["-puDN", "@world"][..],
        &["-pu", "@world", "app-misc/plain"][..],
        &["-p", "--noreplace", "@world"][..],
    ] {
        let (stdout, stderr, status) = streams(dir.path(), args);
        assert!(!stdout.contains("!!!"), "{args:?}: {stdout}");
        assert_eq!(
            stderr,
            format!(
                "{WORLD_PROBLEMS}\n!!! Ebuilds for the following packages are either all\n!!! masked or don't exist:\napp-misc/bad app-misc/gone\n"
            ),
            "{args:?}"
        );
        assert_eq!(status, Some(0), "{args:?}");
    }
}

#[test]
fn a_failed_pretend_resolution_still_exits_one() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());
    write(
        &dir.path()
            .join("var/db/repos/gentoo/app-misc/top/top-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"app-misc/absent\"\n",
    );
    let (_, stderr, status) = streams(dir.path(), &["-p", "app-misc/top"]);
    assert!(stderr.contains("app-misc/absent"), "{stderr}");
    assert_eq!(status, Some(1));
}
