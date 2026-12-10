//! Jobserver and cancellation scheduler policy tests.
//!
//! Reference: `research/portage/lib/_emerge/Scheduler.py`
//! (`_acquire_job_token`, `_release_job_token`, and `_terminate_tasks`).

use std::collections::BTreeMap;
use std::io::{Read, Write, pipe};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use diverge::executor::{
    BuildDirs,
    CancellationReason,
    Jobserver,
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

struct Plan;

impl PackagePlan for Plan {
    fn phase_context(&self, cpv: &str) -> PhaseContext {
        PhaseContext {
            ebuild: PathBuf::from(format!("/repo/{cpv}.ebuild")),
            cpv: cpv.to_string(),
            eapi: "7".to_string(),
            root: PathBuf::from("/test-root"),
            eprefix: String::new(),
            dirs: BuildDirs::new(format!("/build/{cpv}"), "/repo"),
            use_flags: Vec::new(),
        }
    }
}

#[derive(Default)]
struct CancellationState {
    started: usize,
    cancel_calls: usize,
    finished: usize,
    released: bool,
}

struct UncooperativeSpawner(Arc<CancellationGate>);

impl PhaseSpawner for UncooperativeSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        if phase == Phase::PkgSetup {
            let mut state = self.0.state.lock().unwrap();
            state.started += 1;
            self.0.changed.notify_all();
            state = self
                .0
                .changed
                .wait_timeout_while(state, Duration::from_secs(2), |state| !state.released)
                .unwrap()
                .0;
            state.finished += 1;
            self.0.changed.notify_all();
        }
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

#[derive(Default)]
struct CancellationGate {
    state: Mutex<CancellationState>,
    changed: Condvar,
}

struct CancellationSpawner(Arc<CancellationGate>);

impl PhaseSpawner for CancellationSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        if phase == Phase::PkgSetup {
            let mut state = self.0.state.lock().unwrap();
            state.started += 1;
            self.0.changed.notify_all();
            while !state.released {
                state = self.0.changed.wait(state).unwrap();
            }
        }
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

#[derive(Default)]
struct GateState {
    started: usize,
    released: bool,
}

#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

struct GatedSpawner(Arc<Gate>);

impl PhaseSpawner for GatedSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        if phase == Phase::PkgSetup {
            let mut state = self.0.state.lock().unwrap();
            state.started += 1;
            self.0.changed.notify_all();
            while !state.released {
                state = self.0.changed.wait(state).unwrap();
            }
        }
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn inherited_jobserver_token_controls_launches_and_is_returned() {
    let (mut token_reader, mut token_writer) = pipe().unwrap();
    let makeflags = format!(
        "-j --jobserver-auth={},{}",
        token_reader.as_raw_fd(),
        token_writer.as_raw_fd()
    );
    let gate = Arc::new(Gate::default());
    let worker_gate = Arc::clone(&gate);

    let result = std::thread::scope(|scope| {
        let run = scope.spawn(move || {
            let mut jobserver = Jobserver::from_makeflags(&makeflags).unwrap().unwrap();
            let mut factory = move |_cpv: &str| -> Box<dyn PhaseSpawner + Send> {
                Box::new(GatedSpawner(Arc::clone(&worker_gate)))
            };
            let mut scheduler = Scheduler::with_jobs(RunMode::BuildOnly, 2, &mut factory)
                .with_jobserver(&mut jobserver)
                .with_wakeup_interval(Duration::from_millis(10));
            scheduler.run(
                &["dev-libs/A-1".to_string(), "dev-libs/B-1".to_string()],
                &Plan,
            )
        });

        let state = gate.state.lock().unwrap();
        let (state, first) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.started < 1)
            .unwrap();
        assert!(!first.timed_out(), "implicit jobserver slot did not launch");
        let (state, early_second) = gate
            .changed
            .wait_timeout_while(state, Duration::from_millis(50), |state| state.started == 1)
            .unwrap();
        assert!(early_second.timed_out(), "job launched without a token");
        drop(state);

        token_writer.write_all(b"T").unwrap();
        let state = gate.state.lock().unwrap();
        let (mut state, second) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.started < 2)
            .unwrap();
        assert!(
            !second.timed_out(),
            "written jobserver token did not wake scheduler"
        );
        state.released = true;
        gate.changed.notify_all();
        drop(state);

        run.join().unwrap()
    });

    assert!(result.is_complete(), "{result:?}");
    let mut returned = [0];
    token_reader.read_exact(&mut returned).unwrap();
    assert_eq!(returned, *b"T");
}

