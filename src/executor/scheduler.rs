//! Merge-plan scheduler: drives a resolved merge list through per-package
//! fetch → build → merge, honoring the run mode and optionally continuing after
//! failures with a resumable state.
//!
//! This composes the existing runtime pieces ([`super::fetch`],
//! [`super::phase`], [`super::merge`]) rather than reimplementing them; it is
//! the orchestration layer Portage's `Scheduler.merge()` provides. Spawning and
//! fetching are injected so the whole flow is testable without bash/network.
//!
//! Reference:
//! - `research/portage/lib/_emerge/Scheduler.py` (`merge`, task queues)
//! - `research/portage/lib/_emerge/MergeListItem.py`

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::JoinSet;

use super::cancellation::{CancellationReason, CancellationToken, ScopedSignalHandlers};
use super::jobserver::Jobserver;
use super::phase::{Phase, PhaseContext, PhaseSpawner, build_phases, merge_phases};
use super::spawn::ProcessGroupControl;

const DEFAULT_WAKEUP_INTERVAL: Duration = Duration::from_secs(30);
const CANCELLATION_WAKEUP_INTERVAL: Duration = Duration::from_millis(100);

/// What the scheduler should do for each package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// Only show what would be done; perform no fetch/build/merge.
    Pretend,
    /// Fetch distfiles only.
    FetchOnly,
    /// Build (and package) but do not merge into the root.
    BuildOnly,
    /// Full build + merge into the root.
    BuildAndMerge,
}

/// Which step a package reached (for reporting and resume).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStage {
    Pending,
    Fetched,
    Built,
    Merged,
}

/// The outcome recorded for one package in the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    pub cpv: String,
    pub stage: TaskStage,
    pub success: bool,
    pub message: Option<String>,
}

/// The result of running (part of) a merge plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleResult {
    /// Attempted package records, in merge-list order.
    pub records: Vec<TaskRecord>,
    /// Unfinished packages, in merge-list order (resume state).
    pub remaining: Vec<String>,
    /// External reason scheduling stopped, when distinct from a package failure.
    pub stop_reason: Option<ScheduleStop>,
}

/// External scheduler termination state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleStop {
    Cancelled(CancellationReason),
    Jobserver(String),
}

impl ScheduleResult {
    /// True when every attempted task succeeded and nothing remains.
    pub fn is_complete(&self) -> bool {
        self.remaining.is_empty() && self.records.iter().all(|r| r.success)
    }

    /// The cpv of the first failed task, if any.
    pub fn first_failure(&self) -> Option<&str> {
        self.records
            .iter()
            .find(|r| !r.success)
            .map(|r| r.cpv.as_str())
    }
}

/// Per-package work the scheduler needs: how to build a phase context and
/// (for a real merge) where its install image lives. Supplied by the caller so
/// the scheduler stays decoupled from config/repository specifics.
pub trait PackagePlan {
    /// Builds the phase context for `cpv` (paths, EAPI, USE).
    fn phase_context(&self, cpv: &str) -> PhaseContext;

    /// In-plan packages that must complete before `cpv` can run.
    fn dependencies(&self, _cpv: &str) -> &[String] {
        &[]
    }
}

