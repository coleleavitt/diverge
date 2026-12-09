//! depgraph._select_files (_emerge/depgraph.py:5302-5357): a short name no
//! db has becomes `null/<name>` (or `virtual/<name>` for a profile
//! old-style virtual) and stays an argument; `_resolve` selects the
//! arguments in order, so an earlier failing argument is reported first,
//! and `_show_unsatisfied_dep` drops the `null/` (:6515-6516).

use std::fs;
use std::path::Path;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn session(root: &Path) -> diverge::session::Session {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    let metadata = "EAPI=8\nSLOT=0\nKEYWORDS=~amd64\n";
    write(&repo.join("app-misc/util/util-2.ebuild"), metadata);
    write(&repo.join("metadata/md5-cache/app-misc/util-2"), metadata);
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    diverge::session::Session::load(root, root).unwrap()
}

#[test]
fn an_unknown_short_name_fails_in_argument_order() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(dir.path());

    let (_, stderr, status) = session
        .dispatch_streams_status(&diverge::parse(["-p", "app-misc/util", "notacat"]).unwrap());
    assert_eq!(status, Some(1));
    assert!(
        stderr.starts_with(
            "\n!!! All ebuilds that could satisfy \"app-misc/util\" have been masked."
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("notacat"), "{stderr}");

    let (_, stderr, status) = session
        .dispatch_streams_status(&diverge::parse(["-p", "notacat", "app-misc/util"]).unwrap());
    assert_eq!(status, Some(1));
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds to satisfy \"notacat\".\n\n\
         emerge: searching for similar names... nothing similar found.\n"
    );
}

/// `_select_files` sends every argument whose part before a `:` names no
/// category through `_dep_expand` (depgraph.py:5293-5302, 4943-4972), an
/// operator, slot or USE dep included: `>=util-2` becomes
/// `>=app-misc/util-2`, and `_show_unsatisfied_dep` names the AtomArg as
/// typed (depgraph.py:6513-6514) in its masked report.
#[test]
fn a_category_less_atom_argument_is_dep_expanded() {
    let dir = tempfile::tempdir().unwrap();
    let session = session(dir.path());

    for target in [">=util-2", "util:0", "<util-3:0::gentoo"] {
        let (_, stderr, status) =
            session.dispatch_streams_status(&diverge::parse(["-p", target]).unwrap());
        assert_eq!(status, Some(1), "{target}");
        assert!(
            stderr.starts_with(&format!(
                "\n!!! All ebuilds that could satisfy \"{target}\" have been masked.\n\
                 !!! One of the following masked packages is required to complete your request:\n\
                 - app-misc/util-2::gentoo (masked by: ~amd64 keyword)\n"
            )),
            "{target}: {stderr}"
        );
    }
}

/// `_select_files` (depgraph.py:5316-5330): when a short name expands into
/// acct-group/acct-user/virtual categories and exactly one other, that one
/// is taken instead of reporting the name as ambiguous.
#[test]
fn a_short_name_prefers_its_single_non_virtual_category() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    let metadata = "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n";
    for cpv in ["virtual/util-1", "acct-user/util-1"] {
        let (cp, _) = cpv.rsplit_once('-').unwrap();
        let pn = cp.rsplit_once('/').unwrap().1;
        write(&repo.join(format!("{cp}/{pn}-1.ebuild")), metadata);
        write(&repo.join(format!("metadata/md5-cache/{cpv}")), metadata);
    }
    let session = session(root);

    let (_, stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["-p", ">=util-2"]).unwrap());
    assert_eq!(status, Some(1));
    assert!(
        stderr.starts_with("\n!!! All ebuilds that could satisfy \">=util-2\" have been masked."),
        "{stderr}"
    );
}

/// `get_virts_p` (VirtualsManager.py:45-109, 240-251): a short name the
/// profiles' `virtuals` file defines expands to `virtual/<name>`, but the
/// report names the AtomArg as typed: `_show_unsatisfied_dep` sets
/// `xinfo = f'"{myparent}"'` for an AtomArg (depgraph.py:6513-6514) and
/// `DependencyArg.__str__` returns `self.arg` (DependencyArg.py:34-35).
#[test]
fn a_profile_old_style_virtual_names_the_short_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("var/db/repos/gentoo/profiles/default");
    write(
        &profile.join("virtuals"),
        "virtual/foo app-misc/util
",
    );
    write(
        &profile.join("eapi"),
        "5
",
    );
    let session = session(root);
    std::os::unix::fs::symlink(&profile, root.join("etc/portage/make.profile")).unwrap();
    let session = {
        drop(session);
        diverge::session::Session::load(root, root).unwrap()
    };

    let (_, stderr, status) =
        session.dispatch_streams_status(&diverge::parse(["-p", "foo"]).unwrap());

    assert_eq!(status, Some(1));
    assert!(
        stderr.starts_with("\nemerge: there are no ebuilds to satisfy \"foo\".\n"),
        "{stderr}"
    );
}
