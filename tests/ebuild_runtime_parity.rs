//! Ebuild shell runtime parity.
//!
//! References:
//! - `research/portage/bin/phase-helpers.sh` (`unpack`, `eapply`, `econf`, defaults)
//! - `research/portage/bin/isolated-functions.sh` (message and QA helpers)
//! - `research/portage/bin/phase-functions.sh` (defaults and `eapply_user` contract)
//! - `research/portage/bin/ebuild.sh` (shell-state QA wrappers)

#![cfg(unix)]

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use diverge::executor::ebuild_sh::EbuildSpawner;
use diverge::executor::phase::{BuildDirs, Phase, PhaseContext, PhaseSpawner};
use diverge::executor::spawn::ProcessGroupControl;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct UnsafeEbuildEnv(Option<OsString>);

impl UnsafeEbuildEnv {
    fn set() -> Self {
        let previous = std::env::var_os("DIVERGE_ALLOW_UNSANDBOXED_EBUILD");
        unsafe { std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1") };
        Self(previous)
    }

    fn unset() -> Self {
        let previous = std::env::var_os("DIVERGE_ALLOW_UNSANDBOXED_EBUILD");
        unsafe { std::env::remove_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD") };
        Self(previous)
    }
}

impl Drop for UnsafeEbuildEnv {
    fn drop(&mut self) {
        unsafe {
            match self.0.take() {
                Some(value) => std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", value),
                None => std::env::remove_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD"),
            }
        }
    }
}

fn ebuild_fixture(body: &str, eapi: &str, use_flags: &[&str]) -> (tempfile::TempDir, PhaseContext) {
    let dir = tempfile::tempdir().unwrap();
    let ebuild = dir.path().join("pkg-1.ebuild");
    std::fs::write(&ebuild, format!("EAPI={eapi}\n{body}")).unwrap();
    let dirs = BuildDirs::new(dir.path().join("build"), dir.path());
    dirs.create().unwrap();
    let context = PhaseContext {
        ebuild,
        cpv: "cat/pkg-1".to_string(),
        eapi: eapi.to_string(),
        root: dir.path().join("root"),
        eprefix: String::new(),
        dirs,
        use_flags: use_flags.iter().map(|flag| (*flag).to_string()).collect(),
    };
    (dir, context)
}

fn create_tar(archive: &std::path::Path, source: &std::path::Path, flag: &str, entry: &str) {
    let status = Command::new("tar")
        .args([
            flag,
            archive.to_str().unwrap(),
            "-C",
            source.to_str().unwrap(),
            entry,
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

fn host_supports_live_isolation() -> bool {
    Command::new("bwrap")
        .args([
            "--unshare-user",
            "--disable-userns",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--unshare-net",
            "--unshare-pid",
            "--unshare-ipc",
            "--",
            "true",
        ])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn current_ids() -> (u32, u32) {
    let id = |argument: &str| {
        let output = Command::new("id").arg(argument).output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    (id("-u"), id("-g"))
}

fn can_drop_privileges(uid: u32, gid: u32) -> bool {
    let mut command = Command::new("id");
    command.arg("-u").gid(gid).uid(uid);
    command.output().is_ok_and(|output| {
        output.status.success() && output.stdout == format!("{uid}\n").as_bytes()
    })
}

fn fakeroot_supports_state() -> bool {
    Command::new("fakeroot")
        .arg("--help")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_some_and(|output| {
            let mut help = output.stdout;
            help.extend(output.stderr);
            let help = String::from_utf8_lossy(&help);
            help.contains("-i file") && help.contains("-s file")
        })
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    predicate()
}

fn local_ipv4_origin() -> (SocketAddrV4, thread::JoinHandle<bool>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = match listener.local_addr().unwrap() {
        std::net::SocketAddr::V4(address) => address,
        std::net::SocketAddr::V6(_) => panic!("test origin unexpectedly bound IPv6"),
    };
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut request = [0_u8; 11];
                    if stream.read_exact(&mut request).is_err() || &request != b"phase-proxy" {
                        return false;
                    }
                    stream.write_all(b"through-proxy").unwrap();
                    return true;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("test origin accept failed: {error}"),
            }
        }
    });
    (address, worker)
}

#[test]
fn default_src_unpack_extracts_common_tar_compressions_from_distdir() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture("", "8", &[]);
    let distdir = dir.path().join("distfiles");
    let sources = dir.path().join("archive-inputs");
    std::fs::create_dir_all(&distdir).unwrap();
    std::fs::create_dir_all(&sources).unwrap();

    let archives = [
        ("plain.tar", "-cf", "plain"),
        ("gzip.tar.gz", "-czf", "gzip"),
        ("bzip2.tar.bz2", "-cjf", "bzip2"),
        ("xz.tar.xz", "-cJf", "xz"),
    ];
    for (archive, flag, entry) in archives {
        let input = sources.join(entry);
        std::fs::create_dir_all(&input).unwrap();
        std::fs::write(input.join("marker"), format!("{entry}\n")).unwrap();
        create_tar(&distdir.join(archive), &sources, flag, entry);
    }

    let mut env = context.environment(Phase::SrcUnpack);
    env.insert(
        "DISTDIR".to_string(),
        distdir.to_string_lossy().into_owned(),
    );
    env.insert(
        "A".to_string(),
        archives
            .iter()
            .map(|(archive, _, _)| *archive)
            .collect::<Vec<_>>()
            .join(" "),
    );

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    for (_, _, entry) in archives {
        assert_eq!(
            std::fs::read_to_string(context.dirs.work_dir.join(entry).join("marker")).unwrap(),
            format!("{entry}\n")
        );
    }
}

#[test]
fn unpack_rejects_archive_members_that_escape_workdir() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture("", "8", &[]);
    let distdir = dir.path().join("distfiles");
    let sources = dir.path().join("archive-inputs");
    std::fs::create_dir_all(&distdir).unwrap();
    std::fs::create_dir_all(sources.join("payload")).unwrap();
    std::fs::write(sources.join("payload/marker"), "escaped\n").unwrap();
    let archive = distdir.join("unsafe.tar");
    let status = Command::new("tar")
        .args([
            "-cf",
            archive.to_str().unwrap(),
            "--transform=s,^payload,../escaped,",
            "-C",
            sources.to_str().unwrap(),
            "payload",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let mut env = context.environment(Phase::SrcUnpack);
    env.insert(
        "DISTDIR".to_string(),
        distdir.to_string_lossy().into_owned(),
    );
    env.insert("A".to_string(), "unsafe.tar".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);

    assert!(!outcome.success);
    assert!(
        outcome
            .message
            .as_deref()
            .is_some_and(|message| message.contains("unsafe archive path")),
        "{:?}",
        outcome.message
    );
    assert!(!context.dirs.build_dir.join("escaped/marker").exists());
}

#[test]
fn default_src_prepare_applies_patches_with_eapply_defaults() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"PATCHES=( "${FILESDIR}/message.patch" )
"#,
        "8",
        &[],
    );
    let env = context.environment(Phase::SrcPrepare);
    let source = std::path::PathBuf::from(&env["S"]);
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("message"), "before\n").unwrap();
    std::fs::create_dir_all(&context.dirs.files_dir).unwrap();
    std::fs::write(
        context.dirs.files_dir.join("message.patch"),
        "--- a/message\n+++ b/message\n@@ -1 +1 @@\n-before\n+after\n",
    )
    .unwrap();

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcPrepare, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(source.join("message")).unwrap(),
        "after\n"
    );
    assert!(
        context
            .dirs
            .temp_dir
            .join(".portage_user_patches_applied")
            .is_file()
    );
}

#[test]
fn eapply_user_uses_the_most_specific_patch_for_each_basename() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture("src_prepare() { eapply_user; }\n", "8", &[]);
    let mut env = context.environment(Phase::SrcPrepare);
    let source = std::path::PathBuf::from(&env["S"]);
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("message"), "before\n").unwrap();
    let configroot = dir.path().join("configroot");
    let generic = configroot.join("etc/portage/patches/cat/pkg");
    let specific = configroot.join("etc/portage/patches/cat/pkg-1");
    std::fs::create_dir_all(&generic).unwrap();
    std::fs::create_dir_all(&specific).unwrap();
    std::fs::write(
        generic.join("message.patch"),
        "--- a/message\n+++ b/message\n@@ -1 +1 @@\n-before\n+wrong\n",
    )
    .unwrap();
    std::fs::write(
        specific.join("message.patch"),
        "--- a/message\n+++ b/message\n@@ -1 +1 @@\n-before\n+after\n",
    )
    .unwrap();
    env.insert(
        "PORTAGE_CONFIGROOT".to_string(),
        configroot.to_string_lossy().into_owned(),
    );
    env.insert("SLOT".to_string(), "0".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcPrepare, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(source.join("message")).unwrap(),
        "after\n"
    );
}

#[test]
fn custom_src_prepare_must_apply_user_patches_in_eapi_6_and_later() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture("src_prepare() { :; }\n", "8", &[]);

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcPrepare, &context.environment(Phase::SrcPrepare));

    assert!(!outcome.success);
    assert!(
        outcome.message.as_deref().is_some_and(
            |message| message.contains("eapply_user") && message.contains("src_prepare")
        ),
        "{:?}",
        outcome.message
    );
}

#[test]
fn econf_constructs_portage_eapi_8_configure_arguments() {
    use std::os::unix::fs::PermissionsExt;

    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture("src_configure() { econf --enable-user; }\n", "8", &[]);
    let mut env = context.environment(Phase::SrcConfigure);
    let source = std::path::PathBuf::from(&env["S"]);
    std::fs::create_dir_all(&source).unwrap();
    let configure = source.join("configure");
    std::fs::write(
        &configure,
        r#"#!/bin/bash
if [[ $1 == --help ]]; then
    printf '%s\n' --datarootdir --disable-dependency-tracking --disable-silent-rules \
        --enable-shared --enable-static --docdir --htmldir --with-sysroot
    exit 0
fi
printf '%s\n' "$@" > "${T}/configure-args"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&configure, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (key, value) in [
        ("EPREFIX", "/gentoo"),
        ("CBUILD", "build-triplet"),
        ("CHOST", "host-triplet"),
        ("CTARGET", "target-triplet"),
        ("ESYSROOT", "/sysroot"),
        ("ABI", "amd64"),
        ("LIBDIR_amd64", "lib64"),
        ("EXTRA_ECONF", "--enable-extra --with-extra=value"),
    ] {
        env.insert(key.to_string(), value.to_string());
    }

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcConfigure, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("configure-args")).unwrap(),
        "--prefix=/gentoo/usr\n\
--build=build-triplet\n\
--host=host-triplet\n\
--target=target-triplet\n\
--mandir=/gentoo/usr/share/man\n\
--infodir=/gentoo/usr/share/info\n\
--datadir=/gentoo/usr/share\n\
--sysconfdir=/gentoo/etc\n\
--localstatedir=/gentoo/var/lib\n\
--datarootdir=/gentoo/usr/share\n\
--disable-dependency-tracking\n\
--disable-silent-rules\n\
--disable-static\n\
--docdir=/gentoo/usr/share/doc/pkg-1\n\
--htmldir=/gentoo/usr/share/doc/pkg-1/html\n\
--with-sysroot=/sysroot\n\
--libdir=/gentoo/usr/lib64\n\
--enable-user\n\
--enable-extra\n\
--with-extra=value\n"
    );
    // econf sets ECONF_SOURCE itself (`: ${ECONF_SOURCE:=.}`,
    // phase-helpers.sh:545), so the saved environment keeps it.
    let saved = std::fs::read_to_string(context.dirs.temp_dir.join("environment")).unwrap();
    assert!(saved.contains("declare -- ECONF_SOURCE=\".\"\n"), "{saved}");
}

