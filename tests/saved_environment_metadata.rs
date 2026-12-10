//! The saved ebuild environment an installed package keeps
//! (/var/db/pkg/<cpv>/environment.bz2) holds the package metadata
//! config.setcpv put in the phase environment: INHERITED from inherit,
//! KEYWORDS and LICENSE from the ebuild, all exported as in Portage's.

#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;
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

/// config.setcpv copies the _setcpv_aux_keys metadata into
/// configdict["pkg"] (package/ebuild/config.py:168-186, :1859-1878) and
/// config.environ exports it (:3250-3268). ebuild.sh:651-653 unsets
/// INHERITED before sourcing the ebuild, and inherit exports it again with a
/// space before each eclass (:384-386); KEYWORDS and LICENSE are not unset,
/// so the ebuild's assignments keep the export. __save_ebuild_env
/// (save-ebuild-env.sh) and __filter_readonly_variables
/// (phase-functions.sh:89-195) keep all three in the saved environment.
#[test]
fn saved_environment_exports_inherited_keywords_and_license() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _allow = UnsafeEbuild::enable();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(&repo.join("eclass/tools.eclass"), "tools_hello() { :; }\n");
    write(
        &repo.join("app-misc/tool/tool-1.ebuild"),
        "EAPI=8\ninherit tools\nSLOT=0\nKEYWORDS=\"amd64 ~x86\"\nLICENSE=\"MIT\"\nS=\"${WORKDIR}\"\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/tool-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64 ~x86\nLICENSE=MIT\nINHERITED=tools\nDEFINED_PHASES=-\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );

    let session = Session::load(root, root).unwrap();
    let (stdout, stderr, _) = session.dispatch_streams_status(
        &diverge::parse(["--quiet-build=y", "--nodeps", "app-misc/tool"]).unwrap(),
    );

    let saved = root.join("var/db/pkg/app-misc/tool-1/environment.bz2");
    assert!(saved.is_file(), "{stdout}{stderr}");
    let environment = Command::new("bzip2")
        .arg("-dc")
        .arg(&saved)
        .output()
        .unwrap();
    let environment = String::from_utf8(environment.stdout).unwrap();
    for defined in [
        "declare -x INHERITED=\" tools\"\n",
        "declare -x KEYWORDS=\"amd64 ~x86\"\n",
        "declare -x LICENSE=\"MIT\"\n",
    ] {
        assert!(
            environment.contains(defined),
            "missing {defined:?} in {environment}"
        );
    }
}