enum SpawnerSource<'a> {
    Borrowed(&'a mut dyn PhaseSpawner),
    Factory(&'a mut dyn FnMut(&str) -> Box<dyn PhaseSpawner + Send>),
    CancellableFactory(&'a mut dyn FnMut(&str, CancellationToken) -> ScheduledTask),
}

type CancellationAction = Arc<dyn Fn() + Send + Sync>;

/// A package phase spawner paired with an action that interrupts its running
/// process or blocking adapter.
pub struct ScheduledTask {
    spawner: Box<dyn PhaseSpawner + Send>,
    cancel: CancellationAction,
    force_cancel: CancellationAction,
}

impl ScheduledTask {
    pub fn new(spawner: Box<dyn PhaseSpawner + Send>) -> Self {
        Self {
            spawner,
            cancel: Arc::new(|| {}),
            force_cancel: Arc::new(|| {}),
        }
    }

    pub fn with_cancel(mut self, cancel: impl Fn() + Send + Sync + 'static) -> Self {
        self.cancel = Arc::new(cancel);
        self
    }

    /// Adds the forced action used when graceful cancellation times out.
    pub fn with_force_cancel(mut self, cancel: impl Fn() + Send + Sync + 'static) -> Self {
        self.force_cancel = Arc::new(cancel);
        self
    }

    /// Binds cancellation to a process group that the spawner publishes later.
    pub fn with_process_control(mut self, control: ProcessGroupControl) -> Self {
        let force = control.clone();
        self.cancel = Arc::new(move || {
            let _ = control.terminate();
        });
        self.force_cancel = Arc::new(move || {
            let _ = force.kill();
        });
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskState {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

/// Drives a merge list. Spawning is injected via [`PhaseSpawner`].
pub struct Scheduler<'a> {
    mode: RunMode,
    spawners: SpawnerSource<'a>,
    max_jobs: usize,
    load_average: Option<(f64, &'a mut dyn FnMut() -> f64)>,
    jobserver: Option<&'a mut Jobserver>,
    wakeup_interval: Duration,
    cancellation: CancellationToken,
    shutdown_timeout: Duration,
    keep_going: bool,
}

impl<'a> Scheduler<'a> {
    pub fn new(mode: RunMode, spawner: &'a mut dyn PhaseSpawner) -> Self {
        Self {
            mode,
            spawners: SpawnerSource::Borrowed(spawner),
            max_jobs: 1,
            load_average: None,
            jobserver: None,
            wakeup_interval: DEFAULT_WAKEUP_INTERVAL,
            cancellation: CancellationToken::default(),
            shutdown_timeout: Duration::from_secs(5),
            keep_going: false,
        }
    }

    /// Creates a scheduler with one independently owned spawner per package.
    pub fn with_jobs(
        mode: RunMode,
        max_jobs: usize,
        spawner_factory: &'a mut dyn FnMut(&str) -> Box<dyn PhaseSpawner + Send>,
    ) -> Self {
        assert!(max_jobs > 0, "max_jobs must be at least one");
        Self {
            mode,
            spawners: SpawnerSource::Factory(spawner_factory),
            max_jobs,
            load_average: None,
            jobserver: None,
            wakeup_interval: DEFAULT_WAKEUP_INTERVAL,
            cancellation: CancellationToken::default(),
            shutdown_timeout: Duration::from_secs(5),
            keep_going: false,
        }
    }

    /// Creates a parallel scheduler whose tasks expose an interruption action.
    pub fn with_cancellable_jobs(
        mode: RunMode,
        max_jobs: usize,
        spawner_factory: &'a mut dyn FnMut(&str, CancellationToken) -> ScheduledTask,
    ) -> Self {
        assert!(max_jobs > 0, "max_jobs must be at least one");
        Self {
            mode,
            spawners: SpawnerSource::CancellableFactory(spawner_factory),
            max_jobs,
            load_average: None,
            jobserver: None,
            wakeup_interval: DEFAULT_WAKEUP_INTERVAL,
            cancellation: CancellationToken::default(),
            shutdown_timeout: Duration::from_secs(5),
            keep_going: false,
        }
    }

    /// Gates additional jobs when the injected one-minute load reaches `limit`.
    pub fn with_load_average(
        mut self,
        limit: f64,
        load_average: &'a mut dyn FnMut() -> f64,
    ) -> Self {
        assert!(
            limit.is_finite() && limit >= 0.0,
            "load limit must be finite and non-negative"
        );
        self.load_average = Some((limit, load_average));
        self
    }

    /// Uses inherited GNU make slots to gate package job launches.
    pub fn with_jobserver(mut self, jobserver: &'a mut Jobserver) -> Self {
        self.jobserver = Some(jobserver);
        self
    }

    /// Sets how often external jobserver and load state is reconsidered.
    pub fn with_wakeup_interval(mut self, interval: Duration) -> Self {
        assert!(!interval.is_zero(), "wakeup interval must be non-zero");
        self.wakeup_interval = interval;
        self
    }

    /// Limits how long cancellation waits for running jobs to clean up.
    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// Returns a handle that may be set by another thread or a signal hook.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    pub fn with_keep_going(mut self, enabled: bool) -> Self {
        self.keep_going = enabled;
        self
    }

    /// Runs `mergelist`, honoring dependency readiness. Unless keep-going is
    /// enabled, a failure stops new jobs and leaves them in `remaining`.
    pub fn run(&mut self, mergelist: &[String], plan: &dyn PackagePlan) -> ScheduleResult {
        let signal_handlers = match ScopedSignalHandlers::install(self.cancellation.clone()) {
            Ok(handlers) => Some(handlers),
            Err(error) => {
                eprintln!("diverge: unable to install scheduler signal handlers: {error}");
                None
            }
        };
        if let SpawnerSource::Borrowed(spawner) = &mut self.spawners {
            return Self::run_sequential(
                self.mode,
                self.keep_going,
                *spawner,
                mergelist,
                plan,
                &self.cancellation,
                signal_handlers.as_ref(),
            );
        }
        crate::runtime::block_on(self.run_parallel(mergelist, plan, signal_handlers.as_ref()))
    }

    fn run_sequential(
        mode: RunMode,
        keep_going: bool,
        spawner: &mut dyn PhaseSpawner,
        mergelist: &[String],
        plan: &dyn PackagePlan,
        cancellation: &CancellationToken,
        signal_handlers: Option<&ScopedSignalHandlers>,
    ) -> ScheduleResult {
        let mut records = Vec::new();
        let mut remaining = Vec::new();
        let mut unavailable = BTreeSet::new();

        for (index, cpv) in mergelist.iter().enumerate() {
            forward_signals(signal_handlers);
            if plan
                .dependencies(cpv)
                .iter()
                .any(|dependency| unavailable.contains(dependency))
            {
                unavailable.insert(cpv.clone());
                remaining.push(cpv.clone());
                continue;
            }
            let outcome = run_one(
                mode,
                cpv,
                plan.phase_context(cpv),
                spawner,
                cancellation,
                signal_handlers,
            );
            let failed = !outcome.record.success;
            records.push(outcome.record);
            if outcome.cancelled {
                remaining.extend_from_slice(&mergelist[index..]);
                return ScheduleResult {
                    records,
                    remaining,
                    stop_reason: Some(ScheduleStop::Cancelled(
                        cancellation
                            .reason()
                            .unwrap_or(CancellationReason::Requested),
                    )),
                };
            }
            if failed {
                unavailable.insert(cpv.clone());
            }
            if failed && !keep_going {
                remaining.extend_from_slice(&mergelist[index + 1..]);
                return ScheduleResult {
                    records,
                    remaining,
                    stop_reason: None,
                };
            }
        }

        ScheduleResult {
            records,
            remaining,
            stop_reason: None,
        }
    }

    /// Runs each package job as a blocking task (phase spawners are
    /// synchronous adapters) while this loop waits on the runtime for job
    /// completions, the control wakeup and the shutdown deadlines.
    async fn run_parallel(
        &mut self,
        mergelist: &[String],
        plan: &dyn PackagePlan,
        signal_handlers: Option<&ScopedSignalHandlers>,
    ) -> ScheduleResult {
        let mode = self.mode;
        let keep_going = self.keep_going;
        let max_jobs = self.max_jobs;
        let wakeup_interval = self.wakeup_interval;
        let control_wakeup = wakeup_interval.min(CANCELLATION_WAKEUP_INTERVAL);
        let shutdown_timeout = self.shutdown_timeout;
        let cancellation = self.cancellation.clone();
        let mut jobs = JoinSet::new();
        let mut records = Vec::new();
        let positions: HashMap<&str, usize> = mergelist
            .iter()
            .enumerate()
            .map(|(index, cpv)| (cpv.as_str(), index))
            .collect();
        let mut states = vec![TaskState::Pending; mergelist.len()];
        let mut running = 0;
        let mut stopped = false;
        let mut stop_reason = None;
        let mut graceful_deadline = None;
        let mut forced_deadline = None;
        let mut next_load_check = None;
        let mut cancellation_actions: HashMap<usize, (CancellationAction, CancellationAction)> =
            HashMap::new();

        while states.contains(&TaskState::Pending) || running > 0 {
            forward_signals(signal_handlers);
            if stop_reason.is_none()
                && let Some(reason) = cancellation.reason()
            {
                stopped = true;
                stop_reason = Some(ScheduleStop::Cancelled(reason));
                for (cancel, _) in cancellation_actions.values() {
                    cancel();
                }
                graceful_deadline = Some(Instant::now() + shutdown_timeout);
            }
            let mut waiting_for_wakeup = false;
            while !stopped && running < max_jobs {
                if cancellation.is_cancelled() {
                    break;
                }
                if running > 0 {
                    if next_load_check.is_some_and(|deadline| Instant::now() < deadline) {
                        waiting_for_wakeup = true;
                        break;
                    }
                    if self
                        .load_average
                        .as_mut()
                        .is_some_and(|(limit, reader)| reader() >= *limit)
                    {
                        next_load_check = Some(Instant::now() + wakeup_interval);
                        waiting_for_wakeup = true;
                        break;
                    }
                    next_load_check = None;
                }
                let Some(index) = mergelist.iter().enumerate().find_map(|(index, cpv)| {
                    if states[index] != TaskState::Pending {
                        return None;
                    }
                    plan.dependencies(cpv)
                        .iter()
                        .all(|dependency| {
                            positions.get(dependency.as_str()).is_none_or(|dependency| {
                                states[*dependency] == TaskState::Succeeded
                            })
                        })
                        .then_some(index)
                }) else {
                    break;
                };
                let job_token = if matches!(mode, RunMode::BuildOnly | RunMode::BuildAndMerge) {
                    match self.jobserver.as_deref_mut() {
                        Some(jobserver) => match jobserver.try_acquire() {
                            Ok(Some(token)) => Some(token),
                            Ok(None) => {
                                waiting_for_wakeup = true;
                                break;
                            }
                            Err(error) => {
                                stopped = true;
                                stop_reason = Some(ScheduleStop::Jobserver(error.to_string()));
                                cancellation.cancel();
                                for (cancel, _) in cancellation_actions.values() {
                                    cancel();
                                }
                                graceful_deadline = Some(Instant::now() + shutdown_timeout);
                                break;
                            }
                        },
                        None => None,
                    }
                } else {
                    None
                };
                let cpv = mergelist[index].clone();
                let context = plan.phase_context(&cpv);
                let task = scheduled_task(&mut self.spawners, &cpv, cancellation.clone());
                if cancellation.is_cancelled() {
                    drop(job_token);
                    break;
                }
                let ScheduledTask {
                    mut spawner,
                    cancel,
                    force_cancel,
                } = task;
                cancellation_actions.insert(index, (cancel, force_cancel));
                let worker_cancellation = cancellation.clone();
                jobs.spawn_blocking(move || {
                    let outcome = run_one(
                        mode,
                        &cpv,
                        context,
                        spawner.as_mut(),
                        &worker_cancellation,
                        None,
                    );
                    drop(job_token);
                    (index, outcome)
                });
                states[index] = TaskState::Running;
                running += 1;
            }

            if cancellation.is_cancelled() && stop_reason.is_none() {
                continue;
            }
            if running == 0 {
                if waiting_for_wakeup && !stopped {
                    tokio::time::sleep(control_wakeup).await;
                    continue;
                }
                break;
            }
            if graceful_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                for (_, force_cancel) in cancellation_actions.values() {
                    force_cancel();
                }
                graceful_deadline = None;
                forced_deadline = Some(Instant::now() + shutdown_timeout);
            }
            if forced_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break;
            }
            let timeout = forced_deadline
                .or(graceful_deadline)
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(control_wakeup);
            let completion = match tokio::time::timeout(timeout, jobs.join_next()).await {
                Ok(Some(Ok(completion))) => Some(completion),
                Ok(Some(Err(error))) => std::panic::resume_unwind(error.into_panic()),
                Ok(None) => break,
                Err(_elapsed) => None,
            };
            let Some((index, outcome)) = completion else {
                continue;
            };
            running -= 1;
            cancellation_actions.remove(&index);
            states[index] = if outcome.cancelled {
                TaskState::Cancelled
            } else if outcome.record.success {
                TaskState::Succeeded
            } else {
                TaskState::Failed
            };
            if !outcome.record.success && !outcome.cancelled && !keep_going {
                stopped = true;
            }
            records.push((index, outcome.record));
        }

        records.sort_by_key(|(index, _)| *index);
        ScheduleResult {
            records: records.into_iter().map(|(_, record)| record).collect(),
            remaining: mergelist
                .iter()
                .zip(states)
                .filter(|(_, state)| {
                    matches!(
                        state,
                        TaskState::Pending | TaskState::Running | TaskState::Cancelled
                    )
                })
                .map(|(cpv, _)| cpv.clone())
                .collect(),
            stop_reason,
        }
    }
}

fn scheduled_task(
    spawners: &mut SpawnerSource<'_>,
    cpv: &str,
    cancellation: CancellationToken,
) -> ScheduledTask {
    match spawners {
        SpawnerSource::Factory(factory) => ScheduledTask::new(factory(cpv)),
        SpawnerSource::CancellableFactory(factory) => factory(cpv, cancellation),
        SpawnerSource::Borrowed(_) => unreachable!("borrowed spawners run sequentially"),
    }
}

const CANCELLED_MESSAGE: &str = "cancelled";

struct RunOutcome {
    record: TaskRecord,
    cancelled: bool,
}

impl RunOutcome {
    fn complete(record: TaskRecord) -> Self {
        Self {
            record,
            cancelled: false,
        }
    }

    fn cancelled(cpv: &str, stage: TaskStage) -> Self {
        Self {
            record: TaskRecord {
                cpv: cpv.to_string(),
                stage,
                success: false,
                message: Some(CANCELLED_MESSAGE.to_string()),
            },
            cancelled: true,
        }
    }
}

/// Executes one package up to the stage required by the run mode.
fn run_one(
    mode: RunMode,
    cpv: &str,
    ctx: PhaseContext,
    spawner: &mut dyn PhaseSpawner,
    cancellation: &CancellationToken,
    signal_handlers: Option<&ScopedSignalHandlers>,
) -> RunOutcome {
    forward_signals(signal_handlers);
    if cancellation.is_cancelled() {
        return RunOutcome::cancelled(cpv, TaskStage::Pending);
    }
    if mode == RunMode::Pretend {
        return RunOutcome::complete(TaskRecord {
            cpv: cpv.to_string(),
            stage: TaskStage::Pending,
            success: true,
            message: Some("pretend".to_string()),
        });
    }

    // Fetch is modeled by the caller's plan/fetcher; here we mark the
    // distfiles as fetched (the fetch loop runs before scheduling in the
    // full pipeline). FetchOnly stops here.
    if mode == RunMode::FetchOnly {
        return RunOutcome::complete(TaskRecord {
            cpv: cpv.to_string(),
            stage: TaskStage::Fetched,
            success: true,
            message: None,
        });
    }

    // Build phases (setup..install). Stop on the first failing phase.
    if let Some(failure) = run_phase_set(
        &ctx,
        &build_phases(&ctx.eapi),
        spawner,
        cancellation,
        signal_handlers,
    ) {
        if failure == CANCELLED_MESSAGE {
            return RunOutcome::cancelled(cpv, TaskStage::Fetched);
        }
        return RunOutcome::complete(TaskRecord {
            cpv: cpv.to_string(),
            stage: TaskStage::Fetched,
            success: false,
            message: Some(failure),
        });
    }

    if mode == RunMode::BuildOnly {
        return RunOutcome::complete(TaskRecord {
            cpv: cpv.to_string(),
            stage: TaskStage::Built,
            success: true,
            message: None,
        });
    }

    // Merge-time phases (preinst/postinst) wrap the image->root merge.
    if let Some(failure) = run_phase_set(
        &ctx,
        &merge_phases(),
        spawner,
        cancellation,
        signal_handlers,
    ) {
        if failure == CANCELLED_MESSAGE {
            return RunOutcome::cancelled(cpv, TaskStage::Built);
        }
        return RunOutcome::complete(TaskRecord {
            cpv: cpv.to_string(),
            stage: TaskStage::Built,
            success: false,
            message: Some(failure),
        });
    }

    RunOutcome::complete(TaskRecord {
        cpv: cpv.to_string(),
        stage: TaskStage::Merged,
        success: true,
        message: None,
    })
}

/// Runs an ordered phase set, returning the first failure message if any.
fn run_phase_set(
    ctx: &PhaseContext,
    phases: &[Phase],
    spawner: &mut dyn PhaseSpawner,
    cancellation: &CancellationToken,
    signal_handlers: Option<&ScopedSignalHandlers>,
) -> Option<String> {
    for &phase in phases {
        forward_signals(signal_handlers);
        if cancellation.is_cancelled() {
            return Some(CANCELLED_MESSAGE.to_string());
        }
        let env = ctx.environment(phase);
        let outcome = spawner.run_phase(phase, &env);
        forward_signals(signal_handlers);
        if cancellation.is_cancelled() {
            return Some(CANCELLED_MESSAGE.to_string());
        }
        if !outcome.success {
            return Some(
                outcome
                    .message
                    .unwrap_or_else(|| format!("phase {} failed", phase.func_name())),
            );
        }
    }
    None
}

fn forward_signals(signal_handlers: Option<&ScopedSignalHandlers>) {
    if let Some(signal_handlers) = signal_handlers {
        signal_handlers.forward();
    }
}
