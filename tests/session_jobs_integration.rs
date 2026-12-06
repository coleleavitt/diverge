use std::fs;
use std::path::Path;
use std::sync::Mutex;

use diverge::session::Session;

static EBUILD_ENV_LOCK: Mutex<()> = Mutex::new(());

#[cfg(unix)]
#[test]
fn jobs_two_builds_independent_packages_concurrently_before_serial_merge() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    package(&repo, "a", "b");
    package(&repo, "b", "a");
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--jobs=2", "app-misc/a", "app-misc/b"]).unwrap();
    let _allow = UnsafeEbuild::enable();
    let output = session.dispatch(&request);

    assert!(!output.contains("not yet wired"), "{output}");
    assert!(!output.contains("Failed to merge"), "{output}");
    assert_eq!(
        fs::read_to_string(root.path().join("usr/share/jobs/a")).unwrap(),
        "a\n"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("usr/share/jobs/b")).unwrap(),
        "b\n"
    );
}

#[cfg(unix)]
#[test]
fn dependent_build_waits_until_parallel_prerequisites_are_installed() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    package(&repo, "liba", "libb");
    package(&repo, "libb", "liba");
    write(
        &repo.join("app-misc/app/app-1.ebuild"),
        r#"EAPI=8
SLOT=0
KEYWORDS=amd64
DEPEND="app-misc/liba app-misc/libb"
src_compile() {
    [[ -d "${ROOT}/var/db/pkg/app-misc/liba-1" ]]
    [[ -d "${ROOT}/var/db/pkg/app-misc/libb-1" ]]
}
src_install() {
    mkdir -p "${D}/usr/share/jobs"
    printf 'app\n' > "${D}/usr/share/jobs/app"
}
"#,
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/app-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDEPEND=app-misc/liba app-misc/libb\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--jobs=3", "app-misc/app"]).unwrap();
    let _allow = UnsafeEbuild::enable();
    let output = session.dispatch(&request);

    let compile_log = fs::read_to_string(
        root.path()
            .join("var/tmp/portage/app-misc/app-1/temp/src_compile.log"),
    )
    .unwrap_or_default();
    assert!(
        !output.contains("Failed to merge"),
        "{output}\nsrc_compile.log:\n{compile_log}"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("usr/share/jobs/app")).unwrap(),
        "app\n"
    );
}

#[cfg(unix)]
#[test]
fn parallel_keep_going_merges_independent_work_and_resumes_blocked_dependents() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/fail/fail-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nsrc_compile() { return 1; }\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/fail-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &repo.join("app-misc/good/good-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nsrc_install() { mkdir -p \"${D}/usr/share/jobs\"; echo good > \"${D}/usr/share/jobs/good\"; }\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/good-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &repo.join("app-misc/blocked/blocked-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDEPEND=app-misc/fail\nsrc_compile() { touch \"${ROOT}/blocked-ran\"; }\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/blocked-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDEPEND=app-misc/fail\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );

    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse([
        "--jobs=2",
        "--keep-going",
        "app-misc/blocked",
        "app-misc/good",
    ])
    .unwrap();
    let _allow = UnsafeEbuild::enable();
    let output = session.dispatch(&request);

    assert!(output.contains("Merged app-misc/good-1"), "{output}");
    assert!(
        output.contains("Failed to merge app-misc/fail-1"),
        "{output}"
    );
    assert!(!root.path().join("blocked-ran").exists());
    assert_eq!(
        fs::read_to_string(root.path().join("var/cache/diverge/resume-list")).unwrap(),
        "app-misc/fail-1\napp-misc/blocked-1\n"
    );
}

fn package(repo: &Path, name: &str, peer: &str) {
    let ebuild = format!(
        r#"EAPI=8
SLOT=0
KEYWORDS=amd64
src_compile() {{
    marker="${{ROOT}}/var/tmp/diverge-jobs"
    mkdir -p "${{marker}}"
    touch "${{marker}}/{name}"
    i=0
    while [[ ! -e "${{marker}}/{peer}" && $i -lt 100 ]]; do
        sleep 0.02
        ((++i))
    done
    [[ -e "${{marker}}/{peer}" ]]
}}
src_install() {{
    mkdir -p "${{D}}/usr/share/jobs"
    printf '{name}\n' > "${{D}}/usr/share/jobs/{name}"
}}
"#
    );
    write(
        &repo.join(format!("app-misc/{name}/{name}-1.ebuild")),
        &ebuild,
    );
    write(
        &repo.join(format!("metadata/md5-cache/app-misc/{name}-1")),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

struct UnsafeEbuild;

impl UnsafeEbuild {
    fn enable() -> Self {
        unsafe { std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1") };
        Self
    }
}

impl Drop for UnsafeEbuild {
    fn drop(&mut self) {
        unsafe { std::env::remove_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD") };
    }
}
