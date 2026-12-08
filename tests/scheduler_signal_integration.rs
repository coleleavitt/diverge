#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{fs, thread};

use diverge::executor::spawn::{ProcessGroupControl, SpawnCommand, SpawnProcess};
use diverge::executor::{
    BuildDirs,
    CancellationReason,
    PackagePlan,
    Phase,
    PhaseContext,
    PhaseOutcome,
    PhaseSpawner,
    RunMode,
    ScheduleStop,
    ScheduledTask,
    Scheduler,
};
use diverge::runtime::block_on;

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;
const SIG_ERR: usize = usize::MAX;
const HELPER_MODE: &str = "DIVERGE_SCHEDULER_SIGNAL_HELPER";
const HELPER_DIR: &str = "DIVERGE_SCHEDULER_SIGNAL_DIR";

static PRIOR_SIGINT: AtomicUsize = AtomicUsize::new(0);
static PRIOR_SIGTERM: AtomicUsize = AtomicUsize::new(0);

struct Plan;

impl PackagePlan for Plan {
    fn phase_context(&self, cpv: &str) -> PhaseContext {
        PhaseContext {
            ebuild: PathBuf::from("/repo/pkg.ebuild"),
            cpv: cpv.to_string(),
            eapi: "8".to_string(),
            root: PathBuf::from("/test-root"),
            eprefix: String::new(),
            eprefix: String::new(),
            dirs: BuildDirs::new("/build/pkg", "/repo"),
            use_flags: Vec::new(),
        }
    }
}

struct WaitingSpawner {
    process: SpawnProcess,
    /// Written by the worker once its INT/TERM trap is set.
    armed: PathBuf,
    /// Tells the parent to signal: written here, inside a scheduler run, so
    /// the scheduler's handlers are installed before the signal arrives.
    ready: PathBuf,
    exit_status: PathBuf,
}

impl PhaseSpawner for WaitingSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        wait_until_exists(&self.armed);
        fs::write(&self.ready, b"").expect("write ready marker");
        let status = block_on(self.process.wait()).expect("wait for package worker");
        let rendered = match (status.code(), status.signal()) {
            (Some(code), _) => format!("code:{code}"),
            (_, Some(signal)) => format!("signal:{signal}"),
            _ => "unknown".to_string(),
        };
        fs::write(&self.exit_status, rendered).expect("record package worker status");
        PhaseOutcome {
            phase,
            success: status.success(),
            message: None,
        }
    }
}

#[test]
fn cooperative_worker_gets_term_and_scheduler_restores_handlers() {
    run_parent("cooperative", &[SIGTERM]);
}

#[test]
fn uncooperative_worker_gets_term_then_bounded_kill() {
    run_parent("uncooperative", &[SIGTERM]);
}

#[test]
fn repeated_scheduler_runs_restore_handlers_without_leaking_state() {
    run_parent("repeated", &[SIGINT, SIGTERM]);
}

#[test]
fn pending_cancellation_is_applied_when_the_process_group_registers() {
    let control = ProcessGroupControl::default();
    control.terminate().expect("record pending termination");
    let mut command = Command::new("/bin/sleep");
    command.arg("30");
    let mut process = control
        .spawn_command(command)
        .expect("spawn controlled worker");

    assert_eq!(
        block_on(process.wait()).expect("wait for worker").signal(),
        Some(SIGTERM)
    );
}

#[test]
fn controlled_commands_capture_output_and_release_the_slot() {
    let control = ProcessGroupControl::default();
    for expected in ["first", "second"] {
        let mut command = Command::new("/bin/printf");
        command.arg(expected).stdout(Stdio::piped());
        let output = block_on(
            control
                .spawn_command(command)
                .expect("spawn controlled output worker")
                .wait_with_output(),
        )
        .expect("collect controlled output");
        assert!(output.status.success());
        assert_eq!(output.stdout, expected.as_bytes());
    }
}