// __dyn_install's build-info (phase-functions.sh:731-784) and the install
// phase's post-phase install_qa_check (misc-functions.sh:160-252): SIZE is
// counted before the image is stripped (_post_src_install_uid_fix,
// doebuild.py:2983-2999), scanelf's NEEDED/NEEDED.ELF.2 name every ELF
// object, and the environment dump (__save_ebuild_env
// --exclude-init-phases) keeps the ebuild's functions, ebuild.sh's QA
// interceptors (:502-566), pre_source_sandbox (:657-686) and
// isolated-functions.sh's __pipestatus, not the driver's own functions
// or the init-phase variables; the package metadata is readonly
// (ebuild.sh:819-822). QA_PREBUILT reaches QA_SONAME_NO_SYMLINK, which
// install_qa_check records (misc-functions.sh:237-239).
#[test]
fn install_phase_writes_needed_size_and_the_build_info_environment() {
    if Command::new("scanelf").arg("-V").output().is_err() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"S=${WORKDIR}
QA_PREBUILT="opt/*"
src_install() {
    exeinto /usr/bin
    doexe "$(type -P true)"
    keepdir /var/lib/kept
    has b a b || die
}
"#,
        "8",
        &[],
    );
    let host_true = String::from_utf8(
        Command::new("bash")
            .args(["-c", "type -P true"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let unstripped = std::fs::metadata(host_true.trim()).unwrap().len();
    let mut env = context.environment(Phase::SrcInstall);
    env.insert("MAKEOPTS".to_string(), "-j3".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    let build_info = context.dirs.build_dir.join("build-info");
    let read = |name: &str| std::fs::read_to_string(build_info.join(name)).unwrap();
    assert_eq!(read("SIZE"), format!("{unstripped}\n"));
    assert!(
        read("NEEDED").starts_with("/usr/bin/true "),
        "{}",
        read("NEEDED")
    );
    let needed = read("NEEDED.ELF.2");
    assert_eq!(needed.lines().count(), 1, "{needed}");
    assert_eq!(needed.split(';').nth(1), Some("/usr/bin/true"), "{needed}");
    // __dyn_install adds QA_PREBUILT to the regex QA lists as a regular
    // expression (phase-functions.sh:604-620).
    assert_eq!(read("QA_SONAME_NO_SYMLINK"), " opt/.*\n");
    let raw = read(".environment.raw");
    for defined in [
        "src_install () \n",
        "aclocal () \n",
        "__pipestatus () \n",
        "pre_source_sandbox () \n",
        // ebuild.sh:717 `DEPEND+="${DEPEND:+ }${E_DEPEND}"` defines DEPEND
        // even when neither the ebuild nor an eclass set it.
        "declare -r DEPEND=\"\"\n",
        "declare -rx EAPI=\"8\"\n",
    ] {
        assert!(raw.contains(defined), "missing {defined:?} in {raw}");
    }
    // __dyn_install's own `local f x` are in its dump (`unset f` leaves f
    // declared, phase-functions.sh:733, 761-762), as in Portage's.
    for kept in ["declare -- f\n", "declare -- x=\"\"\n"] {
        assert!(raw.contains(kept), "missing {kept:?} in {raw}");
    }
    // `has` keeps its loop variable local (isolated-functions.sh), so the
    // phase's own saved environment holds no x.
    let saved = std::fs::read_to_string(context.dirs.temp_dir.join("environment")).unwrap();
    assert!(!saved.contains("declare -- x="), "{saved}");
    // Portage's helpers (keepdir) run in their own process: nothing of
    // theirs leaks.
    for left_out in [
        "\n__diverge_",
        "declare -x MAKEOPTS=",
        "declare -- S=",
        "declare -- d=",
    ] {
        assert!(!raw.contains(left_out), "{left_out:?} in {raw}");
    }
}

#[test]
fn qa_helpers_log_and_detect_leaked_shell_state() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"shopt -s nullglob
src_compile() {
    IFS=:
    eqawarn "explicit qa warning"
    eend 0
}
"#,
        "8",
        &[],
    );

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcCompile, &context.environment(Phase::SrcCompile));

    assert!(outcome.success, "{:?}", outcome.message);
    let qa = std::fs::read_to_string(context.dirs.temp_dir.join("logging/compile")).unwrap();
    for expected in [
        "QA QA Notice: Global shell options changed and were not restored while sourcing",
        "QA explicit qa warning",
        "QA QA Notice: eend called without preceding ebegin",
        "QA QA Notice: Global IFS changed and was not restored while calling src_compile",
    ] {
        assert!(qa.contains(expected), "missing {expected:?} in {qa:?}");
    }
    let phase_log = std::fs::read_to_string(context.dirs.temp_dir.join("src_compile.log")).unwrap();
    assert!(phase_log.contains("explicit qa warning"), "{phase_log}");
}

#[test]
fn use_helpers_reflect_the_phase_use_setting() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"
src_compile() {
    use foo
    ! use bar
    use '!bar'
    has beta alpha beta
    ! has gamma alpha beta
    {
        usev foo
        usev '!bar'
        usev foo enabled
        usex foo yes no + -
        usex bar yes no + -
    } > "${T}/helper-output"
}
"#,
        "8",
        &["foo"],
    );

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcCompile, &context.environment(Phase::SrcCompile));

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("helper-output")).unwrap(),
        "foo\nbar\nenabled\nyes+\nno-\n"
    );
}

#[test]
fn undefined_src_compile_runs_the_eapi_default() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture("", "2", &[]);
    std::fs::create_dir_all(context.environment(Phase::SrcCompile)["S"].as_str()).unwrap();
    std::fs::write(
        std::path::Path::new(&context.environment(Phase::SrcCompile)["S"]).join("Makefile"),
        "all:\n\tprintf 'built\\n' > \"$(T)/default-compile\"\n",
    )
    .unwrap();

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcCompile, &context.environment(Phase::SrcCompile));

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("default-compile")).unwrap(),
        "built\n"
    );
}

#[test]
fn default_src_install_starts_in_eapi_4() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();

    for (eapi, installs) in [("3", false), ("4", true)] {
        let (_dir, context) = ebuild_fixture("", eapi, &[]);
        let env = context.environment(Phase::SrcInstall);
        let source = std::path::Path::new(&env["S"]);
        std::fs::create_dir_all(source).unwrap();
        std::fs::write(source.join("README"), "documentation\n").unwrap();
        std::fs::write(
            source.join("Makefile"),
            "install:\n\tmkdir -p \"$(DESTDIR)/usr/share/pkg\"\n\tprintf 'installed\\n' > \"$(DESTDIR)/usr/share/pkg/marker\"\n",
        )
        .unwrap();

        let outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);

        assert!(outcome.success, "EAPI {eapi}: {:?}", outcome.message);
        assert_eq!(
            context.dirs.image_dir.join("usr/share/pkg/marker").exists(),
            installs,
            "EAPI {eapi} default src_install"
        );
        assert_eq!(
            context
                .dirs
                .image_dir
                .join("usr/share/doc/pkg-1/README")
                .exists(),
            installs,
            "EAPI {eapi} default docs"
        );
    }
}

#[test]
fn eapi_1_rejects_modern_phases_before_sourcing_the_ebuild() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"
src_prepare() { : > "${T}/should-not-run"; }
"#,
        "1",
        &[],
    );

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcPrepare, &context.environment(Phase::SrcPrepare));

    assert!(!outcome.success);
    assert!(
        outcome
            .message
            .as_deref()
            .is_some_and(|message| message.contains("src_prepare") && message.contains("EAPI 1")),
        "{:?}",
        outcome.message
    );
    assert!(!context.dirs.temp_dir.join("should-not-run").exists());
}

#[test]
fn inherit_sources_only_explicit_repository_eclass_locations() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture("inherit feature\n", "8", &[]);
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("eclass")).unwrap();
    std::fs::write(repo.join("eclass/base.eclass"), "BASE_VALUE=nested\n").unwrap();
    std::fs::write(
        repo.join("eclass/feature.eclass"),
        r#"inherit base
feature_src_compile() { printf '%s\n' "${BASE_VALUE}" > "${T}/eclass-output"; }
EXPORT_FUNCTIONS src_compile
"#,
    )
    .unwrap();
    let env = context.environment(Phase::SrcCompile);

    let missing = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);
    assert!(
        !missing.success,
        "inherit unexpectedly searched implicit paths"
    );

    let outcome = EbuildSpawner::new()
        .with_eclass_locations([&repo])
        .run_phase(Phase::SrcCompile, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("eclass-output")).unwrap(),
        "nested\n"
    );
}

#[test]
fn phase_failure_preserves_output_in_a_safe_phase_log() {
    use std::os::unix::fs::symlink;

    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture(
        r#"
src_compile() {
    echo stdout-marker
    echo stderr-marker >&2
    exit 23
}
"#,
        "8",
        &[],
    );
    let sentinel = dir.path().join("sentinel");
    std::fs::write(&sentinel, "unchanged\n").unwrap();
    let log = context.dirs.temp_dir.join("src_compile.log");
    symlink(&sentinel, &log).unwrap();

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcCompile, &context.environment(Phase::SrcCompile));

    assert!(!outcome.success);
    let message = outcome.message.unwrap();
    assert!(message.contains("status 23"), "{message}");
    assert!(message.contains("stderr-marker"), "{message}");
    let logged = std::fs::read_to_string(log).unwrap();
    assert!(logged.contains("stdout-marker"), "{logged}");
    assert!(logged.contains("stderr-marker"), "{logged}");
    assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "unchanged\n");
}

#[test]
fn eapi_1_default_compile_configures_then_builds() {
    use std::os::unix::fs::PermissionsExt;

    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture("", "1", &[]);
    let env = context.environment(Phase::SrcCompile);
    let source = std::path::Path::new(&env["S"]);
    std::fs::create_dir_all(source).unwrap();
    let configure = source.join("configure");
    std::fs::write(
        &configure,
        "#!/bin/sh\nprintf 'configured\\n' > \"$T/configured\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&configure, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        source.join("Makefile"),
        "all:\n\tprintf 'built\\n' > \"$(T)/built\"\n",
    )
    .unwrap();

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(context.dirs.temp_dir.join("configured").exists());
    assert!(context.dirs.temp_dir.join("built").exists());
}

#[test]
fn helper_availability_and_arguments_follow_eapi() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    // usex is only defined from EAPI 5 (phase-helpers.sh:236-237); calling
    // it in EAPI 4 is "command not found", whose status __ebuild_phase drops
    // (phase-functions.sh:261-268), so the phase still succeeds, as emerge
    // merges such a package.
    let (_dir, context) = ebuild_fixture("src_compile() { usex foo; }\n", "4", &["foo"]);
    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcCompile, &context.environment(Phase::SrcCompile));
    assert!(outcome.success, "{:?}", outcome.message);
    // usev dies on too many arguments (one before EAPI 8, two from it).
    for (eapi, call, expected) in [
        ("7", "usev foo alternate", "at most 1"),
        ("8", "usev foo alternate extra", "at most 2"),
    ] {
        let body = format!("src_compile() {{ {call}; }}\n");
        let (_dir, context) = ebuild_fixture(&body, eapi, &["foo"]);
        let outcome = EbuildSpawner::new()
            .run_phase(Phase::SrcCompile, &context.environment(Phase::SrcCompile));
        assert!(!outcome.success, "EAPI {eapi} accepted {call}");
        assert!(
            outcome
                .message
                .as_deref()
                .is_some_and(|message| message.contains(expected)),
            "{:?}",
            outcome.message
        );
    }
}

