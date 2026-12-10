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
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nsrc_compile() { die 'compile failed'; }\n",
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
// "Log file: ...". Background mode here comes from --quiet-build=y: --jobs
// above 1 alone leaves a one-task merge list in the foreground
// (Scheduler._background_mode, Scheduler.py:547-549).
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

    let (stdout, status) = run_failing_build(root.path(), &["--quiet-build=y", "app-misc/brk"]);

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
// fail-clean removed ${T} with the log. Outside background mode (no --quiet
// or --quiet-build=y, and --jobs above 1 only for a merge list of two or
// more tasks, Scheduler._background_mode, Scheduler.py:547-549) the log is
// named but not dumped.
#[cfg(unix)]
#[test]
fn failed_build_without_a_log_names_none_and_prints_none() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = setup_die_tree("FEATURES=\"fail-clean\"\n");

    let (stdout, status) = run_failing_build(root.path(), &["--quiet-build=y", "app-misc/brk"]);

    assert_eq!(status, Some(1), "{stdout}");
    assert!(stdout.contains(&failed_line(root.path(), None)), "{stdout}");
    assert!(!stdout.contains("Log file:"), "{stdout}");
    assert!(!stdout.contains(" * Package:"), "{stdout}");

    for args in [&["app-misc/brk"][..], &["--jobs=2", "app-misc/brk"][..]] {
        failed_build_in_the_foreground(args);
    }
}

/// A failed build outside background mode: the log is named, not dumped,
/// and the phases' output went to stdout as they ran.
fn failed_build_in_the_foreground(args: &[&str]) {
    let root = setup_die_tree("");
    let (stdout, status) = run_failing_build(root.path(), args);
    let log_path = root
        .path()
        .join("var/tmp/portage/app-misc/brk-1/temp/build.log");
    assert_eq!(status, Some(1), "{stdout}");
    // Scheduler._status_msg writes a newline before each message outside
    // background mode (Scheduler.py:2615-2617), and the quiet job status
    // display adds none when it resets (JobStatusDisplay.py:180-182).
    let named = format!(
        "\n>>> Failed to {} app-misc/brk-1 for {}/, Log file:\n\n>>>  '{}'\n",
        diverge::cli::program_name(),
        root.path().display(),
        log_path.display()
    );
    assert!(stdout.contains(&named), "{stdout}");
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(!stdout.contains(&format!("{named}{log}")), "{stdout}");
    // The build phases wrote to stdout as they ran: the die report comes
    // after "Emerging" and before the failure message.
    let emerging = stdout.find(">>> Emerging (1 of 1) app-misc/brk-1").unwrap();
    let die = stdout
        .find(" * ERROR: app-misc/brk-1::gentoo failed (setup phase):")
        .unwrap();
    let failed = stdout.find(&named).unwrap();
    assert!(emerging < die && die < failed, "{stdout}");
}

// Outside background mode the phases write to emerge's stdout (EbuildPhase
// spawns them with PORTAGE_BACKGROUND unset): the build phases after
// "Emerging", __dyn_install's lines and sizes (phase-functions.sh:650-729),
// then after "Installing" dblink.mergeme's QA notice for a symlink to a
// missing file (vartree.py:5676-5691) and pkg_postinst's output. Each
// status message follows a newline (Scheduler._status_msg) and the quiet
// job status display ends with none. In background mode (--quiet-build=y)
// all of it stays in the build log.
#[cfg(unix)]
#[test]
fn foreground_merge_shows_the_phase_and_merge_output() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/ok/ok-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nS=\"${WORKDIR}\"\n\
         src_install() {\n\tdosym missing /usr/bin/ok\n}\n\
         pkg_postinst() {\n\techo postinst-ran\n}\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/ok-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDEFINED_PHASES=install postinst\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );

    let (stdout, status) = run_failing_build(root.path(), &["--oneshot", "app-misc/ok"]);
    // The merge decides the status itself: action_build returns the
    // Scheduler's result, 0 for this merge.
    assert_eq!(status, Some(0), "{stdout}");
    let image = root.path().join("var/tmp/portage/app-misc/ok-1/image");
    let pieces = [
        "\n\n>>> Emerging (1 of 1) app-misc/ok-1::gentoo".to_string(),
        format!(
            "\n>>> Install app-misc/ok-1 into {}\n>>> Completed installing app-misc/ok-1 into {}\n\n",
            image.display(),
            image.display()
        ),
        " * Final size of build directory: ".to_string(),
        " * Final size of installed tree:  ".to_string(),
        "\n\n>>> Installing (1 of 1) app-misc/ok-1::gentoo".to_string(),
        " * QA Notice: Symbolic link /usr/bin/ok points to /usr/bin/missing which does not exist.\n"
            .to_string(),
        "postinst-ran\n".to_string(),
        "\n>>> Completed (1 of 1) app-misc/ok-1::gentoo".to_string(),
    ];
    let mut at = 0;
    for piece in &pieces {
        let found = stdout[at..]
            .find(piece.as_str())
            .unwrap_or_else(|| panic!("{piece:?} after byte {at} in:\n{stdout}"));
        at += found + piece.len();
    }
    assert!(
        !stdout.contains("Completed (1 of 1) app-misc/ok-1::gentoo\n\n\n"),
        "{stdout}"
    );

    let (stdout, status) = run_failing_build(
        root.path(),
        &["--quiet-build=y", "--oneshot", "app-misc/ok"],
    );
    // The merge decides the status itself: action_build returns the
    // Scheduler's result, 0 for this merge.
    assert_eq!(status, Some(0), "{stdout}");
    assert!(!stdout.contains("Final size"), "{stdout}");
    assert!(!stdout.contains("QA Notice"), "{stdout}");
    assert!(!stdout.contains("postinst-ran"), "{stdout}");
}

