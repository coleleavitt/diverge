//! The GLEP 42 news check emerge's run_action makes before action_build, for
//! requests action_build answers without merging anything (Portage:
//! _emerge/actions.py run_action, "GLEP 42 says to display news *after* an
//! emerge --pretend": display_news_notification before the action without
//! --pretend, after the pretend display with it). count_unread_news updates
//! var/lib/gentoo/news, so emerge leaves that directory even when it finds
//! nothing to resume.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use diverge::session::Session;

const NOTICE: &str = "1 news items need reading for repository 'gentoo'";
const NOTHING_TO_RESUME: &str = "It seems we have nothing to resume...";

fn write(path: &Path, content: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// A tree with one news item, FEATURES=news, one ebuild and no resume list.
fn tree(root: &Path) -> Session {
    let repo = root.join("var/db/repos/gentoo");
    let profile = repo.join("profiles/default/linux/amd64");
    write(&repo.join("profiles/repo_name"), b"gentoo\n");
    write(&repo.join("metadata/layout.conf"), b"masters =\n");
    write(&profile.join("make.defaults"), b"ARCH=amd64\n");
    write(
        &repo.join("app-misc/demo/demo-1.ebuild"),
        b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &repo.join("metadata/news/2026-07-resume/2026-07-resume.en.txt"),
        concat!(
            "Title: Resume news\n",
            "Author: Diverge <dev@example.invalid>\n",
            "Content-Type: text/plain\n",
            "Posted: 2026-07-10\n",
            "Revision: 1\n",
            "News-Item-Format: 2.0\n",
            "\n",
            "Shown before the resume check.\n",
        ),
    );
    write(
        &root.join("etc/portage/make.conf"),
        b"FEATURES=news\nACCEPT_KEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    symlink(&profile, root.join("etc/portage/make.profile")).unwrap();
    Session::load(root, root).unwrap()
}

#[test]
fn nothing_to_resume_still_runs_the_news_check_first() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let session = tree(root);
    let (stdout, _, _) = session.dispatch_streams_status(&diverge::parse(["--resume"]).unwrap());
    let notice = stdout.find(NOTICE).unwrap_or_else(|| panic!("{stdout}"));
    let resume = stdout
        .find(NOTHING_TO_RESUME)
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(notice < resume, "{stdout}");
    assert_eq!(
        fs::read_to_string(root.join("var/lib/gentoo/news/news-gentoo.unread")).unwrap(),
        "2026-07-resume\n"
    );
}

#[test]
fn pretend_nothing_to_resume_runs_the_news_check_after() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let session = tree(root);
    assert!(!root.join("var/lib/gentoo/news").exists());
    let (stdout, _, _) =
        session.dispatch_streams_status(&diverge::parse(["--pretend", "--resume"]).unwrap());
    let notice = stdout.find(NOTICE).unwrap_or_else(|| panic!("{stdout}"));
    let resume = stdout
        .find(NOTHING_TO_RESUME)
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(resume < notice, "{stdout}");
    assert!(root.join("var/lib/gentoo/news").is_dir());
}

#[test]
fn autounmask_only_runs_the_news_check() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let session = tree(root);
    assert!(!root.join("var/lib/gentoo/news").exists());
    let (stdout, _, _) = session
        .dispatch_streams_status(&diverge::parse(["--autounmask-only", "app-misc/demo"]).unwrap());
    let notice = stdout.find(NOTICE).unwrap_or_else(|| panic!("{stdout}"));
    let calculating = stdout
        .find("Calculating dependencies")
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(notice < calculating, "{stdout}");
    assert!(root.join("var/lib/gentoo/news").is_dir());
}

/// Without --pretend, run_action's news check comes before action_build,
/// which starts with chk_updated_cfg_files(EROOT, ["/etc/portage"])
/// (actions.py:4536-4560 then :441); both print to stdout.
#[test]
fn news_check_comes_before_action_builds_config_file_notice() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let session = tree(root);
    write(
        &root.join("etc/portage/._cfg0000_make.conf"),
        b"FEATURES=news\n",
    );
    let (stdout, _, _) =
        session.dispatch_streams_status(&diverge::parse(["app-misc/missing"]).unwrap());
    let notice = stdout.find(NOTICE).unwrap_or_else(|| panic!("{stdout}"));
    let important = stdout
        .find("* IMPORTANT: config file")
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(notice < important, "{stdout}");
}
