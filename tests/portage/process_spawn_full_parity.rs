//! Fixed-argv process behavior ported from Portage's process tests.
//!
//! References:
//! - `research/portage/lib/portage/tests/process/test_ForkProcess.py`
//! - `research/portage/lib/portage/tests/process/test_PipeLogger.py`
//! - `research/portage/lib/portage/tests/process/test_PopenProcess.py`
//! - `research/portage/lib/portage/tests/process/test_PopenProcessBlockingIO.py`
//! - `research/portage/lib/portage/tests/process/test_poll.py`
//! - `research/portage/lib/portage/tests/process/test_spawn_fail_e2big.py`
//! - `research/portage/lib/portage/tests/process/test_spawn_returnproc.py`
//! - `research/portage/lib/portage/tests/process/test_spawn_warn_large_env.py`
//! - `research/portage/lib/portage/tests/process/test_unshare_net.py`

#![cfg(unix)]

use std::fs::{self, File};
use std::io::{self, Cursor, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::Duration;

use diverge::executor::spawn::{LARGE_ENVIRONMENT_BYTES, SpawnCommand, pipe_log};
use diverge::runtime::block_on;

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    let mut permissions = fs::metadata(path).expect("script metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("make script executable");
}

#[test]
fn fixed_argv_is_not_reparsed_by_a_shell() {
    let output = block_on(
        SpawnCommand::new("/usr/bin/printf")
            .args(["%s\n", "one; echo injected", "$(echo expanded)"])
            .env_clear()
            .output(),
    )
    .expect("spawn printf");

    assert_eq!(output.status.return_code(), Some(0));
    assert_eq!(output.stdout, b"one; echo injected\n$(echo expanded)\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn wait_is_repeatable_and_poll_observes_the_cached_status() {
    let mut process = SpawnCommand::new("/bin/true")
        .env_clear()
        .spawn()
        .expect("spawn true");

    let first = block_on(process.wait()).expect("first wait");
    assert_eq!(first.return_code(), Some(0));
    assert_eq!(block_on(process.wait()).expect("second wait"), first);
    assert_eq!(process.poll().expect("poll after wait"), Some(first));
}

#[test]
fn terminate_reports_sigterm_as_a_negative_return_code() {
    let mut process = SpawnCommand::new("/bin/sleep")
        .arg("60")
        .env_clear()
        .spawn()
        .expect("spawn sleep");

    assert_eq!(process.poll().expect("initial poll"), None);
    process.terminate().expect("send SIGTERM");
    let status = block_on(process.wait()).expect("wait after SIGTERM");
    assert_eq!(status.signal(), Some(15));
    assert_eq!(status.return_code(), Some(-15));
}

#[test]
fn captured_blocking_pipes_are_drained_without_truncation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("input");
    let script = dir.path().join("copy-both");
    let expected = vec![b'x'; 256 * 1024 + 1];
    fs::write(&input, &expected).expect("write input");
    write_executable(&script, "#!/bin/sh\n/bin/cat \"$1\"\n/bin/cat \"$1\" >&2\n");

    let output = block_on(
        SpawnCommand::new("/bin/sh")
            .arg(&script)
            .arg(&input)
            .env_clear()
            .output(),
    )
    .expect("capture output");

    assert_eq!(output.status.return_code(), Some(0));
    assert_eq!(output.stdout, expected);
    assert_eq!(output.stderr, expected);
}

#[test]
fn missing_program_is_a_spawn_error() {
    let err = SpawnCommand::new("/definitely/not/a/diverge-test-program")
        .env_clear()
        .spawn()
        .expect_err("missing program must fail");

    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert!(err.environment_stats().is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn e2big_reports_the_largest_environment_variable() {
    let name = "VERY_LARGE_ENV_VAR";
    let value = "X".repeat(128 * 1024);
    let err = SpawnCommand::new("/bin/true")
        .env_clear()
        .env(name, &value)
        .spawn()
        .expect_err("one kernel-limit-sized environment entry must fail");

    assert_eq!(err.kind(), ErrorKind::ArgumentListTooLong);
    let stats = err.environment_stats().expect("E2BIG diagnostics");
    assert_eq!(stats.largest_name.as_deref(), Some(name.as_ref()));
    assert_eq!(stats.largest_size, name.len() + value.len() + 2);
    let message = err.to_string();
    assert!(message.contains("E2BIG"), "{message}");
    assert!(message.contains("VERY_LARGE_ENV_VAR"), "{message}");
}

#[cfg(target_os = "linux")]
#[test]
fn large_environment_warning_does_not_prevent_a_successful_spawn() {
    let name = "LARGE_ENV_VAR";
    let value = "X".repeat(LARGE_ENVIRONMENT_BYTES);
    let output = block_on(
        SpawnCommand::new("/bin/true")
            .env_clear()
            .env(name, &value)
            .warn_on_large_env(true)
            .output(),
    )
    .expect("large but valid environment should spawn");

    assert_eq!(output.status.return_code(), Some(0));
    let stats = output
        .large_environment_warning
        .expect("large environment warning");
    assert!(stats.size > LARGE_ENVIRONMENT_BYTES);
    assert_eq!(stats.largest_name.as_deref(), Some(name.as_ref()));
    assert_eq!(stats.largest_size, name.len() + value.len() + 2);
}

#[test]
fn owned_command_can_cross_a_worker_boundary() {
    let command = SpawnCommand::new("/usr/bin/printf")
        .args(["%s", "worker output"])
        .env_clear();
    let output = std::thread::spawn(move || block_on(command.output()))
        .join()
        .expect("worker did not panic")
        .expect("worker spawn");

    assert_eq!(output.stdout, b"worker output");
}

#[derive(Default)]
struct PartialWouldBlockWriter {
    bytes: Vec<u8>,
    blocked_once: bool,
}

impl Write for PartialWouldBlockWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.blocked_once {
            self.blocked_once = true;
            return Err(io::Error::from(ErrorKind::WouldBlock));
        }
        let written = bytes.len().min(3);
        self.bytes.extend_from_slice(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn pipe_logger_retries_eagain_and_partial_writes_without_loss() {
    let expected = vec![b'a'; 2usize.pow(17) + 1];
    let mut logfile = Vec::new();
    let mut mirror = PartialWouldBlockWriter::default();

    let stats = pipe_log(Cursor::new(&expected), &mut logfile, &mut mirror)
        .expect("copy through partial nonblocking writer");

    assert_eq!(logfile, expected);
    assert_eq!(mirror.bytes, expected);
    assert_eq!(stats.bytes, expected.len());
    assert_eq!(stats.would_block_retries, 1);
    assert!(stats.partial_writes > 0);
}

#[test]
fn pipe_logger_waits_for_a_real_nonblocking_sink_to_drain() {
    let expected = vec![b'b'; 4 * 1024 * 1024];
    let (mut reader, mut writer) = UnixStream::pair().expect("socket pair");
    writer.set_nonblocking(true).expect("nonblocking writer");
    let input = expected.clone();

    let logger = thread::spawn(move || {
        let mut logfile = Vec::new();
        let stats =
            pipe_log(Cursor::new(input), &mut logfile, &mut writer).expect("pipe logger completes");
        (stats, logfile)
    });
    thread::sleep(Duration::from_millis(20));

    let mut mirrored = Vec::new();
    reader.read_to_end(&mut mirrored).expect("drain mirror");
    let (stats, logfile) = logger.join().expect("logger did not panic");
    assert_eq!(logfile, expected);
    assert_eq!(mirrored, expected);
    assert!(stats.would_block_retries > 0);
}

#[test]
fn fixed_command_tees_combined_output_to_a_logfile() {
    let dir = tempfile::tempdir().expect("tempdir");
    let logfile = dir.path().join("build.log");
    let mut log = File::create(&logfile).expect("create logfile");

    let (output, stats) = block_on(
        SpawnCommand::new("/bin/sh")
            .args(["-c", "printf 'hello '; printf 'world' >&2"])
            .env_clear()
            .output_tee(&mut log),
    )
    .expect("spawn with logfile tee");
    drop(log);

    assert_eq!(output.status.return_code(), Some(0));
    assert_eq!(output.stdout, b"hello world");
    assert!(output.stderr.is_empty());
    assert_eq!(fs::read(logfile).expect("read logfile"), output.stdout);
    assert_eq!(stats.bytes, output.stdout.len());
}

#[cfg(target_os = "linux")]
#[test]
fn network_isolation_succeeds_or_fails_before_exec() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("isolated-command");
    let marker = dir.path().join("executed");
    write_executable(&script, "#!/bin/sh\nprintf ran > \"$1\"\n");

    match block_on(
        SpawnCommand::new(&script)
            .arg(&marker)
            .env_clear()
            .unshare_net(true)
            .output(),
    ) {
        Ok(output) => {
            assert_eq!(output.status.return_code(), Some(0));
            assert_eq!(fs::read(&marker).expect("isolated command ran"), b"ran");
        }
        Err(error) => {
            assert!(error.network_isolation_requested());
            assert!(!marker.exists(), "failed isolation must fail before exec");
        }
    }
}
