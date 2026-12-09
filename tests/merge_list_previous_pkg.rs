//! The installed package a merge-list entry's USE string is compared with.
//!
//! Portage `_emerge/resolver/output.py` `Display.set_pkg_info` (:650-661)
//! picks `pkg_info.previous_pkg`, which `_display_use` (:203-211) diffs the
//! USE flags against: first the installed package of the same cpv ("Do a cpv
//! match first, in case the SLOT has changed"), else the first installed
//! package of the ebuild's slot, else the highest installed package of
//! another slot. At verbosity 2 `_create_use_string` (output_helpers.py:
//! 262-338) only prints flags that changed against it.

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
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nUSE=\"foo\"\n",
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

fn add_ebuild(root: &Path, cpv: &str, slot: &str, iuse: &str) {
    let (cp, ver) = cpv.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"5\"\nSLOT=\"{slot}\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\n"),
    );
}

fn add_installed(root: &Path, cpv: &str, slot: &str, iuse: &str, use_: &str) {
    let pkg = root.join("var/db/pkg").join(cpv);
    write(&pkg.join("SLOT"), &format!("{slot}\n"));
    write(&pkg.join("EAPI"), "5\n");
    write(&pkg.join("KEYWORDS"), "amd64\n");
    write(&pkg.join("repository"), "gentoo\n");
    write(&pkg.join("IUSE"), &format!("{iuse}\n"));
    write(&pkg.join("USE"), &format!("{use_}\n"));
}

fn merge_line(root: &Path, target: &str) -> String {
    let session = Session::load(root, root).unwrap();
    let stdout = session
        .pretend_streams(&EmergeRequest::parse(["-p", "--nodeps", target]).unwrap())
        .0;
    stdout
        .lines()
        .find(|line| line.starts_with("[ebuild"))
        .unwrap_or_else(|| panic!("no merge line in {stdout}"))
        .to_string()
}

/// The same cpv is installed in another slot (its SLOT changed) next to an
/// installed package in the ebuild's new slot: the cpv match wins, so the
/// unchanged flags print nothing.
#[test]
fn same_cpv_in_other_slot_is_previous() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    base(root);
    add_ebuild(root, "dev-libs/A-1", "1", "foo bar");
    add_installed(root, "dev-libs/A-1", "0", "foo bar", "foo");
    add_installed(root, "dev-libs/A-0.5", "1", "baz qux", "baz");
    assert_eq!(
        merge_line(root, "=dev-libs/A-1"),
        "[ebuild   R    ] dev-libs/A-1 [1]"
    );
}

/// No installed cpv: the installed package of the ebuild's slot is compared.
#[test]
fn slot_match_is_previous() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    base(root);
    add_ebuild(root, "dev-libs/A-2", "1", "foo bar");
    add_installed(root, "dev-libs/A-1", "0", "foo bar", "foo");
    add_installed(root, "dev-libs/A-0.5", "1", "baz", "baz");
    assert_eq!(
        merge_line(root, "=dev-libs/A-2"),
        "[ebuild     U  ] dev-libs/A-2 [0.5] USE=\"foo%* -bar%\" "
    );
}

/// Nothing installed in the ebuild's slot: the highest installed package of
/// another slot is compared.
#[test]
fn other_slot_is_previous() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    base(root);
    add_ebuild(root, "dev-libs/A-2", "2", "foo bar");
    add_installed(root, "dev-libs/A-1", "1", "foo bar", "foo");
    add_installed(root, "dev-libs/A-0.5", "0", "baz", "baz");
    assert_eq!(
        merge_line(root, "=dev-libs/A-2"),
        "[ebuild  NS    ] dev-libs/A-2 [0.5, 1]"
    );
}
