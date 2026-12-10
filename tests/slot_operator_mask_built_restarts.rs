//! `_slot_operator_update_backtrack` and `_slot_change_backtrack` record
//! "slot_operator_mask_built" for binary packages and
//! `slot_operator_replace_installed` for installed ones
//! (`_emerge/depgraph.py`:2376-2466), and `_backtrack_depgraph` restarts
//! from a node that carries them (`_feedback_config`,
//! `_emerge/resolver/backtracking.py`:218-222):
//! - `_slot_conflict_backtrack_abi` (:2297-2330) probes every built parent,
//!   a binary one included (`if not parent.built: continue`, :2311);
//! - `_slot_operator_trigger_reinstalls` sends an unbuilt `:=` atom to
//!   `_slot_change_probe` (:3118-3122, :2332-2374): a built child whose
//!   same-version ebuild has another SLOT or sub-slot is masked (binary) or
//!   replaced (installed).
//!
//! The tree is test_slot_abi.py's (lib/portage/tests/resolver/
//! test_slot_abi.py, the glib / dbus-glib binary packages case) with the
//! glib-2.32.3 ebuild's sub-slot changed to 2/2 where named. Each expected
//! text is emerge's own on the same tree.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// `ebuilds` and `installed` are (cpv, SLOT, DEPEND/RDEPEND), `binaries`
/// Packages index entries; every package is EAPI 5.
fn root(
    ebuilds: &[(&str, &str, &str)],
    binaries: &[&str],
    installed: &[(&str, &str, &str)],
    world: &str,
) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\n",
    );
    let repo = root.join("var/db/repos/test_repo");
    write(&repo.join("profiles/repo_name"), "test_repo\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[test_repo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"x86\"\n",
    );
    for (cpv, slot, depend) in ebuilds {
        let (cp, version) = cpv.rsplit_once('-').unwrap();
        let (cp, version) = if version.starts_with('r') {
            let (cp, base) = cp.rsplit_once('-').unwrap();
            (cp, format!("{base}-{version}"))
        } else {
            (cp, version.to_string())
        };
        let name = cp.rsplit_once('/').unwrap().1;
        write(
            &repo.join(cp).join(format!("{name}-{version}.ebuild")),
            &format!(
                "EAPI=\"5\"\nSLOT=\"{slot}\"\nKEYWORDS=\"x86\"\nDEPEND=\"{depend}\"\nRDEPEND=\"{depend}\"\n"
            ),
        );
    }
    let mut index = format!("PACKAGES: {}\nVERSION: 0\n\n", binaries.len());
    for entry in binaries {
        index.push_str(entry);
        index.push_str("\nEAPI: 5\nKEYWORDS: x86\nREPO: test_repo\n\n");
    }
    write(&root.join("var/cache/binpkgs/Packages"), &index);
    for (counter, (cpv, slot, depend)) in installed.iter().enumerate() {
        let pkg = root.join("var/db/pkg").join(cpv);
        write(&pkg.join("SLOT"), &format!("{slot}\n"));
        write(&pkg.join("EAPI"), "5\n");
        write(&pkg.join("KEYWORDS"), "x86\n");
        write(&pkg.join("repository"), "test_repo\n");
        write(&pkg.join("DEPEND"), &format!("{depend}\n"));
        write(&pkg.join("RDEPEND"), &format!("{depend}\n"));
        write(&pkg.join("COUNTER"), &format!("{}\n", counter + 1));
    }
    write(&root.join("var/lib/portage/world"), world);
    tmp
}

fn pretend(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr) =
        session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    let start = stdout.find("took ").unwrap();
    let rest = &stdout[start + 5..];
    let end = rest.find(" s ").unwrap();
    (
        format!("{}took ?{}", &stdout[..start], &rest[end..]),
        stderr,
    )
}

const WORLD_WARNING: &str = "\n!!! Problems have been detected with your world file\n!!! Please run emaint --check world\n\n\n!!! Ebuilds for the following packages are either all\n!!! masked or don't exist:\ndev-libs/glib:1\n";