#[test]
fn isolated_phase_runs_without_the_unsandboxed_opt_in() {
    if !host_supports_live_isolation() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (_dir, context) = ebuild_fixture("src_compile() { : > \"${T}/isolated\"; }\n", "8", &[]);
    let mut env = context.environment(Phase::SrcCompile);
    env.insert("FEATURES".to_string(), "sandbox mount-sandbox".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(context.dirs.temp_dir.join("isolated").is_file());
}

#[test]
fn isolated_phase_allows_build_writes_and_keeps_root_read_only() {
    if !host_supports_live_isolation() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (_dir, context) = ebuild_fixture(
        "src_compile() { : > \"${T}/allowed\"; : > \"${ROOT}/blocked\" || die 'ROOT is read-only'; }\n",
        "8",
        &[],
    );
    std::fs::create_dir_all(&context.root).unwrap();
    let mut env = context.environment(Phase::SrcCompile);
    env.insert("FEATURES".to_string(), "sandbox".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(!outcome.success);
    assert!(context.dirs.temp_dir.join("allowed").is_file());
    assert!(!context.root.join("blocked").exists());
}

/// __ebuild_main runs pkg_postinst (and preinst, prerm, postrm, config,
/// info, setup, pretend) with SANDBOX_ON=0 (phase-functions.sh:1079-1083,
/// 1167-1171): it may write to ROOT, where src_compile may not.
#[test]
fn pkg_postinst_may_write_to_root_under_the_sandbox() {
    if !host_supports_live_isolation() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (_dir, context) = ebuild_fixture("pkg_postinst() { : > \"${ROOT}/written\"; }\n", "8", &[]);
    std::fs::create_dir_all(&context.root).unwrap();
    let mut env = context.environment(Phase::PkgPostinst);
    env.insert("FEATURES".to_string(), "sandbox".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::PkgPostinst, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(context.root.join("written").is_file());
}

/// The phases of a binary package (EMERGE_FROM=binary, doebuild.py:
/// 1310-1313) start from its environment.bz2 beside EBUILD (Binpkg's
/// BinpkgEnvExtractor, Binpkg.py:448-455), filtered by
/// __filter_readonly_variables, which for a binary keeps the build's
/// variables but the package-name ones (phase-functions.sh:180-184). For
/// pkg_prerm EbuildPhase extracts the saved environment even over an
/// existing ${T}/environment (EbuildPhase.py:257-266).
#[test]
fn binary_and_prerm_phases_start_from_the_saved_environment() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture("", "8", &[]);
    let saved = "declare -- FROM_BUILD=\"built\"\ndeclare -- A=\"from-build.tar\"\n\
                 declare -- PN=\"renamed\"\n\
                 pkg_preinst () \n{ \n    echo \"${FROM_BUILD}:${A}:${PN}\" > \"${T}/seen\"\n}\n";
    let compress = |text: &str| {
        let mut child = Command::new("bzip2")
            .arg("-c")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap().stdout
    };
    std::fs::write(dir.path().join("environment.bz2"), compress(saved)).unwrap();
    let seen = || std::fs::read_to_string(context.dirs.temp_dir.join("seen")).unwrap();

    let mut env = context.environment(Phase::PkgPreinst);
    env.insert("EMERGE_FROM".to_string(), "binary".to_string());
    env.insert("A".to_string(), "configured.tar".to_string());
    let outcome = EbuildSpawner::new().run_phase(Phase::PkgPreinst, &env);
    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(seen(), "built:from-build.tar:pkg\n");

    std::fs::write(
        dir.path().join("environment.bz2"),
        compress(
            "declare -- FROM_BUILD=\"installed\"\n\
             pkg_prerm () \n{ \n    echo \"${FROM_BUILD}\" > \"${T}/seen\"\n}\n",
        ),
    )
    .unwrap();
    assert!(context.dirs.temp_dir.join("environment").is_file());
    let outcome =
        EbuildSpawner::new().run_phase(Phase::PkgPrerm, &context.environment(Phase::PkgPrerm));
    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(seen(), "installed\n");
}

#[test]
fn network_sandbox_has_only_the_loopback_interface() {
    if !host_supports_live_isolation() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (_dir, context) = ebuild_fixture(
        r#"src_compile() {
            awk -F: '/^[[:space:]]*[[:alnum:]_.-]+:/ { gsub(/[[:space:]]/, "", $1); print $1 }' \
                /proc/net/dev | sort > "${T}/interfaces"
        }
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::SrcCompile);
    env.insert("FEATURES".to_string(), "network-sandbox".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("interfaces")).unwrap(),
        "lo\n"
    );
}

#[test]
fn network_sandbox_proxy_reaches_a_host_ipv4_service_and_cleans_up() {
    if !host_supports_live_isolation() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (origin, origin_worker) = local_ipv4_origin();
    let (dir, context) = ebuild_fixture(
        r#"src_compile() {
            [[ -S ${PORTAGE_SOCKS5_PROXY} ]] || die "missing SOCKS5 socket"
            [[ ${PORTAGE_SOCKS5_PROXY} == "${DISTCC_SOCKS_PROXY}" ]] || die "proxy variables differ"
            printf '%s\n%s\n' "${PORTAGE_SOCKS5_PROXY}" "${DISTCC_SOCKS_PROXY}" > "${T}/proxy-paths"
            python3 "${PROXY_TEST_CLIENT}" "${PORTAGE_SOCKS5_PROXY}" "${PROXY_TEST_PORT}" > "${T}/proxy-response"
        }
"#,
        "8",
        &[],
    );
    let client = dir.path().join("proxy-client.py");
    std::fs::write(
        &client,
        r#"import socket
import struct
import sys

def read_exact(stream, size):
    data = bytearray()
    while len(data) < size:
        chunk = stream.recv(size - len(data))
        if not chunk:
            raise RuntimeError("unexpected proxy EOF")
        data.extend(chunk)
    return bytes(data)

stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
stream.settimeout(2)
stream.connect(sys.argv[1])
stream.sendall(b"\x05\x01\x00")
assert read_exact(stream, 2) == b"\x05\x00"
request = b"\x05\x01\x00\x01" + socket.inet_aton("127.0.0.1") + struct.pack("!H", int(sys.argv[2]))
stream.sendall(request)
reply = read_exact(stream, 10)
assert reply[:4] == b"\x05\x00\x00\x01"
stream.sendall(b"phase-proxy")
stream.shutdown(socket.SHUT_WR)
response = bytearray()
while True:
    chunk = stream.recv(4096)
    if not chunk:
        break
    response.extend(chunk)
sys.stdout.buffer.write(response)
"#,
    )
    .unwrap();
    let mut env = context.environment(Phase::SrcCompile);
    env.insert(
        "FEATURES".to_string(),
        "network-sandbox network-sandbox-proxy".to_string(),
    );
    env.insert(
        "PROXY_TEST_CLIENT".to_string(),
        client.to_string_lossy().into_owned(),
    );
    env.insert("PROXY_TEST_PORT".to_string(), origin.port().to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);
    if !outcome.success {
        let _ = TcpStream::connect(origin);
    }
    let reached_origin = origin_worker.join().unwrap();

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(reached_origin);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("proxy-response")).unwrap(),
        "through-proxy"
    );
    let paths = std::fs::read_to_string(context.dirs.temp_dir.join("proxy-paths")).unwrap();
    let paths = paths.lines().collect::<Vec<_>>();
    assert_eq!(paths.len(), 2);
    assert_eq!(paths[0], paths[1]);
    assert!(!std::path::Path::new(paths[0]).exists());
    assert_eq!(
        std::fs::read_dir(context.dirs.temp_dir.join("portage"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn proxy_variables_are_absent_without_both_proxy_and_network_isolation() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let live_isolation = host_supports_live_isolation();

    for (features, requires_isolation) in [
        ("network-sandbox-proxy", false),
        ("sandbox network-sandbox-proxy", true),
        ("network-sandbox", true),
    ] {
        if requires_isolation && !live_isolation {
            continue;
        }
        let (_dir, context) = ebuild_fixture(
            r#"src_compile() {
                printf '%s|%s\n' "${PORTAGE_SOCKS5_PROXY-unset}" "${DISTCC_SOCKS_PROXY-unset}" > "${T}/proxy-vars"
            }
"#,
            "8",
            &[],
        );
        let mut env = context.environment(Phase::SrcCompile);
        env.insert("FEATURES".to_string(), features.to_string());
        env.insert(
            "PORTAGE_SOCKS5_PROXY".to_string(),
            "/stale/proxy.sock".to_string(),
        );
        env.insert(
            "DISTCC_SOCKS_PROXY".to_string(),
            "/stale/distcc.sock".to_string(),
        );

        let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

        assert!(outcome.success, "{features}: {:?}", outcome.message);
        assert_eq!(
            std::fs::read_to_string(context.dirs.temp_dir.join("proxy-vars")).unwrap(),
            "unset|unset\n"
        );
        assert!(!context.dirs.temp_dir.join("portage").exists());
    }
}

#[test]
fn network_unrestricted_phase_does_not_start_a_proxy() {
    if !host_supports_live_isolation() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (_dir, context) = ebuild_fixture(
        r#"pkg_setup() {
            printf '%s|%s\n' "${PORTAGE_SOCKS5_PROXY-unset}" "${DISTCC_SOCKS_PROXY-unset}" > "${T}/proxy-vars"
        }
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::PkgSetup);
    env.insert(
        "FEATURES".to_string(),
        "network-sandbox network-sandbox-proxy".to_string(),
    );

    let outcome = EbuildSpawner::new().run_phase(Phase::PkgSetup, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("proxy-vars")).unwrap(),
        "unset|unset\n"
    );
    assert!(!context.dirs.temp_dir.join("portage").exists());
}

#[test]
fn network_proxy_startup_failure_is_fatal_before_the_phase_runs() {
    use std::os::unix::fs::symlink;

    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (outside, context) =
        ebuild_fixture("src_compile() { : > \"${T}/should-not-run\"; }\n", "8", &[]);
    let escaped = tempfile::tempdir().unwrap();
    symlink(escaped.path(), context.dirs.temp_dir.join("portage")).unwrap();
    let mut env = context.environment(Phase::SrcCompile);
    env.insert(
        "FEATURES".to_string(),
        "network-sandbox network-sandbox-proxy".to_string(),
    );

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(!outcome.success);
    assert!(
        outcome.message.as_deref().is_some_and(|message| {
            message.contains("SOCKS5 proxy") && message.contains("not a real directory")
        }),
        "{:?}",
        outcome.message
    );
    assert!(!context.dirs.temp_dir.join("should-not-run").exists());
    assert_eq!(std::fs::read_dir(escaped.path()).unwrap().count(), 0);
    drop(outside);
}

#[test]
fn failed_isolated_phase_still_removes_its_proxy_socket() {
    if !host_supports_live_isolation() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (_dir, context) = ebuild_fixture(
        r#"src_compile() {
            printf '%s\n' "${PORTAGE_SOCKS5_PROXY}" > "${T}/failed-proxy-path"
            exit 23
        }
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::SrcCompile);
    env.insert(
        "FEATURES".to_string(),
        "network-sandbox network-sandbox-proxy".to_string(),
    );

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(!outcome.success);
    let socket = std::fs::read_to_string(context.dirs.temp_dir.join("failed-proxy-path")).unwrap();
    assert!(!std::path::Path::new(socket.trim()).exists());
}

#[test]
fn pid_and_ipc_sandboxes_use_private_namespaces() {
    if !host_supports_live_isolation() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let host_pid = std::fs::read_link("/proc/self/ns/pid").unwrap();
    let host_ipc = std::fs::read_link("/proc/self/ns/ipc").unwrap();
    let (_dir, context) = ebuild_fixture(
        r#"src_compile() {
            readlink /proc/self/ns/pid > "${T}/pid-namespace"
            readlink /proc/self/ns/ipc > "${T}/ipc-namespace"
        }
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::SrcCompile);
    env.insert(
        "FEATURES".to_string(),
        "pid-sandbox ipc-sandbox".to_string(),
    );

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_ne!(
        std::fs::read_to_string(context.dirs.temp_dir.join("pid-namespace"))
            .unwrap()
            .trim(),
        host_pid.to_string_lossy()
    );
    assert_ne!(
        std::fs::read_to_string(context.dirs.temp_dir.join("ipc-namespace"))
            .unwrap()
            .trim(),
        host_ipc.to_string_lossy()
    );
}

