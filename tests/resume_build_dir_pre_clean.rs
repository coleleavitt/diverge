//! A --resume merge rebuilds a package whose earlier build failed in the
//! build directory that build left. EbuildBuild._start_pre_clean
//! (_emerge/EbuildBuild.py:210-229) runs the clean phase first, so the old
//! ${T}/environment is gone when setup runs and config.environ
//! (portage/package/ebuild/config.py:3237-3268) does not filter the setup
//! environment by environ_whitelist. EbuildPhase's log header then shows
//! the package's SLOT (_emerge/EbuildPhase.py:199).

#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use diverge::session::Session;

static EBUILD_ENV_LOCK: Mutex<()> = Mutex::new(());

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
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

#[test]
fn resumed_build_cleans_the_failed_build_directory_before_setup() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _allow = UnsafeEbuild::enable();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    let metadata = "EAPI=7\nSLOT=0\nKEYWORDS=amd64\nDEFINED_PHASES=compile\n";
    write(
        &repo.join("app-misc/broken/broken-1.ebuild"),
        &format!("{metadata}S=\"${{WORKDIR}}\"\nsrc_compile() {{ die \"broken\"; }}\n"),
    );
    write(&repo.join("metadata/md5-cache/app-misc/broken-1"), metadata);
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );

    let (first, _, status) = Session::load(root, root).unwrap().dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "--oneshot", "app-misc/broken"]).unwrap(),
    );
    assert_ne!(status, Some(0), "{first}");
    assert!(
        root.join("var/tmp/portage/app-misc/broken-1/temp/environment")
            .is_file(),
        "the failed build keeps its saved environment"
    );

    let (stdout, stderr, status) = Session::load(root, root)
        .unwrap()
        .dispatch_streams_status(&diverge::parse(["--quiet-build=y", "--resume"]).unwrap());
    assert_ne!(status, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("*** Resuming merge...\n"), "{stdout}");
    assert!(
        stdout.contains(" * Package:    app-misc/broken-1:0\n"),
        "{stdout}"
    );
}
