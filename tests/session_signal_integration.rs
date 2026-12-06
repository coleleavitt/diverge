#![cfg(unix)]

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

#[test]
fn production_session_forwards_signals_for_serial_and_parallel_jobs() {
    for (jobs, signal) in [(1, 2), (2, 15)] {
        let root = tempfile::tempdir().unwrap();
        signal_fixture(root.path());
        let mut child = Command::new(env!("CARGO_BIN_EXE_diverge"))
            .args([
                format!("--jobs={jobs}"),
                "--load-average=1000".to_string(),
                "=app-misc/signal-1".to_string(),
            ])
            .env("PORTAGE_CONFIGROOT", root.path())
            .env("ROOT", root.path())
            .env("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        wait_for_file(
            &mut child,
            &root.path().join("session-signal-ready"),
            Duration::from_secs(5),
        );
        assert_eq!(send_signal(child.id(), signal), 0);
        wait_for_exit(&mut child, Duration::from_secs(8));
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(!output.status.success(), "jobs={jobs}: {stdout}");
        assert!(stdout.contains("merge cancelled"), "jobs={jobs}: {stdout}");
        assert!(root.path().join("session-signal-terminated").is_file());
        assert!(!root.path().join("var/db/pkg/app-misc/signal-1").exists());
        assert_eq!(
            fs::read_to_string(root.path().join("var/cache/diverge/resume-list")).unwrap(),
            "app-misc/signal-1\n"
        );
    }
}

fn signal_fixture(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/signal/signal-1.ebuild"),
        r#"EAPI=8
SLOT=0
KEYWORDS=amd64
src_unpack() { :; }
src_prepare() { eapply_user; }
src_configure() { :; }
src_compile() {
    trap 'printf terminated > "${ROOT}/session-signal-terminated"; exit 0' INT TERM
    printf '%s\n' "$$" > "${ROOT}/session-signal-worker"
    : > "${ROOT}/session-signal-ready"
    while :; do sleep 1; done
}
"#,
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/signal-1"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );
}

fn wait_for_file(child: &mut Child, path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.is_file() {
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "session exited before {} was created: {status}",
                path.display()
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    panic!("timed out waiting for {}", path.display());
}

fn wait_for_exit(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    panic!("session did not exit after signal");
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn send_signal(pid: u32, signal: i32) -> i32 {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }

    // SAFETY: the child PID is live and the signal is SIGINT or SIGTERM.
    unsafe { kill(pid as i32, signal) }
}