#[test]
fn unavailable_isolation_backend_fails_closed() {
    use std::os::unix::fs::symlink;

    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (dir, context) =
        ebuild_fixture("src_compile() { : > \"${T}/should-not-run\"; }\n", "8", &[]);
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    symlink("/bin/bash", bin.join("bash")).unwrap();
    for tool in ["make", "cc", "c++", "ar", "ld"] {
        symlink(format!("/usr/bin/{tool}"), bin.join(tool)).unwrap();
    }
    let mut env = context.environment(Phase::SrcCompile);
    env.insert("FEATURES".to_string(), "sandbox".to_string());
    env.insert("PATH".to_string(), bin.to_string_lossy().into_owned());

    let outcome = EbuildSpawner::new()
        .with_base_env("PATH", bin.to_string_lossy())
        .run_phase(Phase::SrcCompile, &env);

    assert!(!outcome.success);
    assert!(
        outcome
            .message
            .as_deref()
            .is_some_and(|message| message.contains("bwrap") && message.contains("unavailable")),
        "{:?}",
        outcome.message
    );
    assert!(!context.dirs.temp_dir.join("should-not-run").exists());
}

#[test]
fn unsandboxed_phase_still_requires_the_exact_opt_in() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (_dir, context) =
        ebuild_fixture("src_compile() { : > \"${T}/should-not-run\"; }\n", "8", &[]);

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcCompile, &context.environment(Phase::SrcCompile));

    assert!(!outcome.success);
    assert!(
        outcome
            .message
            .as_deref()
            .is_some_and(|message| message.contains("DIVERGE_ALLOW_UNSANDBOXED_EBUILD=1")),
        "{:?}",
        outcome.message
    );
    assert!(!context.dirs.temp_dir.join("should-not-run").exists());
}

#[test]
fn sesandbox_stays_unsupported_without_a_safe_runcon_policy() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) =
        ebuild_fixture("src_compile() { : > \"${T}/should-not-run\"; }\n", "8", &[]);
    let mut env = context.environment(Phase::SrcCompile);
    env.insert("FEATURES".to_string(), "sesandbox".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(!outcome.success);
    assert!(
        outcome.message.as_deref().is_some_and(|message| {
            message.contains("sesandbox")
                && message.contains("unavailable")
                && message.contains("runcon")
        }),
        "{:?}",
        outcome.message
    );
    assert!(!context.dirs.temp_dir.join("should-not-run").exists());
}

#[test]
fn current_user_userpriv_is_a_noop_and_unprivileged_is_accepted() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture("src_unpack() { id -u; id -g; }\n", "8", &[]);
    let (uid, gid) = current_ids();
    let mut env = context.environment(Phase::SrcUnpack);
    env.insert("FEATURES".to_string(), "userpriv unprivileged".to_string());
    env.insert("PORTAGE_BUILD_UID".to_string(), uid.to_string());
    env.insert("PORTAGE_BUILD_GID".to_string(), gid.to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    // __dyn_unpack's opening and closing lines frame the phase's output.
    let work = context.dirs.work_dir.display();
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("src_unpack.log")).unwrap(),
        format!(">>> Unpacking source...\n{uid}\n{gid}\n>>> Source unpacked in {work}\n")
    );

    env.remove("PORTAGE_BUILD_UID");
    env.remove("PORTAGE_BUILD_GID");
    env.insert("PORTAGE_RESTRICT".to_string(), "userpriv".to_string());
    let restricted = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);
    assert!(restricted.success, "{:?}", restricted.message);
}

#[test]
fn userpriv_rejects_missing_malformed_and_impossible_ids_before_execution() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) =
        ebuild_fixture("src_unpack() { : > \"${T}/should-not-run\"; }\n", "8", &[]);
    let (current_uid, current_gid) = current_ids();
    let cases = [
        (None, Some(current_gid.to_string()), "PORTAGE_BUILD_UID"),
        (Some(current_uid.to_string()), None, "PORTAGE_BUILD_GID"),
        (
            Some("not-a-uid".to_string()),
            Some(current_gid.to_string()),
            "numeric PORTAGE_BUILD_UID",
        ),
        (
            Some(current_uid.to_string()),
            Some("4294967296".to_string()),
            "PORTAGE_BUILD_GID is outside",
        ),
    ];
    for (uid, gid, expected) in cases {
        let mut env = context.environment(Phase::SrcUnpack);
        env.insert("FEATURES".to_string(), "userpriv".to_string());
        if let Some(uid) = uid {
            env.insert("PORTAGE_BUILD_UID".to_string(), uid);
        }
        if let Some(gid) = gid {
            env.insert("PORTAGE_BUILD_GID".to_string(), gid);
        }

        let outcome = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);

        assert!(!outcome.success);
        assert!(
            outcome
                .message
                .as_deref()
                .is_some_and(|message| message.contains(expected)),
            "{:?}",
            outcome.message
        );
    }

    if current_uid != 0 {
        let mut env = context.environment(Phase::SrcUnpack);
        env.insert("FEATURES".to_string(), "userpriv".to_string());
        env.insert("PORTAGE_BUILD_UID".to_string(), "0".to_string());
        env.insert("PORTAGE_BUILD_GID".to_string(), "0".to_string());
        let outcome = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);
        assert!(!outcome.success);
        assert!(
            outcome
                .message
                .as_deref()
                .is_some_and(|message| message.contains("without root privileges")),
            "{:?}",
            outcome.message
        );
    }
    assert!(!context.dirs.temp_dir.join("should-not-run").exists());
}

#[test]
fn usersandbox_userpriv_and_network_proxy_compose_for_the_current_user() {
    if !host_supports_live_isolation() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::unset();
    let (_dir, context) = ebuild_fixture(
        r#"src_unpack() {
            [[ -S ${PORTAGE_SOCKS5_PROXY} ]] || die "missing SOCKS5 socket"
            [[ ${PORTAGE_SOCKS5_PROXY} == "${DISTCC_SOCKS_PROXY}" ]] || die "proxy variables differ"
            printf '%s:%s\n' "$(id -u)" "$(id -g)" > "${T}/userpriv-ids"
        }
"#,
        "8",
        &[],
    );
    let (uid, gid) = current_ids();
    let mut env = context.environment(Phase::SrcUnpack);
    env.insert(
        "FEATURES".to_string(),
        "userpriv usersandbox unprivileged network-sandbox network-sandbox-proxy".to_string(),
    );
    env.insert("PORTAGE_BUILD_UID".to_string(), uid.to_string());
    env.insert("PORTAGE_BUILD_GID".to_string(), gid.to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("userpriv-ids")).unwrap(),
        format!("{uid}:{gid}\n")
    );
    assert_eq!(
        std::fs::read_dir(context.dirs.temp_dir.join("portage"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn root_userpriv_drops_uid_gid_and_supplementary_groups_when_supported() {
    use std::os::unix::fs::PermissionsExt;

    if current_ids().0 != 0 || !can_drop_privileges(65_534, 65_534) {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture("src_unpack() { id -u; id -g; id -G; }\n", "8", &[]);
    for path in [
        dir.path(),
        &context.dirs.build_dir,
        &context.dirs.work_dir,
        &context.dirs.temp_dir,
        &context.dirs.image_dir,
    ] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut env = context.environment(Phase::SrcUnpack);
    env.insert("FEATURES".to_string(), "userpriv".to_string());
    env.insert("PORTAGE_BUILD_UID".to_string(), "65534".to_string());
    env.insert("PORTAGE_BUILD_GID".to_string(), "65534".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("src_unpack.log")).unwrap(),
        "65534\n65534\n65534\n"
    );
}

#[test]
fn fakeroot_wraps_install_and_restores_rooted_state_when_supported() {
    use std::os::unix::fs::MetadataExt;

    let (uid, _) = current_ids();
    if uid == 0 || !fakeroot_supports_state() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"src_install() {
            if [[ -e ${D}/owned ]]; then
                stat -c '%u:%g' "${D}/owned" > "${T}/restored-owner"
            else
                : > "${D}/owned"
                chown 123:456 "${D}/owned"
                stat -c '%u:%g' "${D}/owned" > "${T}/initial-owner"
            fi
        }
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::SrcInstall);
    env.insert("FEATURES".to_string(), "fakeroot unprivileged".to_string());
    let mut spawner = EbuildSpawner::new();

    let first = spawner.run_phase(Phase::SrcInstall, &env);
    let second = spawner.run_phase(Phase::SrcInstall, &env);

    assert!(first.success, "{:?}", first.message);
    assert!(second.success, "{:?}", second.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("initial-owner")).unwrap(),
        "123:456\n"
    );
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("restored-owner")).unwrap(),
        "123:456\n"
    );
    let state = context.dirs.temp_dir.join("fakeroot.state");
    assert!(std::fs::symlink_metadata(&state).unwrap().is_file());
    assert_eq!(state.parent(), Some(context.dirs.temp_dir.as_path()));
    assert_eq!(
        std::fs::metadata(context.dirs.image_dir.join("owned"))
            .unwrap()
            .uid(),
        uid
    );

    if host_supports_live_isolation() {
        let (_dir, isolated) = ebuild_fixture(
            r#"src_install() {
                : > "${D}/isolated"
                chown 321:654 "${D}/isolated"
                stat -c '%u:%g' "${D}/isolated" > "${T}/isolated-owner"
            }
"#,
            "8",
            &[],
        );
        let mut env = isolated.environment(Phase::SrcInstall);
        env.insert("FEATURES".to_string(), "fakeroot usersandbox".to_string());
        let outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);
        assert!(outcome.success, "{:?}", outcome.message);
        assert_eq!(
            std::fs::read_to_string(isolated.dirs.temp_dir.join("isolated-owner")).unwrap(),
            "321:654\n"
        );
    }
}

#[test]
fn fakeroot_missing_tool_and_unsafe_state_fail_before_install() {
    use std::os::unix::fs::symlink;

    if current_ids().0 == 0 {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) =
        ebuild_fixture("src_install() { : > \"${T}/should-not-run\"; }\n", "8", &[]);
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    for tool in ["bash", "make", "install", "mkdir", "cp", "ln", "chmod"] {
        symlink(format!("/usr/bin/{tool}"), bin.join(tool)).unwrap();
    }
    let mut env = context.environment(Phase::SrcInstall);
    env.insert("FEATURES".to_string(), "fakeroot".to_string());
    env.insert("PATH".to_string(), bin.to_string_lossy().into_owned());
    let missing = EbuildSpawner::new()
        .with_base_env("PATH", bin.to_string_lossy())
        .run_phase(Phase::SrcInstall, &env);
    assert!(!missing.success);
    assert!(
        missing.message.as_deref().is_some_and(|message| {
            message.contains("fakeroot") && message.contains("unavailable")
        }),
        "{:?}",
        missing.message
    );

    if fakeroot_supports_state() {
        let outside = dir.path().join("outside-state");
        std::fs::write(&outside, "").unwrap();
        symlink(&outside, context.dirs.temp_dir.join("fakeroot.state")).unwrap();
        let mut env = context.environment(Phase::SrcInstall);
        env.insert("FEATURES".to_string(), "fakeroot".to_string());
        let unsafe_state = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);
        assert!(!unsafe_state.success);
        assert!(
            unsafe_state
                .message
                .as_deref()
                .is_some_and(|message| message.contains("private regular file")),
            "{:?}",
            unsafe_state.message
        );
    }
    assert!(!context.dirs.temp_dir.join("should-not-run").exists());
}

#[test]
fn process_control_terminates_and_force_kills_real_ebuild_groups() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();

    for force_kill in [false, true] {
        let body = if force_kill {
            r#"src_unpack() {
                trap '' TERM
                : > "${T}/ready"
                while :; do sleep 1; done
            }
"#
        } else {
            r#"src_unpack() {
                trap ': > "${T}/term-seen"; exit 143' TERM
                : > "${T}/ready"
                while :; do sleep 1; done
            }
