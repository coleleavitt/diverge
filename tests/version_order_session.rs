//! Portage orders package versions with `portage.versions.vercmp`: the
//! `_pkg_str` comparisons behind `best_match` / `best` and
//! `_select_pkg_highest_available` all call it. vercmp right-pads a
//! dotted component with zeros when either side starts with "0"
//! (`ljust(max_len, "0")`), so 2.1 (10) is newer than 2.05 (05) and 1.010
//! equals 1.01 (so 1.02 is newer than 1.010).
//! Upstream: research/portage/lib/portage/versions.py (vercmp),
//! research/portage/lib/portage/dep/__init__.py (best_match_to_list).

use std::fs;
use std::path::Path;

fn write(path: &Path, c: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn mergelist(versions: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    for version in versions {
        write(
            &repo.join(format!("app-misc/pick/pick-{version}.ebuild")),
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
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--pretend", "app-misc/pick"]).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome
        .mergelist
        .iter()
        .map(|entry| entry.to_string())
        .collect()
}

#[test]
fn zero_led_component_is_padded_before_comparing() {
    // vercmp: "1" vs "05" -> ljust to "10" vs "05", so 2.1 > 2.05.
    assert_eq!(mergelist(&["2.1", "2.05"]), vec!["app-misc/pick-2.1"]);
    assert_eq!(mergelist(&["2.05", "2.1"]), vec!["app-misc/pick-2.1"]);
}

#[test]
fn trailing_zeros_after_a_zero_led_component_do_not_count() {
    // vercmp: "010" vs "02" -> ljust to "010" vs "020", so 1.02 > 1.010.
    assert_eq!(mergelist(&["1.010", "1.02"]), vec!["app-misc/pick-1.02"]);
}
