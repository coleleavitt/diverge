//! Merge order when `_complete_graph` adds the installed graph.
//!
//! Portage `_emerge/depgraph.py`: `_complete_graph` (:8605-8797) turns on
//! complete mode when a merge changes an installed package's version, USE or
//! slot, sets `deep` and walks every installed node's deps with
//! `_add_pkg_deps` (RDEPEND, IDEPEND, PDEPEND, DEPEND, BDEPEND, :4268-4306),
//! pulling in installed packages the plain graph never reached. Their edges
//! stay in the digraph that `_serialize_tasks` orders: installed root nodes
//! are pruned (:9535-9548), but an installed node under a merge keeps its
//! children, so a merge reached through installed packages is merged first.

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
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
    );
}

fn add_ebuild(root: &Path, cpv: &str, iuse: &str, rdepend: &str) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!(
            "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\nRDEPEND=\"{rdepend}\"\n"
        ),
    );
}

fn add_installed(root: &Path, cpv: &str, iuse: &str, use_: &str, rdepend: &str) {
    let pkg = root.join("var/db/pkg").join(cpv);
    write(&pkg.join("SLOT"), "0\n");
    write(&pkg.join("EAPI"), "7\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("repository"), "gentoo\n");
    write(&pkg.join("IUSE"), &format!("{iuse}\n"));
    write(&pkg.join("USE"), &format!("{use_}\n"));
    write(&pkg.join("RDEPEND"), &format!("{rdepend}\n"));
}

/// The positions of the merge-list lines naming `cpvs`.
fn merge_positions(root: &Path, args: &[&str], cpvs: &[&str]) -> Vec<usize> {
    let session = Session::load(root, root).unwrap();
    let stdout = session
        .pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap())
        .0;
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with("[ebuild"))
        .collect();
    cpvs.iter()
        .map(|cpv| {
            lines
                .iter()
                .position(|l| l.contains(&format!("] {cpv} ")) || l.ends_with(&format!("] {cpv}")))
                .unwrap_or_else(|| panic!("{cpv} not in {stdout}"))
        })
        .collect()
}

/// cat/a-2 needs the installed cat/x, which needs the installed cat/z, which
/// needs cat/b (updated too). The update of cat/a turns on complete mode, so
/// x's and z's deps join the graph and cat/b-2 merges before cat/a-2 in
/// either argument order.
#[test]
fn a_merge_under_installed_packages_merges_first() {
    for args in [["-p", "cat/a", "cat/b"], ["-p", "cat/b", "cat/a"]] {
        let dir = tempfile::tempdir().unwrap();
        base(dir.path());
        for v in ["1", "2"] {
            add_ebuild(dir.path(), &format!("cat/a-{v}"), "", "cat/x");
            add_ebuild(dir.path(), &format!("cat/b-{v}"), "", "");
        }
        add_ebuild(dir.path(), "cat/x-1", "", "cat/z");
        add_ebuild(dir.path(), "cat/z-1", "", "cat/b");
        add_installed(dir.path(), "cat/a-1", "", "", "cat/x");
        add_installed(dir.path(), "cat/x-1", "", "", "cat/z");
        add_installed(dir.path(), "cat/z-1", "", "", "cat/b");
        add_installed(dir.path(), "cat/b-1", "", "", "");
        write(&dir.path().join("var/lib/portage/world"), "cat/a\n");

        let pos = merge_positions(dir.path(), &args, &["cat/b-2", "cat/a-2"]);
        assert!(pos[0] < pos[1], "{args:?}: {pos:?}");
    }
}

/// The same chain through a conditional USE dep: `_add_pkg_deps` reduces the
/// installed cat/z's RDEPEND `cat/b[foo?]` with z's USE (`use_reduce(...,
/// token_class=Atom)`, dep/__init__.py:984-985, Atom.evaluate_conditionals
/// :2304-2323), so with foo off it is plain `cat/b` and the edge to cat/b-2
/// still orders it first.
#[test]
fn a_conditional_use_dep_of_an_installed_package_orders_its_child() {
    for args in [["-p", "cat/a", "cat/b"], ["-p", "cat/b", "cat/a"]] {
        let dir = tempfile::tempdir().unwrap();
        base(dir.path());
        for v in ["1", "2"] {
            add_ebuild(dir.path(), &format!("cat/a-{v}"), "", "cat/x");
            add_ebuild(dir.path(), &format!("cat/b-{v}"), "foo", "");
        }
        add_ebuild(dir.path(), "cat/x-1", "", "cat/z");
        add_ebuild(dir.path(), "cat/z-1", "foo", "cat/b[foo?]");
        add_installed(dir.path(), "cat/a-1", "", "", "cat/x");
        add_installed(dir.path(), "cat/x-1", "", "", "cat/z");
        add_installed(dir.path(), "cat/z-1", "foo", "", "cat/b[foo?]");
        add_installed(dir.path(), "cat/b-1", "foo", "", "");
        write(&dir.path().join("var/lib/portage/world"), "cat/a\n");

        let pos = merge_positions(dir.path(), &args, &["cat/b-2", "cat/a-2"]);
        assert!(pos[0] < pos[1], "{args:?}: {pos:?}");
    }
}