"#
        };
        let (_dir, context) = ebuild_fixture(body, "8", &[]);
        let ready = context.dirs.temp_dir.join("ready");
        let term_seen = context.dirs.temp_dir.join("term-seen");
        let env = context.environment(Phase::SrcUnpack);
        let control = ProcessGroupControl::default();
        let worker_control = control.clone();
        let worker = thread::spawn(move || {
            EbuildSpawner::new()
                .with_process_control(worker_control)
                .run_phase(Phase::SrcUnpack, &env)
        });
        assert!(wait_until(Duration::from_secs(2), || ready.exists()));

        control.terminate().unwrap();
        if force_kill {
            thread::sleep(Duration::from_millis(100));
            assert!(!worker.is_finished());
            control.kill().unwrap();
        }
        assert!(wait_until(Duration::from_secs(2), || worker.is_finished()));
        let outcome = worker.join().unwrap();
        assert!(!outcome.success, "force_kill={force_kill}");
        assert_eq!(term_seen.exists(), !force_kill);
    }
}

/// Portage does not look the toolchain up before a phase: a CC that names
/// a missing program only fails the build where something runs it.
#[test]
fn compile_phase_runs_whatever_cc_names() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture("src_compile() { : > \"${T}/ran\"; }\n", "8", &[]);
    let mut env = context.environment(Phase::SrcCompile);
    env.insert("CC".to_string(), "/does/not/exist/diverge-cc".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(context.dirs.temp_dir.join("ran").exists());
}

#[test]
fn install_toolchain_is_validated_before_the_phase_runs() {
    use std::os::unix::fs::symlink;

    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) =
        ebuild_fixture("src_install() { : > \"${T}/should-not-run\"; }\n", "8", &[]);
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    symlink("/bin/bash", bin.join("bash")).unwrap();
    symlink("/usr/bin/make", bin.join("make")).unwrap();
    let mut env = context.environment(Phase::SrcInstall);
    env.insert("PATH".to_string(), bin.to_string_lossy().into_owned());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);

    assert!(!outcome.success);
    assert!(
        outcome
            .message
            .as_deref()
            .is_some_and(|message| message.contains("install") && message.contains("unavailable")),
        "{:?}",
        outcome.message
    );
    assert!(!context.dirs.temp_dir.join("should-not-run").exists());
}

#[test]
fn eapi_8_default_routes_all_source_phases() {
    use std::os::unix::fs::PermissionsExt;

    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"src_unpack() { default; : > "${T}/unpacked"; }
src_prepare() { default; : > "${T}/prepared"; }
src_configure() { default; }
src_compile() { default; }
src_test() { default; }
src_install() { default; }
"#,
        "8",
        &[],
    );
    let env = context.environment(Phase::SrcCompile);
    let source = std::path::Path::new(&env["S"]);
    std::fs::create_dir_all(source).unwrap();
    let configure = source.join("configure");
    std::fs::write(
        &configure,
        "#!/bin/sh\nprintf configured > \"$T/configured\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&configure, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(source.join("README"), "docs\n").unwrap();
    std::fs::write(
        source.join("Makefile"),
        "all:\n\tprintf compiled > \"$(T)/compiled\"\ncheck:\n\tprintf tested > \"$(T)/tested\"\ninstall:\n\tmkdir -p \"$(DESTDIR)/usr/share/pkg\"\n\tprintf installed > \"$(DESTDIR)/usr/share/pkg/installed\"\n",
    )
    .unwrap();
    let mut spawner = EbuildSpawner::new();

    for phase in [
        Phase::SrcUnpack,
        Phase::SrcPrepare,
        Phase::SrcConfigure,
        Phase::SrcCompile,
        Phase::SrcTest,
        Phase::SrcInstall,
    ] {
        let mut env = context.environment(phase);
        if phase == Phase::SrcTest {
            env.insert("FEATURES".to_string(), "test".to_string());
        }
        let outcome = spawner.run_phase(phase, &env);
        assert!(outcome.success, "{phase:?}: {:?}", outcome.message);
    }

    for marker in ["unpacked", "prepared", "configured", "compiled", "tested"] {
        assert!(context.dirs.temp_dir.join(marker).exists(), "{marker}");
    }
    assert!(
        context
            .dirs
            .image_dir
            .join("usr/share/pkg/installed")
            .exists()
    );
    assert!(
        context
            .dirs
            .image_dir
            .join("usr/share/doc/pkg-1/README")
            .exists()
    );
}

#[test]
fn spawner_creates_base_phase_directories_without_an_install_image() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture("src_unpack() { : > \"${T}/unpacked\"; }\n", "8", &[]);
    std::fs::remove_dir_all(&context.dirs.build_dir).unwrap();

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcUnpack, &context.environment(Phase::SrcUnpack));

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(context.dirs.work_dir.is_dir());
    assert!(!context.dirs.image_dir.exists());
    assert!(context.dirs.temp_dir.join("unpacked").is_file());
}

#[test]
fn build_dir_prep_defers_an_empty_image_to_the_real_install_phase() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture("src_install() { :; }\n", "8", &[]);
    std::fs::remove_dir_all(&context.dirs.build_dir).unwrap();

    context.dirs.create_without_image().unwrap();
    assert!(context.dirs.build_dir.is_dir());
    assert!(context.dirs.work_dir.is_dir());
    assert!(context.dirs.temp_dir.is_dir());
    assert!(!context.dirs.image_dir.exists());

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcInstall, &context.environment(Phase::SrcInstall));

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(context.dirs.image_dir.is_dir());
    assert!(context.dirs.image_dir.read_dir().unwrap().next().is_none());
}

#[test]
fn standalone_phase_availability_and_eapi_6_install_docs_match_portage() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();

    let (_dir, old) = ebuild_fixture("pkg_pretend() { : > \"${T}/pretended\"; }\n", "3", &[]);
    let old_outcome =
        EbuildSpawner::new().run_phase(Phase::PkgPretend, &old.environment(Phase::PkgPretend));
    assert!(!old_outcome.success, "{:?}", old_outcome.message);
    assert!(!old.dirs.temp_dir.join("pretended").exists());

    let (_dir, current) = ebuild_fixture("pkg_pretend() { : > \"${T}/pretended\"; }\n", "4", &[]);
    let current_outcome =
        EbuildSpawner::new().run_phase(Phase::PkgPretend, &current.environment(Phase::PkgPretend));
    assert!(current_outcome.success, "{:?}", current_outcome.message);
    assert!(current.dirs.temp_dir.join("pretended").exists());

    let (_dir, nofetch) = ebuild_fixture("", "8", &[]);
    let mut nofetch_env = nofetch.environment(Phase::PkgNofetch);
    nofetch_env.insert("A".to_string(), "source.tar.xz".to_string());
    let nofetch_outcome = EbuildSpawner::new().run_phase(Phase::PkgNofetch, &nofetch_env);
    assert!(nofetch_outcome.success, "{:?}", nofetch_outcome.message);
    let nofetch_log =
        std::fs::read_to_string(nofetch.dirs.temp_dir.join("logging/nofetch")).unwrap();
    assert!(nofetch_log.contains("source.tar.xz"), "{nofetch_log}");

    let (_dir, install) = ebuild_fixture(
        r#"DOCS=( README docs )
HTML_DOCS=( html )
"#,
        "6",
        &[],
    );
    let install_env = install.environment(Phase::SrcInstall);
    let source = std::path::Path::new(&install_env["S"]);
    std::fs::create_dir_all(source.join("docs")).unwrap();
    std::fs::create_dir_all(source.join("html/assets")).unwrap();
    std::fs::write(source.join("README"), "readme\n").unwrap();
    std::fs::write(source.join("docs/guide.txt"), "guide\n").unwrap();
    std::fs::write(source.join("html/assets/index.html"), "html\n").unwrap();

    let install_outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &install_env);
    assert!(install_outcome.success, "{:?}", install_outcome.message);
    for path in [
        "usr/share/doc/pkg-1/README",
        "usr/share/doc/pkg-1/docs/guide.txt",
        "usr/share/doc/pkg-1/html/html/assets/index.html",
    ] {
        assert!(install.dirs.image_dir.join(path).exists(), "{path}");
    }
}

#[test]
fn phase_and_install_qa_hooks_run_in_order() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture(
        r#"pre_src_install() { printf 'pre\n' >> "${T}/order"; }
src_install() { printf 'main\n' >> "${T}/order"; }
post_src_install() { printf 'post\n' >> "${T}/order"; }
"#,
        "8",
        &[],
    );
    let repo = dir.path().join("repo");
    let qa_dir = repo.join("metadata/install-qa-check.d");
    std::fs::create_dir_all(&qa_dir).unwrap();
    std::fs::write(
        qa_dir.join("10-order"),
        "printf 'qa\\n' >> \"${T}/order\"\n",
    )
    .unwrap();

    let outcome = EbuildSpawner::new()
        .with_eclass_locations([repo])
        .run_phase(Phase::SrcInstall, &context.environment(Phase::SrcInstall));

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("order")).unwrap(),
        "pre\nmain\npost\nqa\n"
    );
    assert!(context.dirs.build_dir.join(".instprepped").exists());
}

#[test]
fn nonfatal_die_recovers_but_subshell_die_terminates_the_phase() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();

    let (_dir, recoverable) = ebuild_fixture(
        r#"recoverable() { die -n "expected nonfatal failure"; }
src_compile() {
    nonfatal recoverable || :
    : > "${T}/continued"
}
"#,
        "8",
        &[],
    );
    let recovered = EbuildSpawner::new().run_phase(
        Phase::SrcCompile,
        &recoverable.environment(Phase::SrcCompile),
    );
    assert!(recovered.success, "{:?}", recovered.message);
    assert!(recoverable.dirs.temp_dir.join("continued").exists());

    let (_dir, fatal) = ebuild_fixture(
        r#"death_hook() { printf 'death\n' >> "${PORTAGE_BUILDDIR}/death-hooks"; }
EBUILD_DEATH_HOOKS=death_hook
src_compile() {
    ( die "fatal from subshell" ) || :
    : > "${T}/continued"
}
"#,
        "8",
        &[],
    );
    let failed =
        EbuildSpawner::new().run_phase(Phase::SrcCompile, &fatal.environment(Phase::SrcCompile));
    assert!(!failed.success, "subshell die was ignored");
    assert!(!fatal.dirs.temp_dir.join("continued").exists());
    assert_eq!(
        std::fs::read_to_string(fatal.dirs.build_dir.join("death-hooks")).unwrap(),
        "death\n"
    );
}