#[test]
fn scheduler_signal_helper() {
    let Ok(mode) = std::env::var(HELPER_MODE) else {
        return;
    };
    let directory = PathBuf::from(std::env::var_os(HELPER_DIR).expect("helper directory"));
    let previous_sigint = install_handler(SIGINT, prior_handler);
    let previous_sigterm = install_handler(SIGTERM, prior_handler);

    let modes: &[&str] = if mode == "repeated" {
        &["cooperative", "cooperative"]
    } else {
        &[mode.as_str()]
    };
    for (round, worker_mode) in modes.iter().enumerate() {
        let expected_signal = if mode == "repeated" && round == 0 {
            SIGINT
        } else {
            SIGTERM
        };
        run_scheduler_round(&directory, round, worker_mode, expected_signal);
        assert_prior_handlers_restored();
        fs::write(directory.join(format!("done-{round}")), b"")
            .expect("write round completion marker");
    }

    restore_handler(SIGTERM, previous_sigterm);
    restore_handler(SIGINT, previous_sigint);
}

fn run_scheduler_round(directory: &Path, round: usize, mode: &str, signal: i32) {
    let ready = directory.join(format!("ready-{round}"));
    let armed = directory.join(format!("armed-{round}"));
    let term_seen = directory.join(format!("term-{round}"));
    let worker_pid = directory.join(format!("worker-{round}.pid"));
    let exit_status = directory.join(format!("exit-{round}"));
    let script = if mode == "cooperative" {
        r#"trap 'printf term > "$2"; exit 0' INT TERM
printf '%s\n' "$$" > "$3"
: > "$1"
while :; do sleep 1; done
"#
    } else {
        r#"trap 'printf term > "$2"' INT TERM
printf '%s\n' "$$" > "$3"
: > "$1"
while :; do sleep 1; done
"#
    };
    let process_control = ProcessGroupControl::default();
    let process = SpawnCommand::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("diverge-signal-worker")
        .arg(&armed)
        .arg(&term_seen)
        .arg(&worker_pid)
        .spawn_controlled(&process_control)
        .expect("spawn package worker");
    let mut process = Some(process);
    let mut factory = move |_cpv: &str, _cancellation| {
        ScheduledTask::new(Box::new(WaitingSpawner {
            process: process.take().expect("one scheduled package"),
            armed: armed.clone(),
            ready: ready.clone(),
            exit_status: exit_status.clone(),
        }))
        .with_process_control(process_control.clone())
    };
    let timeout = if mode == "uncooperative" {
        Duration::from_millis(120)
    } else {
        Duration::from_millis(500)
    };
    let mut scheduler = Scheduler::with_cancellable_jobs(RunMode::BuildOnly, 1, &mut factory)
        .with_wakeup_interval(Duration::from_millis(10))
        .with_shutdown_timeout(timeout);
    let result = scheduler.run(&["app-misc/signal-worker-1".to_string()], &Plan);

    assert_eq!(
        result.stop_reason,
        Some(ScheduleStop::Cancelled(CancellationReason::Signal(signal)))
    );
    assert_eq!(result.remaining, ["app-misc/signal-worker-1"]);
    assert!(term_seen.exists(), "worker did not observe graceful signal");
    let status = wait_for_file(&directory.join(format!("exit-{round}")));
    if mode == "uncooperative" {
        assert_eq!(status, format!("signal:{SIGKILL}"));
    } else {
        assert_eq!(status, "code:0");
    }
}