#[test]
fn cancellation_stops_launches_and_preserves_resume_order() {
    let gate = Arc::new(CancellationGate::default());
    let worker_gate = Arc::clone(&gate);
    let (token_sender, token_receiver) = mpsc::channel();
    let packages = ["dev-libs/A-1", "dev-libs/B-1", "dev-libs/C-1"].map(str::to_string);
    let expected_remaining = packages.clone();

    let result = std::thread::scope(|scope| {
        let run = scope.spawn(move || {
            let factory_gate = Arc::clone(&worker_gate);
            let mut factory = move |_cpv: &str, _token| {
                let cancel_gate = Arc::clone(&factory_gate);
                ScheduledTask::new(Box::new(CancellationSpawner(Arc::clone(&factory_gate))))
                    .with_cancel(move || {
                        let mut state = cancel_gate.state.lock().unwrap();
                        state.cancel_calls += 1;
                        state.released = true;
                        cancel_gate.changed.notify_all();
                    })
            };
            let mut scheduler =
                Scheduler::with_cancellable_jobs(RunMode::BuildOnly, 2, &mut factory)
                    .with_wakeup_interval(Duration::from_millis(10));
            token_sender.send(scheduler.cancellation_token()).unwrap();
            scheduler.run(&packages, &Plan)
        });

        let cancellation = token_receiver.recv().unwrap();
        let state = gate.state.lock().unwrap();
        let (state, started) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.started < 2)
            .unwrap();
        assert!(!started.timed_out(), "parallel jobs did not start");
        drop(state);
        assert!(cancellation.cancel());

        run.join().unwrap()
    });

    assert_eq!(
        result.stop_reason,
        Some(ScheduleStop::Cancelled(CancellationReason::Requested))
    );
    assert_eq!(result.remaining, expected_remaining);
    assert_eq!(gate.state.lock().unwrap().started, 2);
    assert_eq!(gate.state.lock().unwrap().cancel_calls, 2);
}

#[test]
fn cancellation_bounds_shutdown_of_uncooperative_tasks() {
    let gate = Arc::new(CancellationGate::default());
    let worker_gate = Arc::clone(&gate);
    let (token_sender, token_receiver) = mpsc::channel();

    let (result, elapsed) = std::thread::scope(|scope| {
        let run = scope.spawn(move || {
            let factory_gate = Arc::clone(&worker_gate);
            let mut factory = move |_cpv: &str, _token| {
                let cancel_gate = Arc::clone(&factory_gate);
                ScheduledTask::new(Box::new(UncooperativeSpawner(Arc::clone(&factory_gate))))
                    .with_cancel(move || {
                        cancel_gate.state.lock().unwrap().cancel_calls += 1;
                    })
            };
            let mut scheduler =
                Scheduler::with_cancellable_jobs(RunMode::BuildOnly, 1, &mut factory)
                    .with_wakeup_interval(Duration::from_millis(5))
                    .with_shutdown_timeout(Duration::from_millis(40));
            token_sender.send(scheduler.cancellation_token()).unwrap();
            scheduler.run(
                &["dev-libs/A-1".to_string(), "dev-libs/B-1".to_string()],
                &Plan,
            )
        });

        let cancellation = token_receiver.recv().unwrap();
        let state = gate.state.lock().unwrap();
        let (state, started) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.started < 1)
            .unwrap();
        assert!(!started.timed_out(), "package job did not start");
        drop(state);
        let started_at = Instant::now();
        cancellation.cancel();
        let result = run.join().unwrap();
        (result, started_at.elapsed())
    });

    assert!(
        elapsed < Duration::from_millis(500),
        "shutdown took {elapsed:?}"
    );
    assert_eq!(
        result.stop_reason,
        Some(ScheduleStop::Cancelled(CancellationReason::Requested))
    );
    assert!(result.records.is_empty());
    assert_eq!(result.remaining, ["dev-libs/A-1", "dev-libs/B-1"]);
    assert_eq!(gate.state.lock().unwrap().cancel_calls, 1);

    let mut state = gate.state.lock().unwrap();
    state.released = true;
    gate.changed.notify_all();
    let (state, finished) = gate
        .changed
        .wait_timeout_while(state, Duration::from_secs(1), |state| state.finished < 1)
        .unwrap();
    assert!(
        !finished.timed_out(),
        "detached task did not finish after release"
    );
    drop(state);
}