#[test]
fn build_log_failure_summary_and_feature_failure_policy_are_routed() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();

    let (dir, failed) = ebuild_fixture(
        r#"src_compile() {
    printf 'stdout-marker\n'
    printf 'stderr-marker\n' >&2
    exit 23
}
"#,
        "8",
        &[],
    );
    let build_log = dir.path().join("logs/build.log");
    let mut failed_env = failed.environment(Phase::SrcCompile);
    failed_env.insert(
        "PORTAGE_LOG_FILE".to_string(),
        build_log.to_string_lossy().into_owned(),
    );
    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &failed_env);
    assert!(!outcome.success);
    let summary = outcome.message.unwrap();
    assert!(summary.contains("cat/pkg-1"), "{summary}");
    assert!(summary.contains("compile phase"), "{summary}");
    assert!(
        summary.contains(&build_log.to_string_lossy().into_owned()),
        "{summary}"
    );
    let routed = std::fs::read_to_string(&build_log).unwrap();
    assert!(routed.contains("stdout-marker"), "{routed}");
    assert!(routed.contains("stderr-marker"), "{routed}");

    let (_dir, skipped) =
        ebuild_fixture("src_test() { : > \"${T}/tested-by-ebuild\"; }\n", "8", &[]);
    let skipped_outcome =
        EbuildSpawner::new().run_phase(Phase::SrcTest, &skipped.environment(Phase::SrcTest));
    assert!(skipped_outcome.success, "{:?}", skipped_outcome.message);
    assert!(!skipped.dirs.temp_dir.join("tested-by-ebuild").exists());

    let (_dir, restricted) =
        ebuild_fixture("src_test() { : > \"${T}/tested-by-ebuild\"; }\n", "8", &[]);
    let mut restricted_env = restricted.environment(Phase::SrcTest);
    restricted_env.insert("FEATURES".to_string(), "test".to_string());
    restricted_env.insert("PORTAGE_RESTRICT".to_string(), "test".to_string());
    let restricted_outcome = EbuildSpawner::new().run_phase(Phase::SrcTest, &restricted_env);
    assert!(
        restricted_outcome.success,
        "{:?}",
        restricted_outcome.message
    );
    assert!(!restricted.dirs.temp_dir.join("tested-by-ebuild").exists());

    let (_dir, continued) = ebuild_fixture("src_test() { return 7; }\n", "8", &[]);
    let mut continued_env = continued.environment(Phase::SrcTest);
    continued_env.insert(
        "FEATURES".to_string(),
        "test test-fail-continue".to_string(),
    );
    let continued_outcome = EbuildSpawner::new().run_phase(Phase::SrcTest, &continued_env);
    assert!(continued_outcome.success, "{:?}", continued_outcome.message);
    assert!(continued.dirs.build_dir.join(".tested").exists());

    let (_dir, clean) = ebuild_fixture(
        r#"src_compile() {
    : > "${WORKDIR}/work-marker"
    : > "${D}/image-marker"
    die "work is broken"
}
"#,
        "8",
        &[],
    );
    let mut clean_env = clean.environment(Phase::SrcCompile);
    clean_env.insert("FEATURES".to_string(), "fail-clean".to_string());
    let clean_outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &clean_env);
    assert!(!clean_outcome.success);
    assert!(!clean.dirs.work_dir.exists());
    assert!(!clean.dirs.image_dir.exists());
    let preserved = std::fs::read_to_string(clean.dirs.build_dir.join("build.log")).unwrap();
    // Portage ignores a phase function's return status, so only die fails
    // the phase; its report ('ERROR: ... failed (compile phase):') follows
    // phase-functions.sh's __dyn_compile opening line in the log.
    assert!(preserved.contains("compile phase"), "{preserved}");
    assert!(preserved.contains(">>> Compiling source in"), "{preserved}");
    assert!(
        preserved.contains("failed (compile phase):\n *   work is broken\n"),
        "{preserved}"
    );
}

#[test]
fn install_postprocessing_compresses_docs_and_splits_debug() {
    if !["gzip", "strip", "objcopy"]
        .into_iter()
        .all(|tool| Command::new(tool).arg("--version").output().is_ok())
    {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"src_install() {
    mkdir -p "${D}/usr/bin" "${D}/usr/share/doc/${PF}"
    cp /bin/true "${D}/usr/bin/tool"
    printf '%0256d\n' 0 > "${D}/usr/share/doc/${PF}/large.txt"
}
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::SrcInstall);
    env.insert(
        "FEATURES".to_string(),
        "splitdebug compressdebug".to_string(),
    );
    env.insert("PORTAGE_COMPRESS".to_string(), "gzip".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(
        context
            .dirs
            .image_dir
            .join("usr/share/doc/pkg-1/large.txt.gz")
            .exists()
    );
    assert!(
        context
            .dirs
            .image_dir
            .join("usr/lib/debug/usr/bin/tool.debug")
            .exists()
    );

    let (_dir, debug_build) = ebuild_fixture(
        r#"src_install() {
    mkdir -p "${D}/usr/bin"
    cp /bin/true "${D}/usr/bin/tool"
}
"#,
        "8",
        &[],
    );
    let mut debug_env = debug_build.environment(Phase::SrcInstall);
    debug_env.insert(
        "FEATURES".to_string(),
        "nostrip splitdebug compressdebug".to_string(),
    );
    let debug_outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &debug_env);
    assert!(debug_outcome.success, "{:?}", debug_outcome.message);
    assert!(
        !debug_build
            .dirs
            .image_dir
            .join("usr/lib/debug/usr/bin/tool.debug")
            .exists()
    );
    assert!(
        debug_build
            .dirs
            .build_dir
            .join("build-info/DEBUGBUILD")
            .exists()
    );
}

/// inherit (ebuild.sh:283-390) backs up and unsets the metadata set so far,
/// collects what each eclass sets into E_* (PROPERTIES and RESTRICT only
/// from EAPI 8, ___eapi_has_accumulated_PROPERTIES/RESTRICT, eapi.sh:21-22),
/// restores the backup, and exports INHERITED with a space before each
/// eclass, once per eclass; an eclass inherited twice is sourced twice.
/// After the ebuild is sourced the E_* values are appended (:716-729), which
/// defines every one of the variables, and :732-733 leaves E_IDEPEND set.
#[test]
fn inherit_collects_eclass_metadata_like_ebuild_sh() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    for (eapi, restrict) in [("8", "strip test"), ("7", "test")] {
        let (dir, context) = ebuild_fixture(
            "IUSE=\"doc\"\nRESTRICT=\"strip\"\ninherit outer inner\nS=${WORKDIR}\n",
            eapi,
            &[],
        );
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("eclass")).unwrap();
        std::fs::write(
            repo.join("eclass/outer.eclass"),
            "inherit inner\nIUSE=\"o1\"\nRESTRICT=\"test\"\nPROPERTIES=\"live\"\nIDEPEND=\"app-misc/x\"\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("eclass/inner.eclass"),
            "IUSE=\"+i1\"\nRDEPEND=\"app-misc/y\"\nREQUIRED_USE=\"i1\"\n",
        )
        .unwrap();

        let setup = EbuildSpawner::new()
            .with_eclass_locations([&repo])
            .run_phase(Phase::PkgSetup, &context.environment(Phase::PkgSetup));

        assert!(setup.success, "{:?}", setup.message);
        let saved = std::fs::read_to_string(context.dirs.temp_dir.join("environment")).unwrap();
        for defined in [
            "declare -x INHERITED=\" inner outer\"\n",
            "declare IUSE=\"doc +i1 o1 +i1\"\n",
            "declare RDEPEND=\"app-misc/y app-misc/y\"\n",
            "declare REQUIRED_USE=\"i1 i1\"\n",
            "declare DEPEND=\"\"\n",
            "declare BDEPEND=\"\"\n",
            "declare PDEPEND=\"\"\n",
            "declare IDEPEND=\"app-misc/x\"\n",
            "declare -- E_IDEPEND=\"app-misc/x\"\n",
        ] {
            assert!(
                saved.contains(defined),
                "EAPI {eapi}: missing {defined:?} in {saved}"
            );
        }
        assert!(!saved.contains("E_IUSE="), "{saved}");

        // Outside depend, PROPERTIES and RESTRICT become PORTAGE_PROPERTIES
        // and PORTAGE_RESTRICT (ebuild.sh:735-738); depend keeps the
        // collected values.
        let depend = EbuildSpawner::new()
            .with_eclass_locations([&repo])
            .run_phase(Phase::Depend, &context.environment(Phase::Depend));
        assert!(depend.success, "{:?}", depend.message);
        let build_info = context.dirs.build_dir.join("build-info");
        let read = |name: &str| std::fs::read_to_string(build_info.join(name)).unwrap();
        assert_eq!(read("RESTRICT"), format!("{restrict}\n"), "EAPI {eapi}");
        assert_eq!(read("PROPERTIES"), "live\n", "EAPI {eapi}");
        assert_eq!(read("IUSE"), "doc +i1 o1 +i1\n", "EAPI {eapi}");
        assert_eq!(read("INHERITED"), "inner outer\n", "EAPI {eapi}");
    }
}

#[test]
fn unprivileged_chown_failure_is_warned_and_ignored() {
    if current_ids().0 == 0 {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"src_unpack() {
    : > owned
    chown 0:0 owned
    : > "${T}/continued"
}
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::SrcUnpack);
    env.insert("FEATURES".to_string(), "unprivileged".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(context.dirs.temp_dir.join("continued").exists());
    let log = std::fs::read_to_string(context.dirs.temp_dir.join("src_unpack.log")).unwrap();
    assert!(
        log.contains("chown failure ignored with unprivileged user"),
        "{log}"
    );
}

#[test]
fn standalone_internal_phases_preserve_portage_stage_boundaries() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture(
        r#"A="source.tar"
RDEPEND="dev-libs/runtime"
pkg_nofetch() { : > "${T}/nofetch-ran"; }
"#,
        "8",
        &[],
    );
    let distdir = dir.path().join("distfiles");
    std::fs::create_dir(&distdir).unwrap();
    std::fs::write(distdir.join("source.tar"), b"source").unwrap();

    let depend = EbuildSpawner::new().run_phase(Phase::Depend, &context.environment(Phase::Depend));
    assert!(depend.success, "{:?}", depend.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.build_dir.join("build-info/RDEPEND")).unwrap(),
        "dev-libs/runtime\n"
    );

    let mut fetch_env = context.environment(Phase::Fetch);
    fetch_env.insert(
        "DISTDIR".to_string(),
        distdir.to_string_lossy().into_owned(),
    );
    let fetched = EbuildSpawner::new().run_phase(Phase::Fetch, &fetch_env);
    assert!(fetched.success, "{:?}", fetched.message);
    std::fs::remove_file(distdir.join("source.tar")).unwrap();
    let missing = EbuildSpawner::new().run_phase(Phase::Fetch, &fetch_env);
    assert!(!missing.success);
    assert!(context.dirs.temp_dir.join("nofetch-ran").is_file());

    std::fs::create_dir_all(context.dirs.image_dir.join("usr/share/doc/pkg-1")).unwrap();
    std::fs::write(
        context.dirs.image_dir.join("usr/share/doc/pkg-1/README"),
        b"short",
    )
    .unwrap();
    let mut stage_env = context.environment(Phase::InstPrep);
    stage_env.insert("FEATURES".to_string(), "nostrip".to_string());
    let instprep = EbuildSpawner::new().run_phase(Phase::InstPrep, &stage_env);
    assert!(instprep.success, "{:?}", instprep.message);
    assert!(context.dirs.build_dir.join(".instprepped").is_file());

    let mut package_env = context.environment(Phase::Package);
    package_env.insert("FEATURES".to_string(), "nostrip".to_string());
    let package = EbuildSpawner::new().run_phase(Phase::Package, &package_env);
    assert!(package.success, "{:?}", package.message);
    assert!(context.dirs.build_dir.join(".packaged").is_file());

    std::fs::remove_file(&context.ebuild).unwrap();
    let clean = EbuildSpawner::new().run_phase(Phase::Clean, &context.environment(Phase::Clean));
    assert!(clean.success, "{:?}", clean.message);
    assert!(!context.dirs.image_dir.exists());
    assert!(!context.dirs.work_dir.exists());
    assert!(!context.dirs.temp_dir.exists());
    assert!(!context.dirs.build_dir.join(".packaged").exists());

    let (_kept_dir, kept) = ebuild_fixture("", "8", &[]);
    std::fs::write(kept.dirs.build_dir.join(".packaged"), b"").unwrap();
    let mut kept_env = kept.environment(Phase::Clean);
    kept_env.insert("FEATURES".to_string(), "keepwork keeptemp".to_string());
    let kept_clean = EbuildSpawner::new().run_phase(Phase::Clean, &kept_env);
    assert!(kept_clean.success, "{:?}", kept_clean.message);
    assert!(!kept.dirs.image_dir.exists());
    assert!(kept.dirs.work_dir.exists());
    assert!(kept.dirs.temp_dir.exists());
    assert!(kept.dirs.build_dir.join(".packaged").exists());
}

