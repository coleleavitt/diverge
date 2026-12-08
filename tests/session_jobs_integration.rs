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
    // Scheduler.merge's failure report: "Failed to emerge <cpv>, Log file:".
    let failed = format!("Failed to {} ", diverge::cli::program_name());
    assert!(!output.contains(&failed), "{output}");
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
    let failed = format!("Failed to {} ", diverge::cli::program_name());
    assert!(
        !output.contains(&failed),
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

    // Scheduler.merge under --keep-going (Scheduler.py:1483-1519,
    // 2656-2760): the failure, the resume with blocked dropped, then good
    // merged in the next pass.
    let program = diverge::cli::program_name();
    assert!(
        output.contains(&format!("Failed to {program} app-misc/fail-1")),
        "{output}"
    );
    assert!(
        output.contains("emerge --keep-going: app-misc/blocked-1"),
        "{output}"
    );
    assert!(
        output.contains(">>> Completed (1 of 1) app-misc/good-1::gentoo"),
        "{output}"
    );
    assert!(!root.path().join("blocked-ran").exists());
    assert_eq!(
        fs::read_to_string(root.path().join("var/cache/diverge/resume-list")).unwrap(),
        "app-misc/fail-1\napp-misc/blocked-1\n"
    );
}

/// A tree whose only package dies in pkg_setup, with `make_conf` appended
/// to make.conf.
fn setup_die_tree(make_conf: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/brk/brk-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nS=\"${WORKDIR}\"\npkg_setup() {\n\tdie \"setup cannot go on\"\n}\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/brk-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        &format!("ARCH=amd64\nACCEPT_KEYWORDS=amd64\n{make_conf}"),
    );
    root
}

/// Runs `args` on `root` and returns emerge's stdout and exit status.
fn run_failing_build(root: &Path, args: &[&str]) -> (String, Option<i32>) {
    let session = Session::load(root, root).unwrap();
    let request = diverge::parse(args.iter().copied()).unwrap();
    let _allow = UnsafeEbuild::enable();
    let (stdout, _stderr, status) = session.dispatch_streams_status(&request);
    (stdout, status)
}

/// Scheduler._failed_pkg_msg(failed_pkg, "emerge", "for") under ROOT=`root`
/// (not "/", so " for <ROOT>/" follows the cpv).
fn failed_line(root: &Path, log_path: Option<&Path>) -> String {
    let head = format!(
        ">>> Failed to {} app-misc/brk-1 for {}/",
        diverge::cli::program_name(),
        root.display()
    );
    match log_path {
        Some(log_path) => format!("\n{head}, Log file:\n>>>  '{}'\n\n", log_path.display()),
        None => format!("\n{head}\n\n"),
    }
}

// doebuild._prepare_workdir keeps the log in PORT_LOGDIR as
// <CATEGORY>:<PF>:<logid time>.log with a ${T}/build.log symlink to it;
// _failed_pkg_msg names it, Scheduler.merge prints it in background mode, the
// die report adds the bug #412865 symlink line and mod_echo's summary adds
// "Log file: ...".
#[cfg(unix)]
#[test]
fn failed_build_names_and_prints_the_log_kept_in_port_logdir() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = setup_die_tree("");
    let logdir = root.path().join("var/log/build-logs");
    write(
        &root.path().join("etc/portage/make.conf"),
        &format!(
            "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nPORT_LOGDIR=\"{}\"\n",
            logdir.display()
        ),
    );

    let (stdout, status) = run_failing_build(root.path(), &["--jobs=2", "app-misc/brk"]);

    assert_eq!(status, Some(1), "{stdout}");
    let kept: Vec<_> = fs::read_dir(&logdir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    let log_path = &kept[0];
    let name = log_path.file_name().unwrap().to_string_lossy().into_owned();
    let stamp = name
        .strip_prefix("app-misc:brk-1:")
        .and_then(|rest| rest.strip_suffix(".log"))
        .unwrap_or_else(|| panic!("{name}"));
    assert_eq!(stamp.len(), 15, "{name}");
    assert_eq!(&stamp[8..9], "-", "{name}");
    assert!(
        stamp
            .bytes()
            .enumerate()
            .all(|(index, byte)| index == 8 || byte.is_ascii_digit()),
        "{name}"
    );
    let temp = root.path().join("var/tmp/portage/app-misc/brk-1/temp");
    assert_eq!(fs::read_link(temp.join("build.log")).unwrap(), *log_path);
    let log = fs::read_to_string(log_path).unwrap();
    assert!(
        log.starts_with(" * Package:    app-misc/brk-1:0\n"),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            " * For convenience, a symlink to the build log is located at '{}/build.log'.\n",
            temp.display()
        )),
        "{log}"
    );
    let report = format!("{}{log}", failed_line(root.path(), Some(log_path)));
    assert!(stdout.contains(&report), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "\n * Messages for package app-misc/brk-1:\n * Log file: {}\n\n",
            log_path.display()
        )),
        "{stdout}"
    );
}

// With compress-build-logs the log is ${T}/build.log.gz, and Scheduler.merge
// reads it through gzip.GzipFile.
#[cfg(unix)]
#[test]
fn failed_build_prints_a_compressed_log_decompressed() {
    if std::process::Command::new("gzip")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = setup_die_tree("FEATURES=\"compress-build-logs\"\n");

    let (stdout, status) = run_failing_build(root.path(), &["--quiet-build=y", "app-misc/brk"]);

    assert_eq!(status, Some(1), "{stdout}");
    let log_path = root
        .path()
        .join("var/tmp/portage/app-misc/brk-1/temp/build.log.gz");
    let decompressed = std::process::Command::new("gzip")
        .args(["-d", "-c"])
        .arg(&log_path)
        .output()
        .unwrap();
    assert!(decompressed.status.success());
    let log = String::from_utf8(decompressed.stdout).unwrap();
    assert!(
        log.starts_with(" * Package:    app-misc/brk-1:0\n"),
        "{log}"
    );
    let report = format!("{}{log}", failed_line(root.path(), Some(&log_path)));
    assert!(stdout.contains(&report), "{stdout}");
}

// _locate_failure_log returns None for a missing (or empty) log, so
// _failed_pkg_msg prints no ", Log file:" and Scheduler.merge dumps nothing;
// fail-clean removed ${T} with the log. Outside background mode (no --jobs
// above 1, --quiet or --quiet-build=y) the log is named but not dumped.
#[cfg(unix)]
#[test]
fn failed_build_without_a_log_names_none_and_prints_none() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = setup_die_tree("FEATURES=\"fail-clean\"\n");

    let (stdout, status) = run_failing_build(root.path(), &["--jobs=2", "app-misc/brk"]);

    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains(&failed_line(root.path(), None)), "{stdout}");
    assert!(!stdout.contains("Log file:"), "{stdout}");
    assert!(!stdout.contains(" * Package:"), "{stdout}");

    let root = setup_die_tree("");
    let (stdout, status) = run_failing_build(root.path(), &["app-misc/brk"]);
    let log_path = root
        .path()
        .join("var/tmp/portage/app-misc/brk-1/temp/build.log");
    assert_eq!(status, Some(1), "{stdout}");
    let named = failed_line(root.path(), Some(&log_path));
    assert!(stdout.contains(&named), "{stdout}");
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(!stdout.contains(&format!("{named}{log}")), "{stdout}");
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
