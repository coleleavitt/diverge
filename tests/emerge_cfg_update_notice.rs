//! The notice emerge prints before resolving when /etc/portage holds config
//! updates (`_emerge/chk_updated_cfg_files.py`, run by `action_build` with
//! `["/etc/portage"]` before anything else, also under --pretend).

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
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
        &root.join("var/db/repos/gentoo/profiles/categories"),
        "app-misc\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
    write(
        &root.join("var/db/repos/gentoo/app-misc/a/a-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
}

fn stdout(root: &Path) -> String {
    let session = Session::load(root, root).unwrap();
    session
        .pretend_streams(&EmergeRequest::parse(["-p", "app-misc/a"]).unwrap())
        .0
}

#[test]
fn one_pending_update_is_named_before_the_merge_list() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    write(
        &dir.path().join("etc/portage/package.use/._cfg0000_foo"),
        "app-misc/a x\n",
    );
    // Backups and editor files do not count.
    write(&dir.path().join("etc/portage/._cfg0001_make.conf~"), "");
    write(&dir.path().join("etc/portage/._cfg0002_x.BAK"), "");

    let out = stdout(dir.path());
    let expected = format!(
        "\n * IMPORTANT: config file '{}' needs updating.\n\
         \x20* See the CONFIGURATION FILES and CONFIGURATION FILES UPDATE TOOLS\n\
         \x20* sections of the emerge man page to learn how to update config files.\n",
        dir.path().join("etc/portage/package.use/foo").display()
    );
    assert!(out.starts_with(&expected), "{out}");
}

#[test]
fn several_pending_updates_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    write(&dir.path().join("etc/portage/._cfg0000_make.conf"), "");
    write(
        &dir.path().join("etc/portage/package.use/._cfg0000_foo"),
        "",
    );
    let out = stdout(dir.path());
    assert!(
        out.starts_with(&format!(
            "\n * IMPORTANT: 2 config files in '{}' need updating.\n",
            dir.path().join("etc/portage").display()
        )),
        "{out}"
    );
}

#[test]
fn no_pending_update_prints_nothing() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    assert!(!stdout(dir.path()).contains("IMPORTANT"));
}