fn run_parent(mode: &str, signals: &[i32]) {
    let directory = tempfile::tempdir().expect("signal test directory");
    let mut child = Command::new(std::env::current_exe().expect("current test executable"))
        .args([
            "--exact",
            "scheduler_signal_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HELPER_MODE, mode)
        .env(HELPER_DIR, directory.path())
        .spawn()
        .expect("spawn isolated signal test helper");

    for (round, signal) in signals.iter().copied().enumerate() {
        wait_until_exists(&directory.path().join(format!("ready-{round}")));
        send_signal(child.id(), signal).expect("signal scheduler helper");
        wait_until_exists(&directory.path().join(format!("done-{round}")));
    }

    let status = wait_child(&mut child, Duration::from_secs(30));
    if status.is_none() {
        let _ = send_signal(child.id(), SIGKILL);
    }
    // A helper that failed or hung left its workers' groups running.
    if !status.is_some_and(|status| status.success()) {
        cleanup_worker_groups(directory.path(), signals.len());
    }
    assert!(
        status.is_some_and(|status| status.success()),
        "helper failed: {status:?}"
    );

    for round in 0..signals.len() {
        let pid: u32 = fs::read_to_string(directory.path().join(format!("worker-{round}.pid")))
            .expect("read worker pid")
            .trim()
            .parse()
            .expect("parse worker pid");
        assert!(
            !process_exists(pid),
            "package worker {pid} survived cancellation"
        );
    }
}

fn assert_prior_handlers_restored() {
    let before_int = PRIOR_SIGINT.load(Ordering::Acquire);
    let before_term = PRIOR_SIGTERM.load(Ordering::Acquire);
    // raise(3), not kill(getpid()): the runtime's threads could take a
    // process-directed signal after this check; raise runs the handler on
    // this thread before it returns.
    raise_signal(SIGINT);
    raise_signal(SIGTERM);
    assert_eq!(PRIOR_SIGINT.load(Ordering::Acquire), before_int + 1);
    assert_eq!(PRIOR_SIGTERM.load(Ordering::Acquire), before_term + 1);
}

extern "C" fn prior_handler(signal: i32) {
    match signal {
        SIGINT => {
            PRIOR_SIGINT.fetch_add(1, Ordering::Relaxed);
        }
        SIGTERM => {
            PRIOR_SIGTERM.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    }
}

fn install_handler(signal: i32, handler: extern "C" fn(i32)) -> usize {
    let previous = set_signal_handler(signal, handler as *const () as usize);
    assert_ne!(previous, SIG_ERR, "install prior signal handler");
    previous
}

fn restore_handler(signal: i32, handler: usize) {
    assert_ne!(
        set_signal_handler(signal, handler),
        SIG_ERR,
        "restore original signal handler"
    );
}

fn set_signal_handler(signal: i32, handler: usize) -> usize {
    unsafe extern "C" {
        #[link_name = "signal"]
        fn libc_signal(signal: i32, handler: usize) -> usize;
    }
    // SAFETY: the handler uses the C ABI and only lock-free atomics.
    unsafe { libc_signal(signal, handler) }
}

fn raise_signal(signal: i32) {
    unsafe extern "C" {
        #[link_name = "raise"]
        fn libc_raise(signal: i32) -> i32;
    }
    // SAFETY: a valid signal number; the installed handler is async-signal-safe.
    assert_eq!(unsafe { libc_raise(signal) }, 0, "raise signal {signal}");
}

fn send_signal(pid: u32, signal: i32) -> std::io::Result<()> {
    let pid = i32::try_from(pid)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "pid exceeds i32"))?;
    unsafe extern "C" {
        #[link_name = "kill"]
        fn libc_kill(pid: i32, signal: i32) -> i32;
    }
    // SAFETY: pid was range-checked and the tests use valid Unix signals.
    if unsafe { libc_kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn process_exists(pid: u32) -> bool {
    send_signal(pid, 0).is_ok()
}

fn wait_until_exists(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_file(path: &Path) -> String {
    wait_until_exists(path);
    fs::read_to_string(path).expect("read status file")
}

fn wait_child(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("poll helper") {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn cleanup_worker_groups(directory: &Path, rounds: usize) {
    for round in 0..rounds {
        let Ok(pid) = fs::read_to_string(directory.join(format!("worker-{round}.pid"))) else {
            continue;
        };
        let Ok(pid) = pid.trim().parse::<i32>() else {
            continue;
        };
        unsafe extern "C" {
            #[link_name = "kill"]
            fn libc_kill(pid: i32, signal: i32) -> i32;
        }
        // SAFETY: parsed positive worker pid; negative targets its process group.
        let _ = unsafe { libc_kill(-pid, SIGKILL) };
    }
}
