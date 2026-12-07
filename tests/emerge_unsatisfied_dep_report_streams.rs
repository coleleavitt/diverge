//! `emerge --pretend` output for an unsatisfied dependency, checked
//! against Portage `_emerge/depgraph.py` `_show_unsatisfied_dep`.
//!
//! - The masked_packages candidates come from
//!   `db.xmatch("match-all-cpv-only", atom.without_use)`, which tests only the
//!   cp and the version on bare cpv strings. An ebuild whose EAPI is
//!   unsupported, or whose Package is invalid, is appended to masked_packages
//!   before `atom_set.findAtomForPackage(pkg)` checks the slot, so it is
//!   listed even when its SLOT does not match the atom.
//! - The "(dependency required by ...)" chain comes from `_get_dep_chain`,
//!   whose `extract_affecting_use(dep_str, atom)` keeps only the tokens equal
//!   to `atom` as strings: the evaluated unsatisfied atom (`target_atom`) for
//!   the start node, `patom.unevaluated_atom` for every parent above it.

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
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, eapi: &str, slot: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"{eapi}\"\nSLOT=\"{slot}\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn stderr(root: &Path, args: &[&str]) -> String {
    let session = Session::load(root, root).unwrap();
    session
        .pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
        .1
}

// _show_unsatisfied_dep: an invalid ebuild in another slot is still a
// masked_packages entry (match-all-cpv-only ignores the slot).
#[test]
fn an_invalid_ebuild_in_another_slot_is_listed_as_masked() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "cat/a-1", "5", "0", "", "cat/c:2");
    add_ebuild(dir.path(), "cat/c-1", "5", "0", "", "foo? ( cat/x )");
    // A valid ebuild in the wrong slot fails findAtomForPackage: not listed.
    add_ebuild(dir.path(), "cat/c-2", "5", "0", "", "");

    let err = stderr(dir.path(), &["-p", "cat/a"]);
    assert!(
        err.starts_with(
            "\n!!! All ebuilds that could satisfy \"cat/c:2\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - cat/c-1::gentoo (masked by: invalid: RDEPEND: USE flag 'foo' referenced in conditional 'foo?' is not in IUSE)\n\
             \n\
             (dependency required by \"cat/a-1::gentoo\" [ebuild])\n\
             (dependency required by \"cat/a\" [argument])\n\
             For more information, see the MASKED PACKAGES section"
        ),
        "{err}"
    );
    assert!(!err.contains("cat/c-2"), "{err}");
}

// get_mask_info builds no Package for an unsupported EAPI, so the cpv goes
// to masked_packages whatever its slot.
#[test]
fn an_unsupported_eapi_ebuild_in_another_slot_is_listed_as_masked() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "cat/c-1", "99", "0", "", "");

    let err = stderr(dir.path(), &["-p", "cat/c:2"]);
    assert!(
        err.starts_with(
            "\n!!! All ebuilds that could satisfy \"cat/c:2\" have been masked.\n\
             !!! One of the following masked packages is required to complete your request:\n\
             - cat/c-1::gentoo (masked by: EAPI 99)\n"
        ),
        "{err}"
    );
}

// match-all-cpv-only still applies the version operator.
#[test]
fn an_invalid_ebuild_outside_the_version_range_is_not_listed() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "cat/a-1", "5", "0", "", ">=cat/c-2");
    add_ebuild(dir.path(), "cat/c-1", "5", "0", "", "foo? ( cat/x )");

    let err = stderr(dir.path(), &["-p", "cat/a"]);
    assert!(
        err.starts_with("\nemerge: there are no ebuilds to satisfy \">=cat/c-2\".\n"),
        "{err}"
    );
}

fn chain_line(cpv_flags: &str) -> String {
    format!("(dependency required by \"{cpv_flags}\" [ebuild])\n")
}