/// glib-2.32.3's binary package has sub-slot 2/2.32, its ebuild 2/2.
fn slot_abi_tree(ebuild_sub_slot: &str) -> tempfile::TempDir {
    root(
        &[
            ("dev-libs/dbus-glib-0.98", "0", "dev-libs/glib:2="),
            ("dev-libs/glib-2.30.2", "2/2.30", ""),
            ("dev-libs/glib-2.32.3", ebuild_sub_slot, ""),
        ],
        &[
            "CPV: dev-libs/dbus-glib-0.98\nSLOT: 0\nDEPEND: dev-libs/glib:2/2.30=\nRDEPEND: dev-libs/glib:2/2.30=",
            "CPV: dev-libs/glib-1.2.10\nSLOT: 1",
            "CPV: dev-libs/glib-2.30.2\nSLOT: 2/2.30",
            "CPV: dev-libs/glib-2.32.3\nSLOT: 2/2.32",
        ],
        &[
            ("dev-libs/dbus-glib-0.98", "0", "dev-libs/glib:2/2.30="),
            ("dev-libs/glib-1.2.10", "1", ""),
            ("dev-libs/glib-2.30.2", "2/2.30", ""),
        ],
        "dev-libs/glib:1\ndev-libs/dbus-glib\n",
    )
}

/// Four runs: the installed parent's missed update (replace_installed);
/// the slot conflict whose binary parent `_slot_conflict_backtrack_abi`
/// updates (glib-2.30.2 and dbus-glib-0.98 binaries masked); the binary
/// glib-2.32.3 whose ebuild changed sub-slot under the dbus-glib ebuild's
/// `glib:2=` (`_slot_change_probe`, masked); then the ebuilds.
#[test]
fn binary_packages_masked_by_backtracking_leave_the_ebuilds() {
    let tmp = slot_abi_tree("2/2");
    let (stdout, stderr) = pretend(
        tmp.path(),
        &["-p", "--update", "--deep", "--usepkg", "@world"],
    );
    assert_eq!(stdout, EXPECTED_E);
    assert_eq!(stderr, WORLD_WARNING);
}

/// The same tree with the glib-2.32.3 ebuild's sub-slot unchanged (2/2.32,
/// as upstream has it): `_slot_change_probe` finds no change, so the binary
/// package stays (three runs).
#[test]
fn a_binary_package_whose_ebuild_keeps_its_sub_slot_stays() {
    let tmp = slot_abi_tree("2/2.32");
    let (stdout, stderr) = pretend(
        tmp.path(),
        &["-p", "--update", "--deep", "--usepkg", "@world"],
    );
    assert_eq!(stdout, EXPECTED_B2);
    assert_eq!(stderr, WORLD_WARNING);
}

/// An installed child of an ebuild's `glib:2=` whose same-version ebuild
/// changed sub-slot: `_slot_change_backtrack` records its
/// `_replace_installed_atom`, and the restart reinstalls it as a forced
/// reinstall (`rR`) of `@__auto_slot_operator_replace_installed__`; it is
/// not selected over the installed package in the first run.
#[test]
fn an_installed_child_whose_ebuild_changed_sub_slot_is_replaced_by_a_restart() {
    let tmp = root(
        &[
            ("dev-libs/dbus-glib-0.98", "0", "dev-libs/glib:2="),
            ("dev-libs/glib-2.30.2", "2/2.31", ""),
        ],
        &[],
        &[("dev-libs/glib-2.30.2", "2/2.30", "")],
        "",
    );
    for args in [
        &["-p", "dev-libs/dbus-glib"][..],
        &["-p", "--update", "--deep", "dev-libs/dbus-glib"][..],
    ] {
        let (stdout, stderr) = pretend(tmp.path(), args);
        assert_eq!(stdout, EXPECTED_I, "{args:?}");
        assert_eq!(stderr, "", "{args:?}");
    }
}

const EXPECTED_E: &str = r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 3/20).

[ebuild  r  U  ] dev-libs/glib-2.32.3 [2.30.2]
[ebuild  rR    ] dev-libs/dbus-glib-0.98 

The following packages are causing rebuilds:

  (dev-libs/glib-2.32.3:2/2::test_repo, ebuild scheduled for merge) causes rebuilds for:
    (dev-libs/dbus-glib-0.98:0/0::test_repo, ebuild scheduled for merge)
"#;

const EXPECTED_B2: &str = r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 2/20).

[binary  r  U  ] dev-libs/glib-2.32.3 [2.30.2]
[ebuild  rR    ] dev-libs/dbus-glib-0.98 

The following packages are causing rebuilds:

  (dev-libs/glib-2.32.3:2/2.32::test_repo, binary scheduled for merge) causes rebuilds for:
    (dev-libs/dbus-glib-0.98:0/0::test_repo, ebuild scheduled for merge)
"#;

const EXPECTED_I: &str = r#"
These are the packages that would be merged, in order:

Calculating dependencies ... done!
Dependency resolution took ? s (backtrack: 1/20).

[ebuild  rR    ] dev-libs/glib-2.30.2 [2.30.2]
[ebuild  N     ] dev-libs/dbus-glib-0.98 
"#;
