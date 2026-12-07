//! `--search` output, ported from `_emerge/search.py` (`search.output`,
//! `_iter_search`, `getInstallationStatus`) and `actions.py`
//! `action_search`.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &repo.join("sci-misc/zeta/zeta-1-r1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nDESCRIPTION=\"Zeta tool\"\nHOMEPAGE=\"https://zeta.invalid\"\nSRC_URI=\"https://zeta.invalid/zeta-1.tar.gz\"\n",
    );
    write(
        &repo.join("sci-misc/zeta/Manifest"),
        "DIST zeta-1.tar.gz 3000 SHA512 00\n",
    );
    write(
        &repo.join("sci-misc/zetatest/zetatest-2.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"~amd64\"\nSRC_URI=\"https://zeta.invalid/t.tar.gz\"\n",
    );
    let vdb = root.join("var/db/pkg/sci-misc/zetaold-2");
    write(&vdb.join("EAPI"), "7\n");
    write(&vdb.join("SLOT"), "0\n");
    write(&vdb.join("KEYWORDS"), "amd64\n");
    write(&vdb.join("DESCRIPTION"), "Old zeta\n");
    write(&vdb.join("zetaold-2.ebuild"), "EAPI=7\n");
    dir
}

fn search(dir: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(dir, dir).unwrap();
    let request = EmergeRequest::parse(args.iter().copied()).unwrap();
    session.dispatch_streams(&request)
}

// search.output(): a visible ebuild lists the latest version, the installed
// status, the Manifest DIST size (localized_size rounds up to KiB) and its
// metadata; a package with no visible version is "[ Masked ]"; one that is
// only installed has no "Latest version available" or size line.
#[test]
fn verbose_entries_follow_search_output() {
    let dir = tree();
    let (stdout, stderr) = search(dir.path(), &["--search", "zeta"]);
    assert_eq!(stderr, "");
    assert_eq!(
        stdout,
        "\x08\x08  \n[ Results for search key : zeta ]\nSearching...\n\n\
         *  sci-misc/zeta\n      Latest version available: 1-r1\n      Latest version installed: [ Not Installed ]\n      Size of files: 3 KiB\n      Homepage:      https://zeta.invalid\n      Description:   Zeta tool\n      License:       \n\n\
         *  sci-misc/zetaold\n      Latest version installed: 2\n      Homepage:      \n      Description:   Old zeta\n      License:       \n\n\
         *  sci-misc/zetatest [ Masked ]\n      Latest version available: 2\n      Latest version installed: [ Not Installed ]\n      Size of files: Unknown (missing digest for 't.tar.gz')\n      Homepage:      \n      Description:   \n      License:       \n\n\
         [ Applications found : 3 ]\n\n"
    );
}

// _iter_search: '@' (or a '/') matches the whole category/package, '%'
// makes the key a regular expression, and package sets are matched by
// name; --quiet prints only the names.
#[test]
fn category_regex_and_set_keys() {
    let dir = tree();
    let (stdout, _) = search(
        dir.path(),
        &["--search", "--quiet", "@sci-misc/zetaold", "%^SEL.*S$"],
    );
    assert_eq!(
        stdout,
        "\x08\x08  \n[ Results for search key : @sci-misc/zetaold ]\nSearching...\n\n*  sci-misc/zetaold\n[ Applications found : 1 ]\n\n\
         \x08\x08  \n[ Results for search key : %^SEL.*S$ ]\nSearching...\n\n*  selected-packages\n*  selected-sets\n[ Applications found : 2 ]\n\n"
    );
    // --searchdesc also matches a set's DESCRIPTION.
    let (stdout, _) = search(dir.path(), &["--searchdesc", "unapplied GLSA"]);
    assert!(stdout.contains("*  security\n      Description:   Package set that includes all packages affected by an unapplied GLSA\n"), "{stdout}");
}

// The default fuzzy search (difflib ratios >= 0.8) finds a near miss;
// --fuzzy-search=n does not.
#[test]
fn fuzzy_search_finds_near_misses() {
    let dir = tree();
    let (fuzzy, _) = search(dir.path(), &["--search", "--quiet", "zetaa"]);
    assert!(fuzzy.contains("*  sci-misc/zeta\n"), "{fuzzy}");
    let (exact, _) = search(
        dir.path(),
        &["--search", "--quiet", "--fuzzy-search=n", "zetaa"],
    );
    assert!(exact.contains("[ Applications found : 0 ]"), "{exact}");
}