// dblink.treewalk checks the image against ROOT before pkg_preinst
// (portage/dbapi/vartree.py:4704-4944, :4983): an unowned file the image
// overwrites is reported with eerror/ewarn under protect-owned (the
// owners search, "merged despite file collisions") and the merge goes on.
// The lines reach the merge output after "Installing" outside background
// mode, and the elog echo summary (classes warn, error).
#[cfg(unix)]
#[test]
fn unowned_file_collision_is_reported_and_merged() {
    let _guard = EBUILD_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/ok/ok-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nS=\"${WORKDIR}\"\n\
         src_install() {\n\tdosym missing /usr/share/ok/tool\n}\n\
         pkg_preinst() {\n\techo preinst-ran\n}\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/ok-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDEFINED_PHASES=install preinst\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );
    let tool = root.path().join("usr/share/ok/tool");
    write(&tool, "unowned\n");
    let (head, tail) = {
        let lines = [
            "This package will overwrite one or more files that may belong to other".to_string(),
            "packages (see list below). You can use a command such as `portageq".to_string(),
        ];
        let tail = [
            "Detected file collision(s):".to_string(),
            String::new(),
            format!("\t{}", tool.display()),
            String::new(),
            "Searching all installed packages for file collisions...".to_string(),
            String::new(),
            "Press Ctrl-C to Stop".to_string(),
            String::new(),
            "None of the installed packages claim the file(s).".to_string(),
            String::new(),
            "Package 'app-misc/ok-1' merged despite file collisions. If necessary,".to_string(),
        ];
        let render = |lines: &[String]| {
            lines
                .iter()
                .map(|line| format!(" * {line}\n"))
                .collect::<String>()
        };
        (render(&lines), render(&tail))
    };

    let (stdout, status) = run_failing_build(root.path(), &["--oneshot", "app-misc/ok"]);
    // The merge decides the status itself: action_build returns the
    // Scheduler's result, 0 for this merge.
    assert_eq!(status, Some(0), "{stdout}");
    let installing = stdout
        .find(">>> Installing (1 of 1) app-misc/ok-1::gentoo\n")
        .unwrap_or_else(|| panic!("{stdout}"));
    let after = &stdout[installing..];
    let first = after.find(&head).unwrap_or_else(|| panic!("{stdout}"));
    let detected = after.find(&tail).unwrap_or_else(|| panic!("{stdout}"));
    let preinst = after
        .find("preinst-ran\n")
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(first < detected && detected < preinst, "{stdout}");
    // The elog summary repeats them.
    let summary = stdout
        .find(" * Messages for package app-misc/ok-1:")
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(stdout[summary..].contains(&head), "{stdout}");
    assert!(stdout[summary..].contains(&tail), "{stdout}");
    assert!(
        std::fs::symlink_metadata(&tool)
            .unwrap()
            .file_type()
            .is_symlink(),
        "merged despite the collision"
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