// _get_dep_chain's start node compares the evaluated atom (cat/d[foo]) with
// the token as written (cat/d[foo=]): no affecting flag.
#[test]
fn the_start_node_matches_the_evaluated_atom_exactly() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "cat/a-1",
        "5",
        "0",
        "+foo",
        "foo? ( cat/d[foo=] )",
    );
    let err = stderr(dir.path(), &["-p", "cat/a"]);
    assert!(
        err.contains("there are no ebuilds to satisfy \"cat/d[foo=]\""),
        "{err}"
    );
    assert!(err.contains(&chain_line("cat/a-1::gentoo")), "{err}");

    // An unconditional token equal to the atom: a different token with the
    // same package (cat/d[bar]) does not make its conditional affecting.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "cat/a-1",
        "5",
        "0",
        "+foo",
        "cat/d foo? ( cat/d[bar] )",
    );
    let err = stderr(dir.path(), &["-p", "cat/a"]);
    assert!(err.contains(&chain_line("cat/a-1::gentoo")), "{err}");

    // The token as written equals the evaluated atom: its flag is shown.
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "cat/a-1", "5", "0", "+foo", "foo? ( cat/d )");
    let err = stderr(dir.path(), &["-p", "cat/a"]);
    assert!(err.contains(&chain_line("cat/a-1::gentoo[foo]")), "{err}");
}

// Every parent above the start node is named through
// patom.unevaluated_atom: its own token (with conditional USE deps) counts,
// another token for the same package does not.
#[test]
fn outer_parents_match_the_unevaluated_atom_exactly() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "cat/top-1",
        "5",
        "0",
        "+foo bar",
        "foo? ( cat/a ) bar? ( cat/a[baz] )",
    );
    add_ebuild(dir.path(), "cat/a-1", "5", "0", "baz", "cat/d");
    let err = stderr(dir.path(), &["-p", "cat/top"]);
    assert!(
        err.contains(&format!(
            "{}{}",
            chain_line("cat/a-1::gentoo"),
            chain_line("cat/top-1::gentoo[foo]")
        )),
        "{err}"
    );

    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "cat/top-1",
        "5",
        "0",
        "+foo",
        "foo? ( cat/a[foo?] )",
    );
    add_ebuild(
        dir.path(),
        "cat/a-1",
        "5",
        "0",
        "+foo",
        "foo? ( cat/d[foo?] )",
    );
    let err = stderr(dir.path(), &["-p", "cat/top"]);
    assert!(
        err.contains(&format!(
            "{}{}",
            chain_line("cat/a-1::gentoo"),
            chain_line("cat/top-1::gentoo[foo]")
        )),
        "{err}"
    );
}

// The autounmask "# required by" comments use the same _get_dep_chain
// parents (unevaluated atoms, exact match).
#[test]
fn autounmask_comments_match_the_unevaluated_atom_exactly() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "cat/top-1",
        "5",
        "0",
        "+foo bar",
        "foo? ( cat/b[x] ) bar? ( cat/b[y] )",
    );
    add_ebuild(dir.path(), "cat/b-1", "5", "0", "x y", "");
    let err = stderr(dir.path(), &["-p", "cat/top"]);
    assert!(
        err.contains("# required by cat/top-1::gentoo[foo]\n# required by cat/top (argument)\n"),
        "{err}"
    );
}

// _show_unsatisfied_dep: with atom.repo set, `repo_list = [atom.repo]` and a
// cpv is skipped when `not db.cpv_exists(cpv, myrepo=repo)` (and xmatch's
// `mytree` comes from `mydep.repo`), before get_mask_info and the invalid
// append. So an invalid cat/c-1 that exists only in gentoo is not listed for
// `cat/c:2::other`. The atom is an argument: Package._validate_deps rejects a
// repo dependency inside an ebuild's dependency string in every EAPI.
#[test]
fn an_invalid_ebuild_in_another_repo_is_not_listed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    base(root);
    write(
        &root.join("var/db/repos/other/profiles/repo_name"),
        "other\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n\n[other]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display(),
            root.join("var/db/repos/other").display()
        ),
    );
    add_ebuild(root, "cat/c-1", "5", "0", "", "foo? ( cat/x )");

    let err = stderr(root, &["-p", "cat/c:2::other"]);
    assert!(
        err.starts_with("\nemerge: there are no ebuilds to satisfy \"cat/c:2::other\".\n"),
        "{err}"
    );
    assert!(!err.contains("have been masked"), "{err}");
    assert!(!err.contains("cat/c-1"), "{err}");

    // The same atom without the repo lists it (slot ignored).
    let err = stderr(root, &["-p", "cat/c:2"]);
    assert!(
        err.contains("- cat/c-1::gentoo (masked by: invalid: "),
        "{err}"
    );
}
