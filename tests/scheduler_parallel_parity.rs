//! Parallel scheduler policy tests.
//!
//! Reference: `research/portage/lib/_emerge/Scheduler.py` (`_choose_pkg`,
//! `_can_add_job`, and `_schedule_tasks_imp`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use diverge::executor::{
    BuildDirs,
    PackagePlan,
    Phase,
    PhaseContext,
    PhaseOutcome,
    PhaseSpawner,
    RunMode,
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

struct DependencyPlan(BTreeMap<String, Vec<String>>);

impl PackagePlan for DependencyPlan {
    fn phase_context(&self, cpv: &str) -> PhaseContext {
        Plan.phase_context(cpv)
    }

    fn dependencies(&self, cpv: &str) -> &[String] {
        self.0.get(cpv).map_or(&[], Vec::as_slice)
    }
}

struct SuccessfulSpawner;

impl PhaseSpawner for SuccessfulSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

struct CompileFailureSpawner;

impl PhaseSpawner for CompileFailureSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        let success = phase != Phase::SrcCompile;
        PhaseOutcome {
            exit_code: None,
            phase,
            success,
            message: (!success).then(|| "compile failed".to_string()),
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

#[derive(Default)]
struct CompletionState {
    b_finished: bool,
    order: Vec<String>,
}

#[derive(Default)]
struct CompletionProbe {
    state: Mutex<CompletionState>,
    changed: Condvar,
}

struct OrderedSpawner(Arc<CompletionProbe>);

impl PhaseSpawner for OrderedSpawner {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        let pf = env.get("PF").unwrap();
        if pf == "A-1" && phase == Phase::PkgSetup {
            let state = self.0.state.lock().unwrap();
            let (_state, waited) = self
                .0
                .changed
                .wait_timeout_while(state, Duration::from_secs(5), |state| !state.b_finished)
                .unwrap();
            if waited.timed_out() {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some("B did not finish concurrently".to_string()),
                };
            }
        }
        if phase == Phase::SrcInstall {
            let mut state = self.0.state.lock().unwrap();
            state.order.push(pf.clone());
            if pf == "B-1" {
                state.b_finished = true;
                self.0.changed.notify_all();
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

#[test]
fn jobs_bound_parallel_package_execution() {
    let gate = Arc::new(Gate::default());
    let worker_gate = Arc::clone(&gate);
    let packages = ["dev-libs/A-1", "dev-libs/B-1", "dev-libs/C-1"].map(str::to_string);

    let result = std::thread::scope(|scope| {
        let run = scope.spawn(move || {
            let mut factory = move |_cpv: &str| -> Box<dyn PhaseSpawner + Send> {
                Box::new(GatedSpawner(Arc::clone(&worker_gate)))
            };
            let mut scheduler = Scheduler::with_jobs(RunMode::BuildOnly, 2, &mut factory);
            scheduler.run(&packages, &Plan)
        });

        let state = gate.state.lock().unwrap();
        let (mut state, started) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.started < 2)
            .unwrap();
        let reached_two = !started.timed_out();
        if reached_two {
            let (next, _) = gate
                .changed
                .wait_timeout_while(state, Duration::from_millis(20), |state| state.started == 2)
                .unwrap();
            state = next;
        }
        let started_before_release = state.started;
        state.released = true;
        gate.changed.notify_all();
        drop(state);

        let result = run.join().unwrap();
        assert!(reached_two, "two package jobs did not start");
        assert_eq!(started_before_release, 2, "jobs limit was exceeded");
        result
    });

    assert!(result.is_complete(), "{result:?}");
    let records: Vec<&str> = result
        .records
        .iter()
        .map(|record| record.cpv.as_str())
        .collect();
    assert_eq!(records, ["dev-libs/A-1", "dev-libs/B-1", "dev-libs/C-1"]);
}

#[test]
fn records_follow_merge_order_not_completion_order() {
    let probe = Arc::new(CompletionProbe::default());
    let worker_probe = Arc::clone(&probe);
    let mut factory = move |_cpv: &str| -> Box<dyn PhaseSpawner + Send> {
        Box::new(OrderedSpawner(Arc::clone(&worker_probe)))
    };
    let mut scheduler = Scheduler::with_jobs(RunMode::BuildOnly, 2, &mut factory);
    let result = scheduler.run(
        &["dev-libs/A-1".to_string(), "dev-libs/B-1".to_string()],
        &Plan,
    );

    assert_eq!(probe.state.lock().unwrap().order, ["B-1", "A-1"]);
    let records: Vec<&str> = result
        .records
        .iter()
        .map(|record| record.cpv.as_str())
        .collect();
    assert_eq!(records, ["dev-libs/A-1", "dev-libs/B-1"]);
}

#[test]
fn jobs_only_start_dependency_ready_packages() {
    let created = Arc::new(Mutex::new(Vec::new()));
    let factory_created = Arc::clone(&created);
    let mut factory = move |cpv: &str| -> Box<dyn PhaseSpawner + Send> {
        factory_created.lock().unwrap().push(cpv.to_string());
        Box::new(SuccessfulSpawner)
    };
    let plan = DependencyPlan(BTreeMap::from([(
        "dev-libs/C-1".to_string(),
        vec!["dev-libs/B-1".to_string()],
    )]));
    let mut scheduler = Scheduler::with_jobs(RunMode::BuildOnly, 2, &mut factory);
    let result = scheduler.run(
        &["dev-libs/C-1".to_string(), "dev-libs/B-1".to_string()],
        &plan,
    );

    assert!(result.is_complete(), "{result:?}");
    assert_eq!(*created.lock().unwrap(), ["dev-libs/B-1", "dev-libs/C-1"]);
}

#[test]
fn load_average_gates_only_additional_running_jobs() {
    let gate = Arc::new(Gate::default());
    let worker_gate = Arc::clone(&gate);
    let packages = ["dev-libs/A-1", "dev-libs/B-1"].map(str::to_string);

    let result = std::thread::scope(|scope| {
        let run = scope.spawn(move || {
            let mut factory = move |_cpv: &str| -> Box<dyn PhaseSpawner + Send> {
                Box::new(GatedSpawner(Arc::clone(&worker_gate)))
            };
            let mut load_average = || 4.0;
            let mut scheduler = Scheduler::with_jobs(RunMode::BuildOnly, 2, &mut factory)
                .with_load_average(2.0, &mut load_average);
            scheduler.run(&packages, &Plan)
        });

        let state = gate.state.lock().unwrap();
        let (state, started) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.started < 1)
            .unwrap();
        let first_started = !started.timed_out();
        let mut state = if first_started {
            gate.changed
                .wait_timeout_while(state, Duration::from_millis(20), |state| state.started == 1)
                .unwrap()
                .0
        } else {
            state
        };
        let started_before_release = state.started;
        state.released = true;
        gate.changed.notify_all();
        drop(state);

        let result = run.join().unwrap();
        assert!(first_started, "the first package job did not start");
        assert_eq!(started_before_release, 1, "load limit admitted another job");
        result
    });

    assert!(result.is_complete(), "{result:?}");
}

#[test]
fn keep_going_preserves_blocked_resume_order() {
    let created = Arc::new(Mutex::new(Vec::new()));
    let factory_created = Arc::clone(&created);
    let mut factory = move |cpv: &str| -> Box<dyn PhaseSpawner + Send> {
        factory_created.lock().unwrap().push(cpv.to_string());
        if cpv == "dev-libs/B-1" {
            Box::new(CompileFailureSpawner)
        } else {
            Box::new(SuccessfulSpawner)
        }
    };
    let plan = DependencyPlan(BTreeMap::from([
        ("dev-libs/C-1".to_string(), vec!["dev-libs/B-1".to_string()]),
        ("dev-libs/D-1".to_string(), vec!["dev-libs/C-1".to_string()]),
    ]));
    let packages = [
        "dev-libs/C-1",
        "dev-libs/B-1",
        "dev-libs/D-1",
        "dev-libs/E-1",
    ]
    .map(str::to_string);
    let mut scheduler =
        Scheduler::with_jobs(RunMode::BuildOnly, 2, &mut factory).with_keep_going(true);
    let result = scheduler.run(&packages, &plan);

    let records: Vec<&str> = result
        .records
        .iter()
        .map(|record| record.cpv.as_str())
        .collect();
    assert_eq!(records, ["dev-libs/B-1", "dev-libs/E-1"]);
    assert_eq!(result.first_failure(), Some("dev-libs/B-1"));
    assert_eq!(result.remaining, ["dev-libs/C-1", "dev-libs/D-1"]);
    assert_eq!(*created.lock().unwrap(), ["dev-libs/B-1", "dev-libs/E-1"]);
}