#[test]
fn load_average_rechecks_on_timed_wakeup_without_spinning() {
    let gate = Arc::new(Gate::default());
    let worker_gate = Arc::clone(&gate);
    let load_high = Arc::new(AtomicBool::new(true));
    let load_calls = Arc::new(AtomicUsize::new(0));
    let reader_high = Arc::clone(&load_high);
    let reader_calls = Arc::clone(&load_calls);

    let result = std::thread::scope(|scope| {
        let run = scope.spawn(move || {
            let mut factory = move |_cpv: &str| -> Box<dyn PhaseSpawner + Send> {
                Box::new(GatedSpawner(Arc::clone(&worker_gate)))
            };
            let mut load_average = move || {
                reader_calls.fetch_add(1, Ordering::Relaxed);
                if reader_high.load(Ordering::Acquire) {
                    4.0
                } else {
                    0.0
                }
            };
            let mut scheduler = Scheduler::with_jobs(RunMode::BuildOnly, 2, &mut factory)
                .with_load_average(2.0, &mut load_average)
                .with_wakeup_interval(Duration::from_millis(20));
            scheduler.run(
                &["dev-libs/A-1".to_string(), "dev-libs/B-1".to_string()],
                &Plan,
            )
        });

        let state = gate.state.lock().unwrap();
        let (state, first) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.started < 1)
            .unwrap();
        assert!(!first.timed_out(), "first package did not start");
        drop(state);
        std::thread::sleep(Duration::from_millis(85));
        let calls_while_blocked = load_calls.load(Ordering::Relaxed);
        assert!(calls_while_blocked >= 2, "load was not rechecked");
        assert!(
            calls_while_blocked <= 8,
            "load reader busy-spun {calls_while_blocked} times"
        );

        load_high.store(false, Ordering::Release);
        let state = gate.state.lock().unwrap();
        let (mut state, second) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(1), |state| state.started < 2)
            .unwrap();
        assert!(
            !second.timed_out(),
            "load drop did not wake another package job"
        );
        state.released = true;
        gate.changed.notify_all();
        drop(state);

        run.join().unwrap()
    });

    assert!(result.is_complete(), "{result:?}");
}

#[test]
fn signal_cancellation_stops_before_launch_and_records_signal() {
    let created = Arc::new(AtomicUsize::new(0));
    let factory_created = Arc::clone(&created);
    let mut factory = move |_cpv: &str| -> Box<dyn PhaseSpawner + Send> {
        factory_created.fetch_add(1, Ordering::Relaxed);
        Box::new(GatedSpawner(Arc::new(Gate::default())))
    };
    let mut scheduler = Scheduler::with_jobs(RunMode::BuildOnly, 2, &mut factory);
    assert!(scheduler.cancellation_token().cancel_for_signal(15));

    let result = scheduler.run(
        &["dev-libs/A-1".to_string(), "dev-libs/B-1".to_string()],
        &Plan,
    );

    assert_eq!(
        result.stop_reason,
        Some(ScheduleStop::Cancelled(CancellationReason::Signal(15)))
    );
    assert_eq!(result.remaining, ["dev-libs/A-1", "dev-libs/B-1"]);
    assert!(result.records.is_empty());
    assert_eq!(created.load(Ordering::Relaxed), 0);
}