#[test]
fn build_logs_are_filtered_and_gzip_compressed() {
    use std::os::unix::fs::PermissionsExt;

    if Command::new("gzip").arg("--version").output().is_err() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture("src_compile() { printf 'keep\\ndrop\\n'; }\n", "8", &[]);
    let filter = dir.path().join("filter-log");
    std::fs::write(
        &filter,
        "#!/bin/sh\nwhile IFS= read -r line; do [ \"$line\" = drop ] || printf '%s\\n' \"$line\"; done\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&filter).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&filter, permissions).unwrap();
    let log = dir.path().join("logs/build.log");
    let mut env = context.environment(Phase::SrcCompile);
    env.insert("FEATURES".to_string(), "compress-build-logs".to_string());
    env.insert(
        "PORTAGE_LOG_FILTER_FILE_CMD".to_string(),
        filter.to_string_lossy().into_owned(),
    );
    env.insert(
        "PORTAGE_LOG_FILE".to_string(),
        log.to_string_lossy().into_owned(),
    );
    // PORTAGE_QUIET (--quiet) silences __vecho, so the phase's own opening
    // and closing lines stay out of the log; the next test covers them.
    env.insert("PORTAGE_QUIET".to_string(), "1".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(!log.exists());
    let compressed = log.with_extension("log.gz");
    let output = Command::new("gzip")
        .args(["-cd", "--"])
        .arg(&compressed)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "keep\n");
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("src_compile.log")).unwrap(),
        "keep\ndrop\n"
    );
}

// phase-functions.sh's __dyn_compile opens and closes the phase with __vecho
// lines, which the log filter and the compressed build log receive too.
#[test]
fn filtered_build_log_keeps_the_phase_banners() {
    use std::os::unix::fs::PermissionsExt;

    if Command::new("gzip").arg("--version").output().is_err() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture("src_compile() { printf 'keep\\ndrop\\n'; }\n", "8", &[]);
    let filter = dir.path().join("filter-log");
    std::fs::write(
        &filter,
        "#!/bin/sh\nwhile IFS= read -r line; do [ \"$line\" = drop ] || printf '%s\\n' \"$line\"; done\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&filter).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&filter, permissions).unwrap();
    let log = dir.path().join("logs/build.log");
    let mut env = context.environment(Phase::SrcCompile);
    env.insert("FEATURES".to_string(), "compress-build-logs".to_string());
    env.insert(
        "PORTAGE_LOG_FILTER_FILE_CMD".to_string(),
        filter.to_string_lossy().into_owned(),
    );
    env.insert(
        "PORTAGE_LOG_FILE".to_string(),
        log.to_string_lossy().into_owned(),
    );

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    let output = Command::new("gzip")
        .args(["-cd", "--"])
        .arg(log.with_extension("log.gz"))
        .output()
        .unwrap();
    assert!(output.status.success());
    let work = context.dirs.work_dir.display();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(">>> Compiling source in {work} ...\nkeep\n>>> Source compiled.\n")
    );
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("src_compile.log")).unwrap(),
        format!(">>> Compiling source in {work} ...\nkeep\ndrop\n>>> Source compiled.\n")
    );
}

/// `context`'s phase environment with what config.setcpv adds for a build:
/// the slot and the repository. No PORTAGE_LOG_FILE: the executor picks it
/// as doebuild's _prepare_workdir does (`${T}/build.log` without
/// PORT_LOGDIR).
fn build_environment(
    context: &PhaseContext,
    phase: Phase,
) -> std::collections::BTreeMap<String, String> {
    let mut env = context.environment(phase);
    env.insert("SLOT".to_string(), "3/1".to_string());
    env.insert("PORTAGE_REPO_NAME".to_string(), "overlay".to_string());
    env.insert(
        "FEATURES".to_string(),
        "nostrip unrelated keepwork keeptemp".to_string(),
    );
    env
}

fn temp_build_log(context: &PhaseContext) -> std::path::PathBuf {
    context.dirs.temp_dir.join("build.log")
}

/// The build log with what locates the legacy's own installation masked as
/// the oracle masks it: ebuild.sh's line numbers and the working directory.
fn mask_install_location(log: &str) -> String {
    log.lines()
        .map(|line| {
            if line.starts_with(" * Working directory: '") {
                " * Working directory: '?'".to_string()
            } else if let Some((head, tail)) = line.split_once("ebuild.sh, line ")
                && let Some((digits, rest)) = tail.split_once(':')
                && !digits.is_empty()
                && digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                format!("{head}ebuild.sh, line ?:{rest}")
            } else {
                line.to_string()
            }
        })
        .map(|line| line + "\n")
        .collect()
}

// EbuildPhase._start writes the setup header into the build log (Package
// with the full SLOT, Repository, the sorted USE and the enabled FEATURES of
// _features_display in that tuple's order); isolated-functions.sh's die then
// reports with the call stack after __qa_call, the snippet of the calling
// line, the support request and where the log and ${T}/die.env (no saved
// environment before the setup phase completes) are.
#[test]
fn setup_die_writes_the_header_and_the_full_die_report_to_the_build_log() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        "pkg_setup() {\n\tdie \"setup is broken\"\n}\n",
        "8",
        &["zeta", "alpha"],
    );
    let env = build_environment(&context, Phase::PkgSetup);

    let outcome = EbuildSpawner::new().run_phase(Phase::PkgSetup, &env);

    assert!(!outcome.success);
    let temp = context.dirs.temp_dir.display();
    let work = context.dirs.work_dir.display();
    let program = diverge::cli::program_name();
    let log = std::fs::read_to_string(temp_build_log(&context)).unwrap();
    assert_eq!(
        mask_install_location(&log),
        format!(
            " * Package:    cat/pkg-1:3/1
 * Repository: overlay
 * USE:        alpha zeta
 * FEATURES:   keeptemp keepwork nostrip
 * ERROR: cat/pkg-1::overlay failed (setup phase):
 *   setup is broken
 *\x20
 * Call stack:
 *      ebuild.sh, line ?:  Called pkg_setup
 *   pkg-1.ebuild, line   3:  Called die
 * The specific snippet of code:
 *   \tdie \"setup is broken\"
 *\x20
 * If you need support, post the output of `{program} --info '=cat/pkg-1::overlay'`,
 * the complete build log and the output of `{program} -pqv '=cat/pkg-1::overlay'`.
 * The complete build log is located at '{temp}/build.log'.
 * The ebuild environment file is located at '{temp}/die.env'.
 * Working directory: '?'
 * S: '{work}/pkg-1'
"
        )
    );
}

// phase-functions.sh's __ebuild_main saves the environment after a phase
// through __filter_readonly_variables, so it can be sourced again (no
// readonly or shell-special variables), and die names ${T}/environment.
#[test]
fn phase_environment_is_saved_sourceable_and_named_by_a_later_die() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        "src_compile() {\n\tKEPT_VALUE=compiled\n}\nsrc_install() {\n\tdie \"install is broken\"\n}\n",
        "8",
        &[],
    );
    let compiled = EbuildSpawner::new().run_phase(
        Phase::SrcCompile,
        &build_environment(&context, Phase::SrcCompile),
    );
    assert!(compiled.success, "{:?}", compiled.message);
    let saved = context.dirs.temp_dir.join("environment");
    let text = std::fs::read_to_string(&saved).unwrap();
    assert!(text.contains("KEPT_VALUE=compiled") || text.contains("KEPT_VALUE=\"compiled\""));
    assert!(!text.contains("EUID="), "{text}");
    assert!(!context.dirs.temp_dir.join(".environment.raw").exists());
    let sourced = Command::new("bash")
        .args([
            "--norc",
            "-c",
            "set -e; source \"$1\"; printf '%s' \"${KEPT_VALUE}\"",
            "-",
        ])
        .arg(&saved)
        .output()
        .unwrap();
    assert!(
        sourced.status.success(),
        "{}",
        String::from_utf8_lossy(&sourced.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&sourced.stdout), "compiled");

    let installed = EbuildSpawner::new().run_phase(
        Phase::SrcInstall,
        &build_environment(&context, Phase::SrcInstall),
    );
    assert!(!installed.success);
    let log = std::fs::read_to_string(temp_build_log(&context)).unwrap();
    assert!(
        log.contains(&format!(
            " * The ebuild environment file is located at '{}'.\n",
            saved.display()
        )),
        "{log}"
    );
}

// phase-helpers.sh's unpack announces each archive with the directory it
// unpacks into, between __dyn_unpack's opening and closing lines.
#[test]
fn unpack_announces_each_archive_in_the_phase_output() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (dir, context) = ebuild_fixture("", "8", &[]);
    let distdir = dir.path().join("distfiles");
    let sources = dir.path().join("archive-inputs");
    std::fs::create_dir_all(sources.join("payload")).unwrap();
    std::fs::create_dir_all(&distdir).unwrap();
    std::fs::write(sources.join("payload/marker"), "payload\n").unwrap();
    create_tar(&distdir.join("payload.tar"), &sources, "-cf", "payload");
    let mut env = context.environment(Phase::SrcUnpack);
    env.insert(
        "DISTDIR".to_string(),
        distdir.to_string_lossy().into_owned(),
    );
    env.insert("A".to_string(), "payload.tar".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcUnpack, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    let work = context.dirs.work_dir.display();
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("src_unpack.log")).unwrap(),
        format!(
            ">>> Unpacking source...\n>>> Unpacking 'payload.tar' to {work}\n>>> Source unpacked in {work}\n"
        )
    );
}

/// config.environ exports no CC, CXX, LD or MAKE of its own: the phase sees
/// the configuration's toolchain variables (AR here) and nothing else, and
/// toolchain-funcs.eclass picks ${CHOST}-gcc and the like itself.
#[test]
fn compile_phase_sees_only_the_configured_toolchain() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"src_compile() {
    printf '%s\n' "${CC-unset}|${CXX-unset}|${AR-unset}|${LD-unset}|${MAKE-unset}" > "${T}/tools"
}
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::SrcCompile);
    env.insert("CHOST".to_string(), "cross".to_string());
    env.insert("AR".to_string(), "custom-ar".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcCompile, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("tools")).unwrap(),
        "unset|unset|custom-ar|unset|unset\n"
    );
}

#[test]
fn ecompress_repairs_man_symlinks_and_builtin_qa_runs_without_scanelf() {
    use std::os::unix::fs::PermissionsExt;

    if Command::new("gzip").arg("--version").output().is_err() {
        return;
    }
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"src_install() {
    mkdir -p "${D}/usr/share/man/man1" "${D}/usr/share/info" "${D}/usr/man"
    mkdir -p "${D}/var/cache/pkg" "${D}/var/empty"
    printf '%0256d\n' 0 > "${D}/usr/share/man/man1/tool.1"
    ln -s tool.1 "${D}/usr/share/man/man1/alias.1"
    printf 'generated\n' > "${D}/usr/share/info/dir"
    printf 'runtime\n' > "${D}/var/cache/pkg/data"
    printf 'unsafe\n' > "${D}/world-writable"
    chmod 0666 "${D}/world-writable"
}
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::SrcInstall);
    env.insert("FEATURES".to_string(), "nostrip".to_string());
    env.insert("PORTAGE_COMPRESS".to_string(), "gzip".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);

    assert!(outcome.success, "{:?}", outcome.message);
    let man = context.dirs.image_dir.join("usr/share/man/man1");
    assert!(man.join("tool.1.gz").is_file());
    assert_eq!(
        std::fs::read_link(man.join("alias.1.gz")).unwrap(),
        std::path::Path::new("tool.1.gz")
    );
    assert!(!man.join("alias.1").exists());
    assert!(!context.dirs.image_dir.join("usr/share/info/dir").exists());
    assert!(!context.dirs.image_dir.join("var/empty").exists());
    assert_eq!(
        std::fs::metadata(context.dirs.image_dir.join("world-writable"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o666
    );
    let log = std::fs::read_to_string(context.dirs.temp_dir.join("src_install.log")).unwrap();
    for notice in [
        "deprecated directories",
        "created at runtime",
        "world writable",
    ] {
        assert!(log.contains(notice), "missing {notice:?} in {log}");
    }
}

#[test]
fn builtin_qa_rejects_world_writable_setid_files() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        r#"src_install() {
    : > "${D}/unsafe"
    chmod 4777 "${D}/unsafe"
}
"#,
        "8",
        &[],
    );
    let mut env = context.environment(Phase::SrcInstall);
    env.insert("FEATURES".to_string(), "nostrip".to_string());

    let outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);

    assert!(!outcome.success);
    let log = std::fs::read_to_string(context.dirs.temp_dir.join("src_install.log")).unwrap();
    assert!(log.contains("setid and world writable"), "{log}");
}

