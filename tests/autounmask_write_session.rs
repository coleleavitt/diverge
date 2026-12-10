//! `--autounmask-write` and `--autounmask-continue` on a config root on
//! disk: `depgraph._display_autounmask` (research/portage/lib/_emerge/
//! depgraph.py:10781-11247) finds the file each change goes to
//! (find_config_file, :10992-11047), writes through CONFIG_PROTECT
//! (ConfigProtect / new_protect_filename, portage/util/__init__.py:
//! 1738-1857) and prints what it did; _resolve's --autounmask-continue
//! step (:5801-5819) writes without CONFIG_PROTECT and action_build goes on
//! with the reloaded config (actions.py:330-335).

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

/// app-misc/top-1 needs app-misc/lib, whose only ebuild is ~amd64. The
/// package.accept_keywords directory holds two files, a dot file, a `~`
/// backup and a VCS directory, which recursive config reads skip
/// (`_recursive_file_list`, util/__init__.py:625-665): their text is not
/// even a valid atom.
fn tree(root: &Path, make_conf: &str) {
    write(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nPORTAGE_TMPDIR=\"{}\"\n{make_conf}",
            root.join("tmp").display()
        ),
    );
    write(
        &root.join("etc/portage/make.profile/make.defaults"),
        "ARCH=\"amd64\"\n",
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
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"app-misc/lib\"\n",
    );
    write(
        &root.join("var/db/repos/gentoo/app-misc/lib/lib-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"~amd64\"\n",
    );
    let keywords = root.join("etc/portage/package.accept_keywords");
    write(&keywords.join("10-first"), "app-misc/other ~amd64\n");
    write(&keywords.join("sub/20-second"), "app-misc/other2 ~amd64");
    write(&keywords.join(".hidden"), "not an atom\n");
    write(&keywords.join("30-backup~"), "not an atom\n");
    write(&keywords.join("CVS/Entries"), "not an atom\n");
}

fn run(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    let request = EmergeRequest::parse(args.iter().copied()).unwrap();
    let (stdout, stderr, _) = session.dispatch_streams_status(&request);
    (stdout, stderr)
}

const CHANGE: &str = "# required by app-misc/top-1::gentoo\n# required by app-misc/top (argument)\n=app-misc/lib-1 ~amd64\n";

/// The keyword change goes after the last file of the directory walk
/// (sub/20-second, whose missing final newline write_changes keeps); under
/// CONFIG_PROTECT that file stays and `._cfg0000_20-second` gets its lines
/// plus the change (:11161-11172), and chk_updated_cfg_files reports it
/// (:11238-11239).
#[test]
fn protected_write_goes_to_a_cfg_file_next_to_the_last_file() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "CONFIG_PROTECT=\"/etc\"\n");
    let (stdout, stderr) = run(
        dir.path(),
        &["--autounmask=y", "--autounmask-write", "app-misc/top"],
    );
    let sub = dir.path().join("etc/portage/package.accept_keywords/sub");
    assert_eq!(
        fs::read_to_string(sub.join("20-second")).unwrap(),
        "app-misc/other2 ~amd64"
    );
    assert_eq!(
        fs::read_to_string(sub.join("._cfg0000_20-second")).unwrap(),
        format!("app-misc/other2 ~amd64{CHANGE}")
    );
    assert!(
        stderr.ends_with("\nAutounmask changes successfully written.\n"),
        "{stderr}"
    );
    assert!(
        stdout.contains(&format!(
            " * IMPORTANT: config file '{}' needs updating.\n",
            sub.join("20-second").display()
        )),
        "{stdout}"
    );
}

/// Without CONFIG_PROTECT the last file itself is extended, and a session
/// loaded again from the root resolves.
#[test]
fn unprotected_write_extends_the_last_file() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "");
    run(
        dir.path(),
        &["--autounmask=y", "--autounmask-write", "app-misc/top"],
    );
    let sub = dir.path().join("etc/portage/package.accept_keywords/sub");
    assert_eq!(
        fs::read_to_string(sub.join("20-second")).unwrap(),
        format!("app-misc/other2 ~amd64{CHANGE}")
    );
    let session = Session::load(dir.path(), dir.path()).unwrap();
    let outcome = session.resolve(&EmergeRequest::parse(["app-misc/top"]).unwrap());
    assert!(outcome.is_success(), "{outcome:?}");
}

/// `write_to_file = autounmask_write and not pretend` (:11049) and the
/// hint `elif not pretend and not autounmask_write and roots` (:11240):
/// --pretend writes nothing and prints no hint; --autounmask-write=n
/// writes nothing and prints it.
#[test]
fn pretend_or_write_n_leave_the_files() {
    for (args, hint) in [
        (
            &["--autounmask=y", "--autounmask-write", "--pretend"][..],
            false,
        ),
        (&["--autounmask=y", "--autounmask-write=n"][..], true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path(), "CONFIG_PROTECT=\"/etc\"\n");
        let mut args = args.to_vec();
        args.push("app-misc/top");
        let (_, stderr) = run(dir.path(), &args);
        assert!(stderr.contains("=app-misc/lib-1 ~amd64"), "{stderr}");
        assert_eq!(
            stderr.contains("Use --autounmask-write to write changes"),
            hint,
            "{args:?}: {stderr}"
        );
        let sub = dir.path().join("etc/portage/package.accept_keywords/sub");
        assert_eq!(fs::read_dir(&sub).unwrap().count(), 1, "{args:?}");
    }
}

/// --autounmask-continue: `_display_autounmask(autounmask_continue=True)`
/// skips CONFIG_PROTECT (:11135, :11161) and returns True after the
/// success line without chk_updated_cfg_files (:11236-11237); action_build
/// then goes on with the reloaded config, which accepts the change.
#[test]
fn continue_writes_past_config_protect_and_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "CONFIG_PROTECT=\"/etc\"\n");
    let (_, stderr) = run(
        dir.path(),
        &[
            "--autounmask=y",
            "--autounmask-continue",
            "--fetchonly",
            "app-misc/top",
        ],
    );
    assert!(
        stderr.contains("\nAutounmask changes successfully written.\n"),
        "{stderr}"
    );
    let sub = dir.path().join("etc/portage/package.accept_keywords/sub");
    assert_eq!(
        fs::read_to_string(sub.join("20-second")).unwrap(),
        format!("app-misc/other2 ~amd64{CHANGE}")
    );
    assert!(!sub.join("._cfg0000_20-second").exists());
    assert!(!stderr.contains("Dependency resolution failed"), "{stderr}");
}

/// The merge list's mask column (`gen_mask_str`, resolver/output.py:
/// 128-147): `#` for a package a package.mask atom matches even when
/// package.unmask lifts it (Package.isHardMasked over getRawMaskAtom,
/// Package.py:543-547, MaskManager.py:332-347), before the keyword mask.
#[test]
fn merge_list_marks_a_package_mask_match_with_a_hash() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path(), "");
    write(
        &dir.path().join("etc/portage/package.mask"),
        "app-misc/lib\n",
    );
    write(
        &dir.path().join("etc/portage/package.unmask"),
        "app-misc/lib\n",
    );
    write(
        &dir.path()
            .join("etc/portage/package.accept_keywords/40-lib"),
        "app-misc/lib ~amd64\n",
    );
    let (stdout, _) = run(dir.path(), &["--pretend", "app-misc/top"]);
    assert!(
        stdout.contains("[ebuild  N    #] app-misc/lib-1"),
        "{stdout}"
    );
    assert!(
        stdout.contains("[ebuild  N     ] app-misc/top-1"),
        "{stdout}"
    );
}
