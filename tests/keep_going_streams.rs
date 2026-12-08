//! emerge --keep-going after a failed build (_emerge/Scheduler.py:
//! 1413-1652, 2656-2760): the failure ends the pass, "*** Resuming merge..."
//! and resume_depgraph's timing line follow, each task it drops for an
//! unsatisfied dependency is reported ("emerge --keep-going: <cpv> dropped
//! because it requires <atom>", textwrap.wrap(msg, 75), eerror) and never
//! runs, the next pass merges the rest counted from 1 again, and stderr
//! lists every failed package.

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use diverge::session::Session;

static EBUILD_ENV_LOCK: Mutex<()> = Mutex::new(());

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn package(repo: &Path, name: &str, depend: &str, body: &str) {
    let metadata = format!("EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDEPEND={depend}\n");
    write(
        &repo.join(format!("app-misc/{name}/{name}-1.ebuild")),
        &format!("{metadata}S=\"${{WORKDIR}}\"\n{body}"),
    );
    write(
        &repo.join(format!("metadata/md5-cache/app-misc/{name}-1")),
        &metadata,
    );
}

struct UnsafeEbuild;

impl UnsafeEbuild {
    fn enable() -> Self {
        // SAFETY: the tests of this binary hold EBUILD_ENV_LOCK while set.
        unsafe { std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1") };
        Self
    }
}

impl Drop for UnsafeEbuild {
    fn drop(&mut self) {
        // SAFETY: as in enable.
        unsafe { std::env::remove_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD") };
    }
}

#[cfg(unix)]
#[test]
fn keep_going_drops_the_dependents_and_merges_the_rest_in_a_new_pass() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    package(&repo, "broken", "", "src_compile() { die \"broken\"; }\n");
    package(&repo, "needs", "app-misc/broken", "");
    package(&repo, "other", "", "");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );
    let session = Session::load(root, root).unwrap();
    let _allow = UnsafeEbuild::enable();

    let (stdout, stderr, status) = session.dispatch_streams_status(
        &diverge::parse([
            "--quiet-build=y",
            "--keep-going",
            "app-misc/needs",
            "app-misc/other",
        ])
        .unwrap(),
    );

    assert_eq!(status, Some(1));
    let log = root.join("var/tmp/portage/app-misc/broken-1/temp/build.log");
    let program = diverge::cli::program_name();
    // ROOT is not "/": `msg += f" for {pkg.root}"` in both messages.
    let for_root = format!("for {}/", root.display());
    assert!(
        stdout.contains(&format!(
            ">>> Emerging (1 of 3) app-misc/broken-1::gentoo\n\
             >>> Failed to {program} app-misc/broken-1 {for_root}, Log file:\n\
             >>>  '{}'\n\
             \n\
             *** Resuming merge...\n\
             Calculating dependencies ... done!\n",
            log.display()
        )),
        "{stdout}"
    );
    let dropped = [
        format!(" * emerge --keep-going: app-misc/needs-1 {for_root} dropped because"),
        " * it requires app-misc/broken".to_string(),
        ">>> Emerging (1 of 1) app-misc/other-1::gentoo".to_string(),
    ]
    .join("\n");
    assert!(stdout.contains(&dropped), "{stdout}");
    assert!(!root.join("var/db/pkg/app-misc/needs-1").exists());
    assert!(root.join("var/db/pkg/app-misc/other-1").is_dir());
    let expected = [
        " * ".to_string(),
        " * The following 2 packages have failed to build, install, or execute".to_string(),
        " * postinst:".to_string(),
        " * ".to_string(),
        " *  (app-misc/broken-1:0/0::gentoo, ebuild scheduled for merge), Log file:".to_string(),
        format!(" *   '{}'", log.display()),
        " *  (app-misc/needs-1:0/0::gentoo, ebuild scheduled for merge)".to_string(),
        " * ".to_string(),
    ];
    assert_eq!(stderr, format!("{}\n", expected.join("\n")));
}
