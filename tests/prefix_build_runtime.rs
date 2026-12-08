//! A real ebuild build under PORTAGE_OVERRIDE_EPREFIX, through `diverge::run`:
//! the phases see the configuration's variables (config.environ), make.conf's
//! IUSE_IMPLICIT counts for use(), the helpers install under ${ED}, and the
//! merge copies ${D}${EPREFIX} into EROOT (dblink.treewalk with ROOT=/).

#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::path::Path;

const ENV_NAMES: [&str; 5] = [
    "PORTAGE_OVERRIDE_EPREFIX",
    "PORTAGE_CONFIGROOT",
    "ROOT",
    "DIVERGE_ALLOW_ROOT",
    "DIVERGE_ALLOW_UNSANDBOXED_EBUILD",
];

struct TestEnv(Vec<(&'static str, Option<OsString>)>);

impl TestEnv {
    fn set(prefix: &Path) -> Self {
        let previous = ENV_NAMES
            .into_iter()
            .map(|name| (name, std::env::var_os(name)))
            .collect();
        // SAFETY: this test binary has a single test, so nothing reads the
        // environment concurrently.
        unsafe {
            std::env::set_var("PORTAGE_OVERRIDE_EPREFIX", prefix);
            std::env::remove_var("PORTAGE_CONFIGROOT");
            std::env::remove_var("ROOT");
            std::env::remove_var("DIVERGE_ALLOW_ROOT");
            std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1");
        }
        Self(previous)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        for (name, value) in self.0.drain(..) {
            // SAFETY: as in TestEnv::set.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

#[test]
fn prefixed_build_sees_configuration_and_merges_under_the_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().join("prefix");
    let repo = prefix.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    // Nothing is unpacked, so S is the WORKDIR: with src_configure defined,
    // __dyn_configure dies when ${S} does not exist (phase-functions.sh:
    // 482-490).
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        r#"EAPI=8
SLOT="0"
KEYWORDS="amd64"
S="${WORKDIR}"
src_configure() { export CONFIGURED_BY=src_configure; }
src_compile() {
	printf '%s|%s|%s\n' "${CFLAGS}" "${CONFIGURED_BY}" "$(usex prefix-guest yes no)" > settings || die
}
src_install() {
	insinto /usr/share/hello
	doins settings
}
"#,
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/hello-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDEFINED_PHASES=compile configure install\n",
    );
    write(
        &prefix.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &prefix.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nCFLAGS=\"-O1 -pipe\"\nIUSE_IMPLICIT=\"prefix-guest\"\nFEATURES=\"-sandbox -usersandbox -userpriv\"\n",
    );
    let _env = TestEnv::set(&prefix);

    let code = diverge::run(["--nodeps", "--quiet-build=y", "app-misc/hello"]).unwrap();

    assert_eq!(code, 0);
    assert_eq!(
        fs::read_to_string(prefix.join("usr/share/hello/settings")).unwrap(),
        "-O1 -pipe|src_configure|no\n"
    );
    let contents = fs::read_to_string(prefix.join("var/db/pkg/app-misc/hello-1/CONTENTS")).unwrap();
    assert!(
        contents.contains(&format!(
            "obj {}/usr/share/hello/settings ",
            prefix.display()
        )),
        "{contents}"
    );
}
