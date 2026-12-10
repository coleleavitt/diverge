//! End-to-end session: load a real on-disk config root and run an emerge
//! request through config → repositories → profile → resolver → plan.
//!
//! This is the integration layer that makes the binary actually *do* something:
//! it reads `make.conf`, `repos.conf`, the active profile chain, and the
//! installed-package database from a configurable root (defaulting to the host
//! `/`), assembles the resolver inputs, and renders the resulting plan.
//!
//! Safety: loading is read-only. The only mutating path is an explicit
//! merge/unmerge through the executor against the configured root, which the
//! `--pretend` flow never invokes.
//!
//! Reference:
//! - `research/portage/lib/_emerge/main.py` (`emerge_main`)
//! - `research/portage/lib/portage/package/ebuild/config.py`
//! - `research/portage/lib/portage/repository/config.py` (repos.conf)

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::atom::{Atom, AtomParseOptions};
use crate::cli::{EmergeAction, EmergeOptions, EmergeRequest};
use crate::config::PortageConfig;
use crate::dbapi::{PackageDb, PackageIdentity, RootRole};
use crate::dep::{Dep, UseReduceOptions, use_reduce};
use crate::depgraph::{
    ResolveFailure,
    ResolveOutcome,
    ResolveParams,
    Resolver,
    ResolverCache,
    ResolverPlanItem,
};
use crate::profile::{ProfileStack, StackedProfile};
use crate::repository::Repository;
use crate::session_autounmask_write::{
    AutounmaskMessages,
    AutounmaskWriteSettings,
    DisplayedAutounmask,
};
use crate::session_binpkg::ExtractedBinary;
use crate::session_resume::{ResumePlan, render_dropped_resume_tasks, render_unsatisfied_resume};
use crate::vardb;

pub(crate) const SESSION_DEPENDENCY_ATOM_OPTIONS: AtomParseOptions = AtomParseOptions {
    allow_wildcard: false,
    allow_repo: true,
};

const PACKAGE_DEPENDENCY_KEYS: &[&str] = &["DEPEND", "RDEPEND", "PDEPEND", "BDEPEND", "IDEPEND"];

/// Bound on the autounmask USE changes one resolution may accumulate.
const MAX_AUTOUNMASK_USE_ROUNDS: usize = 64;

/// Error raised while building or running a session.
#[derive(Debug)]
pub enum SessionError {
    /// A config file failed to parse.
    Config(String),
    /// A repository failed to load.
    Repository(String),
    /// The installed database failed to load.
    Vardb(String),
    /// An I/O error.
    Io(String),
    /// The merge's dependency resolution failed (backtrack_depgraph was
    /// not a success), so nothing merged.
    Resolution(String),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(m) => write!(f, "config error: {m}"),
            Self::Repository(m) => write!(f, "repository error: {m}"),
            Self::Vardb(m) => write!(f, "installed-db error: {m}"),
            Self::Io(m) => write!(f, "io error: {m}"),
            Self::Resolution(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// A configured emerge session: merged config variables, the combined available
/// package store (all repositories), the installed store, and the active
/// profile settings.
pub struct Session {
    /// The config root (`PORTAGE_CONFIGROOT`, holds `etc/portage`).
    pub config_root: PathBuf,
    /// The install root (`ROOT`/`EROOT`, holds `var/db/pkg`).
    pub eroot: PathBuf,
    /// Portage's `EPREFIX` (`PORTAGE_OVERRIDE_EPREFIX`), empty without a
    /// prefix; `eroot` ends with it.
    pub eprefix: String,
    /// Merged make.globals + make.conf + profile make.defaults variables.
    pub variables: HashMap<String, String>,
    /// The environment emerge was started with: Portage's "env" config layer
    /// (`backupenv`), which config.environ() passes on to ebuild phases.
    pub calling_environment: BTreeMap<String, String>,
    /// Combined available packages across all configured repositories.
    pub available: PackageDb,
    /// Installed packages (vartree).
    pub installed: PackageDb,
    /// Stacked profile (system set, package.use/mask, use.force/mask).
    pub profile: Option<StackedProfile>,
    /// Per-repository configuration parsed from `repos.conf` (location +
    /// sync settings), in declaration order.
    pub repos: Vec<RepoConfig>,
}

/// What `Session::continue_autounmask` did.
enum ContinuedAutounmask {
    /// Not an --autounmask-continue run, or nothing to change.
    NotApplicable,
    /// The changes were written: merge `request` with the reloaded config,
    /// after `stderr` (the displayed changes).
    Written {
        request: Box<EmergeRequest>,
        /// The merge list displayed while resolving.
        merge_list: String,
        stderr: String,
    },
    /// Nothing was written: the failed resolution's display.
    NotWritten { stdout: String, stderr: String },
}

/// What the runs of one resolution (its backtrack reruns, autounmask USE
/// reruns and auxiliary resolves) share: the resolver caches, and the
/// resolve params and the available and installed packages before runtime
/// masks, which depend only on the session and the request.
#[derive(Default)]
pub(crate) struct ResolutionCache {
    resolver: ResolverCache,
    params: std::cell::OnceCell<(ResolveParams, Option<String>)>,
    dbs: std::cell::OnceCell<Rc<(PackageDb, PackageDb)>>,
    /// The last runtime masks `masked_dbs` applied, with the result: a
    /// backtrack step asks for the same masks up to three times.
    masked_dbs: std::cell::RefCell<Option<(Vec<RuntimeMask>, Rc<(PackageDb, PackageDb)>)>>,
}

impl ResolutionCache {
    /// The cache of the depgraph backtrack_depgraph builds after
    /// `autounmask_breakage_detected()` (depgraph.py:12449-12458): the same
    /// frozen config, its params with `myparams["autounmask"] = False`, so
    /// `_autounmask_levels` yields no level (depgraph.py:7492-7493).
    /// `resolve` and `error` are this cache's params.
    fn without_autounmask(&self, resolve: ResolveParams, error: Option<String>) -> Self {
        let params = std::cell::OnceCell::from((
            resolve
                .with_autounmask(false)
                .with_autounmask_use_changes(false),
            error,
        ));
        Self {
            resolver: self.resolver.clone(),
            params,
            dbs: self.dbs.clone(),
            masked_dbs: std::cell::RefCell::default(),
        }
    }
}

/// One repository's configuration from `repos.conf`: its name, on-disk
/// `location`, and optional sync settings (`sync-type`, `sync-uri`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoConfig {
    pub name: String,
    pub aliases: Vec<String>,
    pub masters: Vec<String>,
    pub location: PathBuf,
    pub sync_type: Option<String>,
    pub sync_uri: Option<String>,
    pub auto_sync: bool,
    pub sync_openpgp_key_path: Option<PathBuf>,
    pub sync_hooks_only_on_change: bool,
}

/// The Scheduler task a failed package stopped in: its build
/// (_build_exit, "Failed to emerge") or the install of its image
/// (_merge_exit, "Failed to install").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FailedStage {
    #[default]
    Build,
    Install,
    /// Its pkg_pretend (Scheduler._run_pkg_pretend), before any task.
    Pretend,
}

/// The result of executing a merge plan (see [`Session::merge_action`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeReport {
    pub fetched: Vec<String>,
    pub packaged: Vec<String>,
    /// cpvs successfully merged into the root (image installed + VDB recorded).
    pub merged: Vec<String>,
    /// Installed cpvs removed at typed blocker/exclusive-slot plan points.
    pub unmerged: Vec<String>,
    /// The cpv whose build failed, if any (stops the merge there).
    pub failed: Option<String>,
    /// Where the `failed` package failed: its build or its install.
    pub failed_stage: FailedStage,
    /// The build log (PORTAGE_LOG_FILE) of the `failed` package's phases.
    pub failed_log: Option<PathBuf>,
    /// cpvs not attempted after a failure (resume state).
    pub remaining: Vec<String>,
    /// The packages the merge list holds (the `n` of "(i of n)").
    pub total: usize,
    /// The length of the merge list Scheduler.merge was given, when
    /// _background_mode reads `len(self._mergelist)` (Scheduler.py:547),
    /// before --keep-going drops failed pkg_pretend tasks.
    pub scheduled: usize,
    /// The resolution's backtrack count and time, for the preamble Portage
    /// prints before merging (`Dependency resolution took ...`).
    pub backtracked: usize,
    pub resolve_millis: u64,
    /// The atoms this merge added to the world file, by cpv merged.
    pub world_recorded: Vec<(String, String)>,
    /// depgraph.saveNomergeFavorites: argument atoms whose package is kept
    /// (nomerge), recorded in the world file before anything merges.
    pub nomerge_favorites: Vec<String>,
    /// Each merged package's ebuild messages (elog/ewarn/eerror...) that
    /// PORTAGE_ELOG_CLASSES keeps, in phase order, for the elog `echo`
    /// module's summary at the end of the run.
    pub elog: Vec<ElogEntry>,
    /// The merge list's packages installed from a binary package
    /// (Package.type_name "binary"), which MergeListItem announces as
    /// "Emerging binary" and Scheduler._check_manifests skips, with the
    /// repository their metadata names (Package.repo, shown after "::").
    pub binary: BTreeMap<String, String>,
    /// --buildpkgonly (or a resumed one): the built packages are only
    /// packed, so the Scheduler shows no install task for them.
    pub buildpkgonly: bool,
    /// `--resume`: the resume list was loaded (action_build's resume
    /// branch), and the packages resume_depgraph dropped from it.
    pub resume: Option<Vec<DroppedResumeTask>>,
    /// The pkg_pretend runs (Scheduler._run_pkg_pretend), in the order
    /// their results were emitted.
    pub pretended: Vec<PretendResult>,
    /// The merge list the Scheduler started with (the packages to merge).
    pub merge_order: Vec<String>,
    /// Each package the Scheduler built and installed or failed, in the
    /// order it finished.
    pub attempts: Vec<MergeAttempt>,
    /// What the Scheduler's tasks wrote to stderr outside their logs, in
    /// order (gpkg's GnuPG error report for an unusable binary package).
    pub stderr: String,
    /// What each built package's phases wrote, by cpv: the build phases
    /// (setup..install, shown after "Emerging") and the install task's
    /// output (shown after "Installing"). Outside background mode the
    /// phases write to emerge's stdout as they run (SpawnProcess with
    /// PORTAGE_BACKGROUND unset copies the output to stdout and the log).
    pub console: BTreeMap<String, PackageConsole>,
    /// The post phases (e.g. "install") whose commands failed, in the order
    /// the builds failed; each was reported on stderr as
    /// `!!! post <phase> failed; exiting.` (EbuildPhase._post_phase_exit).
    pub failed_post_phases: Vec<String>,
}

impl MergeReport {
    /// The packages the Scheduler finished: those merged, or under
    /// --buildpkgonly those packed.
    pub fn done(&self) -> &[String] {
        if self.buildpkgonly {
            &self.packaged
        } else {
            &self.merged
        }
    }
}

/// A usable binary package, unpacked.
fn binary_image(binary: Option<&ExtractedBinary>) -> Option<&crate::session_binpkg::BinaryImage> {
    match binary? {
        ExtractedBinary::Image(image) => Some(image),
        ExtractedBinary::Unusable(_) => None,
    }
}

/// One package's phase output as a foreground emerge shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageConsole {
    /// The build phases' output (EbuildBuild, before "Installing").
    pub build: String,
    /// The install task's output (EbuildMerge: pkg_preinst, the merge,
    /// pkg_postinst), before "Completed".
    pub install: String,
}

/// One package the Scheduler finished: merged, or failed with its build
/// log (`_failed_pkg.build_log`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeAttempt {
    pub cpv: String,
    pub failed: Option<Option<PathBuf>>,
}

/// One `_emit_pkg_pretend_result`: the package, what its pkg_pretend wrote
/// to stdout, and whether it failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PretendResult {
    pub cpv: String,
    pub output: String,
    /// Set when the pkg_pretend failed: its build log
    /// (`_record_pkg_failure`'s build_log).
    pub failed: Option<Option<PathBuf>>,
}

/// One package's entry in the elog echo module's summary (mod_echo's
/// `_items`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ElogEntry {
    pub cpv: String,
    /// The build log the summary names ("Log file: ..."), set when it is
    /// kept in PORT_LOGDIR.
    pub log_file: Option<PathBuf>,
    /// (class, line) in phase order.
    pub messages: Vec<(String, String)>,
}

/// A message dblink writes itself (`_elog` / `_eerror`), not the ebuild:
/// its phase and its (class, line).
type PhaseElogLine = (&'static str, crate::executor::collision::ElogLine);

/// A package `resume_depgraph` (_emerge/depgraph.py) drops from the resume
/// list: a package scheduled for merge with the dependency atoms neither
/// the remaining list nor the installed packages satisfy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedResumeTask {
    pub cpv: String,
    pub atoms: Vec<String>,
}

/// `portage.util.noiselimit`: actions.py run_action sets it to -1 under
/// --quiet (next to spinner.update_quiet), and `writemsg` prints a message
/// only when its noiselevel <= noiselimit (default noiselevel 0).
#[derive(Debug, Clone, Copy)]
pub(crate) struct NoiseLimit(i32);

impl NoiseLimit {
    pub(crate) fn from_quiet(quiet: bool) -> Self {
        Self(if quiet { -1 } else { 0 })
    }

    /// `writemsg(text, noiselevel)` into `out`.
    pub(crate) fn writemsg(self, out: &mut String, text: &str, noiselevel: i32) {
        if noiselevel <= self.0 {
            out.push_str(text);
        }
    }
}

/// One fixed-argv command run after a successful package filesystem change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostTransactionCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

/// Injectable process boundary for root-scoped post-transaction hooks.
pub trait PostTransactionCommandRunner {
    fn run(&mut self, command: &PostTransactionCommand) -> Result<(), String>;
}

struct ProcessPostTransactionCommandRunner;

impl PostTransactionCommandRunner for ProcessPostTransactionCommandRunner {
    fn run(&mut self, command: &PostTransactionCommand) -> Result<(), String> {
        if !command.program.is_file() {
            return Ok(());
        }
        let mut process = std::process::Command::new(&command.program);
        process
            .args(&command.args)
            .env_clear()
            .envs(command.env.iter().map(|(key, value)| (key, value)));
        let output = crate::runtime::block_on(crate::executor::spawn::output(process))
            .map_err(|error| format!("{}: {error}", command.program.display()))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{} exited with {}: {}",
                command.program.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }
}

#[derive(Clone)]
struct SessionEbuildSpawner {
    inner: crate::executor::EbuildSpawner,
    environment: crate::session_phase_env::SessionPhaseEnvironment,
}

impl SessionEbuildSpawner {
    fn with_process_control(
        mut self,
        control: crate::executor::spawn::ProcessGroupControl,
    ) -> Self {
        self.inner = self.inner.with_process_control(control);
        self
    }
}

impl crate::executor::PhaseSpawner for SessionEbuildSpawner {
    fn run_phase(
        &mut self,
        phase: crate::executor::Phase,
        environment: &BTreeMap<String, String>,
    ) -> crate::executor::PhaseOutcome {
        match self.environment.configure(phase, environment) {
            Ok(configured) => self.inner.run_phase(phase, &configured),
            Err(message) => crate::executor::PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(message),
            },
        }
    }
}

struct BorrowedSessionPhaseSpawner<'a> {
    inner: &'a mut dyn crate::executor::PhaseSpawner,
    environment: crate::session_phase_env::SessionPhaseEnvironment,
}

impl crate::executor::PhaseSpawner for BorrowedSessionPhaseSpawner<'_> {
    fn run_phase(
        &mut self,
        phase: crate::executor::Phase,
        environment: &BTreeMap<String, String>,
    ) -> crate::executor::PhaseOutcome {
        match self.environment.configure(phase, environment) {
            Ok(configured) => self.inner.run_phase(phase, &configured),
            Err(message) => crate::executor::PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(message),
            },
        }
    }
}

/// Update commands from changed profiles/updates files (with their repository)
/// and the mtimes to record in mtimedb["updates"] once they are applied.
type PendingGlobalUpdates = (
    Vec<(String, crate::update::UpdateCommand)>,
    Vec<(String, i64)>,
);

pub(crate) fn apply_package_phase_environment(
    environment: &mut BTreeMap<String, String>,
    package_environments: &Result<BTreeMap<String, BTreeMap<String, String>>, String>,
    saved_environment: bool,
) -> Result<(), String> {
    let package_environments = package_environments.as_ref().map_err(Clone::clone)?;
    let (Some(category), Some(pf)) = (environment.get("CATEGORY"), environment.get("PF")) else {
        return Ok(());
    };
    if let Some(settings) = package_environments.get(&format!("{category}/{pf}")) {
        // config.environ (config.py:3259-3268) applies the environ_whitelist
        // filter to configdict["pkg"] like every other layer.
        environment.extend(
            settings
                .iter()
                .filter(|(name, _)| {
                    !saved_environment || crate::session_phase_env::environ_whitelisted(name)
                })
                .map(|(name, value)| (name.clone(), value.clone())),
        );
    }
    Ok(())
}

struct InstalledLifecycle {
    context: crate::executor::PhaseContext,
    run_prerm: bool,
    run_postrm: bool,
    staging_dir: PathBuf,
}

impl Drop for InstalledLifecycle {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.staging_dir);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ResumeOptionState {
    fetchonly: bool,
    getbinpkg: bool,
    usepkg: bool,
    usepkgonly: bool,
    buildpkg: bool,
    buildpkgonly: bool,
    keep_going: bool,
    onlydeps: bool,
    oneshot: bool,
    /// `--deep` and `--update`, which resume_depgraph's params ("deep") and
    /// `_want_update_pkg` read back from the restored myopts.
    deep: bool,
    update: bool,
}

/// A resolution as Portage's `backtrack_depgraph` hands it back: the
/// outcome, whether there is a merge list (`_mergelist_str` versus None) and
/// the autounmask USE changes recorded on the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutounmaskState {
    pub outcome: ResolveOutcome,
    pub has_mergelist: bool,
    /// `_needed_use_config_changes`: per cpv, each changed flag and whether
    /// autounmask enables it.
    pub use_changes: crate::depgraph::UseChanges,
    /// The package type the depgraph selected for each planned merge.
    pub merge_sources: HashMap<String, crate::depgraph::ResolvedPackageSource>,
}

struct SessionResolveOutcome {
    outcome: ResolveOutcome,
    plan: Vec<ResolverPlanItem>,
    /// `_dynamic_config.ignored_binaries` of the run.
    ignored_binaries: Vec<crate::depgraph::IgnoredBinary>,
    /// display_problems' `_missing_args` and `_pprovided_args`.
    argument_problems: crate::session_targets::ArgumentProblems,
    /// The package whose dependency failed, for Portage's backtrack count:
    /// an ebuild or the installed (nomerge) package, which runtime_pkg_mask
    /// masks by separate backtrack steps (it holds Package instances).
    missing_parent: Option<crate::depgraph::FailedParent>,
    /// The packages and argument that pulled in an unsatisfied atom.
    missing_chain: crate::depgraph::MissingChain,
    /// The path from the failed dependency back to its argument.
    unsatisfied_chain: Option<UnsatisfiedParents>,
    /// `ResolvePlanOutcome::unsatisfied_for_display`, with their chains.
    unsatisfied_for_display: Vec<(String, UnsatisfiedParents)>,
    /// Whether there is a merge list to report: always for a successful
    /// graph, and for a failed one whose list was non-empty before the
    /// `--onlydeps` argument packages were removed from it (so an emptied
    /// list stays an empty list rather than None).
    has_mergelist: bool,
    /// Portage's backtrack count for this result (`backtrack: N/20`).
    backtracked: usize,
    /// The part of `backtracked` the session's Backtracker counted
    /// (`backtracked` in `_backtrack_depgraph` when this run was reached),
    /// without the resolver's own masks (`count_internal_masks`).
    backtrack_steps: usize,
    /// Updates a successful run reached only by masking them for a missing
    /// dependency (`depgraph._get_missed_updates`).
    missed_updates: Vec<MissedUpdate>,
    /// The masked installed packages of the final graph
    /// (`ResolvePlanOutcome::masked_installed`).
    masked_installed: Vec<crate::depgraph::MaskedCandidate>,
    /// The @selected/@system/@world members kept as their installed package
    /// for lack of a visible ebuild, which `_resolve` puts in
    /// `_unsatisfied_deps_for_display` (depgraph.py:5632-5652).
    unsatisfied_set_members: Vec<crate::session_targets::ExpandedTarget>,
    /// The resolver's own parent-version retries for a missing dependency
    /// (`ResolvePlanOutcome::missing_dep_masks`).
    missing_dep_masks: Vec<(String, String)>,
    /// `ResolvePlanOutcome::conflict_missed_updates`.
    conflict_missed_updates: Vec<crate::slot_conflict::ConflictMissedUpdate>,
    /// `ResolvePlanOutcome::config_steps`.
    config_steps: usize,
    /// `ResolvePlanOutcome::circular_dependency`: the parameter the backtrack
    /// nodes created from this run copy.
    circular_dependency: crate::depgraph::CircularDependency,
    /// `ResolvePlanOutcome::circular_deps_for_display`.
    circular_deps_for_display: bool,
    /// `ResolvePlanOutcome::mask_steps`.
    mask_steps: usize,
    /// `ResolvePlanOutcome::slot_operator_replace_installed`: the parameter
    /// the backtrack nodes created from this run copy.
    slot_operator_replace_installed: BTreeSet<String>,
    /// `ResolvePlanOutcome::slot_operator_mask_built`: the parameter the
    /// backtrack nodes created from this run copy.
    slot_operator_mask_built: Vec<(String, crate::depgraph::ResolvedPackageSource)>,
    /// The backtrack node's circular_dependency and
    /// slot_operator_replace_installed this run was resolved with (empty for
    /// the root node). The autounmask USE reruns of a run keep them, like
    /// `runtime_masks`.
    backtrack_config: NodeConfig,
    /// Whether this run recorded an autounmask change, so need_config_change
    /// stops `_backtrack_depgraph` after it
    /// (`ResolvePlanOutcome::autounmask_change_recorded`).
    autounmask_change_recorded: bool,
    /// The backtracker's runtime_pkg_mask this run was resolved with, each
    /// with the dependency it was masked for. The autounmask USE reruns of a
    /// run keep them: they continue that run.
    runtime_masks: Vec<BacktrackMask>,
    /// The autounmask USE changes this run holds, its own and those carried
    /// over from the runs backtracking went through
    /// (`ResolvePlanOutcome::use_changes_recorded`).
    use_changes_recorded: crate::depgraph::UseChanges,
    /// `_need_restart` from a USE change of this run
    /// (`ResolvePlanOutcome::use_change_restart`), the USE reruns that
    /// continue it included.
    use_change_restart: bool,
    /// `ResolvePlanOutcome::use_change_restart_at`.
    use_change_restart_at: Option<(String, crate::slot_conflict::ConflictParent, Atom)>,
    /// The digraph --tree displays (`ResolvePlanOutcome::display_graph`).
    display_graph: crate::depgraph::DisplayGraph,
    /// The run's "slot conflict" backtrack info
    /// (`ResolvePlanOutcome::slot_conflict`).
    slot_conflict: Vec<crate::depgraph::SlotConflictChoice>,
    /// The slot conflicts left in this run's graph
    /// (`ResolvePlanOutcome::conflict_graph`).
    conflict_graph: Option<crate::slot_conflict::ConflictGraph>,
    /// The packages this failed run's graph held
    /// (`ResolvePlanOutcome::graph_packages`).
    graph_packages: Vec<crate::depgraph::GraphPackage>,
    /// The dep chain of each USE-changed package in this run's graph
    /// (`ResolvePlanOutcome::use_change_chains`).
    use_change_chains: BTreeMap<String, crate::depgraph::MissingChain>,
    /// The dep chain of each package in this run's graph with a keyword,
    /// package.mask or license change
    /// (`ResolvePlanOutcome::unmask_change_chains`).
    unmask_change_chains: BTreeMap<String, crate::depgraph::MissingChain>,
    /// The tasks and unsolvable blockers of a run that failed on blockers
    /// (`ResolvePlanOutcome::blocked`).
    blocked: Option<crate::depgraph::BlockedSerialization>,
    /// What `_show_circular_deps` prints for the run
    /// (`ResolvePlanOutcome::circular_report`).
    circular_report: Option<Box<crate::circular_deps::CircularDepsReport>>,
}

impl SessionResolveOutcome {
    /// The `_feedback_config` parameters the backtrack nodes created from
    /// this run copy.
    fn node_config(&self) -> NodeConfig {
        NodeConfig {
            circular_dependency: self.circular_dependency.clone(),
            slot_operator_replace_installed: self.slot_operator_replace_installed.clone(),
            slot_operator_mask_built: self.slot_operator_mask_built.clone(),
            prune_rebuilds: self.backtrack_config.prune_rebuilds,
        }
    }

    /// `success` in `_backtrack_depgraph`: the run resolved, and did not end
    /// its first pass on a slot conflict (which records "slot conflict"
    /// backtrack info and needs a restart, whatever later retries found).
    fn succeeded_without_restart(&self) -> bool {
        self.outcome.error.is_none() && self.slot_conflict.is_empty()
    }
}

/// `_get_missed_updates`' runtime_pkg_mask candidates (`for pkg,
/// mask_reasons in runtime_pkg_mask.items()`, then `for mask_type,
/// parent_atoms in mask_reasons.items(): if not parent_atoms: continue; ...;
/// break`): the first mask type of a package with parent atoms.
fn mask_missed_candidates(masks: &[BacktrackMask]) -> Vec<MissedCandidate> {
    let mut candidates: Vec<MissedCandidate> = Vec::new();
    let mut seen: Vec<&RuntimeMask> = Vec::new();
    for mask in masks {
        if seen.contains(&&mask.mask) {
            continue;
        }
        seen.push(&mask.mask);
        let reason = masks
            .iter()
            .filter(|other| other.mask == mask.mask)
            .find_map(|other| match &other.info {
                MaskInfo::MissingDependency(atom) => Some(MissedCandidate::MissingDependency {
                    mask: other.mask.clone(),
                    atom: atom.clone(),
                }),
                MaskInfo::SlotConflict {
                    parent_atoms,
                    missed_update,
                } => (!parent_atoms.is_empty())
                    .then(|| MissedCandidate::SlotConflict(missed_update.clone())),
            });
        candidates.extend(reason);
    }
    candidates
}

/// `_get_missed_updates`' candidates from the resolver's own passes: the
/// parent versions it rejected for a missing dependency and its
/// `_conflict_missed_update` (`chain(runtime_pkg_mask.items(),
/// _conflict_missed_update.items())`).
fn internal_missed_candidates(resolved: &SessionResolveOutcome) -> Vec<MissedCandidate> {
    resolved
        .missing_dep_masks
        .iter()
        .map(|(cpv, atom)| MissedCandidate::MissingDependency {
            mask: RuntimeMask {
                cpv: cpv.clone(),
                installed: false,
                source: crate::depgraph::ResolvedPackageSource::Source,
            },
            atom: Some(atom.clone()),
        })
        .chain(
            resolved
                .conflict_missed_updates
                .iter()
                .cloned()
                .map(MissedCandidate::SlotConflict),
        )
        .collect()
}

/// One entry of `depgraph._get_missed_updates`: an update the successful
/// run skipped, the highest one per slot, reported by `_show_missed_update`.
#[derive(Debug, Clone)]
struct MissedUpdate {
    /// The skipped package.
    cpv: String,
    /// Its package type: the binary package instance or the ebuild
    /// backtracking masked.
    source: crate::depgraph::ResolvedPackageSource,
    /// The package the run selected in that slot.
    selected: String,
    selected_installed: bool,
    reason: MissedReason,
}

/// The mask type `_get_missed_updates` keeps for a [`MissedUpdate`].
#[derive(Debug, Clone)]
enum MissedReason {
    /// A `runtime_pkg_mask` "missing dependency" entry:
    /// `_show_missed_update_unsatisfied_dep` reports it.
    MissingDependency {
        /// The dependency it could not satisfy.
        atom: String,
        /// `_show_unsatisfied_dep(..., check_backtrack=True)` raised
        /// `_backtrack_mask`: the atom's own candidates were masked by
        /// backtracking, so only the slot is listed.
        backtrack_masked: bool,
    },
    /// A `_conflict_missed_update` "slot conflict" entry:
    /// `_show_missed_update_slot_conflicts` reports it.
    SlotConflict(crate::slot_conflict::ConflictMissedUpdate),
}

/// An entry `_get_missed_updates` reads: a `runtime_pkg_mask` "missing
/// dependency" mask with its atom, or a `_conflict_missed_update` entry.
#[derive(Debug, Clone)]
enum MissedCandidate {
    MissingDependency {
        mask: RuntimeMask,
        atom: Option<String>,
    },
    SlotConflict(crate::slot_conflict::ConflictMissedUpdate),
}

/// One `runtime_pkg_mask` entry of Portage's backtracker: a package
/// instance, the installed one or the ebuild of the same version.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeMask {
    cpv: String,
    installed: bool,
    /// The binary package instance when the masked package is one.
    source: crate::depgraph::ResolvedPackageSource,
}

impl RuntimeMask {
    /// Whether this masks the binary package `candidate`.
    fn masks_binary(&self, candidate: &crate::depgraph::BinaryPackageCandidate) -> bool {
        !self.installed && self.cpv == candidate.cpv && self.source == candidate.source()
    }

    /// Whether this masks the ebuild of its cpv.
    fn masks_ebuild(&self) -> bool {
        !self.installed && !self.source.is_binary()
    }
}

/// The mask info of one `runtime_pkg_mask` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MaskInfo {
    /// `{"missing dependency": {(pkg, root, atom)}}` (`_feedback_missing_dep`),
    /// with the unsatisfied atom.
    MissingDependency(Option<String>),
    /// `{"slot conflict": parent_atoms}` (`_feedback_slot_conflict`): the
    /// (parent, atom) pairs the masked package does not match, and what
    /// `_get_missed_updates` shows of them.
    SlotConflict {
        parent_atoms: Vec<(crate::depgraph::ConflictParent, String)>,
        missed_update: crate::slot_conflict::ConflictMissedUpdate,
    },
}

/// One `runtime_pkg_mask` entry of a backtrack node.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BacktrackMask {
    mask: RuntimeMask,
    info: MaskInfo,
}

/// The parameters `Backtracker._feedback_config` carries into a node that a
/// run starts from besides runtime_pkg_mask and the USE changes:
/// circular_dependency, slot_operator_replace_installed,
/// slot_operator_mask_built and prune_rebuilds (backtracking.py:218-222,
/// 237-257).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct NodeConfig {
    circular_dependency: crate::depgraph::CircularDependency,
    slot_operator_replace_installed: BTreeSet<String>,
    slot_operator_mask_built: Vec<(String, crate::depgraph::ResolvedPackageSource)>,
    prune_rebuilds: bool,
}

/// A `_BacktrackNode`: its parameter's runtime_pkg_mask, its `mask_steps`
/// and the USE, keyword, package.mask and license changes and config
/// `_feedback_config` carried into it (`needed_use_config_changes`,
/// `needed_unstable_keywords`, `needed_p_mask_changes`,
/// `needed_license_changes`).
#[derive(Debug, Clone)]
struct BacktrackNode {
    masks: Vec<BacktrackMask>,
    mask_steps: usize,
    use_changes: crate::depgraph::UseChanges,
    unstable_keywords: Vec<String>,
    p_mask_changes: Vec<String>,
    license_changes: Vec<crate::depgraph::LicenseChange>,
    config: NodeConfig,
}

/// What the first resolution's own `_feedback_config` steps left for
/// [`Session::portage_backtrack`]: the config of the node its run belongs
/// to, and how many restarts they counted.
struct FirstRunConfig {
    config: NodeConfig,
    steps: usize,
}

impl BacktrackNode {
    /// A copy of this node with one more mask step
    /// (`new_node.mask_steps += 1`) that masks each of `masks`
    /// (`runtime_pkg_mask.setdefault(pkg, {})[kind] = info`: the mask info of
    /// a package is a dict by kind, so masking it again for the same kind
    /// replaces that kind's info and keeps the others).
    fn with_masks(&self, masks: impl IntoIterator<Item = BacktrackMask>) -> Self {
        let mut node = self.clone();
        node.mask_steps += 1;
        for mask in masks {
            match node.masks.iter_mut().find(|entry| {
                entry.mask == mask.mask
                    && std::mem::discriminant(&entry.info) == std::mem::discriminant(&mask.info)
            }) {
                Some(entry) => entry.info = mask.info,
                None => node.masks.push(mask),
            }
        }
        node
    }

    /// [`Self::with_masks`] for one package.
    fn with_mask(&self, mask: BacktrackMask) -> Self {
        self.with_masks([mask])
    }

    /// `_BacktrackNode.__eq__` compares the parameters
    /// (`BacktrackParameter.__eq__`, backtracking.py:63-77: circular_dependency,
    /// USE changes and runtime_pkg_mask among them). runtime_pkg_mask is a
    /// dict keyed by Package instance and its "slot conflict" info is a set,
    /// so both compare in any order.
    fn same_parameters(&self, other: &Self) -> bool {
        let info_eq = |left: &MaskInfo, right: &MaskInfo| match (left, right) {
            (
                MaskInfo::SlotConflict {
                    parent_atoms: left, ..
                },
                MaskInfo::SlotConflict {
                    parent_atoms: right,
                    ..
                },
            ) => left.len() == right.len() && left.iter().all(|pair| right.contains(pair)),
            _ => left == right,
        };
        let same_set = |left: &[String], right: &[String]| {
            left.len() == right.len() && left.iter().all(|cpv| right.contains(cpv))
        };
        self.use_changes == other.use_changes
            && same_set(&self.unstable_keywords, &other.unstable_keywords)
            && same_set(&self.p_mask_changes, &other.p_mask_changes)
            && self.license_changes.len() == other.license_changes.len()
            && self
                .license_changes
                .iter()
                .all(|change| other.license_changes.contains(change))
            && self.config == other.config
            && self.masks.len() == other.masks.len()
            && self.masks.iter().all(|mask| {
                other
                    .masks
                    .iter()
                    .any(|entry| entry.mask == mask.mask && info_eq(&entry.info, &mask.info))
            })
    }

    /// `Backtracker._check_runtime_pkg_mask` ("If a package gets masked that
    /// caused other packages to be masked before, we revert the mask for
    /// other packages (bug 375573)"): an entry with "missing dependency"
    /// info is skipped; a "slot conflict" entry is valid when one of its
    /// conflict parents is not in runtime_pkg_mask (`if ppkg not in
    /// runtime_pkg_mask: entry_is_valid = True`), or when it has no conflict
    /// parents at all (the `any_conflict_parents` branch); one invalid entry
    /// rejects the node.
    ///
    /// `_emerge/resolver/backtracking.py:150-174`:
    /// `if "missing dependency" in mask_info ...: continue`, then
    /// `for ppkg, patom in mask_info.get("slot conflict", set()): ... if ppkg
    /// not in runtime_pkg_mask: entry_is_valid = True` and `else: if not
    /// any_conflict_parents: entry_is_valid = True` (bug 692746).
    fn runtime_pkg_mask_valid(&self) -> bool {
        let masked = |parent: &crate::depgraph::ConflictParent| match parent {
            crate::depgraph::ConflictParent::Argument(_) => false,
            crate::depgraph::ConflictParent::Package(package) => self.masks.iter().any(|mask| {
                mask.mask.cpv == package.cpv && mask.mask.installed == package.installed
            }),
        };
        self.masks.iter().all(|mask| match &mask.info {
            MaskInfo::MissingDependency(_) => true,
            MaskInfo::SlotConflict { parent_atoms, .. } => {
                let missing_dependency = self.masks.iter().any(|other| {
                    other.mask == mask.mask && matches!(other.info, MaskInfo::MissingDependency(_))
                });
                missing_dependency
                    || parent_atoms.is_empty()
                    || parent_atoms.iter().any(|(parent, _)| !masked(parent))
            }
        })
    }
}

/// `resolver/backtracking.py` `Backtracker`'s node bookkeeping.
#[derive(Debug)]
struct Backtracker {
    /// `_nodes`: every node added, explored or not, the root included.
    nodes: Vec<BacktrackNode>,
    /// `_unexplored_nodes`; `get` pops the last one.
    unexplored: Vec<BacktrackNode>,
    max_depth: usize,
}

impl Backtracker {
    fn new(root: BacktrackNode, max_depth: usize) -> Self {
        Self {
            nodes: vec![root],
            unexplored: Vec::new(),
            max_depth,
        }
    }

    /// `Backtracker._add(node, explore)`: a node is dropped when
    /// `_check_runtime_pkg_mask` rejects it, when it takes more than
    /// `max_depth` mask steps, or when a node with the same parameters was
    /// added before (`node not in self._nodes`); otherwise it is recorded,
    /// and queued for exploring when `explore` (backtracking.py:118-129).
    fn add(&mut self, node: BacktrackNode, explore: bool) {
        if !node.runtime_pkg_mask_valid() {
            return;
        }
        if node.mask_steps <= self.max_depth
            && !self.nodes.iter().any(|added| added.same_parameters(&node))
        {
            if explore {
                self.unexplored.push(node.clone());
            }
            self.nodes.push(node);
        }
    }

    /// `Backtracker.get`: the last unexplored node.
    fn get(&mut self) -> Option<BacktrackNode> {
        self.unexplored.pop()
    }

    /// `Backtracker.__len__` (`len(self._unexplored_nodes)`), which `while
    /// backtracker:` and `elif backtracker:` test.
    fn has_unexplored(&self) -> bool {
        !self.unexplored.is_empty()
    }
}

/// The backtrack info of one failed run (`get_backtrack_infos`).
struct RunFeedback<'a> {
    failure: Option<&'a ResolveFailure>,
    /// The "missing dependency" parent the run recorded.
    missing_parent: Option<RuntimeMask>,
    /// The "slot conflict" info (`ResolvePlanOutcome::slot_conflict`).
    slot_conflict: &'a [crate::depgraph::SlotConflictChoice],
    /// The unsatisfied atom as written (`dep.atom.unevaluated_atom`).
    unevaluated: Option<&'a str>,
    /// The run recorded `config["prune_rebuilds"]`
    /// ([`Session::needs_prune_rebuilds`]).
    prune_rebuilds: bool,
}

/// One entry of Portage's `_needed_use_config_changes`: the package, its
/// USE adjustments and the dependency path that required them. The entry is
/// keyed by the ebuild Package it was recorded for, not a bare cpv.
struct NeededUseChange {
    package: crate::depgraph::EbuildIdentity,
    changes: BTreeMap<String, bool>,
    chain: crate::depgraph::MissingChain,
}

/// The "(dependency required by ...)" chain of an unsatisfied dependency.
#[derive(Debug, Clone)]
struct UnsatisfiedParents {
    /// The selected packages whose dependency failed, innermost first.
    packages: Vec<String>,
    /// The argument (or sets and argument) at the root, innermost first.
    roots: Vec<String>,
    /// The failed dependency atom as written (`unevaluated_atom`).
    atom: Option<String>,
    /// The packages traversed as installed (nomerge) packages.
    installed: Vec<String>,
    /// Each parent's dependency atom the failure came through (evaluated and
    /// as written), aligned with `packages` when the traces agree.
    use_atoms: Vec<crate::depgraph::ChainParent>,
    /// The dependency's parent is a SetArg, whose chain `_show_unsatisfied_dep`
    /// prints (it skips only an AtomArg parent).
    set_parent: bool,
    /// The parents that are ebuilds where the depgraph's db shows a binary
    /// package of their cpv (a binary instance backtracking masked).
    ebuild_parents: Vec<String>,
    /// The DependencyArg the chain's walk ended at (an AtomArg or a SetArg,
    /// `@__auto_slot_operator_replace_installed__` included), when known.
    argument_parent: Option<crate::slot_conflict::ArgumentParent>,
}

/// What `_spinner_stop` reports after dependency calculation.
#[derive(Debug, Clone, Copy, Default)]
struct ResolutionStats {
    elapsed: std::time::Duration,
    backtracked: usize,
    /// action_build's resume branch: resume_depgraph never backtracks, and
    /// its timing line has no backtrack count.
    resume: bool,
}

impl Session {
    /// The session with the environment emerge was started with (see
    /// [`Self::calling_environment`]).
    #[must_use]
    pub fn with_calling_environment(
        mut self,
        environment: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        self.calling_environment = environment.into_iter().collect();
        self
    }

    /// `ROOT`: `eroot` without the `EPREFIX` at its end.
    pub(crate) fn target_root(&self) -> PathBuf {
        target_root_of(&self.eroot, &self.eprefix)
    }

    /// The config root, ROOT and EPREFIX this session's config was read
    /// with.
    pub(crate) fn portage_roots(&self) -> crate::config::PortageRoots {
        crate::config::PortageRoots {
            config_root: self.config_root.clone(),
            target_root: self.target_root(),
            eprefix: self.eprefix.clone(),
        }
    }

    /// Loads a session from a config root and install root. Pass `/` for both
    /// to operate on the host system (read-only until an explicit merge).
    pub fn load(
        config_root: impl AsRef<Path>,
        eroot: impl AsRef<Path>,
    ) -> Result<Self, SessionError> {
        Self::load_with_depcachedir(config_root, eroot, "", None)
    }

    /// [`Session::load`] with `PORTAGE_DEPCACHEDIR` taken from the
    /// environment, which overrides make.conf as in Portage's config.
    ///
    /// Without either, the dependency cache is `${EROOT}/var/cache/edb/dep`.
    /// Portage uses `${EPREFIX}/var/cache/edb/dep` and moves under ROOT only
    /// when that is not writable; diverge always stays under ROOT, so a run
    /// against a separate ROOT never writes the host's cache. Either location
    /// changes only which ebuilds are regenerated, not the metadata.
    ///
    /// `eprefix` is Portage's `EPREFIX`: `eroot` is `ROOT` with it appended
    /// (see `session_roots`), and the config's root variables are expanded
    /// with ROOT, not EROOT (config.py:457-464).
    pub fn load_with_depcachedir(
        config_root: impl AsRef<Path>,
        eroot: impl AsRef<Path>,
        eprefix: &str,
        depcachedir: Option<PathBuf>,
    ) -> Result<Self, SessionError> {
        let config_root = config_root.as_ref().to_path_buf();
        let eroot = eroot.as_ref().to_path_buf();
        let eprefix = eprefix.to_string();

        let (profile, profile_paths) = load_profile(&config_root)?;
        let roots = crate::config::PortageRoots {
            config_root: config_root.clone(),
            target_root: target_root_of(&eroot, &eprefix),
            eprefix: eprefix.clone(),
        };
        let config = PortageConfig::load_with_roots(&roots, &profile_paths)
            .map_err(|error| SessionError::Config(error.to_string()))?;
        let variables: HashMap<String, String> =
            config.variables.values.clone().into_iter().collect();
        let repos = repo_configs_from_typed(&config_root, &config);
        let profile = profile
            .map(|profile| {
                profile.with_repository_license_groups(
                    repos.iter().map(|repo| repo.location.join("profiles")),
                )
            })
            .transpose()
            .map_err(|error| SessionError::Config(format!("profile: {error}")))?
            .map(|mut profile| {
                profile.conf_layer = Some(config.variables.conf_values.clone());
                profile
            });
        let root_role = if target_root_paths_differ(&config_root, &eroot) {
            RootRole::Target
        } else {
            RootRole::Running
        };
        // doebuild_environment names the depend phase's build directories
        // under PORTAGE_TMPDIR, realpath'd.
        let portage_tmpdir = config.variables.values.get("PORTAGE_TMPDIR").map_or_else(
            || PathBuf::from(crate::repository::DEFAULT_PORTAGE_TMPDIR),
            PathBuf::from,
        );
        // ebuild.sh runs the depend phase in the PORTAGE_PYM_PATH of the
        // running Portage. diverge reads only the configured root, so it
        // finds that installation only when the target root is the running
        // root; for another ROOT the running root's Portage is not looked up.
        let depend_phase = crate::repository::DependPhaseDirs {
            portage_tmpdir,
            portage_pym_path: match root_role {
                RootRole::Running => crate::portage_install::portage_pym_path(&eroot),
                RootRole::Target => None,
            },
        };
        let depcachedir = depcachedir
            .or_else(|| {
                variables
                    .get("PORTAGE_DEPCACHEDIR")
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| eroot.join("var/cache/edb/dep"));
        let available = load_repositories(&repos, root_role, &depend_phase, &depcachedir)?;
        let installed = vardb::load(vardb::vdb_path(&eroot))
            .map(|db| package_db_for_root(db, root_role, crate::dbapi::DbKind::Installed))
            .map_err(|e| SessionError::Vardb(e.to_string()))?;

        Ok(Self {
            config_root,
            eroot,
            eprefix,
            variables,
            calling_environment: BTreeMap::new(),
            available,
            installed,
            profile,
            repos,
        })
    }

    /// The system arch keyword (`ARCH`), defaulting to `amd64` when unset.
    pub fn arch(&self) -> String {
        self.variables
            .get("ARCH")
            .cloned()
            .or_else(|| {
                self.profile
                    .as_ref()
                    .and_then(|p| p.variables.get("ARCH").cloned())
            })
            .unwrap_or_else(|| "amd64".to_string())
    }

    /// The accepted keywords (`ACCEPT_KEYWORDS`) as a token list.
    pub fn accept_keywords(&self) -> Vec<String> {
        self.configured_tokens("ACCEPT_KEYWORDS")
    }

    /// The globally enabled USE flags (`USE`) as a set.
    pub fn use_flags(&self) -> Vec<String> {
        self.configured_tokens("USE")
    }

    pub(crate) fn has_target_root(&self) -> bool {
        target_root_paths_differ(&self.config_root, &self.eroot)
    }

    /// USE_EXPAND state from every configuration layer: Portage reads
    /// IUSE_IMPLICIT and the USE_EXPAND variables through the whole config
    /// (config._calc_iuse_effective, config.py:2328-2354), make.conf
    /// included unless the profile lists them in PROFILE_ONLY_VARIABLES.
    pub(crate) fn use_expand_config(&self) -> crate::profile::UseExpandConfig {
        crate::profile::use_expand_config(|name| self.configured_tokens(name))
    }

    pub(crate) fn configured_tokens(&self, name: &str) -> Vec<String> {
        let mut tokens = self
            .profile
            .as_ref()
            .map(|profile| profile.incremental_tokens(name))
            .unwrap_or_default();
        if let Some(value) = self.variables.get(name) {
            for token in value.split_whitespace() {
                if token == "-*" {
                    tokens.clear();
                } else if let Some(removed) = token.strip_prefix('-') {
                    tokens.retain(|existing| existing != removed);
                } else if !tokens.iter().any(|existing| existing == token) {
                    tokens.push(token.to_string());
                }
            }
        }
        tokens
    }

    /// The global USE operations in the order Portage's `config.regenerate`
    /// stacks its layers (USE_ORDER, lowest first): the profile's "defaults"
    /// layer, then the "conf" layer (make.conf's USE, followed by the
    /// `*/*` package.use tokens `extract_global_USE_changes` appends to it).
    /// Inside each layer regenerate applies the USE tokens and then the
    /// layer's USE_EXPAND variables; those are not in `myincrementals`, so a
    /// variable a layer sets first removes every flag with its prefix
    /// (`is_not_incremental`) and then adds its values, skipping `-value`
    /// tokens. That is written here as a `-prefix_*` operation, which
    /// regenerate's `x[-2:] == "_*"` branch also accepts in USE itself. A
    /// make.conf PYTHON_TARGETS therefore replaces the profile's instead of
    /// adding to it.
    ///
    /// Returns the "defaults" layer's operations and the "conf" layer's
    /// apart: setcpv puts the profiles' package.use into "defaults"
    /// (config.py:1963-1990), below "conf", so the resolver applies a
    /// package's profile package.use between the two.
    fn global_use_layers(&self) -> (Vec<String>, Vec<String>) {
        let use_expand = self.configured_tokens("USE_EXPAND");
        let push_layer =
            |operations: &mut Vec<String>,
             use_value: Option<&str>,
             extra: &[String],
             expand_value: &dyn Fn(&str) -> Option<Vec<String>>| {
                operations.extend(
                    use_value
                        .unwrap_or_default()
                        .split_whitespace()
                        .map(str::to_string),
                );
                operations.extend(extra.iter().cloned());
                for name in &use_expand {
                    let Some(values) = expand_value(name) else {
                        continue;
                    };
                    let prefix = format!("{}_", name.to_ascii_lowercase());
                    operations.push(format!("-{prefix}*"));
                    operations.extend(
                        values
                            .iter()
                            .filter(|value| !value.starts_with('-'))
                            .map(|value| format!("{prefix}{value}")),
                    );
                }
            };
        let mut defaults = Vec::new();
        if let Some(profile) = &self.profile {
            push_layer(
                &mut defaults,
                profile.variables.get("USE").map(String::as_str),
                &[],
                &|name| {
                    profile
                        .variables
                        .contains_key(name)
                        .then(|| profile.incremental_tokens(name))
                },
            );
        }
        let global_use = self
            .profile
            .as_ref()
            .map(|profile| profile.user_global_use.as_slice())
            .unwrap_or_default();
        // A session loaded from disk keeps make.conf apart from the merged
        // variables; one built in memory carries make.conf in `variables`.
        let conf_layer = self
            .profile
            .as_ref()
            .and_then(|profile| profile.conf_layer.as_ref());
        let conf = |name: &str| match conf_layer {
            Some(layer) => layer.get(name),
            None => self.variables.get(name),
        };
        let mut conf_operations = Vec::new();
        push_layer(
            &mut conf_operations,
            conf("USE").map(String::as_str),
            global_use,
            &|name| conf(name).map(|value| value.split_whitespace().map(str::to_string).collect()),
        );
        (defaults, conf_operations)
    }

    /// ACCEPT_LICENSE, a lazily evaluated incremental (config.py:2721-2731):
    /// every layer's tokens in order (profiles, then make.globals/make.conf),
    /// pruned at the last `*` or `-*` with negative tokens kept for the
    /// matcher, and `* -@EULA` when that leaves nothing.
    pub(crate) fn accept_license(&self) -> Vec<String> {
        let tokens: Vec<String> = self
            .configured_layers("ACCEPT_LICENSE")
            .flat_map(|value| value.split_whitespace().map(str::to_string))
            .collect();
        let pruned = crate::util::prune_incremental(&tokens);
        if pruned.is_empty() {
            vec!["*".to_string(), "-@EULA".to_string()]
        } else {
            pruned.to_vec()
        }
    }

    fn has_configured_value(&self, name: &str) -> bool {
        self.configured_value(name).is_some()
    }

    /// The value of `name` in the last configuration layer that sets it
    /// (see [`Self::configured_layers`]).
    pub(crate) fn configured_value(&self, name: &str) -> Option<&str> {
        self.configured_layers(name).last()
    }

    /// The values of `name` in each configuration layer that sets it,
    /// lowest first: the profile's, then the session's own variables
    /// (make.globals, make.conf and the environment).
    fn configured_layers<'s>(&'s self, name: &str) -> impl Iterator<Item = &'s str> + use<'s> {
        let profile = self
            .profile
            .as_ref()
            .and_then(|profile| profile.variables.get(name));
        profile
            .into_iter()
            .chain(self.variables.get(name))
            .map(String::as_str)
    }

    /// Builds the resolver parameters from this session's configuration and the
    /// request options.
    pub fn resolve_params(&self, request: &EmergeRequest) -> ResolveParams {
        self.resolve_params_with_policy(request, self.repository_policy().ok().flatten())
    }

    /// [`Self::resolve_params`] with the repository policy already loaded.
    fn resolve_params_with_policy(
        &self,
        request: &EmergeRequest,
        repository_policy: Option<crate::profile::RepositoryPolicySet>,
    ) -> ResolveParams {
        let masks = self
            .profile
            .as_ref()
            .map(|p| p.package_mask.clone())
            .unwrap_or_default();
        let unmasks = self
            .profile
            .as_ref()
            .map(|profile| profile.package_unmask.clone())
            .unwrap_or_default();
        let use_force = self
            .profile
            .as_ref()
            .map(|profile| profile.use_force.clone())
            .unwrap_or_default();
        let use_mask = self
            .profile
            .as_ref()
            .map(|profile| profile.use_mask.clone())
            .unwrap_or_default();
        let accept_keywords = self.accept_keywords();
        let (mut use_tokens, conf_use_tokens) = self.global_use_layers();
        use_tokens.extend(conf_use_tokens.iter().cloned());
        if self
            .configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "test")
            && !self.configured_flag_disabled("USE", "test")
            && !use_tokens.iter().any(|flag| flag == "test")
        {
            use_tokens.push("test".to_string());
        }
        let autounmask = autounmask_params(&request.options);
        let mut params = ResolveParams::default()
            .with_eroot(&self.eroot)
            .with_arch(self.arch())
            .with_use_tokens(use_tokens)
            .with_conf_use_tokens(conf_use_tokens)
            .with_update(request.options.update)
            .with_excluded_installed(
                self.installed
                    .cpv_all()
                    .into_iter()
                    .filter(|cpv| self.package_matches_option_atoms(cpv, &request.options.exclude))
                    .collect(),
            )
            .with_update_if_installed(request.options.update_if_installed)
            // Portage create_depgraph_params: --newrepo, --reinstall,
            // --noreplace, --changed-deps and --changed-slot imply selective
            // (--update and --newuse are carried by their own params);
            // --reinstall-atoms is not in that list. The pops for --emptytree
            // and --selective=n live in with_selective_dropped below, the one
            // place that removes selective.
            .with_selective(
                request.options.selective
                    || request.options.noreplace
                    || request.options.reinstall.is_some()
                    || request.options.newrepo
                    || request.options.changed_deps.is_yes()
                    || request.options.changed_slot.is_yes(),
            )
            .with_newuse(
                request.options.newuse
                    || request.options.changed_use
                    || reinstall_changed_use(&request.options),
            )
            .with_changed_use_only(
                !request.options.newuse
                    && (request.options.changed_use || reinstall_changed_use(&request.options)),
            )
            .with_changed_deps(request.options.changed_deps.is_yes())
            .with_dynamic_deps(
                request.options.dynamic_deps != crate::cli::YesNo::No && !request.options.nodeps,
            )
            .with_built_build_deps(built_build_deps(&request.options))
            .with_emptytree(request.options.emptytree)
            .with_tree_mode(request.options.tree)
            .with_cross_root(self.has_target_root())
            // create_depgraph_params pops 'selective' for --emptytree
            // (`if "--emptytree" in myopts: ... myparams.pop("selective", None)`)
            // and, last of all, for --selective=n
            // (`if myopts.get("--selective") == "n": myparams.pop("selective", None)`),
            // whatever implied it: --update, --newuse, --noreplace, ... The
            // resolver reads that through its selective_target().
            .with_selective_dropped(
                request.options.emptytree
                    || request.options.selective_value == crate::cli::YesNo::No,
            )
            .with_test_deps(request.options.with_test_deps.is_yes())
            .with_soname_deps(request.options.ignore_soname_deps == crate::cli::YesNo::No)
            .with_complete_graph(complete_graph_param(&request.options))
            .with_implicit_system_deps(
                request.options.implicit_system_deps != crate::cli::YesNo::No,
            )
            .with_circular_max_use_flags(
                self.variables
                    .get("PORTAGE_CIRCULAR_MAX_USE_FLAGS")
                    .cloned(),
            )
            .with_complete_if_new(
                request.options.complete_graph_if_new_use != crate::cli::YesNo::No,
                request.options.complete_graph_if_new_ver != crate::cli::YesNo::No,
                request.options.rebuild_if_new_slot != crate::cli::YesNo::No,
            )
            .with_autounmask(autounmask.autounmask)
            .with_autounmask_keep_keywords(autounmask.keep_keywords)
            .with_autounmask_keep_masks(autounmask.keep_masks)
            .with_autounmask_keep_license(autounmask.keep_license)
            .with_autounmask_backtrack(request.options.autounmask_backtrack.is_yes())
            // _autounmask_levels yields the USE level only when
            // `_autounmask is True` and `not autounmask_keep_use`
            // (depgraph.py:7492-7507).
            .with_autounmask_use_changes(autounmask.autounmask && !autounmask.keep_use)
            .with_session_backtracks_missing_deps(true)
            .with_accept_keywords(accept_keywords)
            .with_masks(masks)
            .with_unmasks(unmasks)
            .with_use_force(use_force)
            .with_use_mask(use_mask);
        let rebuild = crate::depgraph::RebuildPolicy::default()
            .with_if_new_slot(request.options.rebuild_if_new_slot.is_yes())
            .with_if_new_revision(request.options.rebuild_if_new_rev.is_yes())
            .with_if_new_version(request.options.rebuild_if_new_ver.is_yes())
            .with_if_unbuilt(request.options.rebuild_if_unbuilt.is_yes())
            .with_exclude(request.options.rebuild_exclude.clone())
            .with_ignore(request.options.rebuild_ignore.clone());
        params = params.with_rebuild_policy(rebuild);
        if let Some(limit) = request.options.backtrack {
            params = params.with_backtrack_limit(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        let rebuilt_binaries = request.options.rebuilt_binaries.is_yes()
            || (request.options.rebuilt_binaries == crate::cli::YesNo::Unset
                && request.options.usepkgonly
                && request.options.deep
                && request.options.update);
        if rebuilt_binaries {
            params = params.with_rebuilt_binaries(request.options.rebuilt_binaries_timestamp);
        }
        let features = self.configured_tokens("FEATURES");
        let feature = |name: &str| features.iter().any(|token| token == name);
        let proactive = feature("buildpkg-proactive");
        if request.options.usepkg || proactive {
            // A broken Packages index leaves no binary packages here; the
            // merge reports its error (resolve_binary_merge). Without
            // --usepkg the depgraph selects no binary package, but the
            // buildpkg-proactive test still matches the bintree, whose dbapi
            // populates PKGDIR on first use (depgraph.py:8089-8091).
            let candidates = self.binary_candidates(request).unwrap_or_default();
            let mut policy = self
                .binary_selection_policy(request, candidates)
                .with_buildpkg_proactive(proactive)
                .with_binpkg_wanted(crate::depgraph::BinpkgWanted {
                    buildpkg: feature("buildpkg"),
                    buildsyspkg: feature("buildsyspkg"),
                    // make.globals enables buildpkg-live (cnf/make.globals:77-78);
                    // only make.conf can take it away.
                    buildpkg_live: feature("buildpkg-live")
                        || !self.variables.get("FEATURES").is_some_and(|value| {
                            value
                                .split_whitespace()
                                .any(|token| token == "-buildpkg-live" || token == "-*")
                        }),
                    exclude: request.options.buildpkg_exclude.clone(),
                });
            if !request.options.usepkg {
                policy.mode = crate::depgraph::BinarySelectionMode::Disabled;
            }
            params = params.with_binary_policy(policy);
        }
        // create_depgraph_params.py:176-178: `if "--emptytree" in myopts:
        // ... myparams["deep"] = True`, whatever --deep=<n> set (:157-159).
        // It matters for an --exclude'd installed package that --emptytree
        // still selects (depgraph.py:7919-7930): its deps are walked.
        params = if request.options.emptytree {
            params.with_deep(true)
        } else if let Some(depth) = request.options.deep_depth {
            params.with_depth(usize::try_from(depth).unwrap_or(usize::MAX))
        } else {
            params.with_deep(request.options.deep)
        };
        // The required set "world" nests @profile, @selected and @system
        // (`packages = @profile @selected @system`). `_expand_set_args`
        // pushes the nested sets `for token in sorted(arg.pset.getNonAtoms())`
        // and pops them last in, first out (depgraph.py:3311-3357), and
        // `_complete_graph` adds each one's atoms `sorted(...,  key=str)`
        // (:8779): @system, then @selected, then @profile.
        // Each atom's parent there is the SetArg of its nested set (:8780-8786).
        let sorted = |set: &str, mut atoms: Vec<String>| {
            atoms.sort();
            atoms
                .into_iter()
                .map(|atom| (set.to_string(), atom))
                .collect::<Vec<_>>()
        };
        let mut protected_atoms = Vec::new();
        if let Some(profile) = &self.profile {
            protected_atoms.extend(sorted("system", profile.system_set.clone()));
        }
        let selected_atoms = self.world_atoms();
        protected_atoms.extend(sorted("selected", selected_atoms.clone()));
        if let Some(profile) = &self.profile {
            protected_atoms.extend(sorted("profile", profile.profile_set.clone()));
        }
        params = params
            .with_required_set_atoms(protected_atoms)
            .with_selected_atoms(selected_atoms);
        if let Some(profile) = &self.profile {
            params = params.with_system_atoms(profile.system_set.clone());
        }
        if let Some(profile) = &self.profile {
            params = params
                .with_soname_provided(profile.soname_provided())
                .expect("stacked profile soname.provided rows are valid")
                .with_package_provided(profile.package_provided())
                .with_profile_policy({
                    let mut policy = profile.policy();
                    // config._calc_iuse_effective reads the whole config.
                    policy.use_expand.implicit = self.use_expand_config().implicit;
                    policy
                });
        }
        if let Some(policy) = repository_policy {
            params = params.with_repository_policy(policy);
        }
        if let Some(chost) = self.configured_value("CHOST") {
            params = params.with_chost(chost);
        }
        params = params.with_accept_license(self.accept_license());
        if let Some(value) = request.options.accept_properties.as_deref() {
            params = params.with_accept_properties(value.split_whitespace());
        } else if self.has_configured_value("ACCEPT_PROPERTIES") {
            params = params.with_accept_properties(self.configured_tokens("ACCEPT_PROPERTIES"));
        }
        if let Some(value) = request.options.accept_restrict.as_deref() {
            params = params.with_accept_restrict(value.split_whitespace());
        } else if self.has_configured_value("ACCEPT_RESTRICT") {
            params = params.with_accept_restrict(self.configured_tokens("ACCEPT_RESTRICT"));
        }
        // create_depgraph_params: "deep" is --deep other than 0, or
        // --emptytree (create_depgraph_params.py:157-159, 176-178).
        let deep_param = (request.options.deep && request.options.deep_depth != Some(0))
            || request.options.emptytree;
        params.buildpkgonly_shallow = request.options.buildpkgonly && !deep_param;
        params.buildpkgonly_check = request.options.buildpkgonly && !request.options.fetchonly;
        // depgraph._resolve adds every argument with `onlydeps="--onlydeps"
        // in myopts` (depgraph.py:5505, :5516), --nodeps or not.
        params = params.with_onlydeps(request.options.onlydeps);
        if request.options.nodeps {
            params.dep_keys.clear();
            params.recurse = false;
        } else {
            params.dep_keys.push("IDEPEND".to_string());
            if request.options.onlydeps {
                if request.options.onlydeps_with_rdeps == crate::cli::YesNo::No {
                    params
                        .dep_keys
                        .retain(|key| matches!(key.as_str(), "BDEPEND" | "DEPEND"));
                }
                let include_idepend = request.options.onlydeps_with_ideps.is_yes()
                    || (request.options.onlydeps_with_ideps == crate::cli::YesNo::Unset
                        && request.options.onlydeps_with_rdeps != crate::cli::YesNo::No);
                if include_idepend && !params.dep_keys.iter().any(|key| key == "IDEPEND") {
                    params.dep_keys.push("IDEPEND".to_string());
                }
                if request.options.onlydeps_with_ideps == crate::cli::YesNo::No {
                    params.dep_keys.retain(|key| key != "IDEPEND");
                }
            }
        }
        params
    }

    fn configured_flag_disabled(&self, name: &str, flag: &str) -> bool {
        let mut enabled = None;
        for value in self
            .profile
            .as_ref()
            .and_then(|profile| profile.variables.get(name))
            .into_iter()
            .chain(self.variables.get(name))
        {
            for token in value.split_whitespace() {
                if token == "-*" || token.strip_prefix('-') == Some(flag) {
                    enabled = Some(false);
                } else if token == flag {
                    enabled = Some(true);
                }
            }
        }
        enabled == Some(false)
    }

    /// Resolves a request's targets (and `@set` expansions) into a plan.
    pub fn resolve(&self, request: &EmergeRequest) -> ResolveOutcome {
        self.resolve_with_autounmask_use(request).0.outcome
    }

    /// Resolves like [`Session::resolve`] and also says whether Portage would
    /// have a merge list for the result (`_mergelist_str` versus None). A
    /// failed resolution keeps its (possibly empty) list when it selected
    /// packages, e.g. an `--onlydeps` argument stopped by an autounmask change.
    pub fn resolve_with_mergelist_state(&self, request: &EmergeRequest) -> (ResolveOutcome, bool) {
        let state = self.resolve_with_autounmask_state(request);
        (state.outcome, state.has_mergelist)
    }

    /// Resolves like [`Session::resolve_with_mergelist_state`] and also
    /// returns the autounmask USE changes the depgraph recorded: Portage's
    /// `depgraph._dynamic_config._needed_use_config_changes`, which maps each
    /// package to `(new_use, changes)` where `changes` holds only the flags
    /// autounmask turned on (`True`) or off (`False`); ResolverPlayground
    /// reports `changes` per cpv as `use_changes`. These are the same
    /// changes the pretend display prints in its USE change block
    /// (`_display_autounmask`), taken from the one resolution both use.
    pub fn resolve_with_autounmask_state(&self, request: &EmergeRequest) -> AutounmaskState {
        let (resolved, needed, _) = self.resolve_with_autounmask_use(request);
        // The run also holds the changes it recorded for packages it selected
        // before a failure (siblings ahead of a missing atom in the same
        // dependency string, see unselectable_first) and those carried over
        // from the runs backtracking went through.
        let mut use_changes = resolved.use_changes_recorded.clone();
        for change in needed {
            crate::depgraph::add_use_change(&mut use_changes, change.package.cpv, change.changes);
        }
        // A merge list `_serialize_tasks` cached before it failed (blockers)
        // has no plan: its packages are the ones the depgraph's db shows.
        let mut merge_sources = plan_merge_sources(&resolved.plan);
        if resolved
            .outcome
            .mergelist
            .iter()
            .any(|entry| !merge_sources.contains_key(entry))
        {
            let available = self.resolver_available(request);
            for entry in &resolved.outcome.mergelist {
                merge_sources
                    .entry(entry.clone())
                    .or_insert_with(|| crate::depgraph::resolved_package_source(&available, entry));
            }
        }
        AutounmaskState {
            has_mergelist: resolved.has_mergelist,
            merge_sources,
            outcome: resolved.outcome,
            use_changes,
        }
    }

    /// Resolves the plan while retaining repository/source/root identity.
    pub fn resolve_identities(
        &self,
        request: &EmergeRequest,
    ) -> Result<Vec<PackageIdentity>, ResolveFailure> {
        let resolved = self.resolve_with_target_context(request);
        if let Some(error) = resolved.outcome.error.clone() {
            return Err(error);
        }
        let available = self.resolver_available(request);
        let params = self.resolve_params(request);
        let requested_atoms =
            requested_target_atoms(&self.expand_request_targets_with_origin(request)?);
        let mut outcome = resolved.outcome;
        outcome.mergelist = resolver_plan_merges(&resolved.plan);
        Ok(crate::session_targets::package_identities(
            self,
            request,
            &available,
            &params,
            &requested_atoms,
            &outcome,
        ))
    }

    /// The depgraph Portage's `backtrack_depgraph` hands back, with the
    /// autounmask USE changes it recorded on the way.
    ///
    /// `_select_pkg_highest_available_imp` selects a package that needs a
    /// USE change, records it in `_needed_use_config_changes` and the graph
    /// keeps resolving with the changed USE; `_backtrack_depgraph` then stops
    /// on need_config_change (`_have_autounmask_changes`). When that run
    /// completes, `_select_files` still serializes it (`altlist` ->
    /// `_serialize_tasks`), so the failed depgraph has the relaxed run's
    /// merge list (what ResolverPlayground reports from
    /// `_serialized_tasks_cache`), not None. The pretend display and
    /// [`Session::resolve`] both take this one result.
    fn resolve_with_autounmask_use(
        &self,
        request: &EmergeRequest,
    ) -> (
        SessionResolveOutcome,
        Vec<NeededUseChange>,
        crate::depgraph::UseChanges,
    ) {
        let cache = self.frozen_config(request);
        let mut resolved = self.resolve_with_target_context_cached(request, &cache);
        let (use_changes, use_overrides) =
            self.autounmask_use_changes(request, &mut resolved, &cache);
        (resolved, use_changes, use_overrides)
    }

    /// Portage's `_backtrack_depgraph` around one resolution: a failed run
    /// that recorded "missing dependency" backtrack info reruns with its
    /// parent in `runtime_pkg_mask`, and the first rerun that succeeds is
    /// the result (the masked update is skipped, e.g. the installed version
    /// is kept). Otherwise the first run's failure stays, with the number of
    /// backtrack steps taken.
    fn resolve_with_target_context(&self, request: &EmergeRequest) -> SessionResolveOutcome {
        self.resolve_with_target_context_cached(request, &self.frozen_config(request))
    }

    /// Portage's `_frozen_depgraph_config` for one resolution: the
    /// [`ResolutionCache`] its runs share, with the per-package answers that
    /// do not change between runs. Building it runs the first
    /// `depgraph._load_vdb`'s FakeVartree preload
    /// ([`Self::dynamic_deps_preload`]): the FakeVartree lives in the frozen
    /// config, so the backtracking depgraphs that share it do not run it
    /// again, and every action that builds a depgraph gets it.
    pub(crate) fn frozen_config(&self, request: &EmergeRequest) -> ResolutionCache {
        let cache = ResolutionCache::default();
        let (params, _) = self.cached_resolve_params(request, &cache);
        self.dynamic_deps_preload(&params);
        cache
    }

    /// [`Self::resolve_with_target_context`] whose resolvers share `cache`.
    fn resolve_with_target_context_cached(
        &self,
        request: &EmergeRequest,
        cache: &ResolutionCache,
    ) -> SessionResolveOutcome {
        // The root node's parameter is empty (`BacktrackParameter()`).
        let root = NodeConfig::default();
        let mut resolved = self.resolve_with_runtime_masks(request, &[], &root, cache);
        let prune_rebuilds = self.needs_prune_rebuilds(request, &resolved, &root, &[]);
        // need_config_change: a run that recorded an autounmask change ends
        // _backtrack_depgraph unless --autounmask-backtrack=y, also when it
        // failed on something else. An outcome that already needs autounmask
        // (needs_autounmask) never backtracks here, as before.
        if (!resolved.succeeded_without_restart() || prune_rebuilds)
            && !resolved.outcome.needs_autounmask()
            && !self.needs_config_change(request, &resolved)
        {
            let first_parent = resolved.missing_parent.clone().map(|parent| RuntimeMask {
                cpv: parent.cpv,
                installed: parent.installed,
                source: parent.source,
            });
            let (backtracked, rerun) = self.portage_backtrack(
                request,
                RunFeedback {
                    failure: resolved.outcome.error.as_ref(),
                    missing_parent: first_parent,
                    slot_conflict: &resolved.slot_conflict,
                    unevaluated: resolved
                        .unsatisfied_chain
                        .as_ref()
                        .and_then(|chain| chain.atom.as_deref()),
                    prune_rebuilds,
                },
                &resolved.use_changes_recorded,
                &resolved.outcome,
                FirstRunConfig {
                    config: resolved.node_config(),
                    steps: resolved.config_steps + resolved.mask_steps,
                },
                cache,
            );
            if let Some(rerun) = rerun {
                return rerun;
            }
            // `if backtracked and not success and not
            // mydepgraph.need_display_problems()`: a depgraph with
            // `allow_backtracking=False` and `backtracker.get_best_run()`:
            // the node the first resolution's run belongs to (every node
            // the session adds is a mask step), the root node or the
            // terminal config node the resolver's own config steps reached.
            // Rerunning it matters for a run that ended on a slot conflict:
            // the resolver's own retries went past it, the rerun keeps it.
            if backtracked > 0 && !resolved.slot_conflict.is_empty() {
                let config = resolved.node_config();
                resolved = self.resolve_with_use_overrides(
                    request,
                    &[],
                    &config,
                    &BTreeMap::new(),
                    false,
                    cache,
                );
            }
            resolved.backtracked = backtracked;
            resolved.backtrack_steps = backtracked;
            // portage_backtrack's count starts from the resolver's own
            // steps, so count_internal_masks must not add them again.
            resolved.config_steps = 0;
            resolved.mask_steps = 0;
        }
        self.count_internal_masks(request, &mut resolved);
        // `if backtracked and not success and not
        // mydepgraph.need_display_problems()` (depgraph.py:12420-12439): the
        // reported run is get_best_run's rerun with allow_backtracking=False,
        // also when only the resolver's own retries backtracked.
        if resolved.backtracked > 0
            && resolved.outcome.error.is_some()
            && !self.needs_config_change(request, &resolved)
            && let Some(graph) = resolved.conflict_graph.as_mut()
        {
            graph.allow_backtracking = false;
        }
        resolved
    }

    /// `depgraph.need_config_change` for one run: `_have_autounmask_changes`
    /// (a USE change this run's passes recorded, or a keyword change in
    /// `_needed_unstable_keywords`, or a package.mask change in
    /// `_needed_p_mask_changes`, each only for a package in
    /// `digraph.nodes`), unless --autounmask-backtrack=y. Only what this
    /// run recorded counts (`autounmask_change_recorded`, set by the
    /// resolver's gate), never the USE overrides earlier runs accumulated
    /// nor the reported keyword / package.mask lists, which also hold
    /// siblings `_minimize_children` selected but never added.
    fn needs_config_change(
        &self,
        request: &EmergeRequest,
        resolved: &SessionResolveOutcome,
    ) -> bool {
        // `_emerge/depgraph.py:11849-11863`: with a slot conflict (and no
        // `_accept_blocker_conflicts()`), "Terminate backtracking early if
        // the slot conflict handler finds some changes to suggest".
        if let Some(graph) = &resolved.conflict_graph
            && !accept_blocker_conflicts(request, graph)
            && !crate::session_slot_conflict::conflict_report(self, request, graph)
                .changes
                .is_empty()
        {
            return true;
        }
        // `_success_without_autounmask` (depgraph.py:11843-11847): `_resolve`
        // sets it when the graph serialized with nothing wrong but the
        // autounmask changes of packages in it (:5806-5808), and it ends
        // backtracking whatever --autounmask-backtrack says.
        if resolved.outcome.error == Some(ResolveFailure::AutounmaskRequired) {
            return true;
        }
        !request.options.autounmask_backtrack.is_yes() && resolved.autounmask_change_recorded
    }

    /// The run `_backtrack_depgraph` ends with after `steps` counted
    /// backtracks, resolved with the runtime_pkg_mask `masks`: its backtrack
    /// count, and for a complete graph the updates those masks skipped
    /// (`_get_missed_updates`), then the resolver's own mask steps.
    fn finish_backtracked_run(
        &self,
        request: &EmergeRequest,
        resolved: &mut SessionResolveOutcome,
        masks: &[BacktrackMask],
        steps: usize,
    ) {
        resolved.runtime_masks = masks.to_vec();
        resolved.backtracked = steps;
        resolved.backtrack_steps = steps;
        resolved.missed_updates = Vec::new();
        // A run shown for its cycle has no unresolved conflict, so
        // display_problems shows its missed updates too (depgraph.py:
        // 11283-11286).
        if resolved.outcome.error.is_none() || resolved.circular_report.is_some() {
            resolved.missed_updates =
                self.missed_updates(request, resolved, &mask_missed_candidates(masks));
        }
        self.count_internal_masks(request, resolved);
    }

    /// `_resolve`'s prune_rebuilds check (depgraph.py:5778-5789) for a run
    /// that got past every restart: with `_slot_operator_replace_installed`
    /// set and `prune_rebuilds` not yet, a missed update
    /// (`_get_missed_updates()` over runtime_pkg_mask and
    /// `_conflict_missed_update`) records `config["prune_rebuilds"] = True`
    /// and restarts.
    ///
    /// ```text
    /// if not self._dynamic_config._prune_rebuilds and (
    ///     self._ignored_binaries_autounmask_backtrack()
    ///     or (
    ///         self._dynamic_config._ENABLE_PRUNE_REBUILDS
    ///         and self._dynamic_config._slot_operator_replace_installed
    ///         and self._get_missed_updates()
    ///     )
    /// ):
    /// ```
    ///
    /// `_ignored_binaries_autounmask_backtrack` needs
    /// `self._dynamic_config.ignored_binaries` (:1211-1218), which this
    /// resolver never fills, so it is False here.
    fn needs_prune_rebuilds(
        &self,
        request: &EmergeRequest,
        resolved: &SessionResolveOutcome,
        node: &NodeConfig,
        masks: &[BacktrackMask],
    ) -> bool {
        if node.prune_rebuilds
            || !resolved.succeeded_without_restart()
            || resolved.slot_operator_replace_installed.is_empty()
        {
            return false;
        }
        let mut candidates = mask_missed_candidates(masks);
        candidates.extend(internal_missed_candidates(resolved));
        !self
            .missed_updates(request, resolved, &candidates)
            .is_empty()
    }

    /// A resolution whose passes rejected parent versions for a missing
    /// dependency took one Portage backtrack per rejection, and for a
    /// complete graph those ebuilds are missed updates when the run settled
    /// on less. `_get_missed_updates` then reads `_conflict_missed_update`
    /// (`chain(runtime_pkg_mask.items(), _conflict_missed_update.items())`).
    fn count_internal_masks(&self, request: &EmergeRequest, resolved: &mut SessionResolveOutcome) {
        // The resolver's own `_feedback_config` restarts
        // (`_slot_operator_trigger_reinstalls`, circular_dependency) count
        // like any other `need_restart` (`backtracked += 1`), and so do the
        // mask steps before a run shown as it is.
        resolved.backtracked += resolved.config_steps + resolved.mask_steps;
        resolved.backtracked += resolved.missing_dep_masks.len();
        if resolved.outcome.error.is_some() && resolved.circular_report.is_none() {
            return;
        }
        let candidates = internal_missed_candidates(resolved);
        resolved.missed_updates = self.missed_updates(request, resolved, &candidates);
    }

    /// Resolves with the given cpvs masked, the way Portage's backtracker reruns
    /// the depgraph with `runtime_pkg_mask` entries, starting from the node's
    /// `_feedback_config` parameters.
    fn resolve_with_runtime_masks(
        &self,
        request: &EmergeRequest,
        runtime_masks: &[RuntimeMask],
        node: &NodeConfig,
        cache: &ResolutionCache,
    ) -> SessionResolveOutcome {
        self.resolve_with_use_overrides(request, runtime_masks, node, &BTreeMap::new(), true, cache)
    }

    /// Resolves with autounmask USE changes applied on top of the configured
    /// USE, the way Portage's depgraph evaluates a package whose
    /// `_needed_use_config_changes` entry it recorded. `allow_backtracking`
    /// is false for the rerun of `Backtracker.get_best_run()`'s parameters.
    fn resolve_with_use_overrides(
        &self,
        request: &EmergeRequest,
        runtime_masks: &[RuntimeMask],
        node: &NodeConfig,
        use_overrides: &crate::depgraph::UseChanges,
        allow_backtracking: bool,
        cache: &ResolutionCache,
    ) -> SessionResolveOutcome {
        self.resolve_with_late_use_changes(
            request,
            runtime_masks,
            node,
            use_overrides,
            &BTreeMap::new(),
            allow_backtracking,
            cache,
        )
    }

    /// [`Self::resolve_with_use_overrides`] where the `late` overrides were
    /// recorded while their package was already in the graph
    /// ([`crate::depgraph::LateUseChange`]).
    #[allow(clippy::too_many_arguments)]
    fn resolve_with_late_use_changes(
        &self,
        request: &EmergeRequest,
        runtime_masks: &[RuntimeMask],
        node: &NodeConfig,
        use_overrides: &crate::depgraph::UseChanges,
        late: &BTreeMap<String, crate::depgraph::LateUseChange>,
        allow_backtracking: bool,
        cache: &ResolutionCache,
    ) -> SessionResolveOutcome {
        let (params, policy_error) = self.masked_params(request, runtime_masks, cache);
        let mut params = params
            .with_use_overrides(use_overrides)
            .with_late_use_changes(late)
            .with_circular_dependency(&node.circular_dependency)
            .with_slot_operator_replace_installed(&node.slot_operator_replace_installed)
            .with_slot_operator_mask_built(&node.slot_operator_mask_built)
            // `allow_backtracking = max_retries > 0`, where `max_retries = 0
            // if nodeps else myopts.get("--backtrack", 20)`.
            .with_allow_backtracking(
                allow_backtracking
                    && request.options.backtrack != Some(0)
                    && !request.options.nodeps,
            );
        // need_config_change can only see USE changes autounmask records,
        // which autounmask_params turns off (--autounmask=n,
        // --autounmask-use=n, --binpkg-respect-use=y).
        params.autounmask_halts_backtrack =
            !request.options.autounmask_backtrack.is_yes() && params.autounmask_use_changes;
        // portage_backtrack explores the run's slot conflict nodes.
        params.slot_conflict_feedback = true;
        match policy_error {
            None => {}
            Some(error) => {
                return SessionResolveOutcome {
                    outcome: ResolveOutcome {
                        mergelist: Vec::new(),
                        error: Some(ResolveFailure::InvalidPolicy(error)),
                        unstable_keywords: Vec::new(),
                        p_mask_changes: Vec::new(),
                        license_changes: Vec::new(),
                        force_reinstall: BTreeSet::new(),
                        forced_rebuilds: Vec::new(),
                    },
                    plan: Vec::new(),
                    ignored_binaries: Vec::new(),
                    argument_problems: Default::default(),
                    missing_parent: None,
                    missing_chain: crate::depgraph::MissingChain::default(),
                    unsatisfied_chain: None,
                    has_mergelist: false,
                    backtracked: 0,
                    backtrack_steps: 0,
                    missed_updates: Vec::new(),
                    masked_installed: Vec::new(),
                    unsatisfied_set_members: Vec::new(),
                    missing_dep_masks: Vec::new(),
                    conflict_missed_updates: Vec::new(),
                    config_steps: 0,
                    circular_dependency: node.circular_dependency.clone(),
                    circular_deps_for_display: false,
                    mask_steps: 0,
                    slot_operator_replace_installed: node.slot_operator_replace_installed.clone(),
                    slot_operator_mask_built: node.slot_operator_mask_built.clone(),
                    backtrack_config: node.clone(),
                    autounmask_change_recorded: false,
                    runtime_masks: Vec::new(),
                    use_changes_recorded: crate::depgraph::UseChanges::new(),
                    use_change_restart: false,
                    use_change_restart_at: None,
                    display_graph: crate::depgraph::DisplayGraph::default(),
                    slot_conflict: Vec::new(),
                    conflict_graph: None,
                    graph_packages: Vec::new(),
                    use_change_chains: BTreeMap::new(),
                    unmask_change_chains: BTreeMap::new(),
                    blocked: None,
                    circular_report: None,
                    unsatisfied_for_display: Vec::new(),
                };
            }
        }
        let dbs = self.masked_dbs(request, runtime_masks, cache);
        let (available, installed) = &*dbs;
        // A runtime_pkg_mask entry masks the ebuild for selection only
        // (`_select_pkg_highest_available_imp` skips `pkg in
        // _runtime_pkg_mask`, depgraph.py:7910-7912); the ebuild still
        // exists, so its installed package stays a target.
        let unmasked = self.masked_dbs(request, &[], cache);
        let vardb = &unmasked.1;
        let mut targets = match self.resolution_targets(
            request,
            &Resolver::with_cache(available, installed, params.clone(), cache.resolver.clone())
                .with_vardb(&unmasked.1)
                .with_portdb(&unmasked.0),
            &unmasked.0,
        ) {
            Ok(targets) => targets,
            Err(error) => {
                return SessionResolveOutcome {
                    outcome: ResolveOutcome {
                        mergelist: Vec::new(),
                        error: Some(error),
                        unstable_keywords: Vec::new(),
                        p_mask_changes: Vec::new(),
                        license_changes: Vec::new(),
                        force_reinstall: BTreeSet::new(),
                        forced_rebuilds: Vec::new(),
                    },
                    plan: Vec::new(),
                    ignored_binaries: Vec::new(),
                    argument_problems: Default::default(),
                    missing_parent: None,
                    missing_chain: crate::depgraph::MissingChain::default(),
                    unsatisfied_chain: None,
                    has_mergelist: false,
                    backtracked: 0,
                    backtrack_steps: 0,
                    missed_updates: Vec::new(),
                    masked_installed: Vec::new(),
                    unsatisfied_set_members: Vec::new(),
                    missing_dep_masks: Vec::new(),
                    conflict_missed_updates: Vec::new(),
                    config_steps: 0,
                    circular_dependency: node.circular_dependency.clone(),
                    circular_deps_for_display: false,
                    mask_steps: 0,
                    slot_operator_replace_installed: node.slot_operator_replace_installed.clone(),
                    slot_operator_mask_built: node.slot_operator_mask_built.clone(),
                    backtrack_config: node.clone(),
                    autounmask_change_recorded: false,
                    runtime_masks: Vec::new(),
                    use_changes_recorded: crate::depgraph::UseChanges::new(),
                    use_change_restart: false,
                    use_change_restart_at: None,
                    display_graph: crate::depgraph::DisplayGraph::default(),
                    slot_conflict: Vec::new(),
                    conflict_graph: None,
                    graph_packages: Vec::new(),
                    use_change_chains: BTreeMap::new(),
                    unmask_change_chains: BTreeMap::new(),
                    blocked: None,
                    circular_report: None,
                    unsatisfied_for_display: Vec::new(),
                };
            }
        };
        params = params.with_argument_atoms(parsed_target_atoms(
            &targets.targets,
            crate::session_targets::ExpandedTarget::named_by_argument,
        ));
        // Each atom with the SetArg `_resolve` walks it under: the innermost
        // nested set that lists it (`_expand_set_args`, depgraph.py:
        // 3286-3341), e.g. @selected for a @world member.
        params = params.with_set_argument_atoms(targets.targets.iter().flat_map(|target| {
            let atom = Atom::parse_with_options(&target.atom, SESSION_DEPENDENCY_ATOM_OPTIONS).ok();
            let mut sets: Vec<String> = Vec::new();
            for argument in &target.arguments {
                if argument.parent != "args" && !sets.contains(&argument.parent) {
                    sets.push(argument.parent.clone());
                }
            }
            sets.into_iter()
                .filter_map(move |set| atom.clone().map(|atom| (atom, set)))
        }));
        let mut unsatisfied_set_members = Vec::new();
        let mut resolved = loop {
            let target_refs: Vec<&str> = targets
                .targets
                .iter()
                .map(|target| target.atom.as_str())
                .collect();
            let resolved =
                Resolver::with_cache(available, installed, params.clone(), cache.resolver.clone())
                    .with_vardb(vardb)
                    .with_portdb(&unmasked.0)
                    .resolve_plan(&target_refs);
            let Some(ResolveFailure::Unsatisfied(atom)) = resolved.error.as_ref() else {
                break resolved;
            };
            let Some(index) = targets.targets.iter().position(|target| {
                target.atom == *atom
                    && !unsatisfied_set_members
                        .iter()
                        .any(|kept: &crate::session_targets::ExpandedTarget| kept.atom == *atom)
            }) else {
                break resolved;
            };
            // depgraph._resolve (depgraph.py:5541-5652): with no visible
            // ebuild, `_select_package` returns the installed package. Outside
            // selective mode an installed argument package goes to
            // `_unsatisfied_deps_for_display`, and only a member of
            // @selected, @system or @world keeps it in the graph instead of
            // failing; @selected/@world members are listed in `_missing_args`
            // too. Without an installed match, a @selected/@world member is
            // only a missing argument.
            let kept_installed = targets.targets[index].kept_installed_without_ebuild()
                && !params.selective
                && !params.emptytree
                && Atom::parse_with_options(atom, SESSION_DEPENDENCY_ATOM_OPTIONS)
                    .is_ok_and(|parsed| !installed.match_atom(&parsed).is_empty());
            if kept_installed {
                let target = targets.targets[index].clone();
                // `and not usepkgonly` (depgraph.py:5561-5575): under
                // --usepkgonly the kept installed package is not listed.
                if target.allows_missing_ebuild() && !request.options.usepkgonly {
                    let world_file_entry = self.is_world_file_target(request, &target);
                    targets.push_missing(&target, world_file_entry);
                }
                let mut members = params.installed_set_members.clone();
                members.extend(Atom::parse_with_options(
                    atom,
                    SESSION_DEPENDENCY_ATOM_OPTIONS,
                ));
                params = params.with_installed_set_members(members);
                unsatisfied_set_members.push(target);
                continue;
            }
            // `if not pkg:` (depgraph.py:5581): `_select_package` never
            // selects an excluded ebuild (:7932-7938), and an argument atom
            // any of whose matches (`_iter_match_pkgs_any`) `--exclude` names
            // is skipped (:5597-5607) before an argument other than
            // @selected/@world fails (:5609-5616) or a set member is listed
            // in _missing_args (:5618-5619).
            if self.target_is_explicitly_excluded(atom, &request.options.exclude) {
                targets.targets.remove(index);
                continue;
            }
            if !targets.targets[index].allows_missing_ebuild() {
                break resolved;
            }
            let target = targets.targets.remove(index);
            let world_file_entry = self.is_world_file_target(request, &target);
            targets.push_missing(&target, world_file_entry);
        };
        if resolved.error.is_none()
            && !params.complete_graph
            && self.conditional_complete_graph_required(
                request,
                available,
                vardb,
                &params,
                &resolved.plan,
            )
        {
            params = params.with_complete_graph(true);
            let target_refs: Vec<&str> = targets
                .targets
                .iter()
                .map(|target| target.atom.as_str())
                .collect();
            resolved =
                Resolver::with_cache(available, installed, params.clone(), cache.resolver.clone())
                    .with_vardb(vardb)
                    .with_portdb(&unmasked.0)
                    .resolve_plan(&target_refs);
        }
        // The parent traversed as an installed package was never selected
        // for merge (expand_satisfied_dependencies), so it is not among the
        // packages the failed pass selected.
        let missing_dep_masks = resolved.missing_dep_masks.clone();
        let conflict_missed_updates = resolved.conflict_missed_updates.clone();
        let config_steps = resolved.config_steps;
        let circular_dependency = resolved.circular_dependency.clone();
        let slot_operator_replace_installed = resolved.slot_operator_replace_installed.clone();
        let slot_operator_mask_built = resolved.slot_operator_mask_built.clone();
        let ignored_binaries = resolved.ignored_binaries.clone();
        let circular_deps_for_display = resolved.circular_deps_for_display;
        let mask_steps = resolved.mask_steps;
        let autounmask_change_recorded = resolved.autounmask_change_recorded;
        let use_changes_recorded = resolved.use_changes_recorded.clone();
        let use_change_restart = resolved.use_change_restart;
        let use_change_restart_at = resolved.use_change_restart_at.clone();
        let mut masked_installed = resolved.masked_installed.clone();
        let display_graph = resolved.display_graph.clone();
        if resolved.error.is_none()
            && self.portage_complete_mode(request, available, vardb, &params, &resolved.plan)
        {
            masked_installed.extend(resolved.masked_installed_complete.iter().cloned());
        }
        let slot_conflict = resolved.slot_conflict.clone();
        let conflict_graph = resolved.conflict_graph.clone();
        let graph_packages = resolved.graph_packages.clone();
        let use_change_chains = resolved.use_change_chains.clone();
        let unmask_change_chains = resolved.unmask_change_chains.clone();
        let blocked = resolved.blocked.clone();
        let circular_report = resolved.circular_report.clone();
        let missing_parent = resolved.missing_parent;
        let missing_chain = resolved.missing_chain;
        let unsatisfied_parents = |chain: crate::depgraph::UnsatisfiedChain,
                                   ebuild_parents: Vec<String>| {
            let argument_parent = chain.argument_parent.clone();
            // `_get_dep_chain` prints no argument when its walk ended before
            // reaching one.
            let roots = if !chain.reached_argument {
                Vec::new()
            } else {
                targets
                    .targets
                    .iter()
                    .find(|target| target.atom == chain.argument)
                    .map(|target| target.roots.clone())
                    .filter(|roots| !roots.is_empty())
                    .unwrap_or_else(|| {
                        // `str(node)` of the DependencyArg the walk ended at:
                        // an AtomArg's argument as typed, a SetArg's `@name`
                        // (the @__auto_slot_operator_replace_installed__ set
                        // has no request target).
                        let argument = argument_parent.as_ref().map_or_else(
                            || chain.argument.clone(),
                            crate::slot_conflict::ArgumentParent::arg,
                        );
                        vec![format!("\"{argument}\" [argument]")]
                    })
            };
            UnsatisfiedParents {
                use_atoms: chain.use_atoms,
                packages: chain.parents,
                roots,
                atom: chain.atom,
                installed: chain.installed,
                set_parent: false,
                ebuild_parents,
                argument_parent,
            }
        };
        // The failed parent's own package type (the ebuild where
        // backtracking masked its binary package).
        let ebuild_parents: Vec<String> = missing_parent
            .iter()
            .filter(|parent| !parent.installed && !parent.source.is_binary())
            .map(|parent| parent.cpv.clone())
            .collect();
        let unsatisfied_chain = resolved
            .unsatisfied_chain
            .map(|chain| unsatisfied_parents(chain, ebuild_parents));
        let unsatisfied_for_display = resolved
            .unsatisfied_for_display
            .into_iter()
            .map(|(target, chain, ebuild_parent)| {
                let ebuild_parents = ebuild_parent
                    .then(|| chain.parents.first().cloned())
                    .flatten()
                    .into_iter()
                    .collect();
                (target, unsatisfied_parents(chain, ebuild_parents))
            })
            .collect();
        let mut plan = resolved.plan;
        let mut outcome = resolved.outcome;
        // A resolution that failed on unsolvable blockers keeps the merge
        // list Portage still serializes (merges, then the blockers).
        let failed_mergelist = (outcome.error.is_some() && plan.is_empty())
            .then(|| std::mem::take(&mut outcome.mergelist))
            .filter(|mergelist| !mergelist.is_empty());
        outcome.mergelist = resolver_plan_merges(&plan);
        if outcome.error.is_none() {
            self.apply_idepend_dependencies(available, installed, &params, &mut outcome);
        }
        if outcome.error.is_none()
            && self.missing_world_node_blocks_plan(&targets.missing, &outcome, &params)
        {
            outcome.mergelist.clear();
        }
        if outcome.error.is_none() && !request.options.onlydeps {
            self.apply_rebuild_controls(request, available, &params, &plan, &mut outcome);
        }
        let has_mergelist =
            outcome.error.is_none() || !outcome.mergelist.is_empty() || failed_mergelist.is_some();
        // Portage never merges an --onlydeps argument node, a `nomerge`
        // Package (depgraph.py:10333-10335); the resolver marks it in its
        // plan, kept until here only for the IDEPEND walk above.
        outcome.mergelist.retain(|cpv| {
            !plan.iter().any(|item| {
                matches!(item, ResolverPlanItem::Merge(merge)
                    if merge.onlydeps_argument && merge.cpv == *cpv)
            })
        });
        reconcile_resolver_plan(&mut plan, &outcome.mergelist);
        outcome.mergelist = resolver_plan_legacy_mergelist(&plan);
        if let Some(mergelist) = failed_mergelist {
            outcome.mergelist = mergelist;
        }
        let mut argument_problems = crate::session_targets::ArgumentProblems {
            missing: targets.missing,
            provided: targets.provided,
        };
        // An argument whose own selection failed (a chain with no parent
        // package) ended `_resolve`'s walk there (depgraph.py:5609-5616,
        // :5648-5653).
        if let (Some(ResolveFailure::Unsatisfied(atom)), Some(chain)) =
            (&outcome.error, &unsatisfied_chain)
            && chain.packages.is_empty()
            && let Some(stop) = targets
                .targets
                .iter()
                .find(|target| target.atom == *atom)
                .and_then(|target| target.arguments.first())
        {
            argument_problems.stop_at(stop.seq);
        }
        SessionResolveOutcome {
            outcome,
            plan,
            ignored_binaries,
            argument_problems,
            missing_parent,
            missed_updates: Vec::new(),
            masked_installed,
            unsatisfied_set_members,
            missing_dep_masks,
            conflict_missed_updates,
            config_steps,
            circular_dependency,
            circular_deps_for_display,
            mask_steps,
            slot_operator_replace_installed,
            slot_operator_mask_built,
            backtrack_config: node.clone(),
            autounmask_change_recorded,
            runtime_masks: Vec::new(),
            use_changes_recorded,
            use_change_restart,
            use_change_restart_at,
            missing_chain,
            unsatisfied_chain,
            unsatisfied_for_display,
            has_mergelist,
            backtracked: 0,
            display_graph,
            backtrack_steps: 0,
            slot_conflict,
            conflict_graph,
            graph_packages,
            use_change_chains,
            unmask_change_chains,
            blocked,
            circular_report,
        }
    }

    /// The `backtrack: N` count Portage reports for a failed resolution.
    ///
    /// `_emerge/depgraph.py` `_backtrack_depgraph` with
    /// `resolver/backtracking.py` `Backtracker`: each failed run that needs a
    /// restart counts one backtrack and feeds its backtrack info back. An
    /// unsatisfied dependency of a selected package ("missing dependency",
    /// `_feedback_missing_dep`) adds one node masking that parent; a slot
    /// conflict (`_feedback_slot_conflict`) adds one node per conflicting
    /// package. `_add` drops a node deeper than `max_depth = max(1,
    /// (max_retries + 1) // 2)` mask steps or one `_check_runtime_pkg_mask`
    /// rejects, and `get` pops the last unexplored node. Backtracking stops
    /// when a run needs no restart, `backtracked >= max_retries`, or no node
    /// is left.
    ///
    /// Also returns the rerun that succeeded (or recorded a config change),
    /// if one did: Portage's backtracker stops there and uses that depgraph,
    /// and the last rerun when it ended on an unbroken cycle
    /// (need_display_problems). Every node added here is a mask step
    /// (non-terminal), so otherwise `get_best_run` picks the node of the
    /// first resolution's run, which the caller keeps. The count starts from
    /// that resolution's own config steps (`first_config`).
    fn portage_backtrack(
        &self,
        request: &EmergeRequest,
        first_run: RunFeedback<'_>,
        first_use_changes: &crate::depgraph::UseChanges,
        first_outcome: &ResolveOutcome,
        first_config: FirstRunConfig,
        cache: &ResolutionCache,
    ) -> (usize, Option<SessionResolveOutcome>) {
        let max_retries = request
            .options
            .backtrack
            .map_or(20, |limit| usize::try_from(limit).unwrap_or(usize::MAX));
        if max_retries == 0 {
            return (first_config.steps, None);
        }
        let max_depth = max_retries.saturating_add(1).div_euclid(2).max(1);
        // The root node's parameter is empty (`BacktrackParameter()`).
        let mut backtracker = Backtracker::new(
            BacktrackNode {
                masks: Vec::new(),
                mask_steps: 0,
                use_changes: crate::depgraph::UseChanges::new(),
                unstable_keywords: Vec::new(),
                p_mask_changes: Vec::new(),
                license_changes: Vec::new(),
                config: NodeConfig::default(),
            },
            max_depth,
        );
        // Backtracker._feedback_config: each run's USE changes,
        // circular_dependency and slot_operator_replace_installed go into the
        // parameters of the nodes it creates (backtracking.py:209-260); the
        // first resolution's own config steps are already counted.
        let mut current = BacktrackNode {
            masks: Vec::new(),
            mask_steps: 0,
            use_changes: first_use_changes.clone(),
            unstable_keywords: first_outcome.unstable_keywords.clone(),
            p_mask_changes: first_outcome.p_mask_changes.clone(),
            license_changes: first_outcome.license_changes.clone(),
            config: first_config.config,
        };
        let mut backtracked = first_config.steps;
        // `_feedback_config` added the node the run's config steps reached
        // to `_nodes` (`self._add(new_node, explore=explore)`,
        // backtracking.py:259), explored or not, so a later node with the
        // same parameters is dropped.
        if current.config != NodeConfig::default() {
            backtracker.add(current.clone(), false);
        }
        let mut children = self.backtrack_feedback(request, &current, first_run, cache);
        // The last rerun, with its node's masks, when it ended on a cycle
        // `_serialize_tasks` could not break (`_circular_deps_for_display`).
        let mut last_cycle_run: Option<(SessionResolveOutcome, Vec<BacktrackMask>)> = None;
        // `_backtrack_depgraph` (depgraph.py:12378-12418), after the run of
        // `current`: `if success or mydepgraph.need_config_change() or not
        // allow_backtracking or backtracked >= max_retries: break`, `elif
        // mydepgraph.need_restart(): backtracked += 1;
        // backtracker.feedback(...)`, `elif backtracker: backtracked += 1`,
        // and `while backtracker:` pops the next unexplored node. A run that
        // records no backtrack info still counts while other nodes wait.
        loop {
            if backtracked >= max_retries {
                break;
            }
            if !children.is_empty() {
                backtracked += 1;
                for child in children {
                    backtracker.add(child, true);
                }
            } else if backtracker.has_unexplored() {
                backtracked += 1;
            }
            let Some(node) = backtracker.get() else {
                break;
            };
            current = node;
            let runtime_masks: Vec<RuntimeMask> =
                current.masks.iter().map(|mask| mask.mask.clone()).collect();
            let mut rerun =
                self.resolve_with_runtime_masks(request, &runtime_masks, &current.config, cache);
            crate::depgraph::merge_use_changes(
                &mut current.use_changes,
                &rerun.use_changes_recorded,
            );
            for (carried, recorded) in [
                (
                    &mut current.unstable_keywords,
                    &rerun.outcome.unstable_keywords,
                ),
                (&mut current.p_mask_changes, &rerun.outcome.p_mask_changes),
            ] {
                for cpv in recorded {
                    if !carried.contains(cpv) {
                        carried.push(cpv.clone());
                    }
                }
            }
            // `_needed_license_changes.setdefault(pkg, set()).update(...)`
            // (depgraph.py:7685-7687).
            for recorded in &rerun.outcome.license_changes {
                match current
                    .license_changes
                    .iter_mut()
                    .find(|carried| carried.cpv == recorded.cpv)
                {
                    Some(carried) => carried.licenses.extend(recorded.licenses.iter().cloned()),
                    None => current.license_changes.push(recorded.clone()),
                }
            }
            // _backtrack_depgraph: `if success or mydepgraph.need_config_change():
            // break`. A rerun that recorded an autounmask change is the
            // result as it is; get_best_run never replaces it.
            let prune_rebuilds =
                self.needs_prune_rebuilds(request, &rerun, &current.config, &current.masks);
            if (rerun.succeeded_without_restart() && !prune_rebuilds)
                || self.needs_config_change(request, &rerun)
            {
                self.finish_backtracked_run(request, &mut rerun, &current.masks, backtracked);
                rerun.use_changes_recorded = current.use_changes;
                rerun.outcome.unstable_keywords = current.unstable_keywords;
                rerun.outcome.p_mask_changes = current.p_mask_changes;
                rerun.outcome.license_changes = current.license_changes;
                return (backtracked, Some(rerun));
            }
            // The rerun's own config restarts (circular_dependency,
            // slot_operator_replace_installed) are config steps
            // (`backtracked += 1` each) whose _feedback_config node, holding
            // them, is the one this rerun's feedback starts from; so is the
            // config its last run fed back with its slot conflict
            // (`_feedback_config(..., explore=False)`, backtracking.py:272-273).
            backtracked += rerun.config_steps + rerun.mask_steps;
            if rerun.node_config() != current.config {
                current.config = rerun.node_config();
                backtracker.add(current.clone(), false);
            }
            let feedback = RunFeedback {
                failure: rerun.outcome.error.as_ref(),
                missing_parent: rerun.missing_parent.clone().map(|parent| RuntimeMask {
                    cpv: parent.cpv,
                    installed: parent.installed,
                    source: parent.source,
                }),
                slot_conflict: &rerun.slot_conflict,
                unevaluated: rerun
                    .unsatisfied_chain
                    .as_ref()
                    .and_then(|chain| chain.atom.as_deref()),
                prune_rebuilds,
            };
            children = self.backtrack_feedback(request, &current, feedback, cache);
            last_cycle_run = rerun
                .circular_deps_for_display
                .then_some((rerun, current.masks.clone()));
        }
        // `if backtracked and not success and not
        // mydepgraph.need_display_problems()` (depgraph.py:12420): a last
        // run that set `_circular_deps_for_display` (:11834-11835) is shown
        // as it is, without get_best_run's rerun.
        if let Some((mut run, masks)) = last_cycle_run {
            // Its config and mask steps are already in `backtracked`.
            run.config_steps = 0;
            run.mask_steps = 0;
            self.finish_backtracked_run(request, &mut run, &masks, backtracked);
            run.use_changes_recorded = current.use_changes;
            return (backtracked, Some(run));
        }
        (backtracked, None)
    }

    /// The nodes `Backtracker.feedback` creates from a failed run of `node`
    /// (empty when the run needs no restart). A slot conflict
    /// (`_feedback_slot_conflict`) gives one node per conflicting package, in
    /// `_slot_confict_backtrack`'s order (highest version first, so `get`
    /// pops the lowest first). Otherwise the "missing dependency" parent
    /// (`_feedback_missing_dep`), unless `_add_dep` recorded none because
    /// only USE has to change.
    fn backtrack_feedback(
        &self,
        request: &EmergeRequest,
        node: &BacktrackNode,
        run: RunFeedback<'_>,
        cache: &ResolutionCache,
    ) -> Vec<BacktrackNode> {
        // `_feedback_config` for "prune_rebuilds" (backtracking.py:247-257):
        // the new node sets prune_rebuilds and drops
        // slot_operator_replace_installed and the slot_operator_mask_built
        // masks; it takes no mask step.
        if run.prune_rebuilds {
            let mut pruned = node.clone();
            pruned.config.prune_rebuilds = true;
            pruned.config.slot_operator_replace_installed.clear();
            pruned.config.slot_operator_mask_built.clear();
            return vec![pruned];
        }
        let runtime_masks: Vec<RuntimeMask> =
            node.masks.iter().map(|mask| mask.mask.clone()).collect();
        if !run.slot_conflict.is_empty() {
            // `_feedback_slot_conflict`: one node per choice, masking each
            // of its packages (`for pkg, parent_atoms in similar_pkgs:
            // new_node.parameter.runtime_pkg_mask.setdefault(pkg,
            // {})["slot conflict"] = parent_atoms`), ebuild or installed
            // instance.
            return run
                .slot_conflict
                .iter()
                .map(|choice| {
                    node.with_masks(choice.masks.iter().map(|conflict| BacktrackMask {
                        mask: RuntimeMask {
                            cpv: conflict.package.cpv.clone(),
                            installed: conflict.package.installed,
                            source: crate::depgraph::ResolvedPackageSource::Source,
                        },
                        info: MaskInfo::SlotConflict {
                            parent_atoms: conflict.conflict_atoms.clone(),
                            missed_update: conflict.missed_update.clone(),
                        },
                    }))
                })
                .collect();
        }
        let parent = run.missing_parent.or_else(|| {
            self.unrecorded_missing_parent(request, run.failure, &runtime_masks, cache)
        });
        let Some(parent) = parent else {
            return Vec::new();
        };
        if self.only_use_change_needed(request, run.failure, run.unevaluated, &runtime_masks, cache)
            || self.masked_slot_conflict_package_matches(request, node, run.failure, cache)
        {
            return Vec::new();
        }
        let atom = match run.failure {
            Some(ResolveFailure::Unsatisfied(atom)) => Some(atom.clone()),
            _ => None,
        };
        vec![node.with_mask(BacktrackMask {
            mask: parent,
            info: MaskInfo::MissingDependency(atom),
        })]
    }

    /// Portage's `depgraph._get_missed_updates`: of the masked ebuilds and
    /// the conflict packages `_solve_non_slot_operator_slot_conflicts`
    /// removed (installed instances are left out), those whose slot the
    /// successful run filled with a lower version, or with the installed
    /// package of the same version; the highest one per slot, added to the
    /// run's `missed_updates` in `candidates` order.
    fn missed_updates(
        &self,
        request: &EmergeRequest,
        resolved: &SessionResolveOutcome,
        candidates: &[MissedCandidate],
    ) -> Vec<MissedUpdate> {
        let available = self.resolver_available(request);
        let installed = self.resolver_installed(request);
        // `_package_tracker.match(root, slot_atom)`: the run's merges, or
        // the ebuilds a run that failed before serializing held.
        let merges = if resolved.outcome.error.is_some() {
            resolved
                .graph_packages
                .iter()
                .map(|package| package.cpv.clone())
                .collect()
        } else {
            resolver_plan_merges(&resolved.plan)
        };
        let slot_of = |db: &PackageDb, cpv: &str| {
            (
                crate::version::split_cpv(cpv).0,
                db.metadata(cpv)
                    .and_then(|metadata| metadata.slot.clone())
                    .unwrap_or_else(|| "0".to_string()),
            )
        };
        let version = |cpv: &str| crate::version::split_cpv(cpv).1.unwrap_or_default();
        // _show_unsatisfied_dep(check_backtrack=True) checks the candidates
        // against the run's whole runtime_pkg_mask, whichever masks are
        // being reported: the backtracker's (`runtime_masks`, slot conflict
        // ones included) and the resolver's own (`missing_dep_masks`, which
        // count_internal_masks reports).
        let masked_ebuilds: Vec<&str> = resolved
            .runtime_masks
            .iter()
            .filter(|mask| !mask.mask.installed)
            .map(|mask| mask.mask.cpv.as_str())
            .chain(
                resolved
                    .missing_dep_masks
                    .iter()
                    .map(|(cpv, _)| cpv.as_str()),
            )
            .collect();
        let mut missed = resolved.missed_updates.clone();
        for candidate in candidates {
            // `for mask_type, parent_atoms in mask_reasons.items(): if not
            // parent_atoms: continue`: an entry without parent atoms is
            // never kept.
            let (cpv, source, reason) = match candidate {
                MissedCandidate::MissingDependency {
                    mask,
                    atom: Some(atom),
                } if !mask.installed => {
                    let backtrack_masked =
                        Atom::parse_with_options(atom, SESSION_DEPENDENCY_ATOM_OPTIONS)
                            .ok()
                            .is_some_and(|parsed| {
                                available
                                    .match_atom(&parsed)
                                    .iter()
                                    .any(|cpv| masked_ebuilds.contains(&cpv.as_str()))
                            });
                    (
                        &mask.cpv,
                        mask.source.clone(),
                        MissedReason::MissingDependency {
                            atom: atom.clone(),
                            backtrack_masked,
                        },
                    )
                }
                MissedCandidate::SlotConflict(update)
                    if !update.package.installed && !update.parent_atoms.is_empty() =>
                {
                    (
                        &update.package.cpv,
                        crate::depgraph::ResolvedPackageSource::Source,
                        MissedReason::SlotConflict(update.clone()),
                    )
                }
                _ => continue,
            };
            if available.metadata(cpv).is_none() {
                continue;
            }
            let slot = slot_of(&available, cpv);
            // The package tracker's matches for the slot: merges first, then
            // the installed package the run kept.
            let mut chosen: Vec<(String, bool)> = merges
                .iter()
                .filter(|merge| slot_of(&available, merge) == slot)
                .map(|merge| (merge.clone(), false))
                .collect();
            if chosen.is_empty() {
                chosen.extend(
                    installed
                        .cpv_all()
                        .into_iter()
                        .filter(|other| slot_of(&installed, other) == slot)
                        .map(|other| (other, true)),
                );
            }
            let Some((selected, selected_installed)) = chosen.first().cloned() else {
                continue;
            };
            let replaced = chosen.iter().any(|(other, chosen_installed)| {
                let order = crate::version::vercmp(&version(other), &version(cpv));
                order.is_gt() || (!chosen_installed && order.is_eq())
            });
            if replaced {
                continue;
            }
            let entry = MissedUpdate {
                cpv: cpv.clone(),
                source,
                selected,
                selected_installed,
                reason,
            };
            match missed
                .iter_mut()
                .find(|other| slot_of(&available, &other.cpv) == slot)
            {
                Some(other) => {
                    if !crate::version::vercmp(&version(&other.cpv), &version(cpv)).is_gt() {
                        *other = entry;
                    }
                }
                None => missed.push(entry),
            }
        }
        missed
    }

    /// `_add_dep`'s bug 693836 check (`_emerge/depgraph.py:3499-3515`): no
    /// "missing dependency" backtrack (`_skip_restart`) when the atom matches
    /// a package of the node's runtime_pkg_mask whose only reason is a "slot
    /// conflict" with no conflict atoms (`len(reasons) == 1 and not
    /// reasons.get("slot conflict", True)`): a package that satisfied every
    /// parent atom of its conflict.
    fn masked_slot_conflict_package_matches(
        &self,
        request: &EmergeRequest,
        node: &BacktrackNode,
        failure: Option<&ResolveFailure>,
        cache: &ResolutionCache,
    ) -> bool {
        let Some(ResolveFailure::Unsatisfied(atom)) = failure else {
            return false;
        };
        let Ok(atom) = Atom::parse_with_options(atom, SESSION_DEPENDENCY_ATOM_OPTIONS) else {
            return false;
        };
        let candidates: Vec<&RuntimeMask> = node
            .masks
            .iter()
            .filter(|mask| {
                matches!(&mask.info, MaskInfo::SlotConflict { parent_atoms, .. } if parent_atoms.is_empty())
                    && node
                        .masks
                        .iter()
                        .filter(|other| other.mask == mask.mask)
                        .count()
                        == 1
            })
            .map(|mask| &mask.mask)
            .collect();
        if candidates.is_empty() {
            return false;
        }
        let params = self.cached_resolve_params(request, cache).0;
        let dbs = self.masked_dbs(request, &[], cache);
        let (available, installed) = &*dbs;
        let resolver = Resolver::with_cache(available, installed, params, cache.resolver.clone());
        candidates
            .iter()
            .any(|mask| resolver.package_matches_with_own_use(&atom, &mask.cpv, mask.installed))
    }

    /// Whether the unsatisfied atom only fails on its USE deps: `_add_dep` in
    /// Portage's depgraph.py selects `dep.atom.without_use` before recording
    /// "missing dependency" backtrack info and does not backtrack when that
    /// finds a package ("Do not backtrack if only USE have to be changed").
    /// An atom whose USE conditionals evaluated to nothing still has the USE
    /// dependency of its `unevaluated` form, whose required flags
    /// `match_from_list` checks; `without_use` drops that too.
    fn only_use_change_needed(
        &self,
        request: &EmergeRequest,
        failure: Option<&ResolveFailure>,
        unevaluated: Option<&str>,
        runtime_masks: &[RuntimeMask],
        cache: &ResolutionCache,
    ) -> bool {
        let Some(ResolveFailure::Unsatisfied(atom)) = failure else {
            return false;
        };
        let Ok(mut parsed) = Atom::parse_with_options(atom, SESSION_DEPENDENCY_ATOM_OPTIONS) else {
            return false;
        };
        let unevaluated_use = unevaluated
            .and_then(|text| Atom::parse_with_options(text, SESSION_DEPENDENCY_ATOM_OPTIONS).ok())
            .is_some_and(|unevaluated| {
                unevaluated.use_deps.is_some() && unevaluated.cp() == parsed.cp()
            });
        if parsed.blocker.is_some() || (parsed.use_deps.take().is_none() && !unevaluated_use) {
            return false;
        }
        let without_use = parsed.to_string();
        let mut params = self.masked_params(request, runtime_masks, cache).0;
        params.dep_keys.clear();
        let dbs = self.masked_dbs(request, runtime_masks, cache);
        let (available, installed) = &*dbs;
        let resolver = Resolver::with_cache(available, installed, params, cache.resolver.clone());
        resolver.resolve(&[without_use.as_str()]).error.is_none()
            || resolver.autounmask_selects(&parsed)
    }

    /// The parent Portage would mask when this resolver rejected it up front
    /// instead of selecting it and failing on its dependency: the best visible
    /// package for an unsatisfied atom that still has visible candidates.
    fn unrecorded_missing_parent(
        &self,
        request: &EmergeRequest,
        failure: Option<&ResolveFailure>,
        runtime_masks: &[RuntimeMask],
        cache: &ResolutionCache,
    ) -> Option<RuntimeMask> {
        let Some(ResolveFailure::Unsatisfied(atom)) = failure else {
            return None;
        };
        let parsed = Atom::parse_with_options(atom, SESSION_DEPENDENCY_ATOM_OPTIONS).ok()?;
        let mut params = self.masked_params(request, runtime_masks, cache).0;
        params.dep_keys.clear();
        let dbs = self.masked_dbs(request, runtime_masks, cache);
        let (available, installed) = &*dbs;
        let outcome = Resolver::with_cache(available, installed, params, cache.resolver.clone())
            .resolve(&[atom.as_str()]);
        if outcome.error.is_some() {
            return None;
        }
        // The merge list holds ebuilds selected for merge.
        outcome
            .mergelist
            .into_iter()
            .find(|cpv| crate::version::split_cpv(cpv).0 == parsed.cp())
            .map(|cpv| RuntimeMask {
                cpv,
                installed: false,
                source: crate::depgraph::ResolvedPackageSource::Source,
            })
    }

    /// The available and installed packages the resolver sees with
    /// `runtime_masks` applied: a masked ebuild leaves the available
    /// packages, a masked installed instance leaves the installed ones (as an
    /// installed package `--reinstall` names does), so the ebuild of that
    /// version stays selectable.
    /// [`Self::resolve_params`] for `request`, built once per resolution,
    /// with the error loading the repository policy (which
    /// `resolve_params` leaves out of the params) if there was one.
    pub(crate) fn cached_resolve_params(
        &self,
        request: &EmergeRequest,
        cache: &ResolutionCache,
    ) -> (ResolveParams, Option<String>) {
        let (params, error) = cache.params.get_or_init(|| match self.repository_policy() {
            Ok(policy) => (self.resolve_params_with_policy(request, policy), None),
            Err(error) => (self.resolve_params_with_policy(request, None), Some(error)),
        });
        (params.clone(), error.clone())
    }

    /// The cached resolve params without the binary package instances
    /// `runtime_masks` holds: `_wrapped_select_pkg_highest_available_imp`
    /// skips `pkg in self._dynamic_config._runtime_pkg_mask`
    /// (depgraph.py:7910-7912), a Package whose hash key tells binary
    /// instances apart (Package.py:299-318).
    fn masked_params(
        &self,
        request: &EmergeRequest,
        runtime_masks: &[RuntimeMask],
        cache: &ResolutionCache,
    ) -> (ResolveParams, Option<String>) {
        let (mut params, error) = self.cached_resolve_params(request, cache);
        params.binary.candidates.retain(|candidate| {
            !runtime_masks
                .iter()
                .any(|mask| mask.masks_binary(candidate))
        });
        (params, error)
    }

    fn masked_dbs(
        &self,
        request: &EmergeRequest,
        runtime_masks: &[RuntimeMask],
        cache: &ResolutionCache,
    ) -> Rc<(PackageDb, PackageDb)> {
        let dbs = cache.dbs.get_or_init(|| {
            Rc::new((
                self.resolver_ebuilds(request),
                self.resolver_installed(request),
            ))
        });
        if runtime_masks.is_empty() {
            return Rc::clone(dbs);
        }
        if let Some((masks, masked)) = &*cache.masked_dbs.borrow()
            && masks.as_slice() == runtime_masks
        {
            return Rc::clone(masked);
        }
        let (mut available, mut installed) = (**dbs).clone();
        installed.remove_all(
            runtime_masks
                .iter()
                .filter(|mask| mask.installed)
                .map(|mask| mask.cpv.as_str()),
        );
        // A masked binary package instance leaves the binary candidates
        // (`binary_masked_params`); its ebuild stays.
        available.remove_all(
            runtime_masks
                .iter()
                .filter(|mask| mask.masks_ebuild())
                .map(|mask| mask.cpv.as_str()),
        );
        let masked = Rc::new((available, installed));
        *cache.masked_dbs.borrow_mut() = Some((runtime_masks.to_vec(), Rc::clone(&masked)));
        masked
    }

    fn missing_world_node_blocks_plan(
        &self,
        missing: &[crate::session_targets::MissingSetTarget],
        outcome: &ResolveOutcome,
        params: &ResolveParams,
    ) -> bool {
        if missing.is_empty() || outcome.mergelist.is_empty() {
            return false;
        }
        for target in missing {
            let Ok(atom) = Atom::parse_with_options(&target.atom, SESSION_DEPENDENCY_ATOM_OPTIONS)
            else {
                continue;
            };
            for installed_cpv in self.installed.match_atom(&atom) {
                let Some(metadata) = self.installed.metadata(&installed_cpv) else {
                    continue;
                };
                let effective_use = params.effective_use_for(&installed_cpv, metadata);
                let use_list: Vec<&str> = effective_use.iter().map(String::as_str).collect();
                let options = UseReduceOptions {
                    uselist: &use_list,
                    ..UseReduceOptions::default()
                };
                for key in PACKAGE_DEPENDENCY_KEYS {
                    let Some(value) = metadata.raw(key) else {
                        continue;
                    };
                    let Ok(nodes) = use_reduce(value, &options) else {
                        continue;
                    };
                    if built_slot_operator_breaks_plan(
                        &nodes,
                        &outcome.mergelist,
                        &self.available,
                        &self.installed,
                    ) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn resolve_binary_merge(
        &self,
        request: &EmergeRequest,
    ) -> Result<
        (
            ResolveOutcome,
            Vec<ResolverPlanItem>,
            HashMap<String, crate::depgraph::ResolvedPackageSource>,
        ),
        SessionError,
    > {
        // The binary packages are part of every resolution under --usepkg
        // (resolve_params carries them); the merge reads which package type
        // the depgraph selected for each merge from the plan.
        self.binary_candidates(request)?;
        let resolved = self.resolve_with_target_context(request);
        let sources = plan_merge_sources(&resolved.plan);
        Ok((resolved.outcome, resolved.plan, sources))
    }

    /// The binary packages `--usepkg` lets the depgraph choose: PKGDIR's
    /// (bintree.populate's local packages), plus the binhosts' under
    /// `--getbinpkg` (depgraph.py:818-821 adds the bindb to `dbs` only when
    /// `"--usepkg"` is set; run_action adds it for -K, -g and -G).
    fn binary_candidates(
        &self,
        request: &EmergeRequest,
    ) -> Result<crate::depgraph::BinaryPackages, SessionError> {
        let include_remote = request.options.getbinpkg.is_yes();
        let signature = self.binary_signature_policy();
        let mut candidates = crate::session_binpkg::binary_candidates(
            self,
            include_remote,
            signature,
            request.options.pretend,
        )?
        .packages;
        if request.options.nobindeps {
            let requested = self
                .requested_cps(request)
                .map_err(|error| SessionError::Config(error.to_string()))?;
            candidates.retain(|candidate| {
                requested.contains(&crate::version::split_cpv(&candidate.cpv).0)
            });
        }
        Ok(candidates)
    }

    /// The depgraph's binary package options (create_depgraph_params.py
    /// and _wrapped_select_pkg_highest_available_imp's locals,
    /// depgraph.py:7847-7870), with the candidates of
    /// [`Self::binary_candidates`].
    fn binary_selection_policy(
        &self,
        request: &EmergeRequest,
        candidates: crate::depgraph::BinaryPackages,
    ) -> crate::depgraph::BinarySelectionPolicy {
        use crate::depgraph::{
            BinaryChangedDeps,
            BinarySelectionMode,
            BinarySelectionPolicy,
            EbuildVisibility,
        };
        let mode = if request.options.usepkgonly {
            BinarySelectionMode::Only
        } else {
            BinarySelectionMode::Prefer
        };
        let visibility = if request.options.use_ebuild_visibility == crate::cli::YesNo::No {
            EbuildVisibility::Ignore
        } else if request.options.use_ebuild_visibility.is_yes() {
            EbuildVisibility::Enforce
        } else {
            EbuildVisibility::Automatic
        };
        let changed_deps = if request.options.binpkg_changed_deps == crate::cli::YesNo::No {
            BinaryChangedDeps::Ignore
        } else if request.options.binpkg_changed_deps.is_yes() {
            BinaryChangedDeps::Enforce
        } else {
            BinaryChangedDeps::Automatic
        };
        // binpkg_respect_use is the option's value, else "auto" unless
        // --usepkgonly (create_depgraph_params.py:47-55); the depgraph
        // respects USE for "y" and "auto" (depgraph.py:8273-8275).
        let respect_use = match request.options.binpkg_respect_use {
            crate::cli::YesNo::Yes => true,
            crate::cli::YesNo::No => false,
            crate::cli::YesNo::Unset => !request.options.usepkgonly,
        };
        BinarySelectionPolicy::new(mode, candidates)
            .with_ebuild_visibility(visibility)
            .with_changed_deps(changed_deps)
            .with_respect_use(respect_use)
            .with_include(request.options.usepkg_include.clone())
            .with_exclude(request.options.usepkg_exclude.clone())
    }

    fn binary_signature_policy(&self) -> crate::gpkg::GpkgSignaturePolicy {
        crate::gpkg::GpkgSignaturePolicy::from_portage(
            None,
            self.configured_tokens("FEATURES")
                .iter()
                .any(|feature| feature == "binpkg-request-signature"),
            self.configured_tokens("FEATURES")
                .iter()
                .any(|feature| feature == "binpkg-ignore-signature"),
        )
    }

    fn prepare_quickpkg_direct(&self, request: &EmergeRequest) -> Result<(), SessionError> {
        if !request.options.quickpkg_direct.is_yes() || !request.options.usepkg {
            return Ok(());
        }
        let source_root = request
            .options
            .quickpkg_direct_root
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.config_root.clone());
        let resolved = self.resolve_with_target_context(request);
        if let Some(error) = resolved.outcome.error {
            return Err(SessionError::Config(format!("resolution failed: {error}")));
        }
        let options = self.quickpkg_options()?;
        let pkgdir = crate::session_binpkg::pkgdir_path(self);
        for cpv in resolver_plan_merges(&resolved.plan) {
            if !self.package_selected_by_filters(
                &cpv,
                &request.options.usepkg_include,
                &request.options.usepkg_exclude,
            ) {
                continue;
            }
            match crate::quickpkg::package(&source_root, &pkgdir, &cpv, &options) {
                Ok(_) | Err(crate::quickpkg::QuickpkgError::MissingVdbEntry(_)) => {}
                Err(error) => return Err(SessionError::Io(error.to_string())),
            }
        }
        Ok(())
    }

    fn quickpkg_options(&self) -> Result<crate::quickpkg::QuickpkgOptions, SessionError> {
        let format_name = self
            .configured_value("BINPKG_FORMAT")
            .or_else(|| self.configured_value("PORTAGE_BINPKG_FORMAT"))
            .unwrap_or("gpkg");
        let default_compression = if matches!(format_name, "xpak" | "tbz2") {
            "bzip2"
        } else {
            "none"
        };
        let defaults = self
            .configured_value("QUICKPKG_DEFAULT_OPTS")
            .map(shell_words::split)
            .transpose()
            .map_err(|error| SessionError::Config(format!("QUICKPKG_DEFAULT_OPTS: {error}")))?
            .unwrap_or_default();
        Ok(crate::quickpkg::QuickpkgOptions {
            format: crate::quickpkg::QuickpkgFormat::parse(
                format_name,
                self.configured_value("BINPKG_COMPRESS")
                    .unwrap_or(default_compression),
            )
            .map_err(|error| SessionError::Config(error.to_string()))?,
            include_config: quickpkg_option_enabled(&defaults, "--include-config"),
            include_unmodified_config: quickpkg_option_enabled(
                &defaults,
                "--include-unmodified-config",
            ),
            config_protect: self.configured_tokens("CONFIG_PROTECT"),
            config_protect_mask: self.configured_tokens("CONFIG_PROTECT_MASK"),
            xattrs: self
                .configured_tokens("FEATURES")
                .iter()
                .any(|feature| feature == "xattr"),
            xattr_exclude: self
                .configured_value("PORTAGE_XATTR_EXCLUDE")
                .into_iter()
                .flat_map(str::split_whitespace)
                .map(OsString::from)
                .collect(),
            emit: crate::session_binpkg::quickpkg_emit_options(self)?,
        })
    }

    fn binary_repository_policy(
        &self,
        request: &EmergeRequest,
    ) -> crate::binrepo::BinaryRepositoryPolicy {
        crate::binrepo::BinaryRepositoryPolicy {
            nobindeps: request.options.nobindeps,
            // The resolver already applied --use-ebuild-visibility (default
            // "n") when it chose the binary package
            // (_wrapped_select_pkg_highest_available_imp, depgraph.py:
            // 7858-7862, 8060-8075); Binpkg fetches and extracts the package
            // it was given without looking for an ebuild.
            require_visible_ebuild: false,
            signature: self.binary_signature_policy(),
        }
    }

    fn repository_policy(&self) -> Result<Option<crate::profile::RepositoryPolicySet>, String> {
        let locations: Vec<&Path> = self
            .repos
            .iter()
            .map(|repo| repo.location.as_path())
            .filter(|location| location.join("profiles/repo_name").is_file())
            .collect();
        if locations.is_empty() {
            return Ok(None);
        }
        crate::profile::RepositoryPolicySet::load(locations)
            .map(Some)
            .map_err(|error| error.to_string())
    }

    fn available_without_excludes(&self, excludes: &[String]) -> std::borrow::Cow<'_, PackageDb> {
        if excludes.is_empty() {
            return std::borrow::Cow::Borrowed(&self.available);
        }
        let mut available = self.available.clone();
        for cpv in self.available.cpv_all() {
            if self.package_matches_option_atoms(&cpv, excludes) {
                available.remove(&cpv);
            }
        }
        std::borrow::Cow::Owned(available)
    }

    /// The packages the depgraph chose from, as its display and reports
    /// show them: [`Self::resolver_ebuilds`] with each binary package the
    /// depgraph takes under --usepkg in place of its ebuild (see
    /// `Resolver::binary_available`).
    pub(crate) fn resolver_available(&self, request: &EmergeRequest) -> PackageDb {
        let ebuilds = self.resolver_ebuilds(request);
        if !request.options.usepkg {
            return ebuilds;
        }
        let installed = self.resolver_installed(request);
        let targets: Vec<String> = self
            .expand_request_targets_with_origin(request)
            .unwrap_or_default()
            .into_iter()
            .map(|target| target.atom)
            .collect();
        let targets: Vec<&str> = targets.iter().map(String::as_str).collect();
        Resolver::new(&ebuilds, &installed, self.resolve_params(request)).binary_available(&targets)
    }

    /// The ebuilds (and their repository copies) a resolution starts from;
    /// the resolver adds the binary packages itself.
    fn resolver_ebuilds(&self, request: &EmergeRequest) -> PackageDb {
        let available = self.available_without_excludes(&request.options.exclude);
        let has_target_root = self.has_target_root();
        // Only a target root reads the running root's packages.
        let running = if has_target_root {
            self.installed_for_root(RootRole::Running)
        } else {
            PackageDb::new()
        };
        let runtime_root_deps = request.options.root_deps == Some(crate::cli::RootDeps::Runtime);
        let mut normalized = available.map_metadata(std::sync::Arc::new(move |metadata| {
            let eapi = metadata
                .eapi
                .as_deref()
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or_default();
            let mut dropped: Vec<&str> = Vec::new();
            if eapi < 8 {
                dropped.push("IDEPEND");
            }
            if has_target_root && runtime_root_deps && eapi < 7 {
                dropped.push("DEPEND");
            }
            if has_target_root {
                let satisfied = |dropped: &[&str], key: &str| {
                    !dropped.contains(&key)
                        && metadata
                            .raw(key)
                            .is_some_and(|value| dependency_expression_satisfied(value, &running))
                };
                for key in ["BDEPEND", "IDEPEND"] {
                    if satisfied(&dropped, key) {
                        dropped.push(key);
                    }
                }
                if eapi < 7 && satisfied(&dropped, "DEPEND") {
                    dropped.push("DEPEND");
                }
            }
            dropped.retain(|key| metadata.deps.contains_key(*key));
            if dropped.is_empty() {
                return None;
            }
            let mut edited = metadata.clone();
            for key in dropped {
                edited.deps.remove(key);
            }
            Some(edited)
        }));
        if !request.options.useoldpkg_atoms.is_empty() {
            for installed_cpv in self.installed.cpv_all() {
                if !self
                    .package_matches_option_atoms(&installed_cpv, &request.options.useoldpkg_atoms)
                {
                    continue;
                }
                let cp = crate::version::split_cpv(&installed_cpv).0;
                let slot = self
                    .installed
                    .metadata(&installed_cpv)
                    .and_then(|metadata| metadata.slot.as_deref())
                    .unwrap_or("0");
                for available_cpv in normalized.cpv_all() {
                    if available_cpv != installed_cpv
                        && crate::version::split_cpv(&available_cpv).0 == cp
                        && normalized
                            .metadata(&available_cpv)
                            .and_then(|metadata| metadata.slot.as_deref())
                            .unwrap_or("0")
                            == slot
                    {
                        normalized.remove(&available_cpv);
                    }
                }
                if normalized.metadata(&installed_cpv).is_none()
                    && let Some(metadata) = self.installed.metadata(&installed_cpv)
                {
                    normalized.insert(installed_cpv, metadata.clone());
                }
            }
        }
        self.prefer_selected_copies(request, &mut normalized);
        normalized
    }

    /// Chooses the repository copy the resolution uses for each cpv more
    /// than one repository provides (`available` keeps every copy).
    ///
    /// Portage's depgraph sees one `Package` per repository for a cpv
    /// (`depgraph._iter_match_pkgs_atom` yields each, in descending
    /// repository priority), and `_select_pkg_highest_available_imp` takes
    /// the first that passes `_pkg_visibility_check`: a keyword- or
    /// package.mask'ed overlay copy does not hide the visible copy of a
    /// lower-priority repository. An argument atom naming a repository
    /// (`::repo`, from the command line or a set) only sees that
    /// repository's copy. With no visible copy, the highest-priority one
    /// stays, for the masked-package report.
    fn prefer_selected_copies(&self, request: &EmergeRequest, available: &mut PackageDb) {
        let shared = available.shared_cpvs();
        if shared.is_empty() {
            return;
        }
        let repo_atoms: Vec<Atom> = self
            .expand_request_targets_with_origin(request)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|target| {
                Atom::parse_with_options(&target.atom, SESSION_DEPENDENCY_ATOM_OPTIONS).ok()
            })
            .filter(|atom| atom.repo.is_some())
            .collect();
        // The copy each repo-qualified argument atom matches, the first atom
        // (and the highest-priority copy) winning.
        let mut in_repo_atoms: BTreeMap<&str, &crate::dbapi::PackageCandidate> = BTreeMap::new();
        for atom in &repo_atoms {
            for candidate in available.match_candidates(atom).into_iter().rev() {
                in_repo_atoms
                    .entry(candidate.identity.cpv.as_str())
                    .or_insert(candidate);
            }
        }
        let installed = PackageDb::new();
        let resolver = Resolver::new(available, &installed, self.resolve_params(request));
        let mut preferred = Vec::new();
        for cpv in &shared {
            let candidates = available.candidates_for_cpv(cpv);
            if candidates
                .iter()
                .any(|candidate| candidate.metadata.is_binary())
            {
                continue;
            }
            // candidates_for_cpv lists the lowest repository priority first.
            let in_repo = in_repo_atoms.get(cpv.as_str()).copied();
            let chosen = in_repo.or_else(|| {
                candidates
                    .iter()
                    .rev()
                    .find(|candidate| resolver.ebuild_copy_visible(cpv, &candidate.metadata))
                    .copied()
            });
            if let Some(candidate) = chosen {
                preferred.push(candidate.identity.clone());
            }
        }
        for identity in preferred {
            available.prefer_candidate(identity);
        }
    }

    fn resolver_installed(&self, request: &EmergeRequest) -> PackageDb {
        let mut installed = PackageDb::new();
        for shared in fake_vartree_view(self.installed.shared_candidates()) {
            let candidate: &crate::dbapi::PackageCandidate = shared;
            if self.has_target_root() && candidate.identity.root != RootRole::Target {
                continue;
            }
            let cpv = candidate.identity.cpv.as_str();
            // The ebuild's metadata is read only when an option compares it.
            let source = || self.available.metadata(cpv);
            let reinstall =
                self.package_matches_option_atoms(cpv, &request.options.reinstall_atoms);
            let changed_repo = request.options.newrepo
                && source().is_some_and(|source| source.repo != candidate.metadata.repo);
            let changed_slot = request.options.changed_slot.is_yes()
                && source().is_some_and(|source| {
                    source.slot != candidate.metadata.slot
                        || source.sub_slot != candidate.metadata.sub_slot
                });
            if reinstall || changed_repo || changed_slot {
                continue;
            }
            if request.options.ignore_built_slot_operator_deps.is_yes() {
                let mut candidate = candidate.clone();
                for value in candidate.metadata.deps.values_mut() {
                    *value = without_built_slot_operators(value);
                }
                installed.insert_candidate(candidate);
            } else {
                installed.insert_shared(std::sync::Arc::clone(shared));
            }
        }
        installed
    }

    /// The opt-in complete-graph rerun of `resolve`: an explicit
    /// --complete-graph-if-new-use/-ver=y or --rebuild-if-new-slot=y that
    /// sees an installed package change, behind `_complete_graph`'s first
    /// check ([`complete_mode_allowed`]), the same one
    /// [`Self::portage_complete_mode`] applies.
    fn conditional_complete_graph_required(
        &self,
        request: &EmergeRequest,
        available: &PackageDb,
        installed: &PackageDb,
        params: &ResolveParams,
        plan: &[ResolverPlanItem],
    ) -> bool {
        if !complete_mode_allowed(request, params) {
            return false;
        }
        let check_use = request.options.complete_graph_if_new_use.is_yes();
        let check_version = request.options.complete_graph_if_new_ver.is_yes();
        let check_slot = request.options.rebuild_if_new_slot.is_yes();
        self.installed_change_in_plan(
            available,
            installed,
            params,
            plan,
            check_use,
            check_version,
            check_slot,
        )
    }

    /// Whether Portage's depgraph runs `_complete_graph` in complete mode
    /// for this successful plan, its checks in source order:
    /// 1. `if "--buildpkgonly" in self._frozen_config.myopts or "recurse"
    ///    not in self._dynamic_config.myparams: return 1` (no complete
    ///    mode under --buildpkgonly or --nodeps).
    /// 2. `complete_if_new_use = myparams.get("complete_if_new_use", "y")
    ///    == "y"`, the same for `complete_if_new_ver`, and
    ///    `rebuild_if_new_slot = myparams.get("rebuild_if_new_slot", "y")
    ///    == "y"`; `complete_if_new_slot = rebuild_if_new_slot`. So each
    ///    trigger is on unless its option is an explicit =n.
    /// 3. `if "complete" not in myparams and (complete_if_new_use or
    ///    complete_if_new_ver or complete_if_new_slot)`: "Enable complete
    ///    mode if an installed package will change somehow" (see
    ///    `installed_change_in_plan`).
    /// 4. `if "complete" not in myparams: return 1`.
    fn portage_complete_mode(
        &self,
        request: &EmergeRequest,
        available: &PackageDb,
        installed: &PackageDb,
        params: &ResolveParams,
        plan: &[ResolverPlanItem],
    ) -> bool {
        if !complete_mode_allowed(request, params) {
            return false;
        }
        params.complete_graph
            || crate::depgraph::installed_change_for_merges(
                available,
                installed,
                params,
                &resolver_plan_merges(plan),
                params.complete_if_new,
            )
    }

    /// `_complete_graph`'s loop over the merge nodes, for this plan's merges
    /// (see `crate::depgraph::installed_change_for_merges`).
    #[allow(clippy::too_many_arguments)]
    fn installed_change_in_plan(
        &self,
        available: &PackageDb,
        installed: &PackageDb,
        params: &ResolveParams,
        plan: &[ResolverPlanItem],
        check_use: bool,
        check_version: bool,
        check_slot: bool,
    ) -> bool {
        crate::depgraph::installed_change_for_merges(
            available,
            installed,
            params,
            &resolver_plan_merges(plan),
            crate::depgraph::CompleteIfNew {
                use_change: check_use,
                version: check_version,
                slot: check_slot,
            },
        )
    }

    fn installed_for_root(&self, root: RootRole) -> PackageDb {
        let mut installed = PackageDb::new();
        for candidate in self.installed.candidates() {
            if candidate.identity.root == root {
                installed.insert_candidate(candidate.clone());
            }
        }
        installed
    }

    fn apply_idepend_dependencies(
        &self,
        available: &PackageDb,
        installed: &PackageDb,
        params: &ResolveParams,
        outcome: &mut ResolveOutcome,
    ) {
        let mut index = 0;
        while index < outcome.mergelist.len() {
            let parent = outcome.mergelist[index].clone();
            let Some(metadata) = available.metadata(&parent) else {
                index += 1;
                continue;
            };
            let eapi = metadata
                .eapi
                .as_deref()
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or_default();
            if eapi < 8 || !params.dep_keys.iter().any(|key| key == "IDEPEND") {
                index += 1;
                continue;
            }
            let Some(value) = metadata.raw("IDEPEND") else {
                index += 1;
                continue;
            };
            let use_flags = params.effective_use_for(&parent, metadata);
            let use_list: Vec<&str> = use_flags.iter().map(String::as_str).collect();
            let Ok(nodes) = use_reduce(
                value,
                &UseReduceOptions {
                    uselist: &use_list,
                    ..UseReduceOptions::default()
                },
            ) else {
                index += 1;
                continue;
            };
            let mut atoms = Vec::new();
            collect_dependency_atoms(&nodes, &mut atoms);
            let mut added = Vec::new();
            for atom in atoms {
                if atom.blocker.is_some() || !installed.match_atom(&atom).is_empty() {
                    continue;
                }
                let atom_text = atom.to_string();
                let resolved =
                    Resolver::new(available, installed, params.clone()).resolve_plan(&[&atom_text]);
                if resolved.error.is_none() {
                    for cpv in resolver_plan_merges(&resolved.plan) {
                        if !outcome.mergelist.contains(&cpv) && !added.contains(&cpv) {
                            added.push(cpv);
                        }
                    }
                }
            }
            if !added.is_empty() {
                outcome.mergelist.splice(index..index, added);
                continue;
            }
            index += 1;
        }
    }

    pub(crate) fn package_matches_option_atoms(&self, cpv: &str, values: &[String]) -> bool {
        // No option atom can match: skip reading the package's metadata.
        if values.iter().all(|value| value.trim().is_empty()) {
            return false;
        }
        let Some(metadata) = self
            .available
            .metadata(cpv)
            .or_else(|| self.installed.metadata(cpv))
        else {
            return false;
        };
        values
            .iter()
            .flat_map(|value| value.split_whitespace())
            .any(|value| {
                option_atom_for_cpv(value, cpv)
                    .is_some_and(|atom| metadata.matches_atom(cpv, &atom))
            })
    }

    fn package_selected_by_filters(
        &self,
        cpv: &str,
        includes: &[String],
        excludes: &[String],
    ) -> bool {
        let include_tokens: Vec<&str> = includes
            .iter()
            .flat_map(|value| value.split_whitespace())
            .collect();
        let exclude_tokens: Vec<&str> = excludes
            .iter()
            .flat_map(|value| value.split_whitespace())
            .collect();
        let conflicts: HashSet<&str> = include_tokens
            .iter()
            .copied()
            .filter(|token| exclude_tokens.contains(token))
            .collect();
        let included = include_tokens
            .iter()
            .copied()
            .filter(|token| !conflicts.contains(token))
            .collect::<Vec<_>>();
        let excluded = exclude_tokens
            .iter()
            .copied()
            .filter(|token| !conflicts.contains(token))
            .collect::<Vec<_>>();
        (included.is_empty()
            || included.iter().any(|value| {
                option_atom_for_cpv(value, cpv).is_some_and(|atom| {
                    self.available
                        .metadata(cpv)
                        .or_else(|| self.installed.metadata(cpv))
                        .is_some_and(|metadata| metadata.matches_atom(cpv, &atom))
                })
            }))
            && !excluded.iter().any(|value| {
                option_atom_for_cpv(value, cpv).is_some_and(|atom| {
                    self.available
                        .metadata(cpv)
                        .or_else(|| self.installed.metadata(cpv))
                        .is_some_and(|metadata| metadata.matches_atom(cpv, &atom))
                })
            })
    }

    fn apply_rebuild_controls(
        &self,
        request: &EmergeRequest,
        available: &PackageDb,
        params: &ResolveParams,
        plan: &[ResolverPlanItem],
        outcome: &mut ResolveOutcome,
    ) {
        let options = &request.options;
        if !options.rebuild_if_new_rev.is_yes()
            && !options.rebuild_if_new_ver.is_yes()
            && !options.rebuild_if_unbuilt.is_yes()
        {
            return;
        }

        // _rebuild_config._needs_rebuild (depgraph.py:445-447): "if
        // dep_pkg.built or dep_root_slot in self.orig_rebuild_list: return
        // False", so a binary package is no reason to rebuild its parents.
        let changed: Vec<String> = plan
            .iter()
            .filter_map(|item| match item {
                ResolverPlanItem::Merge(item) if !item.source.is_binary() => Some(&item.cpv),
                _ => None,
            })
            .filter(|cpv| outcome.mergelist.contains(cpv))
            .cloned()
            .collect();
        let mut planned: HashSet<String> = outcome.mergelist.iter().cloned().collect();
        let mut seen_parents = HashSet::new();
        for (installed_cpv, installed_metadata) in self.installed.iter() {
            let parent_cp = crate::version::split_cpv(installed_cpv).0;
            let parent_slot = installed_metadata.slot.as_deref().unwrap_or("0");
            if !seen_parents.insert((parent_cp.clone(), parent_slot.to_string()))
                || outcome.mergelist.iter().any(|cpv| {
                    crate::version::split_cpv(cpv).0 == parent_cp
                        && available
                            .metadata(cpv)
                            .and_then(|metadata| metadata.slot.as_deref())
                            .unwrap_or("0")
                            == parent_slot
                })
                || self.package_matches_option_atoms(installed_cpv, &options.rebuild_exclude)
            {
                continue;
            }

            let rebuild = changed.iter().any(|dependency| {
                !self.package_matches_option_atoms(dependency, &options.rebuild_ignore)
                    && self.rebuild_dependency_changed(dependency, options, available)
                    && installed_build_depends_on(
                        installed_cpv,
                        installed_metadata,
                        dependency,
                        available,
                        params,
                    )
            });
            if !rebuild {
                continue;
            }

            let target = format!("{parent_cp}:{parent_slot}");
            if available
                .match_str(&target)
                .is_ok_and(|matches| matches.is_empty())
            {
                continue;
            }
            let mut installed = self.installed.clone();
            for cpv in self.installed.cpv_all() {
                if crate::version::split_cpv(&cpv).0 == parent_cp
                    && self
                        .installed
                        .metadata(&cpv)
                        .and_then(|metadata| metadata.slot.as_deref())
                        .unwrap_or("0")
                        == parent_slot
                {
                    installed.remove(&cpv);
                }
            }
            let resolver = Resolver::new(available, &installed, params.clone());
            let rebuild_outcome = resolver.resolve_plan(&[target.as_str()]);
            if let Some(error) = rebuild_outcome.error.clone() {
                outcome.error = Some(error);
                outcome.mergelist.clear();
                return;
            }
            for cpv in resolver_plan_merges(&rebuild_outcome.plan) {
                if planned.insert(cpv.clone()) {
                    outcome.mergelist.push(cpv);
                }
            }
        }
    }

    fn rebuild_dependency_changed(
        &self,
        cpv: &str,
        options: &EmergeOptions,
        available: &PackageDb,
    ) -> bool {
        if options.rebuild_if_unbuilt.is_yes() {
            return true;
        }
        let cp = crate::version::split_cpv(cpv).0;
        let slot = available
            .metadata(cpv)
            .and_then(|metadata| metadata.slot.as_deref())
            .unwrap_or("0");
        let installed: Vec<&str> = self
            .installed
            .iter()
            .filter(|(installed_cpv, metadata)| {
                crate::version::split_cpv(installed_cpv).0 == cp
                    && metadata.slot.as_deref().unwrap_or("0") == slot
            })
            .map(|(installed_cpv, _)| installed_cpv)
            .collect();
        if options.rebuild_if_new_rev.is_yes() && !installed.contains(&cpv) {
            return true;
        }
        if options.rebuild_if_new_ver.is_yes() {
            let selected = version_without_revision(cpv);
            return !installed
                .iter()
                .any(|installed_cpv| version_without_revision(installed_cpv) == selected);
        }
        false
    }

    fn expand_request_targets(
        &self,
        request: &EmergeRequest,
    ) -> Result<Vec<String>, ResolveFailure> {
        self.expand_request_targets_with_origin(request)
            .map(|targets| targets.into_iter().map(|target| target.atom).collect())
    }

    fn expand_request_targets_with_origin(
        &self,
        request: &EmergeRequest,
    ) -> Result<Vec<crate::session_targets::ExpandedTarget>, ResolveFailure> {
        use crate::session_targets::{ExpandedTarget, TargetOrigin};

        let mut registry = crate::sets::SetRegistry::new();
        registry.define_from_text("selected", &self.world_atoms().join("\n"));
        registry.define_from_text(
            "system",
            &self
                .profile
                .as_ref()
                .map(|profile| profile.system_set.join("\n"))
                .unwrap_or_default(),
        );
        registry.define_world();
        if request.sets.iter().any(|set| set == "security") {
            let security = self
                .security_updates()
                .map_err(|error| ResolveFailure::InvalidPolicy(error.to_string()))?;
            let atoms = security
                .iter()
                .flat_map(|(_, atoms)| atoms.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            registry.define_from_text("security", &atoms);
        }
        let sets_dir = self.config_root.join("etc/portage/sets");
        if let Ok(entries) = std::fs::read_dir(sets_dir) {
            let mut files: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .collect();
            files.sort();
            for path in files {
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if let Ok(text) = std::fs::read_to_string(&path) {
                    registry.define_from_text(name, &text);
                }
            }
        }

        let mut arguments = request.raw_args.clone();
        if arguments.is_empty() {
            arguments.extend(request.raw_targets.iter().cloned());
            arguments.extend(request.sets.iter().map(|set| format!("@{set}")));
        }
        let mut targets: Vec<ExpandedTarget> = Vec::new();
        // Position of each (arg, atom) pair in depgraph._resolve's walk.
        let mut seq = 0usize;
        for argument in arguments {
            let (atoms, origin) = if let Some(set) = argument.strip_prefix('@') {
                if !registry.contains(set) {
                    return Err(ResolveFailure::Unsatisfied(format!("@{set}")));
                }
                (
                    registry.resolve_order(set),
                    TargetOrigin::Set(set.to_string()),
                )
            } else {
                (vec![argument.clone()], TargetOrigin::Argument)
            };
            for atom in atoms {
                // The SetArg holding the atom is the innermost nested set
                // (`_expand_set_args` yields one SetArg per nested set,
                // depgraph.py:3335-3341).
                let mut parent = "args".to_string();
                let roots = match &origin {
                    TargetOrigin::Argument => vec![format!("\"{argument}\" [argument]")],
                    TargetOrigin::Set(set) => {
                        let path = registry
                            .path_to(set, &atom)
                            .unwrap_or_else(|| vec![set.clone()]);
                        parent = path.last().cloned().unwrap_or_else(|| set.clone());
                        path.iter()
                            .rev()
                            .enumerate()
                            .map(|(index, name)| {
                                let kind = if index + 1 == path.len() {
                                    "argument"
                                } else {
                                    "set"
                                };
                                format!("\"@{name}\" [{kind}]")
                            })
                            .collect()
                    }
                };
                let expanded = match self.expand_raw_target(&atom) {
                    Ok(expanded) => expanded,
                    Err(_) if matches!(&origin, TargetOrigin::Set(set) if set == "selected" || set == "world") => {
                        atom
                    }
                    Err(error) => return Err(error),
                };
                // depgraph.py:11351-11356: a SetArg shows the atom, an atom
                // argument `arg.arg` as typed.
                let argument_ref = crate::session_targets::ArgumentRef {
                    seq,
                    shown: match &origin {
                        TargetOrigin::Argument => argument.clone(),
                        TargetOrigin::Set(_) => expanded.clone(),
                    },
                    parent,
                };
                seq += 1;
                if let Some(existing) = targets.iter_mut().find(|target| target.atom == expanded) {
                    existing.add_origin(origin.clone());
                    existing.add_argument(argument_ref);
                } else {
                    let mut target =
                        ExpandedTarget::new(expanded, origin.clone()).with_roots(roots);
                    target.add_argument(argument_ref);
                    targets.push(target);
                }
            }
        }
        Ok(targets)
    }

    /// The targets depgraph._resolve selects packages for, and the atoms of
    /// the "selected"/"world" sets it puts in `_missing_args` instead
    /// (`if not pkg: ... if isinstance(arg, SetArg) and arg.name in
    /// ("selected", "world"): self._dynamic_config._missing_args.append(...)`),
    /// which display_problems reports as "Ebuilds for the following packages
    /// are either all masked or don't exist".
    ///
    /// For those set atoms an installed package is no substitute for an
    /// ebuild: when no visible ebuild matches (none exists, or every match is
    /// keyword-masked, package.masked or has invalid metadata), emerge lists
    /// the atom as missing even with --update/--noreplace (selective) or
    /// --autounmask=y, where a plain argument atom keeps its installed
    /// package. Only the visibility of this run counts (`visible_matches`).
    ///
    /// The installed package of such an atom still enters emerge's graph
    /// (its dependencies are traversed and can cause blockers, slot
    /// conflicts and backtracking), so an atom whose matching ebuilds all
    /// exist but are masked stays a target as well, as it did before this
    /// report was added. The same holds when no ebuild exists at all but an
    /// installed package matches (depgraph.py:5541-5575); only an atom
    /// nothing matches is dropped (:5581, :5618-5619).
    fn resolution_targets(
        &self,
        request: &EmergeRequest,
        resolver: &Resolver<'_>,
        available: &PackageDb,
    ) -> Result<crate::session_targets::ResolutionTargets, ResolveFailure> {
        let expanded = self.expand_request_targets_with_origin(request)?;
        let mut resolution = crate::session_targets::ResolutionTargets {
            resolve_order: expanded.iter().map(|target| target.atom.clone()).collect(),
            ..Default::default()
        };
        for target in expanded {
            // depgraph.py:5518-5522: an argument atom a package.provided
            // entry matches goes to `_pprovided_args`, and `_resolve`
            // `continue`s before any other check. The resolver's
            // `expand_atom` likewise takes it as satisfied. The later
            // old-style virtual re-checks (:5581-5595, :5620-5631) need
            // `pkgsettings.getvirtuals()` entries, which come only from profile
            // `virtuals` files (VirtualsManager.py:45-109, "support for
            // PROVIDE virtuals was removed in portage-2.3.25"); the port's
            // profile loader reads none, so they never apply.
            if Atom::parse_with_options(&target.atom, SESSION_DEPENDENCY_ATOM_OPTIONS)
                .is_ok_and(|atom| resolver.package_provided_satisfies(&atom))
            {
                resolution.push_provided(&target);
                resolution.targets.push(target);
                continue;
            }
            if target.allows_missing_ebuild() {
                let atom =
                    Atom::parse_with_options(&target.atom, SESSION_DEPENDENCY_ATOM_OPTIONS).ok();
                let has_visible = atom
                    .as_ref()
                    .is_some_and(|atom| !resolver.visible_matches(atom).is_empty());
                // Under --usepkgonly an installed match is selected and not
                // listed (`and not usepkgonly`, depgraph.py:5561-5575); only
                // a target `_select_package` finds nothing for is
                // (:5581-5619).
                let usepkgonly_installed = request.options.usepkgonly
                    && atom
                        .as_ref()
                        .is_some_and(|atom| !self.installed.match_atom(atom).is_empty());
                if !has_visible && !usepkgonly_installed {
                    let selectable = atom.as_ref().is_some_and(|atom| {
                        !available.match_atom(atom).is_empty()
                            || !self.installed.match_atom(atom).is_empty()
                    });
                    // `if not pkg:` (depgraph.py:5581): an atom any of whose
                    // matches `--exclude` names is skipped (:5597-5607)
                    // before it can be listed in _missing_args (:5618-5619).
                    if !selectable
                        && self
                            .target_is_explicitly_excluded(&target.atom, &request.options.exclude)
                    {
                        continue;
                    }
                    // depgraph.py:5561-5575 appends the atom to
                    // _missing_args, unless the installed pkg _select_package
                    // returned is excluded (:5571-5573), and still adds that
                    // pkg; only `if not pkg:` (:5581, :5618-5619) `continue`s
                    // before the graph.
                    let installed_excluded = atom.as_ref().is_some_and(|atom| {
                        self.installed.match_atom(atom).pop().is_some_and(|cpv| {
                            self.package_matches_option_atoms(&cpv, &request.options.exclude)
                        })
                    });
                    if !installed_excluded {
                        let world_file_entry = self.is_world_file_target(request, &target);
                        resolution.push_missing(&target, world_file_entry);
                    }
                    if !selectable {
                        continue;
                    }
                }
            }
            resolution.targets.push(target);
        }
        Ok(resolution)
    }

    fn target_is_explicitly_excluded(&self, target: &str, excludes: &[String]) -> bool {
        if excludes.is_empty() {
            return false;
        }
        let Ok(atom) = Atom::parse_with_options(target, SESSION_DEPENDENCY_ATOM_OPTIONS) else {
            return false;
        };
        self.available
            .cpv_all()
            .into_iter()
            .chain(self.installed.cpv_all())
            .any(|cpv| {
                self.available
                    .metadata(&cpv)
                    .or_else(|| self.installed.metadata(&cpv))
                    .is_some_and(|metadata| metadata.matches_atom(&cpv, &atom))
                    && self.package_matches_option_atoms(&cpv, excludes)
            })
    }

    /// depgraph.display_problems' world_problems: only when the "world" set was
    /// requested (`"world" in self._dynamic_config.sets[root].sets`), for a
    /// missing atom of the selected/world set that is in the world file.
    fn is_world_file_target(
        &self,
        request: &EmergeRequest,
        target: &crate::session_targets::ExpandedTarget,
    ) -> bool {
        if !request.sets.iter().any(|set| set == "world") {
            return false;
        }
        target.comes_from_set("selected")
            || (target.comes_from_set("world")
                && self.world_atoms().iter().any(|atom| atom == &target.atom))
    }

    fn security_updates(&self) -> Result<Vec<(String, Vec<String>)>, SessionError> {
        let mut directories = BTreeSet::new();
        if let Some(path) = self.configured_value("GLSA_DIR") {
            directories.insert(root_scoped_path(&self.eroot, Path::new(path)));
        }
        directories.extend(
            self.repos
                .iter()
                .map(|repo| repo.location.join("metadata/glsa")),
        );
        let injected: BTreeSet<String> =
            std::fs::read_to_string(self.eroot.join("var/lib/portage/glsa_injected"))
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_string)
                .collect();
        let mut advisories = BTreeMap::new();
        for directory in directories {
            let security =
                crate::sets::SecuritySet::from_directory(&directory).map_err(|error| {
                    SessionError::Config(format!("{}: {error}", directory.display()))
                })?;
            for advisory in security.advisories() {
                advisories
                    .entry(advisory.id.clone())
                    .or_insert_with(|| advisory.clone());
            }
        }

        let mut updates = Vec::new();
        for (id, advisory) in advisories {
            if injected.contains(&id) {
                continue;
            }
            let atoms = crate::sets::SecuritySet::new(vec![advisory])
                .select_updates(&self.arch(), &self.available, &self.installed)
                .map_err(|error| SessionError::Config(format!("GLSA {id}: {error}")))?
                .into_iter()
                .map(|atom| atom.to_string())
                .collect::<Vec<_>>();
            if !atoms.is_empty() {
                updates.push((id, atoms));
            }
        }
        Ok(updates)
    }

    fn persist_merged_security_advisories(
        &self,
        request: &EmergeRequest,
        merged: &[String],
    ) -> Result<(), SessionError> {
        if !request.sets.iter().any(|set| set == "security") {
            return Ok(());
        }
        let merged: HashSet<&str> = merged.iter().map(String::as_str).collect();
        let path = self.eroot.join("var/lib/portage/glsa_injected");
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        let mut injected: BTreeSet<String> = existing
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect();
        let before = injected.len();
        for (id, atoms) in self.security_updates()? {
            if atoms.iter().all(|atom| {
                atom.strip_prefix('=')
                    .is_some_and(|cpv| merged.contains(cpv))
            }) {
                injected.insert(id);
            }
        }
        if injected.len() != before {
            let mut content = injected.into_iter().collect::<Vec<_>>().join("\n");
            content.push('\n');
            write_selected_file(&path, &content)?;
        }
        Ok(())
    }

    fn requested_cps(&self, request: &EmergeRequest) -> Result<HashSet<String>, ResolveFailure> {
        self.expand_request_targets(request)?
            .into_iter()
            .map(|target| {
                Atom::parse_with_options(&target, SESSION_DEPENDENCY_ATOM_OPTIONS)
                    .map(|atom| atom.cp())
                    .map_err(|_| ResolveFailure::Unsatisfied(target))
            })
            .collect()
    }

    /// depgraph._select_files for an atom argument: one whose part before
    /// any `:` names a category is taken as it is (depgraph.py:5293-5301);
    /// any other (bare, or with an operator, slot, USE or repo dep) goes
    /// through `_dep_expand` (:4943-4972): `insert_category_into_atom(x,
    /// cat)` for every category in which a db (ebuilds, installed) has the
    /// `null/` atom's package name. A single non-virtual next to
    /// acct-group/acct-user/virtual expansions wins (:5316-5330), more than
    /// one is ambiguous (:5332-5341), and none gives the `null/` atom, or
    /// its `virtual/` form when the profiles' old-style virtuals name it
    /// (`get_virts_p`, :5342-5357).
    fn expand_raw_target(&self, target: &str) -> Result<String, ResolveFailure> {
        if crate::atom::names_category(target) {
            return Ok(target.to_string());
        }
        let Some(null_atom) = crate::atom::insert_category_into_atom(target, "null") else {
            return Ok(target.to_string());
        };
        let Ok(parsed) = Atom::parse_with_options(&null_atom, SESSION_DEPENDENCY_ATOM_OPTIONS)
        else {
            return Ok(null_atom);
        };
        let atom_pn = parsed.package;
        let categories: BTreeSet<String> = self
            .available
            .cpv_all()
            .into_iter()
            .chain(self.installed.cpv_all())
            .filter_map(|cpv| {
                let (cp, _) = crate::version::split_cpv(&cpv);
                let (category, package) = cp.split_once('/')?;
                (package == atom_pn).then(|| category.to_string())
            })
            .collect();
        let mut expanded: Vec<(String, String)> = categories
            .into_iter()
            .filter_map(|category| {
                crate::atom::insert_category_into_atom(target, &category)
                    .map(|atom| (category, atom))
            })
            .collect();
        if expanded.len() > 1 {
            let non_virtual: Vec<&(String, String)> = expanded
                .iter()
                .filter(|(category, _)| {
                    !matches!(category.as_str(), "acct-group" | "acct-user" | "virtual")
                })
                .collect();
            if let [candidate] = non_virtual.as_slice() {
                expanded = vec![(*candidate).clone()];
            }
        }
        match expanded.as_slice() {
            [(_, atom)] => Ok(atom.clone()),
            [] if self.profile_virtual_names().contains(&atom_pn) => {
                Ok(null_atom.replacen("null/", "virtual/", 1))
            }
            [] => Ok(null_atom),
            // depgraph.py:5332-5341; ambiguous_package_name lists
            // `sorted({portage.dep_getkey(atom) for atom in atoms})`.
            _ => Err(ResolveFailure::AmbiguousPackageName {
                arg: target.to_string(),
                cps: expanded
                    .iter()
                    .map(|(category, _)| format!("{category}/{atom_pn}"))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            }),
        }
    }

    /// The set check emerge makes before depclean and prune: with an empty
    /// @world set (no selected atoms or sets, and an empty system and profile
    /// set) it reports the missing sets and aborts, since every installed
    /// package would be removed.
    fn removal_set_configuration_problem(&self) -> Option<String> {
        let (system_empty, profile_empty) = self.profile.as_ref().map_or((true, true), |profile| {
            (
                profile.system_set.is_empty(),
                profile.profile_set.is_empty(),
            )
        });
        let selected_sets = std::fs::read_to_string(self.world_sets_path()).unwrap_or_default();
        let selected_empty = self.world_atoms().is_empty()
            && selected_sets.lines().all(|line| line.trim().is_empty());
        if !(system_empty && profile_empty && selected_empty) {
            return None;
        }
        let mut out = String::from("!!! You have no system list.\n");
        out.push_str("!!! You have no world file.\n");
        out.push_str("!!! Your @world set is empty.\n");
        out.push_str("!!! Aborting due to set configuration errors displayed above.\n");
        Some(out)
    }

    /// Port of the argument check `run_action` makes for the removal actions
    /// (`_emerge/actions.py`): each target is expanded with `dep_expand`
    /// against the installed database, and a short name that more than one
    /// installed category provides (`cpv_expand`'s `AmbiguousPackageName`)
    /// aborts with the list of fully-qualified names on stderr.
    /// Only the arguments action_uninstall hands to dep_expand are checked
    /// ([`uninstall_dep_expands`]), with `ignore_missing_eq = action in
    /// ("clean", "rage-clean", "unmerge")` (actions.py:2775).
    fn ambiguous_installed_target(&self, request: &EmergeRequest) -> Option<String> {
        let ignore_missing_eq = matches!(
            request.action,
            EmergeAction::Clean | EmergeAction::RageClean | EmergeAction::Unmerge
        );
        request
            .raw_targets
            .iter()
            .filter(|target| uninstall_dep_expands(target, ignore_missing_eq))
            .find_map(|target| self.ambiguous_installed_name(target))
    }

    /// action_uninstall's report (actions.py:2790-2807) when
    /// `dep_expand(target, mydb=vardb)` raises AmbiguousPackageName
    /// ([`Self::installed_cpv_expand`] on the package name of
    /// [`crate::atom::dep_expand_null_atom`]).
    fn ambiguous_installed_name(&self, target: &str) -> Option<String> {
        let (_, atom) = crate::atom::dep_expand_null_atom(target)?;
        let matches = self.installed_cpv_expand(&atom.package).err()?;
        let message = format!(
            "The short ebuild name \"{target}\" is ambiguous.  Please specify one of the following fully-qualified ebuild names instead:"
        );
        let mut out = String::new();
        for line in python_textwrap(&message, 70) {
            out.push_str(&format!("!!! {line}\n"));
        }
        for cp in &matches {
            out.push_str(&format!("    {cp}\n"));
        }
        out.push('\n');
        Some(out)
    }

    /// Renders a request as an emerge-style pretend plan (the `--pretend`/`-p`
    /// output), returning the human-readable report.
    pub fn pretend(&self, request: &EmergeRequest) -> String {
        let (stdout, stderr) = self.pretend_streams(request);
        stdout + &stderr
    }

    /// The pretend report split the way emerge writes it: the plan, preceded by
    /// the dependency-calculation preamble, on stdout and the resolution
    /// problems (`display_problems`) on stderr.
    pub fn pretend_streams(&self, request: &EmergeRequest) -> (String, String) {
        let (stdout, stderr, _) = self.pretend_streams_status(request);
        (stdout, stderr)
    }

    /// `pretend_streams` plus the exit status `action_build` returns: 1 when
    /// the depgraph was not a success (a failed resolution or a needed
    /// autounmask change), else `os.EX_OK`. What `display_problems` writes to
    /// stderr (e.g. the world file's missing atoms) does not change it.
    fn pretend_streams_status(&self, request: &EmergeRequest) -> (String, String, i32) {
        let (stdout, stderr, failed) = self.pretend_streams_resolved(request);
        // action_build starts with chk_updated_cfg_files(EROOT, ["/etc/portage"]).
        let mut stdout = format!("{}{stdout}", self.updated_config_notice());
        // post_emerge: "GLEP 42 says to display news *after* an emerge
        // --pretend" (FEATURES news; the count updates the unread lists).
        stdout.push_str(&self.run_action_news());
        let status = i32::from(failed);
        // actions.py `action_build`: --tree is dropped under --nodeps.
        if request.options.tree && request.options.nodeps {
            let name = |flag| crate::cli::short_to_long(flag).unwrap_or_default();
            let warning = format!(
                " * {} is broken with {}. Disabling...\n",
                name('t'),
                name('O')
            );
            return (stdout, format!("{warning}{stderr}"), status);
        }
        (stdout, stderr, status)
    }

    /// The pretend report's streams and whether the resolution failed. On
    /// stderr the depend phases print in Portage's order: those of the
    /// resolution, then those of the merge list display (check_system_world),
    /// then the problems, which write the ones `_show_unsatisfied_dep` runs
    /// where it runs them.
    fn pretend_streams_resolved(&self, request: &EmergeRequest) -> (String, String, bool) {
        let started = std::time::Instant::now();
        let resolution = self.resolve_with_autounmask_use(request);
        let log = self.available.depend_phase_log();
        let resolution_output = log.take_output();
        let (stdout, stderr, failed) = self.pretend_streams_planned(request, started, resolution);
        let display_output = log.take_output();
        (
            stdout,
            format!("{resolution_output}{display_output}{stderr}"),
            failed,
        )
    }

    /// The pretend report's streams for a resolution that started at
    /// `started`, and whether it failed. `display_problems` writes the slot
    /// conflicts left in the graph first (`_show_slot_collision_notice`).
    fn pretend_streams_planned(
        &self,
        request: &EmergeRequest,
        started: std::time::Instant,
        resolution: (
            SessionResolveOutcome,
            Vec<NeededUseChange>,
            crate::depgraph::UseChanges,
        ),
    ) -> (String, String, bool) {
        // display_problems runs `_show_circular_deps` first (depgraph.py:
        // 11269-11270), with the USE the run displays.
        let circular = resolution.0.circular_report.as_deref().map(|report| {
            let params = self
                .resolve_params(request)
                .with_use_overrides(&resolution.2);
            render_circular_deps(request, self, &params, report)
        });
        // It drops --quiet and sets --verbose and --tree in myopts for the
        // reports after it (:10465-10467), unless it wrote the JSON report.
        let forced;
        let reports_request = match &circular {
            Some(_)
                if request.options.circular_deps_report
                    != Some(crate::cli::CircularDepsReport::Json) =>
            {
                forced = circular_display_request(request);
                &forced
            }
            _ => request,
        };
        let notice = resolution
            .0
            .conflict_graph
            .as_ref()
            .map(|graph| {
                crate::session_slot_conflict::render_slot_collision_notice(
                    self,
                    reports_request,
                    &self.resolve_params(request),
                    graph,
                )
            })
            .unwrap_or_default();
        let Some((shown, circular_stderr)) = circular else {
            let (stdout, stderr, failed) =
                self.pretend_report_streams(request, started, resolution, None);
            return (stdout, format!("{notice}{stderr}"), failed);
        };
        if resolution.1.is_empty() {
            return self.circular_deps_streams(
                request,
                reports_request,
                started,
                &resolution.0,
                (&shown, &circular_stderr),
                &notice,
            );
        }
        let (stdout, stderr, failed) =
            self.pretend_report_streams(request, started, resolution, Some(&shown));
        (stdout, format!("{circular_stderr}{notice}{stderr}"), failed)
    }

    /// `display_problems` for a run `_serialize_tasks` stopped on a cycle
    /// (depgraph.py:11260-11433): `_show_circular_deps` first, then the slot
    /// conflict `notice`, the missed updates when no conflict is left
    /// unresolved, the ABI rebuild info, the ignored binaries, the changed
    /// deps report, the missing arguments and the masked installed
    /// packages. Nothing cached the merge list, so no other list is shown.
    fn circular_deps_streams(
        &self,
        request: &EmergeRequest,
        reports_request: &EmergeRequest,
        started: std::time::Instant,
        resolved: &SessionResolveOutcome,
        (shown, circular_stderr): (&str, &str),
        notice: &str,
    ) -> (String, String, bool) {
        let stats = ResolutionStats {
            elapsed: started.elapsed(),
            backtracked: resolved.backtracked,
            resume: false,
        };
        // The preamble was written before display_problems, with the
        // options as given; the reports after the cycle read the options
        // `_show_circular_deps` changed (`reports_request`).
        let request_as_given = request;
        let request = reports_request;
        let mut stdout = resolution_preamble(request_as_given, stats);
        stdout.push_str(shown);
        let mut stderr = format!("{circular_stderr}{notice}");
        if resolved.conflict_graph.is_none() {
            render_missed_updates(
                &mut stderr,
                request,
                self,
                &self.resolve_params(request),
                &resolved.missed_updates,
            );
        }
        render_abi_rebuild_info(
            &mut stdout,
            request,
            self,
            &resolved.outcome.forced_rebuilds,
            &resolved.plan,
        );
        render_ignored_binaries(
            &mut stderr,
            request,
            self,
            &resolved.ignored_binaries,
            &resolved.plan,
        );
        stdout.push_str(&self.changed_deps_report(request));
        render_argument_problems(&mut stderr, request, &resolved.argument_problems);
        render_masked_installed(&mut stderr, self, &resolved.masked_installed);
        // `_unsatisfied_deps_for_display` (depgraph.py:11435-11436).
        if !resolved.unsatisfied_for_display.is_empty() {
            let params = self.resolve_params(request);
            let arguments = AtomArguments::new(self, request);
            for (target, chain) in &resolved.unsatisfied_for_display {
                render_unsatisfied_target(
                    &mut stderr,
                    request,
                    self,
                    &params,
                    &arguments,
                    target,
                    Some(chain),
                );
            }
        }
        (stdout, stderr, true)
    }

    /// [`Self::pretend_streams_planned`] after the slot conflict notice.
    /// `circular_shown` is what `_show_circular_deps` displayed on stdout.
    fn pretend_report_streams(
        &self,
        request: &EmergeRequest,
        started: std::time::Instant,
        (resolved, use_changes, use_overrides): (
            SessionResolveOutcome,
            Vec<NeededUseChange>,
            crate::depgraph::UseChanges,
        ),
        circular_shown: Option<&str>,
    ) -> (String, String, bool) {
        if let Some(ResolveFailure::AmbiguousPackageName { arg, cps }) = &resolved.outcome.error {
            let (stdout, stderr) = self.ambiguous_package_name_streams(request, arg, cps);
            return (stdout, stderr, true);
        }
        if !use_changes.is_empty() {
            let stats = ResolutionStats {
                elapsed: started.elapsed(),
                backtracked: resolved.backtracked,
                resume: false,
            };
            // display_problems shows the updates the run's backtracking
            // skipped (_show_missed_update) before the autounmask changes.
            let mut stderr = String::new();
            render_missed_updates(
                &mut stderr,
                request,
                self,
                &self.resolve_params(request),
                &resolved.missed_updates,
            );
            let params = self
                .resolve_params(request)
                .with_use_overrides(&use_overrides);
            let (stdout, problems) = render_use_change_streams(
                request,
                &resolved,
                self,
                &params,
                &use_changes,
                stats,
                circular_shown,
            );
            stderr.push_str(&problems);
            return (stdout, stderr, resolved.outcome.error.is_some());
        }
        let stats = ResolutionStats {
            elapsed: started.elapsed(),
            backtracked: resolved.backtracked,
            resume: false,
        };
        // Backtracking for a missing dependency only makes later runs worse,
        // so Portage displays the problems of its first run, traced here.
        let unsatisfied = resolved.unsatisfied_chain.as_ref();
        // actions.py `action_build`: --pretend shows the merge list only
        // without --fetchonly/--fetch-all-uri; with them a successful graph
        // goes to the Scheduler, which only lists the distfiles to fetch.
        let options = &request.options;
        if resolved.outcome.error.is_none()
            && options.pretend
            && (options.fetchonly || options.fetch_all_uri)
        {
            // display_problems still runs. A skipped update report starts
            // with _show_merge_list (depgraph.py:1606-1610, 1665-1669), which
            // displays the serialized merge list nothing displayed yet
            // (:10644-10650).
            let (stderr, missed_shown, autounmask_stdout) =
                self.resolved_display_problems(request, &resolved);
            let stdout = if missed_shown {
                render_plan_streams(
                    request,
                    &resolved.outcome,
                    self,
                    &resolved.argument_problems,
                    Some(&resolved.plan),
                    stats,
                    None,
                    None,
                    Some(&resolved.display_graph),
                )
                .0
            } else {
                resolution_preamble(request, stats)
            };
            return (stdout + &autounmask_stdout, stderr, false);
        }
        // display_problems: _show_unsatisfied_blockers shows the merge list
        // `_serialize_tasks` cached before it raised, then the blocker
        // report (depgraph.py:11277-11281), the ABI rebuild info
        // (:11288-11290), then the missing set arguments and the masked
        // installed packages (:11332-11346, :11414-11433). A run left with
        // slot conflicts raised on its unsolvable blockers first (:10434-
        // 10445); _show_slot_collision_notice (:11274-11276) already
        // displayed that merge list, which _show_merge_list does not repeat
        // (:10644-10650).
        if let (
            Some(ResolveFailure::Blocked { .. } | ResolveFailure::SlotConflict),
            Some(blocked),
        ) = (&resolved.outcome.error, &resolved.blocked)
        {
            let mut stdout = render_blocked_merge_list(
                request,
                self,
                blocked,
                &resolved.outcome,
                stats,
                &self.resolve_params(request),
            );
            let mut stderr = render_unsatisfied_blockers(
                request,
                self,
                blocked,
                resolved.conflict_graph.as_ref(),
            );
            render_abi_rebuild_info(
                &mut stdout,
                request,
                self,
                &resolved.outcome.forced_rebuilds,
                &resolved.plan,
            );
            render_ignored_binaries(
                &mut stderr,
                request,
                self,
                &resolved.ignored_binaries,
                &resolved.plan,
            );
            render_argument_problems(&mut stderr, request, &resolved.argument_problems);
            render_masked_installed(&mut stderr, self, &resolved.masked_installed);
            stdout.push_str(&self.changed_deps_report(request));
            return (stdout, stderr, true);
        }
        // `_buildpkgonly_deps_unsatisfied` fails a run whose merge list was
        // serialized: display_problems shows it like a resolved one, then
        // its two lines (depgraph.py:11438-11447).
        let buildpkgonly_failed =
            resolved.outcome.error == Some(ResolveFailure::BuildpkgonlyDepsUnsatisfied);
        let success = resolved.outcome.error.is_none() || buildpkgonly_failed;
        let no_problems = crate::session_targets::ArgumentProblems::default();
        let mut shown = resolved.outcome.clone();
        if buildpkgonly_failed {
            shown.error = None;
        }
        let (mut stdout, mut stderr) = render_plan_streams(
            request,
            &shown,
            self,
            // A successful run's display_problems is written below, the
            // argument problems at their own place in it.
            if success {
                &no_problems
            } else {
                &resolved.argument_problems
            },
            Some(&resolved.plan),
            stats,
            unsatisfied,
            None,
            Some(&resolved.display_graph),
        );
        if success {
            let (problems, _, autounmask_stdout) =
                self.resolved_display_problems(request, &resolved);
            stderr.push_str(&problems);
            stdout.push_str(&autounmask_stdout);
            if buildpkgonly_failed {
                stderr.push_str(
                    "\n!!! --buildpkgonly requires all dependencies to be merged.\n\
                     !!! Cannot merge requested packages. Merge deps and try again.\n\n",
                );
            }
        } else if resolved.outcome.error == Some(ResolveFailure::SlotConflict) {
            // display_problems after _show_slot_collision_notice: the
            // `_masked_installed` report (depgraph.py:11414-11433).
            render_masked_installed(&mut stderr, self, &resolved.masked_installed);
        } else {
            // The relaxed run that needs_config_change stopped: its
            // _display_autounmask (:11296) comes before the missing
            // arguments render_plan_streams wrote (:11332-11346).
            let shown = self.display_unmask_changes(request, &resolved);
            stderr.insert_str(0, &shown.stderr);
            stdout.push_str(&shown.stdout);
        }
        render_abi_rebuild_info(
            &mut stdout,
            request,
            self,
            &resolved.outcome.forced_rebuilds,
            &resolved.plan,
        );
        stdout.push_str(&self.changed_deps_report(request));
        (stdout, stderr, resolved.outcome.error.is_some())
    }

    /// `_display_autounmask` (display_problems, depgraph.py:11296) for the
    /// keyword, package.mask and license changes of a run that has no USE
    /// change; empty when no package of the graph needs one.
    fn display_unmask_changes(
        &self,
        request: &EmergeRequest,
        resolved: &SessionResolveOutcome,
    ) -> DisplayedAutounmask {
        if !resolved.outcome.needs_autounmask() {
            return DisplayedAutounmask::default();
        }
        let params = self.resolve_params(request);
        self.display_autounmask_messages(
            request,
            &autounmask_messages(request, self, &params, resolved, &[]),
            false,
        )
    }

    /// `_display_autounmask` (depgraph.py:10781-11247) for `messages`: the
    /// sections, the --ask question, the --autounmask-write writes and the
    /// messages after them. Under --autounmask-continue without --pretend,
    /// _resolve already made the call (`_display_autounmask(
    /// autounmask_continue=True)`, :5809-5818, see `continue_autounmask`),
    /// so display_problems' call returns at once (`_displayed_autounmask`,
    /// :10787-10790).
    fn display_autounmask_messages(
        &self,
        request: &EmergeRequest,
        messages: &AutounmaskMessages,
        autounmask_continue: bool,
    ) -> DisplayedAutounmask {
        if request.options.autounmask_displayed {
            return DisplayedAutounmask::default();
        }
        let enter_invalid = request.options.ask_enter_invalid;
        crate::session_autounmask_write::display_autounmask(
            &self.autounmask_write_settings(request, autounmask_continue),
            messages,
            &mut |prompt, shown| {
                // The question comes after what was displayed so far.
                eprint!("{shown}");
                shown.clear();
                user_query(prompt, enter_invalid).unwrap_or(false)
            },
        )
    }

    /// What `_display_autounmask` reads from myopts and the root's settings
    /// (depgraph.py:10792-10803, 11134-11143).
    fn autounmask_write_settings(
        &self,
        request: &EmergeRequest,
        autounmask_continue: bool,
    ) -> AutounmaskWriteSettings {
        let options = &request.options;
        // run_action drops --ask under --pretend (actions.py:4188-4190).
        let ask = options.ask.is_yes() && !options.pretend;
        AutounmaskWriteSettings {
            autounmask_write: crate::session_autounmask_write::autounmask_write(
                options.autounmask_write,
                ask,
                autounmask_continue,
            ),
            autounmask_continue,
            pretend: options.pretend,
            quiet: options.quiet.is_yes(),
            ask,
            config_root: self.config_root.clone(),
            eroot: self.eroot.clone(),
            config_protect: self.configured_tokens("CONFIG_PROTECT"),
            config_protect_mask: self.configured_tokens("CONFIG_PROTECT_MASK"),
            case_insensitive: self
                .configured_tokens("FEATURES")
                .iter()
                .any(|feature| feature == "case-insensitive-fs"),
            writes_allowed: self.config_root != Path::new("/")
                || std::env::var_os("DIVERGE_ALLOW_ROOT").is_some(),
        }
    }

    /// `depgraph._display_problems` for a run that resolved, in its order:
    /// the updates backtracking skipped (_show_missed_update), the missing
    /// set arguments (_missing_args), the masked installed packages
    /// (_masked_installed), then _unsatisfied_deps_for_display's set
    /// members. The failure sections a resolved run cannot have (circular
    /// deps, slot conflicts, unsatisfied blockers and deps) are rendered on
    /// the failure paths. Also says whether a skipped-update report was
    /// written, and returns what _display_autounmask wrote to stdout.
    fn resolved_display_problems(
        &self,
        request: &EmergeRequest,
        resolved: &SessionResolveOutcome,
    ) -> (String, bool, String) {
        let params = self.resolve_params(request);
        let mut stderr = String::new();
        render_missed_updates(
            &mut stderr,
            request,
            self,
            &params,
            &resolved.missed_updates,
        );
        let missed_shown = !stderr.is_empty();
        render_ignored_binaries(
            &mut stderr,
            request,
            self,
            &resolved.ignored_binaries,
            &resolved.plan,
        );
        let autounmask = self.display_unmask_changes(request, resolved);
        stderr.push_str(&autounmask.stderr);
        render_argument_problems(&mut stderr, request, &resolved.argument_problems);
        render_masked_installed(&mut stderr, self, &resolved.masked_installed);
        render_unsatisfied_set_members(
            &mut stderr,
            request,
            self,
            &params,
            &resolved.unsatisfied_set_members,
        );
        (stderr, missed_shown, autounmask.stdout)
    }

    /// Portage's autounmask USE path: when an atom with USE dependencies
    /// matches a visible ebuild only after changing its USE,
    /// `_select_pkg_highest_available_imp` selects it anyway and records the
    /// change in `_needed_use_config_changes`; the graph then continues with
    /// the changed USE. Returns the recorded changes, in order, and the
    /// accumulated overrides; `resolved` becomes the resolution with them.
    fn autounmask_use_changes(
        &self,
        request: &EmergeRequest,
        resolved: &mut SessionResolveOutcome,
        cache: &ResolutionCache,
    ) -> (Vec<NeededUseChange>, crate::depgraph::UseChanges) {
        let mut needed: Vec<NeededUseChange> = Vec::new();
        let mut overrides = crate::depgraph::UseChanges::new();
        let mut late: BTreeMap<String, crate::depgraph::LateUseChange> = BTreeMap::new();
        let autounmask = autounmask_params(&request.options);
        if !autounmask.autounmask || autounmask.keep_use {
            return (needed, overrides);
        }
        // The USE reruns continue the run that recorded the change, so they
        // keep the runtime_pkg_mask that run was resolved with.
        let masks = resolved.runtime_masks.clone();
        let runtime_masks: Vec<RuntimeMask> = masks.iter().map(|mask| mask.mask.clone()).collect();
        // Each USE rerun below stands for the needed_use_config_changes
        // restart: `_backtrack_depgraph` feeds the run that recorded the
        // change back (`elif mydepgraph.need_restart(): backtracked += 1;
        // backtracker.feedback(...)`, depgraph.py:12414-12416), and
        // `_feedback_config` deep-copies the current node
        // (`copy.deepcopy(self._current_node)`, backtracking.py:213) before
        // adding the change (:232-234). The current node is the one the
        // resolver's own `_feedback_config` restarts reached (e.g. the
        // slot_operator_replace_installed atoms of
        // `_slot_conflict_backtrack_abi`, :241-242), so the reruns start from
        // its parameters.
        let node = resolved.node_config();
        // The counter stays where the backtracker left it, those restarts
        // included (`backtracked += 1` for each); the rerun starts from their
        // parameters and takes none of them again.
        let steps = resolved.backtrack_steps + resolved.config_steps;
        // The resolver's databases are built once, and only when a run is
        // left with an unsatisfied atom: building them walks the whole tree.
        let mut dbs = None;
        for _ in 0..MAX_AUTOUNMASK_USE_ROUNDS {
            let Some(ResolveFailure::Unsatisfied(atom)) = resolved.outcome.error.as_ref() else {
                break;
            };
            let Ok(parsed) = Atom::parse_with_options(atom, SESSION_DEPENDENCY_ATOM_OPTIONS) else {
                break;
            };
            let (available, installed) =
                &**dbs.get_or_insert_with(|| self.masked_dbs(request, &runtime_masks, cache));
            let params = self
                .cached_resolve_params(request, cache)
                .0
                .with_use_overrides(&overrides);
            let resolver =
                Resolver::with_cache(available, installed, params, cache.resolver.clone());
            // An argument whose installed match Portage selects at every
            // autounmask level and then refuses stays unsatisfied: the USE
            // change is never applied (see refused_installed_argument_change).
            if resolved.missing_chain.parents.is_empty()
                && resolver
                    .refused_installed_argument_change(&parsed)
                    .is_some()
            {
                break;
            }
            let Some((cpv, changes)) = resolver.use_change_candidate(&parsed) else {
                break;
            };
            let entry = overrides.entry(cpv.clone()).or_default();
            if changes
                .iter()
                .all(|(flag, enabled)| entry.get(flag) == Some(enabled))
            {
                break;
            }
            // The failed run is the one that records the change; when its
            // graph already held the package, the pairs that selected it and
            // the dependencies it added keep the USE it had (LateUseChange).
            if !late.contains_key(&cpv)
                && let Some(package) = resolved
                    .graph_packages
                    .iter()
                    .find(|package| package.cpv == cpv)
            {
                late.insert(
                    cpv.clone(),
                    crate::depgraph::LateUseChange {
                        previous: entry.clone(),
                        parent_atoms: package.parent_atoms.clone(),
                        deps_added: package.deps_added,
                        restart_at: resolved
                            .use_change_restart_at
                            .as_ref()
                            .filter(|(changed, _, _)| *changed == cpv)
                            .map(|(_, parent, atom)| (parent.clone(), atom.clone())),
                    },
                );
            }
            entry.extend(changes.clone());
            // The entry is the ebuild Package the change was recorded for.
            let package = crate::depgraph::ebuild_identity(available, &cpv);
            if let Some(existing) = needed.iter_mut().find(|change| change.package == package) {
                existing.changes.extend(changes);
            } else {
                needed.push(NeededUseChange {
                    package,
                    changes,
                    chain: resolved.missing_chain.clone(),
                });
            }
            let mut carried = std::mem::take(&mut resolved.use_changes_recorded);
            // The rerun continues the run that recorded the change, so the
            // `_need_restart` that run's `_pkg_use_enabled` set stays set.
            let restart = resolved.use_change_restart;
            *resolved = self.resolve_with_late_use_changes(
                request,
                &runtime_masks,
                &node,
                &overrides,
                &late,
                true,
                cache,
            );
            self.finish_backtracked_run(request, resolved, &masks, steps);
            crate::depgraph::merge_use_changes(&mut carried, &resolved.use_changes_recorded);
            resolved.use_changes_recorded = carried;
            resolved.use_change_restart |= restart;
        }
        // backtrack_depgraph (depgraph.py:12441-12459): `if not success and
        // mydepgraph.autounmask_breakage_detected()`, i.e. an unsatisfied
        // dependency fails only because of a USE change autounmask recorded,
        // `myparams["autounmask"] = False` and one more depgraph runs with
        // `allow_backtracking=False` and no `backtrack_parameters`
        // (depgraph.py:12449-12458), i.e. default parameters, not the node
        // the USE reruns above started from; its result (no autounmask
        // changes) is the one returned, with the backtrack count reached so
        // far.
        if !overrides.is_empty()
            && let Some(ResolveFailure::Unsatisfied(atom)) = resolved.outcome.error.as_ref()
            && let Ok(parsed) = Atom::parse_with_options(atom, SESSION_DEPENDENCY_ATOM_OPTIONS)
        {
            let (available, installed) =
                &**dbs.get_or_insert_with(|| self.masked_dbs(request, &runtime_masks, cache));
            let (params, policy_error) = self.cached_resolve_params(request, cache);
            if Resolver::with_cache(
                available,
                installed,
                params.clone().with_use_overrides(&overrides),
                cache.resolver.clone(),
            )
            .autounmask_broke_use_dep(&parsed)
            {
                let backtracked = resolved.backtracked;
                *resolved = self.resolve_with_use_overrides(
                    request,
                    &[],
                    &NodeConfig::default(),
                    &BTreeMap::new(),
                    false,
                    &cache.without_autounmask(params, policy_error),
                );
                resolved.backtracked = backtracked;
                resolved.backtrack_steps = backtracked;
                return (Vec::new(), crate::depgraph::UseChanges::new());
            }
        }
        // _resolve fails on `_have_autounmask_changes()` (depgraph.py:5806-5819)
        // only when a changed ebuild is itself a node of the digraph
        // (:11897-11900).
        if resolved.outcome.error.is_none()
            && let Some(dbs) = &dbs
            && crate::depgraph::use_changes_in_digraph(
                needed.iter().map(|change| &change.package),
                &crate::depgraph::digraph_ebuilds(&dbs.0, &resolved.plan),
            )
        {
            resolved.outcome.error = Some(ResolveFailure::AutounmaskUseRequired);
        }
        (needed, overrides)
    }

    /// Installs an already-built package image into this session's `eroot`:
    /// merges `image` into the root under CONFIG_PROTECT, records the package in
    /// the VDB (CONTENTS + metadata), and adds `cpv`'s cp to the world file
    /// unless `oneshot`. Returns the merged file list.
    ///
    /// Safety: every write goes under `self.eroot` (tests pass a tempdir). This
    /// is the building block the merge action composes per package.
    pub fn install_image(
        &self,
        cpv: &str,
        image: &Path,
        oneshot: bool,
    ) -> Result<crate::executor::MergeResult, SessionError> {
        self.install_image_with_options(cpv, image, oneshot, false, None, None, None)
    }

    /// `inforoot` is the build-info directory of the build or the binary
    /// package: dblink.treewalk records the package from it
    /// ([`crate::vardb::record_install_from_build_info`]). Without one (an
    /// image no build produced), the vdb entry comes from the ebuild's
    /// metadata, with `built_use`, the USE the image was built with.
    fn install_image_with_options(
        &self,
        cpv: &str,
        image: &Path,
        oneshot: bool,
        noconfmem: bool,
        built_use: Option<&[String]>,
        inforoot: Option<&Path>,
        mut removal_phases: Option<(
            &mut dyn crate::executor::PhaseSpawner,
            &mut String,
            &mut Vec<ElogEntry>,
        )>,
    ) -> Result<crate::executor::MergeResult, SessionError> {
        if !self.mutation_allowed() {
            return Err(SessionError::Io(
                "refusing to merge into ROOT=/ (set DIVERGE_ALLOW_ROOT to override)".to_string(),
            ));
        }
        let _lock = self.package_transaction_lock()?;
        let fresh_installed = crate::vardb::load(crate::vardb::vdb_path(&self.eroot))
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
        let mut metadata = match inforoot {
            // dblink.treewalk reads the package from its build-info
            // (inforoot): the build's or the binary package's metadata.
            Some(inforoot) => crate::vardb::read_package_dir(inforoot),
            None => {
                let mut metadata = self.available.metadata(cpv).cloned().unwrap_or_default();
                if let Some(built_use) = built_use {
                    let mut enabled = built_use.to_vec();
                    enabled.sort();
                    metadata.use_enabled = enabled;
                }
                self.add_image_soname_metadata(image, &mut metadata)?;
                self.realize_slot_operator_dependencies(cpv, &fresh_installed, &mut metadata)?;
                self.inject_libc_dependency(cpv, image, &fresh_installed, &mut metadata)?;
                metadata
            }
        };
        let built_needed = metadata.raw("NEEDED.ELF.2").map(str::to_string);
        let slot = metadata.slot.as_deref().unwrap_or("0");
        let vdb = crate::vardb::vdb_path(&self.eroot);
        let replaced = self.replaced_instances(cpv, &metadata, &fresh_installed)?;
        let replaced_cpvs: HashSet<&str> =
            replaced.iter().map(|(cpv, _, _)| cpv.as_str()).collect();
        let existing_owners: Vec<(String, Vec<String>)> = fresh_installed
            .iter()
            .filter(|(installed_cpv, _)| !replaced_cpvs.contains(*installed_cpv))
            .map(|(installed_cpv, _)| {
                (
                    installed_cpv.to_string(),
                    crate::vardb::read_contents_with_prefix(&vdb, &self.eprefix, installed_cpv)
                        .into_iter()
                        .map(|entry| entry.path().to_string())
                        .collect(),
                )
            })
            .collect();
        let outgoing: BTreeSet<String> = replaced
            .iter()
            .map(|(old_cpv, _, _)| old_cpv.clone())
            .collect();
        let mut preservation = if self.preserve_libs_enabled() && !outgoing.is_empty() {
            let registry = crate::preserved_libs::PreservedLibsRegistry::load(&self.eroot)
                .map_err(preserved_libs_error)?;
            let index = self.installed_dynlib_index(
                &fresh_installed,
                Some(&registry),
                &[(cpv, &metadata)],
                &[],
            )?;
            let owner = crate::preserved_libs::PreservedLibOwner::new(
                cpv,
                slot,
                next_install_counter(&fresh_installed)?,
            )
            .map_err(preserved_libs_error)?;
            let plan = registry
                .plan_preservation(&index, owner, &outgoing)
                .map_err(preserved_libs_error)?;
            Some((registry, plan))
        } else {
            None
        };
        let mut existing_registry = if self.preserve_libs_enabled() && outgoing.is_empty() {
            Some(
                crate::preserved_libs::PreservedLibsRegistry::load(&self.eroot)
                    .map_err(preserved_libs_error)?,
            )
        } else {
            None
        };
        let mut preserved_contents = Vec::new();
        if let Some((_, plan)) = &preservation {
            transfer_preserved_contents(&mut preserved_contents, &replaced, plan.retained_paths())?;
            retain_needed_metadata(&mut metadata, &replaced, plan.retained_paths())?;
        }
        let old_contents: Vec<_> = replaced
            .iter()
            .flat_map(|(_, _, contents)| contents.iter().cloned())
            .collect();
        let replaced_paths: Vec<&str> = old_contents
            .iter()
            .map(crate::executor::ContentEntry::path)
            .collect();
        let original_config_memory = crate::vardb::read_config_memory(&vdb)
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
        let protect = self.config_protect();
        let features = self.configured_tokens("FEATURES");
        let mut transaction = crate::executor::MergeTransaction::new(image, &self.eroot, &protect)
            .with_installed_contents(&old_contents)
            .with_replaced_paths(&replaced_paths)
            .with_config_memory(&original_config_memory)
            .with_collision_protect(
                features
                    .iter()
                    .any(|feature| feature == "collision-protect"),
            );
        if features
            .iter()
            .any(|feature| feature == "config-protect-if-modified")
        {
            transaction = transaction.with_config_protect_if_modified(&old_contents);
        }
        if features.iter().any(|feature| feature == "xattr") {
            transaction = transaction.with_xattrs(
                self.configured_value("PORTAGE_XATTR_EXCLUDE")
                    .into_iter()
                    .flat_map(str::split_whitespace),
            );
        }
        transaction =
            transaction.with_fix_lafiles(features.iter().any(|feature| feature == "fixlafiles"));
        for (owner, paths) in &existing_owners {
            let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
            transaction = transaction.with_existing_owner(owner, &paths);
        }
        transaction = transaction.with_protect_owned(self.protect_owned_enabled());
        if noconfmem {
            transaction = transaction.without_config_memory();
        }
        let mut pending = transaction
            .run_pending()
            .map_err(|e| SessionError::Io(e.to_string()))?;

        let mut recorded: HashSet<String> = pending
            .result()
            .contents
            .iter()
            .map(|entry| entry.path().to_string())
            .collect();
        for entry in preserved_contents {
            if recorded.insert(entry.path().to_string()) {
                pending.result_mut().contents.push(entry);
            }
        }

        if let Err(error) = crate::vardb::write_config_memory(&vdb, &pending.result().config_memory)
        {
            let rollback = pending.rollback().err().map(|error| error.to_string());
            return Err(merge_recording_failure(
                SessionError::Vardb(error.to_string()),
                None,
                rollback,
            ));
        }

        // dblink.unmerge of each replaced instance runs its pkg_prerm and
        // pkg_postrm from its own vdb entry, which the new entry may
        // replace (the same cpv): stage them first.
        let mut lifecycles = BTreeMap::new();
        if removal_phases.is_some() {
            for (old_cpv, old_metadata, _) in &replaced {
                if let Some(lifecycle) = self.installed_lifecycle_of(old_cpv, old_metadata)? {
                    lifecycles.insert(old_cpv.clone(), lifecycle);
                }
            }
        }
        let recorded = match inforoot {
            Some(inforoot) => {
                // The libraries preserve-libs keeps belong to the new entry.
                let needed = metadata
                    .raw("NEEDED.ELF.2")
                    .filter(|needed| Some(*needed) != built_needed.as_deref())
                    .map(|needed| format!("{needed}\n"));
                crate::vardb::record_install_from_build_info(
                    &vdb,
                    &self.eprefix,
                    cpv,
                    inforoot,
                    needed.as_deref(),
                    &pending.result().contents,
                )
            }
            None => crate::vardb::record_install_with_prefix(
                &vdb,
                &self.eprefix,
                cpv,
                &metadata,
                &pending.result().contents,
            ),
        };
        if let Err(error) = recorded {
            let memory_restore = crate::vardb::write_config_memory(&vdb, &original_config_memory)
                .err()
                .map(|error| error.to_string());
            let rollback = pending.rollback().err().map(|error| error.to_string());
            return Err(merge_recording_failure(
                SessionError::Vardb(error.to_string()),
                memory_restore,
                rollback,
            ));
        }
        let result = pending.commit();

        let new_paths: HashSet<&str> = result.contents.iter().map(|entry| entry.path()).collect();
        let protected_originals: HashSet<String> = result
            .contents
            .iter()
            .filter_map(protected_original_path)
            .collect();
        let remaining_owned_paths: Vec<&str> = existing_owners
            .iter()
            .flat_map(|(_, paths)| paths.iter().map(String::as_str))
            .collect();
        // treewalk unmerges each other instance in the slot with
        // REPLACED_BY_VERSION set (vartree.py:5123-5143): pkg_prerm, its
        // files, pkg_postrm (dblink.unmerge, :2622-2665), from the staged
        // entry. A failed phase does not stop the removal or the merge
        // (failures += 1 only).
        let replaced_by_version = crate::version::split_cpv(cpv).1.unwrap_or_default();
        let others_in_slot: Vec<&str> = result
            .contents
            .iter()
            .map(crate::executor::ContentEntry::path)
            .collect();
        for (old_cpv, _, old_contents) in &replaced {
            let lifecycle = lifecycles.get(old_cpv);
            // dblink's own messages for this instance; with the scheduler
            // _elog also writes them to the merge output (vartree.py:4213-4227).
            let mut python_messages: Vec<PhaseElogLine> = Vec::new();
            let mut removal_phase = |phase: crate::executor::Phase| -> Option<i32> {
                let (Some((spawner, console, _)), Some(lifecycle)) =
                    (removal_phases.as_mut(), lifecycle)
                else {
                    return None;
                };
                let run = match phase {
                    crate::executor::Phase::PkgPrerm => lifecycle.run_prerm,
                    _ => lifecycle.run_postrm,
                };
                if !run {
                    return Some(0);
                }
                let mut environment = lifecycle.context.environment(phase);
                environment.insert(
                    "REPLACED_BY_VERSION".to_string(),
                    replaced_by_version.clone(),
                );
                let outcome = spawner.run_phase(phase, &environment);
                console.push_str(&phase_console(&lifecycle.context, &[phase]));
                if outcome.success {
                    return Some(0);
                }
                // `showMessage(_("!!! FAILED prerm: %s\n") % retval, ...)`
                // (vartree.py:2631-2636, 2654-2659). An EbuildPhase that
                // never ran to an exit has returncode 1.
                let retval = outcome.exit_code.unwrap_or(1);
                console.push_str(&format!(
                    "!!! FAILED {}: {retval}\n",
                    phase.func_name().trim_start_matches("pkg_")
                ));
                Some(retval)
            };
            removal_phase(crate::executor::Phase::PkgPrerm);
            let stale: Vec<_> = old_contents
                .iter()
                .filter(|entry| {
                    !new_paths.contains(entry.path()) && !protected_originals.contains(entry.path())
                })
                .cloned()
                .collect();
            let orphaned_symlinks = crate::executor::unmerge::orphaned_dir_symlinks(
                &self.eroot,
                old_contents,
                &result.contents,
            )
            .map_err(|err| SessionError::Io(err.to_string()))?;
            let unmerged = crate::executor::unmerge::unmerge_replaced(
                &self.eroot,
                &stale,
                &remaining_owned_paths,
                &others_in_slot,
                &orphaned_symlinks,
            )
            .map_err(|err| SessionError::Io(err.to_string()))?;
            python_messages.extend(unmerged.elog.into_iter().map(|line| ("postrm", line)));
            // retval is the postrm's when it runs (`retval = phase.wait()`,
            // :2652), and the finally block reports only that one with
            // _eerror(ebuild_phase, ...) (:2667-2715).
            let postrm = removal_phase(crate::executor::Phase::PkgPostrm);
            if let Some(retval) = postrm.filter(|retval| *retval != 0) {
                python_messages.extend(
                    removal_failure_lines(old_cpv, retval, &vdb.join(old_cpv))
                        .into_iter()
                        .map(|line| ("postrm", ("ERROR", line))),
                );
            }
            if let Some((_, console, elog)) = removal_phases.as_mut() {
                for (_, (_, line)) in &python_messages {
                    console.push_str(&format!(" * {line}\n"));
                }
                // MergeProcess._unregister: elog_process(key, settings,
                // phasefilter=("prerm", "postrm")) for each key the
                // unmerge logged (_MergeProcess.py:318-323).
                let environment = lifecycle.map(|lifecycle| {
                    lifecycle
                        .context
                        .environment(crate::executor::Phase::PkgPostrm)
                });
                let messages = self.collected_elog(environment.as_ref(), &python_messages);
                if !messages.is_empty() {
                    elog.push(ElogEntry {
                        cpv: old_cpv.clone(),
                        log_file: None,
                        messages,
                    });
                }
            }
            if old_cpv != cpv {
                crate::vardb::remove_install(&vdb, old_cpv)
                    .map_err(|err| SessionError::Vardb(err.to_string()))?;
            }
        }

        if let Some((registry, plan)) = &mut preservation {
            for (old_cpv, old_metadata, _) in &replaced {
                registry.unregister(&preserved_owner(old_cpv, old_metadata)?);
            }
            let applied = registry
                .apply(std::mem::take(plan))
                .map_err(preserved_libs_error)?;
            self.remove_pruned_contents(&applied)?;
            self.prune_preserved_libs(registry, &outgoing, &[])?;
        } else if let Some(registry) = &mut existing_registry {
            self.prune_preserved_libs(registry, &BTreeSet::new(), &[])?;
        }

        if !oneshot {
            self.add_to_world(cpv)?;
        }
        Ok(result)
    }

    /// The installed instances a merge of `cpv` replaces, with their
    /// CONTENTS: the ones in its slot (treewalk's `others_in_slot`) and the
    /// installed packages it blocks, which is _collision_protect's
    /// `mypkglist` (`others_in_slot + blockers`, vartree.py:4713-4721).
    fn replaced_instances(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
        fresh_installed: &PackageDb,
    ) -> Result<Vec<ReplacedInstance>, SessionError> {
        let cp = crate::version::split_cpv(cpv).0;
        let slot = metadata.slot.as_deref().unwrap_or("0");
        let vdb = crate::vardb::vdb_path(&self.eroot);
        let blocked = self.installed_blockers(cpv, metadata, fresh_installed)?;
        Ok(fresh_installed
            .iter()
            .filter(|(installed_cpv, installed)| {
                (crate::version::split_cpv(installed_cpv).0 == cp
                    && installed.slot.as_deref().unwrap_or("0") == slot)
                    || blocked.contains(*installed_cpv)
            })
            .map(|(installed_cpv, installed)| {
                (
                    installed_cpv.to_string(),
                    installed.clone(),
                    crate::vardb::read_contents_with_prefix(&vdb, &self.eprefix, installed_cpv),
                )
            })
            .collect())
    }

    /// FEATURES=protect-owned as the merge reads it.
    fn protect_owned_enabled(&self) -> bool {
        self.configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "protect-owned")
            || !self.has_configured_value("FEATURES")
    }

    /// `portage.util.noiselimit` after run_action: -1 under --quiet
    /// (_emerge/actions.py:4178-4180), back to 0 with PORTAGE_DEBUG=1
    /// (:4200-4203).
    fn noise_limit(&self, options: &EmergeOptions) -> NoiseLimit {
        NoiseLimit::from_quiet(
            options.quiet.is_yes() && self.configured_value("PORTAGE_DEBUG") != Some("1"),
        )
    }

    /// `settings["PORTAGE_QUIET"] == "1"`: make.conf's, or the one
    /// adjust_config sets for --quiet (_emerge/actions.py:3053-3055).
    fn portage_quiet(&self, options: &EmergeOptions) -> bool {
        options.quiet.is_yes() || self.configured_value("PORTAGE_QUIET") == Some("1")
    }

    /// dblink.treewalk's file collision check (vartree.py:4704-4944) for the
    /// image `image` (`${D}`) of `cpv` built with `built_use`: the
    /// collisions _collision_protect finds against ROOT, and what treewalk
    /// does about them. It runs before pkg_preinst (:4983), on the root as
    /// the merge will find it.
    fn file_collision_outcome(
        &self,
        cpv: &str,
        image: &Path,
        built_use: &[String],
        portage_quiet: bool,
    ) -> Result<crate::executor::collision::CollisionOutcome, SessionError> {
        use crate::executor::collision::{
            CollisionFeatures,
            CollisionScanSettings,
            InstalledContents,
            collision_outcome,
            contents_full_path,
            image_file_lists,
            preserved_inodes,
            scan_collisions,
        };
        let io_error =
            |error: std::io::Error| SessionError::Io(format!("{}: {error}", image.display()));
        let mut metadata = self.available.metadata(cpv).cloned().unwrap_or_default();
        let mut enabled = built_use.to_vec();
        enabled.sort();
        metadata.use_enabled = enabled;
        let fresh_installed = crate::vardb::load(crate::vardb::vdb_path(&self.eroot))
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
        let replaced = self.replaced_instances(cpv, &metadata, &fresh_installed)?;
        let contents_of = |contents: &[crate::executor::ContentEntry]| {
            InstalledContents::new(
                contents
                    .iter()
                    .map(|entry| contents_full_path(&self.eroot, entry.path())),
            )
        };
        let mypkglist: Vec<InstalledContents> = replaced
            .iter()
            .map(|(_, _, contents)| contents_of(contents))
            .collect();
        let protect = self.config_protect();
        let eroot = self
            .eroot
            .to_string_lossy()
            .trim_end_matches('/')
            .to_string();
        // isowned: ver.isowner(f) for ver in mypkglist, then
        // self.isprotected(full_path) (vartree.py:4078-4085); ConfigProtect
        // holds its paths under EROOT.
        let owned = |full_path: &str| {
            mypkglist.iter().any(|contents| contents.owns(full_path))
                || full_path
                    .strip_prefix(&eroot)
                    .filter(|rel| rel.starts_with('/'))
                    .is_some_and(|rel| protect.is_protected(rel))
        };
        // vartree.py:3953-3966: no registry without preserve-libs.
        let preserved = if self.preserve_libs_enabled() {
            let registry = crate::preserved_libs::PreservedLibsRegistry::load(&self.eroot)
                .map_err(preserved_libs_error)?;
            let paths = registry.preserved_paths();
            preserved_inodes(
                &self.target_root(),
                paths
                    .iter()
                    .map(crate::preserved_libs::PreservedLibPath::as_str),
            )
        } else {
            HashSet::new()
        };
        // shlex.split(COLLISION_IGNORE) (vartree.py:3936)
        let ignore_value = self
            .configured_value("COLLISION_IGNORE")
            .unwrap_or_default();
        let collision_ignore = shell_words::split(ignore_value).unwrap_or_else(|_| {
            ignore_value
                .split_whitespace()
                .map(str::to_string)
                .collect()
        });
        let destroot = self.target_root();
        let (file_list, symlink_list) = image_file_lists(image).map_err(io_error)?;
        let scan = scan_collisions(
            &CollisionScanSettings {
                srcroot: image,
                destroot: &destroot,
                eroot: &self.eroot,
                collision_ignore: &collision_ignore,
                preserved_inodes: &preserved,
            },
            &file_list,
            &symlink_list,
            &owned,
        )
        .map_err(io_error)?;
        let features = CollisionFeatures {
            collision_protect: self
                .configured_tokens("FEATURES")
                .iter()
                .any(|feature| feature == "collision-protect"),
            protect_owned: self.protect_owned_enabled(),
        };
        // The owners search (vartree.py:4872-4890): get_owners over the
        // first 20 collisions and every installed package.
        let owners_found = !scan.collisions.is_empty() && {
            let vdb = crate::vardb::vdb_path(&self.eroot);
            let destroot = destroot.to_string_lossy().trim_end_matches('/').to_string();
            let paths: Vec<String> = scan
                .collisions
                .iter()
                .take(20)
                .map(|f| format!("{destroot}{f}"))
                .collect();
            fresh_installed.iter().any(|(installed_cpv, _)| {
                let contents = contents_of(&crate::vardb::read_contents_with_prefix(
                    &vdb,
                    &self.eprefix,
                    installed_cpv,
                ));
                paths.iter().any(|path| contents.owns(path))
            })
        };
        Ok(collision_outcome(
            cpv,
            &scan,
            &destroot,
            features,
            portage_quiet,
            owners_found,
        ))
    }

    fn add_image_soname_metadata(
        &self,
        image: &Path,
        metadata: &mut crate::dbapi::PackageMetadata,
    ) -> Result<(), SessionError> {
        use crate::dynlibs::{NeededElfEntry, SonameDepsProcessor};

        let mut candidates = Vec::new();
        if let Some(parent) = image.parent() {
            candidates.push(parent.join("build-info/NEEDED.ELF.2"));
        }
        candidates.push(image.join("build-info/NEEDED.ELF.2"));
        candidates.push(image.join("NEEDED.ELF.2"));
        let Some(needed_path) = candidates.into_iter().find(|path| {
            std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
        }) else {
            return Ok(());
        };
        let build_info = needed_path.parent().unwrap_or(image);
        let provides_exclude =
            read_bounded_build_info(&build_info.join("PROVIDES_EXCLUDE"))?.unwrap_or_default();
        let requires_exclude =
            read_bounded_build_info(&build_info.join("REQUIRES_EXCLUDE"))?.unwrap_or_default();
        let mut processor = SonameDepsProcessor::new(&provides_exclude, &requires_exclude)
            .map_err(|error| SessionError::Io(format!("{}: {error}", needed_path.display())))?;
        let needed = read_bounded_build_info(&needed_path)?.unwrap_or_default();
        for line in needed.lines().filter(|line| !line.is_empty()) {
            let entry = NeededElfEntry::parse(line)
                .map_err(|error| SessionError::Io(format!("{}: {error}", needed_path.display())))?;
            processor
                .add(entry)
                .map_err(|error| SessionError::Io(format!("{}: {error}", needed_path.display())))?;
        }
        let sonames = processor.process();
        if needed.is_empty() {
            metadata.deps.remove("NEEDED.ELF.2");
        } else {
            metadata
                .deps
                .insert("NEEDED.ELF.2".to_string(), needed.trim_end().to_string());
        }
        match sonames.provides_metadata() {
            Some(value) => {
                metadata
                    .deps
                    .insert("PROVIDES".to_string(), value.trim_end().to_string());
            }
            None => {
                metadata.deps.remove("PROVIDES");
            }
        }
        match sonames.requires_metadata() {
            Some(value) => {
                metadata
                    .deps
                    .insert("REQUIRES".to_string(), value.trim_end().to_string());
            }
            None => {
                metadata.deps.remove("REQUIRES");
            }
        }
        Ok(())
    }

    fn dependency_use_flags(&self, metadata: &crate::dbapi::PackageMetadata) -> BTreeSet<String> {
        let mut enabled: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
        let declared: BTreeSet<&str> = metadata.iuse.iter().map(String::as_str).collect();
        enabled.extend(
            self.use_flags()
                .into_iter()
                .filter(|flag| declared.is_empty() || declared.contains(flag.as_str())),
        );
        enabled
    }

    fn installed_blockers(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
        installed: &PackageDb,
    ) -> Result<BTreeSet<String>, SessionError> {
        let use_flags = self.dependency_use_flags(metadata);
        let use_list: Vec<&str> = use_flags.iter().map(String::as_str).collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        let mut blocked = BTreeSet::new();
        for key in PACKAGE_DEPENDENCY_KEYS {
            let Some(value) = metadata.raw(key) else {
                continue;
            };
            let nodes = use_reduce(value, &options).map_err(|error| {
                SessionError::Config(format!("invalid {key} for {cpv}: {error}"))
            })?;
            collect_installed_blockers(&nodes, installed, &mut blocked);
        }
        Ok(blocked)
    }

    fn realize_slot_operator_dependencies(
        &self,
        cpv: &str,
        installed: &PackageDb,
        metadata: &mut crate::dbapi::PackageMetadata,
    ) -> Result<(), SessionError> {
        let use_flags = self.dependency_use_flags(metadata);
        let use_list: Vec<&str> = use_flags.iter().map(String::as_str).collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        for key in PACKAGE_DEPENDENCY_KEYS {
            let Some(value) = metadata.raw(key) else {
                continue;
            };
            let mut nodes = use_reduce(value, &options).map_err(|error| {
                SessionError::Config(format!("invalid {key} for {cpv}: {error}"))
            })?;
            realize_slot_operator_nodes(&mut nodes, installed);
            metadata
                .deps
                .insert((*key).to_string(), crate::dep::paren_enclose(&nodes));
        }
        Ok(())
    }

    fn installed_libc_providers(&self, installed: &PackageDb) -> Result<Vec<String>, SessionError> {
        let mut providers = BTreeSet::new();
        for (virtual_cpv, metadata) in installed
            .iter()
            .filter(|(cpv, _)| crate::version::split_cpv(cpv).0 == "virtual/libc")
        {
            let use_flags = self.dependency_use_flags(metadata);
            let use_list: Vec<&str> = use_flags.iter().map(String::as_str).collect();
            let options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            let Some(rdepend) = metadata.raw("RDEPEND") else {
                continue;
            };
            let nodes = use_reduce(rdepend, &options).map_err(|error| {
                SessionError::Vardb(format!("invalid RDEPEND for {virtual_cpv}: {error}"))
            })?;
            collect_installed_provider_matches(&nodes, installed, &mut providers);
        }
        Ok(providers.into_iter().collect())
    }

    fn inject_libc_dependency(
        &self,
        cpv: &str,
        image: &Path,
        installed: &PackageDb,
        metadata: &mut crate::dbapi::PackageMetadata,
    ) -> Result<(), SessionError> {
        let has_needed_metadata = metadata
            .raw("NEEDED.ELF.2")
            .is_some_and(|value| !value.trim().is_empty());
        if !has_needed_metadata && !image_contains_elf(image)? {
            return Ok(());
        }

        let mut rdepend = metadata
            .raw("RDEPEND")
            .unwrap_or_default()
            .trim()
            .to_string();
        for atom in crate::session_build_info::libc_dependencies(installed, cpv) {
            if !rdepend.split_whitespace().any(|existing| existing == atom) {
                if !rdepend.is_empty() {
                    rdepend.push(' ');
                }
                rdepend.push_str(&atom);
            }
        }
        if !rdepend.is_empty() {
            metadata.deps.insert("RDEPEND".to_string(), rdepend);
        }
        Ok(())
    }

    fn package_transaction_lock(
        &self,
    ) -> Result<crate::executor::locks::AdvisoryLock, SessionError> {
        crate::vardb::prepare_vdb_root(&self.eroot)
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
        // vartree's lock(): portage.locks.lockdir on the vdb, which locks
        // var/db/.pkg.portage_lockfile (lockfile's wantnewlockfile: "." +
        // basename + ".portage_lockfile" beside it) and removes it when done.
        crate::executor::locks::AdvisoryLock::acquire_removable(
            &self.eroot,
            Path::new("var/db/.pkg.portage_lockfile"),
        )
        .map_err(|error| SessionError::Io(format!("package transaction lock: {error}")))
    }

    pub(crate) fn preserve_libs_enabled(&self) -> bool {
        self.configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "preserve-libs")
    }

    pub(crate) fn installed_dynlib_index(
        &self,
        installed: &PackageDb,
        registry: Option<&crate::preserved_libs::PreservedLibsRegistry>,
        extra_packages: &[(&str, &crate::dbapi::PackageMetadata)],
        extra_entries: &[(String, crate::dynlibs::NeededElfEntry)],
    ) -> Result<crate::dynlibs::InstalledDynlibIndex, SessionError> {
        let mut default_paths = vec![
            "/lib".to_string(),
            "/lib64".to_string(),
            "/usr/lib".to_string(),
            "/usr/lib64".to_string(),
        ];
        if let Some(ldpath) = self.configured_value("LDPATH") {
            default_paths.extend(
                ldpath
                    .split(|character: char| character == ':' || character.is_whitespace())
                    .filter(|path| !path.is_empty())
                    .map(str::to_string),
            );
        }
        let mut index = crate::dynlibs::InstalledDynlibIndex::new(&default_paths);
        for (owner, metadata) in installed.iter() {
            add_needed_metadata(&mut index, owner, metadata)?;
        }
        if let Some(registry) = registry {
            self.add_scanned_preserved_libs(&mut index, registry)?;
        }
        for (owner, entry) in extra_entries {
            index
                .add(Some(owner), entry.clone())
                .map_err(|error| SessionError::Vardb(error.to_string()))?;
        }
        for (owner, metadata) in extra_packages {
            add_needed_metadata(&mut index, owner, metadata)?;
        }
        Ok(index)
    }

    fn add_scanned_preserved_libs(
        &self,
        index: &mut crate::dynlibs::InstalledDynlibIndex,
        registry: &crate::preserved_libs::PreservedLibsRegistry,
    ) -> Result<(), SessionError> {
        let scanelf = Path::new("/usr/bin/scanelf");
        if registry.is_empty() || !scanelf.is_file() {
            return Ok(());
        }
        let root = self
            .eroot
            .canonicalize()
            .map_err(|error| SessionError::Io(format!("{}: {error}", self.eroot.display())))?;
        let owners: BTreeMap<String, String> = registry
            .records()
            .flat_map(|record| {
                record
                    .paths()
                    .iter()
                    .map(move |path| (path.as_str().to_string(), record.owner().cpv().to_string()))
            })
            .collect();
        let physical: Vec<PathBuf> = owners
            .keys()
            .map(|path| root.join(path.trim_start_matches('/')))
            .collect();
        for paths in physical.chunks(256) {
            let mut command = std::process::Command::new(scanelf);
            command
                .arg("-BF")
                .arg("%a;%F;%S;%r;%n")
                .args(paths)
                .env_clear();
            let output = crate::runtime::block_on(crate::executor::spawn::output(command))
                .map_err(|error| SessionError::Io(format!("{}: {error}", scanelf.display())))?;
            if !output.status.success() {
                return Err(SessionError::Io(format!(
                    "{} exited with {}: {}",
                    scanelf.display(),
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            let stdout = String::from_utf8(output.stdout)
                .map_err(|error| SessionError::Io(format!("scanelf output: {error}")))?;
            for line in stdout.lines().filter(|line| !line.is_empty()) {
                let Ok(mut entry) = crate::dynlibs::NeededElfEntry::parse(line) else {
                    continue;
                };
                if let Some(arch) = entry.arch.strip_prefix("EM_") {
                    entry.arch = arch.to_string();
                }
                let Ok(relative) = Path::new(&entry.filename).strip_prefix(&root) else {
                    continue;
                };
                let Some(relative) = relative.to_str() else {
                    continue;
                };
                let virtual_path = format!("/{}", relative.trim_start_matches('/'));
                entry.filename = virtual_path.clone();
                index
                    .add(owners.get(&virtual_path).map(String::as_str), entry)
                    .map_err(|error| SessionError::Vardb(error.to_string()))?;
            }
        }
        Ok(())
    }

    fn prune_preserved_libs(
        &self,
        registry: &mut crate::preserved_libs::PreservedLibsRegistry,
        removed_owners: &BTreeSet<String>,
        extra_entries: &[(String, crate::dynlibs::NeededElfEntry)],
    ) -> Result<(), SessionError> {
        if registry.is_empty() {
            return Ok(());
        }
        let installed = crate::vardb::load(crate::vardb::vdb_path(&self.eroot))
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
        let index = self.installed_dynlib_index(&installed, Some(registry), &[], extra_entries)?;
        let plan = registry
            .plan_prune(&index, removed_owners)
            .map_err(preserved_libs_error)?;
        let applied = registry.apply(plan).map_err(preserved_libs_error)?;
        self.remove_pruned_contents(&applied)
    }

    fn remove_pruned_contents(
        &self,
        applied: &crate::preserved_libs::PreservedLibsApply,
    ) -> Result<(), SessionError> {
        let vdb = crate::vardb::vdb_path(&self.eroot);
        for (owner, paths) in applied.removed_paths() {
            let relative = paths
                .iter()
                .map(|path| path.as_str().trim_start_matches('/').to_string())
                .collect();
            crate::vardb::remove_from_contents_with_prefix(
                &vdb,
                &self.eprefix,
                owner.cpv(),
                &relative,
            )
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
        }
        Ok(())
    }

    /// Builds the CONFIG_PROTECT resolver from this session's variables
    /// (defaulting to `/etc` when unset, like Portage).
    fn config_protect(&self) -> crate::executor::ConfigProtect {
        let protect_var = self
            .variables
            .get("CONFIG_PROTECT")
            .cloned()
            .unwrap_or_else(|| "/etc".to_string());
        let mask_var = self
            .variables
            .get("CONFIG_PROTECT_MASK")
            .cloned()
            .unwrap_or_default();
        let protect: Vec<&str> = protect_var.split_whitespace().collect();
        let mask: Vec<&str> = mask_var.split_whitespace().collect();
        crate::executor::ConfigProtect::new(&protect, &mask)
    }

    /// The arguments action_deselect gets: action_uninstall's argument check
    /// (ambiguous names included) runs first and its abort is the error.
    /// A path argument needs the owner lookup (`iter_owners`), which is not
    /// ported, so it is reported as unsupported instead of matching nothing.
    fn deselect_arguments(&self, request: &EmergeRequest) -> Result<Vec<String>, String> {
        match self.uninstall_arguments(&request.raw_targets, false) {
            UninstallArguments::Atoms(arguments) => Ok(arguments),
            UninstallArguments::Abort(problem) => Err(problem),
            UninstallArguments::Unported => Err(
                "!!! diverge does not support path arguments for --deselect yet (owner lookup)\n"
                    .to_string(),
            ),
        }
    }

    /// The path to the world file (`<eroot>/var/lib/portage/world`).
    pub fn world_path(&self) -> PathBuf {
        self.eroot.join("var/lib/portage/world")
    }

    /// The selected-set favorites file (`<eroot>/var/lib/portage/world_sets`).
    pub fn world_sets_path(&self) -> PathBuf {
        self.eroot.join("var/lib/portage/world_sets")
    }

    /// Removes matching entries from the favorites files without unmerging the
    /// corresponding installed packages.
    fn deselect_action(&self, request: &EmergeRequest, arguments: &[String]) -> String {
        if !request.options.pretend && !self.mutation_allowed() {
            return "!!! refusing to modify world in ROOT=/ (set DIVERGE_ALLOW_ROOT to override)\n"
                .to_string();
        }

        let world_path = self.world_path();
        let mut world = crate::sets::WorldFile::parse(
            &std::fs::read_to_string(&world_path).unwrap_or_default(),
        );
        // action_deselect gets action_uninstall's valid_atoms after
        // dep_expand (`Session::deselect_arguments`).
        let targets = self.removal_argument_atoms(arguments);
        let mut output = String::new();
        let mut changed = false;
        for selected in world.atoms().to_vec() {
            let Ok(selected_atom) = Atom::parse_with_options(
                &selected,
                AtomParseOptions {
                    allow_wildcard: true,
                    allow_repo: true,
                },
            ) else {
                continue;
            };
            let matches = targets.iter().any(|target| {
                target.intersects(&selected_atom)
                    && !(target.slot.is_some() && selected_atom.slot.is_none())
                    && !(target.repo.is_some() && selected_atom.repo.is_none())
            });
            if matches {
                changed = true;
                let action = if request.options.pretend {
                    "Would remove"
                } else {
                    "Removing"
                };
                output.push_str(&format!(
                    ">>> {action} {selected} from \"world\" favorites file...\n"
                ));
                if !request.options.pretend {
                    world.remove(&selected);
                }
            }
        }

        let world_sets_path = self.world_sets_path();
        let mut world_sets = crate::sets::WorldFile::parse(
            &std::fs::read_to_string(&world_sets_path).unwrap_or_default(),
        );
        for set in &request.sets {
            let selected = format!("@{set}");
            if world_sets.atoms().contains(&selected) {
                changed = true;
                let action = if request.options.pretend {
                    "Would remove"
                } else {
                    "Removing"
                };
                output.push_str(&format!(
                    ">>> {action} {selected} from \"world_sets\" favorites file...\n"
                ));
                if !request.options.pretend {
                    world_sets.remove(&selected);
                }
            }
        }

        if !request.options.pretend && changed {
            if let Err(error) = write_selected_file(&world_path, &world.render()) {
                return format!("!!! {error}\n");
            }
            if let Err(error) = write_selected_file(&world_sets_path, &world_sets.render()) {
                return format!("!!! {error}\n");
            }
        }
        if !changed {
            output.push_str(">>> No matching atoms found in \"world\" favorites file...\n");
        }
        output
    }

    /// Adds a cpv's `category/package` to the world file (read-modify-write),
    /// creating it if absent. Returns whether it was newly added.
    /// Portage's elog for one package (`portage.elog.elog_process` with the
    /// `echo` module): the `${T}/logging/<phase>` files the ebuild helpers
    /// wrote ("CLASS message" lines), phases in `EBUILD_PHASES` order, the
    /// classes `PORTAGE_ELOG_CLASSES` names (default "log warn error"). Empty
    /// when `PORTAGE_ELOG_SYSTEM` has no `echo` module.
    fn collected_elog(
        &self,
        env: Option<&BTreeMap<String, String>>,
        python_messages: &[PhaseElogLine],
    ) -> Vec<(String, String)> {
        const EBUILD_PHASES: [&str; 18] = [
            "pretend",
            "setup",
            "unpack",
            "prepare",
            "configure",
            "compile",
            "test",
            "install",
            "package",
            "instprep",
            "preinst",
            "postinst",
            "prerm",
            "postrm",
            "nofetch",
            "config",
            "info",
            "other",
        ];
        let system = self
            .variables
            .get("PORTAGE_ELOG_SYSTEM")
            .map_or("save_summary:log,warn,error,qa echo", String::as_str);
        let echo_classes: Option<Vec<String>> = system.split_whitespace().find_map(|module| {
            let (name, classes) = module.split_once(':').unwrap_or((module, ""));
            (name == "echo").then(|| {
                let classes = if classes.is_empty() {
                    self.variables
                        .get("PORTAGE_ELOG_CLASSES")
                        .map_or("log warn error", String::as_str)
                        .to_string()
                } else {
                    classes.replace(',', " ")
                };
                classes
                    .split_whitespace()
                    .map(str::to_ascii_uppercase)
                    .collect()
            })
        });
        let Some(classes) = echo_classes else {
            return Vec::new();
        };
        // elog_process reads `${T}/logging` only `if "T" in mysettings`
        // (portage/elog/__init__.py:105-112).
        let logging = env
            .and_then(|env| env.get("T"))
            .map(|temp| Path::new(temp).join("logging"));
        let mut messages = Vec::new();
        for phase in EBUILD_PHASES {
            // _merge_logentries(py_logentries, ebuild_logentries) puts
            // dblink's own messages before the ebuild's of the same phase
            // (portage/elog/__init__.py:15-26, vartree.py:4246-4249).
            messages.extend(
                python_messages
                    .iter()
                    .filter(|(message_phase, (class, _))| {
                        *message_phase == phase && classes.iter().any(|wanted| wanted == class)
                    })
                    .map(|(_, (class, message))| (class.to_string(), message.clone())),
            );
            let Some(Ok(text)) = logging
                .as_ref()
                .map(|logging| std::fs::read_to_string(logging.join(phase)))
            else {
                continue;
            };
            for line in text.lines() {
                let (class, message) = line.split_once(' ').unwrap_or((line, ""));
                if classes.iter().any(|wanted| wanted == class) {
                    messages.push((class.to_string(), message.to_string()));
                }
            }
        }
        messages
    }

    /// Whether the world file already selects `cp`.
    fn world_contains(&self, cp: &str) -> bool {
        let existing = std::fs::read_to_string(self.world_path()).unwrap_or_default();
        crate::sets::WorldFile::parse(&existing)
            .atoms()
            .iter()
            .any(|atom| atom == cp)
    }

    fn add_to_world(&self, cpv: &str) -> Result<bool, SessionError> {
        let path = self.world_path();
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        let mut world = crate::sets::WorldFile::parse(&existing);
        let cp = crate::version::split_cpv(cpv).0;
        let added = world.add(cp);
        if added {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| SessionError::Io(format!("{}: {e}", parent.display())))?;
            }
            std::fs::write(&path, world.render())
                .map_err(|e| SessionError::Io(format!("{}: {e}", path.display())))?;
        }
        Ok(added)
    }

    /// `WorldSelectedPackagesSet.cleanPackage(vardb, cpv)`
    /// (portage/_sets/files.py:336-361), which unmerge.py:676-685 calls
    /// after each removal: a world atom of the removed package's cp is
    /// dropped only when `vardb.match(x, use_cache=0)` finds nothing left
    /// (or only that cpv); other atoms are kept. The session's vardb
    /// snapshot predates the removals, so an installed match counts as left
    /// only while its vdb entry is still on disk.
    fn remove_from_world(&self, removed_cpvs: &[String]) -> Result<(), SessionError> {
        if removed_cpvs.is_empty() {
            return Ok(());
        }
        let vdb = crate::vardb::vdb_path(&self.eroot);
        let path = self.world_path();
        let mut world =
            crate::sets::WorldFile::parse(&std::fs::read_to_string(&path).unwrap_or_default());
        let mut changed = false;
        for selected in world.atoms().to_vec() {
            let Ok(atom) = Atom::parse_with_options(
                &selected,
                AtomParseOptions {
                    allow_wildcard: true,
                    allow_repo: true,
                },
            ) else {
                continue;
            };
            let cp = atom.cp();
            if !removed_cpvs
                .iter()
                .any(|cpv| crate::version::split_cpv_str(cpv).0 == cp)
            {
                continue;
            }
            let left = self
                .installed
                .match_atom(&atom)
                .into_iter()
                .filter(|cpv| vdb.join(cpv).is_dir())
                .collect::<Vec<_>>();
            if left.is_empty() || (left.len() == 1 && removed_cpvs.contains(&left[0])) {
                changed |= world.remove(&selected);
            }
        }
        if changed {
            write_selected_file(&path, &world.render())?;
        }
        Ok(())
    }

    /// Unmerges an installed package: removes its recorded files from the root
    /// (using the merge result's contents) and deletes its VDB entry. Used by
    /// the unmerge action. Writes only under `self.eroot`.
    pub fn unmerge_package(
        &self,
        cpv: &str,
        contents: &[crate::executor::ContentEntry],
    ) -> Result<(), SessionError> {
        let mut phase_spawner = self.ebuild_spawner();
        let mut command_runner = ProcessPostTransactionCommandRunner;
        self.unmerge_package_with_lifecycle(cpv, contents, &mut phase_spawner, &mut command_runner)
    }

    /// Unmerges one package with injectable installed-phase and command seams.
    pub fn unmerge_package_with_lifecycle(
        &self,
        cpv: &str,
        contents: &[crate::executor::ContentEntry],
        phase_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
    ) -> Result<(), SessionError> {
        if !self.mutation_allowed() {
            return Err(SessionError::Io(
                "refusing to unmerge from ROOT=/ (set DIVERGE_ALLOW_ROOT to override)".to_string(),
            ));
        }
        let _lock = self.package_transaction_lock()?;
        self.unmerge_package_with_lifecycle_locked(
            cpv,
            contents,
            &BTreeSet::from([cpv.to_string()]),
            phase_spawner,
            command_runner,
            &mut Vec::new(),
        )
    }

    /// `elog` receives the package's elog entry, which mod_echo prints after
    /// the action.
    fn unmerge_package_with_lifecycle_locked(
        &self,
        cpv: &str,
        contents: &[crate::executor::ContentEntry],
        removing: &BTreeSet<String>,
        phase_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
        elog: &mut Vec<ElogEntry>,
    ) -> Result<(), SessionError> {
        let installed = crate::vardb::load(crate::vardb::vdb_path(&self.eroot))
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
        let mut preservation = if self.preserve_libs_enabled() {
            let metadata = installed.metadata(cpv).ok_or_else(|| {
                SessionError::Vardb(format!("installed metadata is missing for {cpv}"))
            })?;
            let registry = crate::preserved_libs::PreservedLibsRegistry::load(&self.eroot)
                .map_err(preserved_libs_error)?;
            let index = self.installed_dynlib_index(&installed, Some(&registry), &[], &[])?;
            let owner = preserved_owner(cpv, metadata)?;
            let plan = registry
                .plan_preservation(&index, owner.clone(), removing)
                .map_err(preserved_libs_error)?;
            let retained_entries = retained_needed_entries(cpv, metadata, plan.retained_paths())?;
            Some((registry, plan, owner, retained_entries))
        } else {
            None
        };
        let retained: BTreeSet<&str> = preservation
            .as_ref()
            .map(|(_, plan, _, _)| {
                plan.retained_paths()
                    .iter()
                    .map(|path| path.as_str().trim_start_matches('/'))
                    .collect()
            })
            .unwrap_or_default();
        let removable_contents: Vec<_> = contents
            .iter()
            .filter(|entry| !retained.contains(entry.path()))
            .cloned()
            .collect();
        let vdb = crate::vardb::vdb_path(&self.eroot);
        let remaining_owned_paths: Vec<String> = installed
            .iter()
            .filter(|(installed_cpv, _)| !removing.contains(*installed_cpv))
            .flat_map(|(installed_cpv, _)| {
                crate::vardb::read_contents_with_prefix(&vdb, &self.eprefix, installed_cpv)
            })
            .map(|entry| entry.path().to_string())
            .collect();
        let remaining_owned_paths: Vec<&str> =
            remaining_owned_paths.iter().map(String::as_str).collect();
        let lifecycle = self.installed_lifecycle(cpv)?;
        if let Some(lifecycle) = &lifecycle
            && lifecycle.run_prerm
        {
            let phase = crate::executor::Phase::PkgPrerm;
            let outcome = phase_spawner.run_phase(phase, &lifecycle.context.environment(phase));
            if !outcome.success {
                return Err(SessionError::Io(format!(
                    "pkg_prerm failed for {cpv}; package was not removed: {}",
                    phase_failure_message(&outcome)
                )));
            }
        }

        let unmerged = crate::executor::unmerge::unmerge_with_owners(
            &self.eroot,
            &removable_contents,
            &remaining_owned_paths,
        )
        .map_err(|e| SessionError::Io(e.to_string()))?;
        crate::vardb::remove_install(&vdb, cpv).map_err(|e| SessionError::Vardb(e.to_string()))?;
        let mut python_messages: Vec<PhaseElogLine> = unmerged
            .elog
            .into_iter()
            .map(|line| ("postrm", line))
            .collect();

        let mut failures = Vec::new();
        if let Some((registry, plan, owner, retained_entries)) = &mut preservation {
            registry.unregister(owner);
            let preservation_result = registry
                .apply(std::mem::take(plan))
                .map_err(preserved_libs_error)
                .and_then(|applied| self.remove_pruned_contents(&applied))
                .and_then(|()| self.prune_preserved_libs(registry, removing, retained_entries));
            if let Err(error) = preservation_result {
                failures.push(format!("preserved-libs update failed: {error}"));
            }
        }
        if let Some(lifecycle) = &lifecycle
            && lifecycle.run_postrm
        {
            let phase = crate::executor::Phase::PkgPostrm;
            let outcome = phase_spawner.run_phase(phase, &lifecycle.context.environment(phase));
            if !outcome.success {
                // dblink.unmerge's finally block (vartree.py:2667-2715).
                python_messages.extend(
                    removal_failure_lines(cpv, outcome.exit_code.unwrap_or(1), &vdb.join(cpv))
                        .into_iter()
                        .map(|line| ("postrm", ("ERROR", line))),
                );
                failures.push(format!(
                    "pkg_postrm failed: {}",
                    phase_failure_message(&outcome)
                ));
            }
        }
        // MergeProcess._unregister: elog_process(key, settings,
        // phasefilter=("prerm", "postrm")) (_MergeProcess.py:318-323).
        let environment = lifecycle.as_ref().map(|lifecycle| {
            lifecycle
                .context
                .environment(crate::executor::Phase::PkgPostrm)
        });
        let messages = self.collected_elog(environment.as_ref(), &python_messages);
        if !messages.is_empty() {
            elog.push(ElogEntry {
                cpv: cpv.to_string(),
                log_file: None,
                messages,
            });
        }
        if !contents.is_empty()
            && let Err(error) = self.run_post_transaction_hooks(command_runner)
        {
            failures.push(format!("post-transaction hook failed: {error}"));
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(SessionError::Io(format!(
                "{cpv} was removed from the filesystem and VDB; {}",
                failures.join("; ")
            )))
        }
    }

    fn installed_lifecycle(&self, cpv: &str) -> Result<Option<InstalledLifecycle>, SessionError> {
        match self.installed.metadata(cpv) {
            Some(metadata) => self.installed_lifecycle_of(cpv, metadata),
            None => Ok(None),
        }
    }

    /// The removal phases of the installed `cpv` (`metadata`, its vdb
    /// entry): its vdb ebuild and environment.bz2 staged in a build
    /// directory of their own, which dblink.unmerge runs pkg_prerm and
    /// pkg_postrm from (vartree.py:2545-2665).
    fn installed_lifecycle_of(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> Result<Option<InstalledLifecycle>, SessionError> {
        use crate::executor::{BuildDirs, PhaseContext};

        let defined = metadata.raw("DEFINED_PHASES").unwrap_or_default();
        let phase_is_defined = |name: &str| {
            defined.trim().is_empty()
                || defined
                    .split_whitespace()
                    .any(|phase| phase == name || phase.strip_prefix("pkg_") == Some(name))
        };
        let run_prerm = phase_is_defined("prerm");
        let run_postrm = phase_is_defined("postrm");
        if !run_prerm && !run_postrm {
            return Ok(None);
        }

        let Some((category, pf)) = cpv.split_once('/') else {
            return Err(SessionError::Vardb(format!("invalid installed cpv: {cpv}")));
        };
        if !safe_path_component(category) || !safe_path_component(pf) {
            return Err(SessionError::Vardb(format!("unsafe installed cpv: {cpv}")));
        }
        let package_dir = crate::vardb::vdb_path(&self.eroot).join(category).join(pf);
        let installed_ebuild = package_dir.join(format!("{pf}.ebuild"));
        match std::fs::symlink_metadata(&installed_ebuild) {
            Ok(file) if file.file_type().is_file() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(SessionError::Io(format!(
                    "{}: {error}",
                    installed_ebuild.display()
                )));
            }
        }

        // prerm and postrm get a build directory of their own under
        // PKG_TMPDIR (${PORTAGE_TMPDIR}/portage/._unmerge_), since they may
        // overlap the preinst and postinst of the package replacing them
        // (doebuild.py:534-546).
        let build_dir = self.eroot.join("var/tmp/portage/._unmerge_").join(cpv);
        let staging_dir = create_lifecycle_staging_dir(&build_dir)?;
        let staged_ebuild = staging_dir.join(format!("{pf}.ebuild"));
        if let Err(error) = std::fs::copy(&installed_ebuild, &staged_ebuild) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(SessionError::Io(format!(
                "{}: {error}",
                installed_ebuild.display()
            )));
        }
        let environment = package_dir.join("environment.bz2");
        match std::fs::symlink_metadata(&environment) {
            Ok(file) if file.file_type().is_file() => {
                if let Err(error) = std::fs::copy(&environment, staging_dir.join("environment.bz2"))
                {
                    let _ = std::fs::remove_dir_all(&staging_dir);
                    return Err(SessionError::Io(format!(
                        "{}: {error}",
                        environment.display()
                    )));
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return Err(SessionError::Io(format!(
                    "{}: {error}",
                    environment.display()
                )));
            }
        }
        Ok(Some(InstalledLifecycle {
            context: PhaseContext {
                ebuild: staged_ebuild,
                cpv: cpv.to_string(),
                eapi: metadata.eapi.clone().unwrap_or_else(|| "0".to_string()),
                root: self.eroot.clone(),
                eprefix: self.eprefix.clone(),
                dirs: BuildDirs::new(build_dir, &staging_dir),
                use_flags: metadata.use_enabled.clone(),
            },
            run_prerm,
            run_postrm,
            staging_dir,
        }))
    }

    fn run_post_transaction_hooks(
        &self,
        runner: &mut dyn PostTransactionCommandRunner,
    ) -> Result<(), String> {
        let base_env = || {
            vec![
                (
                    OsString::from("PATH"),
                    OsString::from("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"),
                ),
                (
                    OsString::from("ROOT"),
                    self.eroot.as_os_str().to_os_string(),
                ),
                (
                    OsString::from("EROOT"),
                    self.eroot.as_os_str().to_os_string(),
                ),
                (
                    OsString::from("PORTAGE_CONFIGROOT"),
                    self.config_root.as_os_str().to_os_string(),
                ),
            ]
        };
        // vartree's dblink runs env_update after a merge or unmerge that
        // touched files: the env.d files become profile.env, csh.env,
        // environment.d and ld.so.conf (crate::env_update).
        crate::env_update::env_update(&self.eroot, &self.eprefix)
            .map_err(|error| format!("env-update: {error}"))?;
        // Then EROOT/sbin/ldconfig -X -r ROOT, only when that is an
        // executable file (portage/util/env_update.py; never the host's).
        let ldconfig = self.eroot.join("sbin/ldconfig");
        let executable = std::fs::metadata(&ldconfig).is_ok_and(|metadata| {
            use std::os::unix::fs::PermissionsExt;
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
        });
        if executable {
            runner.run(&PostTransactionCommand {
                program: ldconfig,
                args: vec![
                    OsString::from("-X"),
                    OsString::from("-r"),
                    self.target_root().into_os_string(),
                ],
                env: base_env(),
            })?;
        }
        if self
            .configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "noinfo")
        {
            return Ok(());
        }

        for info_dir in self.info_directories() {
            let entries = match std::fs::read_dir(&info_dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("{}: {error}", info_dir.display())),
            };
            let mut files = Vec::new();
            let mut keep = false;
            for entry in entries {
                let entry = entry.map_err(|error| format!("{}: {error}", info_dir.display()))?;
                let name = entry.file_name();
                if name.as_encoded_bytes().starts_with(b".keepinfodir") {
                    keep = true;
                    break;
                }
                let file_type = entry
                    .file_type()
                    .map_err(|error| format!("{}: {error}", entry.path().display()))?;
                if file_type.is_file() && !is_info_index_file(&name) {
                    files.push(entry.path());
                }
            }
            if keep {
                continue;
            }
            files.sort();
            let dir_file = info_dir.join("dir");
            for file in files {
                let mut dir_arg = OsString::from("--dir-file=");
                dir_arg.push(&dir_file);
                runner.run(&PostTransactionCommand {
                    program: PathBuf::from("/usr/bin/install-info"),
                    args: vec![dir_arg, file.into_os_string()],
                    env: vec![
                        (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
                        (OsString::from("LANG"), OsString::from("C")),
                        (OsString::from("LANGUAGE"), OsString::from("C")),
                    ],
                })?;
            }
        }
        Ok(())
    }

    fn info_directories(&self) -> Vec<PathBuf> {
        let mut configured = Vec::new();
        for name in ["INFOPATH", "INFODIR"] {
            if let Some(value) = self.configured_value(name) {
                configured.extend(value.split(':').filter(|value| !value.is_empty()));
            }
        }
        if configured.is_empty() {
            configured.push("/usr/share/info");
        }
        configured
            .into_iter()
            .filter_map(|path| validated_root_scoped_path(&self.eroot, Path::new(path)))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn ebuild_spawner(&self) -> SessionEbuildSpawner {
        SessionEbuildSpawner {
            inner: self.phase_spawner(),
            environment: self.session_phase_environment(self.phase_environment()),
        }
    }

    /// The executor's phase spawner, with this session's eclass locations
    /// and package database for has_version and best_version.
    fn phase_spawner(&self) -> crate::executor::EbuildSpawner {
        let spawner = crate::executor::EbuildSpawner::new()
            .with_eclass_locations(self.repos.iter().map(|repo| repo.location.clone()));
        #[cfg(unix)]
        let spawner = spawner.with_queries(std::sync::Arc::new(
            crate::session_phase_env::InstalledQueries::new(self),
        ));
        spawner
    }

    fn ebuild_spawner_for_request(&self, request: &EmergeRequest) -> SessionEbuildSpawner {
        let mut spawner = self.ebuild_spawner();
        spawner.environment =
            self.session_phase_environment(self.phase_environment_for_request(request));
        spawner
    }

    fn session_phase_environment(
        &self,
        session: BTreeMap<String, String>,
    ) -> crate::session_phase_env::SessionPhaseEnvironment {
        crate::session_phase_env::SessionPhaseEnvironment {
            config: crate::session_phase_env::config_environment(self),
            session,
            packages: self
                .package_phase_environments()
                .map_err(|error| error.to_string()),
            sources: self
                .available
                .iter()
                .map(|(cpv, metadata)| {
                    let raw = |key: &str| metadata.deps.get(key).cloned().unwrap_or_default();
                    (
                        cpv.to_string(),
                        crate::session_phase_env::PackageSources {
                            src_uri: raw("SRC_URI"),
                            properties: raw("PROPERTIES"),
                            restrict: raw("RESTRICT"),
                            eapi: metadata.eapi.clone().unwrap_or_else(|| "0".to_string()),
                        },
                    )
                })
                .collect(),
            repo_revisions: self.repo_revisions(),
        }
    }

    fn package_phase_environments(
        &self,
    ) -> Result<BTreeMap<String, BTreeMap<String, String>>, SessionError> {
        let config = self.typed_config()?;
        let mut initial: BTreeMap<String, String> = self
            .variables
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        initial.extend(self.phase_environment());
        let implicit_iuse = self.use_expand_config().implicit;
        let mut environments = BTreeMap::new();
        for cpv in self.available.cpv_all() {
            let Some(metadata) = self.available.metadata(&cpv) else {
                continue;
            };
            let files = config
                .package_environment
                .rules
                .iter()
                .filter(|rule| metadata.matches_atom(&cpv, &rule.atom))
                .flat_map(|rule| rule.files.iter().map(String::as_str))
                .collect::<Vec<_>>();
            let mut settings = if files.is_empty() {
                BTreeMap::new()
            } else {
                config
                    .package_environment
                    .settings(files, &initial)
                    .map_err(|error| SessionError::Config(error.to_string()))?
            };
            // config.setcpv puts the ebuild's metadata (SLOT, DEFINED_PHASES)
            // and its repository (PORTAGE_REPO_NAME) into the phase
            // environment; the setup header and die's report name them.
            if let Some(slot) = &metadata.slot {
                let slot = match &metadata.sub_slot {
                    Some(sub_slot) => format!("{slot}/{sub_slot}"),
                    None => slot.clone(),
                };
                settings.insert("SLOT".to_string(), slot);
            }
            if let Some(repo) = &metadata.repo {
                settings.insert("PORTAGE_REPO_NAME".to_string(), repo.clone());
            }
            // DEFINED_PHASES is one of config._setcpv_aux_keys
            // (package/ebuild/config.py:168-186); __has_phase_defined_up_to
            // reads it.
            if let Some(defined) = metadata.raw("DEFINED_PHASES") {
                settings.insert("DEFINED_PHASES".to_string(), defined.to_string());
            }
            // So are these: setcpv copies them into configdict["pkg"]
            // (config.py:1859-1878, aux_get's "" for a key the metadata
            // lacks), and config.environ exports them, environ_filter
            // dropping only *DEPEND and SRC_URI (config.py:3251,
            // special_env_vars.py:263-353). ebuild.sh:651-653 unsets all but
            // KEYWORDS and LICENSE before sourcing the ebuild, so those two
            // stay exported into the saved environment.
            for key in [
                "INHERITED",
                "IUSE",
                "REQUIRED_USE",
                "KEYWORDS",
                "LICENSE",
                "PROPERTIES",
                "RESTRICT",
            ] {
                settings.insert(key.to_string(), metadata.aux(key).unwrap_or_default());
            }
            // config.setcpv (config.py:2190-2199): from EAPI 5 on,
            // IUSE_EFFECTIVE is the explicit IUSE plus _calc_iuse_effective's
            // implicit flags, sorted; use() dies on any other flag.
            if let Some(iuse_effective) = iuse_effective(metadata, &implicit_iuse) {
                settings.insert("IUSE_EFFECTIVE".to_string(), iuse_effective);
            }
            // config.setcpv (config.py:2000-2004): configdict["pkg"]["PKGUSE"]
            // is UseManager.getPUSE (UseManager.py:563-579), the flags of the
            // user's package.use entries for the package (the `*/*` ones went
            // to the global USE, :581-594) in ordered_by_atom_specificity
            // order; __dyn_install saves it to build-info
            // (phase-functions.sh:736-748).
            let pkguse: Vec<&str> = self
                .profile
                .iter()
                .flat_map(|profile| &profile.use_policy)
                .filter(|layer| layer.user_config)
                .flat_map(|layer| {
                    crate::depgraph::matching_rules(&layer.package_use, &cpv, metadata)
                })
                .flat_map(|rule| rule.values.iter().map(String::as_str))
                .collect();
            settings.insert("PKGUSE".to_string(), pkguse.join(" "));
            environments.insert(cpv, settings);
        }
        Ok(environments)
    }

    /// What `_setup_repo_revisions` reads: the configured repositories and
    /// each repository ebuild's INHERITED.
    fn repo_revisions(&self) -> crate::session_repo_revisions::RepoRevisions {
        let Ok(config) = self.typed_config() else {
            return crate::session_repo_revisions::RepoRevisions::default();
        };
        let inherited = self
            .available
            .cpv_all()
            .into_iter()
            .filter_map(|cpv| {
                let inherited = self.available.metadata(&cpv)?.raw("INHERITED")?.to_string();
                Some((cpv, inherited))
            })
            .collect();
        crate::session_repo_revisions::RepoRevisions::new(&config, inherited)
    }

    fn typed_config(&self) -> Result<PortageConfig, SessionError> {
        PortageConfig::load_with_roots(&self.portage_roots(), profile_paths(&self.config_root)?)
            .map_err(|error| SessionError::Config(error.to_string()))
    }

    pub(crate) fn mirror_policy(&self) -> Result<crate::config::MirrorPolicy, SessionError> {
        self.typed_config().map(|config| config.mirrors)
    }

    /// Returns validated bashrc paths selected for a package without sourcing them.
    pub fn selected_bashrcs(&self, cpv: &str) -> Result<Vec<PathBuf>, SessionError> {
        let config = self.typed_config()?;
        let mut selected = config.bashrc.global.into_iter().collect::<Vec<_>>();
        selected.extend(config.bashrc.profile);
        if let Some(metadata) = self
            .available
            .metadata(cpv)
            .or_else(|| self.installed.metadata(cpv))
        {
            for rule in config.bashrc.package {
                if metadata.matches_atom(cpv, &rule.atom) {
                    selected.extend(rule.files);
                }
            }
        }
        Ok(selected)
    }

    fn phase_environment(&self) -> BTreeMap<String, String> {
        let (default_uid, default_gid) = root_owner_ids(&self.eroot);
        let features = self.phase_features(None);
        let mut environment = BTreeMap::from([
            // config.environ exports FEATURES as PORTAGE_FEATURES too
            // (config.py:3285-3289).
            ("PORTAGE_FEATURES".to_string(), features.clone()),
            ("FEATURES".to_string(), features),
            (
                "PORTAGE_BUILD_UID".to_string(),
                self.configured_value("PORTAGE_BUILD_UID")
                    .map(str::to_string)
                    .unwrap_or_else(|| default_uid.to_string()),
            ),
            (
                "PORTAGE_BUILD_GID".to_string(),
                self.configured_value("PORTAGE_BUILD_GID")
                    .map(str::to_string)
                    .unwrap_or_else(|| default_gid.to_string()),
            ),
        ]);
        // doebuild._prepare_workdir keeps the build log in PORT_LOGDIR when
        // the configuration sets one (crate::executor::ebuild_sh's
        // build_log_location).
        // Scoped to the root like PKGDIR (root_scoped_path).
        if let Some(logdir) = self
            .configured_value("PORT_LOGDIR")
            .filter(|logdir| !logdir.is_empty())
        {
            let logdir = root_scoped_path(&self.eroot, Path::new(logdir));
            environment.insert(
                "PORT_LOGDIR".to_string(),
                logdir.to_string_lossy().into_owned(),
            );
        }
        environment
    }

    fn phase_environment_for_request(&self, request: &EmergeRequest) -> BTreeMap<String, String> {
        let mut environment = self.phase_environment();
        // doebuild's DISTDIR (and PORTAGE_ACTUAL_DISTDIR): where src_unpack's
        // `unpack ${A}` finds the fetched archives.
        if let Ok(distdir) = crate::session_fetch::distdir_path(self) {
            let distdir = distdir.to_string_lossy().into_owned();
            environment.insert("DISTDIR".to_string(), distdir.clone());
            environment.insert("PORTAGE_ACTUAL_DISTDIR".to_string(), distdir);
        }
        environment.insert(
            "FEATURES".to_string(),
            self.phase_features(Some(&request.options)),
        );
        environment
    }

    /// settings["FEATURES"] as a phase sees it: config.features, which
    /// features_set._sync_env_var writes sorted, plus "unprivileged" when
    /// config.__init__ finds EROOT in unprivileged mode (config.py:1058-1066,
    /// 1147-1148), and with a request emerge's own changes: --fail-clean, and
    /// "buildpkg" for --buildpkg (adjust_config, actions.py:3047-3051), which
    /// --buildpkgonly implies (run_action, :3978-3979).
    fn phase_features(&self, options: Option<&crate::cli::EmergeOptions>) -> String {
        let mut features: BTreeSet<String> =
            self.configured_tokens("FEATURES").into_iter().collect();
        if crate::util::unprivileged_mode(&self.eroot) {
            features.insert("unprivileged".to_string());
        }
        if let Some(options) = options {
            if options.fail_clean != crate::cli::YesNo::Unset {
                features.remove("fail-clean");
                if options.fail_clean.is_yes() {
                    features.insert("fail-clean".to_string());
                }
            }
            if options.buildpkg || options.buildpkgonly {
                features.insert("buildpkg".to_string());
            }
        }
        features.into_iter().collect::<Vec<_>>().join(" ")
    }

    fn build_identity(&self) -> Result<(u32, u32), SessionError> {
        let environment = self.phase_environment();
        let parse = |key: &str| {
            let value = environment.get(key).expect("build identity is populated");
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(SessionError::Config(format!(
                    "{key} must be a numeric uid/gid, got {value:?}"
                )));
            }
            value.parse::<u32>().map_err(|_| {
                SessionError::Config(format!("{key} is outside the supported uid/gid range"))
            })
        };
        Ok((parse("PORTAGE_BUILD_UID")?, parse("PORTAGE_BUILD_GID")?))
    }

    fn prepare_build_dirs(&self, cpvs: &[String], build_root: &Path) -> Result<(), SessionError> {
        let (uid, gid) = self.build_identity()?;
        for cpv in cpvs {
            let dirs = crate::executor::BuildDirs::new(build_root.join(cpv), build_root.join(cpv));
            for path in [&dirs.build_dir, &dirs.work_dir, &dirs.temp_dir] {
                std::fs::create_dir_all(path)
                    .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?;
            }
            ensure_build_dir_ownership(&dirs, uid, gid)?;
        }
        Ok(())
    }

    /// run_action's GLEP 42 news check, which runs for every non-pretend
    /// action that gets past its option checks, before action_build looks at
    /// the request at all (so before its "nothing to resume" return too):
    ///
    /// ```python
    /// # GLEP 42 says to display news *after* an emerge --pretend
    /// if "--pretend" not in emerge_config.opts:
    ///     uq = UserQuery(emerge_config.opts)
    ///     if display_news_notification(emerge_config.target_config, emerge_config.opts) ...
    /// ```
    ///
    /// display_news_notification returns early without FEATURES news; else
    /// count_unread_news updates each repository's news state, which also
    /// creates the news state directory. Under --pretend the same check runs
    /// after the display instead. A news state that cannot be read or
    /// written gives the port's own "News update failed" line.
    fn run_action_news(&self) -> String {
        if !self
            .configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "news")
        {
            return String::new();
        }
        match self.news_counts() {
            Ok(counts) => crate::news::render_news_notifications(&counts),
            Err(error) => format!("!!! News update failed: {error}\n"),
        }
    }

    /// An action's output with post_emerge's news check after it under
    /// --pretend (the check pretend_streams_status makes); without
    /// --pretend, `merge_action_streams` ran run_action's check before it.
    fn with_pretend_news(&self, request: &EmergeRequest, output: String) -> String {
        if request.options.pretend {
            output + &self.run_action_news()
        } else {
            output
        }
    }

    /// The merge's stdout, its stderr (the resume branch's report of
    /// dropped tasks) and whether the merge failed: an error, or a package
    /// that did not merge (MergeReport.failed).
    fn execute_merge_request_streams(&self, request: &EmergeRequest) -> (String, String, bool) {
        // action_build's chk_updated_cfg_files; under --ask the pretend
        // display before the question already showed it.
        // A run reloaded after --autounmask-continue wrote is the same
        // action_build going on (actions.py:330-335): it showed this already.
        let cfg_notice = if request.options.ask.is_yes() || request.options.autounmask_displayed {
            String::new()
        } else {
            self.updated_config_notice()
        };
        let changed_deps_report = self.changed_deps_report(request);
        match self.continue_autounmask(request) {
            ContinuedAutounmask::NotApplicable => {}
            ContinuedAutounmask::Written {
                request,
                merge_list,
                stderr,
            } => {
                // action_build's chk_updated_cfg_files, then the reloaded
                // session's output with the merge list the resolution
                // displayed after the spinner's begin notice.
                let (stdout, merge_stderr, failed) = match self.reloaded() {
                    Ok(reloaded) => reloaded.execute_merge_request_streams(&request),
                    Err(error) => (String::new(), format!("!!! {error}\n"), true),
                };
                let notice = resolution_notice_start(&request);
                let stdout = match stdout.strip_prefix(&notice) {
                    Some(rest) => format!("{notice}{merge_list}{rest}"),
                    None => merge_list + &stdout,
                };
                return (cfg_notice + &stdout, stderr + &merge_stderr, failed);
            }
            ContinuedAutounmask::NotWritten { stdout, stderr } => {
                return (cfg_notice + &stdout, stderr, true);
            }
        }
        let jobs = requested_job_count(&request.options);
        // One control can track only one live process group, so reuse it only
        // for serial execution and allocate per task when builds are parallel.
        let serial_control = (jobs == 1).then(crate::executor::spawn::ProcessGroupControl::default);
        let merge_control = serial_control.clone().unwrap_or_default();
        // The build tasks and the merge share one spawner state, as the
        // package's phases share its config (PORTAGE_REPO_REVISIONS is set
        // once per package).
        let template = self.ebuild_spawner_for_request(request);
        let mut merge_spawner = template.clone().with_process_control(merge_control);
        let mut factory = move |_cpv: &str, _cancellation| {
            let control = serial_control.clone().unwrap_or_default();
            crate::executor::ScheduledTask::new(Box::new(
                template.clone().with_process_control(control.clone()),
            ))
            .with_process_control(control)
        };
        let result = self.merge_action_with_scheduler_controls(
            request,
            &mut merge_spawner,
            &mut factory,
            &mut |_| {},
            |_| None,
        );
        // _resolve_in_process: `if not success: mydepgraph.display_problems();
        // resolution.exit_code = 1` (actions.py:342-345), after the same
        // spinner and timing lines a --pretend run prints.
        if let Err(SessionError::Resolution(_)) = &result {
            let (stdout, stderr, _) = self.pretend_streams_resolved(request);
            return (format!("{cfg_notice}{stdout}"), stderr, true);
        }
        let vdb_changed = result
            .as_ref()
            .is_ok_and(|report| !report.merged.is_empty() || !report.unmerged.is_empty());
        let mut stderr = match &result {
            Ok(MergeReport {
                resume: Some(dropped),
                ..
            }) => render_dropped_resume_tasks(self, dropped),
            _ => String::new(),
        };
        // EbuildPhase._post_phase_exit's writemsg (EbuildPhase.py:485), as
        // each build fails.
        if let Ok(report) = &result {
            for phase in &report.failed_post_phases {
                stderr.push_str(&format!("!!! post {phase} failed; exiting.\n"));
            }
        }
        let failed = result
            .as_ref()
            .map_or(true, |report| report.failed.is_some());
        if let Ok(report) = &result {
            stderr.push_str(&report.stderr);
        }
        let mut output = match &result {
            Ok(report)
                if report.failed.is_none()
                    && (!report.merged.is_empty()
                        || (report.buildpkgonly && !report.packaged.is_empty())
                        || !report.nomerge_favorites.is_empty()
                        || report.resume.is_some()) =>
            {
                self.render_merge_progress(request, report)
            }
            // Nothing to merge and no merge list shown: _resolve_in_process
            // sets resolution.mergecount only inside its display branch
            // (actions.py:347-363), so it stays None, action_build's
            // `if mergecount == 0: retval = os.EX_OK` (:912-913) does not
            // apply, and Scheduler.merge (:918-931) runs on the empty merge
            // list. What is left on stdout is the resolution preamble
            // (backtrack_depgraph's spinner notice and _show_resolution_report,
            // depgraph.py:12343-12351), then the job status display's
            // newline: even with no tasks, _main_loop's _schedule reaches
            // `self._status_display.display()` (Scheduler.py:2287), and
            // _main_loop_cleanup's reset() (:1990) writes the newline once
            // the display was shown (JobStatusDisplay.py:180-182), which
            // happens whenever the display is not quiet.
            Ok(report)
                if report.failed.is_none()
                    && report.merged.is_empty()
                    && report.unmerged.is_empty()
                    && report.fetched.is_empty()
                    && report.packaged.is_empty()
                    && !merge_list_displayed_before_merge(&request.options) =>
            {
                let mut out = merge_preamble(request, report);
                out.push_str(status_display_newline(&request.options, report));
                out
            }
            // Without --keep-going the Scheduler stops at the first failure,
            // so everything merged came before it.
            Ok(report)
                if report.failed.is_some()
                    && report.failed_stage == FailedStage::Build
                    && !request.options.keep_going =>
            {
                self.render_merge_failure(request, report)
            }
            Ok(report)
                if report.failed.is_some()
                    && report.failed_stage == FailedStage::Pretend
                    && !request.options.keep_going =>
            {
                self.render_pretend_failure(request, report)
            }
            Ok(report)
                if report.failed.is_some()
                    && report.failed_stage != FailedStage::Pretend
                    && request.options.keep_going =>
            {
                let (out, err) = self.render_keep_going_failure(request, report);
                stderr.push_str(&err);
                out
            }
            _ => render_merge(result),
        };
        output.push_str(&changed_deps_report);
        if vdb_changed {
            output.push_str(&self.run_action_news());
        }
        (format!("{cfg_notice}{output}"), stderr, failed)
    }

    /// The Scheduler's "Emerging", "Installing" and "Completed" lines of each
    /// merged package ("(i of total) cpv::repo"), with the world file update
    /// between the last two.
    ///
    /// Under --buildpkgonly the packages built are only packed: no
    /// PackageMerge status shows for them (PackageMerge._should_show_status,
    /// PackageMerge.py:13-18).
    fn merged_progress_lines(
        &self,
        request: &EmergeRequest,
        report: &MergeReport,
        total: usize,
    ) -> String {
        let mut out = String::new();
        for (index, cpv) in report.done().iter().enumerate() {
            out.push_str(&self.emerging_lines(request, report, cpv, index + 1, total));
            if !report.buildpkgonly {
                out.push_str(&self.installed_lines(request, report, cpv, index + 1, total));
            }
        }
        out
    }

    /// MergeListItem's "Emerging (n of total) cpv::repo" status message
    /// (MergeListItem.py:60-81), then what the build phases wrote, which
    /// reaches stdout outside background mode.
    fn emerging_lines(
        &self,
        request: &EmergeRequest,
        report: &MergeReport,
        cpv: &str,
        n: usize,
        total: usize,
    ) -> String {
        let repo = report
            .binary
            .get(cpv)
            .cloned()
            .unwrap_or_else(|| self.package_repo(cpv));
        // MergeListItem._start (MergeListItem.py:60-63): `if pkg.type_name
        // == "binary": ... action_desc += " binary"`.
        let action = if report.binary.contains_key(cpv) {
            "Emerging binary"
        } else {
            "Emerging"
        };
        let mut out = status_msg(
            request,
            report,
            &format!("{action} ({n} of {total}) {cpv}::{repo}"),
        );
        if !scheduler_background(&request.options, report)
            && let Some(console) = report.console.get(cpv)
        {
            out.push_str(&console.build);
        }
        out
    }

    /// PackageMerge's "Installing" status message (PackageMerge.py:32-51),
    /// the install task's output outside background mode, the world file
    /// update (Scheduler._world_atom, Scheduler.py:2820-2825) and
    /// "Completed" (PackageMerge.py:56-76).
    fn installed_lines(
        &self,
        request: &EmergeRequest,
        report: &MergeReport,
        cpv: &str,
        n: usize,
        total: usize,
    ) -> String {
        let repo = report
            .binary
            .get(cpv)
            .cloned()
            .unwrap_or_else(|| self.package_repo(cpv));
        let mut out = status_msg(
            request,
            report,
            &format!("Installing ({n} of {total}) {cpv}::{repo}"),
        );
        if !scheduler_background(&request.options, report)
            && let Some(console) = report.console.get(cpv)
        {
            out.push_str(&console.install);
        }
        for (_, atom) in report
            .world_recorded
            .iter()
            .filter(|(merged, _)| merged == cpv)
        {
            out.push_str(&status_msg(
                request,
                report,
                &format!("Recording {atom} in \"world\" favorites file..."),
            ));
        }
        out.push_str(&status_msg(
            request,
            report,
            &format!("Completed ({n} of {total}) {cpv}::{repo}"),
        ));
        out
    }

    /// Scheduler._check_manifests' status message (Scheduler.py:837-881):
    /// nothing without FEATURES strict or under --fetchonly /
    /// --fetch-all-uri (:840-845); else "Verifying ebuild manifests" once,
    /// before the first merge list package whose type_name is "ebuild"
    /// (:858-867), so a merge list of binary packages alone shows none.
    fn manifest_check_msg(&self, request: &EmergeRequest, report: &MergeReport) -> String {
        if !self
            .configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "strict")
            || request.options.fetchonly
            || request.options.fetch_all_uri
        {
            return String::new();
        }
        if report
            .merge_order
            .iter()
            .all(|cpv| report.binary.contains_key(cpv))
        {
            return String::new();
        }
        status_msg(request, report, "Verifying ebuild manifests")
    }

    /// The repository of an available package, empty when unknown.
    fn package_repo(&self, cpv: &str) -> String {
        self.available
            .metadata(cpv)
            .and_then(|metadata| metadata.repo.clone())
            .unwrap_or_default()
    }

    /// What emerge prints while it merges, after the run: the resolution
    /// preamble, then for each package the Scheduler's "Emerging",
    /// "Installing" and "Completed" lines ("(i of n) cpv::repo"), with the
    /// world file update between the last two, and post_emerge's info
    /// directory check. The job status lines a non-terminal stdout also gets
    /// are left out.
    fn render_merge_progress(&self, request: &EmergeRequest, report: &MergeReport) -> String {
        let mut out = merge_preamble(request, report);
        for cp in &report.nomerge_favorites {
            out.push_str(&format!(
                ">>> Recording {cp} in \"world\" favorites file...\n"
            ));
        }
        if report.done().is_empty() {
            // Nothing merged: only the job status display's last newline,
            // which a quiet display never writes (status_display_newline).
            out.push_str(status_display_newline(&request.options, report));
            return out;
        }
        out.push_str(&self.manifest_check_msg(request, report));
        out.push_str(&self.render_pkg_pretend(request, report));
        let total = report.total.max(report.done().len());
        out.push_str(&self.merged_progress_lines(request, report, total));
        out.push_str(status_display_newline(&request.options, report));
        out.push_str(&self.render_post_emerge(request, report));
        out
    }

    /// post_emerge after the Scheduler: the elog echo module's summary
    /// (_flush_elog_mod_echo); then, only when the vdb changed
    /// (vardbapi._pkgs_changed), chk_updated_info_files, when
    /// /usr/bin/install-info exists and FEATURES has no noinfo (an info dir
    /// that did not change needs no regeneration), and
    /// chk_updated_cfg_files(EROOT, CONFIG_PROTECT).
    fn render_post_emerge(&self, request: &EmergeRequest, report: &MergeReport) -> String {
        let mut out = render_elog_summary(&report.elog);
        if report.merged.is_empty() && report.unmerged.is_empty() {
            return out;
        }
        let noinfo = self
            .configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "noinfo");
        if !noinfo && Path::new("/usr/bin/install-info").exists() && !self.info_dirs_changed() {
            // portage/util/_info_files.py:29-32: writemsg_stdout("\n") and
            // `if portage.util.noiselimit >= 0: out.einfo(...)`, both hidden
            // under --quiet.
            let noise = self.noise_limit(&request.options);
            noise.writemsg(&mut out, "\n", 0);
            noise.writemsg(&mut out, " * GNU info directory index is up-to-date.\n", 0);
        }
        out.push_str(&crate::executor::config_protect::updated_config_notice(
            &self.eroot,
            &self.configured_tokens("CONFIG_PROTECT"),
        ));
        out
    }

    /// What emerge prints when a package fails under --keep-going
    /// (Scheduler.merge, Scheduler.py:1413-1652). A failure ends the
    /// Scheduler's pass (`_keep_scheduling` stops on a failed package);
    /// Scheduler.merge removes the failed package from the resume list and
    /// `_calc_resume_list` (:2656-2760) prints "*** Resuming merge...",
    /// runs resume_depgraph (with its timing line), and for each task it
    /// drops writes `emerge --keep-going: <cpv> dropped because it requires
    /// <atoms>` (textwrap.wrap(msg, 75), eerror with phase "other", so the
    /// lines also join the elog summary) before the next pass merges the
    /// rest, counted from 1 again. At the end: the whole log of a single
    /// failed package in background mode, the elog summary, and on stderr
    /// the list of every failed package (including the dropped ones).
    fn render_keep_going_failure(
        &self,
        request: &EmergeRequest,
        report: &MergeReport,
    ) -> (String, String) {
        let mut out = merge_preamble(request, report);
        out.push_str(&self.manifest_check_msg(request, report));
        out.push_str(&self.render_pkg_pretend(request, report));
        let params = self.resolve_params(request);
        let mut remaining = report.merge_order.clone();
        let mut total = remaining.len();
        let mut index = 0;
        let mut pass_open = false;
        // _failed_pkgs_all, and the elog messages of the dropped tasks.
        let mut failed_all: Vec<(String, Option<PathBuf>)> = Vec::new();
        let mut dropped_elog: Vec<(String, ElogEntry)> = Vec::new();
        for attempt in &report.attempts {
            index += 1;
            pass_open = true;
            remaining.retain(|cpv| *cpv != attempt.cpv);
            let cpv = &attempt.cpv;
            out.push_str(&self.emerging_lines(request, report, cpv, index, total));
            let Some(build_log) = &attempt.failed else {
                out.push_str(&self.installed_lines(request, report, cpv, index, total));
                continue;
            };
            let log_path = locate_failure_log(build_log.as_deref());
            let message = failed_pkg_msg(
                cpv,
                &crate::cli::program_name(),
                "for",
                &self.target_root(),
                log_path,
            );
            for line in message.lines() {
                out.push_str(&status_msg(
                    request,
                    report,
                    line.trim_start_matches(">>> "),
                ));
            }
            failed_all.push((cpv.clone(), log_path.map(Path::to_path_buf)));
            // The job status display ends the pass with a newline.
            out.push_str(status_display_newline(&request.options, report));
            pass_open = false;
            // "if not mergelist: break"
            if remaining.is_empty() {
                break;
            }
            out.push_str("*** Resuming merge...\n");
            if shows_dependency_spinner(&request.options) {
                out.push_str("Calculating dependencies ... done!\n");
                out.push_str("Dependency resolution took 0.00 s.\n\n");
            }
            let deep = params.deep;
            let update = params.update;
            let Ok((pruned, dropped)) =
                self.prune_resume_mergelist(&params, deep, update, remaining.clone())
            else {
                break;
            };
            for task in dropped {
                let mut msg = format!("emerge --keep-going: {}", task.cpv);
                if self.target_root() != Path::new("/") {
                    msg.push_str(&format!(
                        " for {}/",
                        self.target_root().to_string_lossy().trim_end_matches('/')
                    ));
                }
                if task.atoms.is_empty() {
                    msg.push_str(" dropped because it is masked or unavailable");
                } else {
                    msg.push_str(&format!(
                        " dropped because it requires {}",
                        crate::pyset::str_set_order(&task.atoms).join(", ")
                    ));
                }
                let lines = python_textwrap(&msg, 75);
                for line in &lines {
                    out.push_str(&format!(" * {line}\n"));
                }
                dropped_elog.push((
                    cpv.clone(),
                    ElogEntry {
                        cpv: task.cpv.clone(),
                        log_file: None,
                        messages: lines
                            .into_iter()
                            .map(|line| ("ERROR".to_string(), line))
                            .collect(),
                    },
                ));
                failed_all.push((task.cpv, None));
            }
            remaining = pruned;
            total = remaining.len();
            index = 0;
            // "if not self._mergelist: break"
            if remaining.is_empty() {
                break;
            }
        }
        if pass_open {
            out.push_str(status_display_newline(&request.options, report));
        }
        // Scheduler.merge: with one failed package in background mode, its
        // whole log (:1541-1578).
        if scheduler_background(&request.options, report)
            && let [(_, Some(log_path))] = failed_all.as_slice()
            && request.options.quiet_fail != crate::cli::YesNo::Yes
        {
            out.push_str(&read_failure_log(log_path));
        }
        // mod_echo's summary: the dropped tasks' messages follow the package
        // whose failure dropped them.
        let mut summary = report.clone();
        summary.elog = Vec::new();
        for entry in &report.elog {
            summary.elog.push(entry.clone());
            for (after, dropped) in &dropped_elog {
                if *after == entry.cpv {
                    summary.elog.push(dropped.clone());
                }
            }
        }
        for (after, dropped) in &dropped_elog {
            if !report.elog.iter().any(|entry| entry.cpv == *after) {
                summary.elog.push(dropped.clone());
            }
        }
        out.push_str(&self.render_post_emerge(request, &summary));
        // `if len(self._failed_pkgs_all) > 1 or (self._failed_pkgs_all and
        // keep_going)`: the list, on stderr (EOutput.eerror).
        let mut err = String::new();
        if !failed_all.is_empty() {
            let msg = if failed_all.len() > 1 {
                format!(
                    "The following {} packages have failed to build, install, or execute postinst:",
                    failed_all.len()
                )
            } else {
                "The following package has failed to build, install, or execute postinst:"
                    .to_string()
            };
            err.push_str(" * \n");
            for line in python_textwrap(&msg, 72) {
                err.push_str(&format!(" * {line}\n"));
            }
            err.push_str(" * \n");
            let available = self.resolver_available(request);
            for (cpv, log_path) in &failed_all {
                let mut line = format!(" {}", package_repr(self, &available, cpv, false, true));
                if log_path.is_some() {
                    line.push_str(", Log file:");
                }
                err.push_str(&format!(" * {line}\n"));
                if let Some(log_path) = log_path {
                    err.push_str(&format!(" *   '{}'\n", log_path.display()));
                }
            }
            err.push_str(" * \n");
        }
        (out, err)
    }

    /// What emerge prints when a build fails and the Scheduler stops there
    /// (no --keep-going): the progress lines of the packages merged before
    /// it, "Emerging" for the failed one, then Scheduler._task_complete's
    /// "Failed to <prog> <cpv>, Log file:" with the package's build log.
    /// In background mode (Scheduler._background_mode: --jobs above 1,
    /// --quiet or --quiet-build=y) the build output went only to that log,
    /// so Scheduler.merge, with one failed package, writes the whole log
    /// (_locate_failure_log: it exists and is not empty) to stdout after
    /// the job status display's newline. post_emerge follows, with the
    /// failed package's elog messages.
    fn render_merge_failure(&self, request: &EmergeRequest, report: &MergeReport) -> String {
        let mut out = merge_preamble(request, report);
        out.push_str(&self.manifest_check_msg(request, report));
        out.push_str(&self.render_pkg_pretend(request, report));
        let total = report.total.max(report.merged.len() + 1);
        out.push_str(&self.merged_progress_lines(request, report, total));
        if let Some(failed) = &report.failed {
            let n = report.merged.len() + 1;
            out.push_str(&self.emerging_lines(request, report, failed, n, total));
            let log_path = locate_failure_log(report.failed_log.as_deref());
            // Scheduler._build_exit: self._failed_pkg_msg(failed_pkg,
            // "emerge", "for"). The action is emerge's own name, which
            // program_name() reads from the usage banner.
            let message = failed_pkg_msg(
                failed,
                &crate::cli::program_name(),
                "for",
                &self.target_root(),
                log_path,
            );
            for line in message.lines() {
                out.push_str(&status_msg(
                    request,
                    report,
                    line.trim_start_matches(">>> "),
                ));
            }
            out.push_str(status_display_newline(&request.options, report));
            // Scheduler.merge, with one failed package in background mode:
            //
            //     log_path = self._locate_failure_log(failed_pkg)
            //     if log_path is not None:
            //         log_file = open(_unicode_encode(log_path), mode="rb")
            //         if log_path.endswith(".gz"):
            //             log_file = gzip.GzipFile(filename="", mode="rb", fileobj=log_file)
            //     if log_file is not None:
            //         for line in log_file:
            //             writemsg_level(line, noiselevel=-1)
            //
            // (writemsg_level below logging.WARNING writes to stdout.)
            if scheduler_background(&request.options, report)
                && let Some(log_path) = log_path
            {
                out.push_str(&read_failure_log(log_path));
            }
        }
        out.push_str(&self.render_post_emerge(request, report));
        out
    }

    /// Scheduler._emit_pkg_pretend_result for each pkg_pretend, in mergelist
    /// order: the "Running pre-merge checks for <cpv>" status message, the
    /// phase's output, and for a failed one _record_pkg_failure's
    /// _failed_pkg_msg (Scheduler.py:1008-1034, 1083-1086, 1352-1366).
    fn render_pkg_pretend(&self, request: &EmergeRequest, report: &MergeReport) -> String {
        let mut out = String::new();
        for result in &report.pretended {
            out.push_str(&status_msg(
                request,
                report,
                &format!("Running pre-merge checks for {}", result.cpv),
            ));
            out.push_str(&result.output);
            if let Some(log) = &result.failed {
                let message = failed_pkg_msg(
                    &result.cpv,
                    &crate::cli::program_name(),
                    "for",
                    &self.target_root(),
                    locate_failure_log(log.as_deref()),
                );
                for line in message.lines() {
                    out.push_str(&status_msg(
                        request,
                        report,
                        line.trim_start_matches(">>> "),
                    ));
                }
            }
        }
        out
    }

    /// What emerge prints when a pkg_pretend fails (no --keep-going):
    /// Scheduler._merge returns _run_pkg_pretend's FAILURE before any task
    /// starts (Scheduler.py:1968-1969), so after the manifest check come
    /// only the pretend results; then Scheduler.merge, in background mode
    /// with one failed package, writes its whole log (:1541-1578), and
    /// post_emerge follows. The job status display never started, so no
    /// newline precedes the log.
    fn render_pretend_failure(&self, request: &EmergeRequest, report: &MergeReport) -> String {
        let mut out = merge_preamble(request, report);
        out.push_str(&self.manifest_check_msg(request, report));
        out.push_str(&self.render_pkg_pretend(request, report));
        let failed: Vec<&PretendResult> = report
            .pretended
            .iter()
            .filter(|result| result.failed.is_some())
            .collect();
        if scheduler_background(&request.options, report)
            && let [result] = failed.as_slice()
            && let Some(log_path) =
                locate_failure_log(result.failed.as_ref().and_then(Option::as_deref))
        {
            out.push_str(&read_failure_log(log_path));
        }
        out.push_str(&self.render_post_emerge(request, report));
        out
    }

    /// Whether an info directory holds files to index (chk_updated_info_files
    /// compares its mtime with the last run's; a fresh one has none).
    fn info_dirs_changed(&self) -> bool {
        self.info_directories().iter().any(|dir| {
            std::fs::read_dir(dir).is_ok_and(|entries| {
                entries.filter_map(Result::ok).any(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    !name.starts_with('.') && !name.starts_with("dir")
                })
            })
        })
    }

    fn changed_deps_report(&self, request: &EmergeRequest) -> String {
        if !request.options.changed_deps_report.is_yes()
            || request.options.changed_deps.is_yes()
            || request.options.dynamic_deps != crate::cli::YesNo::No
        {
            return String::new();
        }
        let mut baseline_request = request.clone();
        baseline_request.options.changed_deps_report = crate::cli::YesNo::No;
        let baseline = self.resolve(&baseline_request);
        if baseline.error.is_some() {
            return String::new();
        }
        let baseline: HashSet<String> = baseline.mergelist.into_iter().collect();
        let mut probe = baseline_request;
        probe.options.changed_deps = crate::cli::YesNo::Yes;
        let changed = self.resolve(&probe);
        if changed.error.is_some() {
            return String::new();
        }
        let packages = changed
            .mergelist
            .into_iter()
            .filter(|cpv| self.installed.metadata(cpv).is_some() && !baseline.contains(cpv))
            .collect::<Vec<_>>();
        if packages.is_empty() {
            return String::new();
        }
        let mut output =
            String::from("\n!!! Detected ebuild dependency change(s) without revision bump:\n\n");
        for cpv in packages {
            let repo = self
                .installed
                .metadata(&cpv)
                .and_then(|metadata| metadata.repo.as_deref())
                .unwrap_or("unknown");
            output.push_str(&format!("    {cpv}::{repo}\n"));
        }
        output
    }

    /// `_resolve`'s --autounmask-continue step (depgraph.py:5801-5819).
    /// When autounmask changes are all that is left (`_have_autounmask_changes`,
    /// after every other failure returned) and --pretend is not given,
    /// `_display_autounmask(autounmask_continue=True)` displays the changes
    /// and writes them without CONFIG_PROTECT (:11135, :11161); when that
    /// wrote, _resolve succeeds and action_build reloads the config
    /// (`_reload_config`, actions.py:330-335) and goes on to merge. When it
    /// did not (a problem, or No to --ask), _resolve fails and
    /// display_problems shows the rest (actions.py:342-345).
    fn continue_autounmask(&self, request: &EmergeRequest) -> ContinuedAutounmask {
        let options = &request.options;
        if !options.autounmask_continue.is_yes()
            || options.pretend
            || options.autounmask_displayed
            || is_empty_resume_request(request)
        {
            return ContinuedAutounmask::NotApplicable;
        }
        let started = std::time::Instant::now();
        let resolution = self.resolve_with_autounmask_use(request);
        if !matches!(
            resolution.0.outcome.error,
            None | Some(ResolveFailure::AutounmaskRequired | ResolveFailure::AutounmaskUseRequired)
        ) {
            return ContinuedAutounmask::NotApplicable;
        }
        let params = self
            .resolve_params(request)
            .with_use_overrides(&resolution.2);
        let messages = autounmask_messages(request, self, &params, &resolution.0, &resolution.1);
        if messages == AutounmaskMessages::default() {
            return ContinuedAutounmask::NotApplicable;
        }
        let shown = self.display_autounmask_messages(request, &messages, true);
        let mut displayed = request.clone();
        displayed.options.autounmask_displayed = true;
        let (stdout, stderr, _) = self.pretend_streams_planned(&displayed, started, resolution);
        if shown.written {
            // The merge list _display_autounmask's _show_merge_list
            // displayed (:10842), inside the spinner's "Calculating
            // dependencies ..." of this resolution.
            return ContinuedAutounmask::Written {
                merge_list: strip_resolution_preamble(&displayed, &stdout).to_string(),
                request: Box::new(displayed),
                stderr: shown.stderr,
            };
        }
        ContinuedAutounmask::NotWritten {
            stdout,
            stderr: shown.stderr + &stderr,
        }
    }

    /// `_reload_config` (actions.py:133-160, `load_emerge_config` again): the
    /// session loaded again from the same roots and calling environment, so
    /// it reads the config files --autounmask-continue wrote.
    fn reloaded(&self) -> Result<Session, SessionError> {
        Ok(Session::load_with_depcachedir(
            &self.config_root,
            &self.eroot,
            &self.eprefix,
            self.calling_environment
                .get("PORTAGE_DEPCACHEDIR")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
        )?
        .with_calling_environment(self.calling_environment.clone()))
    }

    fn autounmask_only_action(&self, request: &EmergeRequest) -> String {
        let (resolved, _, _) = self.resolve_with_autounmask_use(request);
        let outcome = resolved.outcome.clone();
        let mut output = render_plan(request, &outcome, self);
        // `if "--autounmask-only" in myopts: mydepgraph.display_problems()`
        // (actions.py:337-338), whose _display_autounmask lists the changes
        // and, under --autounmask-write, writes them.
        let autounmask = self.display_unmask_changes(request, &resolved);
        output.push_str(&autounmask.stderr);
        output.push_str(&autounmask.stdout);
        output
    }

    /// Dispatches a parsed request to the matching action renderer, returning
    /// the report text.
    pub fn dispatch(&self, request: &EmergeRequest) -> String {
        let (stdout, stderr) = self.dispatch_streams(request);
        stdout + &stderr
    }

    /// Dispatches a request, returning what emerge writes to stdout and to
    /// stderr separately.
    pub fn dispatch_streams(&self, request: &EmergeRequest) -> (String, String) {
        let (stdout, stderr, _) = self.dispatch_streams_status(request);
        (stdout, stderr)
    }

    /// Like `dispatch_streams`, plus the exit status when the action decides
    /// it itself (`None`: the caller derives it from the output).
    pub fn dispatch_streams_status(
        &self,
        request: &EmergeRequest,
    ) -> (String, String, Option<i32>) {
        if let Some((stdout, stderr, status)) = self.run_action_prechecks(request) {
            return (stdout, stderr, Some(status));
        }
        self.dispatch_checked_streams_status(request)
    }

    /// run_action's checks that end emerge before any action runs, in
    /// source order (actions.py:4129-4198, :4378-4384): what they write to
    /// stdout and stderr and the exit status, or `None` to go on.
    pub fn run_action_prechecks(&self, request: &EmergeRequest) -> Option<(String, String, i32)> {
        run_action_prechecks(request, || self.configured_set_names())
    }

    /// [`Self::dispatch_streams_status`] once [`Self::run_action_prechecks`]
    /// passed.
    pub fn dispatch_checked_streams_status(
        &self,
        request: &EmergeRequest,
    ) -> (String, String, Option<i32>) {
        let populate_warnings = self.run_action_populate_bintree(request);
        let (stdout, stderr, status) = self.dispatch_after_prechecks(request);
        (stdout, format!("{populate_warnings}{stderr}"), status)
    }

    /// run_action's bintree.populate (actions.py:3997-4035): for a merge or
    /// a search with --usepkg (which --usepkgonly and --getbinpkg imply,
    /// :3991-3995), before the action runs, so what it writes comes first.
    /// Only its warnings are kept here; the resolution reads the packages
    /// again and reports a failure itself.
    fn run_action_populate_bintree(&self, request: &EmergeRequest) -> String {
        if !matches!(request.action, EmergeAction::Merge | EmergeAction::Search)
            || !request.options.usepkg
        {
            return String::new();
        }
        crate::session_binpkg::binary_candidates(
            self,
            request.options.getbinpkg.is_yes(),
            self.binary_signature_policy(),
            request.options.pretend,
        )
        .map(|populated| populated.warnings)
        .unwrap_or_default()
    }

    fn dispatch_after_prechecks(&self, request: &EmergeRequest) -> (String, String, Option<i32>) {
        if request.action.depclean_checks_arguments(&request.options) {
            // action_uninstall checks the arguments (ignore_missing_eq is
            // False for depclean and prune) and passes valid_atoms on to
            // action_depclean.
            match self.uninstall_arguments(&request.raw_targets, false) {
                UninstallArguments::Atoms(arguments) => {
                    let (stdout, stderr, status) =
                        self.depclean_pretend_streams(request, &arguments);
                    return (stdout, stderr, Some(status));
                }
                UninstallArguments::Abort(problem) => return (String::new(), problem, Some(1)),
                UninstallArguments::Unported => {}
            }
        }
        // A real unmerge under --ask keeps the confirmation path below.
        // action_uninstall unmerges for "unmerge" and for "prune" with
        // --nodeps (actions.py:2956-2969).
        if (request.action == EmergeAction::Unmerge
            || (request.action == EmergeAction::Prune && request.options.nodeps))
            && request.options.sync_submodule.is_empty()
            && (request.options.pretend || !request.options.ask.is_yes())
            && let Some((stdout, stderr, failed)) = self.unmerge_pretend_streams(request)
        {
            return (stdout, stderr, Some(i32::from(failed)));
        }
        self.dispatch_streams_unchecked(request)
    }

    fn dispatch_streams_unchecked(&self, request: &EmergeRequest) -> (String, String, Option<i32>) {
        if !request.options.pretend
            && request.options.package_moves != crate::cli::YesNo::No
            && !matches!(
                request.action,
                EmergeAction::Help
                    | EmergeAction::Info
                    | EmergeAction::Sync
                    | EmergeAction::Version
            )
        {
            match self.apply_global_updates() {
                Ok(0) => {}
                Ok(count) => {
                    let out = format!(">>> Applied {count} global update command(s).\n");
                    return match self.refreshed_installed() {
                        Ok(session) => {
                            let (stdout, stderr, code) = session.dispatch_action_streams(request);
                            (out + &stdout, stderr, code)
                        }
                        Err(error) => (
                            out + &format!("!!! Global update error: {error}\n"),
                            String::new(),
                            None,
                        ),
                    };
                }
                Err(error) => {
                    return (
                        format!("!!! Global update error: {error}\n"),
                        String::new(),
                        None,
                    );
                }
            }
        }
        self.dispatch_action_streams(request)
    }

    fn dispatch_action_streams(&self, request: &EmergeRequest) -> (String, String, Option<i32>) {
        if matches!(
            request.action,
            EmergeAction::Depclean
                | EmergeAction::Prune
                | EmergeAction::Unmerge
                | EmergeAction::Deselect
        ) {
            // A bare depclean prints its warning banner before this check.
            let checks_sets = request.action == EmergeAction::Prune
                || (request.action == EmergeAction::Depclean
                    && request
                        .raw_targets
                        .iter()
                        .chain(&request.sets)
                        .next()
                        .is_some());
            if checks_sets && let Some(problem) = self.removal_set_configuration_problem() {
                return (String::new(), problem, None);
            }
            if request.action == EmergeAction::Deselect {
                if request.options.sync_submodule.is_empty() {
                    return match self.deselect_arguments(request) {
                        Ok(arguments) => (
                            self.deselect_action(request, &arguments),
                            String::new(),
                            None,
                        ),
                        Err(problem) => (String::new(), problem, Some(1)),
                    };
                }
            } else if let Some(problem) = self.ambiguous_installed_target(request) {
                return (String::new(), problem, None);
            }
        }
        if request.action == EmergeAction::Search && request.options.sync_submodule.is_empty() {
            let (stdout, stderr) = self.search_streams(request);
            (stdout, stderr, None)
        } else if request.action == EmergeAction::Merge && request.options.sync_submodule.is_empty()
        {
            self.merge_action_streams(request)
        } else if request.action == EmergeAction::Sync {
            let (stdout, stderr, status) = self.sync_action_configured(request);
            (stdout, stderr, Some(status))
        } else {
            (self.dispatch_action(request), String::new(), None)
        }
    }

    /// actions.py `action_uninstall` runs `dep_expand(x, mydb=vardb)` on each
    /// argument: for one without a category, `orig_dep` with its package
    /// name replaced by cpv_expand's key (dep_expand.py:57-58, see
    /// [`Self::installed_cpv_expand`]; its AmbiguousPackageName was reported
    /// before). With no key cpv_expand gives `null/<pn>`; the target is
    /// left as is then, as unmerge.py:233 prints it without `null/` and
    /// [`Self::removal_argument_atoms`] puts `null/` back.
    pub(crate) fn expand_installed_short_name(&self, target: &str) -> String {
        let Some((orig_dep, atom)) = crate::atom::dep_expand_null_atom(target) else {
            return target.to_string();
        };
        match self.installed_cpv_expand(&atom.package) {
            Ok(Some(key)) => orig_dep.replacen(&atom.package, &key, 1),
            _ => target.to_string(),
        }
    }

    /// cpv_expand.py:59-100 over the vardb for a package name `myp` without
    /// a category: every installed category (`dbapi.categories`, sorted,
    /// dbapi/__init__.py:48) whose `cat/myp` has packages is a match. More
    /// than one match is AmbiguousPackageName (`Err` with the matches,
    /// :72-88) unless one of them is in acct-group/, acct-user/ or
    /// virtual/; then the key is the last other match (:75-83), if any. One
    /// match is the key (:89-90). With no key, the first provider of
    /// get_virts_p()[myp] is (:92-97), else `Ok(None)`: `null/` (:99-100).
    fn installed_cpv_expand(&self, myp: &str) -> Result<Option<String>, Vec<String>> {
        let matches: Vec<String> = self
            .installed
            .cpv_all()
            .into_iter()
            .map(|cpv| crate::version::split_cpv(&cpv).0)
            .filter(|cp| cp.split_once('/').is_some_and(|(_, pn)| pn == myp))
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();
        let mut mykey = None;
        if matches.len() > 1 {
            let mut virtual_name_collision = false;
            for x in &matches {
                if !["acct-group/", "acct-user/", "virtual/"]
                    .iter()
                    .any(|prefix| x.starts_with(prefix))
                {
                    mykey = Some(x.clone());
                } else {
                    virtual_name_collision = true;
                }
            }
            if !virtual_name_collision {
                return Err(matches);
            }
        } else if let [only] = matches.as_slice() {
            mykey = Some(only.clone());
        }
        if mykey.is_none() {
            mykey = self.profile_virts_p(myp);
        }
        Ok(mykey)
    }

    /// `post_emerge` after the vdb changed: the news update (FEATURES news),
    /// then chk_updated_info_files' "GNU info directory index is
    /// up-to-date." when /usr/bin/install-info exists and FEATURES has no
    /// noinfo.
    pub(crate) fn post_emerge_report(&self, request: &EmergeRequest, vdb_changed: bool) -> String {
        let mut out = String::new();
        if !vdb_changed {
            return out;
        }
        let features = self.configured_tokens("FEATURES");
        if !features.iter().any(|feature| feature == "noinfo")
            && Path::new("/usr/bin/install-info").exists()
            && !self.info_dirs_changed()
            && !request.options.quiet.is_yes()
        {
            out.push_str("\n * GNU info directory index is up-to-date.\n");
        }
        out.push_str(&self.run_action_news());
        out
    }

    /// `action_uninstall`'s argument check (_emerge/actions.py), which
    /// run_action reaches for "clean", "depclean", "deselect", "prune",
    /// "unmerge" and "rage-clean" ("Ensure atoms are valid before calling
    /// unmerge()"). For each argument in order:
    /// `is_valid_package_atom(x, allow_repo=True)`, or with
    /// `ignore_missing_eq` (`action in ("clean", "rage-clean", "unmerge")`)
    /// `is_valid_package_atom("=" + x)`; `dep_expand`'s
    /// `AmbiguousPackageName` and a USE conditional abort. An absolute path
    /// argument (`x.startswith(os.sep)`) outside EROOT aborts with "does not
    /// start with $EROOT."; one inside goes to the owner lookup, which is
    /// not ported (`Unported`). Anything else is tried as a wildcard atom
    /// (`Atom(x, allow_repo=True, allow_wildcard=True)`) standing for the
    /// installed cps it matches; one that does not parse aborts with "'x' is
    /// not a valid package atom.". Every abort returns 1, and so does
    /// `files and not valid_atoms`, silently.
    pub(crate) fn uninstall_arguments(
        &self,
        files: &[String],
        ignore_missing_eq: bool,
    ) -> UninstallArguments {
        let mut valid_atoms: Vec<String> = Vec::new();
        for argument in files {
            // Tried first, though action_uninstall's else branch holds it: a
            // wildcard atom is neither a valid plain atom nor a path.
            if let Some(expanded) = self.expand_installed_wildcard(argument) {
                valid_atoms.extend(expanded);
                continue;
            }
            let atom_text = if crate::atom::is_valid_package_atom(argument, true) {
                argument.clone()
            } else if uninstall_dep_expands(argument, ignore_missing_eq) {
                format!("={argument}")
            } else if argument.starts_with('/') {
                // `elif x.startswith(os.sep)` (actions.py:2822-2832): only an
                // absolute path is an owner lookup ("./x" is no atom and
                // falls through to "not a valid package atom"), and one
                // outside EROOT (which ends in os.sep) aborts.
                let eroot = format!("{}/", self.eroot.to_string_lossy().trim_end_matches('/'));
                if !argument.starts_with(&eroot) {
                    return UninstallArguments::Abort(format!(
                        "!!! '{argument}' does not start with $EROOT.\n"
                    ));
                }
                // Owner lookups (iter_owners) are not ported.
                return UninstallArguments::Unported;
            } else {
                return UninstallArguments::Abort(format!(
                    "!!! '{argument}' is not a valid package atom.\n\
                     !!! Please check ebuild(5) for full details.\n"
                ));
            };
            // dep_expand(x, mydb=vardb) raises AmbiguousPackageName for any
            // argument without a category, operator, slot or USE dep included.
            if let Some(problem) = self.ambiguous_installed_name(argument) {
                return UninstallArguments::Abort(problem);
            }
            if crate::atom::parse_package_atom(&atom_text, true)
                .is_some_and(|atom| atom.has_use_conditional())
            {
                return UninstallArguments::Abort(format!(
                    "\n\n!!! '{argument}' contains a conditional which is not allowed.\n\
                     !!! Please check ebuild(5) for full details.\n"
                ));
            }
            valid_atoms.push(atom_text);
        }
        if !files.is_empty() && valid_atoms.is_empty() {
            return UninstallArguments::Abort(String::new());
        }
        UninstallArguments::Atoms(valid_atoms)
    }

    /// A `cat/pkg` wildcard argument (`Atom(x, allow_wildcard=True)`, no
    /// operator) as the unmerge arguments it stands for: the argument with
    /// its wildcard cp replaced by each installed cp that has a match.
    /// `None` when the argument is no wildcard atom.
    fn expand_installed_wildcard(&self, argument: &str) -> Option<Vec<String>> {
        let atom = Atom::parse_with_options(
            argument,
            AtomParseOptions {
                allow_wildcard: true,
                allow_repo: true,
            },
        )
        .ok()?;
        if !(atom.category.contains('*') || atom.package.contains('*'))
            || atom.operator.is_some()
            || atom.blocker.is_some()
        {
            return None;
        }
        let suffix = &argument[argument.find([':', '[']).unwrap_or(argument.len())..];
        let mut cps: Vec<String> = Vec::new();
        for cpv in self.installed.match_atom(&atom) {
            let cp = crate::version::split_cpv(&cpv).0;
            if !cps.contains(&cp) {
                cps.push(cp);
            }
        }
        Some(cps.into_iter().map(|cp| format!("{cp}{suffix}")).collect())
    }

    /// Runs a merge action, keeping emerge's split between the report on
    /// stdout and the resolution problems it writes to stderr, plus the exit
    /// status when the action decides it (`None`: derived from the output).
    /// run_action's merge branch: without --pretend the news check runs
    /// before action_build ("GLEP 42 says to display news *after* an emerge
    /// --pretend", actions.py:4536-4560), so its output comes first, before
    /// action_build's own chk_updated_cfg_files. With --pretend, post_emerge
    /// shows the news after the display (post_emerge.py:112-117).
    fn merge_action_streams(&self, request: &EmergeRequest) -> (String, String, Option<i32>) {
        let mut news = if request.options.pretend {
            String::new()
        } else {
            self.run_action_news()
        };
        if request.options.ask.is_yes() && !request.options.pretend {
            // The --ask path prints its pretend display before it returns.
            print!("{news}");
            news.clear();
        }
        let (stdout, stderr, status) = self.merge_action_streams_inner(request);
        (news + &stdout, stderr, status)
    }

    /// `chk_updated_cfg_files(EROOT, ["/etc/portage"])`, which action_build
    /// runs first.
    fn updated_config_notice(&self) -> String {
        crate::executor::config_protect::updated_config_notice(
            &self.eroot,
            &["/etc/portage".to_string()],
        )
    }

    /// A real `--resume` merge. Dropping tasks from the resume list is not a
    /// failure: action_build writes its report to stderr and goes on with
    /// the rest, so the merge's own outcome (MergeReport.failed or an
    /// error) decides the exit status. An UnsatisfiedResumeDep that
    /// resume_depgraph re-raises makes action_build print its report after
    /// the spinner's timing line and return 1 before anything merges.
    fn resume_merge_streams(&self, request: &EmergeRequest) -> (String, String, Option<i32>) {
        match self.resume_plan(request) {
            Ok(ResumePlan::Loaded { .. }) => {}
            Ok(ResumePlan::Unsatisfied(deps)) => {
                let stats = ResolutionStats {
                    resume: true,
                    ..ResolutionStats::default()
                };
                return (
                    resolution_preamble(request, stats),
                    render_unsatisfied_resume(self, &deps),
                    Some(1),
                );
            }
            Err(err) => return (format!("!!! {err}\n"), String::new(), Some(1)),
        }
        let (stdout, stderr, failed) = self.execute_merge_request_streams(request);
        (stdout, stderr, Some(i32::from(failed)))
    }

    fn merge_action_streams_inner(&self, request: &EmergeRequest) -> (String, String, Option<i32>) {
        let mut status = None;
        let mut stderr = String::new();
        let mut execute = |request: &EmergeRequest| {
            let (stdout, merge_stderr, failed) = self.execute_merge_request_streams(request);
            // action_build returns the Scheduler's result (or 1 when the
            // resolution failed), so the merge itself decides the status;
            // re-resolving without its binary packages would not.
            status = Some(i32::from(failed));
            stderr = merge_stderr;
            stdout
        };
        let stdout = if request.options.autounmask_only.is_yes() {
            let unsupported = self.unsupported_merge_options(request, false);
            if unsupported.is_empty() {
                self.with_pretend_news(request, self.autounmask_only_action(request))
            } else {
                format!(
                    "!!! The following merge option(s) are parsed but not yet wired for execution: {}\n",
                    unsupported.join(", ")
                )
            }
        } else if is_empty_resume_request(request) && self.saved_resume_is_empty() {
            // post_emerge's news check runs even when action_build finds
            // nothing to resume.
            self.with_pretend_news(request, nothing_to_resume())
        } else if let Some(report) = self.resume_fetch_report(request) {
            report
        } else if is_resume_pretend_request(request) {
            return self.resume_pretend_streams(request);
        } else if is_resume_local_binary_request(request) {
            return self.resume_merge_streams(request);
        } else if is_empty_resume_request(request) {
            let unsupported =
                unsupported_resume_merge_options(&request.options, self.installed.is_empty());
            if unsupported.is_empty() {
                return self.resume_merge_streams(request);
            } else {
                format!(
                    "!!! The following merge option(s) are parsed but not yet wired for execution: {}\n",
                    unsupported.join(", ")
                )
            }
        } else if request.options.pretend {
            let unsupported = session_option_unwired(&request.options);
            if unsupported.is_empty() {
                let (stdout, stderr, status) = self.pretend_streams_status(request);
                return (stdout, stderr, Some(status));
            } else {
                format!(
                    "!!! The following merge option(s) are parsed but not yet wired for execution: {}\n",
                    unsupported.join(", ")
                )
            }
        } else if request.options.ask.is_yes() {
            // run_action_prechecks already refused --ask without a terminal.
            let unsupported = self.unsupported_merge_options(request, true);
            if !unsupported.is_empty() {
                return (
                    format!(
                        "!!! The following merge option(s) are parsed but not yet wired for execution: {}\n",
                        unsupported.join(", ")
                    ),
                    String::new(),
                    None,
                );
            }
            print!("{}", self.pretend(request));
            match ask_user_to_continue(request) {
                Ok(true) => execute(request),
                Ok(false) => "\nQuitting.\n".to_string(),
                Err(err) => format!("!!! {err}\n"),
            }
        } else {
            let unsupported = self.unsupported_merge_options(request, false);
            if unsupported.is_empty() {
                execute(request)
            } else {
                format!(
                    "!!! The following merge option(s) are parsed but not yet wired for execution: {}\n",
                    unsupported.join(", ")
                )
            }
        };
        (stdout, stderr, status)
    }

    fn dispatch_action(&self, request: &EmergeRequest) -> String {
        if request.action != EmergeAction::Sync && !request.options.sync_submodule.is_empty() {
            return "!!! --sync-submodule is only valid with --sync.\n".to_string();
        }
        if request.options.ask.is_yes()
            && !request.options.pretend
            && matches!(
                request.action,
                EmergeAction::Depclean
                    | EmergeAction::Deselect
                    | EmergeAction::Unmerge
                    | EmergeAction::Prune
                    | EmergeAction::Clean
                    | EmergeAction::RageClean
            )
        {
            // run_action_prechecks already refused --ask without a terminal.
            match ask_user_to_continue(request) {
                Ok(true) => {}
                Ok(false) => return "\nQuitting.\n".to_string(),
                Err(err) => return format!("!!! {err}\n"),
            }
        }
        match request.action {
            EmergeAction::Merge => {
                let (stdout, stderr, _) = self.merge_action_streams(request);
                stdout + &stderr
            }
            EmergeAction::Search => {
                let (stdout, stderr) = self.search_streams(request);
                stdout + &stderr
            }
            EmergeAction::Depclean if request.options.pretend => self.depclean_report(request),
            EmergeAction::Depclean => render_removal(self.depclean_action(request), "removed"),
            EmergeAction::Deselect => match self.deselect_arguments(request) {
                Ok(arguments) => self.deselect_action(request, &arguments),
                Err(problem) => problem,
            },
            EmergeAction::ListSets => self.list_sets(),
            EmergeAction::Info => self.info(),
            EmergeAction::Version => version_banner(),
            EmergeAction::Moo => MOO.to_string(),
            EmergeAction::Sync => self.sync_action_configured(request).0,
            EmergeAction::Regen | EmergeAction::Metadata => self.regen_action(),
            EmergeAction::Config => {
                // Run pkg_config via the real process spawner against the vdb's
                // ebuild for each installed target.
                let mut spawner = crate::executor::CommandSpawner::new("ebuild.sh");
                self.config_action(&request.raw_targets, &mut spawner)
            }
            EmergeAction::Unmerge if request.options.pretend => {
                render_removal_preview(&self.unmerge_candidates(&request.raw_targets))
            }
            EmergeAction::Unmerge => render_removal(
                self.unmerge_action_with_deselect(
                    &request.raw_targets,
                    request.options.deselect != crate::cli::YesNo::No,
                    &mut Vec::new(),
                ),
                "unmerged",
            ),
            EmergeAction::Clean | EmergeAction::RageClean if request.options.pretend => {
                render_removal_preview(&self.clean_list())
            }
            EmergeAction::Clean | EmergeAction::RageClean => {
                render_removal(self.clean_action(), "cleaned")
            }
            EmergeAction::Prune if request.options.pretend => {
                render_removal_preview(&self.prune_list())
            }
            EmergeAction::Prune => render_removal(self.prune_action(), "pruned"),
            EmergeAction::CheckNews => match self.news_counts() {
                Ok(counts) => {
                    crate::news::render_check_news(&counts, request.options.quiet.is_yes())
                }
                Err(error) => format!("!!! News update failed: {error}\n"),
            },
            other => format!("Action {other:?} is not yet implemented.\n"),
        }
    }

    fn refreshed_installed(&self) -> Result<Self, SessionError> {
        let root = if self.has_target_root() {
            RootRole::Target
        } else {
            RootRole::Running
        };
        let installed = crate::vardb::load(crate::vardb::vdb_path(&self.eroot))
            .map(|db| package_db_for_root(db, root, crate::dbapi::DbKind::Installed))
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
        Ok(Self {
            config_root: self.config_root.clone(),
            eroot: self.eroot.clone(),
            eprefix: self.eprefix.clone(),
            variables: self.variables.clone(),
            calling_environment: self.calling_environment.clone(),
            available: self.available.clone(),
            installed,
            profile: self.profile.clone(),
            repos: self.repos.clone(),
        })
    }

    fn unsupported_merge_options(
        &self,
        request: &EmergeRequest,
        ignore_ask: bool,
    ) -> Vec<&'static str> {
        let mut unsupported =
            unsupported_real_merge_options(&request.options, self.installed.is_empty());
        if ignore_ask {
            unsupported.retain(|option| *option != "--ask");
        }
        if self.merge_options_unobservable(request) {
            unsupported.retain(|option| *option != "--complete-graph");
        }
        unsupported
    }

    fn merge_options_unobservable(&self, request: &EmergeRequest) -> bool {
        let outcome = self.resolve(request);
        outcome.error.is_none() && outcome.mergelist.is_empty()
    }

    /// Port of `emerge --sync`: syncs each configured repository that has a
    /// `sync-type`/`sync-uri`, through an injectable [`crate::sync::SyncBackend`]
    /// so tests run without network. Renders emerge's per-repo banner and
    /// reports per-repository success/failure.
    pub fn sync_action(&self, backend: &mut dyn crate::sync::SyncBackend) -> String {
        use crate::sync::{SyncConfig, SyncType};
        let mut out = String::new();
        let mut synced = 0usize;
        let mut failed = 0usize;

        for repo in &self.repos {
            // Only repos with a sync source are synced (matches emerge).
            let Some(uri) = &repo.sync_uri else {
                continue;
            };
            let sync_type = match repo.sync_type.as_deref() {
                Some("rsync") => SyncType::Rsync,
                Some("git") => SyncType::Git,
                Some("webrsync") => SyncType::WebRsync,
                _ => SyncType::Local,
            };
            out.push_str(&format!(
                ">>> Syncing repository '{}' into '{}'...\n",
                repo.name,
                repo.location.display()
            ));
            let config = SyncConfig {
                name: repo.name.clone(),
                location: repo.location.clone(),
                uri: uri.clone(),
                sync_type,
            };
            match backend.sync(&config) {
                Ok(outcome) => {
                    synced += 1;
                    if outcome.updated {
                        out.push_str(&format!(
                            ">>> Repository '{}' updated ({} file(s) changed).\n",
                            repo.name,
                            outcome.changed_files.len()
                        ));
                    } else {
                        out.push_str(&format!(
                            ">>> Repository '{}' is already up to date.\n",
                            repo.name
                        ));
                    }
                }
                Err(err) => {
                    failed += 1;
                    out.push_str(&format!("!!! Sync error in '{}': {err}\n", repo.name));
                }
            }
        }

        if synced > 0 && self.append_global_update_report(&mut out) {
            failed += 1;
        }

        if synced == 0 && failed == 0 {
            out.push_str("No repositories with a configured sync source.\n");
        } else {
            out.push_str(&format!("\nActions: {synced} synced, {failed} failed.\n"));
        }
        out
    }

    /// `action_sync`: the stdout and the exit status (`os.EX_OK if success
    /// else 1`).
    fn sync_action_configured(&self, request: &EmergeRequest) -> (String, String, i32) {
        use crate::sync::{SyncConfig, SyncDispatcher, SyncOptions, SyncType};

        let mut out = String::new();
        let mut err = String::new();
        let repo_options = load_repo_option_maps(&self.config_root);
        // action_sync: return_messages = "--quiet" not in emerge_config.opts
        let return_messages = !request.options.quiet.is_yes();
        let selected = match self.selected_sync_repositories(request) {
            Ok(selected) => selected,
            Err(error) => {
                // Without return_messages SyncRepos.repo returns
                // `(False, None)`, so nothing is printed. With it,
                // `print_results(msgs)` prints the one message on stdout.
                if return_messages {
                    out.push_str(&format!("{error}\n"));
                }
                return (out, err, 1);
            }
        };
        // SyncRepos._sync (portage/emaint/modules/sync/sync.py:198-267).
        let mut msgs = Vec::new();
        if selected.is_empty() {
            if return_messages {
                out.push_str("Nothing to sync... returning\n");
            }
            return (out, err, 0);
        }
        // adjust_config sets PORTAGE_QUIET=1 for --quiet
        // (_emerge/actions.py:3053-3055); make.conf can set it too.
        let portage_quiet = self.portage_quiet(&request.options);
        // run_action: --quiet sets portage.util.noiselimit = -1 unless
        // PORTAGE_DEBUG=1 resets it (_emerge/actions.py:4178-4203), which
        // hides writemsg_level's default-level messages.
        let silent = self.noise_limit(&request.options).0 < 0;
        let mut finished = Vec::new();
        let mut jobs = Vec::new();
        for (index, repo) in selected.iter().copied().enumerate() {
            let uri = repo
                .sync_uri
                .as_ref()
                .expect("selected repositories have a sync URI");
            let type_name = repo.sync_type.as_deref().unwrap_or("local");
            let Ok(sync_type) = type_name.parse::<SyncType>() else {
                // SyncManager.sync returns this message, which
                // SyncScheduler._task_exit adds to msgs, with exitcode 1
                // (portage/sync/controller.py:134-141).
                msgs.push(format!(
                    "\nERROR: Sync module '{type_name}' is not an installed/known type'\n"
                ));
                finished.push((
                    repo.name.clone(),
                    ConfiguredSyncResult::failed(String::new()),
                ));
                continue;
            };
            let config = SyncConfig {
                name: repo.name.clone(),
                location: repo.location.clone(),
                uri: uri.clone(),
                sync_type,
            };
            let options =
                match self.configured_sync_options(request, repo, sync_type, &repo_options) {
                    Ok(options) => options,
                    Err(error) => {
                        finished.push((
                            repo.name.clone(),
                            ConfiguredSyncResult::failed(format!("!!! {error}\n")),
                        ));
                        continue;
                    }
                };
            let git = (sync_type == SyncType::Git).then(|| {
                let setting =
                    |key: &str| repo_option(&repo_options, &repo.name, key).map(str::to_string);
                // RepoConfig.sync_depth / clone_depth, which CheckGitConfig
                // checks are numbers (portage/sync/modules/git/__init__.py).
                let depth = |key: &str| setting(key).and_then(|value| value.trim().parse().ok());
                crate::sync::GitRepoSettings {
                    sync_depth: depth("sync-depth"),
                    clone_depth: depth("clone-depth"),
                    clone_extra_opts: setting("sync-git-clone-extra-opts"),
                    pull_extra_opts: setting("sync-git-pull-extra-opts"),
                    env: setting("sync-git-env"),
                    clone_env: setting("sync-git-clone-env"),
                    pull_env: setting("sync-git-pull-env"),
                    verify_max_age_days: setting("sync-git-verify-max-age-days"),
                    quiet: portage_quiet,
                    silent,
                    verbose: request.options.verbose,
                }
            });
            jobs.push(ConfiguredSyncJob {
                index,
                name: repo.name.clone(),
                masters: repo.masters.clone(),
                config,
                options,
                git,
                eroot: self.eroot.clone(),
                silent,
            });
        }
        let parallel = self
            .configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "parallel-fetch");
        let max_jobs = if parallel {
            requested_job_count(&request.options)
        } else {
            1
        };
        finished.extend(
            run_configured_sync_jobs(jobs, max_jobs)
                .into_iter()
                .map(|(index, result)| (selected[index].name.clone(), result)),
        );

        // Each repository's output, in the order the syncs finished.
        let mut success = true;
        for (_, result) in &finished {
            out.push_str(&result.stdout);
            err.push_str(&result.stderr);
            success &= result.exitcode == 0;
        }
        // msgs.extend(self.rmessage(retvals, "sync"))
        msgs.extend(finished.iter().map(|(name, result)| {
            format!(
                "Action: sync for repo: {name}, returned code = {}",
                result.exitcode
            )
        }));
        // The post_sync hook one last time, for the hooks that run only at
        // sync completion.
        let backend = SyncDispatcher::configured(
            SyncOptions::default().with_post_sync_hooks(&self.config_root),
        );
        if let Err(error) = backend.run_global_post_sync_hooks() {
            err.push_str(&format!("!!! Global post-sync hook error: {error}\n"));
            msgs.push("Action: post-sync for repo: None, returned code = 1".to_string());
            success = false;
        }
        // self._do_pkg_moves()
        if request.options.package_moves != crate::cli::YesNo::No
            && self.append_global_update_report(&mut out)
        {
            success = false;
        }
        // display_news_notification: count_unread_news updates every
        // repository's news state (NewsManager.updateItems creates the
        // unread directory).
        if self
            .configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "news")
        {
            match self.news_counts() {
                Ok(counts) => out.push_str(&crate::news::render_news_notifications(&counts)),
                Err(error) => err.push_str(&format!("!!! News update failed: {error}\n")),
            }
        }
        // action_sync: print_results(msgs) prints "\n".join(msgs); under
        // --quiet the messages go to stderr only when the sync failed.
        if return_messages {
            out.push_str(&msgs.join("\n"));
            out.push('\n');
        } else if !success {
            for line in &msgs {
                err.push_str(&format!("{line}\n"));
            }
        }
        (out, err, i32::from(!success))
    }

    /// Port of `SyncRepos._get_repos` (portage/emaint/modules/sync/sync.py):
    /// the repositories `emerge --sync [repo...]` syncs, or the error it
    /// returns before syncing any.
    fn selected_sync_repositories<'a>(
        &'a self,
        request: &EmergeRequest,
    ) -> Result<Vec<&'a RepoConfig>, SyncSelectionError> {
        let explicit = !request.raw_targets.is_empty();
        let selected = self
            .repos
            .iter()
            .filter(|repo| {
                if explicit {
                    request.raw_targets.iter().any(|target| {
                        target == &repo.name || repo.aliases.iter().any(|alias| alias == target)
                    })
                } else {
                    repo.auto_sync
                }
            })
            .collect::<Vec<_>>();

        if explicit {
            // match_repos = set(match_repos) ... repo_names = set() of the
            // matched repos' names and aliases; missing = match_repos -
            // repo_names, joined in that set's iteration order.
            let mut match_repos = crate::pyset::PySet::new();
            for target in &request.raw_targets {
                match_repos.add(crate::pyset::str_hash(target), target.clone());
            }
            // The difference is only taken `if len(repos) < len(match_repos)`.
            if selected.len() < match_repos.len() {
                let repo_names = selected
                    .iter()
                    .flat_map(|repo| std::iter::once(&repo.name).chain(&repo.aliases))
                    .collect::<BTreeSet<_>>();
                let missing = match_repos
                    .difference_order(repo_names.len(), |target| repo_names.contains(target));
                if !missing.is_empty() {
                    return Err(SyncSelectionError::NotFound(missing));
                }
            }
            // sync_disabled = [repo for repo in repos if not repo.sync_type],
            // in the matched repos' order.
            let disabled = selected
                .iter()
                .filter(|repo| repo.sync_type.is_none() || repo.sync_uri.is_none())
                .map(|repo| repo.name.clone())
                .collect::<Vec<_>>();
            if !disabled.is_empty() {
                return Err(SyncSelectionError::Disabled(disabled));
            }
        }

        Ok(selected
            .into_iter()
            .filter(|repo| repo.sync_type.is_some() && repo.sync_uri.is_some())
            .collect())
    }

    fn configured_sync_options(
        &self,
        request: &EmergeRequest,
        repo: &RepoConfig,
        sync_type: crate::sync::SyncType,
        repo_options: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> Result<crate::sync::SyncOptions, SessionError> {
        use crate::sync::{
            GitSignatureVerification,
            MirrorConfig,
            RsyncVerification,
            SyncOptions,
            SyncType,
        };

        let setting = |key: &str| repo_option(repo_options, &repo.name, key);
        let mut options = SyncOptions::default()
            .with_post_sync_hooks(&self.config_root)
            .with_hooks_only_on_change(repo.sync_hooks_only_on_change)
            .with_submodules(request.options.sync_submodule.clone());
        options = options.with_volatile(crate::sync::repository_volatile(
            setting("volatile"),
            &repo.location,
        ));

        let mut mirrors = setting("sync-uri")
            .into_iter()
            .flat_map(str::split_whitespace)
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mirror_policy = self.mirror_policy()?;
        if let Some(group) = mirror_policy.custom.get(&repo.name) {
            for uri in group {
                if !mirrors.contains(uri) {
                    mirrors.push(uri.clone());
                }
            }
        }
        if let Some(group) = mirror_policy.third_party.get(&repo.name) {
            for uri in group {
                if !mirrors.contains(uri) {
                    mirrors.push(uri.clone());
                }
            }
        }
        if !mirrors.is_empty() {
            options = options.with_mirrors(
                MirrorConfig::new(mirrors)
                    .map_err(|error| SessionError::Config(error.to_string()))?,
            );
        }

        if let Some(value) = setting("sync-umask") {
            options = options.with_repository_umask(parse_sync_umask(value)?);
        }
        let retries = setting("sync-retries")
            .or_else(|| setting("sync-rsync-retries"))
            .or_else(|| self.configured_value("PORTAGE_RSYNC_RETRIES"));
        if let Some(value) = retries
            && value.trim() != "-1"
        {
            options = options.with_retries(parse_sync_number(value, "sync retries")?);
        }
        let configured_timeout = setting("sync-timeout")
            .or_else(|| setting("sync-rsync-timeout"))
            .map(str::to_string)
            .or_else(|| {
                self.configured_value("PORTAGE_RSYNC_OPTS")
                    .and_then(rsync_timeout_option)
            });
        if let Some(value) = configured_timeout {
            let seconds = parse_sync_number(&value, "sync timeout")?;
            if seconds == 0 {
                return Err(SessionError::Config(
                    "sync timeout must be greater than zero".to_string(),
                ));
            }
            options = options.with_timeout(std::time::Duration::from_secs(u64::from(seconds)));
        }

        let verification = match sync_type {
            SyncType::Git => parse_sync_bool(
                setting("sync-git-verify-commit-signature"),
                "sync-git-verify-commit-signature",
            )?,
            SyncType::Rsync => parse_sync_bool(
                setting("sync-rsync-verify-metamanifest"),
                "sync-rsync-verify-metamanifest",
            )?,
            SyncType::WebRsync | SyncType::ZipFile => parse_sync_bool(
                setting("sync-webrsync-verify-signature"),
                "sync-webrsync-verify-signature",
            )?,
            SyncType::Local => false,
        };
        if verification {
            let key = repo.sync_openpgp_key_path.as_ref().ok_or_else(|| {
                SessionError::Config(format!(
                    "{} requires sync-openpgp-key-path",
                    match sync_type {
                        SyncType::Git => "Git signature verification",
                        SyncType::Rsync => "rsync Manifest verification",
                        SyncType::WebRsync | SyncType::ZipFile => {
                            "webrsync signature verification"
                        }
                        SyncType::Local => unreachable!(),
                    }
                ))
            })?;
            let key = if key.is_absolute() && self.config_root != Path::new("/") {
                self.config_root
                    .join(key.strip_prefix("/").unwrap_or(key.as_path()))
            } else if key.is_relative() {
                self.config_root.join(key)
            } else {
                key.clone()
            };
            options = options.with_openpgp_key(key);
            options =
                options.with_openpgp_policy(self.configured_openpgp_policy(repo, repo_options)?);
            options = match sync_type {
                SyncType::Git => {
                    options.with_git_signature_verification(GitSignatureVerification::HeadCommit)
                }
                SyncType::Rsync => options.with_rsync_verification(RsyncVerification::Glep74),
                SyncType::WebRsync | SyncType::ZipFile => options,
                SyncType::Local => unreachable!(),
            };
        }
        Ok(options)
    }

    fn configured_openpgp_policy(
        &self,
        repo: &RepoConfig,
        repo_options: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> Result<crate::sync::OpenPgpPolicy, SessionError> {
        use crate::sync::{OpenPgpPolicy, OpenPgpRefreshPolicy};

        let setting = |key: &str| repo_option(repo_options, &repo.name, key);
        let fingerprints = setting("sync-openpgp-key-fingerprints")
            .or_else(|| setting("sync-openpgp-key-fingerprint"))
            .map(|value| value.split_whitespace().collect::<Vec<_>>())
            .filter(|values| !values.is_empty());
        let state_directory = setting("sync-openpgp-state-directory")
            .map(PathBuf::from)
            .map(|path| root_scoped_setting_path(&self.eroot, &path))
            .unwrap_or_else(|| self.eroot.join("var/lib/portage/sync"));
        let mut policy = match fingerprints {
            Some(fingerprints) => OpenPgpPolicy::new(fingerprints, state_directory),
            None => OpenPgpPolicy::from_imported_keys(state_directory),
        }
        .map_err(|error| SessionError::Config(error.to_string()))?;
        if let Some(value) = setting("sync-openpgp-max-signature-age") {
            policy = policy.with_max_signature_age(parse_sync_duration(
                value,
                "sync-openpgp-max-signature-age",
            )?);
        }
        if let Some(value) = setting("sync-openpgp-max-timestamp-age") {
            policy = policy.with_max_timestamp_age(parse_sync_duration(
                value,
                "sync-openpgp-max-timestamp-age",
            )?);
        }
        if let Some(value) = setting("sync-openpgp-future-skew") {
            policy =
                policy.with_future_skew(parse_sync_duration(value, "sync-openpgp-future-skew")?);
        }

        let refresh_mode = setting("sync-openpgp-key-refresh").unwrap_or("false-nowarn");
        if !matches!(refresh_mode, "no" | "false" | "false-nowarn") {
            let refresh = if refresh_mode == "wkd" {
                let identities = setting("sync-openpgp-key-refresh-wkd-identities")
                    .into_iter()
                    .flat_map(str::split_whitespace)
                    .collect::<Vec<_>>();
                OpenPgpRefreshPolicy::wkd(identities)
            } else {
                let keyserver = setting("sync-openpgp-keyserver").ok_or_else(|| {
                    SessionError::Config(format!(
                        "{} OpenPGP refresh requires sync-openpgp-keyserver",
                        repo.name
                    ))
                })?;
                OpenPgpRefreshPolicy::keyserver(keyserver)
            }
            .map_err(|error| SessionError::Config(error.to_string()))?;
            let retries = setting("sync-openpgp-key-refresh-retry-count")
                .map(|value| parse_sync_number(value, "OpenPGP refresh retry count"))
                .transpose()?
                .unwrap_or_default();
            let timeout = setting("sync-openpgp-key-refresh-retry-overall-timeout")
                .map(|value| parse_sync_duration(value, "OpenPGP refresh timeout"))
                .transpose()?
                .unwrap_or_else(|| std::time::Duration::from_secs(30));
            policy = policy.with_refresh(refresh.with_retries(retries).with_timeout(timeout));
        }
        Ok(policy)
    }

    fn append_global_update_report(&self, out: &mut String) -> bool {
        if !self.mutation_allowed() {
            out.push_str(
                ">>> Global package updates skipped for ROOT=/; set DIVERGE_ALLOW_ROOT=1 to apply them.\n",
            );
            return false;
        }
        match self.apply_global_updates() {
            Ok(0) => false,
            Ok(count) => {
                out.push_str(&format!(">>> Applied {count} global update command(s).\n"));
                false
            }
            Err(error) => {
                out.push_str(&format!("!!! Global update error: {error}\n"));
                true
            }
        }
    }

    fn apply_global_updates(&self) -> Result<usize, SessionError> {
        use crate::update::UpdateCommand;

        // _global_updates reads prev_mtimes from the one mtimedb emerge
        // loaded at startup and commits it after the updates.
        let mut mtimedb = crate::executor::mtimedb::MtimeDb::load(&self.eroot)
            .map_err(|error| SessionError::Io(error.to_string()))?;
        let (commands, timestamps) = self.global_update_commands(&mtimedb)?;
        if commands.is_empty() {
            self.record_global_update_mtimes(&mut mtimedb, timestamps)?;
            return Ok(0);
        }
        if !self.mutation_allowed() {
            return Err(SessionError::Io(
                "refusing to apply package moves to ROOT=/ (set DIVERGE_ALLOW_ROOT to override)"
                    .to_string(),
            ));
        }
        let _lock = self.package_transaction_lock()?;

        let vdb = crate::vardb::vdb_path(&self.eroot);
        let pkgdir = self
            .variables
            .get("PKGDIR")
            .map(|path| root_scoped_path(&self.eroot, Path::new(path)))
            .unwrap_or_else(|| self.eroot.join("var/cache/binpkgs"));
        for (repo, command) in &commands {
            let repo_match = |installed_repo: &str| installed_repo == repo;
            let result = match command {
                UpdateCommand::Move { from, to } => {
                    crate::update::move_ent(&vdb, from, to, Some(&repo_match)).and_then(|_| {
                        crate::update::move_binary_ent(&pkgdir, from, to, Some(&repo_match))
                    })
                }
                UpdateCommand::SlotMove {
                    cp,
                    from_slot,
                    to_slot,
                } => crate::update::move_slot_ent(&vdb, cp, from_slot, to_slot, Some(&repo_match))
                    .and_then(|_| {
                        crate::update::move_binary_slot_ent(
                            &pkgdir,
                            cp,
                            from_slot,
                            to_slot,
                            Some(&repo_match),
                        )
                    }),
            };
            result.map_err(|error| {
                SessionError::Io(format!("global update for repository '{repo}': {error}"))
            })?;
        }
        crate::vardb::apply_dependency_updates(&vdb, &commands)
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
        self.apply_binary_dependency_updates(&pkgdir, &commands)?;
        let installed =
            crate::vardb::load(&vdb).map_err(|error| SessionError::Vardb(error.to_string()))?;
        self.apply_global_world_updates(&commands, &installed)?;
        self.record_global_update_mtimes(&mut mtimedb, timestamps)?;
        Ok(commands.len())
    }

    /// Commits the processed update files' mtimes to mtimedb["updates"], so
    /// the next run applies only files that changed since.
    fn record_global_update_mtimes(
        &self,
        mtimedb: &mut crate::executor::mtimedb::MtimeDb,
        timestamps: Vec<(String, i64)>,
    ) -> Result<(), SessionError> {
        if timestamps.is_empty() || !self.mutation_allowed() {
            return Ok(());
        }
        mtimedb.record_update_mtimes(timestamps);
        mtimedb
            .commit()
            .map_err(|error| SessionError::Io(error.to_string()))?;
        Ok(())
    }

    /// `grab_updates(updpath, prev_mtimes)` (portage/update.py:130-162): the
    /// update commands of the profiles/updates files, dot files skipped,
    /// whose mtime differs from the one recorded in mtimedb["updates"], each
    /// file judged on its own, with the mtimes to record once they are
    /// applied. grab_updates reads in `os.scandir` order; the names are
    /// sorted here so the order does not depend on the filesystem.
    fn global_update_commands(
        &self,
        mtimedb: &crate::executor::mtimedb::MtimeDb,
    ) -> Result<PendingGlobalUpdates, SessionError> {
        let mut timestamps = Vec::new();
        let mut commands = Vec::new();
        for repo in &self.repos {
            let updates = repo.location.join("profiles/updates");
            let entries = match std::fs::read_dir(&updates) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(SessionError::Io(format!("{}: {error}", updates.display())));
                }
            };
            let mut files = Vec::new();
            for entry in entries {
                let entry = entry
                    .map_err(|error| SessionError::Io(format!("{}: {error}", updates.display())))?;
                if entry.file_name().as_encoded_bytes().starts_with(b".") {
                    continue;
                }
                if entry
                    .file_type()
                    .map_err(|error| {
                        SessionError::Io(format!("{}: {error}", entry.path().display()))
                    })?
                    .is_file()
                {
                    files.push(entry.path());
                }
            }
            files.sort();
            for path in files {
                use std::os::unix::fs::MetadataExt as _;
                let key = path.to_string_lossy().into_owned();
                let mtime = std::fs::metadata(&path)
                    .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?
                    .mtime();
                if mtimedb
                    .update_mtime(&key)
                    .is_some_and(|recorded| recorded == mtime)
                {
                    continue;
                }
                timestamps.push((key, mtime));
                // open(..., errors="replace")
                let bytes = std::fs::read(&path)
                    .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?;
                let text = String::from_utf8_lossy(&bytes);
                let parsed = crate::update::parse_updates(&text).map_err(|error| {
                    SessionError::Config(format!("{}: {error}", path.display()))
                })?;
                commands.extend(
                    parsed
                        .into_iter()
                        .map(|command| (repo.name.clone(), command)),
                );
            }
        }
        Ok((commands, timestamps))
    }

    fn apply_binary_dependency_updates(
        &self,
        pkgdir: &Path,
        commands: &[(String, crate::update::UpdateCommand)],
    ) -> Result<(), SessionError> {
        if !pkgdir.is_dir() {
            return Ok(());
        }
        let compress_index = self
            .configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "compress-index")
            || pkgdir.join("Packages.gz").is_file();
        let index = crate::binrepo::repair_packages_index(pkgdir, compress_index)
            .map_err(|error| SessionError::Io(format!("{}: {error}", pkgdir.display())))?;
        let root = pkgdir
            .canonicalize()
            .map_err(|error| SessionError::Io(format!("{}: {error}", pkgdir.display())))?;
        let signing = self.global_update_signing_config()?;
        let xpak_options = crate::binrepo::BinpkgEmitOptions {
            compress_index,
            ..crate::binrepo::BinpkgEmitOptions::default()
        };

        for package in index.packages {
            let relative = Path::new(
                package
                    .path()
                    .map_err(|error| SessionError::Io(format!("{}: {error}", pkgdir.display())))?,
            );
            if relative.is_absolute()
                || relative
                    .components()
                    .any(|component| !matches!(component, std::path::Component::Normal(_)))
            {
                return Err(SessionError::Io(format!(
                    "unsafe binary package path '{}'",
                    relative.display()
                )));
            }
            let path = root.join(relative).canonicalize().map_err(|error| {
                SessionError::Io(format!("{}: {error}", root.join(relative).display()))
            })?;
            if !path.starts_with(&root) || !path.is_file() {
                return Err(SessionError::Io(format!(
                    "unsafe binary package path '{}'",
                    relative.display()
                )));
            }
            let bytes = std::fs::read(&path)
                .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?;
            let is_xpak = crate::tbz2::Tbz2::is_format(&bytes);
            let mut metadata = if is_xpak {
                crate::tbz2::Tbz2::metadata_from_bytes(&bytes)
                    .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?
            } else {
                crate::gpkg::Gpkg::decode(&bytes)
                    .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?
                    .metadata
            };
            let repository = metadata
                .get("repository")
                .and_then(|value| std::str::from_utf8(value).ok())
                .map(str::trim)
                .unwrap_or_default();
            let updates: Vec<_> = commands
                .iter()
                .filter(|(repo, _)| repo == repository)
                .map(|(_, command)| command.clone())
                .collect();
            if updates.is_empty() {
                continue;
            }
            let mut changed = BTreeMap::new();
            for key in PACKAGE_DEPENDENCY_KEYS {
                let Some(value) = metadata.get(*key) else {
                    continue;
                };
                let value = std::str::from_utf8(value).map_err(|error| {
                    SessionError::Io(format!("{} {key}: {error}", path.display()))
                })?;
                let updated = crate::update::update_dbentries(&updates, value);
                if updated != value {
                    changed.insert((*key).to_string(), updated.into_bytes());
                }
            }
            if changed.is_empty() {
                continue;
            }
            if is_xpak {
                crate::binrepo::update_xpak_metadata(pkgdir, &path, &changed, &xpak_options)
                    .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?;
            } else {
                metadata.extend(changed);
                crate::gpkg::Gpkg::update_metadata_file(&path, metadata, signing.as_ref())
                    .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?;
            }
        }
        crate::binrepo::repair_packages_index(pkgdir, compress_index)
            .map_err(|error| SessionError::Io(format!("{}: {error}", pkgdir.display())))?;
        Ok(())
    }

    fn global_update_signing_config(
        &self,
    ) -> Result<Option<crate::gpkg::GpkgSigningConfig>, SessionError> {
        if !self
            .configured_tokens("FEATURES")
            .iter()
            .any(|feature| feature == "binpkg-signing")
        {
            return Ok(None);
        }
        let required = |name: &str| {
            self.configured_value(name)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .ok_or_else(|| {
                    SessionError::Config(format!("{name} is required for binpkg-signing"))
                })
        };
        Ok(Some(crate::gpkg::GpkgSigningConfig {
            command_template: required("BINPKG_GPG_SIGNING_BASE_COMMAND")?,
            gpg_home: PathBuf::from(required("BINPKG_GPG_SIGNING_GPG_HOME")?),
            key: required("BINPKG_GPG_SIGNING_KEY")?,
            digest: self
                .configured_value("BINPKG_GPG_SIGNING_DIGEST")
                .unwrap_or("SHA512")
                .to_string(),
        }))
    }

    fn apply_global_world_updates(
        &self,
        commands: &[(String, crate::update::UpdateCommand)],
        installed: &PackageDb,
    ) -> Result<(), SessionError> {
        let path = self.world_path();
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(SessionError::Io(format!("{}: {error}", path.display()))),
        };
        let world = crate::sets::WorldFile::parse(&content);
        let mut updated = crate::sets::WorldFile::default();
        let mut changed = false;
        for selected in world.atoms() {
            let mut replacement = selected.clone();
            for repo in &self.repos {
                let repo_commands: Vec<_> = commands
                    .iter()
                    .filter(|(name, _)| name == &repo.name)
                    .map(|(_, command)| command.clone())
                    .collect();
                let candidate = crate::update::update_dbentries(&repo_commands, selected);
                if candidate == *selected {
                    continue;
                }
                let belongs_to_repo = installed
                    .match_str(&candidate)
                    .ok()
                    .and_then(|mut matches| matches.pop())
                    .and_then(|cpv| installed.metadata(&cpv))
                    .and_then(|metadata| metadata.repo.as_deref())
                    == Some(repo.name.as_str());
                if belongs_to_repo {
                    replacement = candidate;
                    break;
                }
            }
            changed |= replacement != *selected;
            updated.add(replacement);
        }
        if changed {
            write_selected_file(&path, &updated.render())?;
        }
        Ok(())
    }

    /// Port of `emerge --regen`/`--metadata`: regenerates the md5-cache for each
    /// configured repository tree, writing `metadata/md5-cache/<cat>/<pf>`
    /// entries from each ebuild's parsed metadata. Reports the count.
    pub fn regen_action(&self) -> String {
        let mut out = String::new();
        let mut total = 0usize;
        for repo in &self.repos {
            if !repo.location.is_dir() {
                continue;
            }
            match crate::repository::regen_md5_cache(&repo.location) {
                Ok(n) => {
                    total += n;
                    out.push_str(&format!(
                        ">>> Regenerated {n} cache entr{} for '{}'.\n",
                        if n == 1 { "y" } else { "ies" },
                        repo.name
                    ));
                }
                Err(err) => {
                    out.push_str(&format!("!!! Regen error in '{}': {err}\n", repo.name));
                }
            }
        }
        if total == 0 {
            out.push_str("No cache entries regenerated.\n");
        }
        out
    }

    /// Port of `emerge --depclean`/`--clean`/`--rage-clean` *execution*: computes
    /// the removal set (installed packages not reachable from the world+system
    /// protected set) and unmerges each, gated against `ROOT=/`. Returns the
    /// removed cpvs. (`--depclean` itself stays preview via `depclean_report`;
    /// this is the destructive clean path.)
    pub fn clean_action(&self) -> Result<Vec<String>, SessionError> {
        let mut phase_spawner = self.ebuild_spawner();
        let mut command_runner = ProcessPostTransactionCommandRunner;
        self.clean_action_with_lifecycle(&mut phase_spawner, &mut command_runner)
    }

    /// Runs clean with injectable lifecycle adapters.
    pub fn clean_action_with_lifecycle(
        &self,
        phase_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
    ) -> Result<Vec<String>, SessionError> {
        if !self.mutation_allowed() {
            return Err(SessionError::Io(
                "refusing to clean ROOT=/ (set DIVERGE_ALLOW_ROOT to override)".to_string(),
            ));
        }
        self.unmerge_cpvs_with_lifecycle(
            &self.clean_list(),
            phase_spawner,
            command_runner,
            &mut Vec::new(),
        )
    }

    fn clean_list(&self) -> Vec<String> {
        let mut protected = self.world_atoms();
        if let Some(profile) = &self.profile {
            protected.extend(profile.system_set.clone());
            protected.extend(profile.profile_set.clone());
        }
        let protected_refs: Vec<&str> = protected.iter().map(String::as_str).collect();
        let resolver = Resolver::new(&self.available, &self.installed, ResolveParams::default());
        resolver.depclean(&protected_refs)
    }

    /// Executes `emerge --depclean`, preserving explicitly requested sets.
    pub fn depclean_action(&self, request: &EmergeRequest) -> Result<Vec<String>, SessionError> {
        let mut phase_spawner = self.ebuild_spawner();
        let mut command_runner = ProcessPostTransactionCommandRunner;
        self.depclean_action_with_lifecycle(request, &mut phase_spawner, &mut command_runner)
    }

    /// Runs depclean with injectable lifecycle adapters.
    pub fn depclean_action_with_lifecycle(
        &self,
        request: &EmergeRequest,
        phase_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
    ) -> Result<Vec<String>, SessionError> {
        if !self.mutation_allowed() {
            return Err(SessionError::Io(
                "refusing to depclean ROOT=/ (set DIVERGE_ALLOW_ROOT to override)".to_string(),
            ));
        }
        self.unmerge_cpvs_with_lifecycle(
            &self.depclean_list(request)?,
            phase_spawner,
            command_runner,
            &mut Vec::new(),
        )
    }

    /// Port of `emerge --prune`: keep only the highest installed version per
    /// `cp` (slot-aware), unmerging the lower ones. Gated against `ROOT=/`.
    pub fn prune_action(&self) -> Result<Vec<String>, SessionError> {
        let mut phase_spawner = self.ebuild_spawner();
        let mut command_runner = ProcessPostTransactionCommandRunner;
        self.prune_action_with_lifecycle(&mut phase_spawner, &mut command_runner)
    }

    /// Runs prune with injectable lifecycle adapters.
    pub fn prune_action_with_lifecycle(
        &self,
        phase_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
    ) -> Result<Vec<String>, SessionError> {
        if !self.mutation_allowed() {
            return Err(SessionError::Io(
                "refusing to prune ROOT=/ (set DIVERGE_ALLOW_ROOT to override)".to_string(),
            ));
        }
        self.unmerge_cpvs_with_lifecycle(
            &self.prune_list(),
            phase_spawner,
            command_runner,
            &mut Vec::new(),
        )
    }

    fn prune_list(&self) -> Vec<String> {
        // Group installed cpvs by (cp, slot); keep the highest version in each.
        let mut by_key: std::collections::BTreeMap<(String, String), Vec<String>> =
            std::collections::BTreeMap::new();
        for cpv in self.installed.cpv_all() {
            let (cp, _) = crate::version::split_cpv(&cpv);
            let slot = self
                .installed
                .metadata(&cpv)
                .and_then(|m| m.slot.clone())
                .unwrap_or_else(|| "0".to_string());
            by_key.entry((cp, slot)).or_default().push(cpv);
        }
        let mut prunelist = Vec::new();
        for (_, mut cpvs) in by_key {
            if cpvs.len() < 2 {
                continue;
            }
            cpvs.sort_by(|a, b| crate::version::cpv_cmp(a, b));
            // All but the highest version are pruned.
            cpvs.pop();
            prunelist.extend(cpvs);
        }
        prunelist.sort_by(|a, b| crate::version::cpv_cmp(a, b));
        prunelist
    }

    /// Unmerges a list of exact cpvs (reading each one's recorded CONTENTS).
    fn unmerge_cpvs_with_lifecycle(
        &self,
        cpvs: &[String],
        phase_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
        elog: &mut Vec<ElogEntry>,
    ) -> Result<Vec<String>, SessionError> {
        let _lock = self.package_transaction_lock()?;
        let vdb = crate::vardb::vdb_path(&self.eroot);
        let removing: BTreeSet<String> = cpvs.iter().cloned().collect();
        let mut removed = Vec::new();
        for cpv in cpvs {
            let contents = crate::vardb::read_contents_with_prefix(&vdb, &self.eprefix, cpv);
            self.unmerge_package_with_lifecycle_locked(
                cpv,
                &contents,
                &removing,
                phase_spawner,
                command_runner,
                elog,
            )?;
            removed.push(cpv.clone());
        }
        Ok(removed)
    }

    fn unmerge_resolver_package(
        &self,
        cpv: &str,
        removing: &BTreeSet<String>,
        phase_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
        elog: &mut Vec<ElogEntry>,
    ) -> Result<(), SessionError> {
        let _lock = self.package_transaction_lock()?;
        let vdb = crate::vardb::vdb_path(&self.eroot);
        let installed =
            crate::vardb::load(&vdb).map_err(|error| SessionError::Vardb(error.to_string()))?;
        if installed.metadata(cpv).is_none() {
            return Ok(());
        }
        let contents = crate::vardb::read_contents_with_prefix(&vdb, &self.eprefix, cpv);
        self.unmerge_package_with_lifecycle_locked(
            cpv,
            &contents,
            removing,
            phase_spawner,
            command_runner,
            elog,
        )
    }

    /// Returns unread GLEP 42 item names after refreshing root-scoped state.
    pub fn check_news(&self) -> Vec<String> {
        self.news_updates()
            .map(|updates| {
                updates
                    .into_iter()
                    .flat_map(|(_, update)| update.unread.into_iter().map(|item| item.name))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn news_counts(&self) -> Result<Vec<(String, usize)>, SessionError> {
        self.news_updates().map(|updates| {
            updates
                .into_iter()
                .map(|(repository, update)| (repository, update.unread_count()))
                .collect()
        })
    }

    fn news_updates(&self) -> Result<Vec<(String, crate::news::NewsUpdate)>, SessionError> {
        let active_profile = active_profile_path(&self.config_root);
        let profile = active_profile.as_ref().and_then(|active| {
            self.repos.iter().find_map(|repository| {
                crate::news::normalize_profile_path(&repository.location, active).ok()
            })
        });
        let environment = crate::news::NewsEnvironment {
            installed: self.installed.cpv_all(),
            keyword: self.arch(),
            profile,
        };
        let mut updates = Vec::new();
        for repository in &self.repos {
            let manager = crate::news::NewsManager::new(
                &self.eroot,
                repository.name.clone(),
                &repository.location,
            )
            .map_err(|error| SessionError::Io(error.to_string()))?;
            let update = manager
                .update(&environment, self.mutation_allowed())
                .map_err(|error| SessionError::Io(error.to_string()))?;
            updates.push((repository.name.clone(), update));
        }
        Ok(updates)
    }

    /// Port of `emerge --unmerge`/`-C`: removes each target's installed files
    /// (read from the VDB `CONTENTS`) and its VDB entry, against `ROOT`. Refused
    /// when [`Self::mutation_allowed`] is false. Returns the removed cpvs.
    pub fn unmerge_action(&self, targets: &[String]) -> Result<Vec<String>, SessionError> {
        self.unmerge_action_with_deselect(targets, true, &mut Vec::new())
    }

    /// Runs unmerge with injectable lifecycle adapters.
    pub fn unmerge_action_with_lifecycle(
        &self,
        targets: &[String],
        phase_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
    ) -> Result<Vec<String>, SessionError> {
        self.unmerge_action_with_deselect_and_lifecycle(
            targets,
            true,
            phase_spawner,
            command_runner,
            &mut Vec::new(),
        )
    }

    pub(crate) fn unmerge_action_with_deselect(
        &self,
        targets: &[String],
        deselect: bool,
        elog: &mut Vec<ElogEntry>,
    ) -> Result<Vec<String>, SessionError> {
        let mut phase_spawner = self.ebuild_spawner();
        let mut command_runner = ProcessPostTransactionCommandRunner;
        self.unmerge_action_with_deselect_and_lifecycle(
            targets,
            deselect,
            &mut phase_spawner,
            &mut command_runner,
            elog,
        )
    }

    fn unmerge_action_with_deselect_and_lifecycle(
        &self,
        targets: &[String],
        deselect: bool,
        phase_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
        elog: &mut Vec<ElogEntry>,
    ) -> Result<Vec<String>, SessionError> {
        if !self.mutation_allowed() {
            return Err(SessionError::Io(
                "refusing to unmerge from ROOT=/ (set DIVERGE_ALLOW_ROOT to override)".to_string(),
            ));
        }
        let removed = self.unmerge_cpvs_with_lifecycle(
            &self.unmerge_candidates(targets),
            phase_spawner,
            command_runner,
            elog,
        )?;
        if deselect {
            self.remove_from_world(&removed)?;
        }
        Ok(removed)
    }

    fn unmerge_list(&self, targets: &[String]) -> Vec<String> {
        let mut matched = Vec::new();
        let mut seen = HashSet::new();
        for target in targets {
            let matches = self.installed.match_str(target).unwrap_or_else(|_| {
                if self.installed.metadata(target).is_some() {
                    vec![target.clone()]
                } else {
                    Vec::new()
                }
            });
            for cpv in matches {
                if seen.insert(cpv.clone()) {
                    matched.push(cpv);
                }
            }
        }
        matched
    }

    /// Expands raw unmerge targets and orders dependents before dependencies.
    pub fn unmerge_candidates(&self, targets: &[String]) -> Vec<String> {
        let mut params = ResolveParams::default().with_use(self.use_flags());
        params.dep_keys.push("IDEPEND".to_string());
        self.order_removals(self.unmerge_list(targets), &params)
    }

    /// True when mutating this session's `eroot` is permitted. The host root
    /// `/` is refused unless `DIVERGE_ALLOW_ROOT` is set, so a real merge can
    /// never accidentally modify the running system. Tests use a temp root,
    /// which is always allowed.
    pub(crate) fn mutation_allowed(&self) -> bool {
        self.eroot != Path::new("/") || std::env::var_os("DIVERGE_ALLOW_ROOT").is_some()
    }

    /// Executes a resolved merge plan against `ROOT`: runs each package's build
    /// phases through the [`Scheduler`](crate::executor::Scheduler) (via the
    /// injectable `spawner`), then merges its image into the root, records the
    /// VDB entry, and updates the world file. The install image for each cpv is
    /// supplied by `image_for` (in a full pipeline this is the package's `D`
    /// produced by the build; tests pass a fixture image), keeping this decoupled
    /// from real ebuild compilation.
    ///
    /// Refuses to run when [`Self::mutation_allowed`] is false (host `ROOT=/`).
    pub fn merge_action(
        &self,
        request: &EmergeRequest,
        spawner: &mut dyn crate::executor::PhaseSpawner,
        image_for: impl Fn(&str) -> Option<std::path::PathBuf>,
    ) -> Result<MergeReport, SessionError> {
        let mut command_runner = ProcessPostTransactionCommandRunner;
        self.merge_action_with_post_transaction_runner(
            request,
            spawner,
            &mut command_runner,
            image_for,
        )
    }

    /// Executes a merge with an injectable post-transaction command boundary.
    pub fn merge_action_with_post_transaction_runner(
        &self,
        request: &EmergeRequest,
        spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
        image_for: impl Fn(&str) -> Option<std::path::PathBuf>,
    ) -> Result<MergeReport, SessionError> {
        let mut scheduler_ready = |_| {};
        self.merge_action_impl(
            request,
            spawner,
            command_runner,
            None,
            &mut scheduler_ready,
            image_for,
        )
    }

    /// Executes the same merge pipeline with independently owned phase
    /// spawners for dependency-ready source builds. Image merges remain
    /// serialized through `merge_spawner`.
    pub fn merge_action_with_jobs(
        &self,
        request: &EmergeRequest,
        merge_spawner: &mut dyn crate::executor::PhaseSpawner,
        spawner_factory: &mut dyn FnMut(&str) -> Box<dyn crate::executor::PhaseSpawner + Send>,
        image_for: impl Fn(&str) -> Option<std::path::PathBuf>,
    ) -> Result<MergeReport, SessionError> {
        let mut command_runner = ProcessPostTransactionCommandRunner;
        let mut spawner_factory =
            |cpv: &str, _| crate::executor::ScheduledTask::new(spawner_factory(cpv));
        let mut scheduler_ready = |_| {};
        self.merge_action_impl(
            request,
            merge_spawner,
            &mut command_runner,
            Some(&mut spawner_factory),
            &mut scheduler_ready,
            image_for,
        )
    }

    /// Executes the parallel merge pipeline with per-package cancellation
    /// callbacks. `scheduler_ready` receives the cooperative cancellation token
    /// before each dependency-ready build batch starts.
    pub fn merge_action_with_scheduler_controls(
        &self,
        request: &EmergeRequest,
        merge_spawner: &mut dyn crate::executor::PhaseSpawner,
        spawner_factory: &mut dyn FnMut(
            &str,
            crate::executor::CancellationToken,
        ) -> crate::executor::ScheduledTask,
        scheduler_ready: &mut dyn FnMut(crate::executor::CancellationToken),
        image_for: impl Fn(&str) -> Option<std::path::PathBuf>,
    ) -> Result<MergeReport, SessionError> {
        let mut command_runner = ProcessPostTransactionCommandRunner;
        self.merge_action_impl(
            request,
            merge_spawner,
            &mut command_runner,
            Some(spawner_factory),
            scheduler_ready,
            image_for,
        )
    }

    fn merge_action_impl(
        &self,
        request: &EmergeRequest,
        spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
        mut spawner_factory: Option<
            &mut dyn FnMut(
                &str,
                crate::executor::CancellationToken,
            ) -> crate::executor::ScheduledTask,
        >,
        scheduler_ready: &mut dyn FnMut(crate::executor::CancellationToken),
        image_for: impl Fn(&str) -> Option<std::path::PathBuf>,
    ) -> Result<MergeReport, SessionError> {
        use crate::executor::phase::{BuildDirs, PhaseContext};
        use crate::executor::{RunMode, Scheduler};

        if !request.options.sync_submodule.is_empty() {
            return Err(SessionError::Config(
                "--sync-submodule is only valid with --sync".to_string(),
            ));
        }
        let unwired = session_option_unwired(&request.options);
        if !unwired.is_empty() {
            return Err(SessionError::Config(format!(
                "merge option(s) parsed but not yet wired for execution: {}",
                unwired.join(", ")
            )));
        }
        if !self.mutation_allowed() {
            return Err(SessionError::Io(
                "refusing to merge into ROOT=/ (set DIVERGE_ALLOW_ROOT to override)".to_string(),
            ));
        }
        if self.has_target_root()
            && self
                .resolve_identities(request)
                .map_err(|error| SessionError::Config(format!("resolution failed: {error}")))?
                .iter()
                .any(|identity| identity.root == RootRole::Running)
        {
            return Err(SessionError::Config(
                "multi-root execution is not available for running-root dependencies; use --pretend"
                    .to_string(),
            ));
        }
        self.prepare_quickpkg_direct(request)?;
        // PORTAGE_REPO_REVISIONS is computed once per package for all of its
        // phases (config.configdict["pkg"]); the session's own spawners hold
        // that state, so this wrapper does not compute it a second time.
        let mut session_spawner = BorrowedSessionPhaseSpawner {
            inner: spawner,
            environment: crate::session_phase_env::SessionPhaseEnvironment {
                repo_revisions: Default::default(),
                ..self.session_phase_environment(self.phase_environment_for_request(request))
            },
        };

        let resolve_started = std::time::Instant::now();
        let mut resolve_backtracked = 0;
        let binary_selection_requested = request.options.usepkg;
        let mut resume_dropped = None;
        let (outcome, resolver_plan, resolved_sources) = if is_empty_resume_request(request) {
            let (mergelist, dropped) = match self.resume_plan(request)? {
                ResumePlan::Loaded { mergelist, dropped } => (mergelist, dropped),
                ResumePlan::Unsatisfied(_) => {
                    return Err(SessionError::Config(
                        "the resume list has unsatisfied dependencies".to_string(),
                    ));
                }
            };
            resume_dropped = Some(dropped);
            let plan = mergelist
                .iter()
                .map(|cpv| {
                    ResolverPlanItem::Merge(crate::depgraph::MergeItem {
                        cpv: cpv.clone(),
                        already_installed: false,
                        onlydeps_argument: false,
                        source: crate::depgraph::ResolvedPackageSource::Source,
                    })
                })
                .collect();
            (
                ResolveOutcome {
                    mergelist,
                    error: None,
                    unstable_keywords: Vec::new(),
                    p_mask_changes: Vec::new(),
                    license_changes: Vec::new(),
                    force_reinstall: BTreeSet::new(),
                    forced_rebuilds: Vec::new(),
                },
                plan,
                HashMap::new(),
            )
        } else if binary_selection_requested {
            self.resolve_binary_merge(request)?
        } else {
            let resolved = self.resolve_with_target_context(request);
            resolve_backtracked = resolved.backtracked;
            (resolved.outcome, resolved.plan, HashMap::new())
        };
        let resolve_millis =
            u64::try_from(resolve_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Some(ResolveFailure::Unsatisfied(atom)) = &outcome.error
            && request.options.usepkgonly
        {
            return Err(SessionError::Resolution(format!(
                "no binary package for {atom}"
            )));
        }
        if let Some(err) = &outcome.error {
            return Err(SessionError::Resolution(format!(
                "resolution failed: {err}"
            )));
        }
        let mergelist = resolver_plan_merges(&resolver_plan);
        // Scheduler's _mergelist holds the uninstall tasks too.
        let scheduled = resolver_plan.len();
        // On --resume, action_build hands the Scheduler
        // mtimedb["resume"]["favorites"], whose atoms (_args_set) decide
        // which merged packages go into the world file.
        let requested_cps = if resume_dropped.is_some() {
            self.resume_favorite_cps()?
        } else {
            self.requested_cps(request)
                .map_err(|err| SessionError::Config(format!("resolution failed: {err}")))?
        };
        if request.options.fetchonly || request.options.fetch_all_uri {
            let resolve_params = self.resolve_params(request);
            return crate::session_fetch::fetch_only(
                self,
                &resolve_params,
                ResolveOutcome {
                    mergelist,
                    error: None,
                    unstable_keywords: outcome.unstable_keywords,
                    p_mask_changes: outcome.p_mask_changes,
                    license_changes: outcome.license_changes,
                    force_reinstall: outcome.force_reinstall,
                    forced_rebuilds: outcome.forced_rebuilds,
                },
            );
        }

        // The per-package build dir layout (`PORTAGE_BUILDDIR`), under which the
        // build's `src_install` writes the install image (`D` = <build>/image).
        let build_root = self.eroot.join("var/tmp/portage");
        let build_dirs = |cpv: &str| BuildDirs::new(build_root.join(cpv), build_root.join(cpv));

        // Build phases for every package via the scheduler.
        let resolve_params = self.resolve_params(request);
        let spawner: &mut dyn crate::executor::PhaseSpawner = &mut session_spawner;
        let ebuilds = self.ebuild_paths(&mergelist);
        let dependencies = self.planned_dependencies(&mergelist, request);
        struct Plan {
            resolve_params: ResolveParams,
            available: PackageDb,
            ebuilds: HashMap<String, PathBuf>,
            dependencies: HashMap<String, Vec<String>>,
            root: PathBuf,
            eprefix: String,
            build_root: PathBuf,
            /// The binary packages' metadata (their build-info): a binary
            /// package's phases run with its own EAPI and USE.
            binary: HashMap<String, crate::dbapi::PackageMetadata>,
        }
        impl crate::executor::scheduler::PackagePlan for Plan {
            fn phase_context(&self, cpv: &str) -> PhaseContext {
                let binary = self.binary.get(cpv);
                let eapi = binary
                    .or_else(|| self.available.metadata(cpv))
                    .and_then(|m| m.eapi.clone())
                    .unwrap_or_else(|| "0".to_string());
                let build = self.build_root.join(cpv);
                let ebuild = self
                    .ebuilds
                    .get(cpv)
                    .cloned()
                    .unwrap_or_else(|| build.join("ebuild"));
                let ebuild_dir = ebuild
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| build.clone());
                PhaseContext {
                    ebuild,
                    cpv: cpv.to_string(),
                    eapi,
                    root: self.root.clone(),
                    eprefix: self.eprefix.clone(),
                    dirs: BuildDirs::new(build.clone(), ebuild_dir),
                    use_flags: match binary {
                        Some(metadata) => metadata.use_enabled.clone(),
                        None => self
                            .available
                            .metadata(cpv)
                            .map(|metadata| {
                                self.resolve_params
                                    .effective_use_for(cpv, metadata)
                                    .into_iter()
                                    .collect()
                            })
                            .unwrap_or_default(),
                    },
                }
            }

            fn dependencies(&self, cpv: &str) -> &[String] {
                self.dependencies.get(cpv).map_or(&[], Vec::as_slice)
            }
        }
        let mut plan = Plan {
            resolve_params,
            available: self.available.clone(),
            ebuilds,
            dependencies,
            root: self.eroot.clone(),
            eprefix: self.eprefix.clone(),
            build_root: build_root.clone(),
            binary: HashMap::new(),
        };

        let resume_buildpkg = self.resume_buildpkg(request)?;
        let resume_buildpkgonly = self.resume_buildpkgonly(request)?;
        let resume_getbinpkg = self.resume_getbinpkg(request)?;
        let resume_keep_going = self.resume_keep_going(request)?;
        let resume_onlydeps = self.resume_onlydeps(request)?;
        let resume_oneshot = self.resume_oneshot(request)?;
        let resume_usepkg = self.resume_usepkg(request)?;
        let resume_usepkgonly = self.resume_usepkgonly(request)?;
        let getbinpkg = resume_getbinpkg || request.options.getbinpkg.is_yes();
        let effective_usepkgonly = request.options.usepkgonly || resume_usepkgonly;
        let effective_buildpkgonly = request.options.buildpkgonly || resume_buildpkgonly;
        let keep_going = request.options.keep_going || resume_keep_going;
        let usepkg = request.options.usepkg
            || resume_usepkg
            || request.options.usepkgonly
            || resume_usepkgonly
            || getbinpkg;
        let mut binary_images = HashMap::new();
        if usepkg {
            let repository_policy = self.binary_repository_policy(request);
            for cpv in &mergelist {
                let selected_source = resolved_sources.get(cpv);
                if !resolved_sources.is_empty()
                    && !selected_source.is_some_and(|source| source.is_binary())
                {
                    continue;
                }
                let usepkg_selected = self.package_selected_by_filters(
                    cpv,
                    &request.options.usepkg_include,
                    &request.options.usepkg_exclude,
                ) && !(request.options.usepkg_exclude_live.is_yes()
                    && self
                        .available
                        .metadata(cpv)
                        .and_then(|metadata| metadata.raw("PROPERTIES"))
                        .is_some_and(|properties| {
                            properties.split_whitespace().any(|value| value == "live")
                        }));
                if !usepkg_selected {
                    if effective_usepkgonly {
                        return Err(SessionError::Config(format!("no binary package for {cpv}")));
                    }
                    continue;
                }
                let remote_allowed = getbinpkg
                    && self.package_selected_by_filters(
                        cpv,
                        &request.options.getbinpkg_include,
                        &request.options.getbinpkg_exclude,
                    );
                let selected_remote = matches!(
                    selected_source,
                    Some(crate::depgraph::ResolvedPackageSource::Binary { remote: true, .. })
                );
                if selected_remote && !remote_allowed {
                    if effective_usepkgonly {
                        return Err(SessionError::Config(format!("no binary package for {cpv}")));
                    }
                    continue;
                }
                let cp = crate::version::split_cpv(cpv).0;
                let role = if requested_cps.contains(&cp) {
                    crate::binrepo::BinaryPackageRole::Argument
                } else {
                    crate::binrepo::BinaryPackageRole::Dependency
                };
                let ebuild = if self.available.metadata(cpv).is_some() {
                    crate::binrepo::EbuildAvailability::Visible
                } else {
                    crate::binrepo::EbuildAvailability::Unavailable
                };
                let mut input = crate::binrepo::BinarySelectionInput::new(cpv, role, ebuild);
                if let Some(build_id) = selected_source
                    .and_then(crate::depgraph::ResolvedPackageSource::build_id)
                    .and_then(std::num::NonZeroU64::new)
                {
                    input = input.with_build_id(build_id);
                }
                if let Some(image) = crate::session_binpkg::extract_selected_binary_package(
                    self,
                    input,
                    repository_policy,
                    remote_allowed,
                )? {
                    if let ExtractedBinary::Image(binary) = &image {
                        plan.ebuilds.insert(cpv.clone(), binary.ebuild.clone());
                        plan.binary.insert(cpv.clone(), binary.metadata.clone());
                    }
                    binary_images.insert(cpv.clone(), image);
                } else if effective_usepkgonly {
                    return Err(SessionError::Config(format!("no binary package for {cpv}")));
                }
            }
        }
        // Scheduler._merge runs _run_pkg_pretend before any task (the
        // --fetchonly return above stands for its `if not
        // self._build_opts.fetchonly`); a failure returns FAILURE
        // (Scheduler.py:1949-1969). With --keep-going, Scheduler.merge drops
        // the failed packages, recalculates the resume list and runs _merge
        // again, so the remaining pkg_pretends run again (:1483-1519).
        let mut unavailable_cpvs = HashSet::new();
        let mut pretend = MergeReport::default();
        loop {
            let pending: Vec<String> = mergelist
                .iter()
                .filter(|cpv| {
                    !unavailable_cpvs.contains(*cpv)
                        && !self.cpv_depends_on_unavailable(cpv, &unavailable_cpvs, request)
                })
                .cloned()
                .collect();
            let failed = self.run_pkg_pretend(
                request,
                &pending,
                &plan,
                spawner,
                &build_root,
                &mut pretend,
                &mut unavailable_cpvs,
                &binary_images,
                effective_buildpkgonly,
            )?;
            if !failed || !keep_going {
                break;
            }
        }
        let pretend_failed = pretend.failed.is_some();
        // Scheduler.merge with --keep-going removes the failed packages from
        // the merge list before it runs _merge again.
        let mergelist: Vec<String> = mergelist
            .into_iter()
            .filter(|cpv| !(keep_going && unavailable_cpvs.contains(cpv)))
            .collect();
        let source_mergelist = mergelist
            .iter()
            .filter(|cpv| !binary_images.contains_key(*cpv))
            .cloned()
            .collect::<Vec<_>>();
        let mut report = if source_mergelist.is_empty() || (pretend_failed && !keep_going) {
            MergeReport::default()
        } else {
            // EbuildBuild._start_pre_clean (EbuildBuild.py:210-229) runs the
            // clean phase before it fetches and builds, then
            // _pre_clean_exit's prepare_build_dirs (:259-265), so a build
            // directory an earlier failed merge left (its
            // ${T}/environment, which config.environ would otherwise filter
            // the phases by, config.py:3237-3247) is not reused.
            for cpv in &source_mergelist {
                if build_root.join(cpv).is_dir() {
                    let context =
                        crate::executor::scheduler::PackagePlan::phase_context(&plan, cpv);
                    spawner.run_phase(
                        crate::executor::Phase::Clean,
                        &context.environment(crate::executor::Phase::Clean),
                    );
                }
            }
            self.prepare_build_dirs(&source_mergelist, &build_root)?;
            crate::session_fetch::fetch_only(
                self,
                &plan.resolve_params,
                ResolveOutcome {
                    mergelist: source_mergelist,
                    error: None,
                    unstable_keywords: Vec::new(),
                    p_mask_changes: Vec::new(),
                    license_changes: Vec::new(),
                    force_reinstall: BTreeSet::new(),
                    forced_rebuilds: Vec::new(),
                },
            )?
        };

        report.pretended = pretend.pretended;
        report.failed = pretend.failed;
        report.failed_stage = pretend.failed_stage;
        report.failed_log = pretend.failed_log;
        report.elog = pretend.elog;
        report.total = mergelist.len();
        report.scheduled = scheduled;
        report.merge_order = mergelist.clone();
        report.binary = binary_images
            .iter()
            .map(|(cpv, binary)| {
                let repo = match binary {
                    ExtractedBinary::Image(binary) => binary.metadata.repo.clone(),
                    // Unusable: never unpacked, so the index's repository.
                    ExtractedBinary::Unusable(_) => None,
                };
                (cpv.clone(), repo.unwrap_or_else(|| self.package_repo(cpv)))
            })
            .collect();
        report.resume = resume_dropped;
        report.backtracked = resolve_backtracked;
        report.resolve_millis = resolve_millis;
        // depgraph.saveNomergeFavorites (action_build, unless --resume): an
        // argument already installed and not merged goes into the world file.
        if !(request.options.oneshot
            || request.options.onlydeps
            || request.options.buildpkgonly
            || request.options.fetchonly
            || request.options.fetch_all_uri
            || request.options.resume)
        {
            let merging: HashSet<String> = mergelist
                .iter()
                .map(|cpv| crate::version::split_cpv(cpv).0)
                .collect();
            // Only plain atom arguments (__non_set_args__), not set members.
            let argument_cps: Vec<String> = request.targets.iter().map(Atom::cp).collect();
            let mut favorites: Vec<String> = argument_cps
                .iter()
                .filter(|cp| !merging.contains(*cp))
                .filter(|cp| {
                    self.installed
                        .cpv_all()
                        .iter()
                        .any(|cpv| crate::version::split_cpv(cpv).0 == **cp)
                })
                .filter(|cp| !self.world_contains(cp))
                .cloned()
                .collect();
            favorites.sort();
            favorites.dedup();
            for cp in &favorites {
                self.add_to_world(&format!("{cp}-0"))?;
            }
            report.nomerge_favorites = favorites;
        }
        let buildpkg = request.options.buildpkg || resume_buildpkg || effective_buildpkgonly;
        let buildpkgonly = effective_buildpkgonly;
        report.buildpkgonly = buildpkgonly;
        let oneshot = request.options.oneshot
            || request.options.onlydeps
            || resume_onlydeps
            || resume_oneshot
            || request.sets.iter().any(|set| set == "security");
        let planned_uninstalls: BTreeSet<String> = if buildpkgonly {
            BTreeSet::new()
        } else {
            resolver_plan
                .iter()
                .filter_map(|item| match item {
                    ResolverPlanItem::Uninstall { cpv, .. } => Some(cpv.clone()),
                    ResolverPlanItem::Merge(_) | ResolverPlanItem::SolvedBlocker { .. } => None,
                })
                .collect()
        };
        let jobs = self.tmpdir_gated_job_count(&request.options, &build_root);
        let parallel_factory = if planned_uninstalls.is_empty() {
            spawner_factory.as_mut()
        } else {
            None
        };
        let (scheduler_error, scheduler_cancellation) = if pretend_failed && !keep_going {
            // Nothing ran: the whole list stays for --resume.
            report.remaining = mergelist.clone();
            (None, None)
        } else if let Some(factory) = parallel_factory {
            self.run_parallel_merge_loop(
                request,
                &mergelist,
                &plan,
                &binary_images,
                &build_root,
                &requested_cps,
                buildpkg,
                buildpkgonly,
                oneshot,
                keep_going,
                jobs,
                spawner,
                command_runner,
                &mut **factory,
                scheduler_ready,
                &image_for,
                &mut report,
                &mut unavailable_cpvs,
            )?
        } else {
            let mut merge_index = 0;
            for operation in &resolver_plan {
                let cpv = match operation {
                    ResolverPlanItem::Uninstall { cpv, .. } => {
                        if !buildpkgonly {
                            self.unmerge_resolver_package(
                                cpv,
                                &planned_uninstalls,
                                spawner,
                                command_runner,
                                &mut report.elog,
                            )?;
                            report.unmerged.push(cpv.clone());
                        }
                        continue;
                    }
                    // A solved blocker is only listed; nothing runs for it.
                    ResolverPlanItem::SolvedBlocker { .. } => continue,
                    ResolverPlanItem::Merge(item) => &item.cpv,
                };
                // A package whose pkg_pretend failed left the merge list.
                if !mergelist.contains(cpv) {
                    continue;
                }
                let index = merge_index;
                merge_index += 1;
                // Dropped by resume_depgraph after an earlier failure.
                if unavailable_cpvs.contains(cpv) {
                    continue;
                }
                if keep_going && self.cpv_depends_on_unavailable(cpv, &unavailable_cpvs, request) {
                    report.remaining.push(cpv.clone());
                    unavailable_cpvs.insert(cpv.clone());
                    continue;
                }
                let built = match binary_images.get(cpv) {
                    Some(ExtractedBinary::Image(_)) => true,
                    Some(ExtractedBinary::Unusable(unusable)) => {
                        self.record_unusable_binary(request, &mut report, cpv, &plan, unusable)?;
                        false
                    }
                    None => {
                        let build_mergelist = vec![cpv.clone()];
                        let schedule = {
                            let mut scheduler = Scheduler::new(RunMode::BuildOnly, spawner);
                            scheduler.run(&build_mergelist, &plan)
                        };
                        let ctx =
                            crate::executor::scheduler::PackagePlan::phase_context(&plan, cpv);
                        report.console.entry(cpv.clone()).or_default().build =
                            phase_console(&ctx, &crate::executor::phase::build_phases(&ctx.eapi));
                        schedule.is_complete()
                    }
                };
                {
                    if !built {
                        self.record_failed_build(
                            request,
                            &mut report,
                            &mut unavailable_cpvs,
                            cpv,
                            &plan,
                        );
                        if keep_going {
                            self.keep_going_drop(
                                request,
                                &mergelist[index + 1..],
                                &mut report,
                                &mut unavailable_cpvs,
                            );
                            continue;
                        }
                        report.remaining = mergelist[index + 1..].to_vec();
                        break;
                    }
                }
                let ctx = crate::executor::scheduler::PackagePlan::phase_context(&plan, cpv);
                let image = binary_image(binary_images.get(cpv))
                    .map(|binary| binary.image.clone())
                    .or_else(|| image_for(cpv))
                    .unwrap_or_else(|| build_dirs(cpv).image_dir.clone());
                if !self.complete_built_package(
                    cpv,
                    &ctx,
                    &image,
                    &requested_cps,
                    buildpkg
                        && !self
                            .package_matches_option_atoms(cpv, &request.options.buildpkg_exclude),
                    buildpkgonly,
                    oneshot,
                    &request.options,
                    spawner,
                    command_runner,
                    &mut report,
                )? {
                    self.record_failed_install(
                        request,
                        &mut report,
                        &mut unavailable_cpvs,
                        cpv,
                        &plan,
                    );
                    if keep_going {
                        self.keep_going_drop(
                            request,
                            &mergelist[index + 1..],
                            &mut report,
                            &mut unavailable_cpvs,
                        );
                        continue;
                    }
                    report.remaining = mergelist[index + 1..].to_vec();
                    break;
                }
            }
            (None, None)
        };
        let resume_cpvs: Vec<String> = mergelist
            .iter()
            .filter(|cpv| unavailable_cpvs.contains(*cpv) || report.remaining.contains(*cpv))
            .cloned()
            .collect();
        if self.fail_clean_enabled(&request.options) {
            for cpv in &unavailable_cpvs {
                let path = build_root.join(cpv);
                if let Err(error) = std::fs::remove_dir_all(&path)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(SessionError::Io(format!("{}: {error}", path.display())));
                }
            }
        }
        self.save_resume_state(
            &resume_cpvs,
            ResumeOptionState {
                getbinpkg,
                usepkgonly: effective_usepkgonly,
                usepkg,
                buildpkg,
                buildpkgonly: effective_buildpkgonly,
                keep_going,
                onlydeps: request.options.onlydeps || resume_onlydeps,
                oneshot,
                deep: request.options.deep
                    || (is_empty_resume_request(request) && self.resume_option_enabled("deep")?),
                update: request.options.update
                    || (is_empty_resume_request(request)
                        && self.resume_option_enabled("update")?),
                ..ResumeOptionState::default()
            },
            &request.raw_args,
        )?;
        if let Some(error) = scheduler_error {
            return Err(SessionError::Io(format!("jobserver: {error}")));
        }
        if let Some(crate::executor::CancellationReason::Signal(signal)) = scheduler_cancellation {
            return Err(SessionError::Io(format!(
                "merge cancelled by signal {signal}"
            )));
        }
        self.persist_merged_security_advisories(request, &report.merged)?;
        Ok(report)
    }

    /// The metadata of the merge task `cpv` stands for: a binary package's
    /// own (its unpacked build-info, Package.built) when the task merges an
    /// unpacked binary, else the ebuild's.
    fn merge_task_metadata<'a>(
        &'a self,
        cpv: &str,
        binary_images: &'a HashMap<String, ExtractedBinary>,
    ) -> Option<&'a crate::dbapi::PackageMetadata> {
        match binary_images.get(cpv) {
            Some(ExtractedBinary::Image(binary)) => Some(&binary.metadata),
            Some(ExtractedBinary::Unusable(_)) | None => self.available.metadata(cpv),
        }
    }

    /// Scheduler._pkg_needs_pretend (Scheduler.py:938-944) for a merge task:
    /// `pkg.eapi not in ("0", "1", "2", "3") and "pretend" in
    /// pkg.defined_phases`, read from the task's own Package, so a binary
    /// package's metadata decides (even when its ebuild is gone).
    fn pkg_needs_pretend(metadata: Option<&crate::dbapi::PackageMetadata>) -> bool {
        metadata.is_some_and(|metadata| {
            !matches!(
                metadata.eapi.as_deref().unwrap_or("0"),
                "0" | "1" | "2" | "3"
            ) && metadata
                .raw("DEFINED_PHASES")
                .unwrap_or_default()
                .split_whitespace()
                .any(|phase| phase == "pretend")
        })
    }

    /// One `_run_pkg_pretend` pass over `mergelist` (Scheduler.py:946-1006,
    /// 1046-1350), run serially: with several jobs Portage runs the phases
    /// concurrently but emits each result in mergelist order, which is what
    /// the output shows. For each package that needs it: the clean phase
    /// when its build dir exists (bug #390711), prepare_build_dirs,
    /// REPLACING_VERSIONS, the pretend phase, elog_process, and the clean
    /// phase after a success. Without buffering (one job) the phase output
    /// goes to stdout as the phase writes it; buffered, PORTAGE_LOG_FILE
    /// points at a capture file, so the replayed output is what the log got
    /// (the header EbuildPhase writes for the pretend phase included).
    /// A failure is recorded as _record_pkg_failure does. Returns whether a
    /// pkg_pretend failed.
    ///
    /// `_check_temp_dir` (:1098-1102) has no counterpart: the session
    /// creates the build dirs under PORTAGE_TMPDIR and fails the merge when
    /// it cannot. Binary packages run the pkg_pretend of the ebuild their
    /// phases use here (the plan's phase context), as their preinst and
    /// postinst do; the port does not unpack a binpkg's build-info for
    /// phases.
    #[allow(clippy::too_many_arguments)]
    fn run_pkg_pretend(
        &self,
        request: &EmergeRequest,
        mergelist: &[String],
        plan: &dyn crate::executor::scheduler::PackagePlan,
        spawner: &mut dyn crate::executor::PhaseSpawner,
        build_root: &Path,
        report: &mut MergeReport,
        failed_cpvs: &mut HashSet<String>,
        binary_images: &HashMap<String, ExtractedBinary>,
        buildpkgonly: bool,
    ) -> Result<bool, SessionError> {
        use crate::executor::Phase;

        let pretend_pkgs: Vec<&String> = mergelist
            .iter()
            .filter(|cpv| Self::pkg_needs_pretend(self.merge_task_metadata(cpv, binary_images)))
            .collect();
        // max_jobs is True (unlimited) for --jobs without a count;
        // buffered = max(1, min(max_jobs, len(pretend_pkgs))) > 1.
        let max_jobs = if request.options.jobs.is_none() && request.options.jobs_auto.is_yes() {
            pretend_pkgs.len()
        } else {
            requested_job_count(&request.options)
        };
        let buffered = max_jobs.min(pretend_pkgs.len()) > 1;
        let session_environment = self.phase_environment_for_request(request);
        let mut failed = false;
        for cpv in pretend_pkgs {
            let context = plan.phase_context(cpv);
            if build_root.join(cpv).is_dir() {
                spawner.run_phase(Phase::Clean, &context.environment(Phase::Clean));
            }
            self.prepare_build_dirs(std::slice::from_ref(cpv), build_root)?;
            let package_environment =
                self.package_phase_environment(&context, session_environment.clone());
            let build_log = package_environment
                .as_ref()
                .and_then(crate::executor::ebuild_sh::build_log_file);
            let log_start = build_log
                .as_deref()
                .and_then(|log| std::fs::metadata(log).ok())
                .map_or(0, |metadata| metadata.len());
            let mut environment = context.environment(Phase::PkgPretend);
            // _run_pkg_pretend_one (Scheduler.py:1262-1275): a built package
            // runs from its build-info with EMERGE_FROM=MERGE_TYPE=binary; an
            // ebuild with EMERGE_FROM=ebuild and MERGE_TYPE buildonly under
            // --buildpkgonly, else source.
            let (emerge_from, merge_type) = if matches!(
                binary_images.get(cpv.as_str()),
                Some(ExtractedBinary::Image(_))
            ) {
                ("binary", "binary")
            } else if buildpkgonly {
                ("ebuild", "buildonly")
            } else {
                ("ebuild", "source")
            };
            environment.insert("EMERGE_FROM".to_string(), emerge_from.to_string());
            environment.insert("MERGE_TYPE".to_string(), merge_type.to_string());
            environment.insert(
                "REPLACING_VERSIONS".to_string(),
                self.replacing_versions(cpv, self.merge_task_metadata(cpv, binary_images))
                    .join(" "),
            );
            let outcome = spawner.run_phase(Phase::PkgPretend, &environment);
            let output = if buffered {
                build_log
                    .as_deref()
                    .and_then(|log| std::fs::read(log).ok())
                    .map(|bytes| {
                        let start = usize::try_from(log_start).unwrap_or(usize::MAX);
                        String::from_utf8_lossy(bytes.get(start..).unwrap_or_default()).into_owned()
                    })
                    .unwrap_or_default()
            } else {
                std::fs::read(
                    context
                        .dirs
                        .temp_dir
                        .join(format!("{}.log", Phase::PkgPretend.func_name())),
                )
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default()
            };
            // portage.elog.elog_process(x.cpv, settings)
            if let Some(environment) = &package_environment {
                self.record_elog(report, cpv, environment, &[]);
            }
            if outcome.success {
                spawner.run_phase(Phase::Clean, &context.environment(Phase::Clean));
                report.pretended.push(PretendResult {
                    cpv: cpv.clone(),
                    output,
                    failed: None,
                });
            } else {
                failed = true;
                record_failed_package(
                    report,
                    failed_cpvs,
                    cpv,
                    FailedStage::Pretend,
                    package_environment.as_ref(),
                );
                report.pretended.push(PretendResult {
                    cpv: cpv.clone(),
                    output,
                    failed: Some(build_log),
                });
            }
        }
        Ok(failed)
    }

    /// REPLACING_VERSIONS as _run_pkg_pretend_one sets it (Scheduler.py:
    /// 1296-1302): the versions of the installed packages matching the slot
    /// atom or `=cpv`, in the order of the Python set they are joined from.
    /// `metadata` is the merge task's own (x.slot_atom).
    fn replacing_versions(
        &self,
        cpv: &str,
        metadata: Option<&crate::dbapi::PackageMetadata>,
    ) -> Vec<String> {
        let (cp, _) = crate::version::split_cpv(cpv);
        let slot = metadata
            .and_then(|metadata| metadata.slot.clone())
            .unwrap_or_else(|| "0".to_string());
        let versions: Vec<String> = self
            .installed
            .cpv_all()
            .into_iter()
            .filter(|installed| {
                let (installed_cp, _) = crate::version::split_cpv(installed);
                installed_cp == cp
                    && (installed == cpv
                        || self
                            .installed
                            .metadata(installed)
                            .and_then(|metadata| metadata.slot.as_deref())
                            .unwrap_or("0")
                            == slot)
            })
            .filter_map(|installed| crate::version::split_cpv(&installed).1)
            .collect();
        crate::pyset::str_set_order(&versions)
    }

    /// A package whose build failed: recorded like any failed merge, and,
    /// as EbuildPhase's die hooks run elog_process for it, its ebuild
    /// messages go to the elog echo summary post_emerge prints.
    /// Its build log is the PORTAGE_LOG_FILE its phases ran with (the
    /// Scheduler keeps it as failed_pkg.build_log for _failed_pkg_msg),
    /// looked up from the same phase environment the session's spawner
    /// gives it.
    fn record_failed_build(
        &self,
        request: &EmergeRequest,
        report: &mut MergeReport,
        failed_cpvs: &mut HashSet<String>,
        cpv: &str,
        plan: &dyn crate::executor::scheduler::PackagePlan,
    ) {
        // EbuildPhase._post_phase_exit (EbuildPhase.py:484-487) writes
        // "!!! post <phase> failed; exiting." when the phase's post-phase
        // commands fail, before the build's failure is handled.
        if let Some(phase) =
            crate::executor::ebuild_sh::failed_post_phase(&plan.phase_context(cpv).dirs.build_dir)
        {
            report.failed_post_phases.push(phase);
        }
        let environment = self.failed_package_environment(request, cpv, plan);
        record_failed_package(
            report,
            failed_cpvs,
            cpv,
            FailedStage::Build,
            environment.as_ref(),
        );
        if let Some(environment) = environment {
            self.record_elog(report, cpv, &environment, &[]);
        }
    }

    /// elog_process for `cpv` with the echo module (mod_echo.process): its
    /// messages, and the log file the summary names when the build log is
    /// kept in PORT_LOGDIR:
    ///
    /// ```python
    /// logfile = None
    /// if (key == mysettings.mycpv and "PORT_LOGDIR" in mysettings
    ///         and "PORTAGE_LOG_FILE" in mysettings):
    ///     logfile = mysettings["PORTAGE_LOG_FILE"]
    /// ```
    fn record_elog(
        &self,
        report: &mut MergeReport,
        cpv: &str,
        environment: &BTreeMap<String, String>,
        merge_messages: &[crate::executor::collision::ElogLine],
    ) {
        let merge_messages: Vec<PhaseElogLine> = merge_messages
            .iter()
            .map(|line| ("preinst", line.clone()))
            .collect();
        let messages = self.collected_elog(Some(environment), &merge_messages);
        if messages.is_empty() {
            return;
        }
        let log_file = environment
            .get("PORT_LOGDIR")
            .is_some_and(|logdir| !logdir.is_empty())
            .then(|| crate::executor::ebuild_sh::build_log_file(environment))
            .flatten();
        report.elog.push(ElogEntry {
            cpv: cpv.to_string(),
            log_file,
            messages,
        });
    }

    /// Binpkg._unpack_metadata for a package that failed verification
    /// (Binpkg.py:345-349, 458-470): ">>> Extracting info", then "!!! Error
    /// extracting '<path>', <error>" go to the package's build log (the
    /// task is in background mode under the Scheduler's, and they are
    /// what Scheduler.merge shows of the failed package's log), and what
    /// gpkg wrote to stderr goes there. The caller records the failed build.
    fn record_unusable_binary(
        &self,
        request: &EmergeRequest,
        report: &mut MergeReport,
        cpv: &str,
        plan: &dyn crate::executor::scheduler::PackagePlan,
        unusable: &crate::session_binpkg::BinpkgUnusable,
    ) -> Result<(), SessionError> {
        report.stderr.push_str(&unusable.stderr);
        let Some(log) = self
            .failed_package_environment(request, cpv, plan)
            .as_ref()
            .and_then(crate::executor::ebuild_sh::build_log_file)
        else {
            return Ok(());
        };
        let io_error =
            |error: std::io::Error| SessionError::Io(format!("{}: {error}", log.display()));
        if let Some(parent) = log.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(io_error)?;
        std::io::Write::write_all(
            &mut file,
            format!(
                ">>> Extracting info\n!!! Error extracting '{}', {}\n",
                unusable.path.display(),
                unusable.error
            )
            .as_bytes(),
        )
        .map_err(io_error)
    }

    /// A package whose image failed to install (Scheduler._merge_exit's
    /// failure), with its build log as for a failed build.
    fn record_failed_install(
        &self,
        request: &EmergeRequest,
        report: &mut MergeReport,
        failed_cpvs: &mut HashSet<String>,
        cpv: &str,
        plan: &dyn crate::executor::scheduler::PackagePlan,
    ) {
        let environment = self.failed_package_environment(request, cpv, plan);
        record_failed_package(
            report,
            failed_cpvs,
            cpv,
            FailedStage::Install,
            environment.as_ref(),
        );
    }

    /// The phase environment the session's spawner (SessionEbuildSpawner)
    /// gave `cpv`'s phases; None when package.env failed, as the phases did
    /// then without choosing a log.
    fn failed_package_environment(
        &self,
        request: &EmergeRequest,
        cpv: &str,
        plan: &dyn crate::executor::scheduler::PackagePlan,
    ) -> Option<BTreeMap<String, String>> {
        self.package_phase_environment(
            &plan.phase_context(cpv),
            self.phase_environment_for_request(request),
        )
    }

    /// The environment SessionEbuildSpawner::run_phase gives a package's
    /// pkg_setup, built by the same SessionPhaseEnvironment::configure (the
    /// configuration, its context's, the session's `session_environment`,
    /// then its package.env and config.setcpv settings). None when
    /// package.env fails, as the phases did then.
    fn package_phase_environment(
        &self,
        context: &crate::executor::PhaseContext,
        session_environment: BTreeMap<String, String>,
    ) -> Option<BTreeMap<String, String>> {
        let phase = crate::executor::Phase::PkgSetup;
        // The phases already computed PORTAGE_REPO_REVISIONS through the
        // spawner's own RepoRevisions; a fresh one here would compute it again
        // (and run the repository's git a second time). The log and elog
        // settings this environment is read for do not depend on it.
        crate::session_phase_env::SessionPhaseEnvironment {
            repo_revisions: Default::default(),
            ..self.session_phase_environment(session_environment)
        }
        .configure(phase, &context.environment(phase))
        .ok()
    }

    fn fail_clean_enabled(&self, options: &EmergeOptions) -> bool {
        match options.fail_clean {
            crate::cli::YesNo::Yes => true,
            crate::cli::YesNo::No => false,
            crate::cli::YesNo::Unset => self
                .configured_tokens("FEATURES")
                .iter()
                .any(|feature| feature == "fail-clean"),
        }
    }

    fn tmpdir_gated_job_count(&self, options: &EmergeOptions, build_root: &Path) -> usize {
        let jobs = requested_job_count(options);
        let Some(required_gb) = options.jobs_tmpdir_require_free_gb else {
            return jobs;
        };
        if jobs <= 1 || required_gb <= 0 {
            return jobs;
        }
        let Some(available) = available_space_bytes(build_root) else {
            return jobs;
        };
        let gib = 1024_u128 * 1024 * 1024;
        let required = (required_gb as u128)
            .saturating_mul(gib)
            .saturating_add((jobs.saturating_sub(1) as u128).saturating_mul(gib));
        if available < required { 1 } else { jobs }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_parallel_merge_loop(
        &self,
        request: &EmergeRequest,
        mergelist: &[String],
        plan: &dyn crate::executor::scheduler::PackagePlan,
        binary_images: &HashMap<String, ExtractedBinary>,
        build_root: &Path,
        requested_cps: &HashSet<String>,
        buildpkg: bool,
        buildpkgonly: bool,
        oneshot: bool,
        keep_going: bool,
        jobs: usize,
        merge_spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
        spawner_factory: &mut dyn FnMut(
            &str,
            crate::executor::CancellationToken,
        ) -> crate::executor::ScheduledTask,
        scheduler_ready: &mut dyn FnMut(crate::executor::CancellationToken),
        image_for: &impl Fn(&str) -> Option<PathBuf>,
        report: &mut MergeReport,
        unavailable_cpvs: &mut HashSet<String>,
    ) -> Result<(Option<String>, Option<crate::executor::CancellationReason>), SessionError> {
        use crate::executor::{RunMode, ScheduleStop, Scheduler};

        let mut pending: HashSet<String> = mergelist.iter().cloned().collect();
        let mut completed = HashSet::new();
        let mut jobserver = inherited_jobserver();
        let mut scheduler_error = None;
        let mut scheduler_cancellation = None;
        while !pending.is_empty() {
            let blocked: Vec<String> = mergelist
                .iter()
                .filter(|cpv| pending.contains(*cpv))
                .filter(|cpv| {
                    plan.dependencies(cpv)
                        .iter()
                        .any(|dependency| unavailable_cpvs.contains(dependency))
                })
                .cloned()
                .collect();
            for cpv in blocked {
                pending.remove(&cpv);
                unavailable_cpvs.insert(cpv.clone());
                report.remaining.push(cpv);
            }
            if pending.is_empty() {
                break;
            }

            let mut ready: Vec<String> = mergelist
                .iter()
                .filter(|cpv| pending.contains(*cpv))
                .filter(|cpv| {
                    plan.dependencies(cpv)
                        .iter()
                        .all(|dependency| completed.contains(dependency))
                })
                .cloned()
                .collect();
            if ready.is_empty()
                && let Some(cycle_breaker) = mergelist.iter().find(|cpv| pending.contains(*cpv))
            {
                ready.push(cycle_breaker.clone());
            }

            let source_ready: Vec<String> = ready
                .iter()
                .filter(|cpv| !binary_images.contains_key(*cpv))
                .cloned()
                .collect();
            let mut build_results = HashMap::new();
            let mut cancelled = false;
            if !source_ready.is_empty() {
                let schedule = {
                    let mut scheduler =
                        Scheduler::with_cancellable_jobs(RunMode::BuildOnly, jobs, spawner_factory)
                            .with_keep_going(keep_going);
                    let mut load_reader = system_load_average;
                    if let Some(limit) = request.options.load_average_limit {
                        scheduler = scheduler.with_load_average(limit, &mut load_reader);
                    }
                    if let Some(jobserver) = jobserver.as_mut() {
                        scheduler = scheduler.with_jobserver(jobserver);
                    }
                    scheduler_ready(scheduler.cancellation_token());
                    scheduler.run(&source_ready, plan)
                };
                for record in schedule.records {
                    build_results.insert(record.cpv, record.success);
                }
                match schedule.stop_reason {
                    Some(ScheduleStop::Cancelled(reason)) => {
                        cancelled = true;
                        scheduler_cancellation = Some(reason);
                    }
                    Some(ScheduleStop::Jobserver(error)) => scheduler_error = Some(error),
                    None => {}
                }
            }
            if cancelled || scheduler_error.is_some() {
                report.remaining = mergelist
                    .iter()
                    .filter(|cpv| pending.contains(*cpv))
                    .cloned()
                    .collect();
                break;
            }

            let mut stop = false;
            for cpv in ready {
                if !pending.contains(&cpv) {
                    continue;
                }
                if !binary_images.contains_key(&cpv) && !build_results.contains_key(&cpv) {
                    continue;
                }
                pending.remove(&cpv);
                let build_succeeded = match binary_images.get(&cpv) {
                    Some(ExtractedBinary::Image(_)) => true,
                    Some(ExtractedBinary::Unusable(unusable)) => {
                        self.record_unusable_binary(request, report, &cpv, plan, unusable)?;
                        false
                    }
                    None => build_results.get(&cpv).copied().unwrap_or(false),
                };
                if !binary_images.contains_key(&cpv) {
                    let context = plan.phase_context(&cpv);
                    report.console.entry(cpv.clone()).or_default().build = phase_console(
                        &context,
                        &crate::executor::phase::build_phases(&context.eapi),
                    );
                }
                if !build_succeeded {
                    self.record_failed_build(request, report, unavailable_cpvs, &cpv, plan);
                    if !keep_going {
                        stop = true;
                        break;
                    }
                    let rest: Vec<String> = mergelist
                        .iter()
                        .filter(|cpv| pending.contains(*cpv))
                        .cloned()
                        .collect();
                    self.keep_going_drop(request, &rest, report, unavailable_cpvs);
                    pending.retain(|cpv| !unavailable_cpvs.contains(cpv));
                    continue;
                }

                let context = plan.phase_context(&cpv);
                let image = binary_image(binary_images.get(&cpv))
                    .map(|binary| binary.image.clone())
                    .or_else(|| image_for(&cpv))
                    .unwrap_or_else(|| {
                        crate::executor::phase::BuildDirs::new(
                            build_root.join(&cpv),
                            build_root.join(&cpv),
                        )
                        .image_dir
                    });
                if self.complete_built_package(
                    &cpv,
                    &context,
                    &image,
                    requested_cps,
                    buildpkg
                        && !self
                            .package_matches_option_atoms(&cpv, &request.options.buildpkg_exclude),
                    buildpkgonly,
                    oneshot,
                    &request.options,
                    merge_spawner,
                    command_runner,
                    report,
                )? {
                    completed.insert(cpv);
                } else {
                    self.record_failed_install(request, report, unavailable_cpvs, &cpv, plan);
                    if !keep_going {
                        stop = true;
                        break;
                    }
                    let rest: Vec<String> = mergelist
                        .iter()
                        .filter(|cpv| pending.contains(*cpv))
                        .cloned()
                        .collect();
                    self.keep_going_drop(request, &rest, report, unavailable_cpvs);
                    pending.retain(|cpv| !unavailable_cpvs.contains(cpv));
                }
            }
            if stop {
                report.remaining = mergelist
                    .iter()
                    .filter(|cpv| pending.contains(*cpv))
                    .cloned()
                    .collect();
                break;
            }
        }
        Ok((scheduler_error, scheduler_cancellation))
    }

    fn resume_fetch_action(&self, request: &EmergeRequest) -> Result<MergeReport, SessionError> {
        let cpvs = match self.resume_plan(request)? {
            ResumePlan::Loaded { mergelist, .. } => mergelist,
            ResumePlan::Unsatisfied(_) => {
                return Err(SessionError::Config(
                    "the resume list has unsatisfied dependencies".to_string(),
                ));
            }
        };
        if cpvs.is_empty() {
            return Ok(MergeReport::default());
        }
        let outcome = ResolveOutcome {
            mergelist: cpvs,
            error: None,
            unstable_keywords: Vec::new(),
            p_mask_changes: Vec::new(),
            license_changes: Vec::new(),
            force_reinstall: BTreeSet::new(),
            forced_rebuilds: Vec::new(),
        };
        let resolve_params = self.resolve_params(request);
        crate::session_fetch::fetch_only(self, &resolve_params, outcome)
    }

    fn resume_fetch_report(&self, request: &EmergeRequest) -> Option<String> {
        match self.resume_fetchonly(request) {
            Ok(true) => Some(render_merge(self.resume_fetch_action(request))),
            Ok(false) => None,
            Err(err) => Some(format!("!!! {err}\n")),
        }
    }

    /// `--resume --pretend`: action_build displays the list resume_depgraph
    /// left (with its resume timing line) and writes the dropped tasks to
    /// stderr; dropping them is not a failure. The status comes from
    /// resume_plan's result and the rendered outcome's error.
    fn resume_pretend_streams(&self, request: &EmergeRequest) -> (String, String, Option<i32>) {
        let stats = ResolutionStats {
            resume: true,
            ..ResolutionStats::default()
        };
        let (cpvs, dropped) = match self.resume_plan(request) {
            Ok(ResumePlan::Loaded { mergelist, dropped }) => (mergelist, dropped),
            Ok(ResumePlan::Unsatisfied(deps)) => {
                return (
                    resolution_preamble(request, stats),
                    render_unsatisfied_resume(self, &deps),
                    Some(1),
                );
            }
            Err(err) => return (format!("!!! {err}\n"), String::new(), Some(1)),
        };
        if cpvs.is_empty() && dropped.is_empty() {
            return (nothing_to_resume(), String::new(), Some(0));
        }
        let outcome = ResolveOutcome {
            mergelist: cpvs,
            error: None,
            unstable_keywords: Vec::new(),
            p_mask_changes: Vec::new(),
            license_changes: Vec::new(),
            force_reinstall: BTreeSet::new(),
            forced_rebuilds: Vec::new(),
        };
        let (stdout, stderr) = render_plan_streams(
            request,
            &outcome,
            self,
            &crate::session_targets::ArgumentProblems::default(),
            None,
            stats,
            None,
            None,
            None,
        );
        let stderr = render_dropped_resume_tasks(self, &dropped) + &stderr;
        (stdout, stderr, Some(i32::from(outcome.error.is_some())))
    }

    /// The cps of the package atoms among the saved resume favorites (set
    /// names are not package atoms).
    fn resume_favorite_cps(&self) -> Result<HashSet<String>, SessionError> {
        use crate::executor::mtimedb::MtimeDb;

        let mtimedb =
            MtimeDb::load(&self.eroot).map_err(|error| SessionError::Io(error.to_string()))?;
        Ok(mtimedb
            .resume()
            .map(|resume| resume.favorites())
            .unwrap_or_default()
            .iter()
            .filter_map(|favorite| self.expand_raw_target(favorite).ok())
            .filter_map(|target| {
                Atom::parse_with_options(&target, SESSION_DEPENDENCY_ATOM_OPTIONS).ok()
            })
            .map(|atom| atom.cp())
            .collect())
    }

    fn resume_usepkgonly(&self, request: &EmergeRequest) -> Result<bool, SessionError> {
        if !is_empty_resume_request(request) || request.options.usepkgonly {
            return Ok(false);
        }
        self.resume_option_enabled("usepkgonly")
    }

    fn resume_usepkg(&self, request: &EmergeRequest) -> Result<bool, SessionError> {
        if !is_empty_resume_request(request) || request.options.usepkg {
            return Ok(false);
        }
        self.resume_option_enabled("usepkg")
    }

    fn resume_getbinpkg(&self, request: &EmergeRequest) -> Result<bool, SessionError> {
        if !is_empty_resume_request(request) || request.options.getbinpkg.is_yes() {
            return Ok(false);
        }
        self.resume_option_enabled("getbinpkg")
    }

    fn resume_buildpkgonly(&self, request: &EmergeRequest) -> Result<bool, SessionError> {
        if !is_empty_resume_request(request) || request.options.buildpkgonly {
            return Ok(false);
        }
        self.resume_option_enabled("buildpkgonly")
    }

    fn resume_buildpkg(&self, request: &EmergeRequest) -> Result<bool, SessionError> {
        if !is_empty_resume_request(request) || request.options.buildpkg {
            return Ok(false);
        }
        self.resume_option_enabled("buildpkg")
    }

    fn resume_keep_going(&self, request: &EmergeRequest) -> Result<bool, SessionError> {
        if !is_empty_resume_request(request) || request.options.keep_going {
            return Ok(false);
        }
        self.resume_option_enabled("keep-going")
    }

    fn resume_onlydeps(&self, request: &EmergeRequest) -> Result<bool, SessionError> {
        if !is_empty_resume_request(request) || request.options.onlydeps {
            return Ok(false);
        }
        self.resume_option_enabled("onlydeps")
    }

    fn resume_oneshot(&self, request: &EmergeRequest) -> Result<bool, SessionError> {
        if !is_empty_resume_request(request) || request.options.oneshot {
            return Ok(false);
        }
        self.resume_option_enabled("oneshot")
    }

    fn resume_fetchonly(&self, request: &EmergeRequest) -> Result<bool, SessionError> {
        if !is_empty_resume_request(request) {
            return Ok(false);
        }
        if request.options.fetchonly || request.options.fetch_all_uri {
            return Ok(true);
        }
        self.resume_option_enabled("fetchonly")
    }

    pub(crate) fn resume_option_enabled(&self, option: &str) -> Result<bool, SessionError> {
        use crate::executor::mtimedb::{MtimeDb, ResumeOptionValue};

        let mut mtimedb =
            MtimeDb::load(&self.eroot).map_err(|error| SessionError::Io(error.to_string()))?;
        if mtimedb.resume().is_none() && mtimedb.promote_resume_backup() {
            mtimedb
                .commit()
                .map_err(|error| SessionError::Io(error.to_string()))?;
        }
        if let Some(value) = mtimedb
            .resume()
            .and_then(|resume| resume.options().get(format!("--{option}").as_str()))
        {
            return Ok(match value {
                ResumeOptionValue::Bool(value) => *value,
                ResumeOptionValue::Integer(value) => *value != 0,
                ResumeOptionValue::Float(value) => *value != 0.0,
                ResumeOptionValue::String(value) => {
                    !matches!(value.as_str(), "n" | "no" | "false" | "False")
                }
                ResumeOptionValue::StringList(value) => !value.is_empty(),
            });
        }
        let path = self.resume_options_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text.lines().any(|line| line.trim() == option)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(SessionError::Io(format!("{}: {err}", path.display()))),
        }
    }

    fn saved_resume_is_empty(&self) -> bool {
        self.load_resume_state()
            .map_or(true, |cpvs| cpvs.is_empty())
    }

    pub(crate) fn load_resume_state(&self) -> Result<Vec<String>, SessionError> {
        use crate::executor::mtimedb::{MtimeDb, ResumeOperation};

        let mut mtimedb =
            MtimeDb::load(&self.eroot).map_err(|error| SessionError::Io(error.to_string()))?;
        if mtimedb.resume().is_none() && mtimedb.promote_resume_backup() {
            mtimedb
                .commit()
                .map_err(|error| SessionError::Io(error.to_string()))?;
        }
        if let Some(resume) = mtimedb.resume() {
            return Ok(resume
                .mergelist()
                .iter()
                .filter(|task| matches!(task.operation(), ResumeOperation::Merge))
                .map(|task| task.cpv().to_string())
                .collect());
        }
        let path = self.resume_state_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(SessionError::Io(format!("{}: {err}", path.display()))),
        }
    }

    fn save_resume_state(
        &self,
        remaining: &[String],
        options: ResumeOptionState,
        favorites: &[String],
    ) -> Result<(), SessionError> {
        use crate::executor::mtimedb::{
            MtimeDb,
            ResumeOperation,
            ResumePackageKind,
            ResumeState,
            ResumeTask,
        };

        let mut mtimedb =
            MtimeDb::load(&self.eroot).map_err(|error| SessionError::Io(error.to_string()))?;
        if remaining.is_empty() {
            mtimedb.clear_resume();
            mtimedb.clear_resume_backup();
        } else {
            let favorites = if favorites.is_empty() {
                mtimedb
                    .resume()
                    .map(|resume| resume.favorites().to_vec())
                    .unwrap_or_default()
            } else {
                favorites.to_vec()
            };
            let package_kind = if options.usepkgonly {
                ResumePackageKind::Binary
            } else {
                ResumePackageKind::Ebuild
            };
            let tasks = remaining
                .iter()
                .map(|cpv| {
                    ResumeTask::new(
                        package_kind.clone(),
                        &self.eroot,
                        cpv,
                        ResumeOperation::Merge,
                    )
                })
                .collect();
            let state = ResumeState::new(favorites, tasks, mtimedb_resume_options(options)?);
            if let Some(previous) = mtimedb.resume().cloned() {
                mtimedb.set_resume_backup(previous);
            }
            mtimedb.set_resume(state);
        }
        mtimedb
            .commit()
            .map_err(|error| SessionError::Io(error.to_string()))?;

        let path = self.resume_state_path();
        if remaining.is_empty() {
            if let Err(err) = std::fs::remove_file(&path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(SessionError::Io(format!("{}: {err}", path.display())));
            }
            let options_path = self.resume_options_path();
            if let Err(err) = std::fs::remove_file(&options_path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(SessionError::Io(format!(
                    "{}: {err}",
                    options_path.display()
                )));
            }
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| SessionError::Io(format!("{}: {err}", parent.display())))?;
        }
        std::fs::write(&path, format!("{}\n", remaining.join("\n")))
            .map_err(|err| SessionError::Io(format!("{}: {err}", path.display())))?;

        let options_path = self.resume_options_path();
        let mut text = String::new();
        if options.fetchonly {
            text.push_str("fetchonly\n");
        }
        if options.getbinpkg {
            text.push_str("getbinpkg\n");
        }
        if options.usepkgonly {
            text.push_str("usepkgonly\n");
        } else if options.usepkg {
            text.push_str("usepkg\n");
        }
        if options.buildpkg {
            text.push_str("buildpkg\n");
        }
        if options.buildpkgonly {
            text.push_str("buildpkgonly\n");
        }
        if options.keep_going {
            text.push_str("keep-going\n");
        }
        if options.onlydeps {
            text.push_str("onlydeps\n");
        }
        if options.oneshot {
            text.push_str("oneshot\n");
        }
        if !text.is_empty() {
            std::fs::write(&options_path, text)
                .map_err(|err| SessionError::Io(format!("{}: {err}", options_path.display())))?;
        } else if let Err(err) = std::fs::remove_file(&options_path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(SessionError::Io(format!(
                "{}: {err}",
                options_path.display()
            )));
        }
        Ok(())
    }

    fn resume_state_path(&self) -> PathBuf {
        self.eroot.join("var/cache/diverge/resume-list")
    }

    fn resume_options_path(&self) -> PathBuf {
        self.eroot.join("var/cache/diverge/resume-options")
    }

    /// Scheduler.merge under --keep-going after a failure (Scheduler.py:
    /// 1483-1519): the packages not yet merged go through resume_depgraph
    /// (`_calc_resume_list`), and the tasks it drops for an unsatisfied
    /// dependency never run.
    fn keep_going_drop(
        &self,
        request: &EmergeRequest,
        rest: &[String],
        report: &mut MergeReport,
        unavailable_cpvs: &mut HashSet<String>,
    ) {
        let remaining: Vec<String> = rest
            .iter()
            .filter(|cpv| !unavailable_cpvs.contains(*cpv))
            .cloned()
            .collect();
        let params = self.resolve_params(request);
        let (deep, update) = (params.deep, params.update);
        let dropped = match self.prune_resume_mergelist(&params, deep, update, remaining.clone()) {
            Ok((_, dropped)) => dropped.into_iter().map(|task| task.cpv).collect(),
            // The UnsatisfiedResumeDep ends the run: nothing more is merged.
            Err(_) => remaining,
        };
        for cpv in dropped {
            if unavailable_cpvs.insert(cpv.clone()) {
                report.remaining.push(cpv);
            }
        }
    }

    fn cpv_depends_on_unavailable(
        &self,
        cpv: &str,
        unavailable_cpvs: &HashSet<String>,
        request: &EmergeRequest,
    ) -> bool {
        if unavailable_cpvs.is_empty() {
            return false;
        }
        let Some(metadata) = self.available.metadata(cpv) else {
            return false;
        };
        let params = self.resolve_params(request);
        let use_list: Vec<&str> = params.use_flags.iter().map(String::as_str).collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        for key in &params.dep_keys {
            let Some(dep_str) = metadata.deps.get(key) else {
                continue;
            };
            let Ok(reduced) = use_reduce(dep_str, &options) else {
                continue;
            };
            if dependency_nodes_blocked(self, &reduced, unavailable_cpvs) {
                return true;
            }
        }
        false
    }

    fn planned_dependencies(
        &self,
        mergelist: &[String],
        request: &EmergeRequest,
    ) -> HashMap<String, Vec<String>> {
        let planned: HashSet<String> = mergelist.iter().cloned().collect();
        let positions: HashMap<&str, usize> = mergelist
            .iter()
            .enumerate()
            .map(|(index, cpv)| (cpv.as_str(), index))
            .collect();
        let params = self.resolve_params(request);
        let mut result = HashMap::new();
        for cpv in mergelist {
            let Some(metadata) = self.available.metadata(cpv) else {
                continue;
            };
            let effective_use = params.effective_use_for(cpv, metadata);
            let use_list: Vec<&str> = effective_use.iter().map(String::as_str).collect();
            let options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            let mut dependencies = HashSet::new();
            for key in &params.dep_keys {
                let Some(value) = metadata.deps.get(key) else {
                    continue;
                };
                let Ok(nodes) = use_reduce(value, &options) else {
                    continue;
                };
                collect_planned_dependencies(self, &nodes, &planned, &mut dependencies);
            }
            dependencies.remove(cpv);
            let mut dependencies: Vec<String> = dependencies.into_iter().collect();
            dependencies.sort_by_key(|dependency| {
                positions
                    .get(dependency.as_str())
                    .copied()
                    .unwrap_or(usize::MAX)
            });
            result.insert(cpv.clone(), dependencies);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_built_package(
        &self,
        cpv: &str,
        context: &crate::executor::PhaseContext,
        image: &Path,
        requested_cps: &HashSet<String>,
        buildpkg: bool,
        buildpkgonly: bool,
        oneshot: bool,
        options: &EmergeOptions,
        spawner: &mut dyn crate::executor::PhaseSpawner,
        command_runner: &mut dyn PostTransactionCommandRunner,
        report: &mut MergeReport,
    ) -> Result<bool, SessionError> {
        if !image.is_dir() {
            return Ok(false);
        }
        let noconfmem = options.noconfmem;
        let pkg_format = options.pkg_format.as_deref();
        // An image this merge built (not a binary package's): its build-info
        // gets what doebuild writes after src_install, and a binary package
        // made from it takes that directory as its metadata.
        let built = image == context.dirs.image_dir;
        // Binpkg runs the clean phase on the build directory before it
        // merges a binary package (Binpkg.py:306-315), so nothing an
        // earlier build left there (its ${T}/environment) is used.
        if !built {
            spawner.run_phase(
                crate::executor::Phase::Clean,
                &context.environment(crate::executor::Phase::Clean),
            );
        }
        if built {
            crate::session_build_info::write_post_install_metadata(self, cpv, context)?;
            let messages = crate::session_build_info::write_soname_metadata(self, cpv, context)?;
            let console = &mut report.console.entry(cpv.to_string()).or_default().install;
            for line in messages {
                console.push_str(&format!("{line}\n"));
            }
        }
        // EbuildBinpkg sets BUILD_ID in the settings under
        // binpkg-multi-instance (EbuildBinpkg.py:47-48), which every later
        // phase of the package gets.
        let mut build_id = None;
        if buildpkg {
            let build_info = crate::session_build_info::build_info_dir(context);
            let emitted = crate::session_binpkg::write_binary_package_with_format(
                self,
                cpv,
                image,
                pkg_format,
                built.then_some(build_info.as_path()),
            )?;
            if built {
                crate::session_build_info::record_binpkg_info(&build_info, &emitted)?;
            }
            build_id = emitted.build_id;
            report.packaged.push(cpv.to_string());
        }
        let phase_environment = |phase: crate::executor::Phase| {
            let mut environment = context.environment(phase);
            if let Some(build_id) = build_id {
                environment.insert("BUILD_ID".to_string(), build_id.to_string());
            }
            // doebuild_environment marks a binary package's phases
            // (doebuild.py:1310-1313): they start from its saved environment.
            if !built {
                environment.insert("EMERGE_FROM".to_string(), "binary".to_string());
            }
            environment
        };
        if buildpkgonly {
            return Ok(true);
        }
        // treewalk checks for file collisions before pkg_preinst
        // (vartree.py:4704-4944, then :4983). Its eerror/ewarn lines go
        // through _elog: the merge output (" * <line>", shown outside
        // background mode) and the elog messages of phase "preinst".
        let mut merge_messages = match self.file_collision_outcome(
            cpv,
            image,
            &context.use_flags,
            self.portage_quiet(options),
        )? {
            crate::executor::collision::CollisionOutcome::MergedDespite(lines) => lines,
            // The merge transaction refuses an aborted merge itself.
            crate::executor::collision::CollisionOutcome::Clean
            | crate::executor::collision::CollisionOutcome::Abort => Vec::new(),
        };
        let console = &mut report.console.entry(cpv.to_string()).or_default().install;
        for (_, line) in &merge_messages {
            console.push_str(&format!(" * {line}\n"));
        }
        let preinst = spawner.run_phase(
            crate::executor::Phase::PkgPreinst,
            &phase_environment(crate::executor::Phase::PkgPreinst),
        );
        report
            .console
            .entry(cpv.to_string())
            .or_default()
            .install
            .push_str(&phase_console(
                context,
                &[crate::executor::Phase::PkgPreinst],
            ));
        if !preinst.success {
            return Ok(false);
        }
        let cp = crate::version::split_cpv(cpv).0;
        let record_world = !(oneshot || !requested_cps.contains(&cp)) && !self.world_contains(&cp);
        let symlinks = crate::executor::merge::image_symlinks_in_merge_order(image, &self.eprefix);
        let mut removal_console = String::new();
        let mut removal_elog = Vec::new();
        // The image holds the files under ${D}${EPREFIX} (ED), which
        // dblink.treewalk merges into ${ROOT}${EPREFIX} (EROOT).
        let merged = self.install_image_with_options(
            cpv,
            &image.join(self.eprefix.trim_start_matches('/')),
            oneshot || !requested_cps.contains(&cp),
            noconfmem,
            Some(&context.use_flags),
            Some(&image.with_file_name("build-info"))
                .filter(|inforoot| inforoot.is_dir())
                .map(PathBuf::as_path),
            Some((&mut *spawner, &mut removal_console, &mut removal_elog)),
        )?;
        // dblink.mergeme, for a directory whose path holds a non-directory
        // (vartree.py:5761-5785): _eerror("preinst", msg) (written to the
        // merge output and kept for the elog), then the "bak" line.
        let console = &mut report.console.entry(cpv.to_string()).or_default().install;
        for (path, backup) in &merged.blocked_directories {
            let lines = [
                String::new(),
                "Installation of a directory is blocked by a file:".to_string(),
                format!("  '{}'", path.display()),
                "This file will be renamed to a different name:".to_string(),
                format!("  '{}'", backup.display()),
                String::new(),
            ];
            for line in lines {
                console.push_str(&format!(" * {line}\n"));
                merge_messages.push(("ERROR", line));
            }
            console.push_str(&format!(
                "bak {} {}.backup\n",
                path.display(),
                path.display()
            ));
        }
        console.push_str(&removal_console);
        // The replaced instances' messages: MergeProcess processes them
        // when it ends, before the new package's (_MergeProcess.py:318-323).
        report.elog.append(&mut removal_elog);
        // dblink.mergeme, once it merged a symlink (vartree.py:5676-5691):
        //
        //     if not (os.path.lexists(myrealto)
        //             or os.path.lexists(join(srcroot, myabsto))):
        //         self._eqawarn("preinst", [_("QA Notice: Symbolic link /%s "
        //             "points to /%s which does not exist.") % (relative_path, myabsto)])
        //
        // myrealto is myabsto under destroot (ROOT). Every file of the image
        // is merged (moved out of srcroot) before the symlinks whose target
        // was missing, so after the merge only ROOT is left to look at.
        // _elog writes the eqawarn line (" * <msg>") to the merge output.
        let root = self.target_root();
        let console = &mut report.console.entry(cpv.to_string()).or_default().install;
        for symlink in symlinks {
            if std::fs::symlink_metadata(root.join(&symlink.absto)).is_err() {
                console.push_str(&format!(
                    " * QA Notice: Symbolic link /{} points to /{} which does not exist.\n",
                    symlink.relative_path, symlink.absto
                ));
            }
        }
        report.merged.push(cpv.to_string());
        report.attempts.push(MergeAttempt {
            cpv: cpv.to_string(),
            failed: None,
        });
        if record_world {
            report.world_recorded.push((cpv.to_string(), cp.clone()));
        }
        // dblink.merge runs pkg_postinst with PORTAGE_UPDATE_ENV naming the
        // new entry's environment.bz2 (vartree.py:5264-5280): the phase
        // saves its environment there (phase-functions.sh:1091-1101).
        let mut postinst_environment = phase_environment(crate::executor::Phase::PkgPostinst);
        let update_environment = crate::vardb::vdb_path(&self.eroot)
            .join(cpv)
            .join("environment.bz2");
        postinst_environment.insert(
            "PORTAGE_UPDATE_ENV".to_string(),
            update_environment.to_string_lossy().into_owned(),
        );
        let postinst =
            spawner.run_phase(crate::executor::Phase::PkgPostinst, &postinst_environment);
        if postinst.success {
            crate::session_build_info::update_installed_environment(
                self,
                context,
                &update_environment,
            )?;
        }
        report
            .console
            .entry(cpv.to_string())
            .or_default()
            .install
            .push_str(&phase_console(
                context,
                &[crate::executor::Phase::PkgPostinst],
            ));
        // elog_process after the merge: the messages the phases logged,
        // with treewalk's own.
        if let Some(environment) = self.package_phase_environment(context, self.phase_environment())
        {
            self.record_elog(report, cpv, &environment, &merge_messages);
        }
        if !merged.contents.is_empty()
            && let Err(error) = self.run_post_transaction_hooks(command_runner)
        {
            return Err(SessionError::Io(format!(
                "{cpv} was merged into the filesystem and VDB; post-transaction hook failed: {error}"
            )));
        }
        // dblink.merge cleans the build directory once the package is
        // merged, unless pkg_postinst failed (bug #704866) or FEATURES has
        // noclean (vartree.py:6136-6154).
        if postinst.success
            && !self
                .configured_tokens("FEATURES")
                .iter()
                .any(|feature| feature == "noclean")
        {
            spawner.run_phase(
                crate::executor::Phase::Clean,
                &context.environment(crate::executor::Phase::Clean),
            );
        }
        Ok(postinst.success)
    }

    fn ebuild_paths(&self, cpvs: &[String]) -> HashMap<String, PathBuf> {
        cpvs.iter()
            .filter_map(|cpv| self.ebuild_path(cpv).map(|path| (cpv.clone(), path)))
            .collect()
    }

    fn ebuild_path(&self, cpv: &str) -> Option<PathBuf> {
        let (cp, _) = crate::version::split_cpv(cpv);
        let (category, package) = cp.split_once('/')?;
        let pf = cpv.split_once('/').map(|(_, pf)| pf)?;
        let repo_name = self.available.metadata(cpv).and_then(|m| m.repo.as_deref());

        match repo_name {
            Some(name) => {
                for repo in &self.repos {
                    if name != repo.name {
                        continue;
                    }
                    let path = repo
                        .location
                        .join(category)
                        .join(package)
                        .join(format!("{pf}.ebuild"));
                    if path.is_file() {
                        return Some(path);
                    }
                }
            }
            None => {
                for repo in &self.repos {
                    let path = repo
                        .location
                        .join(category)
                        .join(package)
                        .join(format!("{pf}.ebuild"));
                    if path.is_file() {
                        return Some(path);
                    }
                }
            }
        }
        None
    }

    /// Port of `emerge --config`: for each target atom, find the installed
    /// package(s) and run their `pkg_config` phase via the injectable
    /// [`crate::executor::PhaseSpawner`] against the configured `ROOT`. Reports
    /// which packages were (re)configured and which atoms had no installed
    /// match.
    pub fn config_action(
        &self,
        targets: &[String],
        spawner: &mut dyn crate::executor::PhaseSpawner,
    ) -> String {
        use crate::executor::phase::{BuildDirs, Phase, PhaseContext};
        let mut out = String::new();

        for target in targets {
            let matches = self.installed.match_str(target).unwrap_or_default();
            if matches.is_empty() {
                out.push_str(&format!("!!! '{target}' is not installed.\n"));
                continue;
            }
            for cpv in matches {
                let meta = self.installed.metadata(&cpv).cloned().unwrap_or_default();
                // The VDB entry dir for `category/pf` (cpv is `category/pf`).
                let pkg_dir = match cpv.split_once('/') {
                    Some((category, pf)) => {
                        crate::vardb::vdb_path(&self.eroot).join(category).join(pf)
                    }
                    None => crate::vardb::vdb_path(&self.eroot).join(&cpv),
                };
                let ctx = PhaseContext {
                    ebuild: pkg_dir.clone(),
                    cpv: cpv.clone(),
                    eapi: meta.eapi.clone().unwrap_or_else(|| "0".to_string()),
                    root: self.eroot.clone(),
                    eprefix: self.eprefix.clone(),
                    dirs: BuildDirs::new(pkg_dir.clone(), pkg_dir),
                    use_flags: meta.use_enabled.clone(),
                };
                let env = ctx.environment(Phase::PkgConfig);
                let outcome = spawner.run_phase(Phase::PkgConfig, &env);
                if outcome.success {
                    out.push_str(&format!(">>> Configured {cpv}.\n"));
                } else {
                    out.push_str(&format!(
                        "!!! Configuration of {cpv} failed: {}\n",
                        outcome.message.unwrap_or_default()
                    ));
                }
            }
        }
        out
    }

    /// [`Self::removal_argument_atoms`] in the order a Python set of the
    /// atom strings iterates (action_depclean and create_cleanlist walk
    /// args_set).
    pub(crate) fn removal_argument_atoms_in_set_order(&self, arguments: &[String]) -> Vec<Atom> {
        let atoms = self.removal_argument_atoms(arguments);
        let strings: Vec<String> = atoms.iter().map(ToString::to_string).collect();
        crate::pyset::str_set_order(&strings)
            .into_iter()
            .filter_map(|text| atoms.iter().find(|atom| atom.to_string() == text).cloned())
            .collect()
    }

    /// The atoms of action_depclean's args_set: action_uninstall's
    /// valid_atoms after `dep_expand(x, mydb=vardb)`, so a name without a
    /// category takes the category of the one installed cat/pn with that
    /// name (the non-virtual one of a virtual/non-virtual pair, as
    /// `cpv_expand` does), else `null` (`insert_category_into_atom(x,
    /// "null")`). Ambiguous names were rejected in
    /// [`Self::uninstall_arguments`]. Duplicates are dropped, as adding to a
    /// set does.
    fn removal_argument_atoms(&self, arguments: &[String]) -> Vec<Atom> {
        let mut atoms: Vec<Atom> = Vec::new();
        for argument in arguments {
            let expanded = self.expand_installed_short_name(argument);
            let expanded = if crate::atom::names_category(&expanded) {
                Some(expanded)
            } else {
                crate::atom::insert_category_into_atom(&expanded, "null")
            };
            let atom = expanded.and_then(|text| {
                Atom::parse_with_options(&text, SESSION_DEPENDENCY_ATOM_OPTIONS).ok()
            });
            if let Some(atom) = atom
                && !atoms
                    .iter()
                    .any(|seen| seen.to_string() == atom.to_string())
            {
                atoms.push(atom);
            }
        }
        atoms
    }

    /// Reports unsatisfied dependency atoms recorded by installed packages.
    pub fn broken_dependencies(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut broken = BTreeMap::new();
        for (cpv, metadata) in self.installed.iter() {
            let use_flags: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
            let use_list: Vec<&str> = use_flags.iter().map(String::as_str).collect();
            let options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            let eapi = metadata
                .eapi
                .as_deref()
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or_default();
            let mut missing = BTreeSet::new();
            for key in PACKAGE_DEPENDENCY_KEYS {
                if *key == "IDEPEND" && eapi < 8 {
                    continue;
                }
                let Some(value) = metadata.raw(key) else {
                    continue;
                };
                let Ok(nodes) = use_reduce(value, &options) else {
                    continue;
                };
                collect_unsatisfied_dependency_atoms(&nodes, &self.installed, &mut missing);
            }
            if !missing.is_empty() {
                broken.insert(cpv.to_string(), missing);
            }
        }
        broken
    }

    fn depclean_keep_set(
        &self,
        protected: &[String],
        params: &ResolveParams,
    ) -> Result<BTreeSet<String>, SessionError> {
        let mut keep = BTreeSet::new();
        let mut frontier = Vec::new();
        for value in protected {
            let atom = Atom::parse_with_options(value, SESSION_DEPENDENCY_ATOM_OPTIONS).map_err(
                |error| SessionError::Config(format!("invalid protected atom {value:?}: {error}")),
            )?;
            if let Some(cpv) = self.best_retainable_installed(&atom)
                && keep.insert(cpv.clone())
            {
                frontier.push(cpv);
            }
        }
        while let Some(cpv) = frontier.pop() {
            for (atom, _) in self.checked_installed_dependency_atoms(&cpv, params)? {
                if atom.blocker.is_some() {
                    continue;
                }
                if let Some(dependency) = self.installed.match_atom(&atom).pop()
                    && keep.insert(dependency.clone())
                {
                    frontier.push(dependency);
                }
            }
        }
        Ok(keep)
    }

    pub(crate) fn best_retainable_installed(&self, atom: &Atom) -> Option<String> {
        let installed = self.installed.match_atom(atom);
        installed
            .iter()
            .filter(|cpv| {
                let cp = crate::version::split_cpv(cpv).0;
                let slot = self
                    .installed
                    .metadata(cpv)
                    .and_then(|metadata| metadata.slot.as_deref())
                    .unwrap_or("0");
                self.available.match_atom(atom).iter().any(|available| {
                    crate::version::split_cpv(available).0 == cp
                        && self
                            .available
                            .metadata(available)
                            .and_then(|metadata| metadata.slot.as_deref())
                            .unwrap_or("0")
                            == slot
                })
            })
            .max_by(|left, right| crate::version::cpv_cmp(left, right))
            .cloned()
            .or_else(|| {
                installed
                    .into_iter()
                    .max_by(|a, b| crate::version::cpv_cmp(a, b))
            })
    }

    fn installed_dependency_atoms(&self, cpv: &str, params: &ResolveParams) -> Vec<(Atom, bool)> {
        self.checked_installed_dependency_atoms(cpv, params)
            .unwrap_or_default()
    }

    fn checked_installed_dependency_atoms(
        &self,
        cpv: &str,
        params: &ResolveParams,
    ) -> Result<Vec<(Atom, bool)>, SessionError> {
        let metadata = self.installed.metadata(cpv).ok_or_else(|| {
            SessionError::Vardb(format!("missing metadata for installed package {cpv}"))
        })?;
        let enabled = params.effective_use_for(cpv, metadata);
        let use_list: Vec<&str> = enabled.iter().map(String::as_str).collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        self.installed_dependency_atoms_with_options(cpv, params, &options)
    }

    fn installed_dependency_atoms_with_options(
        &self,
        cpv: &str,
        params: &ResolveParams,
        options: &UseReduceOptions<'_>,
    ) -> Result<Vec<(Atom, bool)>, SessionError> {
        let metadata = self.installed.metadata(cpv).ok_or_else(|| {
            SessionError::Vardb(format!("missing metadata for installed package {cpv}"))
        })?;
        let eapi = metadata
            .eapi
            .as_deref()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or_default();
        let mut atoms = Vec::new();
        for key in &params.dep_keys {
            if key == "IDEPEND" && eapi < 8 {
                continue;
            }
            let Some(value) = metadata.raw(key) else {
                continue;
            };
            let nodes = use_reduce(value, options).map_err(|error| {
                SessionError::Vardb(format!("invalid {key} metadata for {cpv}: {error}"))
            })?;
            let built_slot_operator = value
                .split_whitespace()
                .any(|token| token.contains(':') && token.trim_end_matches(')').ends_with('='));
            let start = atoms.len();
            collect_order_dependency_atoms(&nodes, &mut atoms).map_err(|(token, error)| {
                SessionError::Vardb(format!(
                    "invalid dependency atom {token:?} in {key} metadata for {cpv}: {error}"
                ))
            })?;
            if built_slot_operator {
                for (_, built) in &mut atoms[start..] {
                    *built = true;
                }
            }
        }
        Ok(atoms)
    }

    fn validate_depclean_dependency_metadata(
        &self,
        params: &ResolveParams,
    ) -> Result<(), SessionError> {
        let options = UseReduceOptions {
            matchall: true,
            ..UseReduceOptions::default()
        };
        for cpv in self.installed.cpv_all() {
            self.installed_dependency_atoms_with_options(&cpv, params, &options)?;
        }
        Ok(())
    }

    fn order_removals(&self, cpvs: Vec<String>, params: &ResolveParams) -> Vec<String> {
        let selected: BTreeSet<String> = cpvs.iter().cloned().collect();
        let rank: HashMap<&str, usize> = cpvs
            .iter()
            .enumerate()
            .map(|(index, cpv)| (cpv.as_str(), index))
            .collect();
        let mut edges = BTreeMap::<String, Vec<(String, bool)>>::new();
        for parent in &cpvs {
            for (atom, built_slot_operator) in self.installed_dependency_atoms(parent, params) {
                if atom.blocker.is_some() {
                    continue;
                }
                let mut matches = self.installed.match_atom(&atom);
                if matches.is_empty() && built_slot_operator {
                    let mut relaxed = atom.clone();
                    if let Some(slot) = relaxed.slot.as_mut() {
                        slot.sub_slot = None;
                        slot.operator = None;
                    }
                    matches = self.installed.match_atom(&relaxed);
                }
                for child in matches {
                    if child != *parent && selected.contains(&child) {
                        edges
                            .entry(parent.clone())
                            .or_default()
                            .push((child, built_slot_operator));
                    }
                }
            }
        }

        let mut remaining = selected;
        let mut ordered = Vec::with_capacity(cpvs.len());
        while !remaining.is_empty() {
            let mut indegree = remaining
                .iter()
                .map(|cpv| (cpv.clone(), 0usize))
                .collect::<BTreeMap<_, _>>();
            for (parent, children) in &edges {
                if !remaining.contains(parent) {
                    continue;
                }
                for (child, _) in children {
                    if remaining.contains(child) {
                        *indegree.get_mut(child).expect("remaining node is indexed") += 1;
                    }
                }
            }
            let mut roots = indegree
                .iter()
                .filter_map(|(cpv, degree)| (*degree == 0).then_some(cpv.clone()))
                .collect::<Vec<_>>();
            roots.sort_by_key(|cpv| rank.get(cpv.as_str()).copied().unwrap_or(usize::MAX));
            let next = roots.into_iter().next().unwrap_or_else(|| {
                remaining
                    .iter()
                    .max_by(|left, right| {
                        let left_slot = edges.get(*left).is_some_and(|children| {
                            children
                                .iter()
                                .any(|(child, built)| *built && remaining.contains(child))
                        });
                        let right_slot = edges.get(*right).is_some_and(|children| {
                            children
                                .iter()
                                .any(|(child, built)| *built && remaining.contains(child))
                        });
                        left_slot
                            .cmp(&right_slot)
                            .then_with(|| crate::version::cpv_cmp(left, right))
                    })
                    .expect("remaining set is non-empty")
                    .clone()
            });
            remaining.remove(&next);
            ordered.push(next);
        }
        ordered
    }

    pub(crate) fn depclean_list(
        &self,
        request: &EmergeRequest,
    ) -> Result<Vec<String>, SessionError> {
        let mut protected: Vec<String> = self.world_atoms();
        if let Some(profile) = &self.profile {
            protected.extend(profile.system_set.clone());
            protected.extend(profile.profile_set.clone());
        }
        for set in &request.sets {
            if set == "world" || set == "selected" {
                protected.extend(self.world_atoms());
            }
        }
        let mut params = self.resolve_params(request);
        if request.options.with_bdeps == crate::cli::YesNo::No {
            params
                .dep_keys
                .retain(|key| !matches!(key.as_str(), "BDEPEND" | "DEPEND"));
        }
        self.validate_depclean_dependency_metadata(&params)?;
        let keep = self.depclean_keep_set(&protected, &params)?;
        let mut cleanlist = self
            .installed
            .cpv_all()
            .into_iter()
            .filter(|cpv| !keep.contains(cpv))
            .collect::<Vec<_>>();
        if !request.targets.is_empty() {
            let selected: HashSet<String> = request
                .targets
                .iter()
                .flat_map(|atom| self.installed.match_atom(atom))
                .collect();
            cleanlist.retain(|cpv| selected.contains(cpv));
        }
        cleanlist.retain(|cpv| !self.package_matches_option_atoms(cpv, &request.options.exclude));
        if request.options.depclean_lib_check != crate::cli::YesNo::No {
            let providers = self.depclean_required_lib_providers(&cleanlist)?;
            if !providers.is_empty() {
                let atoms = providers
                    .iter()
                    .map(|cpv| format!("={cpv}"))
                    .collect::<Vec<_>>();
                let keep = self.depclean_keep_set(&atoms, &params)?;
                cleanlist.retain(|cpv| !keep.contains(cpv));
            }
        }
        Ok(self.order_removals(cleanlist, &params))
    }

    /// The atoms currently in the world file (`@selected`).
    pub fn world_atoms(&self) -> Vec<String> {
        let content = std::fs::read_to_string(self.world_path()).unwrap_or_default();
        crate::sets::WorldFile::parse(&content).atoms().to_vec()
    }

    /// `emerge --list-sets` (_emerge/actions.py:4111-4115): the names of
    /// `root_config.sets`, which is `setconfig.getSets()`, sorted.
    pub fn list_sets(&self) -> String {
        self.configured_set_names()
            .into_iter()
            .map(|name| format!("{name}\n"))
            .collect()
    }

    /// The names of `setconfig.getSets()` (`root_config.sets`), in
    /// `sorted()` order.
    fn configured_set_names(&self) -> std::collections::BTreeSet<String> {
        crate::sets_conf::set_names(&crate::sets_conf::SetConfigInputs {
            config_root: &self.config_root,
            eprefix: &self.eprefix,
            eroot: &self.eroot,
            repositories: self
                .repos
                .iter()
                .map(|repo| (repo.name.clone(), repo.location.clone()))
                .collect(),
            installed: &self.installed,
        })
    }

    /// Port of a minimal `emerge --info`: key configuration variables.
    pub fn info(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("ARCH={}\n", self.arch()));
        out.push_str(&format!(
            "ACCEPT_KEYWORDS={}\n",
            self.accept_keywords().join(" ")
        ));
        out.push_str(&format!("USE={}\n", self.use_flags().join(" ")));
        let libc = self
            .installed_libc_providers(&self.installed)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|cpv| cpv.split_once('/').map(|(_, pf)| pf.to_string()))
            .map(|pf| pf.strip_suffix("-r0").unwrap_or(&pf).to_string())
            .collect::<Vec<_>>();
        out.push_str(&format!(
            "LIBC={}\n",
            if libc.is_empty() {
                "unavailable".to_string()
            } else {
                libc.join(",")
            }
        ));
        out.push_str(&format!(
            "CONFIG_ROOT={}\nROOT={}\n",
            self.config_root.display(),
            self.eroot.display()
        ));
        out.push_str(&format!(
            "Available packages: {}\nInstalled packages: {}\n",
            self.available.len(),
            self.installed.len()
        ));
        out
    }
}

fn merge_recording_failure(
    error: SessionError,
    config_memory_restore: Option<String>,
    filesystem_rollback: Option<String>,
) -> SessionError {
    if config_memory_restore.is_none() && filesystem_rollback.is_none() {
        return error;
    }
    let mut message = error.to_string();
    if let Some(restore) = config_memory_restore {
        message.push_str(&format!("; failed to restore config memory: {restore}"));
    }
    if let Some(rollback) = filesystem_rollback {
        message.push_str(&format!("; failed to roll back merged files: {rollback}"));
    }
    SessionError::Vardb(message)
}

fn protected_original_path(entry: &crate::executor::ContentEntry) -> Option<String> {
    let crate::executor::ContentEntry::File {
        path,
        protected: true,
    } = entry
    else {
        return None;
    };
    let path = Path::new(path);
    let name = path.file_name()?.to_str()?;
    let suffix = name.strip_prefix("._cfg")?;
    let (counter, original) = suffix.split_once('_')?;
    if counter.len() != 4 || !counter.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(
        path.parent()
            .unwrap_or_else(|| Path::new(""))
            .join(original)
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(unix)]
fn root_owner_ids(root: &Path) -> (u32, u32) {
    use std::os::unix::fs::MetadataExt;

    std::fs::metadata(root)
        .map(|metadata| (metadata.uid(), metadata.gid()))
        .unwrap_or((0, 0))
}

#[cfg(not(unix))]
fn root_owner_ids(_root: &Path) -> (u32, u32) {
    (0, 0)
}

#[cfg(unix)]
fn ensure_build_dir_ownership(
    dirs: &crate::executor::BuildDirs,
    uid: u32,
    gid: u32,
) -> Result<(), SessionError> {
    use std::os::unix::fs::MetadataExt;

    for path in [&dirs.build_dir, &dirs.work_dir, &dirs.temp_dir] {
        let metadata = std::fs::metadata(path)
            .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?;
        if metadata.uid() == uid && metadata.gid() == gid {
            continue;
        }
        std::os::unix::fs::chown(path, Some(uid), Some(gid))
            .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_build_dir_ownership(
    _dirs: &crate::executor::BuildDirs,
    _uid: u32,
    _gid: u32,
) -> Result<(), SessionError> {
    Ok(())
}

fn collect_installed_blockers(
    nodes: &[Dep],
    installed: &PackageDb,
    blocked: &mut BTreeSet<String>,
) {
    for node in nodes {
        match node {
            Dep::Token(token) => {
                let Ok(mut atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                else {
                    continue;
                };
                if atom.blocker.take().is_some() {
                    blocked.extend(installed.match_atom(&atom));
                }
            }
            Dep::Group(inner) => collect_installed_blockers(inner, installed, blocked),
        }
    }
}

fn realize_slot_operator_nodes(nodes: &mut [Dep], installed: &PackageDb) {
    for node in nodes {
        match node {
            Dep::Token(token) => {
                let Ok(mut atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                else {
                    continue;
                };
                if !atom.slot.as_ref().is_some_and(|slot| {
                    slot.operator.as_deref() == Some("=") && slot.sub_slot.is_none()
                }) {
                    continue;
                }
                let Some(provider) = installed.match_atom(&atom).pop() else {
                    continue;
                };
                let Some(provider_metadata) = installed.metadata(&provider) else {
                    continue;
                };
                let provider_slot = provider_metadata.slot.as_deref().unwrap_or("0");
                let slot = atom.slot.as_mut().expect("slot operator was checked");
                slot.slot = Some(provider_slot.to_string());
                slot.sub_slot = Some(
                    provider_metadata
                        .sub_slot
                        .as_deref()
                        .unwrap_or(provider_slot)
                        .to_string(),
                );
                *token = atom.to_string();
            }
            Dep::Group(inner) => realize_slot_operator_nodes(inner, installed),
        }
    }
}

fn built_slot_operator_breaks_plan(
    nodes: &[Dep],
    mergelist: &[String],
    available: &PackageDb,
    installed: &PackageDb,
) -> bool {
    nodes.iter().any(|node| match node {
        Dep::Group(inner) => {
            built_slot_operator_breaks_plan(inner, mergelist, available, installed)
        }
        Dep::Token(token) => {
            let Ok(atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS) else {
                return false;
            };
            let Some(slot) = atom.slot.as_ref() else {
                return false;
            };
            if slot.operator.as_deref() != Some("=")
                || slot.sub_slot.is_none()
                || installed.match_atom(&atom).is_empty()
            {
                return false;
            }
            let mut relaxed = atom.clone();
            let relaxed_slot = relaxed.slot.as_mut().expect("slot was checked");
            relaxed_slot.sub_slot = None;
            relaxed_slot.operator = None;
            mergelist.iter().any(|cpv| {
                available.metadata(cpv).is_some_and(|metadata| {
                    metadata.matches_atom(cpv, &relaxed) && !metadata.matches_atom(cpv, &atom)
                })
            })
        }
    })
}

fn collect_installed_provider_matches(
    nodes: &[Dep],
    installed: &PackageDb,
    providers: &mut BTreeSet<String>,
) {
    for node in nodes {
        match node {
            Dep::Token(token) => {
                let Ok(atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                else {
                    continue;
                };
                if atom.blocker.is_none()
                    && let Some(provider) = installed.match_atom(&atom).pop()
                {
                    providers.insert(provider);
                }
            }
            Dep::Group(inner) => collect_installed_provider_matches(inner, installed, providers),
        }
    }
}

fn collect_unsatisfied_dependency_atoms(
    nodes: &[Dep],
    installed: &PackageDb,
    missing: &mut BTreeSet<String>,
) {
    for node in nodes {
        match node {
            Dep::Token(token) => {
                let Ok(atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                else {
                    continue;
                };
                if atom.blocker.is_none() && installed.match_atom(&atom).is_empty() {
                    missing.insert(token.clone());
                }
            }
            Dep::Group(inner) => {
                collect_unsatisfied_dependency_atoms(inner, installed, missing);
            }
        }
    }
}

fn collect_dependency_atoms(nodes: &[Dep], atoms: &mut Vec<Atom>) {
    for node in nodes {
        match node {
            Dep::Token(token) => {
                if let Ok(atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS) {
                    atoms.push(atom);
                }
            }
            Dep::Group(inner) => collect_dependency_atoms(inner, atoms),
        }
    }
}

fn collect_order_dependency_atoms(
    nodes: &[Dep],
    atoms: &mut Vec<(Atom, bool)>,
) -> Result<(), (String, String)> {
    for node in nodes {
        match node {
            Dep::Token(token) => {
                let atom = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                    .map_err(|error| (token.clone(), error.to_string()))?;
                let built_slot_operator = token
                    .split('[')
                    .next()
                    .is_some_and(|value| value.contains(':') && value.ends_with('='));
                atoms.push((atom, built_slot_operator));
            }
            Dep::Group(inner) => collect_order_dependency_atoms(inner, atoms)?,
        }
    }
    Ok(())
}

fn dependency_expression_satisfied(value: &str, installed: &PackageDb) -> bool {
    use_reduce(value, &UseReduceOptions::default())
        .is_ok_and(|nodes| dependency_nodes_satisfied(&nodes, installed))
}

fn dependency_nodes_satisfied(nodes: &[Dep], installed: &PackageDb) -> bool {
    let mut index = 0;
    while index < nodes.len() {
        match &nodes[index] {
            Dep::Token(token) if token == "||" => {
                let Some(Dep::Group(choices)) = nodes.get(index + 1) else {
                    return false;
                };
                if !choices.iter().any(|choice| match choice {
                    Dep::Token(token) => dependency_token_satisfied(token, installed),
                    Dep::Group(inner) => dependency_nodes_satisfied(inner, installed),
                }) {
                    return false;
                }
                index += 2;
            }
            Dep::Token(token) => {
                if !dependency_token_satisfied(token, installed) {
                    return false;
                }
                index += 1;
            }
            Dep::Group(inner) => {
                if !dependency_nodes_satisfied(inner, installed) {
                    return false;
                }
                index += 1;
            }
        }
    }
    true
}

pub(crate) fn dependency_token_satisfied(token: &str, installed: &PackageDb) -> bool {
    Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS)
        .is_ok_and(|atom| atom.blocker.is_some() || !installed.match_atom(&atom).is_empty())
}

fn image_contains_elf(image: &Path) -> Result<bool, SessionError> {
    use std::io::Read;

    const MAX_IMAGE_ENTRIES: usize = 1_000_000;
    let mut directories = vec![image.to_path_buf()];
    let mut visited = 0usize;
    while let Some(directory) = directories.pop() {
        let entries = std::fs::read_dir(&directory)
            .map_err(|error| SessionError::Io(format!("{}: {error}", directory.display())))?;
        for entry in entries {
            let entry = entry
                .map_err(|error| SessionError::Io(format!("{}: {error}", directory.display())))?;
            visited += 1;
            if visited > MAX_IMAGE_ENTRIES {
                return Err(SessionError::Io(format!(
                    "install image exceeds {MAX_IMAGE_ENTRIES} entries: {}",
                    image.display()
                )));
            }
            let file_type = entry.file_type().map_err(|error| {
                SessionError::Io(format!("{}: {error}", entry.path().display()))
            })?;
            if file_type.is_dir() {
                directories.push(entry.path());
            } else if file_type.is_file() {
                let mut magic = [0u8; 4];
                let mut file = std::fs::File::open(entry.path()).map_err(|error| {
                    SessionError::Io(format!("{}: {error}", entry.path().display()))
                })?;
                if file.read(&mut magic).map_err(|error| {
                    SessionError::Io(format!("{}: {error}", entry.path().display()))
                })? == magic.len()
                    && magic == *b"\x7fELF"
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn preserved_libs_error(error: crate::preserved_libs::PreservedLibsError) -> SessionError {
    SessionError::Vardb(format!("preserved-libs: {error}"))
}

/// Portage `FakeVartree._sync`, the installed packages the depgraph sees:
/// one per slot atom (`PackageVirtualDbapi.cpv_inject` replaces a package
/// of the same slot, _emerge/PackageVirtualDbapi.py:110-128), keeping the
/// highest COUNTER. `_sync` walks `frozenset(real_vardb.cpv_all())`
/// (FakeVartree.py:330, :342) and skips a package only when the slot's
/// recorded counter is higher (`if other_counter > pkg.counter: continue`,
/// :361-364), so on a COUNTER tie (the playground writes COUNTER=0 for every
/// installed package, ResolverPlayground.py:690) the cpv that frozenset
/// visits last wins. That order is the CPython set order of the root's cpv
/// strings (`_pkg_str` hashes as `str`), replayed with src/pyset.rs.
/// `candidates` must be the root's whole vardb: the set's size decides its
/// table, so a subset would visit in another order.
pub(crate) fn fake_vartree_view<'a, C: std::borrow::Borrow<crate::dbapi::PackageCandidate>>(
    candidates: impl Iterator<Item = &'a C>,
) -> Vec<&'a C> {
    let candidates: Vec<&'a C> = candidates.collect();
    let counter = |candidate: &crate::dbapi::PackageCandidate| {
        candidate
            .metadata
            .raw("COUNTER")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    let slot_atom = |c: &crate::dbapi::PackageCandidate| {
        (
            c.identity.root,
            crate::version::split_cpv(&c.identity.cpv).0,
            c.metadata.slot.clone().unwrap_or_else(|| "0".to_string()),
        )
    };
    // Position of each cpv in its root's `frozenset(cpv_all())` iteration,
    // built only when a COUNTER tie needs it.
    let mut visit_rank: Option<HashMap<(crate::dbapi::RootRole, String), usize>> = None;
    let mut rank_of = |candidate: &crate::dbapi::PackageCandidate| -> usize {
        let ranks = visit_rank.get_or_insert_with(|| {
            let mut sets: BTreeMap<crate::dbapi::RootRole, crate::pyset::PySet<String>> =
                BTreeMap::new();
            for shared in &candidates {
                let identity = &shared.borrow().identity;
                sets.entry(identity.root)
                    .or_default()
                    .add(crate::pyset::str_hash(&identity.cpv), identity.cpv.clone());
            }
            sets.into_iter()
                .flat_map(|(root, set)| {
                    set.iter()
                        .enumerate()
                        .map(|(index, cpv)| ((root, cpv.clone()), index))
                        .collect::<Vec<_>>()
                })
                .collect()
        });
        ranks
            .get(&(candidate.identity.root, candidate.identity.cpv.clone()))
            .copied()
            .unwrap_or_default()
    };
    let mut kept: Vec<&C> = Vec::new();
    // Position in `kept` of each slot atom, so each candidate finds the one
    // it competes with without comparing against every kept package.
    let mut positions = HashMap::new();
    for shared in candidates.iter().copied() {
        let candidate = shared.borrow();
        let key = slot_atom(candidate);
        match positions.get(&key).copied() {
            None => {
                positions.insert(key, kept.len());
                kept.push(shared);
            }
            Some(index) => {
                let other = kept[index].borrow();
                // The package `_sync` keeps: the higher COUNTER, else the
                // one its frozenset visits later.
                let wins = match counter(candidate).cmp(&counter(other)) {
                    std::cmp::Ordering::Equal => rank_of(candidate) > rank_of(other),
                    ordering => ordering.is_gt(),
                };
                if wins {
                    kept[index] = shared;
                }
            }
        }
    }
    kept
}

fn next_install_counter(installed: &PackageDb) -> Result<u64, SessionError> {
    let mut maximum = 0u64;
    for (cpv, metadata) in installed.iter() {
        let Some(counter) = metadata.raw("COUNTER") else {
            continue;
        };
        let counter = counter.parse::<u64>().map_err(|_| {
            SessionError::Vardb(format!("invalid COUNTER for installed package {cpv}"))
        })?;
        maximum = maximum.max(counter);
    }
    maximum
        .checked_add(1)
        .ok_or_else(|| SessionError::Vardb("VDB counter overflow".to_string()))
}

fn preserved_owner(
    cpv: &str,
    metadata: &crate::dbapi::PackageMetadata,
) -> Result<crate::preserved_libs::PreservedLibOwner, SessionError> {
    crate::preserved_libs::PreservedLibOwner::new(
        cpv,
        metadata.slot.as_deref().unwrap_or("0"),
        metadata.raw("COUNTER").unwrap_or("0"),
    )
    .map_err(preserved_libs_error)
}

fn needed_metadata_entries(
    metadata: &crate::dbapi::PackageMetadata,
) -> Result<Vec<(String, crate::dynlibs::NeededElfEntry)>, SessionError> {
    metadata
        .raw("NEEDED.ELF.2")
        .into_iter()
        .flat_map(str::lines)
        .filter(|line| !line.is_empty())
        .map(|line| {
            crate::dynlibs::NeededElfEntry::parse(line)
                .map(|entry| (line.to_string(), entry))
                .map_err(|error| SessionError::Vardb(error.to_string()))
        })
        .collect()
}

fn add_needed_metadata(
    index: &mut crate::dynlibs::InstalledDynlibIndex,
    owner: &str,
    metadata: &crate::dbapi::PackageMetadata,
) -> Result<(), SessionError> {
    for (_, entry) in needed_metadata_entries(metadata)? {
        index
            .add(Some(owner), entry)
            .map_err(|error| SessionError::Vardb(error.to_string()))?;
    }
    Ok(())
}

fn transfer_preserved_contents(
    contents: &mut Vec<crate::executor::ContentEntry>,
    replaced: &[(
        String,
        crate::dbapi::PackageMetadata,
        Vec<crate::executor::ContentEntry>,
    )],
    retained: &BTreeSet<crate::preserved_libs::PreservedLibPath>,
) -> Result<(), SessionError> {
    let old: BTreeMap<&str, &crate::executor::ContentEntry> = replaced
        .iter()
        .flat_map(|(_, _, entries)| entries.iter())
        .map(|entry| (entry.path(), entry))
        .collect();
    let mut recorded: BTreeSet<String> = contents
        .iter()
        .map(|entry| entry.path().to_string())
        .collect();
    for path in retained {
        let relative = path.as_str().trim_start_matches('/');
        let Some(entry) = old.get(relative) else {
            return Err(SessionError::Vardb(format!(
                "preserved path is missing from outgoing CONTENTS: {path}"
            )));
        };
        if recorded.insert(relative.to_string()) {
            contents.push((*entry).clone());
        }
        let mut parent = Path::new(relative).parent();
        while let Some(path) = parent.filter(|path| !path.as_os_str().is_empty()) {
            let Some(path) = path.to_str() else {
                return Err(SessionError::Vardb(format!(
                    "preserved path is not UTF-8: {relative}"
                )));
            };
            if recorded.insert(path.to_string()) {
                contents.push(crate::executor::ContentEntry::Dir {
                    path: path.to_string(),
                });
            }
            parent = Path::new(path).parent();
        }
    }
    Ok(())
}

fn retain_needed_metadata(
    metadata: &mut crate::dbapi::PackageMetadata,
    replaced: &[(
        String,
        crate::dbapi::PackageMetadata,
        Vec<crate::executor::ContentEntry>,
    )],
    retained: &BTreeSet<crate::preserved_libs::PreservedLibPath>,
) -> Result<(), SessionError> {
    let retained: BTreeSet<String> = retained
        .iter()
        .map(|path| path.as_str().to_string())
        .collect();
    let mut lines: Vec<String> = metadata
        .raw("NEEDED.ELF.2")
        .into_iter()
        .flat_map(str::lines)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    let mut seen: BTreeSet<String> = lines.iter().cloned().collect();
    for (_, old_metadata, _) in replaced {
        for (line, entry) in needed_metadata_entries(old_metadata)? {
            if retained.contains(&crate::util::normalize_path(&entry.filename))
                && seen.insert(line.clone())
            {
                lines.push(line);
            }
        }
    }
    if lines.is_empty() {
        metadata.deps.remove("NEEDED.ELF.2");
    } else {
        let value = lines.join("\n");
        if value.len() > 16 * 1024 * 1024 {
            return Err(SessionError::Vardb(
                "retained NEEDED.ELF.2 metadata exceeds 16 MiB".to_string(),
            ));
        }
        metadata.deps.insert("NEEDED.ELF.2".to_string(), value);
    }
    Ok(())
}

fn retained_needed_entries(
    cpv: &str,
    metadata: &crate::dbapi::PackageMetadata,
    retained: &BTreeSet<crate::preserved_libs::PreservedLibPath>,
) -> Result<Vec<(String, crate::dynlibs::NeededElfEntry)>, SessionError> {
    let retained: BTreeSet<String> = retained
        .iter()
        .map(|path| path.as_str().to_string())
        .collect();
    Ok(needed_metadata_entries(metadata)?
        .into_iter()
        .filter_map(|(_, entry)| {
            retained
                .contains(&crate::util::normalize_path(&entry.filename))
                .then(|| (cpv.to_string(), entry))
        })
        .collect())
}

/// Renders a removal-action result (unmerge/clean/prune) as an emerge-style
/// report, listing each removed cpv and the count, or surfacing the error.
fn read_bounded_build_info(path: &Path) -> Result<Option<String>, SessionError> {
    const MAX_BYTES: u64 = 16 * 1024 * 1024;

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => metadata,
        Ok(_) => {
            return Err(SessionError::Io(format!(
                "build-info path is not a regular file: {}",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SessionError::Io(format!("{}: {error}", path.display()))),
    };
    if metadata.len() > MAX_BYTES {
        return Err(SessionError::Io(format!(
            "{} exceeds {MAX_BYTES} bytes",
            path.display()
        )));
    }
    let bytes = std::fs::read(path)
        .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(SessionError::Io(format!(
            "{} exceeds {MAX_BYTES} bytes",
            path.display()
        )));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))
}

/// mod_echo._finalize: for each entry print(), "Messages for package ...",
/// then "Log file: ..." when the entry has one, print(), the messages
/// (portage/elog/mod_echo.py:43-80).
pub(crate) fn render_elog_summary(entries: &[ElogEntry]) -> String {
    let mut out = String::new();
    for entry in entries {
        out.push_str(&format!("\n * Messages for package {}:\n", entry.cpv));
        if let Some(log_file) = &entry.log_file {
            out.push_str(&format!(" * Log file: {}\n", log_file.display()));
        }
        out.push('\n');
        for (_, line) in &entry.messages {
            out.push_str(&format!(" * {line}\n"));
        }
    }
    out
}

/// dblink.unmerge's report of a failed removal phase (vartree.py:2667-2715),
/// for `retval` of the postrm of `cpv`, whose ebuild is `<dbdir>/<pf>.ebuild`.
fn removal_failure_lines(cpv: &str, retval: i32, dbdir: &Path) -> Vec<String> {
    let pf = cpv.rsplit_once('/').map_or(cpv, |(_, pf)| pf);
    let mut lines = python_textwrap(
        &format!("The 'postrm' phase of the '{cpv}' package has failed with exit value {retval}."),
        72,
    );
    lines.push(String::new());
    lines.extend(python_textwrap(
        &format!(
            "The problem occurred while executing the ebuild file named '{pf}.ebuild' located in \
             the '{}' directory. If necessary, manually remove the environment.bz2 file and/or \
             the ebuild file located in that directory.",
            dbdir.display()
        ),
        72,
    ));
    lines.push(String::new());
    lines.extend(python_textwrap(
        "Removal of the environment.bz2 file is preferred since it may allow the removal \
         phases to execute successfully. The ebuild will be sourced and the eclasses from the \
         current ebuild repository will be used when necessary. Removal of the ebuild file \
         will cause the pkg_prerm() and pkg_postrm() removal phases to be skipped entirely.",
        72,
    ));
    lines
}

fn phase_failure_message(outcome: &crate::executor::PhaseOutcome) -> &str {
    outcome
        .message
        .as_deref()
        .unwrap_or("phase returned failure")
}

fn safe_path_component(value: &str) -> bool {
    !value.is_empty() && value != "." && value != ".." && !value.contains(['/', '\0'])
}

fn create_lifecycle_staging_dir(build_dir: &Path) -> Result<PathBuf, SessionError> {
    std::fs::create_dir_all(build_dir)
        .map_err(|error| SessionError::Io(format!("{}: {error}", build_dir.display())))?;
    for attempt in 0..128 {
        let staging = build_dir.join(format!(
            ".diverge-installed-lifecycle-{}-{attempt}",
            std::process::id()
        ));
        match std::fs::create_dir(&staging) {
            Ok(()) => return Ok(staging),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(SessionError::Io(format!("{}: {error}", staging.display())));
            }
        }
    }
    Err(SessionError::Io(format!(
        "unable to create installed lifecycle directory under {}",
        build_dir.display()
    )))
}

fn validated_root_scoped_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut result = root.to_path_buf();
    for component in path.components() {
        match component {
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::Normal(component) => result.push(component),
            std::path::Component::ParentDir | std::path::Component::Prefix(_) => return None,
        }
    }
    Some(result)
}

fn is_info_index_file(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(
            "dir"
                | "dir.gz"
                | "dir.bz2"
                | "dir.xz"
                | "dir.lz"
                | "dir.lz4"
                | "dir.zst"
                | "dir.lzma"
                | "dir.old"
                | "dir.gz.old"
                | "dir.bz2.old"
                | "dir.xz.old"
                | "dir.lz.old"
                | "dir.lz4.old"
                | "dir.zst.old"
                | "dir.lzma.old"
        )
    )
}

fn write_selected_file(path: &Path, content: &str) -> Result<(), SessionError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| SessionError::Io(format!("{}: {error}", parent.display())))?;
    }
    std::fs::write(path, content)
        .map_err(|error| SessionError::Io(format!("{}: {error}", path.display())))
}

fn root_scoped_path(root: &Path, path: &Path) -> PathBuf {
    // A path already inside the root (a prefix's make.conf) as is.
    if path.is_absolute() && root != Path::new("/") && path.starts_with(root) {
        return path.to_path_buf();
    }
    if path.is_absolute() && root != Path::new("/") {
        root.join(path.strip_prefix("/").unwrap_or(path))
    } else if path.is_relative() {
        root.join(path)
    } else {
        path.to_path_buf()
    }
}

fn render_removal(result: Result<Vec<String>, SessionError>, verb: &str) -> String {
    match result {
        Ok(removed) if removed.is_empty() => {
            format!(">>> Nothing to be {verb}.\n")
        }
        Ok(removed) => {
            let mut out = String::new();
            for cpv in &removed {
                out.push_str(&format!(">>> Unmerging {cpv}...\n"));
            }
            out.push_str(&format!("\n>>> {} package(s) {verb}.\n", removed.len()));
            out
        }
        Err(err) => format!("!!! {err}\n"),
    }
}

fn render_removal_preview(cpvs: &[String]) -> String {
    let mut out = String::from("\nThese are the packages that would be unmerged:\n\n");
    for cpv in cpvs {
        out.push_str(&format!(" {cpv}\n"));
    }
    out.push_str(&format!("\nTotal: {} package(s)\n", cpvs.len()));
    out
}

/// config.setcpv (config.py:2190-2199): from EAPI 5 on, IUSE_EFFECTIVE is
/// the explicit IUSE plus _calc_iuse_effective's implicit flags, sorted;
/// None for an EAPI without it.
pub(crate) fn iuse_effective(
    metadata: &crate::dbapi::PackageMetadata,
    implicit: &BTreeSet<String>,
) -> Option<String> {
    if !crate::depgraph::eapi_supports_iuse_effective(metadata.eapi.as_deref().unwrap_or("0")) {
        return None;
    }
    let mut flags: BTreeSet<&str> = implicit.iter().map(String::as_str).collect();
    flags.extend(
        metadata
            .iuse
            .iter()
            .map(|flag| flag.trim_start_matches(['+', '-'])),
    );
    Some(flags.into_iter().collect::<Vec<_>>().join(" "))
}

fn render_merge(result: Result<MergeReport, SessionError>) -> String {
    match result {
        Ok(report) => {
            let mut out = String::new();
            for cpv in &report.fetched {
                out.push_str(&format!(">>> Fetched {cpv}.\n"));
            }
            for cpv in &report.packaged {
                out.push_str(&format!(">>> Built binary package {cpv}.\n"));
            }
            for cpv in &report.unmerged {
                out.push_str(&format!(">>> Unmerged {cpv}.\n"));
            }
            for cpv in &report.merged {
                out.push_str(&format!(">>> Merged {cpv}.\n"));
            }
            if let Some(failed) = &report.failed {
                out.push_str(&format!("!!! Failed to merge {failed}.\n"));
                if !report.remaining.is_empty() {
                    out.push_str("Remaining packages for resume:\n");
                    for cpv in &report.remaining {
                        out.push_str(&format!("  {cpv}\n"));
                    }
                }
            } else {
                if report.merged.is_empty() && !report.packaged.is_empty() {
                    out.push_str(&format!(
                        "\n>>> {} package(s) built as binary package(s).\n",
                        report.packaged.len()
                    ));
                } else if report.merged.is_empty() && !report.fetched.is_empty() {
                    out.push_str(&format!(
                        "\n>>> {} package(s) fetched.\n",
                        report.fetched.len()
                    ));
                } else {
                    out.push_str(&format!(
                        "\n>>> {} package(s) merged.\n",
                        report.merged.len()
                    ));
                }
            }
            out
        }
        Err(err) => format!("!!! {err}\n"),
    }
}

fn is_empty_resume_request(request: &EmergeRequest) -> bool {
    (request.options.resume || request.options.skipfirst)
        && request.raw_targets.is_empty()
        && request.sets.is_empty()
}

fn is_resume_pretend_request(request: &EmergeRequest) -> bool {
    is_empty_resume_request(request) && request.options.pretend
}

fn is_resume_local_binary_request(request: &EmergeRequest) -> bool {
    is_empty_resume_request(request) && request.options.usepkgonly
}

fn is_resume_with_arguments(request: &EmergeRequest) -> bool {
    request.options.resume && (!request.raw_targets.is_empty() || !request.sets.is_empty())
}

fn resume_unexpected_arguments(request: &EmergeRequest) -> String {
    let args = request.raw_args.join(" ");
    format!("emerge: unexpected argument(s) for --resume: {args}\n")
}

/// The checks `_emerge.actions.run_action` makes before it hands the request
/// to an action, in its order, as (stdout, stderr, exit status); `None` when
/// they all pass. After the `version`, `list-sets` and `check-news` returns
/// (and `help`/`moo`, which emerge_main handles before run_action) and
/// `ensure_required_sets`, run_action does:
///
/// ```python
/// if emerge_config.action is None and "--resume" in emerge_config.opts \
///     and emerge_config.args:
///     writemsg("emerge: unexpected argument(s) for --resume: %s\n" % ...)
///     return 1
/// # only expand sets for actions taking package arguments
/// if emerge_config.action in ("clean", "config", "depclean", "info",
///     "prune", "unmerge", "rage-clean", None):
///     newargs, retval = expand_set_arguments(...)
///     ...
/// if "--tree" in emerge_config.opts and "--columns" in emerge_config.opts:
///     print('emerge: can\'t specify both of "--tree" and "--columns".')
///     return 1
/// if "--emptytree" in emerge_config.opts and "--noreplace" in emerge_config.opts:
///     writemsg_level('emerge: can\'t specify both of "--emptytree" and "--noreplace".\n', ...)
///     return 1
/// ...
/// if emerge_config.action in ("config", "metadata", "regen", "sync"):
///     if "--pretend" in emerge_config.opts:
///         sys.stderr.write("emerge: The '%s' action does not support '--pretend'.\n" % ...)
///         return 1
/// ```
///
/// The checks between the --emptytree one and the --pretend one (--quiet,
/// --fetch-all-uri, --skipfirst, and the --ask terminal check, which --pretend
/// disables by popping --ask) cannot fail a --pretend run.
///
/// Of `expand_set_arguments` (actions.py:3722-3851), the unknown-set return
/// (:3785-3790, see [`missing_set_argument`]) runs here, in its place between
/// the --resume and --tree checks; `set_names` is `setconfig.getSets()`'s
/// names, read only when an argument names a set.
fn run_action_prechecks(
    request: &EmergeRequest,
    set_names: impl FnOnce() -> std::collections::BTreeSet<String>,
) -> Option<(String, String, i32)> {
    if matches!(
        request.action,
        EmergeAction::Version
            | EmergeAction::ListSets
            | EmergeAction::CheckNews
            | EmergeAction::Help
            | EmergeAction::Moo
    ) {
        return None;
    }
    let options = &request.options;
    if request.action == EmergeAction::Merge && is_resume_with_arguments(request) {
        return Some((String::new(), resume_unexpected_arguments(request), 1));
    }
    // "only expand sets for actions taking package arguments"
    // (actions.py:4140-4156).
    if matches!(
        request.action,
        EmergeAction::Clean
            | EmergeAction::Config
            | EmergeAction::Depclean
            | EmergeAction::Info
            | EmergeAction::Prune
            | EmergeAction::Unmerge
            | EmergeAction::RageClean
            | EmergeAction::Merge
    ) {
        let do_not_expand = request.action == EmergeAction::Merge;
        if let Some(stderr) = missing_set_argument(&request.raw_args, set_names, do_not_expand) {
            return Some((String::new(), stderr, 1));
        }
    }
    if options.tree && options.columns {
        return Some((
            "emerge: can't specify both of \"--tree\" and \"--columns\".\n".to_string(),
            String::new(),
            1,
        ));
    }
    if options.emptytree && options.noreplace {
        return Some((
            String::new(),
            "emerge: can't specify both of \"--emptytree\" and \"--noreplace\".\n".to_string(),
            1,
        ));
    }
    // "Allow -p to remove --ask" and "forbid --ask when not in a terminal"
    // (actions.py:4188-4198): portage.writemsg, so stderr, and return 1.
    if ask_without_terminal(options, std::io::stdin().is_terminal()) {
        return Some((
            String::new(),
            "!!! \"--ask\" should only be used in a terminal. Exiting.\n".to_string(),
            1,
        ));
    }
    if options.pretend
        && matches!(
            request.action,
            EmergeAction::Config
                | EmergeAction::Metadata
                | EmergeAction::Regen
                | EmergeAction::Sync
        )
    {
        return Some((
            String::new(),
            format!(
                "emerge: The '{}' action does not support '--pretend'.\n",
                request.action.option_name()
            ),
            1,
        ));
    }
    None
}

/// The ewarn `expand_set_arguments` writes for an `@installed` argument
/// (actions.py:3791-3800: EOutput.ewarn, one " * " line per textwrap(msg, 57)
/// line, on stderr).
pub(crate) fn installed_set_warning() -> String {
    let warning = "The @installed set is not recommended when updating packages \
                   because it will often introduce unsolved blocker conflicts. \
                   Please refer to bug #387059 for details.";
    python_textwrap(warning, 57)
        .into_iter()
        .map(|line| format!(" * {line}\n"))
        .collect()
}

/// `expand_set_arguments`' return on an argument naming no configured set
/// (actions.py:3785-3790): the stderr it writes, or `None` when every set
/// argument exists (or the walk reaches what this does not model).
///
/// Bare "system"/"world" become `@system`/`@world` (:3734-3739). Walking the
/// arguments in order, an `@installed` argument first ewarns
/// ([`installed_set_warning`], :3791-3800); for the merge action
/// (`do_not_expand = myaction is None`, :3732) the walk then continues
/// (:3803-3808), and an unknown set writes `display_missing_pkg_set`
/// (:3224-3236: the error line, a blank line, `"    <name>"` for each of
/// `sorted(root_config.sets)`, a blank line; writemsg_level, so stderr) and
/// returns status 1. Not modelled here, so this returns `None` and leaves the
/// arguments to the actions: a set configuration missing a required set
/// (ensure_required_sets' fallback), an argument with a `{...}` part, which
/// `setconfig.update(namepart, options)` (:3753-3771) turns into a new
/// sets.conf section, and for the other actions a known set reached first,
/// whose `getSetAtoms` messages (:3810-3848: nested missing sets, unmerge
/// support, "is an empty set") come before a later argument's error.
fn missing_set_argument(
    raw_args: &[String],
    set_names: impl FnOnce() -> std::collections::BTreeSet<String>,
    do_not_expand: bool,
) -> Option<String> {
    let set_arguments: Vec<&str> = raw_args
        .iter()
        .filter_map(|argument| match argument.as_str() {
            "system" | "world" => Some(argument.as_str()),
            other => other.strip_prefix('@'),
        })
        .collect();
    if set_arguments.is_empty() {
        return None;
    }
    // ARG_START/ARG_END (:3744-3756): `start > 0 and start < end`.
    if set_arguments.iter().any(|set| {
        matches!((set.find('{'), set.find('}')), (Some(start), Some(end)) if start > 0 && start < end)
    }) {
        return None;
    }
    let names = set_names();
    // ensure_required_sets (actions.py:4127, :3711-3719) runs before this:
    // with "selected", "system" or "world" missing it writes
    // missing_sets_warning and setconfig_fallback adds the default sets,
    // which this does not model.
    if !["selected", "system", "world"]
        .iter()
        .all(|required| names.contains(*required))
    {
        return None;
    }
    let mut stderr = String::new();
    for set in set_arguments {
        if !names.contains(set) {
            stderr.push_str(&format!(
                "{}: There are no sets to satisfy '{set}'. The following sets exist:\n\n",
                crate::cli::program_name()
            ));
            // A BTreeSet iterates in the byte order `sorted()` gives str.
            for name in &names {
                stderr.push_str(&format!("    {name}\n"));
            }
            stderr.push('\n');
            return Some(stderr);
        }
        if set == "installed" {
            stderr.push_str(&installed_set_warning());
        }
        if !do_not_expand {
            return None;
        }
    }
    None
}

/// The `(False, repos, msgs)` returns of `SyncRepos._get_repos`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SyncSelectionError {
    /// Requested names no repository name or alias matches, in the
    /// iteration order of `match_repos - repo_names`.
    NotFound(Vec<String>),
    /// Requested repositories without a sync source, in repository order.
    Disabled(Vec<String>),
}

impl std::fmt::Display for SyncSelectionError {
    /// `red(" * ") + "The specified repo(s) ...: %s" + "\n   ...returning"`
    /// (uncolored, like the rest of the port's sync output).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (what, names) = match self {
            Self::NotFound(names) => ("were not found", names),
            Self::Disabled(names) => ("have sync disabled", names),
        };
        write!(
            f,
            " * The specified repo(s) {what}: {}\n   ...returning",
            names.join(" ")
        )
    }
}

fn nothing_to_resume() -> String {
    "emerge: It seems we have nothing to resume...\n".to_string()
}

/// run_action's `--ask` gate (actions.py:4188-4198): --pretend removes
/// --ask, and a remaining --ask with stdin not a tty aborts.
fn ask_without_terminal(options: &EmergeOptions, stdin_is_terminal: bool) -> bool {
    options.ask.is_yes() && !options.pretend && !stdin_is_terminal
}

/// A failed package with where it failed and its build log; the first
/// failure is the one the report names.
fn record_failed_package(
    report: &mut MergeReport,
    failed_cpvs: &mut HashSet<String>,
    cpv: &str,
    stage: FailedStage,
    environment: Option<&BTreeMap<String, String>>,
) {
    let build_log = environment.and_then(crate::executor::ebuild_sh::build_log_file);
    if report.failed.is_none() {
        report.failed_stage = stage;
        report.failed_log = build_log.clone();
    }
    if stage != FailedStage::Pretend {
        report.attempts.push(MergeAttempt {
            cpv: cpv.to_string(),
            failed: Some(build_log),
        });
    }
    record_failed_merge(report, failed_cpvs, cpv);
}

fn record_failed_merge(report: &mut MergeReport, failed_cpvs: &mut HashSet<String>, cpv: &str) {
    if report.failed.is_none() {
        report.failed = Some(cpv.to_string());
    }
    failed_cpvs.insert(cpv.to_string());
}

fn dependency_nodes_blocked(
    session: &Session,
    nodes: &[Dep],
    unavailable_cpvs: &HashSet<String>,
) -> bool {
    let mut iter = nodes.iter().peekable();
    while let Some(node) = iter.next() {
        match node {
            Dep::Token(token) if token == "||" => {
                if let Some(Dep::Group(choices)) = iter.next()
                    && choices
                        .iter()
                        .all(|choice| dependency_choice_blocked(session, choice, unavailable_cpvs))
                {
                    return true;
                }
            }
            Dep::Token(token) => {
                if dependency_token_blocked(session, token, unavailable_cpvs) {
                    return true;
                }
            }
            Dep::Group(inner) => {
                if dependency_nodes_blocked(session, inner, unavailable_cpvs) {
                    return true;
                }
            }
        }
    }
    false
}

fn collect_planned_dependencies(
    session: &Session,
    nodes: &[Dep],
    planned: &HashSet<String>,
    dependencies: &mut HashSet<String>,
) {
    for node in nodes {
        match node {
            Dep::Token(token) => {
                let Ok(atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                else {
                    continue;
                };
                if atom.blocker.is_some() {
                    continue;
                }
                if let Some(selected) = session
                    .available
                    .match_atom(&atom)
                    .into_iter()
                    .rev()
                    .find(|candidate| planned.contains(candidate))
                {
                    dependencies.insert(selected);
                }
            }
            Dep::Group(inner) => {
                collect_planned_dependencies(session, inner, planned, dependencies);
            }
        }
    }
}

fn dependency_choice_blocked(
    session: &Session,
    choice: &Dep,
    unavailable_cpvs: &HashSet<String>,
) -> bool {
    match choice {
        Dep::Token(token) => dependency_token_blocked(session, token, unavailable_cpvs),
        Dep::Group(inner) => dependency_nodes_blocked(session, inner, unavailable_cpvs),
    }
}

fn dependency_token_blocked(
    session: &Session,
    token: &str,
    unavailable_cpvs: &HashSet<String>,
) -> bool {
    let Ok(atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS) else {
        return false;
    };
    if atom.blocker.is_some() {
        return false;
    }
    let matches = session.available.match_atom(&atom);
    !matches.is_empty()
        && matches
            .iter()
            .all(|candidate| unavailable_cpvs.contains(candidate))
}

fn option_atom_for_cpv(value: &str, cpv: &str) -> Option<Atom> {
    let cp = crate::version::split_cpv(cpv).0;
    let category = cp.split_once('/')?.0;
    let before_slot = value.split(':').next().unwrap_or(value);
    let qualified = if before_slot.contains('/') {
        value.to_string()
    } else {
        let package_start = value
            .char_indices()
            .find(|(_, ch)| *ch == '*' || ch.is_ascii_alphanumeric() || *ch == '_')?
            .0;
        format!(
            "{}{category}/{}",
            &value[..package_start],
            &value[package_start..]
        )
    };
    Atom::parse_with_options(
        &qualified,
        AtomParseOptions {
            allow_wildcard: true,
            allow_repo: true,
        },
    )
    .ok()
}

fn installed_build_depends_on(
    cpv: &str,
    metadata: &crate::dbapi::PackageMetadata,
    dependency: &str,
    available: &PackageDb,
    params: &ResolveParams,
) -> bool {
    let effective_use = params.effective_use_for(cpv, metadata);
    let use_list: Vec<&str> = effective_use.iter().map(String::as_str).collect();
    let options = UseReduceOptions {
        uselist: &use_list,
        ..UseReduceOptions::default()
    };
    ["BDEPEND", "DEPEND"].iter().any(|key| {
        metadata
            .deps
            .get(*key)
            .and_then(|value| use_reduce(value, &options).ok())
            .is_some_and(|nodes| dependency_nodes_match(&nodes, dependency, available))
    })
}

fn dependency_nodes_match(nodes: &[Dep], cpv: &str, available: &PackageDb) -> bool {
    nodes.iter().any(|node| match node {
        Dep::Token(token) => {
            let Ok(atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS) else {
                return false;
            };
            atom.blocker.is_none()
                && available
                    .metadata(cpv)
                    .is_some_and(|metadata| metadata.matches_atom(cpv, &atom))
        }
        Dep::Group(inner) => dependency_nodes_match(inner, cpv, available),
    })
}

fn version_without_revision(cpv: &str) -> String {
    let version = crate::version::split_cpv(cpv).1.unwrap_or_default();
    version.rsplit_once("-r").map_or_else(
        || version.clone(),
        |(base, revision)| {
            if !revision.is_empty() && revision.chars().all(|ch| ch.is_ascii_digit()) {
                base.to_string()
            } else {
                version.clone()
            }
        },
    )
}

/// Portage's create_depgraph_params: `bdeps` is the --with-bdeps value when
/// given, else "auto" unless --with-bdeps-auto=n or --usepkg is in myopts
/// (run_action adds --usepkg for --usepkgonly, --getbinpkg and
/// --getbinpkgonly, actions.py:3985-3996, folded in by
/// cli::normalize_options). The non-removal resolver traverses a built package's
/// build-time deps only for "y" and "auto" (depgraph._add_pkg_deps).
fn built_build_deps(options: &EmergeOptions) -> bool {
    match options.with_bdeps {
        crate::cli::YesNo::Yes => true,
        crate::cli::YesNo::No => false,
        crate::cli::YesNo::Unset => {
            options.with_bdeps_auto != crate::cli::YesNo::No && !options.usepkg
        }
    }
}

/// `_complete_graph`'s first check: `if "--buildpkgonly" in
/// self._frozen_config.myopts or "recurse" not in
/// self._dynamic_config.myparams: return 1`, so no complete mode under
/// --buildpkgonly or --nodeps, whichever way it would be entered.
fn complete_mode_allowed(request: &EmergeRequest, params: &ResolveParams) -> bool {
    !request.options.buildpkgonly && params.recurse
}

/// create_depgraph_params' `complete` param: set by `--complete-graph`,
/// `--rebuild-if-new-rev`, `--rebuild-if-new-ver` and `--rebuild-if-unbuilt`
/// (each in myopts only for a "y" value, see main.py parse_opts), and popped
/// again by `--nodeps` (`myparams.pop("complete", None)`).
fn complete_graph_param(options: &EmergeOptions) -> bool {
    (options.complete_graph
        || options.rebuild_if_new_rev.is_yes()
        || options.rebuild_if_new_ver.is_yes()
        || options.rebuild_if_unbuilt.is_yes())
        && !options.nodeps
}

/// The autounmask params of create_depgraph_params
/// (create_depgraph_params.py:47-95), the one place that decides them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AutounmaskParams {
    /// `myparams["autounmask"]`, depgraph's `_dynamic_config._autounmask`:
    /// `_autounmask_levels` yields nothing unless it is True
    /// (depgraph.py:7492-7493).
    autounmask: bool,
    /// `myparams["autounmask_keep_use"]`: no USE level (depgraph.py:7505).
    keep_use: bool,
    /// `myparams["autounmask_keep_keywords"]`.
    keep_keywords: bool,
    /// `myparams["autounmask_keep_masks"]`.
    keep_masks: bool,
    /// `myparams["autounmask_keep_license"]`: no `allow_license_changes`
    /// level (depgraph.py:7509).
    keep_license: bool,
}

/// create_depgraph_params.py:47-95, line by line:
///
/// ```python
/// binpkg_respect_use = myopts.get("--binpkg-respect-use")
/// ...
/// autounmask = myopts.get("--autounmask")
/// autounmask_license = myopts.get(
///     "--autounmask-license", "y" if autounmask is True else "n")
/// autounmask_use = ("n" if myparams.get("binpkg_respect_use") == "y"
///                   else myopts.get("--autounmask-use"))
/// if autounmask == "n":
///     autounmask = False
/// else:
///     if autounmask is None:
///         if autounmask_use in (None, "y"): autounmask = True
///         if autounmask_license in ("y",): autounmask = True
///         if autounmask_keep_keywords is None: autounmask_keep_keywords = True
///         if autounmask_keep_masks is None: autounmask_keep_masks = True
///     else:
///         autounmask = True
/// myparams["autounmask_keep_use"] = True if autounmask_use == "n" else False
/// myparams["autounmask_keep_license"] = False if autounmask_license == "y" else True
/// myparams["autounmask_keep_keywords"] = (
///     False if autounmask_keep_keywords in (None, "n") else True)
/// ```
///
/// parse_opts stores `--autounmask=y` as True (main.py:834-835), so
/// `autounmask is True` is an explicit yes. `--binpkg-respect-use=y` thus
/// turns autounmask's USE changes off, and, with `--autounmask` unset and no
/// `--autounmask-license=y`, autounmask itself; the default autounmask
/// (no `--autounmask`) never yields the keyword or package.mask levels.
fn autounmask_params(options: &EmergeOptions) -> AutounmaskParams {
    use crate::cli::YesNo;
    let autounmask_license = match options.autounmask_license {
        YesNo::Unset if options.autounmask.is_yes() => YesNo::Yes,
        YesNo::Unset => YesNo::No,
        value => value,
    };
    let autounmask_use = if options.binpkg_respect_use.is_yes() {
        YesNo::No
    } else {
        options.autounmask_use
    };
    let mut keep_keywords = options.autounmask_keep_keywords;
    let mut keep_masks = options.autounmask_keep_masks;
    let autounmask = match options.autounmask {
        YesNo::No => false,
        YesNo::Yes => true,
        YesNo::Unset => {
            if keep_keywords == YesNo::Unset {
                keep_keywords = YesNo::Yes;
            }
            if keep_masks == YesNo::Unset {
                keep_masks = YesNo::Yes;
            }
            autounmask_use != YesNo::No || autounmask_license.is_yes()
        }
    };
    AutounmaskParams {
        autounmask,
        keep_use: autounmask_use == YesNo::No,
        keep_keywords: keep_keywords.is_yes(),
        keep_masks: keep_masks.is_yes(),
        keep_license: !autounmask_license.is_yes(),
    }
}

fn unsupported_real_merge_options(
    options: &EmergeOptions,
    _installed_db_is_empty: bool,
) -> Vec<&'static str> {
    let mut unsupported = Vec::new();
    if options.resume {
        unsupported.push("--resume");
    }
    if options.skipfirst {
        unsupported.push("--skipfirst");
    }
    if options.ask.is_yes() {
        unsupported.push("--ask");
    }
    // Scheduler merge-wait scopes (`_find_deep_system_runtime_deps`) are not
    // ported; the scheduler merges in merge-list order, one at a time.
    if options
        .merge_wait_scope
        .is_some_and(|scope| scope != crate::cli::MergeWaitScope::Deep)
    {
        unsupported.push("--merge-wait-scope");
    }
    unsupported.extend(session_option_unwired(options));
    unsupported
}

fn session_option_unwired(options: &EmergeOptions) -> Vec<&'static str> {
    let mut unsupported = Vec::new();
    for (name, specified) in [
        (
            "--ignore-world",
            options.ignore_world != crate::cli::YesNo::Unset,
        ),
        (
            "--with-bdeps-auto",
            options.with_bdeps_auto != crate::cli::YesNo::Unset,
        ),
        ("--sysroot", options.sysroot.is_some()),
        // The binary package user-patch check (depgraph
        // `_select_pkg_highest_available_imp`, bug #917047) is not ported;
        // `=n` selects only what the port already does.
        (
            "--binpkg-respect-user-patches",
            options.binpkg_respect_user_patches.is_yes(),
        ),
    ] {
        if specified {
            unsupported.push(name);
        }
    }
    for (name, enabled) in [
        (
            "--autounmask-backtrack",
            options.autounmask_backtrack.is_yes(),
        ),
        ("--autounmask-use", options.autounmask_use.is_yes()),
        (
            "--autounmask-keep-masks",
            options.autounmask_keep_masks.is_yes(),
        ),
    ] {
        if enabled {
            unsupported.push(name);
        }
    }
    unsupported
}

/// An installed instance a merge replaces: its cpv, metadata and CONTENTS.
type ReplacedInstance = (
    String,
    crate::dbapi::PackageMetadata,
    Vec<crate::executor::ContentEntry>,
);

/// Scheduler._background_mode: builds run in the background (their output
/// only in the build log) with more than one job (`--jobs` without a count
/// is unlimited), `--quiet` or `--quiet-build=y`, unless an option in
/// _opts_no_background (--pretend, --fetchonly, --fetch-all-uri) is given.
/// Parallel jobs alone do not make it background for a merge list of at
/// most one task (Scheduler.py:504-508, 547-549):
///
/// ```python
/// parallel_jobs = self._max_jobs is True or self._max_jobs > 1
/// quiet = "--quiet" in self.myopts or self.myopts.get("--quiet-build") == "y"
/// background = (parallel_jobs or quiet) and not bool(...)
/// if background:
///     interactive_tasks = self._get_interactive_tasks()
///     if interactive_tasks:
///         background = False
///         ...
///     elif len(self._mergelist) <= 1 and not quiet:
///         self._set_max_jobs(1)
///         background = False
/// ```
///
/// The interactive_tasks branch (PROPERTIES=interactive) is not ported.
/// Scheduler.merge decides this once, before _merge (:1379), with the
/// merge list it was given (`MergeReport::scheduled`).
fn scheduler_background(options: &EmergeOptions, report: &MergeReport) -> bool {
    let parallel_jobs = options.jobs.is_some_and(|jobs| jobs > 1) || options.jobs_auto.is_yes();
    let quiet = options.quiet.is_yes() || options.quiet_build.is_yes();
    (parallel_jobs || quiet)
        && !(options.pretend || options.fetchonly || options.fetch_all_uri)
        && !(report.scheduled <= 1 && !quiet)
}

/// The newline JobStatusDisplay.reset writes when the Scheduler ends
/// (Scheduler._main_loop_cleanup, Scheduler.py:1990), only after the
/// display showed its job status line (`if self._displayed:`,
/// JobStatusDisplay.py:180-182). display() returns at once while the
/// display is quiet (:218-219), and Scheduler._background_mode makes it
/// quiet outside background mode or under --quiet without --verbose
/// (Scheduler.py:551-553).
fn status_display_newline(options: &EmergeOptions, report: &MergeReport) -> &'static str {
    let quiet =
        !scheduler_background(options, report) || (options.quiet.is_yes() && !options.verbose);
    if quiet { "" } else { "\n" }
}

/// Scheduler._locate_failure_log: the failed package's build log when it
/// exists and is not empty.
///
/// ```python
/// log_paths = [failed_pkg.build_log]
/// for log_path in log_paths:
///     if not log_path:
///         continue
///     try:
///         log_size = os.stat(log_path).st_size
///     except OSError:
///         continue
///     if log_size == 0:
///         continue
///     return log_path
/// return None
/// ```
fn locate_failure_log(build_log: Option<&Path>) -> Option<&Path> {
    let log_path = build_log.filter(|path| !path.as_os_str().is_empty())?;
    let log_size = std::fs::metadata(log_path).ok()?.len();
    (log_size != 0).then_some(log_path)
}

/// Scheduler._status_msg as the status display prints a message: ">>> " and
/// a newline, after an empty line outside background mode
/// (Scheduler.py:2604-2617: `if not self._background: writemsg_level("\n")`).
fn status_msg(request: &EmergeRequest, report: &MergeReport, msg: &str) -> String {
    let newline = if scheduler_background(&request.options, report) {
        ""
    } else {
        "\n"
    };
    format!("{newline}>>> {msg}\n")
}

/// What `phases` of a package wrote, in order: each phase's combined
/// stdout and stderr, which the spawner keeps in `${T}/<phase func>.log`.
/// A phase that did not run left no log.
fn phase_console(
    context: &crate::executor::PhaseContext,
    phases: &[crate::executor::Phase],
) -> String {
    phases
        .iter()
        .filter_map(|phase| {
            std::fs::read(
                context
                    .dirs
                    .temp_dir
                    .join(format!("{}.log", phase.func_name())),
            )
            .ok()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect()
}

/// Scheduler._failed_pkg_msg, as the status display prints each message
/// (">>> " and a newline):
///
/// ```python
/// msg = f"{bad('Failed')} to {action} {colorize('INFORM', pkg.cpv)}"
/// if pkg.root_config.settings["ROOT"] != "/":
///     msg += f" {preposition} {pkg.root}"
/// log_path = self._locate_failure_log(failed_pkg)
/// if log_path is not None:
///     msg += ", Log file:"
/// self._status_msg(msg)
/// if log_path is not None:
///     self._status_msg(f" '{colorize('INFORM', log_path)}'")
/// ```
///
/// settings["ROOT"] (and so pkg.root) ends with a slash.
fn failed_pkg_msg(
    cpv: &str,
    action: &str,
    preposition: &str,
    root: &Path,
    log_path: Option<&Path>,
) -> String {
    let mut msg = format!("Failed to {action} {cpv}");
    if root != Path::new("/") {
        msg.push_str(&format!(
            " {preposition} {}/",
            root.to_string_lossy().trim_end_matches('/')
        ));
    }
    match log_path {
        Some(log_path) => format!(">>> {msg}, Log file:\n>>>  '{}'\n", log_path.display()),
        None => format!(">>> {msg}\n"),
    }
}

/// Scheduler.merge's dump of the failure log: the file's bytes, read
/// through gzip.GzipFile when the path ends with ".gz". A decompression
/// error is printed after what was read (`except zlib.error as e:
/// writemsg_level(f"{e}\n", ...)`); its text is the decompressor's, gzip's
/// here where Portage shows zlib's.
fn read_failure_log(log_path: &Path) -> String {
    let Ok(bytes) = std::fs::read(log_path) else {
        return String::new();
    };
    if !log_path.to_string_lossy().ends_with(".gz") {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    let mut command = std::process::Command::new("gzip");
    command
        .args(["-d", "-c"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    match crate::runtime::block_on(crate::executor::spawn::pipe_through(
        command,
        &bytes,
        u64::MAX,
    )) {
        Ok(piped) => {
            let mut text = String::from_utf8_lossy(&piped.stdout).into_owned();
            if !piped.status.as_ref().is_ok_and(|status| status.success()) {
                let error = String::from_utf8_lossy(&piped.stderr);
                text.push_str(error.trim_end());
                text.push('\n');
            }
            text
        }
        Err(error) => format!("{error}\n"),
    }
}

fn requested_job_count(options: &EmergeOptions) -> usize {
    if let Some(jobs) = options.jobs {
        return usize::try_from(jobs).unwrap_or(usize::MAX).max(1);
    }
    if options.jobs_auto.is_yes() {
        return std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);
    }
    1
}

struct ConfiguredSyncJob {
    index: usize,
    name: String,
    masters: Vec<String>,
    config: crate::sync::SyncConfig,
    options: crate::sync::SyncOptions,
    /// Set for sync-type=git: the repository runs Portage's `GitSync`
    /// ([`crate::sync::portage_git_sync`]) in place.
    git: Option<crate::sync::GitRepoSettings>,
    eroot: PathBuf,
    /// writemsg_level's default-level messages are hidden (`--quiet`).
    silent: bool,
}

/// One repository's `SyncManager.sync` (portage/sync/controller.py:126-169):
/// what it printed on each stream and its exit code.
struct ConfiguredSyncResult {
    stdout: String,
    stderr: String,
    exitcode: i32,
}

impl ConfiguredSyncResult {
    fn failed(stderr: String) -> Self {
        Self {
            stdout: String::new(),
            stderr,
            exitcode: 1,
        }
    }
}

fn run_configured_sync_job(job: ConfiguredSyncJob) -> ConfiguredSyncResult {
    use crate::sync::SyncBackend;

    let info = |line: String| if job.silent { String::new() } else { line };
    // pre_sync (controller.py:211-214)
    let mut result = ConfiguredSyncResult {
        stdout: info(format!(
            ">>> Syncing repository '{}' into '{}'...\n",
            job.name,
            job.config.location.display()
        )),
        stderr: String::new(),
        exitcode: 0,
    };
    let Some(settings) = &job.git else {
        let mut backend = crate::sync::SyncDispatcher::configured(job.options);
        if let Err(error) = backend.sync(&job.config) {
            result
                .stderr
                .push_str(&format!("!!! Sync error in '{}': {error}\n", job.name));
            result.exitcode = 1;
        } else {
            result
                .stdout
                .push_str(&info(format!("=== Sync completed for {}\n", job.name)));
        }
        return result;
    };
    let report = crate::sync::portage_git_sync(&job.config, &job.options, settings);
    result.stdout.push_str(&report.stdout);
    result.stderr.push_str(&report.stderr);
    result.exitcode = report.exitcode;
    // do_callback (controller.py:171-181)
    if report.exitcode == 0 {
        result
            .stdout
            .push_str(&info(format!("=== Sync completed for {}\n", job.name)));
    }
    // get_repo_revision_history(self.settings["EROOT"], [repo])
    // (controller.py:163)
    crate::sync::update_git_revision_history(
        &job.eroot,
        &job.name,
        &job.config.location,
        job.options.is_volatile(),
    );
    // perform_post_sync_hook (controller.py:165-167) runs whatever the sync
    // returned; a failing hook does not change the sync's exit code.
    if let Err(error) =
        crate::sync::run_repository_post_sync_hooks(&job.config, &job.options, report.updated)
    {
        result.stderr.push_str(&format!("!!! {error}\n"));
    }
    result
}

fn run_configured_sync_jobs(
    jobs: Vec<ConfiguredSyncJob>,
    max_jobs: usize,
) -> Vec<(usize, ConfiguredSyncResult)> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let metadata = jobs
        .iter()
        .map(|job| (job.name.clone(), job.masters.clone()))
        .collect::<Vec<_>>();
    let selected = metadata
        .iter()
        .map(|(name, _)| name.clone())
        .collect::<BTreeSet<_>>();
    let mut slots = jobs.into_iter().map(Some).collect::<Vec<_>>();
    let mut pending = (0..slots.len()).collect::<BTreeSet<_>>();
    let mut completed = BTreeSet::new();
    let mut results = Vec::with_capacity(slots.len());
    let limit = max_jobs.max(1).min(slots.len());

    // Each repository sync is a blocking task: the backends are synchronous
    // and wait on their git/rsync children through the runtime.
    crate::runtime::block_on(async {
        let mut workers = tokio::task::JoinSet::new();
        while !pending.is_empty() || !workers.is_empty() {
            while workers.len() < limit && !pending.is_empty() {
                let ready = pending.iter().copied().find(|index| {
                    metadata[*index]
                        .1
                        .iter()
                        .all(|master| !selected.contains(master) || completed.contains(master))
                });
                let Some(index) =
                    ready.or_else(|| workers.is_empty().then(|| *pending.first().unwrap()))
                else {
                    break;
                };
                pending.remove(&index);
                let job = slots[index].take().expect("pending sync job exists");
                workers.spawn_blocking(move || {
                    let name = job.name.clone();
                    let job_index = job.index;
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_configured_sync_job(job)
                    }))
                    .unwrap_or_else(|_| {
                        ConfiguredSyncResult::failed("!!! sync worker panicked\n".to_string())
                    });
                    (job_index, name, result)
                });
            }

            if let Some(finished) = workers.join_next().await {
                let (index, name, result) = finished.expect("a sync worker catches its own panic");
                completed.insert(name);
                results.push((index, result));
            }
        }
    });
    // SyncScheduler._task_exit appends each retval as its sync finishes.
    results
}

fn available_space_bytes(path: &Path) -> Option<u128> {
    let mut existing = path;
    while !existing.exists() {
        existing = existing.parent()?;
    }
    let mut command = std::process::Command::new("df");
    command
        .arg("-Pk")
        .arg(existing)
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    let output = crate::runtime::block_on(crate::executor::spawn::output(command)).ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())?
        .split_whitespace()
        .nth(3)?
        .parse::<u128>()
        .ok()
        .and_then(|blocks| blocks.checked_mul(1024))
}

fn inherited_jobserver() -> Option<crate::executor::Jobserver> {
    std::env::var("MAKEFLAGS")
        .ok()
        .and_then(|makeflags| crate::executor::Jobserver::from_makeflags(&makeflags).ok())
        .flatten()
}

fn mtimedb_resume_options(
    state: ResumeOptionState,
) -> Result<crate::executor::mtimedb::ResumeOptions, SessionError> {
    use crate::executor::mtimedb::{ResumeOptionName, ResumeOptionValue};

    let mut options = crate::executor::mtimedb::ResumeOptions::new();
    for (name, enabled) in [
        ("--fetchonly", state.fetchonly),
        ("--getbinpkg", state.getbinpkg),
        ("--usepkg", state.usepkg),
        ("--usepkgonly", state.usepkgonly),
        ("--buildpkg", state.buildpkg),
        ("--buildpkgonly", state.buildpkgonly),
        ("--keep-going", state.keep_going),
        ("--onlydeps", state.onlydeps),
        ("--oneshot", state.oneshot),
        ("--deep", state.deep),
        ("--update", state.update),
    ] {
        if enabled {
            let name = ResumeOptionName::new(name)
                .map_err(|error| SessionError::Config(error.to_string()))?;
            options.insert(name, ResumeOptionValue::Bool(true));
        }
    }
    Ok(options)
}

fn system_load_average() -> f64 {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse().ok())
        .unwrap_or(0.0)
}

fn unsupported_resume_merge_options(
    options: &EmergeOptions,
    installed_db_is_empty: bool,
) -> Vec<&'static str> {
    unsupported_real_merge_options(options, installed_db_is_empty)
        .into_iter()
        .filter(|option| !matches!(*option, "--resume" | "--skipfirst"))
        .collect()
}

fn ask_user_to_continue(request: &EmergeRequest) -> Result<bool, SessionError> {
    let prompt = if request.options.fetchonly || request.options.fetch_all_uri {
        "Would you like to fetch the source files for these packages?"
    } else if request.action == EmergeAction::Deselect {
        "Would you like to remove these packages from your world favorites?"
    } else if matches!(
        request.action,
        EmergeAction::Depclean
            | EmergeAction::Unmerge
            | EmergeAction::Prune
            | EmergeAction::Clean
            | EmergeAction::RageClean
    ) {
        "Would you like to unmerge these packages?"
    } else {
        "Would you like to merge these packages?"
    };
    user_query(prompt, request.options.ask_enter_invalid)
}

/// `UserQuery.query(prompt, enter_invalid)` with the Yes/No responses:
/// whether the answer was Yes.
fn user_query(prompt: &str, enter_invalid: bool) -> Result<bool, SessionError> {
    loop {
        print!("{prompt} [Yes/No] ");
        std::io::stdout()
            .flush()
            .map_err(|err| SessionError::Io(format!("stdout: {err}")))?;

        let mut answer = String::new();
        let bytes = std::io::stdin()
            .read_line(&mut answer)
            .map_err(|err| SessionError::Io(format!("stdin: {err}")))?;
        if bytes == 0 {
            println!("Interrupted.");
            return Ok(false);
        }
        let answer = answer.trim();
        if !answer.is_empty() || !enter_invalid {
            if "yes".starts_with(&answer.to_ascii_lowercase()) {
                return Ok(true);
            }
            if "no".starts_with(&answer.to_ascii_lowercase()) {
                return Ok(false);
            }
        }
        print!("Sorry, response '{answer}' not understood. ");
    }
}

fn reinstall_changed_use(options: &EmergeOptions) -> bool {
    matches!(options.reinstall.as_deref(), Some("changed-use"))
}

fn without_built_slot_operators(expression: &str) -> String {
    expression
        .split_whitespace()
        .map(|token| {
            let leading = token.len() - token.trim_start_matches('(').len();
            let trailing = token.len() - token.trim_end_matches(')').len();
            let end = token.len().saturating_sub(trailing);
            if leading >= end {
                return token.to_string();
            }
            let core = &token[leading..end];
            let Ok(mut atom) = Atom::parse_with_options(core, SESSION_DEPENDENCY_ATOM_OPTIONS)
            else {
                return token.to_string();
            };
            let Some(slot) = atom.slot.as_mut() else {
                return token.to_string();
            };
            if slot.operator.as_deref() != Some("=") {
                return token.to_string();
            }
            slot.sub_slot = None;
            slot.operator = None;
            format!("{}{}{}", "(".repeat(leading), atom, ")".repeat(trailing))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn quickpkg_option_enabled(options: &[String], name: &str) -> bool {
    options.iter().enumerate().any(|(index, option)| {
        option == &format!("{name}=y")
            || (option == name && options.get(index + 1).is_some_and(|value| value == "y"))
    })
}

/// The `emerge --version` banner.
fn version_banner() -> String {
    format!(
        "diverge {} (emerge-compatible)\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// The `emerge --moo` easter egg.
const MOO: &str = concat!(
    "\n",
    "  Gentoo Linux; Bug #1\n",
    "         (__)\n",
    "         (oo)\n",
    "   /------\\/\n",
    "  / |    ||\n",
    " *  /\\---/\\\n",
    "    ~~   ~~\n",
    "...\"Have you mooed today?\"...\n"
);

/// Loads every configured repository into one combined [`PackageDb`]. A
/// malformed/foreign tree is skipped rather than aborting the run.
fn load_repositories(
    repos: &[RepoConfig],
    root_role: RootRole,
    depend_phase: &crate::repository::DependPhaseDirs,
    depcachedir: &Path,
) -> Result<PackageDb, SessionError> {
    let indexed = repos.iter().enumerate().collect::<Vec<_>>();
    // RepoConfigLoader's prepos: each configured repository by name and
    // alias, for the masters lookup (portage/repository/config.py:1244-1261).
    let configured = repos
        .iter()
        .flat_map(|repo| {
            std::iter::once(&repo.name)
                .chain(&repo.aliases)
                .map(|name| (name.clone(), repo.location.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    let loaded = crate::parallel::parallel_map(&indexed, |(index, repo)| {
        repo.location
            .is_dir()
            .then(|| {
                Repository::load_best_effort(
                    &repo.location,
                    root_role,
                    i32::try_from(*index).unwrap_or(i32::MAX),
                    depend_phase.clone(),
                    Some(depcachedir),
                    Some(configured.clone()),
                )
                .ok()
                .map(|repository| repository.db)
            })
            .flatten()
    });

    let mut combined = PackageDb::new();
    for database in loaded.into_iter().flatten() {
        combined.merge_owned(database);
    }
    Ok(combined)
}

/// `ROOT`: `eroot` without the `EPREFIX` at its end.
fn target_root_of(eroot: &Path, eprefix: &str) -> PathBuf {
    let prefix = Path::new(eprefix.trim_start_matches('/'));
    if eprefix.is_empty() {
        return eroot.to_path_buf();
    }
    let mut root = eroot.to_path_buf();
    if root.ends_with(prefix) {
        for _ in prefix.components() {
            root.pop();
        }
    }
    root
}

fn target_root_paths_differ(config_root: &Path, eroot: &Path) -> bool {
    config_root != eroot
}

fn package_db_for_root(db: PackageDb, root: RootRole, source: crate::dbapi::DbKind) -> PackageDb {
    let mut rooted = PackageDb::new();
    for mut candidate in db.into_candidates() {
        candidate.identity.root = root;
        candidate.identity.source = source;
        rooted.insert_candidate(candidate);
    }
    rooted
}

fn repo_configs_from_typed(config_root: &Path, config: &PortageConfig) -> Vec<RepoConfig> {
    let mut repos = config
        .repositories
        .iter()
        .map(|repository| RepoConfig {
            name: repository.name.clone(),
            aliases: repository.aliases.clone(),
            masters: repository.masters.clone(),
            location: repository.location.clone(),
            sync_type: repository.sync.sync_type.clone(),
            sync_uri: repository
                .sync
                .sync_uri
                .as_deref()
                .and_then(|value| value.split_whitespace().next())
                .map(str::to_string),
            auto_sync: repository.sync.auto_sync,
            sync_openpgp_key_path: repository
                .options
                .get("sync-openpgp-key-path")
                .map(PathBuf::from),
            sync_hooks_only_on_change: repository
                .options
                .get("sync-hooks-only-on-change")
                .is_some_and(|value| {
                    matches!(
                        value.to_ascii_lowercase().as_str(),
                        "true" | "yes" | "y" | "1"
                    )
                }),
        })
        .collect::<Vec<_>>();
    if repos.is_empty() {
        let mut candidates = Vec::new();
        if let Some(portdir) = config.variables.get("PORTDIR") {
            candidates.push(PathBuf::from(portdir));
        }
        candidates.extend(
            ["var/db/repos/gentoo", "usr/portage"]
                .into_iter()
                .map(|path| config_root.join(path)),
        );
        if let Some(location) = candidates.into_iter().find(|path| path.is_dir()) {
            repos.push(RepoConfig {
                name: "gentoo".to_string(),
                aliases: Vec::new(),
                masters: Vec::new(),
                location,
                sync_type: None,
                sync_uri: None,
                auto_sync: true,
                sync_openpgp_key_path: None,
                sync_hooks_only_on_change: false,
            });
        }
    }
    repos
}

fn load_repo_option_maps(config_root: &Path) -> BTreeMap<String, BTreeMap<String, String>> {
    let base = config_root.join("etc/portage/repos.conf");
    let mut files = Vec::new();
    if base.is_file() {
        files.push(base);
    } else if base.is_dir()
        && let Ok(entries) = std::fs::read_dir(base)
    {
        files.extend(entries.filter_map(Result::ok).map(|entry| entry.path()));
        files.sort();
    }
    let mut sections = BTreeMap::<String, BTreeMap<String, String>>::new();
    for file in files {
        let Ok(content) = std::fs::read_to_string(file) else {
            continue;
        };
        let mut section = None::<String>;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                section = Some(name.trim().to_string());
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let Some(section) = section.as_ref() else {
                continue;
            };
            sections.entry(section.clone()).or_default().insert(
                key.trim().to_string(),
                value.trim().trim_matches(['\'', '"']).to_string(),
            );
        }
    }
    sections
}

fn repo_option<'a>(
    sections: &'a BTreeMap<String, BTreeMap<String, String>>,
    repository: &str,
    key: &str,
) -> Option<&'a str> {
    sections
        .get(repository)
        .and_then(|values| values.get(key))
        .or_else(|| sections.get("DEFAULT").and_then(|values| values.get(key)))
        .map(String::as_str)
}

fn parse_sync_umask(value: &str) -> Result<u32, SessionError> {
    let value = value.trim().trim_start_matches("0o");
    u32::from_str_radix(value, 8)
        .ok()
        .filter(|mask| *mask <= 0o777)
        .ok_or_else(|| SessionError::Config(format!("invalid sync-umask '{value}'")))
}

fn parse_sync_number(value: &str, name: &str) -> Result<u32, SessionError> {
    value
        .trim()
        .parse()
        .map_err(|_| SessionError::Config(format!("invalid {name} '{value}'")))
}

fn parse_sync_duration(value: &str, name: &str) -> Result<std::time::Duration, SessionError> {
    value
        .trim()
        .parse::<u64>()
        .map(std::time::Duration::from_secs)
        .map_err(|_| SessionError::Config(format!("invalid {name} '{value}'")))
}

fn root_scoped_setting_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() && root != Path::new("/") {
        root.join(path.strip_prefix("/").unwrap_or(path))
    } else if path.is_relative() {
        root.join(path)
    } else {
        path.to_path_buf()
    }
}

fn parse_sync_bool(value: Option<&str>, name: &str) -> Result<bool, SessionError> {
    let Some(value) = value else {
        return Ok(false);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "y" | "1" => Ok(true),
        "false" | "no" | "n" | "0" => Ok(false),
        _ => Err(SessionError::Config(format!(
            "invalid {name} value '{value}'"
        ))),
    }
}

fn rsync_timeout_option(options: &str) -> Option<String> {
    let tokens = shell_words::split(options).ok()?;
    for (index, token) in tokens.iter().enumerate() {
        if let Some(timeout) = token.strip_prefix("--timeout=") {
            return Some(timeout.to_string());
        }
        if token == "--timeout" {
            return tokens.get(index + 1).cloned();
        }
    }
    None
}

/// Loads the active profile from the `etc/portage/make.profile` symlink chain.
fn load_profile(
    config_root: &Path,
) -> Result<(Option<StackedProfile>, Vec<PathBuf>), SessionError> {
    let mut profiles = profile_paths(config_root)?;
    if profiles.is_empty() {
        return Ok((None, profiles));
    }
    let custom_profile = config_root.join("etc/portage/profile");
    if custom_profile.is_dir() {
        profiles.push(custom_profile);
    }
    let profile = StackedProfile::load(&ProfileStack {
        profiles: profiles.clone(),
    })
    .and_then(|profile| profile.with_user_config(config_root.join("etc/portage")))
    .map_err(|e| SessionError::Config(format!("profile: {e}")))?;
    Ok((Some(profile), profiles))
}

fn profile_paths(config_root: &Path) -> Result<Vec<PathBuf>, SessionError> {
    for rel in ["etc/portage/make.profile", "etc/make.profile"] {
        let link = config_root.join(rel);
        if link.exists() {
            return ProfileStack::resolve(&link)
                .map(|stack| stack.profiles)
                .map_err(|error| SessionError::Config(format!("profile: {error}")));
        }
    }
    Ok(Vec::new())
}

impl Session {
    /// The package names of `VirtualsManager.get_virts_p()`
    /// ([`Self::profile_dir_virtuals`]' keys).
    fn profile_virtual_names(&self) -> BTreeSet<String> {
        self.profile_dir_virtuals()
            .into_iter()
            .filter_map(|(key, _)| key.split_once('/').map(|(_, name)| name.to_string()))
            .collect()
    }

    /// `str(settings.get_virts_p().get(myp)[0])` as cpv_expand.py:95-97
    /// reads it: get_virts_p (VirtualsManager.py:240-251) keeps, per
    /// package name, the provider list of the first virtual key with that
    /// name, in [`Self::profile_dir_virtuals`]' order.
    fn profile_virts_p(&self, myp: &str) -> Option<String> {
        self.profile_dir_virtuals()
            .into_iter()
            .find(|(key, _)| key.split_once('/').is_some_and(|(_, name)| name == myp))
            .and_then(|(_, providers)| providers.into_iter().next())
    }

    /// `VirtualsManager.getvirtuals()` (VirtualsManager.py:137-177): the
    /// old-style virtuals the profiles' `virtuals` files define
    /// (`_read_dirVirtuals`, :45-113), each file read with grabdict (a key
    /// repeated on a later line extends its list, util/__init__.py:443-444),
    /// stacked with `stack_dictlist(..., incremental=True)` (:213-270: keys
    /// in first-insertion order, a key whose list ends empty deleted) and
    /// each list reversed (:111-113). The vartree adds none
    /// (`vartree.get_all_provides()` returns `{}`, vartree.py:1804-1805),
    /// so `_compile_virtuals` returns these lists unchanged.
    pub(crate) fn profile_dir_virtuals(&self) -> Vec<(String, Vec<String>)> {
        let Ok(mut profiles) = profile_paths(&self.config_root) else {
            return Vec::new();
        };
        if profiles.is_empty() {
            return Vec::new();
        }
        let custom_profile = self.config_root.join("etc/portage/profile");
        if custom_profile.is_dir() {
            profiles.push(custom_profile);
        }
        let mut stacked: Vec<(String, Vec<String>)> = Vec::new();
        for profile in profiles {
            let text = std::fs::read_to_string(profile.join("virtuals")).unwrap_or_default();
            // grabdict (util/__init__.py:423-446): words up to the first one
            // starting with '#', at least two of them; the first word keys
            // the rest, appended to what earlier lines gave it.
            let mut file: Vec<(String, Vec<String>)> = Vec::new();
            for line in text.lines() {
                let words: Vec<&str> = line
                    .split_whitespace()
                    .take_while(|word| !word.starts_with('#'))
                    .collect();
                if let [key, values @ ..] = words.as_slice()
                    && !values.is_empty()
                {
                    let values = values.iter().map(|v| v.to_string());
                    match file.iter_mut().find(|(existing, _)| existing == key) {
                        Some((_, list)) => list.extend(values),
                        None => file.push((key.to_string(), values.collect())),
                    }
                }
            }
            for (key, values) in file {
                // The key must be a plain cp atom, each provider an atom
                // (a leading "-" allowed); invalid entries are skipped.
                let valid_key = Atom::parse(&key)
                    .is_ok_and(|atom| atom.blocker.is_none() && atom.to_string() == atom.cp());
                if !valid_key {
                    continue;
                }
                let providers: Vec<String> = values
                    .into_iter()
                    .filter(|value| {
                        let atom = value.strip_prefix('-').unwrap_or(value);
                        Atom::parse(atom).is_ok_and(|atom| atom.blocker.is_none())
                    })
                    .collect();
                if providers.is_empty() {
                    continue;
                }
                let index = match stacked.iter().position(|(existing, _)| *existing == key) {
                    Some(index) => index,
                    None => {
                        stacked.push((key, Vec::new()));
                        stacked.len() - 1
                    }
                };
                let list = &mut stacked[index].1;
                for provider in providers {
                    if provider == "-*" {
                        list.clear();
                    } else if let Some(removed) = provider.strip_prefix('-') {
                        if let Some(position) = list.iter().position(|existing| existing == removed)
                        {
                            list.remove(position);
                        }
                    } else if !list.contains(&provider) {
                        list.push(provider);
                    }
                }
                if list.is_empty() {
                    stacked.remove(index);
                }
            }
        }
        for (_, providers) in &mut stacked {
            providers.reverse();
        }
        stacked
    }

    /// The profile Portage names in the descriptions of the @system and
    /// @profile sets: the last profile of the stack, /etc/portage/profile
    /// left out (`PackagesSystemSet`'s `desc_profile`).
    pub(crate) fn profile_location(&self) -> Option<PathBuf> {
        profile_paths(&self.config_root).ok()?.last().cloned()
    }
}

fn active_profile_path(config_root: &Path) -> Option<PathBuf> {
    ["etc/portage/make.profile", "etc/make.profile"]
        .into_iter()
        .map(|path| config_root.join(path))
        .find(|path| path.exists())
}

/// The expanded atoms of every argument: atom arguments as `_select_files`
/// expanded them (`_dep_expand` for a category-less one) and the atoms of
/// `@set` arguments. Portage's `select_files` builds each AtomArg and SetArg
/// with the same `onlydeps` flag, so under `--onlydeps` none of their
/// packages are merged.
fn requested_target_atoms(targets: &[crate::session_targets::ExpandedTarget]) -> Vec<String> {
    targets.iter().map(|target| target.atom.clone()).collect()
}

/// The atoms of the `targets` that `include` selects, parsed as dependency
/// atoms (an unparsable one is left out).
fn parsed_target_atoms(
    targets: &[crate::session_targets::ExpandedTarget],
    include: fn(&crate::session_targets::ExpandedTarget) -> bool,
) -> impl Iterator<Item = Atom> + '_ {
    targets
        .iter()
        .filter(move |target| include(target))
        .filter_map(|target| {
            Atom::parse_with_options(&target.atom, SESSION_DEPENDENCY_ATOM_OPTIONS).ok()
        })
}

/// `depgraph._accept_blocker_conflicts()` for the run holding `graph`:
/// always False when backtracking is enabled, otherwise True for
/// --buildpkgonly, --fetchonly, --fetch-all-uri and --nodeps
/// (`_emerge/depgraph.py:9302-9316`).
fn accept_blocker_conflicts(
    request: &EmergeRequest,
    graph: &crate::slot_conflict::ConflictGraph,
) -> bool {
    let options = &request.options;
    !graph.allow_backtracking
        && (options.buildpkgonly || options.fetchonly || options.fetch_all_uri || options.nodeps)
}

fn resolver_plan_merges(plan: &[ResolverPlanItem]) -> Vec<String> {
    plan.iter()
        .filter_map(|item| match item {
            ResolverPlanItem::Merge(item) => Some(item.cpv.clone()),
            ResolverPlanItem::Uninstall { .. } | ResolverPlanItem::SolvedBlocker { .. } => None,
        })
        .collect()
}

fn resolver_plan_legacy_mergelist(plan: &[ResolverPlanItem]) -> Vec<String> {
    let mut mergelist = Vec::new();
    for item in plan {
        match item {
            ResolverPlanItem::Merge(item) => mergelist.push(item.cpv.clone()),
            ResolverPlanItem::Uninstall { cpv, blocker, .. } => {
                mergelist.push(format!("[uninstall]{cpv}"));
                mergelist.push(blocker.clone());
            }
            ResolverPlanItem::SolvedBlocker { blocker, .. } => mergelist.push(blocker.clone()),
        }
    }
    mergelist
}

/// Makes `available` show the package type `plan` merges for each cpv: the
/// ebuild where the run went past the binary package selection would take
/// (a binary package masked by backtracking, e.g. "slot_operator_mask_built").
fn prefer_plan_sources(available: &mut PackageDb, plan: &[ResolverPlanItem]) {
    for item in plan {
        let ResolverPlanItem::Merge(item) = item else {
            continue;
        };
        if item.source.is_binary()
            || !available
                .metadata(&item.cpv)
                .is_some_and(crate::dbapi::PackageMetadata::is_binary)
        {
            continue;
        }
        let ebuild = available
            .candidates_for_cpv(&item.cpv)
            .into_iter()
            .rev()
            .find(|candidate| !candidate.metadata.is_binary())
            .map(|candidate| candidate.identity.clone());
        if let Some(identity) = ebuild {
            available.prefer_candidate(identity);
        }
    }
}

/// The package type the depgraph selected for each merge of `plan`.
fn plan_merge_sources(
    plan: &[ResolverPlanItem],
) -> HashMap<String, crate::depgraph::ResolvedPackageSource> {
    plan.iter()
        .filter_map(|item| match item {
            ResolverPlanItem::Merge(item) => Some((item.cpv.clone(), item.source.clone())),
            ResolverPlanItem::Uninstall { .. } | ResolverPlanItem::SolvedBlocker { .. } => None,
        })
        .collect()
}

fn reconcile_resolver_plan(plan: &mut Vec<ResolverPlanItem>, mergelist: &[String]) {
    // A merge the session adds (a rebuild) is the ebuild; one the resolver
    // selected keeps the package type it selected.
    let source_of = |plan: &[ResolverPlanItem], cpv: &str| {
        plan.iter()
            .find_map(|item| match item {
                ResolverPlanItem::Merge(item) if item.cpv == cpv => Some(item.source.clone()),
                _ => None,
            })
            .unwrap_or(crate::depgraph::ResolvedPackageSource::Source)
    };
    if !plan.iter().any(|item| {
        matches!(
            item,
            ResolverPlanItem::Uninstall { .. } | ResolverPlanItem::SolvedBlocker { .. }
        )
    }) {
        *plan = mergelist
            .iter()
            .map(|cpv| {
                ResolverPlanItem::Merge(crate::depgraph::MergeItem {
                    cpv: cpv.clone(),
                    already_installed: false,
                    onlydeps_argument: false,
                    source: source_of(plan, cpv),
                })
            })
            .collect();
        return;
    }

    let retained: HashSet<&str> = mergelist.iter().map(String::as_str).collect();
    plan.retain(|item| match item {
        ResolverPlanItem::Merge(item) => retained.contains(item.cpv.as_str()),
        ResolverPlanItem::Uninstall { replacement, .. } => retained.contains(replacement.as_str()),
        ResolverPlanItem::SolvedBlocker { .. } => true,
    });
    let mut present: HashSet<String> = resolver_plan_merges(plan).into_iter().collect();
    for cpv in mergelist {
        if present.insert(cpv.clone()) {
            plan.push(ResolverPlanItem::Merge(crate::depgraph::MergeItem {
                cpv: cpv.clone(),
                already_installed: false,
                onlydeps_argument: false,
                source: crate::depgraph::ResolvedPackageSource::Source,
            }));
        }
    }
}

/// Renders the resolution outcome as an emerge-style plan report.
fn render_plan(request: &EmergeRequest, outcome: &ResolveOutcome, session: &Session) -> String {
    render_plan_with_missing_targets(
        request,
        outcome,
        session,
        &crate::session_targets::ArgumentProblems::default(),
        None,
    )
}

fn render_plan_with_missing_targets(
    request: &EmergeRequest,
    outcome: &ResolveOutcome,
    session: &Session,
    missing_targets: &crate::session_targets::ArgumentProblems,
    plan: Option<&[ResolverPlanItem]>,
) -> String {
    let (stdout, stderr) = render_plan_streams(
        request,
        outcome,
        session,
        missing_targets,
        plan,
        ResolutionStats::default(),
        None,
        None,
        None,
    );
    stdout + &stderr
}

/// The lines of `action_depclean`'s warning message (_emerge/actions.py),
/// each printed after a " * " prefix.
/// `{prog}` stands for the program name (`cli::program_name`).
pub(crate) const DEPCLEAN_BANNER: [&str; 11] = [
    "Always study the list of packages to be cleaned for any obvious",
    "mistakes. Packages that are part of the world set will always",
    "be kept.  They can be manually added to this set with",
    "`{prog} --noreplace <atom>`.  Packages that are listed in",
    "package.provided (see portage(5)) will be removed by",
    "depclean, even if they are part of the world set.",
    "",
    "As a safety measure, depclean will not remove any packages",
    "unless *all* required dependencies have been resolved.  As a",
    "consequence of this, it often becomes necessary to run ",
    "`{prog} --update --newuse --deep @world` prior to depclean.",
];

/// The dependency keys `_calc_depclean`'s remove-mode graph follows
/// (`_add_pkg_deps`; DEPEND and BDEPEND are dropped by --with-bdeps=n).
pub(crate) const DEPCLEAN_DEP_KEYS: [&str; 5] =
    ["RDEPEND", "PDEPEND", "IDEPEND", "DEPEND", "BDEPEND"];

/// Whether emerge shows the "Calculating dependencies" spinner and its
/// timing line (depgraph.py `_spinner_start`: not with --quiet or
/// --nodeps).
pub(crate) fn shows_dependency_spinner(options: &EmergeOptions) -> bool {
    !options.quiet.is_yes() && !options.nodeps
}

/// Whether a real merge displays its merge list before merging
/// (_resolve_in_process, actions.py:347-351):
///
/// ```python
/// if (
///     not pretend
///     and ("--ask" in myopts or "--tree" in myopts or "--verbose" in myopts)
///     and not ("--quiet" in myopts and "--ask" not in myopts)
/// ):
/// ```
fn merge_list_displayed_before_merge(options: &EmergeOptions) -> bool {
    !options.pretend
        && (options.ask.is_yes() || options.tree || options.verbose)
        && !(options.quiet.is_yes() && !options.ask.is_yes())
}

/// What emerge writes to stdout before the dependency calculation finishes:
/// the "These are the packages that would be ..." header, then the static
/// spinner notice and the resolution timing (depgraph.py
/// `_start_resolution_display` and `_show_resolution_report`;
/// stdout_spinner's STATIC mode, which a non-tty stdout gets).
fn resolution_preamble(request: &EmergeRequest, stats: ResolutionStats) -> String {
    let options = &request.options;
    let mut out = resolution_notice_start(request);
    if options.quiet.is_yes() {
        return out;
    }
    if shows_dependency_spinner(options) {
        let max_retries = options.backtrack.unwrap_or(20);
        out.push_str(" done!\n");
        if stats.resume {
            out.push_str(&format!(
                "Dependency resolution took {:.2} s.\n\n",
                stats.elapsed.as_secs_f64()
            ));
        } else {
            out.push_str(&format!(
                "Dependency resolution took {:.2} s (backtrack: {}/{max_retries}).\n\n",
                stats.elapsed.as_secs_f64(),
                stats.backtracked,
            ));
        }
    }
    out
}

/// `stdout` without the [`resolution_preamble`] it starts with: the
/// spinner's notice, `" done!"` and the timing line, as that function
/// writes them for `request`.
fn strip_resolution_preamble<'a>(request: &EmergeRequest, stdout: &'a str) -> &'a str {
    let Some(rest) = stdout.strip_prefix(&resolution_notice_start(request)) else {
        return stdout;
    };
    if request.options.quiet.is_yes() || !shows_dependency_spinner(&request.options) {
        return rest;
    }
    let Some(rest) = rest.strip_prefix(" done!\n") else {
        return rest;
    };
    match rest.split_once('\n') {
        Some((timing, rest)) if timing.starts_with("Dependency resolution took ") => {
            rest.strip_prefix('\n').unwrap_or(rest)
        }
        _ => rest,
    }
}

/// What emerge writes to stdout once the dependency calculation starts:
/// the header of `_start_resolution_display` (depgraph.py:12216-12245) and
/// the spinner's `begin_notice` in STATIC mode, `"Calculating dependencies
/// ..."` (stdout_spinner.py:105-111), which `end_notice` completes with
/// `" done!\n"` (:126-134) or `interrupt_notice` with `"\n"` (:141-150).
pub(crate) fn resolution_notice_start(request: &EmergeRequest) -> String {
    let options = &request.options;
    let mut out = String::new();
    if options.quiet.is_yes() {
        return out;
    }
    if options.pretend || options.ask.is_yes() || options.tree || options.verbose {
        let action = if options.fetchonly || options.fetch_all_uri {
            "fetched"
        } else if options.buildpkgonly {
            "built"
        } else {
            "merged"
        };
        let order = if options.tree && !options.nodeps && action != "fetched" {
            if options.unordered_display {
                ""
            } else {
                ", in reverse order"
            }
        } else {
            ", in order"
        };
        out.push_str(&format!(
            "\nThese are the packages that would be {action}{order}:\n\n"
        ));
    }
    if shows_dependency_spinner(options) {
        out.push_str("Calculating dependencies ...");
    }
    out
}

/// What a real merge prints before the Scheduler runs: the resolution
/// preamble, and on --resume (action_build's resume branch) the timing line
/// without a backtrack count followed by "*** Resuming merge...".
fn merge_preamble(request: &EmergeRequest, report: &MergeReport) -> String {
    let stats = ResolutionStats {
        elapsed: std::time::Duration::from_millis(report.resolve_millis),
        backtracked: report.backtracked,
        resume: report.resume.is_some(),
    };
    let mut out = resolution_preamble(request, stats);
    if stats.resume {
        out.push_str(&format!(
            "*** Resuming {}...\n",
            crate::executor::mtimedb::ResumeOperation::Merge.as_str()
        ));
    }
    out
}

/// Renders the resolution outcome as emerge's (stdout, stderr) pair.
fn render_plan_streams(
    request: &EmergeRequest,
    outcome: &ResolveOutcome,
    session: &Session,
    missing_targets: &crate::session_targets::ArgumentProblems,
    plan: Option<&[ResolverPlanItem]>,
    stats: ResolutionStats,
    unsatisfied: Option<&UnsatisfiedParents>,
    display_params: Option<&ResolveParams>,
    display_graph: Option<&crate::depgraph::DisplayGraph>,
) -> (String, String) {
    let mut out = String::new();

    // A hard failure (not an autounmask suggestion) aborts the plan render:
    // emerge has already printed the preamble, and `display_problems` writes
    // the failure to stderr.
    // _show_slot_collision_notice shows the merge list `_resolve`
    // serialized before it failed on the slot conflict (_show_merge_list).
    if let Some(err) = &outcome.error
        && !outcome.needs_autounmask()
        && *err != ResolveFailure::SlotConflict
    {
        let mut problems = String::new();
        match err {
            ResolveFailure::Unsatisfied(target) => {
                // display_problems writes `_missing_args` (depgraph.py:11306-11346)
                // before it shows `_unsatisfied_deps_for_display`
                // (depgraph.py:11435-11436).
                render_argument_problems(&mut problems, request, missing_targets);
                let params = session.resolve_params(request);
                render_unsatisfied_target(
                    &mut problems,
                    request,
                    session,
                    &params,
                    &AtomArguments::new(session, request),
                    target,
                    unsatisfied,
                );
                return (resolution_preamble(request, stats), problems);
            }
            ResolveFailure::RequiredUseUnsatisfied { cpv, .. } => {
                let params = session.resolve_params(request);
                render_required_use_unsatisfied(
                    &mut problems,
                    request,
                    session,
                    &params,
                    cpv,
                    unsatisfied,
                    missing_targets,
                );
                return (resolution_preamble(request, stats), problems);
            }
            _ => problems.push_str(&format!("!!! Dependency resolution failed: {err}\n")),
        }
        render_argument_problems(&mut problems, request, missing_targets);
        return (resolution_preamble(request, stats), problems);
    }

    out.push_str(&resolution_preamble(request, stats));
    let options = &request.options;
    let params = display_params
        .cloned()
        .unwrap_or_else(|| session.resolve_params(request));
    let mut display = MergeListDisplay::new(options);
    display.force_reinstall.clone_from(&outcome.force_reinstall);
    // The repository copy of each package the resolution selected, and the
    // package type it selected.
    let mut available = session.resolver_available(request);
    if let Some(plan) = plan {
        prefer_plan_sources(&mut available, plan);
    }
    // action_build drops --tree under --nodeps.
    let tree_graph = display_graph.filter(|_| options.tree && !options.nodeps);
    if let (Some(plan), Some(graph)) = (plan, tree_graph) {
        display.tree_lines(&mut out, plan, graph, request, session, &available, &params);
    } else if let Some(plan) = plan.filter(|plan| !plan.is_empty() || outcome.error.is_none()) {
        // A failed run's list (a slot conflict's) has no plan, only its cpvs.
        display.plan_lines(&mut out, plan.iter(), request, session, &available, &params);
    } else {
        for cpv in &outcome.mergelist {
            session.record_display_aux_gets(request, cpv);
            display.merge_line(&mut out, cpv, session, &available, &params, options);
        }
    }
    // `Display.__call__` prints the counters only at verbosity 3.
    if display.verbosity == 3 {
        out.push_str(&format!("\n{}\n", display.counters));
    }

    // depgraph.display_problems writes the missing set atoms ("Ebuilds for
    // the following packages are either all masked or don't exist") with
    // writemsg, i.e. to stderr, after display() printed the merge list.
    let mut problems = String::new();
    render_argument_problems(&mut problems, request, missing_targets);
    (out, problems)
}

/// `_show_merge_list` for a run `_serialize_tasks` stopped on unsolvable
/// blockers (depgraph.py:10644-10650): `display(_serialized_tasks_cache)`
/// after the resolution preamble. `Display.get_display_list` keeps the
/// tasks in order and appends the unsatisfied blockers (resolver/output.py:
/// 573-591), which `print_blockers` writes after the package lines, before
/// the verbosity 3 counters (:878-882). `mergelist` is the run's merge list
/// with the --onlydeps arguments taken out.
fn render_blocked_merge_list(
    request: &EmergeRequest,
    session: &Session,
    blocked: &crate::depgraph::BlockedSerialization,
    outcome: &ResolveOutcome,
    stats: ResolutionStats,
    params: &ResolveParams,
) -> String {
    let options = &request.options;
    let mergelist = &outcome.mergelist;
    let mut out = resolution_preamble(request, stats);
    let available = session.resolver_available(request);
    let mut display = MergeListDisplay::new(options);
    display.force_reinstall.clone_from(&outcome.force_reinstall);
    let tasks: Vec<ResolverPlanItem> = blocked
        .plan
        .iter()
        .filter(|item| match item {
            ResolverPlanItem::Merge(item) => mergelist.contains(&item.cpv),
            ResolverPlanItem::Uninstall { .. } | ResolverPlanItem::SolvedBlocker { .. } => true,
        })
        .cloned()
        .collect();
    // action_build drops --tree under --nodeps; `_tree_display` walks the
    // ordered nodes only (resolver/output.py:585-588).
    if options.tree && !options.nodeps {
        display.tree_lines(
            &mut out,
            &tasks,
            &blocked.display_graph,
            request,
            session,
            &available,
            params,
        );
    } else {
        display.plan_lines(&mut out, tasks.iter(), request, session, &available, params);
    }
    // depgraph.display reverses the whole list under --tree (depgraph.py:
    // 10774-10775), the unsolvable blockers at its end included.
    let blockers: Vec<&crate::depgraph::UnsolvableBlocker> = if options.tree {
        blocked.blockers.iter().rev().collect()
    } else {
        blocked.blockers.iter().collect()
    };
    for blocker in blockers {
        let parents: Vec<String> = blocker
            .parents
            .iter()
            .map(|parent| parent.cpv.clone())
            .collect();
        display.unsatisfied_blocker_line(&mut out, &blocker.atom, &parents, options);
    }
    if display.verbosity == 3 {
        out.push_str(&format!("\n{}\n", display.counters));
    }
    out
}

/// The options `_show_circular_deps` leaves in myopts for its display and
/// every later report: `myopts.pop("--quiet", None)`, `myopts["--verbose"]
/// = True`, `myopts["--tree"] = True` (depgraph.py:10465-10467).
fn circular_display_request(request: &EmergeRequest) -> EmergeRequest {
    let mut forced = request.clone();
    forced.options.quiet = crate::cli::YesNo::Unset;
    forced.options.verbose = true;
    forced.options.tree = true;
    forced
}

/// `depgraph._show_circular_deps` (depgraph.py:10455-10576), which
/// `display_problems` runs first (:11269-11270): it drops --quiet and sets
/// --verbose and --tree, `display`s the handler's reduced merge list on
/// stdout, then writes the cycle and the handler's hints to stderr. Returns
/// (stdout after the resolution preamble, stderr). Under
/// `--circular-deps-report=json` it writes `_show_circular_deps_json`'s
/// report to stdout instead (:10461-10463). Like every report of the port,
/// it is written without colors.
fn render_circular_deps(
    request: &EmergeRequest,
    session: &Session,
    params: &ResolveParams,
    report: &crate::circular_deps::CircularDepsReport,
) -> (String, String) {
    let available = session.resolver_available(request);
    let package = |node: &crate::slot_conflict::PackageInstance| {
        package_repr(
            session,
            &available,
            &node.cpv,
            node.installed,
            !node.installed,
        )
    };
    let debug_print = || {
        // `digraph.debug_print` (util/digraph.py:349-360).
        let mut text = String::new();
        for (node, children) in &report.debug_graph {
            text.push_str(&package(node));
            text.push_str(if children.is_empty() {
                " (no children)\n"
            } else {
                " depends on\n"
            });
            for (child, priority) in children {
                text.push_str(&format!("  {} ({priority})\n", package(child)));
            }
        }
        text
    };
    let mut stdout = String::new();
    let mut stderr = String::new();
    // `_get_max_affecting_use` runs when the handler is built
    // (resolver/circular_dependency.py:355-383), then, under --debug, the
    // graph is printed before anything is computed from it (:41-48;
    // writemsg_level sends a DEBUG message to stdout, util/__init__.py:
    // 147-151, and digraph.debug_print writes to stderr).
    if let Some(value) = &report.invalid_max_use_flags {
        stderr.push_str(&format!(
            "!!! Invalid PORTAGE_CIRCULAR_MAX_USE_FLAGS: {value}\n!!! Expected an integer \
             greater than zero, using {} instead.\n",
            report.max_affecting_use
        ));
    }
    if request.options.debug {
        stdout.push_str("\n\ncircular dependency graph:\n\n");
        stderr.push_str(&debug_print());
    }
    if request.options.circular_deps_report == Some(crate::cli::CircularDepsReport::Json) {
        stdout.push_str(&report.json_text());
        return (stdout, stderr);
    }
    let forced = circular_display_request(request);
    let request = &forced;
    stderr.push_str("\n\n");
    let mut display = MergeListDisplay::new(&request.options);
    let plan: Vec<ResolverPlanItem> = report
        .merge_list
        .iter()
        .map(|node| {
            ResolverPlanItem::Merge(crate::depgraph::MergeItem {
                cpv: node.cpv.clone(),
                already_installed: node.installed,
                onlydeps_argument: false,
                source: crate::depgraph::resolved_package_source(&available, &node.cpv),
            })
        })
        .collect();
    display.tree_lines(
        &mut stdout,
        &plan,
        &report.display_graph,
        request,
        session,
        &available,
        params,
    );
    stdout.push_str(&format!("\n{}\n", display.counters));

    let prefix = " * ";
    stderr.push_str(&format!("\n{prefix}Error: circular dependencies:\n\n"));
    match &report.cycle {
        None => {
            stderr.push_str(&debug_print());
            stderr.push('\n');
        }
        Some(cycle) => {
            let lines: Vec<String> = cycle
                .iter()
                .enumerate()
                .map(|(depth, (node, edge))| {
                    let indent = " ".repeat(depth);
                    match edge {
                        Some(edge) => format!("{indent}{} ({edge})", package(node)),
                        None => format!("{indent}{} depends on", package(node)),
                    }
                })
                .collect();
            stderr.push_str(&lines.join("\n"));
        }
    }
    if !report.search_truncated.is_empty() {
        stderr.push_str(&format!(
            "\n\n{prefix}The search for USE changes was given up on for the following\n\
             {prefix}packages, because they have too many USE flags that affect the\n\
             {prefix}dependency. Raise PORTAGE_CIRCULAR_MAX_USE_FLAGS (currently {})\n\
             {prefix}to search harder:\n",
            report.max_affecting_use
        ));
        for cpv in &report.search_truncated {
            stderr.push_str(&format!("- {cpv}\n"));
        }
    }
    if !report.masked_alternatives.is_empty() {
        stderr.push_str(&format!(
            "\n\n{prefix}The following masked packages could be used instead of a\n\
             {prefix}package in the cycle. Unmasking them, for example via\n\
             {prefix}/etc/portage/package.accept_keywords, might solve it:\n"
        ));
        for (alternative, member) in &report.masked_alternatives {
            stderr.push_str(&format!("- {alternative} (instead of {member})\n"));
        }
    }
    if !report.test_dep_parents.is_empty() {
        stderr.push_str(&format!(
            "\n\n{prefix}This cycle involves test dependencies. If you do not\n\
             {prefix}need to run the test suites of the packages listed below,\n\
             {prefix}disable FEATURES=test for them. Put FEATURES=\"-test\" in\n\
             {prefix}/etc/portage/env/no-test.conf, then add the following to\n\
             {prefix}/etc/portage/package.env (see \"package.env\" in the\n\
             {prefix}portage(5) man page for more details):\n\n"
        ));
        for cpv in &report.test_dep_parents {
            stderr.push_str(&format!("={cpv} no-test.conf\n"));
        }
    }
    if report.suggestions.is_empty() {
        stderr.push_str(&format!(
            "\n\n{prefix}Note that circular dependencies can often be avoided by temporarily\n\
             {prefix}disabling USE flags that trigger optional dependencies.\n"
        ));
    } else {
        stderr.push_str("\n\nIt might be possible to break this cycle\n");
        stderr.push_str(if report.suggestions.len() == 1 {
            "by applying the following change:\n"
        } else {
            "by applying any of the following changes:\n"
        });
        stderr.push_str(&report.suggestions.concat());
        stderr.push_str(
            "\nNote that this change can be reverted, once the package has been installed.\n",
        );
        if report.large_cycle_count {
            stderr.push_str(
                "\nNote that the dependency graph contains a lot of cycles.\n\
                 Several changes might be required to resolve all cycles.\n\
                 Temporarily changing some use flag for all packages might be the better option.\n",
            );
        }
    }
    (stdout, stderr)
}

/// `depgraph._show_unsatisfied_blockers` after the merge list
/// (depgraph.py:10652-10766): the wrapped error, each conflict package with
/// the parents that pulled it in, then (unless --quiet) the blocker docs
/// link.
fn render_unsatisfied_blockers(
    request: &EmergeRequest,
    session: &Session,
    blocked: &crate::depgraph::BlockedSerialization,
    conflict_graph: Option<&crate::slot_conflict::ConflictGraph>,
) -> String {
    use crate::slot_conflict::{ArgumentParent, ConflictParent, PackageInstance};
    let params = session.resolve_params(request);
    let available = session.resolver_available(request);
    let mut out = String::from("\n");
    for line in crate::session_slot_conflict::textwrap(
        "Error: The above package list contains packages which cannot be installed at the \
         same time on the same system.",
        70,
    ) {
        out.push_str(&format!(" * {line}\n"));
    }

    /// A `(parent, atom)` pair of `conflict_pkgs`: a `_parent_atoms` entry,
    /// or `("@selected", atom)` from `_blocked_world_pkgs`, whose parent is
    /// a plain string.
    #[derive(Clone, PartialEq)]
    enum Parent {
        Graph(ConflictParent),
        Selected,
    }
    #[derive(Clone, PartialEq)]
    struct Pair {
        parent: Parent,
        atom: String,
        unevaluated: String,
    }
    let root = crate::pyset::str_hash(&params.eroot);
    // hash(pkg): Package._gen_hash_key (Package.py:276-325).
    let package_hash = |package: &PackageInstance| {
        let metadata = if package.installed {
            session.installed.metadata(&package.cpv)
        } else {
            session.available.metadata(&package.cpv)
        };
        let binary =
            !package.installed && metadata.is_some_and(crate::dbapi::PackageMetadata::is_binary);
        let (type_name, operation, repo) = match (package.installed, binary) {
            (true, _) => ("installed", "nomerge", "installed".to_string()),
            (false, true) => ("binary", "merge", "binary".to_string()),
            (false, false) => (
                "ebuild",
                "merge",
                metadata
                    .and_then(|metadata| metadata.repo.clone())
                    .unwrap_or_default(),
            ),
        };
        crate::pyset::tuple_hash(&[
            crate::pyset::str_hash(type_name),
            root,
            crate::pyset::str_hash(&package.cpv),
            crate::pyset::str_hash(operation),
            crate::pyset::str_hash(&repo),
        ])
    };
    // hash((parent, atom)); DependencyArg.__hash__ is hash((arg, root))
    // (DependencyArg.py:31-32) and a str parent hashes as itself.
    let pair_hash = |pair: &Pair| {
        let parent = match &pair.parent {
            Parent::Graph(ConflictParent::Package(package)) => package_hash(package),
            Parent::Graph(ConflictParent::Argument(argument)) => {
                crate::pyset::tuple_hash(&[crate::pyset::str_hash(&argument.arg()), root])
            }
            Parent::Selected => crate::pyset::str_hash("@selected"),
        };
        crate::pyset::tuple_hash(&[parent, crate::pyset::str_hash(&pair.atom)])
    };
    let slot_atom = |package: &PackageInstance| {
        let metadata = if package.installed {
            session.installed.metadata(&package.cpv)
        } else {
            session.available.metadata(&package.cpv)
        };
        let slot = metadata
            .and_then(|metadata| metadata.slot.clone())
            .unwrap_or_else(|| "0".to_string());
        format!("{}:{slot}", crate::version::split_cpv(&package.cpv).0)
    };

    // conflict_pkgs: a dict in first-insertion order, each value the set of
    // parent atoms.
    let mut conflict_pkgs: Vec<(PackageInstance, Vec<Pair>)> = Vec::new();
    for blocker in &blocked.blockers {
        for package in blocker.blocked.iter().chain(&blocker.parents) {
            // Packages directly in a slot conflict are left to the slot
            // conflict display (bug #385391).
            let is_slot_conflict_pkg = conflict_graph.is_some_and(|graph| {
                graph
                    .conflicts
                    .iter()
                    .any(|conflict| conflict.slot_atom == slot_atom(package))
            });
            if is_slot_conflict_pkg {
                continue;
            }
            let mut pairs: Vec<Pair> = blocked
                .parent_atoms
                .get(package)
                .into_iter()
                .flatten()
                .map(|entry| Pair {
                    parent: Parent::Graph(entry.parent.clone()),
                    atom: entry.atom.to_string(),
                    unevaluated: entry.unevaluated.to_string(),
                })
                .collect();
            if pairs.is_empty()
                && let Some(atom) = package
                    .installed
                    .then(|| blocked.blocked_world.get(&package.cpv))
                    .flatten()
            {
                pairs.push(Pair {
                    parent: Parent::Selected,
                    atom: atom.clone(),
                    unevaluated: atom.clone(),
                });
            }
            if pairs.is_empty() {
                continue;
            }
            let mut set = crate::pyset::PySet::new();
            for pair in pairs {
                set.add(pair_hash(&pair), pair);
            }
            let pairs: Vec<Pair> = set.iter().cloned().collect();
            match conflict_pkgs.iter_mut().find(|(other, _)| other == package) {
                Some((_, existing)) => *existing = pairs,
                None => conflict_pkgs.push((package.clone(), pairs)),
            }
        }
    }
    let in_conflict = |conflict_pkgs: &[(PackageInstance, Vec<Pair>)], parent: &Parent| {
        matches!(parent, Parent::Graph(ConflictParent::Package(package))
            if conflict_pkgs.iter().any(|(other, _)| other == package))
    };
    // Prune the packages only other conflict packages pull in.
    let pruned: Vec<PackageInstance> = conflict_pkgs
        .iter()
        .filter(|(_, pairs)| {
            !pairs
                .iter()
                .any(|pair| !in_conflict(&conflict_pkgs, &pair.parent))
        })
        .map(|(package, _)| package.clone())
        .collect();
    conflict_pkgs.retain(|(package, _)| !pruned.contains(package));

    if !conflict_pkgs.is_empty() {
        out.push('\n');
        let indent = "  ";
        for (package, pairs) in &conflict_pkgs {
            let mut preferred = crate::pyset::PySet::new();
            for pair in pairs {
                if !in_conflict(&conflict_pkgs, &pair.parent) {
                    preferred.add(pair_hash(pair), pair.clone());
                }
            }
            let mut ordered: Vec<Pair> = preferred.iter().cloned().collect();
            if pairs.len() > ordered.len() {
                let rest: Vec<Pair> = pairs
                    .iter()
                    .filter(|pair| !ordered.contains(pair))
                    .cloned()
                    .collect();
                ordered.extend(rest);
            }
            let repr = package_repr(
                session,
                &available,
                &package.cpv,
                package.installed,
                !package.installed,
            );
            out.push_str(&format!("{indent}{repr} pulled in by\n"));
            for pair in &ordered {
                out.push_str(indent);
                out.push_str(indent);
                let (parent, use_display) = match &pair.parent {
                    Parent::Graph(ConflictParent::Argument(ArgumentParent::Atom(arg))) => {
                        out.push_str(arg);
                        out.push('\n');
                        continue;
                    }
                    Parent::Graph(ConflictParent::Argument(argument)) => {
                        (argument.arg(), String::new())
                    }
                    Parent::Graph(ConflictParent::Package(parent)) => {
                        let repr = package_repr(
                            session,
                            &available,
                            &parent.cpv,
                            parent.installed,
                            !parent.installed,
                        );
                        let use_display = if parent.installed {
                            session.installed.metadata(&parent.cpv).map(|metadata| {
                                let built: BTreeSet<String> =
                                    metadata.use_enabled.iter().cloned().collect();
                                pkg_use_display_with(
                                    session,
                                    &params,
                                    &parent.cpv,
                                    metadata,
                                    &built,
                                    request.options.alphabetical,
                                )
                            })
                        } else {
                            session.available.metadata(&parent.cpv).map(|metadata| {
                                pkg_use_display(
                                    session,
                                    &params,
                                    &parent.cpv,
                                    metadata,
                                    request.options.alphabetical,
                                )
                            })
                        };
                        (repr, use_display.unwrap_or_default())
                    }
                    Parent::Selected => ("@selected".to_string(), String::new()),
                };
                if pair.atom != pair.unevaluated {
                    out.push_str(&format!(
                        "{} ({}) required by {parent} {use_display}",
                        pair.unevaluated, pair.atom
                    ));
                } else {
                    out.push_str(&format!("{} required by {parent} {use_display}", pair.atom));
                }
                out.push('\n');
            }
            out.push('\n');
        }
    }
    if !request.options.quiet.is_yes() {
        out.push_str(
            "\nFor more information about Blocked Packages, please refer to the following\n\
             section of the Gentoo Linux x86 Handbook (architecture is irrelevant):\n\n\
             https://wiki.gentoo.org/wiki/Handbook:X86/Working/Portage#Blocked_packages\n\n",
        );
    }
    out
}

/// `_get_dep_chain`'s package node: `cpv::repo`, followed by the USE flags
/// whose conditionals decide whether the parent pulls in `atom`
/// (`extract_affecting_use`, without masked or forced flags), each as
/// `flag` or `-flag` by the parent's USE.
///
/// `extract_affecting_use` keeps only the tokens equal to `atom` as
/// strings (`if token == atom`), so `atom` must be the form Portage passes:
/// the evaluated dependency atom for the start node of `_show_unsatisfied_dep`'s
/// chain (its `target_atom`), and `patom.unevaluated_atom` for every other
/// parent and for the autounmask comments.
fn dep_chain_package_name(
    resolver: &Resolver,
    available: &PackageDb,
    params: &ResolveParams,
    cpv: &str,
    atom: &str,
    installed: bool,
) -> String {
    // An `[installed]` node is the installed Package, and a parent traversed
    // as an installed package with no ebuild of its version left is named
    // from its installed entry too: its repository and built USE. Its
    // `node._metadata` dependency strings, which `_get_dep_chain` reads
    // (depgraph.py:6296-6301, :6390-6401), are the FakeVartree's: with
    // dynamic deps those of the repository ebuild (FakeVartree
    // _apply_dynamic_deps), i.e. `Resolver::installed_dependency_metadata`.
    let from_vdb = || {
        resolver
            .installed_dependency_metadata(cpv)
            .map(|metadata| (std::borrow::Cow::Owned(metadata), true))
    };
    // A binary package is built: `node._metadata` holds the deps its build
    // reduced and `_pkg_use_enabled` its built USE.
    let found = if installed {
        from_vdb()
    } else {
        available
            .metadata(cpv)
            .map(|metadata| (std::borrow::Cow::Borrowed(metadata), metadata.is_binary()))
            .or_else(from_vdb)
    };
    let Some((metadata, built)) = found else {
        return cpv.to_string();
    };
    let mut name = format!("{cpv}::{}", metadata.repo.as_deref().unwrap_or_default());
    let mut flags = BTreeSet::new();
    for key in PACKAGE_DEPENDENCY_KEYS {
        if let Some(value) = metadata.raw(key) {
            flags.extend(
                crate::dep::extract_affecting_use(value, atom, metadata.eapi.as_deref())
                    .unwrap_or_default(),
            );
        }
    }
    let forced = params.forced_flags_for(cpv, &metadata);
    flags.retain(|flag| !forced.contains(flag));
    if flags.is_empty() {
        return name;
    }
    let enabled: BTreeSet<String> = if built {
        metadata.use_enabled.iter().cloned().collect()
    } else {
        params.effective_use_for(cpv, &metadata)
    };
    let usedep: Vec<String> = flags
        .into_iter()
        .map(|flag| {
            if enabled.contains(&flag) {
                flag
            } else {
                format!("-{flag}")
            }
        })
        .collect();
    name.push_str(&format!("[{}]", usedep.join(",")));
    name
}

/// The note `_display_autounmask` writes when `_autounmask_backtrack_disabled`
/// is set (`_emerge/depgraph.py:11249-11258`).
const AUTOUNMASK_BACKTRACK_DISABLED_NOTE: &str = "\n * In order to avoid wasting time, backtracking has terminated early\n \
     * due to the above autounmask change(s). The --autounmask-backtrack=y\n \
     * option can be used to force further backtracking, but there is no\n \
     * guarantee that it will produce a solution.\n";

/// Whether `depgraph.need_config_change` sets `_autounmask_backtrack_disabled`
/// for a run that recorded autounmask changes and ended on a slot conflict:
/// the slot conflict branch (`_emerge/depgraph.py:11849-11863`) returns True
/// first when the handler suggests changes (no note), unless
/// `_accept_blocker_conflicts()`; then the autounmask branch (:11865-11883)
/// needs `_allow_backtracking`, `--autounmask-backtrack != y` and, under
/// `--autounmask-continue`, `--autounmask-backtrack=n`.
fn autounmask_backtrack_disabled_by_slot_conflict(
    request: &EmergeRequest,
    session: &Session,
    graph: &crate::slot_conflict::ConflictGraph,
) -> bool {
    if !accept_blocker_conflicts(request, graph)
        && !crate::session_slot_conflict::conflict_report(session, request, graph)
            .changes
            .is_empty()
    {
        return false;
    }
    autounmask_branch_disables_backtracking(request, graph.allow_backtracking)
}

/// The autounmask branch of `depgraph.need_config_change`
/// (`_emerge/depgraph.py:11865-11883`) for a run with autounmask changes in
/// its graph: it needs `_allow_backtracking` (`max_retries > 0`, so not
/// under --backtrack=0 or --nodeps, nor on the get_best_run rerun when
/// `allow_backtracking` is false) and `--autounmask-backtrack != y`, and
/// returns False without the note under --autounmask-continue unless
/// `--autounmask-backtrack=n`.
fn autounmask_branch_disables_backtracking(
    request: &EmergeRequest,
    allow_backtracking: bool,
) -> bool {
    let options = &request.options;
    let allow_backtracking = allow_backtracking && options.backtrack != Some(0) && !options.nodeps;
    if !allow_backtracking || options.autounmask_backtrack.is_yes() {
        return false;
    }
    !(options.autounmask_continue.is_yes() && options.autounmask_backtrack != crate::cli::YesNo::No)
}

/// `depgraph._display_autounmask` for USE changes, then the rest of
/// `display_problems`: the merge list when the graph is complete, otherwise
/// the failure that stopped it (with backtracking cut short by the change).
fn render_use_change_streams(
    request: &EmergeRequest,
    resolved: &SessionResolveOutcome,
    session: &Session,
    params: &ResolveParams,
    changes: &[NeededUseChange],
    stats: ResolutionStats,
    circular_shown: Option<&str>,
) -> (String, String) {
    // display_problems runs _show_unsatisfied_blockers (depgraph.py:
    // 11277-11281) before _display_autounmask (:11296), also after the slot
    // collision notice of a run whose _serialize_tasks raised on the
    // blockers before the slot conflict (:10434-10451).
    let blocked = match (&resolved.outcome.error, &resolved.blocked) {
        (Some(ResolveFailure::Blocked { .. } | ResolveFailure::SlotConflict), Some(blocked)) => {
            Some(blocked)
        }
        _ => None,
    };
    // `circular_shown`: what `_show_circular_deps` (:11269-11270) displayed
    // on stdout; the caller writes its stderr first.
    let mut problems = String::new();
    if let Some(blocked) = blocked {
        problems.push_str(&render_unsatisfied_blockers(
            request,
            session,
            blocked,
            resolved.conflict_graph.as_ref(),
        ));
    }
    let arguments = AtomArguments::new(session, request);
    // `_display_autounmask` (:11296): the keyword and package.mask
    // sections, the USE section, then the license section (:11118-11132).
    let autounmask = session.display_autounmask_messages(
        request,
        &autounmask_messages(request, session, params, resolved, changes),
        false,
    );
    problems.push_str(&autounmask.stderr);
    // What chk_updated_cfg_files printed after a write goes after the
    // merge list display on stdout.
    let finish = |(stdout, problems): (String, String)| (stdout + &autounmask.stdout, problems);

    let streams = match &resolved.outcome.error {
        // _resolve failed on the autounmask changes alone (the USE changes,
        // or the keyword/mask/license ones beside them, :5806-5819): the
        // graph is complete, and _display_autounmask's _show_merge_list
        // (:10842, :10882, :10930, :10971) displays its merge list.
        Some(ResolveFailure::AutounmaskUseRequired | ResolveFailure::AutounmaskRequired) | None => {
            let mut outcome = resolved.outcome.clone();
            outcome.error = None;
            let (stdout, missing) = render_plan_streams(
                request,
                &outcome,
                session,
                &resolved.argument_problems,
                Some(&resolved.plan),
                stats,
                None,
                Some(params),
                Some(&resolved.display_graph),
            );
            // `_success_without_autounmask` stops backtracking without the
            // note (:11843-11847), but a run whose `_pkg_use_enabled` set
            // `_need_restart` (:7823-7824) did not succeed, so the autounmask
            // branch sets `_autounmask_backtrack_disabled` (:11865-11883),
            // which prints the note (:11249-11258).
            if resolved.use_change_restart && autounmask_branch_disables_backtracking(request, true)
            {
                problems.push_str(AUTOUNMASK_BACKTRACK_DISABLED_NOTE);
            }
            problems.push_str(&missing);
            render_masked_installed(&mut problems, session, &resolved.masked_installed);
            render_unsatisfied_set_members(
                &mut problems,
                request,
                session,
                params,
                &resolved.unsatisfied_set_members,
            );
            (stdout, problems)
        }
        Some(ResolveFailure::SlotConflict) => {
            // _resolve still serialized the run (`self.altlist()`,
            // depgraph.py:5695-5698) before returning False on the slot
            // conflict (:5700-5705), and display_problems'
            // _show_slot_collision_notice (:11274-11276) shows that list first
            // (_show_merge_list, :1738); the caller writes the conflict itself
            // ahead of these _display_autounmask (:11296) lines.
            let (stdout, missing) = match blocked {
                // The list cached with the unsolvable blockers appended
                // (:10425, :10437-10445).
                Some(blocked) => {
                    let mut missing = String::new();
                    render_argument_problems(&mut missing, request, &resolved.argument_problems);
                    let stdout = render_blocked_merge_list(
                        request,
                        session,
                        blocked,
                        &resolved.outcome,
                        stats,
                        params,
                    );
                    (stdout, missing)
                }
                None => render_plan_streams(
                    request,
                    &resolved.outcome,
                    session,
                    &resolved.argument_problems,
                    Some(&resolved.plan),
                    stats,
                    None,
                    Some(params),
                    Some(&resolved.display_graph),
                ),
            };
            // need_config_change (:11849-11863) returns True without the
            // note when the slot conflict handler suggests changes; otherwise
            // its autounmask branch (:11865-11883) sets
            // _autounmask_backtrack_disabled, which prints the note
            // (:11249-11258).
            if let Some(graph) = &resolved.conflict_graph
                && autounmask_backtrack_disabled_by_slot_conflict(request, session, graph)
            {
                problems.push_str(AUTOUNMASK_BACKTRACK_DISABLED_NOTE);
            }
            problems.push_str(&missing);
            (stdout, problems)
        }
        Some(err) => {
            // `_autounmask_backtrack_disabled`: the failed run would have
            // backtracked on the missing dependency of a selected package.
            // A run failed on unsolvable blockers would backtrack too
            // (_serialize_tasks raises _unknown_internal_error, depgraph.py:
            // 10434-10445), so need_config_change sets the flag for it
            // (:11865-11883).
            // So would a run `_serialize_tasks` stopped on a cycle (it raises
            // _unknown_internal_error, :10319-10324).
            let would_backtrack = blocked.is_some()
                || circular_shown.is_some()
                || resolved
                    .unsatisfied_chain
                    .as_ref()
                    .is_some_and(|chain| !chain.packages.is_empty());
            if would_backtrack
                && request.options.backtrack != Some(0)
                && !request.options.autounmask_backtrack.is_yes()
            {
                problems.push_str(AUTOUNMASK_BACKTRACK_DISABLED_NOTE);
            }
            match err {
                ResolveFailure::Unsatisfied(target) => {
                    // display_problems: _display_autounmask (depgraph.py:11296),
                    // then `_missing_args` (:11306-11346), then
                    // `_unsatisfied_deps_for_display` (:11435-11436).
                    render_argument_problems(&mut problems, request, &resolved.argument_problems);
                    render_unsatisfied_target(
                        &mut problems,
                        request,
                        session,
                        params,
                        &arguments,
                        target,
                        resolved.unsatisfied_chain.as_ref(),
                    );
                    return finish((resolution_preamble(request, stats), problems));
                }
                ResolveFailure::RequiredUseUnsatisfied { cpv, .. } => {
                    render_required_use_unsatisfied(
                        &mut problems,
                        request,
                        session,
                        params,
                        cpv,
                        resolved.unsatisfied_chain.as_ref(),
                        &resolved.argument_problems,
                    );
                    return finish((resolution_preamble(request, stats), problems));
                }
                ResolveFailure::Blocked { .. } if blocked.is_some() => {}
                ResolveFailure::CircularDependency(_) if circular_shown.is_some() => {}
                _ => problems.push_str(&format!("!!! Dependency resolution failed: {err}\n")),
            }
            render_argument_problems(&mut problems, request, &resolved.argument_problems);
            let stdout = match (blocked, circular_shown) {
                (Some(blocked), _) => render_blocked_merge_list(
                    request,
                    session,
                    blocked,
                    &resolved.outcome,
                    stats,
                    params,
                ),
                (None, Some(shown)) => resolution_preamble(request, stats) + shown,
                (None, None) => resolution_preamble(request, stats),
            };
            (stdout, problems)
        }
    };
    finish(streams)
}

/// The package.use line `_display_autounmask` suggests (depgraph.py:
/// 10940-10964), with `check_if_latest(pkg, check_visibility=True)`.
fn use_change_line(session: &Session, resolver: &Resolver<'_>, change: &NeededUseChange) -> String {
    let adjustments: Vec<String> = change
        .changes
        .iter()
        .map(|(flag, enabled)| {
            if *enabled {
                flag.clone()
            } else {
                format!("-{flag}")
            }
        })
        .collect();
    let atom = latest_atom(session, resolver, &change.package.cpv, true);
    format!("{atom} {}\n", adjustments.join(" "))
}

/// `_display_autounmask`'s `check_if_latest(pkg, check_visibility)`
/// (depgraph.py:10805-10834) as the atom its lines start with: `>=cpv` when
/// no version of the cp is newer, `>=cpv:slot` when none is newer in its
/// slot, else `=cpv`. check_if_latest walks every db of the depgraph's
/// `_filtered_trees` ("dbs": the ebuilds and the installed packages); with
/// `check_visibility` it keeps only the packages `_pkg_visibility_check`
/// accepts (an installed package is visible whatever its keywords).
fn latest_atom(
    session: &Session,
    resolver: &Resolver<'_>,
    cpv: &str,
    check_visibility: bool,
) -> String {
    let slot_of = |metadata: Option<&crate::dbapi::PackageMetadata>| {
        metadata
            .and_then(|metadata| metadata.slot.as_deref())
            .map_or("0", |slot| slot.split('/').next().unwrap_or(slot))
            .to_string()
    };
    let cp = crate::version::split_cpv(cpv).0;
    let mut newer_slots: Vec<String> = Vec::new();
    if let Ok(atom) = Atom::parse_with_options(&cp, SESSION_DEPENDENCY_ATOM_OPTIONS) {
        let (ebuilds, installed) = if check_visibility {
            (
                resolver.visible_matches(&atom),
                resolver.installed_visible_matches(&atom),
            )
        } else {
            (
                session.available.match_atom(&atom),
                session.installed.match_atom(&atom),
            )
        };
        let ebuilds = ebuilds
            .into_iter()
            .map(|other| (slot_of(session.available.metadata(&other)), other));
        let installed = installed
            .into_iter()
            .map(|other| (slot_of(session.installed.metadata(&other)), other));
        newer_slots.extend(
            ebuilds
                .chain(installed)
                .filter(|(_, other)| crate::version::cpv_cmp(other, cpv).is_gt())
                .map(|(slot, _)| slot),
        );
    }
    let slot = slot_of(session.available.metadata(cpv));
    if newer_slots.is_empty() {
        format!(">={cpv}")
    } else if newer_slots.iter().all(|other| *other != slot) {
        format!(">={cpv}:{slot}")
    } else {
        format!("={cpv}")
    }
}

/// `depgraph._get_dep_chain_as_comment` (depgraph.py:6472-6484) for a
/// chain the resolver recorded: `# required by <node>` per node, an
/// argument as `required by <atom> (argument)`; `# ` alone for an empty
/// chain. `_get_dep_chain(pkg)` names every node a parent, through
/// `patom.unevaluated_atom`; an AtomArg node is `str(node)`, its argument as
/// typed.
fn dep_chain_comment(
    resolver: &Resolver<'_>,
    available: &PackageDb,
    params: &ResolveParams,
    arguments: &AtomArguments<'_>,
    chain: Option<&crate::depgraph::MissingChain>,
) -> String {
    let mut comment = Vec::new();
    if let Some(chain) = chain {
        for parent in &chain.parents {
            comment.push(format!(
                "required by {}",
                dep_chain_package_name(
                    resolver,
                    available,
                    params,
                    &parent.cpv,
                    &parent.unevaluated,
                    false
                )
            ));
        }
        if let Some(target) = &chain.target {
            let argument = arguments
                .get(target)
                .map_or_else(|| target.clone(), str::to_string);
            comment.push(format!("required by {argument} (argument)"));
        }
    }
    format!("# {}\n", comment.join("\n# "))
}

/// `depgraph._display_autounmask`'s message lists (depgraph.py:
/// 10839-10990) for the changes `resolved` records, each only for a package
/// in the graph (`if pkg in self._dynamic_config.digraph`, :10843, :10883,
/// :10931, :10972), with the dep chain the run recorded for it
/// (`_get_dep_chain_as_comment`). `changes` are the run's USE changes,
/// `params` the resolve params with them applied. The display, the --ask
/// question and the writes are `Session::display_autounmask_messages`.
fn autounmask_messages(
    request: &EmergeRequest,
    session: &Session,
    params: &ResolveParams,
    resolved: &SessionResolveOutcome,
    changes: &[NeededUseChange],
) -> AutounmaskMessages {
    let available = session.resolver_available(request);
    let installed = session.resolver_installed(request);
    let resolver = Resolver::new(&available, &installed, params.clone());
    let arguments = AtomArguments::new(session, request);
    let outcome = &resolved.outcome;
    let unrestricted = request.options.autounmask_unrestricted_atoms.is_yes();
    let in_graph = |cpv: &String| outcome.mergelist.contains(cpv);
    let comment = |cpv: &String| {
        dep_chain_comment(
            &resolver,
            &available,
            params,
            &arguments,
            resolved.unmask_change_chains.get(cpv),
        )
    };
    // `if autounmask_unrestricted_atoms:` the check_if_latest(pkg) atom
    // (:10864-10876, :10913-10921), else `={pkg.cpv}` (:10878, :10923).
    let atom = |cpv: &String| {
        if unrestricted {
            latest_atom(session, &resolver, cpv, false)
        } else {
            format!("={cpv}")
        }
    };
    let mut messages = AutounmaskMessages::default();
    // :10839-10878.
    for cpv in outcome.unstable_keywords.iter().filter(|cpv| in_graph(cpv)) {
        let Some(keyword) = resolver.unstable_keyword_hint(cpv) else {
            continue;
        };
        messages.masked_by_missing_keywords |= keyword == "**";
        messages.keywords.push_str(&comment(cpv));
        messages
            .keywords
            .push_str(&format!("{} {keyword}\n", atom(cpv)));
    }
    // :10880-10923: the `getmaskingreason` location and comment lines.
    for cpv in outcome.p_mask_changes.iter().filter(|cpv| in_graph(cpv)) {
        let Some(mask_atom) = resolver.package_mask_atom(cpv) else {
            continue;
        };
        messages.p_mask.push_str(&comment(cpv));
        let repo = available
            .metadata(cpv)
            .and_then(|metadata| metadata.repo.clone())
            .unwrap_or_default();
        if let Some((reason, location)) = package_mask_comment(session, &mask_atom, &repo) {
            messages.p_mask.push_str(&format!("# {location}:\n"));
            for line in reason.lines().filter(|line| !line.is_empty()) {
                messages.p_mask.push_str(&format!("{line}\n"));
            }
        }
        messages.p_mask.push_str(&format!("{}\n", atom(cpv)));
    }
    // :10925-10964.
    for change in changes {
        // _display_autounmask reads the chain from the graph it displays
        // (`_get_dep_chain_as_comment(pkg, unsatisfied_dependency=True)`,
        // depgraph.py:10950-10952), not from the run that recorded the
        // change; the recorded one stands in when the walk met a SetArg.
        let chain = resolved
            .use_change_chains
            .get(&change.package.cpv)
            .unwrap_or(&change.chain);
        messages.use_changes.push_str(&dep_chain_comment(
            &resolver,
            &available,
            params,
            &arguments,
            Some(chain),
        ));
        messages
            .use_changes
            .push_str(&use_change_line(session, &resolver, change));
    }
    // :10966-10990: `check_if_latest(pkg)`, the licenses sorted.
    for change in outcome
        .license_changes
        .iter()
        .filter(|change| in_graph(&change.cpv))
    {
        messages.license.push_str(&comment(&change.cpv));
        let licenses: Vec<&str> = change.licenses.iter().map(String::as_str).collect();
        messages.license.push_str(&format!(
            "{} {}\n",
            latest_atom(session, &resolver, &change.cpv, false),
            licenses.join(" ")
        ));
    }
    messages
}

/// `resolver/output.py` `PackageCounters`, printed after the merge list at
/// verbosity 3.
#[derive(Debug, Default)]
struct PackageCounters {
    upgrades: usize,
    downgrades: usize,
    new: usize,
    newslot: usize,
    reinst: usize,
    uninst: usize,
    interactive: usize,
    blocks: usize,
    blocks_satisfied: usize,
    restrict_fetch: usize,
    restrict_fetch_satisfied: usize,
    binary: usize,
    totalsize: u64,
}

impl PackageCounters {
    /// Adds the package counts of one entry.
    fn add(&mut self, other: &Self) {
        self.upgrades += other.upgrades;
        self.downgrades += other.downgrades;
        self.new += other.new;
        self.newslot += other.newslot;
        self.reinst += other.reinst;
        self.interactive += other.interactive;
        self.restrict_fetch += other.restrict_fetch;
        self.restrict_fetch_satisfied += other.restrict_fetch_satisfied;
        self.binary += other.binary;
    }
}

/// Where `Display.__call__` shows an entry: `depgraph._tree_display`'s
/// (node, depth, ordered) tuple, plus whether a package node is an
/// installed (nomerge) package.
#[derive(Debug, Clone, Copy)]
struct TreePosition {
    depth: usize,
    ordered: bool,
    installed: bool,
}

impl TreePosition {
    /// Every entry outside --tree: `(x, 0, True)`.
    const FLAT: Self = Self {
        depth: 0,
        ordered: true,
        installed: false,
    };
}

impl std::fmt::Display for PackageCounters {
    /// `PackageCounters.__str__`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let counted = |count: usize, word: &str| {
            if count > 1 {
                format!("{count} {word}s")
            } else {
                format!("{count} {word}")
            }
        };
        let total = self.upgrades + self.downgrades + self.newslot + self.new + self.reinst;
        let mut out = format!("Total: {total} package");
        if total != 1 {
            out.push('s');
        }
        if total != 0 {
            out.push_str(" (");
        }
        let mut details = Vec::new();
        if self.upgrades > 0 {
            details.push(counted(self.upgrades, "upgrade"));
        }
        if self.downgrades > 0 {
            details.push(counted(self.downgrades, "downgrade"));
        }
        if self.new > 0 {
            details.push(format!("{} new", self.new));
        }
        if self.newslot > 0 {
            details.push(counted(self.newslot, "in new slot"));
        }
        if self.reinst > 0 {
            details.push(counted(self.reinst, "reinstall"));
        }
        if self.binary > 0 {
            details.push(if self.binary > 1 {
                format!("{} binaries", self.binary)
            } else {
                "1 binary".to_string()
            });
        }
        if self.uninst > 0 {
            details.push(counted(self.uninst, "uninstall"));
        }
        if self.interactive > 0 {
            details.push(format!("{} interactive", self.interactive));
        }
        out.push_str(&details.join(", "));
        if total != 0 {
            out.push(')');
        }
        out.push_str(&format!(
            ", Size of downloads: {}",
            crate::search::localized_size(self.totalsize)
        ));
        if self.restrict_fetch > 0 {
            out.push_str(&format!(
                "\nFetch Restriction: {}",
                counted(self.restrict_fetch, "package")
            ));
            if self.restrict_fetch_satisfied < self.restrict_fetch {
                out.push_str(&format!(
                    " ({} unsatisfied)",
                    self.restrict_fetch - self.restrict_fetch_satisfied
                ));
            }
        }
        if self.blocks > 0 {
            out.push_str(&format!("\nConflict: {}", counted(self.blocks, "block")));
            if self.blocks_satisfied < self.blocks {
                out.push_str(&format!(
                    " ({} unsatisfied)",
                    self.blocks - self.blocks_satisfied
                ));
            } else {
                out.push_str(" (all satisfied)");
            }
        }
        f.write_str(&out)
    }
}

/// A package's (SLOT, sub-slot) as `Package` reads them: SLOT defaults to
/// 0 and the sub-slot to the SLOT.
fn display_slot(metadata: Option<&crate::dbapi::PackageMetadata>) -> (String, String) {
    let raw = metadata
        .and_then(|metadata| metadata.slot.as_deref())
        .unwrap_or("0");
    let (slot, embedded_sub) = match raw.split_once('/') {
        Some((slot, sub)) => (slot.to_string(), Some(sub.to_string())),
        None => (raw.to_string(), None),
    };
    let sub_slot = metadata
        .and_then(|metadata| metadata.sub_slot.clone())
        .or(embedded_sub)
        .unwrap_or_else(|| slot.clone());
    (slot, sub_slot)
}

/// A node of `depgraph._tree_display`'s graph: a package (merged, or a
/// nomerge parent), an uninstall task, or a blocker.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TreeNode {
    Package(String),
    Uninstall(String),
    Blocker(String),
}

/// The packages whose dependencies hold `blocker`
/// (`_blocker_parents.parent_nodes(blocker)`), in plan order.
fn tree_blocker_parents(plan: &[ResolverPlanItem], blocker: &str) -> Vec<String> {
    let mut parents: Vec<String> = Vec::new();
    for item in plan {
        let (ResolverPlanItem::Uninstall {
            blocker: other,
            blocker_parent,
            ..
        }
        | ResolverPlanItem::SolvedBlocker {
            blocker: other,
            blocker_parent,
            ..
        }) = item
        else {
            continue;
        };
        if other == blocker && !parents.contains(blocker_parent) {
            parents.push(blocker_parent.clone());
        }
    }
    parents
}

/// `depgraph._tree_display`'s copy of the digraph (`mygraph`), as parent
/// lists in `parent_nodes` order.
struct TreeGraph {
    parents: HashMap<TreeNode, Vec<TreeNode>>,
    children: HashMap<TreeNode, Vec<TreeNode>>,
    nodes: Vec<TreeNode>,
    set_nodes: BTreeSet<String>,
}

impl TreeGraph {
    /// `mygraph = self._dynamic_config.digraph.copy()`, then for each
    /// uninstall task with blocker parents in `_blocker_uninstalls`:
    /// `mygraph.remove(inst_pkg)` (the installed package it removes),
    /// `mygraph.remove(uninstall)`, and "Expand Package -> Uninstall edges
    /// into Package -> Blocker -> Uninstall edges": `mygraph.add(uninstall,
    /// blocker)` for each blocker it solves and `mygraph.add(blocker,
    /// parent)` for each `_blocker_parents.parent_nodes(blocker)` other
    /// than inst_pkg.
    ///
    /// `inst_pkg_blockers` (`_blocker_parents.child_nodes(inst_pkg)`, the
    /// uninstalled package's own blockers) add nothing here: they are not
    /// in the plan, which holds only the blockers an uninstall solves.
    ///
    /// "display Blocker -> Upgrade edges" (output_helpers.py:389-398) runs
    /// for every task: `executed_uninstalls` collects the mylist nodes whose
    /// `operation == "unmerge"`, and a Package's operation is "merge",
    /// "nomerge" or "uninstall" (Package.py:177-181, 287-291), so the set is
    /// empty. `upgrade_node` is the first `package_tracker.match(root,
    /// uninstall.slot_atom)`: for a package a merge replaces, that merge
    /// (`graph.upgrade_blockers`); otherwise the installed package itself
    /// (installed non-replaced packages match too), a child of the blocker
    /// that is not in mylist and is never walked to, so it changes nothing
    /// shown.
    fn new(plan: &[ResolverPlanItem], graph: &crate::depgraph::DisplayGraph) -> Self {
        let uninstalled: BTreeSet<&String> = plan
            .iter()
            .filter_map(|item| match item {
                ResolverPlanItem::Uninstall { cpv, .. } => Some(cpv),
                ResolverPlanItem::Merge(_) | ResolverPlanItem::SolvedBlocker { .. } => None,
            })
            .collect();
        let mut parents: HashMap<TreeNode, Vec<TreeNode>> = HashMap::new();
        let mut order: Vec<TreeNode> = Vec::new();
        for (child, owners) in &graph.parents {
            if uninstalled.contains(child) {
                continue;
            }
            let node = TreeNode::Package(child.clone());
            order.push(node.clone());
            parents.insert(
                node,
                owners
                    .iter()
                    .filter(|owner| !uninstalled.contains(owner))
                    .map(|owner| TreeNode::Package(owner.clone()))
                    .collect(),
            );
        }
        let add = |parents: &mut HashMap<TreeNode, Vec<TreeNode>>,
                   order: &mut Vec<TreeNode>,
                   node: TreeNode,
                   parent: TreeNode| {
            let list = parents.entry(node.clone()).or_insert_with(|| {
                order.push(node);
                Vec::new()
            });
            if !list.contains(&parent) {
                list.push(parent);
            }
        };
        for item in plan {
            if let ResolverPlanItem::Uninstall { cpv, blocker, .. } = item {
                let uninstall = TreeNode::Uninstall(cpv.clone());
                let blocker_node = TreeNode::Blocker(blocker.clone());
                add(&mut parents, &mut order, uninstall, blocker_node.clone());
                for parent in tree_blocker_parents(plan, blocker) {
                    if parent != *cpv {
                        add(
                            &mut parents,
                            &mut order,
                            blocker_node.clone(),
                            TreeNode::Package(parent),
                        );
                    }
                }
            }
        }
        // A blocker whose uninstall task the merge in its slot replaced: the
        // task did not run, so "display Blocker -> Upgrade edges" hangs that
        // merge under the blocker (output_helpers.py:389-398), which hangs
        // under its parents like any task's blocker (:381-388).
        let solved: Vec<(String, String, String)> = plan
            .iter()
            .filter_map(|item| match item {
                ResolverPlanItem::SolvedBlocker {
                    blocker,
                    uninstalled,
                    replacement,
                    ..
                } => Some((blocker.clone(), uninstalled.clone(), replacement.clone())),
                _ => None,
            })
            .collect();
        for (blocker, uninstalled, _) in &solved {
            let blocker_node = TreeNode::Blocker(blocker.clone());
            for parent in tree_blocker_parents(plan, blocker) {
                if parent != *uninstalled {
                    add(
                        &mut parents,
                        &mut order,
                        blocker_node.clone(),
                        TreeNode::Package(parent),
                    );
                }
            }
        }
        let upgrade_blockers: Vec<&(String, String, String)> =
            graph.upgrade_blockers.iter().chain(&solved).collect();
        for &(blocker, uninstalled, upgrade) in &upgrade_blockers {
            let blocker = TreeNode::Blocker(blocker.clone());
            parents.entry(blocker.clone()).or_insert_with(|| {
                order.push(blocker.clone());
                Vec::new()
            });
            add(
                &mut parents,
                &mut order,
                TreeNode::Uninstall(uninstalled.clone()),
                blocker.clone(),
            );
            add(
                &mut parents,
                &mut order,
                TreeNode::Package(upgrade.clone()),
                blocker,
            );
        }
        // child_nodes order: the package edges in the order they joined the
        // digraph, then the Package -> Blocker -> Uninstall edges added
        // above.
        let mut children: HashMap<TreeNode, Vec<TreeNode>> = HashMap::new();
        for (owner, owned) in &graph.children {
            if uninstalled.contains(owner) {
                continue;
            }
            children.insert(
                TreeNode::Package(owner.clone()),
                owned
                    .iter()
                    .filter(|child| !uninstalled.contains(child))
                    .map(|child| TreeNode::Package(child.clone()))
                    .collect(),
            );
        }
        for node in order
            .iter()
            .filter(|node| !matches!(node, TreeNode::Package(_)))
        {
            for parent in parents.get(node).into_iter().flatten() {
                children
                    .entry(parent.clone())
                    .or_default()
                    .push(node.clone());
            }
        }
        for (blocker, _, upgrade) in upgrade_blockers {
            let list = children
                .entry(TreeNode::Blocker(blocker.clone()))
                .or_default();
            let upgrade = TreeNode::Package(upgrade.clone());
            if !list.contains(&upgrade) {
                list.push(upgrade);
            }
        }
        // The node order: the digraph's packages, then the blockers and
        // uninstall tasks `mygraph.add` appended.
        let nodes = graph
            .nodes
            .iter()
            .filter(|cpv| !uninstalled.contains(cpv))
            .map(|cpv| TreeNode::Package(cpv.clone()))
            .chain(
                order
                    .iter()
                    .filter(|node| !matches!(node, TreeNode::Package(_)))
                    .cloned(),
            )
            .collect();
        Self {
            parents,
            children,
            nodes,
            set_nodes: graph.set_nodes.clone(),
        }
    }

    /// `digraph.root_nodes()`: the nodes without parents, in node order.
    fn root_nodes(&self) -> Vec<TreeNode> {
        self.nodes
            .iter()
            .filter(|node| self.parents.get(*node).is_none_or(Vec::is_empty))
            .cloned()
            .collect()
    }

    fn is_child(&self, node: &TreeNode, parent: &TreeNode) -> bool {
        self.children
            .get(parent)
            .is_some_and(|children| children.contains(node))
    }
}

/// `depgraph._tree_display` then `_prune_tree_display`: the merge list
/// reversed ("in reverse order"), each entry placed under the previous
/// entry it is a child of, or else shown under a chain of parents
/// (`add_parents`, which shows them unordered), then the unordered and
/// trailing entries that lead to no merge pruned.
fn tree_display(
    plan: &[ResolverPlanItem],
    graph: &crate::depgraph::DisplayGraph,
    unordered: bool,
) -> Vec<(TreeNode, usize, bool)> {
    let mygraph = TreeGraph::new(plan, graph);
    // output_helpers.py:400-403: `conf.unordered_display` (--unordered-display)
    // walks the graph from its roots instead of the merge list.
    if unordered {
        return prune_tree_display(unordered_tree_display(&mygraph), &graph.installed);
    }
    let mut mylist: Vec<TreeNode> = Vec::new();
    for item in plan {
        match item {
            ResolverPlanItem::Merge(item) => mylist.push(TreeNode::Package(item.cpv.clone())),
            ResolverPlanItem::Uninstall { cpv, blocker, .. } => {
                mylist.push(TreeNode::Uninstall(cpv.clone()));
                mylist.push(TreeNode::Blocker(blocker.clone()));
            }
            ResolverPlanItem::SolvedBlocker { blocker, .. } => {
                mylist.push(TreeNode::Blocker(blocker.clone()));
            }
        }
    }
    mylist.reverse();

    struct Walk<'g> {
        graph: &'g TreeGraph,
        shown_edges: HashSet<(TreeNode, TreeNode)>,
        traversed_nodes: HashSet<TreeNode>,
        tree_nodes: Vec<TreeNode>,
        display_list: Vec<(TreeNode, usize, bool)>,
    }

    impl Walk<'_> {
        /// `add_parents`: "Do not traverse to parents if this node is an
        /// an argument or a direct member of a set that has been specified
        /// as an argument"; otherwise pick the first parent not yet
        /// traversed that is not also a child ("First, try to avoid a
        /// direct cycle"), else the first one not traversed ("A direct
        /// cycle is unavoidable"), skipping shown edges, and show it first.
        fn add_parents(&mut self, current: &TreeNode, ordered: bool) {
            let is_set_node =
                matches!(current, TreeNode::Package(cpv) if self.graph.set_nodes.contains(cpv));
            let parent_nodes: Vec<TreeNode> = if is_set_node {
                Vec::new()
            } else {
                self.graph.parents.get(current).cloned().unwrap_or_default()
            };
            let pick = |walk: &Self, avoid_children: bool| {
                parent_nodes
                    .iter()
                    .find(|node| {
                        !walk.traversed_nodes.contains(*node)
                            && !(avoid_children && walk.graph.is_child(node, current))
                            && !walk
                                .shown_edges
                                .contains(&(current.clone(), (*node).clone()))
                    })
                    .cloned()
            };
            let selected = pick(self, true).or_else(|| pick(self, false));
            if let Some(parent) = selected {
                self.shown_edges.insert((current.clone(), parent.clone()));
                self.traversed_nodes.insert(parent.clone());
                self.add_parents(&parent, false);
            }
            self.display_list
                .push((current.clone(), self.tree_nodes.len(), ordered));
            self.tree_nodes.push(current.clone());
        }
    }

    let mut walk = Walk {
        graph: &mygraph,
        shown_edges: HashSet::new(),
        traversed_nodes: HashSet::new(),
        tree_nodes: Vec::new(),
        display_list: Vec::new(),
    };
    for node in mylist {
        let mut depth = walk.tree_nodes.len();
        while depth > 0 && !mygraph.is_child(&node, &walk.tree_nodes[depth - 1]) {
            depth -= 1;
        }
        if depth > 0 {
            walk.tree_nodes.truncate(depth);
            walk.tree_nodes.push(node.clone());
            walk.display_list.push((node.clone(), depth, true));
            let parent = walk.tree_nodes[depth - 1].clone();
            walk.shown_edges.insert((node, parent));
        } else {
            walk.traversed_nodes = HashSet::from([node.clone()]);
            walk.tree_nodes = Vec::new();
            walk.add_parents(&node, true);
        }
    }
    prune_tree_display(walk.display_list, &graph.installed)
}

/// `_unordered_tree_display` (output_helpers.py:410-431): each node once,
/// depth-first from every root node through `child_nodes`, every entry
/// ordered (a Package or Blocker node is shown; the graph holds no other
/// kind here).
fn unordered_tree_display(mygraph: &TreeGraph) -> Vec<(TreeNode, usize, bool)> {
    fn print_node(
        mygraph: &TreeGraph,
        node: &TreeNode,
        depth: usize,
        seen: &mut HashSet<TreeNode>,
        display_list: &mut Vec<(TreeNode, usize, bool)>,
    ) {
        if !seen.insert(node.clone()) {
            return;
        }
        display_list.push((node.clone(), depth, true));
        for child in mygraph.children.get(node).into_iter().flatten() {
            print_node(mygraph, child, depth + 1, seen, display_list);
        }
    }
    let mut seen = HashSet::new();
    let mut display_list = Vec::new();
    for root in mygraph.root_nodes() {
        print_node(mygraph, &root, 0, &mut seen, &mut display_list);
    }
    display_list
}

/// `depgraph._prune_tree_display`: walking backwards, drop an unordered
/// depth-0 node that repeats the entry before it, keep ordered merges and
/// uninstalls (not installed nomerge packages, which only
/// _unordered_tree_display lists as ordered), and drop any other entry at or below the last merge's depth
/// or not followed by a deeper entry.
fn prune_tree_display(
    mut display_list: Vec<(TreeNode, usize, bool)>,
    nomerge: &BTreeSet<String>,
) -> Vec<(TreeNode, usize, bool)> {
    let mut last_merge_depth = 0;
    for index in (0..display_list.len()).rev() {
        let (node, depth, ordered) = display_list[index].clone();
        if !ordered
            && depth == 0
            && index > 0
            && display_list[index - 1].0 == node
            && display_list[index - 1].1 == 0
        {
            display_list.remove(index);
            continue;
        }
        // `isinstance(node, Package) and node.operation in ("merge",
        // "uninstall")`: an installed (nomerge) package does not count.
        let merge_or_uninstall = match &node {
            TreeNode::Package(cpv) => !nomerge.contains(cpv),
            TreeNode::Uninstall(_) => true,
            TreeNode::Blocker(_) => false,
        };
        if ordered && merge_or_uninstall {
            last_merge_depth = depth;
            continue;
        }
        if depth >= last_merge_depth
            || (index + 1 < display_list.len() && depth >= display_list[index + 1].1)
        {
            display_list.remove(index);
        }
    }
    display_list
}

/// `resolver/output.py` `Display`: renders merge-list entries one by one
/// and keeps its `PackageCounters` and fetch list (`self.myfetchlist`).
struct MergeListDisplay {
    /// `_DisplayConfig.verbosity`: 1 with --quiet, 3 with --verbose, else 2.
    verbosity: u8,
    counters: PackageCounters,
    myfetchlist: HashSet<String>,
    /// The merges a `force_reinstall` argument matches
    /// (`ResolveOutcome::force_reinstall`).
    force_reinstall: BTreeSet<String>,
}

impl MergeListDisplay {
    fn new(options: &crate::cli::EmergeOptions) -> Self {
        let verbosity = if options.quiet.is_yes() {
            1
        } else if options.verbose {
            3
        } else {
            2
        };
        Self {
            verbosity,
            counters: PackageCounters::default(),
            myfetchlist: HashSet::new(),
            force_reinstall: BTreeSet::new(),
        }
    }

    /// `empty_space_in_brackets`: the mask column, dropped under --quiet.
    fn mask_space(options: &crate::cli::EmergeOptions) -> &'static str {
        if options.quiet.is_yes() { "" } else { " " }
    }

    /// An uninstall task: `"[" + "uninstall".ljust(13) + mask + "] " +
    /// pkg_str + " " + oldbest`, then the USE string compared against the
    /// installed package itself (`_get_installed_best` finds it installed,
    /// so nothing is old). `Display.__call__` calls `_display_use` for every
    /// package (resolver/output.py:822), so the USE string follows the same
    /// `print_use_string`/`all_flags` gates as a merge entry
    /// (output_helpers.py:196-199, 273-274), and `forced_flags` is the
    /// installed package's own `pkg.use.force | pkg.use.mask` (output.py:
    /// 194-196, Package.py:675-684, read from the profile for every package
    /// type). `Display.__call__` skips it under --columns.
    fn uninstall_line(
        &mut self,
        out: &mut String,
        cpv: &str,
        session: &Session,
        params: &ResolveParams,
        options: &crate::cli::EmergeOptions,
        depth: usize,
    ) {
        if options.columns {
            return;
        }
        self.counters.uninst += 1;
        let metadata = session.installed.metadata(cpv);
        let mut pkg_str = cpv.to_string();
        let mut verboseadd = String::new();
        if self.verbosity == 3 {
            let pkg_slot = display_slot(metadata);
            pkg_str.push_str(&slot_suffix(false, &pkg_slot, &[]));
            pkg_str.push_str("::");
            pkg_str.push_str(metadata.and_then(|m| m.repo.as_deref()).unwrap_or_default());
        }
        let quiet = options.quiet.is_yes();
        if let Some(metadata) = metadata
            && (!quiet || options.verbose)
        {
            let iuse: BTreeSet<String> = metadata.iuse.iter().cloned().collect();
            let used: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
            verboseadd = display_use(
                UseStringConfig {
                    all_flags: quiet || self.verbosity == 3,
                    alphabetical: options.alphabetical,
                },
                &UseExpandConfig::for_session(session),
                &iuse,
                &params.forced_flags_for(cpv, metadata),
                &used,
                Some((iuse.clone(), used.clone())),
                None,
            );
        }
        // `pkg_info.operation.ljust(13)`.
        let mut line = format!(
            "[uninstall    {}] {}{pkg_str} ",
            Self::mask_space(options),
            " ".repeat(depth)
        );
        if !verboseadd.is_empty() {
            line.push(' ');
            line.push_str(&verboseadd);
        }
        out.push_str(&line);
        out.push('\n');
    }

    /// `Display._blockers` for a satisfied blocker (one an uninstall
    /// solves): `[blocks b     <mask>] atom ("atom" is soft blocking
    /// parent)`, skipped under --columns. `str(blocker.atom)` keeps the `!`,
    /// so it never equals the dep_expanded atom and the quoted form is used.
    fn satisfied_blocker_line(
        &mut self,
        out: &mut String,
        blocker: &str,
        parent: &str,
        options: &crate::cli::EmergeOptions,
        depth: usize,
    ) {
        self.counters.blocks += 1;
        self.counters.blocks_satisfied += 1;
        if options.columns {
            return;
        }
        let resolved = blocker.trim_start_matches('!');
        let desc = if blocker.starts_with("!!") {
            "hard blocking"
        } else {
            "soft blocking"
        };
        out.push_str(&format!(
            "[blocks b     {}] {}{resolved} (\"{resolved}\" is {desc} {parent})\n",
            Self::mask_space(options),
            " ".repeat(depth)
        ));
    }

    /// The --tree lines of `plan`'s tasks over `graph` (`_tree_display`).
    #[allow(clippy::too_many_arguments)]
    fn tree_lines(
        &mut self,
        out: &mut String,
        plan: &[ResolverPlanItem],
        graph: &crate::depgraph::DisplayGraph,
        request: &EmergeRequest,
        session: &Session,
        available: &PackageDb,
        params: &ResolveParams,
    ) {
        let options = &request.options;
        for (node, depth, ordered) in tree_display(plan, graph, options.unordered_display) {
            match node {
                TreeNode::Package(cpv) => {
                    let installed = graph.installed.contains(&cpv);
                    if !installed {
                        session.record_display_aux_gets(request, &cpv);
                    }
                    self.package_line(
                        out,
                        &cpv,
                        session,
                        available,
                        params,
                        options,
                        TreePosition {
                            depth,
                            ordered,
                            installed,
                        },
                    );
                }
                TreeNode::Uninstall(cpv) => {
                    self.uninstall_line(out, &cpv, session, params, options, depth);
                }
                TreeNode::Blocker(blocker) => {
                    let parent = tree_blocker_parents(plan, &blocker)
                        .first()
                        .cloned()
                        .unwrap_or_default();
                    self.satisfied_blocker_line(out, &blocker, &parent, options, depth);
                }
            }
        }
    }

    /// The flat (non --tree) lines of `plan`'s tasks: each merge, and each
    /// uninstall followed by the blocker it solves.
    fn plan_lines<'p>(
        &mut self,
        out: &mut String,
        plan: impl Iterator<Item = &'p ResolverPlanItem>,
        request: &EmergeRequest,
        session: &Session,
        available: &PackageDb,
        params: &ResolveParams,
    ) {
        let options = &request.options;
        for item in plan {
            match item {
                ResolverPlanItem::Merge(item) => {
                    session.record_display_aux_gets(request, &item.cpv);
                    self.merge_line(out, &item.cpv, session, available, params, options);
                }
                ResolverPlanItem::Uninstall {
                    cpv,
                    blocker,
                    blocker_parent,
                    ..
                } => {
                    self.uninstall_line(out, cpv, session, params, options, 0);
                    self.satisfied_blocker_line(out, blocker, blocker_parent, options, 0);
                }
                ResolverPlanItem::SolvedBlocker {
                    blocker,
                    blocker_parent,
                    ..
                } => {
                    self.satisfied_blocker_line(out, blocker, blocker_parent, options, 0);
                }
            }
        }
    }

    /// `Display._blockers` for an unsatisfied blocker (resolver/output.py:
    /// 75-123), which `print_blockers` writes after every package line:
    /// `[blocks B     <mask>] atom ("atom" is soft blocking p1, p2)`, or
    /// under --columns --quiet `B     <mask> atom (...)`. `get_display_list`
    /// counts it in `blocks` but not in `blocks_satisfied` (:576-582).
    /// `block_parents` is the set of the parents' cpv strings, joined in
    /// Python's set order.
    fn unsatisfied_blocker_line(
        &mut self,
        out: &mut String,
        blocker: &str,
        parents: &[String],
        options: &crate::cli::EmergeOptions,
    ) {
        self.counters.blocks += 1;
        let resolved = blocker.trim_start_matches('!');
        let desc = if blocker.starts_with("!!") {
            "hard blocking"
        } else {
            "soft blocking"
        };
        let addl = format!("B     {}", Self::mask_space(options));
        let mut line = if options.columns && options.quiet.is_yes() {
            format!("{addl} {resolved}")
        } else {
            format!("[blocks {addl}] {resolved}")
        };
        let block_parents = crate::pyset::str_set_order(parents).join(", ");
        line.push_str(&format!(" (\"{resolved}\" is {desc} {block_parents})\n"));
        out.push_str(&line);
    }

    /// One merge entry of `Display.__call__`: `[ebuild <attrs>] pkg_str
    /// [old versions]`, then the `verboseadd` (the `_create_use_string`
    /// USE flags and, at verbosity 3, `verbose_size`).
    fn merge_line(
        &mut self,
        out: &mut String,
        cpv: &str,
        session: &Session,
        available: &PackageDb,
        params: &ResolveParams,
        options: &crate::cli::EmergeOptions,
    ) {
        self.package_line(
            out,
            cpv,
            session,
            available,
            params,
            options,
            TreePosition::FLAT,
        );
    }

    /// A package entry of `Display.__call__` at a `--tree` position:
    /// `self.indent = " " * depth` goes after the bracket column, and
    /// `set_pkg_info` makes `pkg_info.merge = ordered and operation ==
    /// "merge"`; a package that is not merged prints as `operation.ljust(13)`
    /// "nomerge" without attributes or `verbose_size`, and
    /// `_get_installed_best` counts only ordered packages.
    fn package_line(
        &mut self,
        out: &mut String,
        cpv: &str,
        session: &Session,
        available: &PackageDb,
        params: &ResolveParams,
        options: &crate::cli::EmergeOptions,
        position: TreePosition,
    ) {
        let verbosity = self.verbosity;
        let quiet = options.quiet.is_yes();
        let merge = position.ordered && !position.installed;
        let indent = " ".repeat(position.depth);
        // An installed nomerge node is the installed Package: its own vdb
        // entry, with nothing to fetch.
        let metadata = if position.installed {
            session.installed.metadata(cpv)
        } else {
            available.metadata(cpv)
        };
        let (cp, version) = crate::version::split_cpv(cpv);
        let version = version.unwrap_or_default();
        // `pkg.type_name`: the depgraph took a binary package for it.
        let binary =
            !position.installed && metadata.is_some_and(crate::dbapi::PackageMetadata::is_binary);
        // `_append_build_id` (output.py:430-440): `-<build id>` after the
        // version of a binary package that has one.
        let build_id = metadata
            .filter(|_| binary)
            .and_then(|metadata| metadata.raw("BUILD_ID"))
            .map(|build_id| format!("-{build_id}"))
            .unwrap_or_default();
        let type_name = if binary { "binary" } else { "ebuild" };
        // Display reads the depgraph's FakeVartree (`_frozen_config.trees`),
        // which holds one installed package per slot (FakeVartree._sync).
        // The whole vardb goes in: _sync's tie order is that of the root's
        // whole cpv frozenset.
        let in_fake_vartree: BTreeSet<&str> = fake_vartree_view(session.installed.candidates())
            .into_iter()
            .map(|candidate| candidate.identity.cpv.as_str())
            .filter(|cpv| crate::version::split_cpv(cpv).0 == cp)
            .collect();
        let mut installed = session.installed.match_str(&cp).unwrap_or_default();
        installed.retain(|other| in_fake_vartree.contains(other.as_str()));
        installed.sort_by(|a, b| {
            crate::version::vercmp(
                &crate::version::split_cpv(a).1.unwrap_or_default(),
                &crate::version::split_cpv(b).1.unwrap_or_default(),
            )
        });
        let pkg_slot = display_slot(metadata);
        let pkg_repo = metadata
            .and_then(|metadata| metadata.repo.as_deref())
            .unwrap_or_default();
        let installed_slot = |other: &str| display_slot(session.installed.metadata(other));
        let installed_repo = |other: &str| {
            session
                .installed
                .metadata(other)
                .and_then(|metadata| metadata.repo.clone())
                .unwrap_or_default()
        };
        let in_slot: Vec<&String> = installed
            .iter()
            .filter(|other| installed_slot(other).0 == pkg_slot.0)
            .collect();

        // `_get_installed_best`; it counts only `ordered` packages (every
        // entry outside --tree).
        let mut counters = PackageCounters::default();
        let replace = installed.iter().any(|other| other == cpv);
        let (mut new, mut new_slot, mut new_version, mut downgrade) = (false, false, false, false);
        let mut old_best: Vec<&String> = Vec::new();
        if replace {
            // The reinstalled version is listed only when its slot,
            // sub-slot or repository differ.
            if installed_slot(cpv) != pkg_slot || installed_repo(cpv) != pkg_repo {
                old_best = installed.iter().filter(|other| *other == cpv).collect();
            }
            counters.reinst += 1;
        } else if installed.is_empty() {
            new = true;
            counters.new += 1;
        } else if let Some(best) = in_slot.last() {
            new_version = true;
            let best_version = crate::version::split_cpv(best).1.unwrap_or_default();
            downgrade = crate::version::vercmp(&version, &best_version).is_lt();
            if downgrade {
                counters.downgrades += 1;
            } else {
                counters.upgrades += 1;
            }
            old_best = in_slot.clone();
        } else {
            new = true;
            new_slot = true;
            counters.newslot += 1;
            old_best = installed.iter().collect();
        }
        let old_slots: Vec<(String, String)> =
            old_best.iter().map(|other| installed_slot(other)).collect();

        let fetch = (!position.installed).then(|| match metadata.filter(|_| binary) {
            Some(metadata) => crate::session_fetch::binary_display_fetch_info(metadata),
            None => crate::session_fetch::display_fetch_info(session, params, cpv),
        });
        // `if ordered: if pkg_info.merge: if pkg.type_name == "binary":
        // self.counters.binary += 1` (output.py:615-618).
        if binary {
            counters.binary += 1;
        }
        let interactive = fetch.as_ref().is_some_and(|fetch| fetch.interactive);
        if interactive {
            counters.interactive += 1;
        }
        // 'f' when nothing is left to fetch (getfetchsizes is empty), 'F'
        // otherwise.
        let fetch_symbol = match &fetch {
            Some(fetch) if fetch.fetch_restrict => {
                counters.restrict_fetch += 1;
                if fetch.sizes.is_empty() {
                    counters.restrict_fetch_satisfied += 1;
                    'f'
                } else {
                    'F'
                }
            }
            // `remote_binary`: a binary package from a binhost is 'g'
            // (output.py:647-648, output_helpers.py:627-633).
            _ if fetch.as_ref().is_some_and(|fetch| fetch.remote_binary) => 'g',
            _ => ' ',
        };
        if merge {
            self.counters.add(&counters);
        }
        // `AttributeDisplay.__str__`.
        let flag = |set: bool, symbol: char| if set { symbol } else { ' ' };
        let mut attrs = String::new();
        attrs.push(flag(interactive, 'I'));
        // `if ordered and pkg_info.merge and not pkg_info.attr_display.new:
        // for arg, atom in depgraph._iter_atoms_for_pkg(pkg): if
        // arg.force_reinstall: ...force_reinstall = True`, shown as "r" in
        // the "N" column (output.py:813-817, output_helpers.py:611-615).
        let force_reinstall =
            position.ordered && merge && !new && self.force_reinstall.contains(cpv);
        attrs.push(if force_reinstall { 'r' } else { flag(new, 'N') });
        attrs.push(if replace { 'R' } else { flag(new_slot, 'S') });
        attrs.push(fetch_symbol);
        attrs.push(flag(new_version, 'U'));
        attrs.push(flag(downgrade, 'D'));
        if !quiet {
            // `gen_mask_str` (output.py:128-147): `#` for a package a
            // package.mask atom matches, package.unmask or not
            // (Package.isHardMasked, Package.py:543-547), else the keyword
            // mask.
            attrs.push(match metadata {
                Some(metadata) if params.raw_mask_atom(cpv, metadata).is_some() => '#',
                Some(metadata) => params.keyword_mask_display(metadata).unwrap_or(' '),
                None => ' ',
            });
        }
        // `convert_myoldbest`: at verbosity 3 each old version carries its
        // slot (as `_append_slot` decides) and repository.
        let old_versions: Vec<String> = old_best
            .iter()
            .zip(&old_slots)
            .map(|(other, old_slot)| {
                let version = crate::version::split_cpv(other).1.unwrap_or_default();
                let mut key = version.strip_suffix("-r0").unwrap_or(&version).to_string();
                if verbosity == 3 {
                    key.push_str(&old_slot_suffix(new_slot, old_slot, &pkg_slot, &old_slots));
                    key.push_str("::");
                    key.push_str(&installed_repo(other));
                }
                key
            })
            .collect();
        let old_best = if old_versions.is_empty() {
            String::new()
        } else {
            format!("[{}]", old_versions.join(", "))
        };
        // `_append_slot` and `_append_repository` at verbosity 3.
        let verbose_suffix = if verbosity == 3 {
            format!(
                "{}::{pkg_repo}",
                slot_suffix(new_slot, &pkg_slot, &old_slots)
            )
        } else {
            String::new()
        };
        let mut line;
        if options.columns {
            // `Display._set_root_columns` (resolver/output.py:478-512):
            // `get_ver_str` (the version without `-r0`) in its own column,
            // and the old versions in the next. run_action refuses --tree
            // with --columns (actions.py:4166-4168), so `self.indent` is
            // empty and every entry merges, except in the list
            // `_show_circular_deps` displays with --tree forced
            // (depgraph.py:10465-10469).
            let ver_str = format!(
                "{}{build_id}{verbose_suffix}",
                version.strip_suffix("-r0").unwrap_or(&version)
            );
            if quiet {
                // Quiet columns: `attr_display + " " + indent + cp + " " +
                // ver_str + " " + oldbest`, and `self.verboseadd = None`
                // drops the USE string.
                out.push_str(&format!("{attrs} {indent}{cp} {ver_str} {old_best}\n"));
                return;
            }
            // The cp column is padded without a separator of its own, so a
            // cp wider than the column is followed by the single space of
            // " [".
            line = if merge {
                format!("[{type_name} {attrs}] {indent}{cp}")
            } else {
                format!("[nomerge      {}] {indent}{cp}", Self::mask_space(options))
            };
            pad_to_column(&mut line, DISPLAY_NEW_COLUMN);
            line.push_str(&format!(" [{ver_str}] "));
            pad_to_column(&mut line, DISPLAY_OLD_COLUMN);
            line.push_str(&old_best);
        } else if merge {
            line =
                format!("[{type_name} {attrs}] {indent}{cpv}{build_id}{verbose_suffix} {old_best}");
        } else {
            // `_set_no_columns` for a package that is not merged.
            line = format!(
                "[nomerge      {}] {indent}{cpv}{verbose_suffix} {old_best}",
                Self::mask_space(options)
            );
        }

        let mut verboseadd = String::new();
        // `print_use_string`: not at verbosity 1 unless --verbose;
        // `_DisplayConfig.all_flags` is verbosity 3 or --quiet.
        if let Some(metadata) = metadata
            && (!quiet || options.verbose)
        {
            // `set_pkg_info`'s `pkg_info.previous_pkg` (resolver/output.py:
            // 650-661): "Do a cpv match first, in case the SLOT has changed"
            // (`self.vardb.cpv_exists(pkg.cpv)`), else the first installed
            // package of the ebuild's slot (`match_pkgs(pkg.slot_atom)[0]`),
            // else the highest installed one in another slot
            // (`cp_matches[-1]`). `installed` is the FakeVartree view in
            // ascending order, so `replace` is `cpv_exists`.
            let previous = if replace {
                Some(cpv)
            } else {
                in_slot
                    .first()
                    .map(|other| other.as_str())
                    .or_else(|| installed.last().map(String::as_str))
            }
            .and_then(|other| session.installed.metadata(other));
            // `_display_use`'s `forced_flags = pkg.use.force | pkg.use.mask`
            // (resolver/output.py:194-196) is read from the profile for
            // every package type (Package.py:675-684); a built package's
            // USE is its own (`_pkg_use_enabled`).
            let forced = params.forced_flags_for(cpv, metadata);
            let cur_use = if position.installed || binary {
                metadata.use_enabled.iter().cloned().collect()
            } else {
                params.effective_use_for(cpv, metadata)
            };
            // `self.conf.reinstall_nodes.get(pkg)`: `_select_pkg_highest_available_imp`
            // stores `_reinstall_for_flags` for an ebuild whose cpv is
            // installed when `reinstall_use` ("--newuse" or "--reinstall" in
            // myopts) holds and --newrepo did not already decide the
            // reinstall (depgraph.py:8354-8373, 8383-8384).
            let reinstall_for_flags = (replace
                && (options.newuse || reinstall_changed_use(options))
                && !(options.newrepo
                    && session
                        .installed
                        .metadata(cpv)
                        .and_then(|inst| inst.repo.as_deref())
                        != metadata.repo.as_deref()))
            .then(|| session.installed.metadata(cpv))
            .flatten()
            .map(|inst| {
                crate::depgraph::reinstall_flags(
                    &inst.iuse,
                    &inst.use_enabled,
                    &metadata.iuse,
                    &cur_use,
                    &forced,
                    !options.newuse,
                )
            });
            verboseadd.push_str(&display_use(
                UseStringConfig {
                    all_flags: quiet || verbosity == 3,
                    alphabetical: options.alphabetical,
                },
                &UseExpandConfig::for_session(session),
                &metadata.iuse.iter().cloned().collect(),
                &forced,
                &cur_use,
                previous.map(|previous| {
                    (
                        previous.iuse.iter().cloned().collect::<BTreeSet<String>>(),
                        previous
                            .use_enabled
                            .iter()
                            .cloned()
                            .collect::<BTreeSet<String>>(),
                    )
                }),
                reinstall_for_flags.as_ref(),
            ));
        }
        // `verbose_size`: the distfiles no earlier entry listed, for a
        // package that is merged.
        if verbosity == 3
            && merge
            && let Some(fetch) = &fetch
        {
            let mut size = 0;
            for (file, bytes) in &fetch.sizes {
                if self.myfetchlist.insert(file.clone()) {
                    size += bytes;
                }
            }
            self.counters.totalsize += size;
            verboseadd.push_str(&crate::search::localized_size(size));
        }
        if !verboseadd.is_empty() {
            line.push(' ');
            line.push_str(&verboseadd);
        }
        out.push_str(&line);
        out.push('\n');
    }
}

/// `Display._append_slot`: the package's `:slot[/sub-slot]` at verbosity 3,
/// shown in a new slot, or when it or an old version is not in slot 0/0.
fn slot_suffix(new_slot: bool, pkg: &(String, String), old: &[(String, String)]) -> String {
    let (slot, sub_slot) = pkg;
    let shown = new_slot
        || std::iter::once(pkg)
            .chain(old)
            .any(|(slot, sub_slot)| slot != "0" || sub_slot != "0");
    if !shown {
        return String::new();
    }
    let with_sub = slot != sub_slot
        || (!new_slot
            && old
                .iter()
                .any(|(old_slot, old_sub)| old_slot == slot && old_sub != sub_slot));
    if with_sub {
        format!(":{slot}/{sub_slot}")
    } else {
        format!(":{slot}")
    }
}

/// `convert_myoldbest`'s slot part for one old version at verbosity 3.
fn old_slot_suffix(
    new_slot: bool,
    old: &(String, String),
    pkg: &(String, String),
    all_old: &[(String, String)],
) -> String {
    let (slot, sub_slot) = old;
    let shown = new_slot
        || std::iter::once(pkg)
            .chain(all_old)
            .any(|(slot, sub_slot)| slot != "0" || sub_slot != "0");
    if !shown {
        return String::new();
    }
    let with_sub = slot != sub_slot || (!new_slot && slot == &pkg.0 && sub_slot != &pkg.1);
    if with_sub {
        format!(":{slot}/{sub_slot}")
    } else {
        format!(":{slot}")
    }
}

/// `Display.__call__`'s column widths for --columns: `self.oldlp =
/// self.conf.columnwidth - 30` and `self.newlp = self.oldlp - 30`, with
/// `_DisplayConfig.columnwidth` fixed at 130 (measured against emerge:
/// the version column starts at 71 and the old versions at 100).
const DISPLAY_NEW_COLUMN: usize = 70;
const DISPLAY_OLD_COLUMN: usize = 100;

/// `_set_root_columns`' `if (lp - nc_len(myprint)) > 0: myprint += " " *
/// (lp - nc_len(myprint))`; the line holds no color codes (NOCOLOR).
fn pad_to_column(line: &mut String, column: usize) {
    let len = line.chars().count();
    if column > len {
        line.push_str(&" ".repeat(column - len));
    }
}

/// The `_DisplayConfig` fields `_create_use_string` reads
/// (resolver/output_helpers.py:194-196): `alphabetical` is
/// `"--alphabetical" in myopts`, `all_flags` is `verbosity == 3 or quiet`.
#[derive(Clone, Copy)]
struct UseStringConfig {
    all_flags: bool,
    alphabetical: bool,
}

/// The package's USE_EXPAND variables as `Package._use._init_force_mask`
/// reads them (Package.py:677-682): `pkgsettings["USE_EXPAND"].lower()`
/// and `pkgsettings["USE_EXPAND_HIDDEN"].lower()`, each a frozenset.
struct UseExpandConfig {
    /// `pkg.use.expand` in frozenset iteration order (src/pyset.rs).
    expand: Vec<String>,
    hidden: BTreeSet<String>,
}

impl UseExpandConfig {
    fn for_session(session: &Session) -> Self {
        let lower = |name: &str| -> Vec<String> {
            session
                .configured_tokens(name)
                .iter()
                .map(|token| token.to_lowercase())
                .collect()
        };
        Self {
            expand: crate::pyset::str_set_order(&lower("USE_EXPAND")),
            hidden: lower("USE_EXPAND_HIDDEN").into_iter().collect(),
        }
    }

    /// `Display.map_to_use_expand` (resolver/output.py:156-183): each flag
    /// goes to the first variable (in `self.use_expand` order) whose
    /// `exp.lower() + "_"` prefixes it, with the prefix cut off
    /// (`val[len(exp) + 1:]`); the rest stay under "USE". Forced flags
    /// (`val in self.forced_flags`) are collected per variable the same way.
    /// `remove_hidden` popping the USE_EXPAND_HIDDEN keys is left to the
    /// caller: `_display_use` skips those keys anyway (:248-250).
    fn map(
        &self,
        flags: impl IntoIterator<Item = String>,
        forced_flags: &BTreeSet<String>,
    ) -> (
        BTreeMap<String, Vec<String>>,
        BTreeMap<String, BTreeSet<String>>,
    ) {
        let mut ret: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut forced: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut rest: Vec<String> = flags.into_iter().collect();
        for exp in &self.expand {
            let values = ret.entry(exp.clone()).or_default();
            let forced_values = forced.entry(exp.clone()).or_default();
            let prefix = format!("{exp}_");
            rest.retain(|val| {
                let Some(stripped) = val.strip_prefix(&prefix) else {
                    return true;
                };
                if forced_flags.contains(val) {
                    forced_values.insert(stripped.to_string());
                }
                values.push(stripped.to_string());
                false
            });
        }
        forced.insert(
            "USE".to_string(),
            rest.iter()
                .filter(|val| forced_flags.contains(*val))
                .cloned()
                .collect(),
        );
        ret.insert("USE".to_string(), rest);
        (ret, forced)
    }
}

/// `Display._display_use` (resolver/output.py:185-261): the `_create_use_string`
/// of "USE" and then of each USE_EXPAND variable in `sorted(self.use_expand)`
/// order, skipping USE_EXPAND_HIDDEN ones. `forced_flags` is
/// `pkg.use.force | pkg.use.mask`, `cur_use` `_pkg_use_enabled(pkg)`,
/// `previous` the previous package's (IUSE, USE) and `reinstall_for_flags`
/// `self.conf.reinstall_nodes.get(pkg)`.
fn display_use(
    conf: UseStringConfig,
    expand: &UseExpandConfig,
    cur_iuse: &BTreeSet<String>,
    forced_flags: &BTreeSet<String>,
    cur_use: &BTreeSet<String>,
    previous: Option<(BTreeSet<String>, BTreeSet<String>)>,
    reinstall_for_flags: Option<&BTreeSet<String>>,
) -> String {
    // :198-200 `cur_use = [flag for flag in pkg_use_enabled(pkg) if flag in
    // pkg.iuse.all]`.
    let cur_use: Vec<String> = cur_use
        .iter()
        .filter(|flag| cur_iuse.contains(*flag))
        .cloned()
        .collect();
    let is_new = previous.is_none();
    let (old_iuse, old_use) = previous.unwrap_or_default();
    // :213 `old_use = [flag for flag in old_use if flag in old_iuse]`.
    let old_use: Vec<String> = old_use
        .into_iter()
        .filter(|flag| old_iuse.contains(flag))
        .collect();

    // :218-238 "Prevent USE_EXPAND_HIDDEN flags from being hidden if they
    // are the only thing that triggered reinstallation."
    let mut hidden = expand.hidden.clone();
    let mut reinst_flags_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(flags) = reinstall_for_flags.filter(|flags| !flags.is_empty()) {
        reinst_flags_map = expand.map(flags.iter().cloned(), &BTreeSet::new()).0;
        reinst_flags_map.retain(|_, values| !values.is_empty());
        if !reinst_flags_map.contains_key("USE") {
            let reinst_expand: Vec<&String> = reinst_flags_map.keys().collect();
            if !reinst_expand.is_empty() && reinst_expand.iter().all(|key| hidden.contains(*key)) {
                for key in reinst_expand {
                    hidden.remove(key);
                }
            }
        }
    }

    let (cur_iuse_map, iuse_forced) = expand.map(cur_iuse.iter().cloned(), forced_flags);
    let (cur_use_map, _) = expand.map(cur_use, forced_flags);
    let (old_iuse_map, _) = expand.map(old_iuse.iter().cloned(), forced_flags);
    let (old_use_map, _) = expand.map(old_use, forced_flags);

    let mut keys: Vec<&String> = expand.expand.iter().collect();
    keys.sort();
    let use_key = "USE".to_string();
    let mut out = String::new();
    for key in std::iter::once(&use_key).chain(keys) {
        if hidden.contains(key) {
            continue;
        }
        let empty = Vec::new();
        let get = |map: &BTreeMap<String, Vec<String>>| -> BTreeSet<String> {
            map.get(key).unwrap_or(&empty).iter().cloned().collect()
        };
        out.push_str(&create_use_string(
            conf,
            &key.to_uppercase(),
            &get(&cur_iuse_map),
            iuse_forced.get(key).unwrap_or(&BTreeSet::new()),
            &get(&cur_use_map),
            &get(&old_iuse_map),
            &get(&old_use_map),
            is_new,
            reinst_flags_map
                .get(key)
                .map(|values| values.iter().cloned().collect::<BTreeSet<String>>())
                .as_ref(),
        ));
    }
    out
}

/// One element of output_helpers.py:249-259 `_alnum_sort_key`: the
/// `re.split(r"(\d+)")` pieces, the odd ones converted with `int()`.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum AlnumPiece<'a> {
    Text(&'a str),
    /// `int(digits)`: compared by value (leading zeros dropped, then length,
    /// then digits).
    Number(usize, &'a str),
}

fn alnum_sort_key(flag: &str) -> Vec<AlnumPiece<'_>> {
    let mut pieces = Vec::new();
    let mut rest = flag;
    loop {
        let start = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        pieces.push(AlnumPiece::Text(&rest[..start]));
        if start == rest.len() {
            break;
        }
        let digits = &rest[start..];
        let end = digits
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(digits.len());
        let value = digits[..end].trim_start_matches('0');
        pieces.push(AlnumPiece::Number(value.len(), value));
        rest = &digits[end..];
    }
    pieces
}

/// resolver/output_helpers.py:262-338 `_create_use_string` for one variable
/// (`name` is "USE" or the upper-cased USE_EXPAND name): the enabled
/// flags, then the disabled, then the removed ones (all in one list under
/// --alphabetical), in `_alnum_sort_key` order, each marked against the
/// previous installed version (`*` changed, `%` new or removed from IUSE,
/// parentheses for forced flags). A flag in `reinst_flags` is shown as if
/// `all_flags` were set.
#[allow(clippy::too_many_arguments)]
fn create_use_string(
    conf: UseStringConfig,
    name: &str,
    cur_iuse: &BTreeSet<String>,
    iuse_forced: &BTreeSet<String>,
    cur_use: &BTreeSet<String>,
    old_iuse: &BTreeSet<String>,
    old_use: &BTreeSet<String>,
    is_new: bool,
    reinst_flags: Option<&BTreeSet<String>>,
) -> String {
    let mut enabled = Vec::new();
    let mut disabled = Vec::new();
    let mut removed = Vec::new();
    let mut any_iuse: Vec<&String> = cur_iuse.union(old_iuse).collect();
    any_iuse.sort_by(|a, b| alnum_sort_key(a).cmp(&alnum_sort_key(b)));
    for (position, flag) in any_iuse.into_iter().enumerate() {
        let mut flag_str = None;
        let reinst_flag = reinst_flags.is_some_and(|flags| flags.contains(flag));
        let shown_unchanged = conf.all_flags || reinst_flag;
        let is_enabled = cur_iuse.contains(flag) && cur_use.contains(flag);
        if is_enabled {
            if is_new || (old_use.contains(flag) && shown_unchanged) {
                flag_str = Some(flag.clone());
            } else if !old_iuse.contains(flag) {
                flag_str = Some(format!("{flag}%*"));
            } else if !old_use.contains(flag) {
                flag_str = Some(format!("{flag}*"));
            }
        } else if !cur_iuse.contains(flag) {
            if shown_unchanged {
                let mut text = format!("-{flag}%");
                if old_use.contains(flag) {
                    text.push('*');
                }
                removed.push((position, format!("({text})")));
            }
            continue;
        } else if is_new || (old_iuse.contains(flag) && !old_use.contains(flag) && shown_unchanged)
        {
            flag_str = Some(format!("-{flag}"));
        } else if !old_iuse.contains(flag) {
            let mut text = format!("-{flag}");
            if !iuse_forced.contains(flag) {
                text.push('%');
            }
            flag_str = Some(text);
        } else if old_use.contains(flag) {
            flag_str = Some(format!("-{flag}*"));
        }
        if let Some(mut text) = flag_str {
            if iuse_forced.contains(flag) {
                text = format!("({text})");
            }
            if is_enabled {
                enabled.push((position, text));
            } else {
                disabled.push((position, text));
            }
        }
    }
    // :332-335 `" ".join(enabled + disabled + removed)`; under
    // --alphabetical (:277-279) `disabled` and `removed` are `enabled`
    // itself, so the flags stay in `any_iuse` order: each entry carries its
    // position there.
    let mut flags: Vec<(usize, String)> =
        enabled.into_iter().chain(disabled).chain(removed).collect();
    if conf.alphabetical {
        flags.sort_by_key(|(position, _)| *position);
    }
    let flags: Vec<String> = flags.into_iter().map(|(_, text)| text).collect();
    if flags.is_empty() {
        String::new()
    } else {
        format!("{name}=\"{}\" ", flags.join(" "))
    }
}

/// display_problems' argument reports in its order: `_missing_args`
/// (depgraph.py:11306-11346), then `_pprovided_args` (:11348-11391).
fn render_argument_problems(
    out: &mut String,
    request: &EmergeRequest,
    problems: &crate::session_targets::ArgumentProblems,
) {
    render_missing_set_targets(out, request, &problems.missing);
    render_provided_arguments(out, &problems.provided);
}

/// The `_pprovided_args` warning (depgraph.py:11348-11391): one line per
/// distinct `(arg, atom)` key in first-seen order, each with its sorted
/// parent names, and the world-file advice when "selected" or "world" is
/// among them. writemsg at noiselevel -1, so --quiet keeps it.
fn render_provided_arguments(
    out: &mut String,
    provided: &[crate::session_targets::ProvidedArgument],
) {
    if provided.is_empty() {
        return;
    }
    // `arg_refs = {}` keyed by `(atom, atom)` for a SetArg and
    // `(arg.arg, atom)` otherwise (:11349-11359), in insertion order.
    let mut arg_refs: Vec<((&str, &str), Vec<&str>)> = Vec::new();
    for entry in provided {
        let key = (entry.argument.shown.as_str(), entry.atom.as_str());
        let index = match arg_refs.iter().position(|(known, _)| *known == key) {
            Some(index) => index,
            None => {
                arg_refs.push((key, Vec::new()));
                arg_refs.len() - 1
            }
        };
        let refs = &mut arg_refs[index].1;
        if !refs.contains(&entry.argument.parent.as_str()) {
            refs.push(entry.argument.parent.as_str());
        }
    }
    out.push_str("\nWARNING: ");
    if provided.len() > 1 {
        out.push_str("Requested packages will not be merged because they are listed in\n");
    } else {
        out.push_str("A requested package will not be merged because it is listed in\n");
    }
    out.push_str("package.provided:\n\n");
    let mut problems_sets: BTreeSet<&str> = BTreeSet::new();
    for ((shown, _), mut refs) in arg_refs {
        let mut ref_string = String::new();
        if !refs.is_empty() {
            problems_sets.extend(refs.iter().copied());
            refs.sort();
            let names: Vec<String> = refs.iter().map(|name| format!("'{name}'")).collect();
            ref_string = format!(" pulled in by {}", names.join(", "));
        }
        out.push_str(&format!("  {shown}{ref_string}\n"));
    }
    out.push('\n');
    if problems_sets.contains("selected") || problems_sets.contains("world") {
        out.push_str(
            "This problem can be solved in one of the following ways:\n\n\
             \x20 A) Use emaint to clean offending packages from world (if not installed).\n\
             \x20 B) Uninstall offending packages (cleans them from world).\n\
             \x20 C) Remove offending entries from package.provided.\n\n\
             The best course of action depends on the reason that an offending\n\
             package.provided entry exists.\n\n",
        );
    }
}

fn render_missing_set_targets(
    out: &mut String,
    request: &EmergeRequest,
    missing_targets: &[crate::session_targets::MissingSetTarget],
) {
    if missing_targets.is_empty()
        || request.options.verbose_missing_ebuilds == crate::cli::YesNo::No
    {
        return;
    }
    if missing_targets
        .iter()
        .any(|missing| missing.world_file_entry)
    {
        out.push_str("\n!!! Problems have been detected with your world file\n");
        out.push_str("!!! Please run emaint --check world\n\n");
    }
    out.push_str("\n!!! Ebuilds for the following packages are either all\n");
    out.push_str("!!! masked or don't exist:\n");
    // `" ".join(str(atom) for arg, atom in self._dynamic_config._missing_args)`
    // (depgraph.py:11342-11345), in the order ResolutionTargets::push_missing
    // keeps.
    let atoms: Vec<&str> = missing_targets
        .iter()
        .map(|missing| missing.atom.as_str())
        .collect();
    out.push_str(&atoms.join(" "));
    out.push('\n');
}

/// Portage's `Package.__str__`: `(cpv:slot/sub_slot::repo, installed)` or
/// `(..., ebuild scheduled for merge)`.
/// `depgraph._show_abi_rebuild_info` (depgraph.py:1146-1158), which
/// `display_problems` runs unless --verbose-slot-rebuilds=n (:11288-11290):
/// each child of `_forced_rebuilds` and the parents it rebuilds, on stdout.
fn render_abi_rebuild_info(
    out: &mut String,
    request: &EmergeRequest,
    session: &Session,
    forced_rebuilds: &[crate::depgraph::ForcedRebuild],
    plan: &[ResolverPlanItem],
) {
    if forced_rebuilds.is_empty() || request.options.verbose_slot_rebuilds == crate::cli::YesNo::No
    {
        return;
    }
    out.push_str("\nThe following packages are causing rebuilds:\n\n");
    // The packages are the graph's nodes (`_compute_abi_rebuild_info`,
    // depgraph.py:931-1144): the package type each merge of the plan has.
    let mut available = session.resolver_available(request);
    prefer_plan_sources(&mut available, plan);
    for rebuild in forced_rebuilds {
        out.push_str(&format!(
            "  {} causes rebuilds for:\n",
            package_repr(session, &available, &rebuild.child, false, true)
        ));
        for parent in &rebuild.parents {
            out.push_str(&format!(
                "    {}\n",
                package_repr(session, &available, parent, false, true)
            ));
        }
    }
}

/// `depgraph._show_ignored_binaries` (depgraph.py:1341-1488), display_problems'
/// step after the ABI rebuild info (:11292), on stderr. It reports the binary
/// package instances the selection passed over for their USE
/// ("respect_use") or their changed deps ("changed_deps"), except:
/// - under --quiet (:1346-1350);
/// - an instance `_eliminate_ignored_binaries` (:1160-1200) drops because a
///   package of its slot in the graph is greater (`Package.__gt__`,
///   Package.py:866-874), a binary package of its slot is `>=` it
///   (`Package.__ge__`, :876-884, true for any same version), or the
///   installed instance of its cpv has its BUILD_TIME;
/// - an instance whose cpv is not in the displayed merge list (:1355-1364,
///   1396-1405, 1450-1460);
/// - a reason whose option the user set to y or n (:1366-1370).
fn render_ignored_binaries(
    out: &mut String,
    request: &EmergeRequest,
    session: &Session,
    ignored: &[crate::depgraph::IgnoredBinary],
    plan: &[ResolverPlanItem],
) {
    use crate::depgraph::{IgnoredBinaryReason, ResolvedPackageSource};
    if ignored.is_empty() || request.options.quiet.is_yes() {
        return;
    }
    let available = session.resolver_available(request);
    let installed = session.resolver_installed(request);
    let slot_of = |metadata: Option<&crate::dbapi::PackageMetadata>| {
        metadata
            .and_then(|metadata| metadata.slot.clone())
            .unwrap_or_else(|| "0".to_string())
    };
    let merges: Vec<&crate::depgraph::MergeItem> = plan
        .iter()
        .filter_map(|item| match item {
            ResolverPlanItem::Merge(item) => Some(item),
            ResolverPlanItem::Uninstall { .. } | ResolverPlanItem::SolvedBlocker { .. } => None,
        })
        .collect();
    let build_time = |source: &ResolvedPackageSource| match source {
        ResolvedPackageSource::Binary { build_time, .. } => *build_time,
        ResolvedPackageSource::Source => None,
    };
    let eliminated = |pkg: &crate::depgraph::IgnoredBinary| {
        let (cp, _) = crate::version::split_cpv(&pkg.cpv);
        let slot = slot_of(
            available
                .candidates_for_cpv(&pkg.cpv)
                .into_iter()
                .map(|candidate| &candidate.metadata)
                .find(|metadata| metadata.is_binary()),
        )
        .split('/')
        .next()
        .unwrap_or("0")
        .to_string();
        let in_slot = |cpv: &str, metadata: Option<&crate::dbapi::PackageMetadata>| {
            crate::version::split_cpv(cpv).0 == cp
                && slot_of(metadata).split('/').next() == Some(slot.as_str())
        };
        let pkg_time = build_time(&pkg.source);
        let merged_slot = merges
            .iter()
            .any(|item| in_slot(&item.cpv, available.metadata(&item.cpv)));
        let merge_eliminates = merges.iter().any(|item| {
            if !in_slot(&item.cpv, available.metadata(&item.cpv)) {
                return false;
            }
            let order = crate::version::cpv_cmp(&item.cpv, &pkg.cpv);
            order.is_gt()
                || (item.source.is_binary() && order.is_ge())
                || (order.is_eq() && item.source.is_binary() && build_time(&item.source) > pkg_time)
        });
        // An installed package stays in the graph's slot unless a merge
        // replaces it.
        let installed_eliminates = !merged_slot
            && installed.cpv_all().iter().any(|cpv| {
                let metadata = installed.metadata(cpv);
                if !in_slot(cpv, metadata) {
                    return false;
                }
                let order = crate::version::cpv_cmp(cpv, &pkg.cpv);
                let installed_time = metadata
                    .and_then(|metadata| metadata.raw("BUILD_TIME"))
                    .and_then(|time| time.trim().parse::<u64>().ok());
                order.is_gt()
                    || (order.is_eq() && installed_time > pkg_time)
                    || (order.is_eq() && installed_time == pkg_time)
            });
        merge_eliminates || installed_eliminates
    };
    let merging = |cpv: &str| merges.iter().any(|item| item.cpv == cpv);
    let report_respect_use = !matches!(
        request.options.binpkg_respect_use,
        crate::cli::YesNo::Yes | crate::cli::YesNo::No
    );
    let report_changed_deps = !matches!(
        request.options.binpkg_changed_deps,
        crate::cli::YesNo::Yes | crate::cli::YesNo::No
    );
    let root_suffix = (session.target_root() != Path::new("/"))
        .then(|| format!("{}/", session.eroot.to_string_lossy().trim_end_matches('/')));
    let reportable: Vec<&crate::depgraph::IgnoredBinary> = ignored
        .iter()
        .filter(|pkg| merging(&pkg.cpv) && !eliminated(pkg))
        .collect();

    let mut seen: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut respect_use = String::new();
    for pkg in reportable.iter().filter(|_| report_respect_use) {
        let IgnoredBinaryReason::RespectUse(flags) = &pkg.reason else {
            continue;
        };
        let flag_display = flags
            .iter()
            .map(|flag| {
                if pkg.use_enabled.contains(flag) {
                    flag.clone()
                } else {
                    format!("-{flag}")
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        if seen
            .entry(pkg.cpv.as_str())
            .or_default()
            .insert(flag_display.clone())
        {
            respect_use.push_str(&format!("    ={} {flag_display}", pkg.cpv));
            if let Some(root) = &root_suffix {
                respect_use.push_str(&format!(" # for {root}"));
            }
            respect_use.push('\n');
        }
    }
    let mut changed_deps = String::new();
    for pkg in reportable.iter().filter(|_| report_changed_deps) {
        if pkg.reason != IgnoredBinaryReason::ChangedDeps {
            continue;
        }
        changed_deps.push_str(&format!(
            "     {}::{}",
            pkg.cpv,
            pkg.repo.as_deref().unwrap_or_default()
        ));
        if let Some(root) = &root_suffix {
            changed_deps.push_str(&format!(" for {root}"));
        }
        changed_deps.push('\n');
    }
    if !respect_use.is_empty() {
        out.push_str(
            "\n!!! The following binary packages have been ignored due to non matching USE:\n\n",
        );
        out.push_str(&respect_use);
        out.push_str(
            "\nNOTE: The --binpkg-respect-use=n option will prevent emerge\n      from ignoring these binary packages if possible.\n      Using --binpkg-respect-use=y will silence this warning.\n",
        );
    }
    if !changed_deps.is_empty() {
        out.push_str(
            "\n!!! The following binary packages have been ignored due to changed dependencies:\n\n",
        );
        out.push_str(&changed_deps);
        out.push_str(
            "\nNOTE: The --binpkg-changed-deps=n option will prevent emerge\n      from ignoring these binary packages if possible.\n      Using --binpkg-changed-deps=y will silence this warning.\n",
        );
    }
}

/// `available` is the db the depgraph chose from (binary packages included,
/// `Session::resolver_available`), which tells a binary package's type.
pub(crate) fn package_repr(
    session: &Session,
    available: &PackageDb,
    cpv: &str,
    installed: bool,
    merge: bool,
) -> String {
    let metadata = if installed {
        session.installed.metadata(cpv)
    } else {
        available.metadata(cpv)
    };
    let slot = metadata
        .and_then(|metadata| metadata.slot.clone())
        .unwrap_or_else(|| "0".to_string());
    let sub_slot = metadata
        .and_then(|metadata| metadata.sub_slot.clone())
        .unwrap_or_else(|| slot.clone());
    let repo = metadata
        .and_then(|metadata| metadata.repo.clone())
        .unwrap_or_default();
    let binary = metadata.is_some_and(crate::dbapi::PackageMetadata::is_binary);
    // `build_id_str = f"-{self.cpv.build_id}"` for a positive build id.
    let build_id = metadata
        .and_then(|metadata| metadata.raw("BUILD_ID"))
        .and_then(|build_id| build_id.trim().parse::<u64>().ok())
        .filter(|build_id| *build_id > 0)
        .map(|build_id| format!("-{build_id}"))
        .unwrap_or_default();
    // A package that is not merged (operation "nomerge", e.g. an --onlydeps
    // argument) shows only its type name.
    let kind = match (installed, binary, merge) {
        (true, _, _) => "installed",
        (false, true, true) => "binary scheduled for merge",
        (false, false, true) => "ebuild scheduled for merge",
        (false, true, false) => "binary",
        (false, false, false) => "ebuild",
    };
    format!("({cpv}{build_id}:{slot}/{sub_slot}::{repo}, {kind})")
}

/// `depgraph._show_missed_update`, run by `display_problems` when nothing
/// is left unresolved: the slot conflict updates
/// (`_show_missed_update_slot_conflicts`), then the unsatisfied dependency
/// ones (`_show_missed_update_unsatisfied_dep`); `--quiet` without
/// `--debug` drops both.
fn render_missed_updates(
    out: &mut String,
    request: &EmergeRequest,
    session: &Session,
    params: &ResolveParams,
    missed: &[MissedUpdate],
) {
    if missed.is_empty() || (request.options.quiet.is_yes() && !request.options.debug) {
        return;
    }
    // `str(pkg.slot_atom)`, then `if pkg.root_config.settings["ROOT"] !=
    // "/": writemsg(f" for {pkg.root}")`, where pkg.root is
    // `settings["EROOT"]` (RootConfig.py:20), ending with a slash.
    let root = session.target_root();
    let slot_atom = |cpv: &str| {
        let slot = session
            .available
            .metadata(cpv)
            .and_then(|metadata| metadata.slot.clone())
            .unwrap_or_else(|| "0".to_string());
        let mut text = format!("{}:{slot}", crate::version::split_cpv(cpv).0);
        if root != Path::new("/") {
            text.push_str(&format!(
                " for {}/",
                session.eroot.to_string_lossy().trim_end_matches('/')
            ));
        }
        text
    };
    let conflicts: Vec<&crate::slot_conflict::ConflictMissedUpdate> = missed
        .iter()
        .filter_map(|update| match &update.reason {
            MissedReason::SlotConflict(conflict) => Some(conflict),
            MissedReason::MissingDependency { .. } => None,
        })
        .collect();
    render_missed_update_slot_conflicts(out, request, session, params, &conflicts, &slot_atom);
    let unsatisfied: Vec<(&MissedUpdate, &str, bool)> = missed
        .iter()
        .filter_map(|update| match &update.reason {
            MissedReason::MissingDependency {
                atom,
                backtrack_masked,
            } => Some((update, atom.as_str(), *backtrack_masked)),
            MissedReason::SlotConflict(_) => None,
        })
        .collect();
    if unsatisfied.is_empty() {
        return;
    }
    // --onlydeps: the argument packages are in the graph as nomerge nodes.
    let onlydeps_argument = |cpv: &str| {
        let cp = crate::version::split_cpv(cpv).0;
        request.options.onlydeps && request.targets.iter().any(|atom| atom.cp() == cp)
    };
    let arguments = AtomArguments::new(session, request);
    let available = session.resolver_available(request);
    let ebuilds = session.resolver_ebuilds(request);
    for (update, atom, backtrack_masked) in &unsatisfied {
        // The check_backtrack pass of _show_unsatisfied_dep runs for every
        // update, the backtrack-masked ones included, before the report.
        out.push_str(&session.show_unsatisfied_dep_output(atom));
        if *backtrack_masked {
            continue;
        }
        out.push_str(
            "\n!!! The following update has been skipped due to unsatisfied dependencies:\n\n",
        );
        out.push_str(&slot_atom(&update.cpv));
        out.push_str("\n\n");
        out.push_str(&format!(
            "  selected: {}\n",
            package_repr(
                session,
                &available,
                &update.selected,
                update.selected_installed,
                true
            )
        ));
        out.push_str(&format!(
            "  skipped: {} (see unsatisfied dependency below)\n",
            package_repr(
                session,
                if update.source.is_binary() {
                    &available
                } else {
                    &ebuilds
                },
                &update.cpv,
                false,
                !onlydeps_argument(&update.cpv)
            )
        ));
        let chain = UnsatisfiedParents {
            use_atoms: Vec::new(),
            packages: vec![update.cpv.clone()],
            roots: Vec::new(),
            atom: Some(atom.to_string()),
            installed: Vec::new(),
            set_parent: false,
            ebuild_parents: if update.source.is_binary() {
                Vec::new()
            } else {
                vec![update.cpv.clone()]
            },
            argument_parent: None,
        };
        render_unsatisfied_target(
            out,
            request,
            session,
            params,
            &arguments,
            atom,
            Some(&chain),
        );
        out.push('\n');
    }
    let abbreviated: Vec<&MissedUpdate> = unsatisfied
        .iter()
        .filter(|(_, _, backtrack_masked)| *backtrack_masked)
        .map(|(update, _, _)| *update)
        .collect();
    if !abbreviated.is_empty() {
        out.push_str(
            "\n!!! The following update(s) have been skipped due to unsatisfied dependencies\n\
             !!! triggered by backtracking:\n\n",
        );
        for update in abbreviated {
            out.push_str(&slot_atom(&update.cpv));
            out.push('\n');
        }
    }
}

/// `depgraph._show_missed_update_slot_conflicts` (depgraph.py:1665-1725);
/// `slot_atom` is `str(pkg.slot_atom)` with its ROOT suffix.
fn render_missed_update_slot_conflicts(
    out: &mut String,
    request: &EmergeRequest,
    session: &Session,
    params: &ResolveParams,
    conflicts: &[&crate::slot_conflict::ConflictMissedUpdate],
    slot_atom: &dyn Fn(&str) -> String,
) {
    if conflicts.is_empty() {
        return;
    }
    let indent = "  ";
    let available = session.resolver_available(request);
    // `str(pkg)` and `pkg_use_display(pkg, myopts, modified_use=...)`.
    let with_use = |update: &crate::slot_conflict::ConflictMissedUpdate,
                    package: &crate::depgraph::PackageInstance| {
        let repr = package_repr(
            session,
            &available,
            &package.cpv,
            package.installed,
            !package.installed,
        );
        let metadata = if package.installed {
            session.installed.metadata(&package.cpv)
        } else {
            available.metadata(&package.cpv)
        };
        let use_display = match (metadata, update.packages.get(package)) {
            (Some(metadata), Some(info)) => pkg_use_display_with(
                session,
                params,
                &package.cpv,
                metadata,
                &info.candidate.use_enabled,
                request.options.alphabetical,
            ),
            _ => String::new(),
        };
        (repr, use_display)
    };
    out.push_str(
        "\nWARNING: One or more updates/rebuilds have been skipped due to a dependency conflict:\n\n",
    );
    for update in conflicts {
        out.push_str(&slot_atom(&update.package.cpv));
        out.push_str("\n\n");
        let (repr, use_display) = with_use(update, &update.package);
        out.push_str(&format!("{indent}{repr} {use_display} conflicts with\n"));
        let Some(info) = update.packages.get(&update.package) else {
            continue;
        };
        for entry in &update.parent_atoms {
            match &entry.parent {
                // For PackageArg and AtomArg types, it's redundant to
                // display the atom attribute.
                crate::depgraph::ConflictParent::Argument(
                    argument @ crate::depgraph::ArgumentParent::Atom(_),
                ) => {
                    out.push_str(&format!("{indent}{indent}{}\n", argument.arg()));
                }
                parent => {
                    // Display the specific atom from SetArg or Package types.
                    let (atom, marker) = crate::slot_conflict::format_unmatched_atom(
                        info,
                        &entry.atom,
                        &entry.unevaluated,
                    );
                    let (parent, use_display) = match parent {
                        crate::depgraph::ConflictParent::Package(package) => {
                            with_use(update, package)
                        }
                        crate::depgraph::ConflictParent::Argument(argument) => {
                            (argument.arg(), String::new())
                        }
                    };
                    out.push_str(&format!(
                        "{indent}{indent}{atom} required by {parent} {use_display}\n"
                    ));
                    out.push_str(&format!("{indent}{indent}{marker}\n"));
                }
            }
        }
        out.push('\n');
    }
}

/// The atom arguments of a request by the atom `_select_files` expanded each
/// to: `AtomArg.arg`, as typed. The request's targets are expanded at most
/// once per render, on the first lookup.
struct AtomArguments<'a> {
    session: &'a Session,
    request: &'a EmergeRequest,
    expanded: std::cell::OnceCell<Vec<crate::session_targets::ExpandedTarget>>,
}

impl<'a> AtomArguments<'a> {
    fn new(session: &'a Session, request: &'a EmergeRequest) -> Self {
        Self {
            session,
            request,
            expanded: std::cell::OnceCell::new(),
        }
    }

    /// The atom argument whose expanded atom is `atom`; `None` when no atom
    /// argument expanded to it (a set member or a dependency).
    fn get(&self, atom: &str) -> Option<&str> {
        self.expanded
            .get_or_init(|| {
                self.session
                    .expand_request_targets_with_origin(self.request)
                    .unwrap_or_default()
            })
            .iter()
            .find(|target| target.atom == atom)
            .and_then(|target| target.atom_argument())
    }
}

fn render_unsatisfied_target(
    out: &mut String,
    request: &EmergeRequest,
    session: &Session,
    params: &ResolveParams,
    arguments: &AtomArguments<'_>,
    target: &str,
    unsatisfied: Option<&UnsatisfiedParents>,
) {
    out.push_str(&session.show_unsatisfied_dep_output(target));
    let parent = unsatisfied.and_then(|chain| chain.packages.first().map(String::as_str));
    // `_show_unsatisfied_dep` judges each package by `_pkg_use_enabled`,
    // which includes the USE changes the run recorded: for an argument whose
    // installed match was refused, the change computed for the best ebuild.
    // The packages every report below reads, built once: building them
    // resolves the visibility of every binary package under --usepkg.
    let available = session.resolver_available(request);
    let installed = session.resolver_installed(request);
    let report_params = {
        let params = session.resolve_params(request);
        let recorded = parent
            .is_none()
            .then(|| Atom::parse_with_options(target, SESSION_DEPENDENCY_ATOM_OPTIONS).ok())
            .flatten()
            .and_then(|atom| {
                Resolver::new(&available, &installed, params.clone())
                    .refused_installed_argument_change(&atom)
            });
        match recorded {
            Some((cpv, changes)) => {
                params.with_use_overrides(&crate::depgraph::UseChanges::from([(cpv, changes)]))
            }
            None => params,
        }
    };
    // `_show_unsatisfied_dep`'s `show_missing_use` branch lists the packages
    // a USE change or IUSE would let satisfy the atom.
    // The dependency's `atom.unevaluated_atom` (an argument's atom is its
    // own unevaluated form).
    let unevaluated = unsatisfied
        .and_then(|chain| chain.atom.as_deref())
        .unwrap_or(target);
    let missing_use = unsatisfied.and_then(|_| {
        Resolver::new(&available, &installed, report_params.clone()).missing_use_report(
            target,
            unevaluated,
            parent,
        )
    });
    let requested = target;
    // It names a package's dependency by `atom.unevaluated_atom`, its USE
    // conditionals unbound, an atom argument by the argument as typed
    // (`if isinstance(myparent, AtomArg): xinfo = f'"{myparent}"'`), and
    // "Discard null/ from failed cpv_expand category expansion"
    // (depgraph.py:6504-6516).
    let unevaluated_atom = unsatisfied
        .and_then(|chain| chain.atom.as_deref())
        .unwrap_or(requested);
    let target = if parent.is_none() && unevaluated_atom == requested {
        arguments
            .get(requested)
            .map_or_else(|| requested.to_string(), str::to_string)
    } else {
        unevaluated_atom.to_string()
    }
    .replace("null/", "");
    // `if self._frozen_config.myopts.get("--usepkgonly", False)`: "binary
    // packages" where the porttree is not searched (depgraph.py:7016-7025,
    // 7052-7061); the "built with USE flags" report always says "ebuilds".
    let package_kind = if request.options.usepkgonly {
        "binary packages"
    } else {
        "ebuilds"
    };
    if let Some(candidates) = missing_use {
        out.push_str(&format!(
            "\nemerge: there are no ebuilds built with USE flags to satisfy \"{target}\".\n"
        ));
        out.push_str("!!! One of the following packages is required to complete your request:\n");
        for candidate in candidates {
            out.push_str(&format!(
                "- {}::{} ({})\n",
                candidate.cpv, candidate.repo, candidate.reason
            ));
        }
        render_unsatisfied_parents(out, request, session, params, unsatisfied);
        return;
    }
    // The `masked_packages` branch: every match is masked.
    let masked = {
        let ebuilds = session.resolver_ebuilds(request);
        Resolver::new(&available, &installed, report_params)
            .with_portdb(&ebuilds)
            .masked_report(requested, unevaluated)
    };
    if let Some(candidates) = masked {
        // _show_unsatisfied_dep writes the "\n!!! " lead of this line at
        // writemsg's default noiselevel 0 and the rest at noiselevel=-1, so
        // with --quiet the line starts at "All ebuilds".
        NoiseLimit::from_quiet(request.options.quiet.is_yes()).writemsg(out, "\n!!! ", 0);
        out.push_str(&format!(
            "All {package_kind} that could satisfy \"{target}\" have been masked.\n"
        ));
        out.push_str(
            "!!! One of the following masked packages is required to complete your request:\n",
        );
        render_masked_packages(out, session, &candidates);
        out.push('\n');
        // _show_unsatisfied_dep: when show_masked_packages saw an EAPI mask,
        // the upgrade note, textwrap.wrap(msg, 75), then "\n".
        if candidates.iter().any(|candidate| candidate.eapi_masked) {
            let note = format!(
                "The current version of portage supports EAPI '{}'. You must upgrade to a newer version of portage before EAPI masked packages can be installed.",
                crate::depgraph::PORTAGE_EAPI
            );
            out.push_str(&wrap_words(&note, 75));
            out.push('\n');
        }
        render_unsatisfied_parents(out, request, session, params, unsatisfied);
        out.push_str(MASK_DOCS);
        out.push('\n');
        return;
    }
    out.push_str(&format!(
        "\nemerge: there are no {package_kind} to satisfy \"{target}\".\n"
    ));
    render_unsatisfied_parents(out, request, session, params, unsatisfied);

    if parent.is_some() {
        return;
    }
    if let Some(matches) = misspell_suggestions(request, session, arguments, requested) {
        out.push_str("\nemerge: searching for similar names...");
        match matches.as_slice() {
            [] => out.push_str(" nothing similar found.\n"),
            [single] => out.push_str(&format!("\nemerge: Maybe you meant {single}?\n")),
            _ => out.push_str(&format!(
                "\nemerge: Maybe you meant any of these: {}?\n",
                matches.join(", ")
            )),
        }
    }
}

/// Python `"\n".join(textwrap.wrap(text, width))` for text of single-spaced
/// words, none longer than `width`.
pub(crate) fn wrap_words(text: &str, width: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.len() + 1 + word.len() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    lines.join("\n")
}

/// `depgraph.display_problems`' report of `_masked_installed`, after the
/// missing set atoms: "The following installed packages are masked:", the
/// packages (`show_masked_packages`), `show_mask_docs`, then a blank line.
/// It iterates the set of Package instances, so the packages come in the
/// order of `masked_installed_order`.
/// `_unsatisfied_deps_for_display` of the @selected/@system/@world members
/// `_resolve` kept as their installed package: `_show_unsatisfied_dep` with
/// the SetArg as parent, whose dep chain names the sets
/// (depgraph.py:7095-7107; only an AtomArg parent shows no chain).
fn render_unsatisfied_set_members(
    out: &mut String,
    request: &EmergeRequest,
    session: &Session,
    params: &ResolveParams,
    members: &[crate::session_targets::ExpandedTarget],
) {
    let arguments = AtomArguments::new(session, request);
    for member in members {
        let chain = UnsatisfiedParents {
            use_atoms: Vec::new(),
            packages: Vec::new(),
            roots: member.roots.clone(),
            atom: None,
            installed: Vec::new(),
            set_parent: true,
            ebuild_parents: Vec::new(),
            argument_parent: None,
        };
        render_unsatisfied_target(
            out,
            request,
            session,
            params,
            &arguments,
            &member.atom,
            Some(&chain),
        );
    }
}

fn render_masked_installed(
    out: &mut String,
    session: &Session,
    masked: &[crate::depgraph::MaskedCandidate],
) {
    if masked.is_empty() {
        return;
    }
    out.push_str("\n!!! The following installed packages are masked:\n");
    render_masked_packages(out, session, &masked_installed_order(session, masked));
    out.push_str(MASK_DOCS);
    out.push('\n');
}

/// The order Python iterates `_masked_installed`, a set of installed
/// Package instances: `Package.__hash__` is `hash(self._hash_key)`, and
/// `Package._gen_hash_key` gives an installed package the key
/// `(type_name, root_config.root, cpv, operation, repo_key)` =
/// `("installed", EROOT, cpv, "nomerge", "installed")` (the repo is
/// replaced by type_name for a non-ebuild package).
fn masked_installed_order(
    session: &Session,
    masked: &[crate::depgraph::MaskedCandidate],
) -> Vec<crate::depgraph::MaskedCandidate> {
    use crate::pyset::{PySet, str_hash, tuple_hash};
    let eroot = format!(
        "{}/",
        session.eroot.display().to_string().trim_end_matches('/')
    );
    let mut set = PySet::new();
    for (index, candidate) in masked.iter().enumerate() {
        let hash = tuple_hash(&[
            str_hash("installed"),
            str_hash(&eroot),
            str_hash(&candidate.cpv),
            str_hash("nomerge"),
            str_hash("installed"),
        ]);
        set.add(hash, index);
    }
    set.iter().map(|index| masked[*index].clone()).collect()
}

/// Portage `show_mask_docs` (`_emerge/depgraph.py`).
const MASK_DOCS: &str = "For more information, see the MASKED PACKAGES section in the emerge\n\
                         man page or refer to the Gentoo Handbook.\n";

/// Portage `show_masked_packages`: one `- cpv::repo (masked by: ...)` line
/// per package, and under a `package.mask`ed one the comment above its mask
/// atom (`getmaskingreason`), each comment once.
fn render_masked_packages(
    out: &mut String,
    session: &Session,
    candidates: &[crate::depgraph::MaskedCandidate],
) {
    let mut shown_cpvs = HashSet::new();
    let mut shown_comments = HashSet::new();
    for candidate in candidates {
        let output_cpv = if candidate.repo.is_empty() {
            candidate.cpv.clone()
        } else {
            format!("{}::{}", candidate.cpv, candidate.repo)
        };
        if !shown_cpvs.insert(output_cpv.clone()) {
            continue;
        }
        out.push_str(&format!(
            "- {output_cpv} (masked by: {})\n",
            candidate.reasons.join(", ")
        ));
        if let Some((comment, location)) = candidate
            .mask_atom
            .as_deref()
            .and_then(|atom| package_mask_comment(session, atom, &candidate.repo))
            && !comment.is_empty()
            && shown_comments.insert(comment.clone())
        {
            out.push_str(&format!("{location}:\n{comment}\n"));
        }
    }
}

/// Portage `getmaskingreason(..., return_location=True)`: the `#` lines
/// directly above `mask_atom` (a comment stays attached across consecutive
/// mask lines until a blank line), and the file. It reads the package.mask
/// of each location in reverse order of `locations`: the `profiles`
/// directories of the package's repository's masters and of the repository
/// itself, then `settings.profiles`, then the user config
/// (`locations.reverse()`), and returns the first file holding the atom.
fn package_mask_comment(
    session: &Session,
    mask_atom: &str,
    repo: &str,
) -> Option<(String, String)> {
    let mut locations: Vec<PathBuf> = Vec::new();
    if let Some(config) = session.repos.iter().find(|config| config.name == repo) {
        for master in &config.masters {
            if let Some(master) = session.repos.iter().find(|other| &other.name == master) {
                locations.push(master.location.join("profiles"));
            }
        }
        locations.push(config.location.join("profiles"));
    }
    locations.extend(profile_paths(&session.config_root).unwrap_or_default());
    let custom_profile = session.config_root.join("etc/portage/profile");
    if custom_profile.is_dir() {
        locations.push(custom_profile);
    }
    locations.push(session.config_root.join("etc/portage"));
    locations.reverse();
    let mut files = Vec::new();
    for location in locations {
        let base = location.join("package.mask");
        if base.is_dir() {
            let Ok(read) = std::fs::read_dir(&base) else {
                continue;
            };
            let mut entries: Vec<PathBuf> = read
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| {
                    path.is_file()
                        && !path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with('.') || name.ends_with('~'))
                })
                .collect();
            entries.sort();
            files.extend(entries);
        } else {
            files.push(base);
        }
    }
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut comment = String::new();
        let mut comment_valid: Option<usize> = None;
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                comment.clear();
                comment_valid = None;
            } else if line.starts_with('#') {
                comment.push_str(line);
                comment.push('\n');
                comment_valid = Some(index + 1);
            } else if line == mask_atom {
                if comment_valid != Some(index) {
                    comment.clear();
                }
                return Some((comment, path.display().to_string()));
            } else if let Some(valid) = comment_valid.as_mut() {
                *valid += 1;
            }
        }
    }
    None
}

/// `depgraph._show_unsatisfied_dep`'s `show_req_use` branch: the package
/// `_add_pkg` selected whose REQUIRED_USE does not hold, the constraints that
/// fail (`check_required_use(...).tounicode()`, with the whole expression
/// when that is only part of it), then the dependency chain.
fn render_required_use_unsatisfied(
    out: &mut String,
    request: &EmergeRequest,
    session: &Session,
    params: &ResolveParams,
    cpv: &str,
    unsatisfied: Option<&UnsatisfiedParents>,
    missing_targets: &crate::session_targets::ArgumentProblems,
) {
    let available = session.resolver_available(request);
    let installed = session.resolver_installed(request);
    let resolver = Resolver::new(&available, &installed, params.clone());
    let (Some(metadata), Some(reduced)) = (
        available.metadata(cpv),
        resolver.unsatisfied_required_use(cpv),
    ) else {
        out.push_str(&format!(
            "!!! Dependency resolution failed: {cpv}: REQUIRED_USE not satisfied\n"
        ));
        render_argument_problems(out, request, missing_targets);
        return;
    };
    // xinfo: the dependency's unevaluated atom, or the argument atom.
    let xinfo = unsatisfied
        .and_then(|chain| chain.atom.clone())
        .unwrap_or_else(|| format!("={cpv}"));
    let repo = metadata.repo.as_deref().unwrap_or_default();
    // An argument's own package: `_resolve` reports the failed `_add_pkg`
    // while it runs (need_restart() is false after an unmet REQUIRED_USE),
    // naming `arg.arg` for a SetArg (depgraph.py:5657-5671), the internal
    // `@__auto_slot_operator_replace_installed__` set included.
    let argument_chain = unsatisfied.filter(|chain| chain.packages.is_empty());
    let set_argument = argument_chain.and_then(|chain| match &chain.argument_parent {
        Some(parent @ crate::slot_conflict::ArgumentParent::Set(_)) => Some(parent.arg()),
        _ => None,
    });
    if argument_chain.is_some() {
        match &set_argument {
            Some(set) => out.push_str(&format!(
                "\n\n!!! Problem resolving dependencies for {xinfo} from {set}\n"
            )),
            None => out.push_str(&format!(
                "\n\n!!! Problem resolving dependencies for {xinfo}\n"
            )),
        }
    }
    // display_problems: the missing set atoms come before the
    // _unsatisfied_deps_for_display entries.
    render_argument_problems(out, request, missing_targets);
    out.push_str(&session.show_unsatisfied_dep_output(&xinfo));
    out.push_str(&format!(
        "\n!!! The ebuild selected to satisfy \"{xinfo}\" has unmet requirements.\n"
    ));
    out.push_str(&format!(
        "- {cpv}::{repo} {}\n",
        pkg_use_display(session, params, cpv, metadata, request.options.alphabetical)
    ));
    out.push_str("\n  The following REQUIRED_USE flag constraints are unsatisfied:\n");
    out.push_str(&format!("    {}\n", human_readable_required_use(&reduced)));
    let normalized = metadata
        .deps
        .get("REQUIRED_USE")
        .map(|value| value.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    if reduced != normalized {
        out.push_str(
            "\n  The above constraints are a subset of the following complete expression:\n",
        );
        out.push_str(&format!(
            "    {}\n",
            human_readable_required_use(&normalized)
        ));
    }
    out.push('\n');
    match unsatisfied {
        // `_show_unsatisfied_dep` prints `_get_dep_chain(myparent)` unless
        // myparent is an AtomArg (depgraph.py:7095-7107): a SetArg names
        // itself and the sets and argument above it ("[set]" when it has a
        // parent node, else "[argument]", :6365-6370).
        Some(chain) if chain.packages.is_empty() && set_argument.is_some() => {
            for root in &chain.roots {
                out.push_str(&format!("(dependency required by {root})\n"));
            }
        }
        _ => render_unsatisfied_parents(out, request, session, params, unsatisfied),
    }
}

/// `portage.dep.human_readable_required_use`.
fn human_readable_required_use(required_use: &str) -> String {
    required_use
        .replace("^^", "exactly-one-of")
        .replace("||", "any-of")
        .replace("??", "at-most-one-of")
}

/// `_emerge.UseFlagDisplay.pkg_use_display`: `USE="..."` and one
/// `VAR="..."` group per USE_EXPAND variable the package has flags of
/// (USE_EXPAND_HIDDEN ones left out), enabled flags first, each group by
/// name (or all by name with --alphabetical); forced and masked flags in
/// parentheses, ARCH never shown.
fn pkg_use_display(
    session: &Session,
    params: &ResolveParams,
    cpv: &str,
    metadata: &crate::dbapi::PackageMetadata,
    alphabetical: bool,
) -> String {
    let use_ = params.effective_use_for(cpv, metadata);
    pkg_use_display_with(session, params, cpv, metadata, &use_, alphabetical)
}

/// [`pkg_use_display`] with `modified_use` (`pkg_use_display(pkg, opts,
/// modified_use=...)`) as the enabled flags.
pub(crate) fn pkg_use_display_with(
    session: &Session,
    params: &ResolveParams,
    cpv: &str,
    metadata: &crate::dbapi::PackageMetadata,
    modified_use: &BTreeSet<String>,
    alphabetical: bool,
) -> String {
    let forced = params.forced_flags_for(cpv, metadata);
    let mut use_ = modified_use.clone();
    use_.remove(&session.arch());
    // `pkg.iuse.all`: a frozenset of the flags, IUSE defaults stripped.
    let iuse_all: BTreeSet<String> = metadata
        .iuse
        .iter()
        .map(|flag| flag.trim_start_matches(['+', '-']).to_string())
        .collect();
    let hidden: BTreeSet<String> = session
        .configured_tokens("USE_EXPAND_HIDDEN")
        .into_iter()
        .map(|name| name.to_lowercase())
        .collect();
    // (variable, flag, display name, enabled)
    let mut groups: BTreeMap<String, Vec<(String, String, bool)>> = BTreeMap::new();
    let mut expand_flags: BTreeSet<String> = BTreeSet::new();
    for name in session.configured_tokens("USE_EXPAND") {
        let prefix = format!("{}_", name.to_lowercase());
        let variable = name.to_uppercase();
        for flag in &use_ {
            if let Some(display) = flag.strip_prefix(&prefix) {
                expand_flags.insert(flag.clone());
                groups.entry(variable.clone()).or_default().push((
                    flag.clone(),
                    display.to_string(),
                    true,
                ));
            }
        }
        for flag in &iuse_all {
            if let Some(display) = flag.strip_prefix(&prefix) {
                expand_flags.insert(flag.clone());
                if !use_.contains(flag) {
                    groups.entry(variable.clone()).or_default().push((
                        flag.clone(),
                        display.to_string(),
                        false,
                    ));
                }
            }
        }
    }
    let mut plain: Vec<(String, String, bool)> = use_
        .iter()
        .filter(|flag| !expand_flags.contains(*flag))
        .map(|flag| (flag.clone(), flag.clone(), true))
        .collect();
    plain.extend(
        iuse_all
            .iter()
            .filter(|flag| !use_.contains(*flag) && !expand_flags.contains(*flag))
            .map(|flag| (flag.clone(), flag.clone(), false)),
    );
    let mut displays = Vec::new();
    for (variable, mut flags) in std::iter::once(("USE".to_string(), plain)).chain(groups) {
        if hidden.contains(&variable.to_lowercase()) {
            continue;
        }
        if alphabetical {
            flags.sort_by(|left, right| left.1.cmp(&right.1));
        } else {
            flags.sort_by(|left, right| right.2.cmp(&left.2).then_with(|| left.1.cmp(&right.1)));
        }
        let shown: Vec<String> = flags
            .iter()
            .map(|(flag, display, enabled)| {
                let text = if *enabled {
                    display.clone()
                } else {
                    format!("-{display}")
                };
                if forced.contains(flag) {
                    format!("({text})")
                } else {
                    text
                }
            })
            .collect();
        displays.push(format!("{variable}=\"{}\"", shown.join(" ")));
    }
    displays.join(" ")
}

/// The "(dependency required by ...)" lines `_show_unsatisfied_dep` prints
/// for a dependency of a selected package: each parent package, then the
/// argument that pulled it in. Nothing for an argument atom itself.
fn render_unsatisfied_parents(
    out: &mut String,
    request: &EmergeRequest,
    session: &Session,
    params: &ResolveParams,
    unsatisfied: Option<&UnsatisfiedParents>,
) {
    let Some(chain) = unsatisfied else {
        return;
    };
    if chain.packages.is_empty() && !chain.set_parent {
        return;
    }
    let available = session.resolver_available(request);
    let installed_db = session.resolver_installed(request);
    let resolver = Resolver::new(&available, &installed_db, params.clone());
    let ebuilds = (!chain.ebuild_parents.is_empty()).then(|| session.resolver_ebuilds(request));
    for (index, cpv) in chain.packages.iter().enumerate() {
        let installed = chain.installed.contains(cpv);
        let db = match &ebuilds {
            Some(ebuilds) if chain.ebuild_parents.contains(cpv) => ebuilds,
            _ => &available,
        };
        let metadata = if installed {
            session.installed.metadata(cpv)
        } else {
            db.metadata(cpv)
        };
        let repo = metadata
            .and_then(|metadata| metadata.repo.clone())
            .unwrap_or_default();
        let type_name = if installed {
            "installed"
        } else if metadata.is_some_and(crate::dbapi::PackageMetadata::is_binary) {
            "binary"
        } else {
            "ebuild"
        };
        // `_get_dep_chain(myparent, atom)` appends the flags whose
        // conditionals pull the dependency in (`extract_affecting_use`): for
        // the start node, those around the evaluated unsatisfied atom
        // (`target_atom`); for each parent above it, those around the
        // `patom.unevaluated_atom` it pulled the child through.
        let atom = chain
            .use_atoms
            .get(index)
            .map(|parent| {
                if index == 0 {
                    parent.atom.as_str()
                } else {
                    parent.unevaluated.as_str()
                }
            })
            .or_else(|| (index == 0).then_some(chain.atom.as_deref()).flatten());
        let name = match atom {
            Some(atom) => dep_chain_package_name(&resolver, db, params, cpv, atom, installed),
            None => format!("{cpv}::{repo}"),
        };
        out.push_str(&format!(
            "(dependency required by \"{name}\" [{type_name}])\n"
        ));
    }
    for root in &chain.roots {
        out.push_str(&format!("(dependency required by {root})\n"));
    }
}

/// Portage's depgraph `_show_unsatisfied_dep`: for an argument atom whose
/// category/package exists in no db, the similar names to suggest (unless
/// --misspell-suggestions=n); `None` when no search happens.
fn misspell_suggestions(
    request: &EmergeRequest,
    session: &Session,
    arguments: &AtomArguments<'_>,
    target: &str,
) -> Option<Vec<String>> {
    // `isinstance(myparent, AtomArg)` (depgraph.py:7062-7066): the target
    // is the atom an argument expanded to (`_select_files`).
    if request.options.misspell_suggestions == crate::cli::YesNo::No
        || arguments.get(target).is_none()
    {
        return None;
    }
    let (category, package) = unsatisfied_target_cp(target)?;
    // `_iter_match_pkgs_any` walks the depgraph's `dbs` (the porttree unless
    // --usepkgonly, the bintree under --usepkg, the vartree,
    // depgraph.py:804-830); similar_name_search searches the same trees
    // (:7073-7080).
    let cpvs = session.depgraph_db_cpvs(request);
    if let Some(category) = category.as_deref() {
        let cp = format!("{category}/{package}");
        if cpvs
            .iter()
            .any(|cpv| crate::version::split_cpv(cpv).0 == cp)
        {
            return None;
        }
    }
    Some(Session::similar_package_names(
        cpvs,
        category.as_deref(),
        &package,
    ))
}

/// Python's `textwrap.wrap(text, width)` with its default options: words
/// split on whitespace and after hyphens inside words, whitespace kept inside
/// a line but dropped at line ends, and over-long words chopped.
pub(crate) fn python_textwrap(text: &str, width: usize) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_space = false;
    let chars: Vec<char> = text.chars().collect();
    for (index, &ch) in chars.iter().enumerate() {
        let space = ch.is_whitespace();
        if space != in_space && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        in_space = space;
        current.push(if space { ' ' } else { ch });
        // wordsep_re's hyphenated word (Lib/textwrap.py): `-(?:
        // (?<=%(lt)s{2}-) | (?<=%(lt)s-%(lt)s-)) (?= %(lt)s -? %(lt)s)`,
        // where a letter is `[^\d\W]`, so "alpha-1" stays whole.
        let letter = |at: Option<usize>| {
            at.and_then(|at| chars.get(at))
                .is_some_and(|c| (c.is_alphanumeric() || *c == '_') && !c.is_numeric())
        };
        let hyphen = |at: Option<usize>| at.and_then(|at| chars.get(at)) == Some(&'-');
        let back = |n: usize| index.checked_sub(n);
        let ahead = |n: usize| Some(index + n);
        let hyphen_break = ch == '-'
            && ((letter(back(1)) && letter(back(2)))
                || (letter(back(1)) && hyphen(back(2)) && letter(back(3))))
            && letter(ahead(1))
            && (letter(ahead(2)) || (hyphen(ahead(2)) && letter(ahead(3))));
        if hyphen_break {
            chunks.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks.reverse();
    let mut lines = Vec::new();
    while !chunks.is_empty() {
        let mut line: Vec<String> = Vec::new();
        let mut length = 0;
        if !lines.is_empty() && chunks.last().is_some_and(|chunk| chunk.trim().is_empty()) {
            chunks.pop();
        }
        while let Some(chunk) = chunks.last() {
            let size = chunk.chars().count();
            if length + size > width {
                break;
            }
            length += size;
            line.push(chunks.pop().unwrap_or_default());
        }
        if let Some(chunk) = chunks.last_mut()
            && chunk.chars().count() > width
        {
            let space_left = if width > length { width - length } else { 1 };
            let head: String = chunk.chars().take(space_left).collect();
            let tail: String = chunk.chars().skip(space_left).collect();
            *chunk = tail;
            line.push(head);
        }
        if line.last().is_some_and(|chunk| chunk.trim().is_empty()) {
            line.pop();
        }
        if !line.is_empty() {
            lines.push(line.concat());
        }
    }
    lines
}

/// What `Session::uninstall_arguments` (action_uninstall's argument
/// check) left: the valid atoms, an abort with its stderr text (status 1),
/// or an owner lookup the port does not model.
pub(crate) enum UninstallArguments {
    Atoms(Vec<String>),
    Abort(String),
    Unported,
}

/// The (category, package) of an unsatisfied argument atom; the category is
/// `None` when the argument named no category (Portage's `null/` from a
/// failed `cpv_expand`).
/// Whether action_uninstall hands argument `x` to dep_expand
/// (actions.py:2785-2787): `is_valid_package_atom(x, allow_repo=True) or
/// (ignore_missing_eq and is_valid_package_atom("=" + str(x)))`, the second
/// test with is_valid_package_atom's default allow_repo=False
/// (_emerge/is_valid_package_atom.py:19).
fn uninstall_dep_expands(x: &str, ignore_missing_eq: bool) -> bool {
    crate::atom::is_valid_package_atom(x, true)
        || (ignore_missing_eq && crate::atom::is_valid_package_atom(&format!("={x}"), false))
}

/// depgraph.py `_show_unsatisfied_dep` (:7046-7050, :7080) reads the atom's
/// category and package and treats the `null` category as none; a target
/// that names no category is read as dep_expand reads it
/// ([`crate::atom::dep_expand_null_atom`]).
fn unsatisfied_target_cp(target: &str) -> Option<(Option<String>, String)> {
    let atom = match crate::atom::dep_expand_null_atom(target) {
        Some((_, atom)) => atom,
        None => crate::atom::Atom::parse_with_options(target, crate::atom::DEPENDENCY_ATOM_OPTIONS)
            .ok()?,
    };
    let category = (atom.category != "null").then(|| atom.category.clone());
    Some((category, atom.package))
}

impl Session {
    /// `_show_unsatisfied_dep`'s misspell search: `difflib.get_close_matches`
    /// over the lower-cased category/package names of the installed and
    /// (unless --usepkgonly) ebuild repositories, or over package names alone
    /// when the argument had no category.
    /// The cpvs of the depgraph's package trees (`_filtered_trees[root]
    /// ["dbs"]`, depgraph.py:804-830): the porttree unless --usepkgonly, the
    /// bintree under --usepkg, and the vartree.
    fn depgraph_db_cpvs(&self, request: &EmergeRequest) -> Vec<String> {
        let mut cpvs = self.installed.cpv_all();
        if !request.options.usepkgonly {
            cpvs.extend(self.available.cpv_all());
        }
        if request.options.usepkg {
            cpvs.extend(
                self.binary_candidates(request)
                    .unwrap_or_default()
                    .iter()
                    .map(|candidate| candidate.cpv.clone()),
            );
        }
        cpvs
    }

    fn similar_package_names(
        all_cpv: Vec<String>,
        category: Option<&str>,
        package: &str,
    ) -> Vec<String> {
        let mut orig_cp_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for cpv in all_cpv {
            let cp = crate::version::split_cpv(&cpv).0;
            orig_cp_map.entry(cp.to_lowercase()).or_default().insert(cp);
        }
        let matches: Vec<String> = match category {
            Some(category) => {
                let cp = format!("{category}/{package}").to_lowercase();
                close_matches(&cp, orig_cp_map.keys().map(String::as_str))
            }
            None => {
                let pkg = package.to_lowercase();
                let mut pkg_to_cp: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for (other_cp, originals) in &orig_cp_map {
                    let other_pkg = other_cp.rsplit('/').next().unwrap_or(other_cp);
                    // A direct match differing in nothing but the category
                    // would only repeat the argument: Portage drops it.
                    if other_pkg == pkg
                        && originals
                            .iter()
                            .all(|orig| orig.rsplit('/').next() == Some(package))
                    {
                        continue;
                    }
                    pkg_to_cp
                        .entry(other_pkg.to_string())
                        .or_default()
                        .push(other_cp.clone());
                }
                close_matches(&pkg, pkg_to_cp.keys().map(String::as_str))
                    .into_iter()
                    .flat_map(|key| pkg_to_cp[&key].clone())
                    .collect()
            }
        };
        matches
            .into_iter()
            .flat_map(|cp| orig_cp_map[&cp].iter().cloned().collect::<Vec<_>>())
            .collect()
    }
}

/// Python's `difflib.get_close_matches(word, possibilities)` with its
/// defaults (n=3, cutoff=0.6): the best three by `SequenceMatcher.ratio`,
/// ties broken by the larger string (`heapq.nlargest` on (score, x)).
fn close_matches<'a>(word: &str, possibilities: impl Iterator<Item = &'a str>) -> Vec<String> {
    let word: Vec<char> = word.chars().collect();
    let mut scored: Vec<(f64, String)> = possibilities
        .filter_map(|candidate| {
            let chars: Vec<char> = candidate.chars().collect();
            let total = chars.len() + word.len();
            if total == 0 {
                return None;
            }
            let ratio = 2.0 * matching_characters(&chars, &word) as f64 / total as f64;
            (ratio >= 0.6).then(|| (ratio, candidate.to_string()))
        })
        .collect();
    scored.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| right.1.cmp(&left.1))
    });
    scored.into_iter().take(3).map(|(_, x)| x).collect()
}

/// The total size of `SequenceMatcher(None, a, b).get_matching_blocks()`
/// (no junk; autojunk only applies to sequences of 200+ items, which
/// package names never reach).
pub(crate) fn matching_characters(a: &[char], b: &[char]) -> usize {
    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (j, ch) in b.iter().enumerate() {
        b2j.entry(*ch).or_default().push(j);
    }
    let mut queue = vec![(0, a.len(), 0, b.len())];
    let mut total = 0;
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        // find_longest_match: the longest block, earliest in a, then in b.
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for (i, ch) in a.iter().enumerate().take(ahi).skip(alo) {
            let mut next: HashMap<usize, usize> = HashMap::new();
            for &j in b2j.get(ch).map(Vec::as_slice).unwrap_or_default() {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j
                    .checked_sub(1)
                    .and_then(|p| j2len.get(&p))
                    .copied()
                    .unwrap_or(0)
                    + 1;
                next.insert(j, k);
                if k > bestsize {
                    besti = i + 1 - k;
                    bestj = j + 1 - k;
                    bestsize = k;
                }
            }
            j2len = next;
        }
        if bestsize > 0 {
            total += bestsize;
            if alo < besti && blo < bestj {
                queue.push((alo, besti, blo, bestj));
            }
            if besti + bestsize < ahi && bestj + bestsize < bhi {
                queue.push((besti + bestsize, ahi, bestj + bestsize, bhi));
            }
        }
    }
    total
}

#[cfg(test)]
mod use_string_tests {
    use std::collections::BTreeSet;

    use super::{UseExpandConfig, UseStringConfig, display_use};

    fn set(flags: &[&str]) -> BTreeSet<String> {
        flags.iter().map(|flag| flag.to_string()).collect()
    }

    fn conf(all_flags: bool) -> UseStringConfig {
        UseStringConfig {
            all_flags,
            alphabetical: false,
        }
    }

    fn expand(names: &[&str], hidden: &[&str]) -> UseExpandConfig {
        UseExpandConfig {
            expand: crate::pyset::str_set_order(names),
            hidden: set(hidden),
        }
    }

    // resolver/output_helpers.py `_create_use_string`, as `emerge -p` shows
    // it for a new package and for an upgrade over an installed version.
    #[test]
    fn marks_flags_against_the_previous_version() {
        let none = expand(&[], &[]);
        assert_eq!(
            display_use(
                conf(false),
                &none,
                &set(&["foo", "bar"]),
                &set(&[]),
                &set(&["bar"]),
                None,
                None
            ),
            "USE=\"bar -foo\" "
        );
        let previous = Some((set(&["foo", "bar", "qux"]), set(&["foo", "qux"])));
        let current = set(&["foo", "bar", "baz"]);
        assert_eq!(
            display_use(
                conf(false),
                &none,
                &current,
                &set(&[]),
                &set(&["bar"]),
                previous.clone(),
                None
            ),
            "USE=\"bar* -baz% -foo*\" "
        );
        // --quiet --verbose (or verbosity 3) lists unchanged and removed flags.
        assert_eq!(
            display_use(
                conf(true),
                &none,
                &current,
                &set(&[]),
                &set(&["bar"]),
                previous.clone(),
                None
            ),
            "USE=\"bar* -baz% -foo* (-qux%*)\" "
        );
        // A flag in reinst_flags is shown as under all_flags (:293-316).
        assert_eq!(
            display_use(
                conf(false),
                &none,
                &current,
                &set(&[]),
                &set(&["bar"]),
                previous,
                Some(&set(&["qux"]))
            ),
            "USE=\"bar* -baz% -foo* (-qux%*)\" "
        );
        // An unchanged reinstall shows nothing at verbosity 2.
        let same = Some((set(&["foo"]), set(&["foo"])));
        assert_eq!(
            display_use(
                conf(false),
                &none,
                &set(&["foo"]),
                &set(&[]),
                &set(&["foo"]),
                same,
                None
            ),
            ""
        );
    }

    // Display._display_use / map_to_use_expand (resolver/output.py:156-261):
    // USE_EXPAND flags leave USE for their own upper-cased variable, in
    // sorted variable order, and USE_EXPAND_HIDDEN variables are not shown.
    #[test]
    fn splits_use_expand_variables() {
        let iuse = set(&[
            "test",
            "python_targets_python3_13",
            "python_targets_python3_14",
            "llvm_slot_18",
            "elibc_glibc",
        ]);
        let previous = Some((
            iuse.clone(),
            set(&["python_targets_python3_13", "elibc_glibc"]),
        ));
        let config = expand(&["python_targets", "llvm_slot", "elibc"], &["elibc"]);
        assert_eq!(
            display_use(
                conf(true),
                &config,
                &iuse,
                &set(&["llvm_slot_18"]),
                &set(&["python_targets_python3_13", "elibc_glibc"]),
                previous,
                None
            ),
            "USE=\"-test\" LLVM_SLOT=\"(-18)\" PYTHON_TARGETS=\"python3_13 -python3_14\" "
        );
        // Removed flags stay with their variable: python's `(-jit%)` and
        // `LLVM_SLOT="(-18%)"`.
        let old_iuse = set(&["jit", "llvm_slot_18"]);
        assert_eq!(
            display_use(
                conf(true),
                &expand(&["llvm_slot"], &[]),
                &set(&["ssl"]),
                &set(&[]),
                &set(&["ssl"]),
                Some((old_iuse, set(&[]))),
                None
            ),
            "USE=\"ssl%* (-jit%)\" LLVM_SLOT=\"(-18%)\" "
        );
    }

    // :218-238: a hidden variable is shown when only its flags triggered the
    // --newuse reinstall, and stays hidden when a USE flag did too.
    #[test]
    fn reinstall_flags_unhide_hidden_variables() {
        let config = expand(&["elibc"], &["elibc"]);
        let iuse = set(&["foo", "elibc_glibc", "elibc_musl"]);
        let previous = Some((iuse.clone(), set(&["elibc_musl"])));
        let shown = |reinst: &[&str]| {
            display_use(
                conf(false),
                &config,
                &iuse,
                &set(&[]),
                &set(&["elibc_glibc"]),
                previous.clone(),
                Some(&set(reinst)),
            )
        };
        assert_eq!(
            shown(&["elibc_glibc", "elibc_musl"]),
            "ELIBC=\"glibc* -musl*\" "
        );
        // `foo` is a reinst flag of USE, so it is listed as under all_flags.
        assert_eq!(shown(&["elibc_glibc", "foo"]), "USE=\"-foo\" ");
    }

    // output_helpers.py:249-259 `_alnum_sort_key` compares digit runs as
    // numbers, and --alphabetical (:277-279) keeps that one order for
    // enabled, disabled and removed flags.
    #[test]
    fn sorts_flags_by_alnum_key() {
        let none = expand(&[], &[]);
        let iuse = set(&["a10", "a9", "b", "c"]);
        let previous = Some((set(&["a10", "a9", "b", "c", "aa"]), set(&["a9"])));
        let run = |alphabetical| {
            display_use(
                UseStringConfig {
                    all_flags: true,
                    alphabetical,
                },
                &none,
                &iuse,
                &set(&[]),
                &set(&["a9", "c"]),
                previous.clone(),
                None,
            )
        };
        assert_eq!(run(false), "USE=\"a9 c* -a10 -b (-aa%)\" ");
        assert_eq!(run(true), "USE=\"a9 -a10 (-aa%) -b c*\" ");
    }
}

#[cfg(test)]
mod provided_argument_tests {
    use super::render_provided_arguments;
    use crate::session_targets::{ArgumentProblems, ArgumentRef, ProvidedArgument};

    fn provided(seq: usize, shown: &str, atom: &str, parent: &str) -> ProvidedArgument {
        ProvidedArgument {
            atom: atom.to_string(),
            argument: ArgumentRef {
                seq,
                shown: shown.to_string(),
                parent: parent.to_string(),
            },
        }
    }

    fn render(entries: &[ProvidedArgument]) -> String {
        let mut out = String::new();
        render_provided_arguments(&mut out, entries);
        out
    }

    // depgraph.display_problems' `_pprovided_args` warning
    // (depgraph.py:11348-11391), one atom argument: singular wording, the
    // argument as typed, no world advice.
    #[test]
    fn one_atom_argument_is_singular() {
        assert_eq!(
            render(&[provided(0, "foo", "app-misc/foo", "args")]),
            "\nWARNING: A requested package will not be merged because it is listed in\n\
             package.provided:\n\n  foo pulled in by 'args'\n\n"
        );
        assert_eq!(render(&[]), "");
    }

    // :11361-11365 counts `_pprovided_args` entries, not keys; a SetArg
    // keys by (atom, atom), so the typed atom and the set's atom share one
    // line whose refs are sorted; "selected" adds the advice (:11382-11390).
    #[test]
    fn shared_keys_sort_refs_and_world_adds_advice() {
        let out = render(&[
            provided(0, "app-misc/foo", "app-misc/foo", "args"),
            provided(1, "app-misc/foo", "app-misc/foo", "selected"),
            provided(2, "bar", "dev-libs/bar", "args"),
        ]);
        assert_eq!(
            out,
            "\nWARNING: Requested packages will not be merged because they are listed in\n\
             package.provided:\n\n\
             \x20 app-misc/foo pulled in by 'args', 'selected'\n\
             \x20 bar pulled in by 'args'\n\n\
             This problem can be solved in one of the following ways:\n\n\
             \x20 A) Use emaint to clean offending packages from world (if not installed).\n\
             \x20 B) Uninstall offending packages (cleans them from world).\n\
             \x20 C) Remove offending entries from package.provided.\n\n\
             The best course of action depends on the reason that an offending\n\
             package.provided entry exists.\n\n"
        );
    }

    // `_resolve` returns at a failed argument (depgraph.py:5609-5616), so
    // only the pairs walked before it reach `_pprovided_args`.
    #[test]
    fn failed_argument_stops_the_walk() {
        let mut problems = ArgumentProblems {
            missing: Vec::new(),
            provided: vec![
                provided(0, "a/b", "a/b", "args"),
                provided(2, "c/d", "c/d", "args"),
            ],
        };
        problems.stop_at(1);
        assert_eq!(problems.provided, vec![provided(0, "a/b", "a/b", "args")]);
    }
}

#[cfg(test)]
mod merge_list_display_tests {
    use super::{PackageCounters, old_slot_suffix, slot_suffix};

    fn slot(slot: &str, sub: &str) -> (String, String) {
        (slot.to_string(), sub.to_string())
    }

    // resolver/output.py PackageCounters.__str__: plurals, the detail order
    // (upgrades, downgrades, new, new slots, reinstalls, uninstalls,
    // interactive), uninstalls outside the total, and the fetch-restriction
    // and conflict lines.
    #[test]
    fn package_counters_follow_portage() {
        assert_eq!(
            PackageCounters::default().to_string(),
            "Total: 0 packages, Size of downloads: 0 KiB"
        );
        let counters = PackageCounters {
            new: 1,
            uninst: 1,
            blocks: 1,
            blocks_satisfied: 1,
            ..Default::default()
        };
        assert_eq!(
            counters.to_string(),
            "Total: 1 package (1 new, 1 uninstall), Size of downloads: 0 KiB\n\
             Conflict: 1 block (all satisfied)"
        );
        let counters = PackageCounters {
            upgrades: 2,
            downgrades: 1,
            new: 2,
            newslot: 2,
            reinst: 2,
            interactive: 1,
            restrict_fetch: 2,
            restrict_fetch_satisfied: 1,
            blocks: 2,
            blocks_satisfied: 1,
            totalsize: 1025,
            ..Default::default()
        };
        assert_eq!(
            counters.to_string(),
            "Total: 9 packages (2 upgrades, 1 downgrade, 2 new, 2 in new slots, \
             2 reinstalls, 1 interactive), Size of downloads: 2 KiB\n\
             Fetch Restriction: 2 packages (1 unsatisfied)\n\
             Conflict: 2 blocks (1 unsatisfied)"
        );
    }

    // Display._append_slot / convert_myoldbest at verbosity 3.
    #[test]
    fn slots_follow_append_slot() {
        // Slot 0/0 everywhere: nothing.
        assert_eq!(slot_suffix(false, &slot("0", "0"), &[slot("0", "0")]), "");
        // A new slot always shows, the sub-slot only when it differs.
        assert_eq!(slot_suffix(true, &slot("3", "3"), &[slot("0", "0")]), ":3");
        assert_eq!(
            old_slot_suffix(true, &slot("0", "0"), &slot("3", "3"), &[]),
            ":0"
        );
        // A sub-slot change within the slot shows both sub-slots.
        let old = [slot("0", "1")];
        assert_eq!(slot_suffix(false, &slot("0", "2"), &old), ":0/2");
        assert_eq!(
            old_slot_suffix(false, &old[0], &slot("0", "2"), &old),
            ":0/1"
        );
        // An old version in sub-slot 2 shows the package's equal-to-slot
        // sub-slot too.
        let old = [slot("2", "4")];
        assert_eq!(slot_suffix(false, &slot("2", "2"), &old), ":2/2");
        // Same slot, same sub-slot, not 0: slot only.
        let old = [slot("1", "1")];
        assert_eq!(slot_suffix(false, &slot("1", "1"), &old), ":1");
        assert_eq!(old_slot_suffix(false, &old[0], &slot("1", "1"), &old), ":1");
    }
}

#[cfg(test)]
mod misspell_tests {
    use super::{close_matches, unsatisfied_target_cp};

    // Mirrors Python's difflib.get_close_matches, which Portage's depgraph
    // `_show_unsatisfied_dep` uses for its misspell suggestions.
    #[test]
    fn close_matches_follow_difflib() {
        let names = [
            "net-misc/qux",
            "net-misc/abc",
            "net-misc/libqur",
            "sys-fs/zzz",
        ];
        assert_eq!(
            close_matches("net-misc/qur", names.into_iter()),
            vec!["net-misc/qux", "net-misc/libqur", "net-misc/abc"]
        );
        // Equal scores: the larger string first (heapq.nlargest on (score, x)).
        assert_eq!(
            close_matches("qur", ["qux", "libqur", "qur"].into_iter()),
            vec!["qur", "qux", "libqur"]
        );
        assert!(close_matches("xyzzyq", ["foo"].into_iter()).is_empty());
    }

    #[test]
    fn unsatisfied_target_category() {
        assert_eq!(
            unsatisfied_target_cp("<net-misc/qur-3:1"),
            Some((Some("net-misc".to_string()), "qur".to_string()))
        );
        assert_eq!(
            unsatisfied_target_cp("qur"),
            Some((None, "qur".to_string()))
        );
    }
}

#[cfg(test)]
mod scheduler_background_tests {
    use super::{MergeReport, scheduler_background, status_display_newline};
    use crate::cli::{EmergeOptions, YesNo};

    fn report(scheduled: usize) -> MergeReport {
        MergeReport {
            scheduled,
            ..MergeReport::default()
        }
    }

    // Scheduler._background_mode (Scheduler.py:504-508, 547-553): parallel
    // jobs alone stay in the foreground for a merge list of at most one
    // task; --quiet-build=y and --quiet are background whatever its length.
    #[test]
    fn parallel_jobs_need_two_tasks() {
        let jobs = EmergeOptions {
            jobs: Some(2),
            ..EmergeOptions::default()
        };
        assert!(!scheduler_background(&jobs, &report(0)));
        assert!(!scheduler_background(&jobs, &report(1)));
        assert!(scheduler_background(&jobs, &report(2)));
        let quiet_build = EmergeOptions {
            jobs: Some(2),
            quiet_build: YesNo::Yes,
            ..EmergeOptions::default()
        };
        assert!(scheduler_background(&quiet_build, &report(0)));
        assert!(!scheduler_background(&EmergeOptions::default(), &report(2)));
    }

    // JobStatusDisplay.reset writes its newline only once a non-quiet display
    // was shown (JobStatusDisplay.py:180-182), even for an empty merge list,
    // whose Scheduler._schedule_tasks still calls display() (Scheduler.py:2287).
    #[test]
    fn empty_merge_list_newline() {
        let quiet_build = EmergeOptions {
            quiet_build: YesNo::Yes,
            ..EmergeOptions::default()
        };
        assert_eq!(status_display_newline(&quiet_build, &report(0)), "\n");
        let quiet = EmergeOptions {
            quiet: YesNo::Yes,
            ..EmergeOptions::default()
        };
        assert_eq!(status_display_newline(&quiet, &report(0)), "");
        let jobs = EmergeOptions {
            jobs: Some(2),
            ..EmergeOptions::default()
        };
        assert_eq!(status_display_newline(&jobs, &report(0)), "");
        assert_eq!(
            status_display_newline(&EmergeOptions::default(), &report(0)),
            ""
        );
    }
}

#[cfg(test)]
mod backtracker_tests {
    use super::{BacktrackMask, BacktrackNode, Backtracker, MaskInfo, NodeConfig, RuntimeMask};
    use crate::depgraph::{ArgumentParent, ConflictParent, PackageInstance, UseChanges};

    fn ebuild(cpv: &str) -> RuntimeMask {
        RuntimeMask {
            cpv: cpv.to_string(),
            installed: false,
            source: crate::depgraph::ResolvedPackageSource::Source,
        }
    }

    fn missing(cpv: &str, atom: &str) -> BacktrackMask {
        BacktrackMask {
            mask: ebuild(cpv),
            info: MaskInfo::MissingDependency(Some(atom.to_string())),
        }
    }

    fn conflict(cpv: &str, parents: &[(ConflictParent, &str)]) -> BacktrackMask {
        BacktrackMask {
            mask: ebuild(cpv),
            info: MaskInfo::SlotConflict {
                parent_atoms: parents
                    .iter()
                    .map(|(parent, atom)| (parent.clone(), (*atom).to_string()))
                    .collect(),
                missed_update: crate::slot_conflict::ConflictMissedUpdate {
                    package: PackageInstance {
                        cpv: cpv.to_string(),
                        installed: false,
                    },
                    parent_atoms: Vec::new(),
                    packages: std::collections::BTreeMap::new(),
                },
            },
        }
    }

    fn package(cpv: &str) -> ConflictParent {
        ConflictParent::Package(PackageInstance {
            cpv: cpv.to_string(),
            installed: false,
        })
    }

    fn root() -> BacktrackNode {
        BacktrackNode {
            masks: Vec::new(),
            mask_steps: 0,
            use_changes: UseChanges::new(),
            unstable_keywords: Vec::new(),
            p_mask_changes: Vec::new(),
            license_changes: Vec::new(),
            config: NodeConfig::default(),
        }
    }

    /// Backtracker._add: `node not in self._nodes`, with
    /// `_BacktrackNode.__eq__` comparing the parameters, so two branches that
    /// reach the same runtime_pkg_mask (A then B, B then A) explore it once.
    #[test]
    fn add_drops_a_node_whose_mask_set_another_branch_reached() {
        let mut backtracker = Backtracker::new(root(), 10);
        let first = missing("app-misc/alpha-2", "app-misc/gone");
        let second = missing("app-misc/beta-2", "app-misc/lost");
        let a_then_b = root().with_mask(first.clone()).with_mask(second.clone());
        let b_then_a = root().with_mask(second).with_mask(first);
        backtracker.add(a_then_b, true);
        backtracker.add(b_then_a, true);
        assert!(backtracker.get().is_some());
        assert!(backtracker.get().is_none());

        // Different mask info is a different parameter.
        let mut backtracker = Backtracker::new(root(), 10);
        backtracker.add(
            root().with_mask(missing("app-misc/alpha-2", "app-misc/gone")),
            true,
        );
        backtracker.add(
            root().with_mask(missing("app-misc/alpha-2", "app-misc/other")),
            true,
        );
        assert!(backtracker.get().is_some());
        assert!(backtracker.get().is_some());

        // So are different USE parameters (_feedback_config).
        let mut backtracker = Backtracker::new(root(), 10);
        let mut with_use = root();
        with_use.use_changes.insert(
            "app-misc/beta-1".to_string(),
            [("flag".to_string(), true)].into(),
        );
        backtracker.add(
            root().with_mask(missing("app-misc/alpha-2", "app-misc/gone")),
            true,
        );
        backtracker.add(
            with_use.with_mask(missing("app-misc/alpha-2", "app-misc/gone")),
            true,
        );
        assert!(backtracker.get().is_some());
        assert!(backtracker.get().is_some());

        // And different circular_dependency parameters (BacktrackParameter.
        // __eq__ compares `circular_dependency` first, backtracking.py:63-65).
        let node = |cpv: &str| crate::depgraph::CircularNode {
            cpv: cpv.to_string(),
            installed: false,
        };
        let mut backtracker = Backtracker::new(root(), 10);
        let mut with_cycle = root();
        with_cycle
            .config
            .circular_dependency
            .insert(node("app-misc/a-1"), [node("app-misc/x-1")].into());
        backtracker.add(
            root().with_mask(missing("app-misc/alpha-2", "app-misc/gone")),
            true,
        );
        backtracker.add(
            with_cycle
                .clone()
                .with_mask(missing("app-misc/alpha-2", "app-misc/gone")),
            true,
        );
        // The same cycle reached again is the same parameter.
        backtracker.add(
            with_cycle.with_mask(missing("app-misc/alpha-2", "app-misc/gone")),
            true,
        );
        assert!(backtracker.get().is_some());
        assert!(backtracker.get().is_some());
        assert!(backtracker.get().is_none());

        // And different slot_operator_replace_installed parameters
        // (backtracking.py:73-74).
        let mut backtracker = Backtracker::new(root(), 10);
        let mut with_replace = root();
        with_replace
            .config
            .slot_operator_replace_installed
            .insert("app-misc/a:0".to_string());
        backtracker.add(
            root().with_mask(missing("app-misc/alpha-2", "app-misc/gone")),
            true,
        );
        backtracker.add(
            with_replace.with_mask(missing("app-misc/alpha-2", "app-misc/gone")),
            true,
        );
        assert!(backtracker.get().is_some());
        assert!(backtracker.get().is_some());
    }

    /// "slot conflict" info is a set of (parent, atom) pairs: its order does
    /// not make two parameters differ.
    #[test]
    fn slot_conflict_info_compares_as_a_set() {
        let mut backtracker = Backtracker::new(root(), 10);
        let one = [
            (package("app-misc/top-1"), "=app-misc/mid-2"),
            (
                ConflictParent::Argument(ArgumentParent::Atom("app-misc/top".to_string())),
                "app-misc/mid",
            ),
        ];
        let other = [
            (
                ConflictParent::Argument(ArgumentParent::Atom("app-misc/top".to_string())),
                "app-misc/mid",
            ),
            (package("app-misc/top-1"), "=app-misc/mid-2"),
        ];
        backtracker.add(root().with_mask(conflict("app-misc/mid-1", &one)), true);
        backtracker.add(root().with_mask(conflict("app-misc/mid-1", &other)), true);
        assert!(backtracker.get().is_some());
        assert!(backtracker.get().is_none());
    }

    /// Backtracker._add: nodes deeper than max_depth mask steps are dropped.
    #[test]
    fn add_drops_nodes_past_max_depth() {
        let mut backtracker = Backtracker::new(root(), 1);
        backtracker.add(
            root()
                .with_mask(missing("app-misc/alpha-2", "app-misc/gone"))
                .with_mask(missing("app-misc/beta-2", "app-misc/lost")),
            true,
        );
        assert!(backtracker.get().is_none());
    }

    /// Backtracker._check_runtime_pkg_mask: a "slot conflict" mask is valid
    /// while one of its conflict parents is unmasked (an argument never is
    /// masked), or when it has none; "missing dependency" masks are skipped.
    #[test]
    fn check_runtime_pkg_mask_reverts_conflict_masks_whose_parents_are_masked() {
        let parents = [(package("app-misc/top-1"), "=app-misc/mid-2")];
        let node = root().with_mask(conflict("app-misc/mid-1", &parents));
        assert!(node.runtime_pkg_mask_valid());
        let node = node.with_mask(missing("app-misc/top-1", "app-misc/side"));
        assert!(!node.runtime_pkg_mask_valid());

        let with_argument = [
            (package("app-misc/top-1"), "=app-misc/mid-2"),
            (
                ConflictParent::Argument(ArgumentParent::Atom("app-misc/top".to_string())),
                "=app-misc/mid-2",
            ),
        ];
        let node = root()
            .with_mask(conflict("app-misc/mid-1", &with_argument))
            .with_mask(missing("app-misc/top-1", "app-misc/side"));
        assert!(node.runtime_pkg_mask_valid());

        let node = root()
            .with_mask(conflict("app-misc/mid-1", &[]))
            .with_mask(missing("app-misc/top-1", "app-misc/side"));
        assert!(node.runtime_pkg_mask_valid());

        // runtime_pkg_mask is keyed by Package instance: masking the
        // installed top-1 leaves its ebuild, the conflict parent, unmasked.
        let node = root()
            .with_mask(conflict("app-misc/mid-1", &parents))
            .with_mask(BacktrackMask {
                mask: RuntimeMask {
                    cpv: "app-misc/top-1".to_string(),
                    installed: true,
                    source: crate::depgraph::ResolvedPackageSource::Source,
                },
                info: MaskInfo::MissingDependency(Some("app-misc/side".to_string())),
            });
        assert!(node.runtime_pkg_mask_valid());
    }
}

#[cfg(test)]
mod fake_vartree_tests {
    use super::fake_vartree_view;
    use crate::dbapi::{DbKind, PackageCandidate, PackageIdentity, PackageMetadata, RootRole};

    fn installed(cpv: &str, slot: &str, counter: &str) -> PackageCandidate {
        let mut metadata = PackageMetadata {
            slot: Some(slot.to_string()),
            ..PackageMetadata::default()
        };
        metadata
            .deps
            .insert("COUNTER".to_string(), counter.to_string());
        PackageCandidate::new(
            PackageIdentity::new(cpv, "gentoo", RootRole::Target, DbKind::Installed),
            metadata,
            0,
        )
    }

    fn kept(candidates: &[PackageCandidate]) -> Vec<&str> {
        fake_vartree_view(candidates.iter())
            .into_iter()
            .map(|candidate| candidate.identity.cpv.as_str())
            .collect()
    }

    // _emerge/FakeVartree.py _sync: one installed package per slot atom, the
    // highest COUNTER (PackageVirtualDbapi.cpv_inject replaces the other).
    #[test]
    fn one_installed_package_per_slot_with_the_highest_counter() {
        let low_new = [
            installed("dev-libs/a-1", "0", "2"),
            installed("dev-libs/a-2", "0", "1"),
        ];
        assert_eq!(kept(&low_new), ["dev-libs/a-1"]);
        let high_new = [
            installed("dev-libs/a-1", "0", "1"),
            installed("dev-libs/a-2", "0", "2"),
        ];
        assert_eq!(kept(&high_new), ["dev-libs/a-2"]);
        // Other slots and other packages are kept.
        let slots = [
            installed("dev-libs/a-1", "0", "1"),
            installed("dev-libs/a-2", "2", "2"),
            installed("dev-libs/b-1", "0", "3"),
        ];
        assert_eq!(
            kept(&slots),
            ["dev-libs/a-1", "dev-libs/a-2", "dev-libs/b-1"]
        );
        // A COUNTER tie keeps the cpv `frozenset(cpv_all())` visits last;
        // in {a-1, a-2} that is a-2.
        let tie = [
            installed("dev-libs/a-2", "0", "0"),
            installed("dev-libs/a-1", "0", "0"),
        ];
        assert_eq!(kept(&tie), ["dev-libs/a-2"]);
    }

    // FakeVartree.py:330-367: on a COUNTER tie the later cpv of the root's
    // whole cpv frozenset wins, whatever the versions. With these eight
    // installed packages (COUNTER=0, as ResolverPlayground.py:690 writes),
    // emerge keeps p-1, q-1 and r-1 but s-2 (local_check of `-pv app-misc/p
    // app-misc/q app-misc/r app-misc/s` shows p, q, r as upgrades from 1 and
    // s-2 as a reinstall).
    #[test]
    fn counter_tie_follows_the_whole_vardb_set_order() {
        let cpvs = [
            "app-misc/p-1",
            "app-misc/p-2",
            "app-misc/q-1",
            "app-misc/q-2",
            "app-misc/r-1",
            "app-misc/r-2",
            "app-misc/s-1",
            "app-misc/s-2",
        ];
        let candidates: Vec<_> = cpvs.iter().map(|cpv| installed(cpv, "0", "0")).collect();
        let mut view = kept(&candidates);
        view.sort();
        assert_eq!(
            view,
            [
                "app-misc/p-1",
                "app-misc/q-1",
                "app-misc/r-1",
                "app-misc/s-2"
            ]
        );
        // The order the vardb lists them in doesn't decide it.
        let reversed: Vec<_> = cpvs
            .iter()
            .rev()
            .map(|cpv| installed(cpv, "0", "0"))
            .collect();
        let mut view = kept(&reversed);
        view.sort();
        assert_eq!(
            view,
            [
                "app-misc/p-1",
                "app-misc/q-1",
                "app-misc/r-1",
                "app-misc/s-2"
            ]
        );
    }
}

#[cfg(test)]
mod python_textwrap_tests {
    use super::python_textwrap;

    // Lib/textwrap.py wordsep_re: a hyphen splits a word only between
    // letters (`[^\d\W]`), two before it (or letter-hyphen-letter) and a
    // letter after it, so "alpha-1.ebuild" stays whole and "theseus-trees"
    // does not (vartree.py:2690-2696 wraps such paths at 72).
    #[test]
    fn hyphens_split_only_between_letters() {
        assert_eq!(
            python_textwrap("named 'alpha-1.ebuild' in '/tmp/theseus-trees/x'", 30),
            ["named 'alpha-1.ebuild' in", "'/tmp/theseus-trees/x'"]
        );
        assert_eq!(
            python_textwrap("xxxxxxxx '/tmp/theseus-trees/x'", 21),
            ["xxxxxxxx", "'/tmp/theseus-", "trees/x'"]
        );
        assert_eq!(python_textwrap("a-b-c d", 4), ["a-b-", "c d"]);
        assert_eq!(python_textwrap("ab-1 cd", 4), ["ab-1", "cd"]);
    }
}