/// bin/install-qa-check.d/05prefix (install_qa_check_prefix): with an EPREFIX,
/// files in ${D} outside ${ED} (and ${ED}${EPREFIX} double-prefix files) abort
/// the install; files under ${ED} pass; EAPIs without prefix variables run it
/// with `EPREFIX= ED=${D}` (misc-functions.sh:79-81), so it returns at once.
#[test]
fn builtin_qa_rejects_files_outside_the_prefix() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let run = |eapi: &str, body: &str| {
        let (dir, mut context) = ebuild_fixture(body, eapi, &[]);
        context.eprefix = "/prefix".to_string();
        let mut env = context.environment(Phase::SrcInstall);
        env.insert("FEATURES".to_string(), "nostrip".to_string());
        let outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);
        let mut log = std::fs::read_to_string(context.dirs.temp_dir.join("src_install.log"))
            .unwrap_or_default();
        if let Some(phase) =
            diverge::executor::ebuild_sh::failed_post_phase(&context.dirs.build_dir)
        {
            log.push_str(&format!("post phase failed: {phase}\n"));
        }
        (dir, outcome.success, log)
    };
    let outside = r#"src_install() {
    mkdir -p "${D}/usr/share/c"
    echo c > "${D}/usr/share/c/f"
}
"#;

    let (_dir, success, log) = run("7", outside);
    assert!(!success, "{log}");
    assert!(
        log.contains(
            " * QA Notice: the following files are outside of the prefix:\n * /usr\n * /usr/share\n * /usr/share/c\n * /usr/share/c/f\n"
        ),
        "{log}"
    );
    // die inside the check reports misc-functions.sh's frames
    // (misc-functions.sh:757 runs install_qa_check, :129 sources the check)
    // and the check's own line, without a phase (EBUILD_PHASE is unset).
    assert!(
        log.contains(
            " * ERROR: cat/pkg-1:: failed:\n *   Aborting due to QA concerns: there are files installed outside the prefix\n * \n * Call stack:\n *   misc-functions.sh, line 757:  Called install_qa_check\n *   misc-functions.sh, line 129:  Called source 'install_symlink_html_docs'\n *            05prefix, line 114:  Called install_qa_check_prefix\n *            05prefix, line  29:  Called die\n * The specific snippet of code:\n *   \t\t\tdie \"Aborting due to QA concerns: there are files installed outside the prefix\"\n"
        ),
        "{log}"
    );
    assert!(log.ends_with("post phase failed: install\n"), "{log}");

    let (_dir, success, log) = run(
        "7",
        r#"src_install() {
    mkdir -p "${ED}/usr/share/c"
    echo c > "${ED}/usr/share/c/f"
}
"#,
    );
    assert!(success, "{log}");
    assert!(!log.contains("QA Notice"), "{log}");
    assert!(!log.contains("post phase failed"), "{log}");

    let (_dir, success, log) = run(
        "7",
        r#"src_install() {
    mkdir -p "${ED}${EPREFIX}/usr"
}
"#,
    );
    assert!(!success, "{log}");
    assert!(
        log.contains("Aborting due to QA concerns: double prefix files installed"),
        "{log}"
    );

    let (_dir, success, log) = run("2", outside);
    assert!(success, "{log}");
    assert!(!log.contains("outside of the prefix"), "{log}");
}

/// __dyn_install (phase-functions.sh:640-648): without ${S}, EAPI 4+ enters
/// ${WORKDIR} only when nothing is unpacked and no src phase up to install is
/// defined (DEFINED_PHASES, __has_phase_defined_up_to :428-436); an ebuild
/// that defines src_install dies, and EAPI 0-3 always falls back
/// (___eapi_has_S_WORKDIR_fallback). __ebuild_main enters PORTAGE_BUILDDIR
/// first (:1118-1119), which die reports as the working directory.
#[test]
fn missing_source_directory_follows_the_s_workdir_rules() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    for (eapi, defined, succeeds) in [
        ("8", "install", false),
        ("8", "-", true),
        ("3", "install", true),
    ] {
        let (_dir, context) =
            ebuild_fixture("src_install() { pwd > \"${T}/install-dir\"; }\n", eapi, &[]);
        let mut env = context.environment(Phase::SrcInstall);
        env.insert("DEFINED_PHASES".to_string(), defined.to_string());

        let outcome = EbuildSpawner::new().run_phase(Phase::SrcInstall, &env);

        assert_eq!(
            outcome.success, succeeds,
            "EAPI {eapi} {defined}: {:?}",
            outcome.message
        );
        let log =
            std::fs::read_to_string(context.dirs.temp_dir.join("build.log")).unwrap_or_default();
        if succeeds {
            assert_eq!(
                std::fs::read_to_string(context.dirs.temp_dir.join("install-dir"))
                    .unwrap()
                    .trim(),
                context.dirs.work_dir.display().to_string()
            );
        } else {
            assert!(log.contains("doesn't exist"), "{log}");
            assert!(
                log.contains(&format!(
                    "Working directory: '{}'",
                    context.dirs.build_dir.display()
                )),
                "{log}"
            );
        }
    }
}

/// EbuildExecuter._can_skip_source_phases (EbuildExecuter.py:32-65): with no
/// A, no defined unpack..test phase, no PATCHES (.src_patches, written by
/// __ebuild_main after pkg_setup, phase-functions.sh:1185-1190) and neither
/// FEATURES=noauto nor PROPERTIES=live, the source phases do not run; any of
/// those runs them.
#[test]
fn source_phases_are_skipped_only_without_anything_to_do() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let marker = ": > \"${T}/prepared\"";
    for (body, defined, features, patches, runs) in [
        ("", "-", "", false, false),
        (
            "SRC_URI=\"https://example.org/a.tar\"\n",
            "-",
            "",
            false,
            true,
        ),
        ("PROPERTIES=\"live\"\n", "-", "", false, true),
        ("", "-", "noauto", false, true),
        ("", "-", "", true, true),
        ("", "compile", "", false, true),
    ] {
        let (_dir, context) = ebuild_fixture(
            &format!("{body}eapply() {{ :; }}\npre_src_prepare() {{ {marker}; }}\n"),
            "8",
            &[],
        );
        if patches {
            std::fs::write(context.dirs.build_dir.join(".src_patches"), "").unwrap();
        }
        std::fs::create_dir_all(context.dirs.work_dir.join("pkg-1")).unwrap();
        let mut env = context.environment(Phase::SrcPrepare);
        env.insert("DEFINED_PHASES".to_string(), defined.to_string());
        env.insert("FEATURES".to_string(), features.to_string());
        // doebuild passes A in (doebuild.py:604-624); the session computes it
        // from SRC_URI (SessionPhaseEnvironment::configure).
        if body.contains("SRC_URI") {
            env.insert("A".to_string(), "a.tar".to_string());
        }
        // PROPERTIES reaches the phases as the package's PORTAGE_PROPERTIES
        // (config._lazy_vars, config.py:1694; ebuild.sh:735-738).
        if body.contains("PROPERTIES") {
            env.insert("PORTAGE_PROPERTIES".to_string(), "live".to_string());
        }

        let outcome = EbuildSpawner::new().run_phase(Phase::SrcPrepare, &env);

        assert!(outcome.success, "{body:?}: {:?}", outcome.message);
        assert_eq!(
            context.dirs.temp_dir.join("prepared").exists(),
            runs,
            "{body:?} defined={defined} features={features} patches={patches}"
        );
    }
}

// ebuild.sh:577-592 and 627-629: after setup, a phase starts from the saved
// ${T}/environment instead of sourcing the ebuild again (unless the ebuild
// changed, .ebuild_changed, or FEATURES=noauto), so a die in it names a line
// of "environment" and quotes the declare -f text. The saved environment
// leaves out the library's own functions and default/default_*
// (save-ebuild-env.sh:175-260), so the frame that calls the phase stays in
// ebuild.sh.
#[test]
fn later_phases_run_from_the_saved_environment() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture(
        "src_compile() {\n\tdie \"compile is broken\"\n}\n",
        "8",
        &[],
    );
    let setup = EbuildSpawner::new().run_phase(
        Phase::PkgSetup,
        &build_environment(&context, Phase::PkgSetup),
    );
    assert!(setup.success, "{:?}", setup.message);
    let saved = std::fs::read_to_string(context.dirs.temp_dir.join("environment")).unwrap();
    assert!(saved.contains("src_compile ()"), "{saved}");
    for library in [
        "__qa_call ()",
        "die ()",
        "default ()",
        "default_src_compile ()",
    ] {
        assert!(!saved.contains(library), "{library} in {saved}");
    }
    // The ebuild changes after setup; the compile phase still runs the
    // saved src_compile.
    std::fs::write(
        &context.ebuild,
        "EAPI=8\nsrc_compile() {\n\t: > \"${T}/changed\"\n}\n",
    )
    .unwrap();

    let compiled = EbuildSpawner::new().run_phase(
        Phase::SrcCompile,
        &build_environment(&context, Phase::SrcCompile),
    );

    assert!(!compiled.success);
    assert!(!context.dirs.temp_dir.join("changed").exists());
    let log = std::fs::read_to_string(temp_build_log(&context)).unwrap();
    let stack = log
        .lines()
        .skip_while(|line| *line != " * Call stack:")
        .take(5)
        .collect::<Vec<_>>();
    assert!(
        stack[1].contains("ebuild.sh, line ") && stack[1].ends_with("Called src_compile"),
        "{log}"
    );
    assert!(
        stack[2].contains("environment, line ") && stack[2].ends_with("Called die"),
        "{log}"
    );
    assert_eq!(stack[4], " *       die \"compile is broken\"", "{log}");

    // With .ebuild_changed the ebuild is sourced again.
    std::fs::write(context.dirs.build_dir.join(".ebuild_changed"), "").unwrap();
    let rerun = EbuildSpawner::new().run_phase(
        Phase::SrcCompile,
        &build_environment(&context, Phase::SrcCompile),
    );
    assert!(rerun.success, "{:?}", rerun.message);
    assert!(context.dirs.temp_dir.join("changed").exists());
}

// EbuildPhase._async_start (EbuildPhase.py:164-174): a phase that really
// runs (no .<phase>ed file) drops its stale ${T}/logging/<phase> messages
// first, so an earlier failed attempt's messages are not reported again.
#[test]
fn a_phase_that_runs_drops_its_stale_elog_messages() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let (_dir, context) = ebuild_fixture("src_compile() { :; }\n", "8", &[]);
    let logging = context.dirs.temp_dir.join("logging");
    std::fs::create_dir_all(&logging).unwrap();
    std::fs::write(logging.join("compile"), "ERROR: stale\n").unwrap();

    let outcome = EbuildSpawner::new().run_phase(
        Phase::SrcCompile,
        &build_environment(&context, Phase::SrcCompile),
    );

    assert!(outcome.success, "{:?}", outcome.message);
    assert!(!logging.join("compile").exists());
}
