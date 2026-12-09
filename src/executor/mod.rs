//! Runtime execution layer: turning a resolved merge plan into filesystem
//! transactions.
//!
//! The executor is split into focused units rather than one god object:
//! - [`config_protect`]: CONFIG_PROTECT path resolution.
//! - [`merge`]: install-image -> root merge transaction with collision checks.
//! - [`unmerge`]: removing an installed package's recorded files.
//!
//! Process/phase spawning (the bash shell-boundary adapter) is intentionally
//! kept separate from this pure-filesystem logic so the merge/unmerge
//! transactions are fully testable against isolated temp roots.

pub mod async_function;
pub mod cancellation;
#[cfg(unix)]
pub mod collision;
pub mod config_protect;
#[cfg(unix)]
pub mod ebuild_ipc;
pub mod ebuild_sh;
#[cfg(unix)]
pub mod event_loop;
pub mod fetch;
pub mod jobserver;
#[cfg(unix)]
pub mod locks;
pub mod merge;
pub mod mtimedb;
pub mod phase;
#[cfg(unix)]
pub mod phase_query;
pub mod scheduler;
pub mod spawn;
pub mod unmerge;

pub use async_function::{AsyncFunction, AsyncFunctionError};
pub use cancellation::{CancellationReason, CancellationToken};
pub use config_protect::ConfigProtect;
#[cfg(unix)]
pub use ebuild_ipc::{EbuildIpcClient, EbuildIpcDaemon, EbuildIpcError, read_to_eof_bounded};
pub use ebuild_sh::{EBUILD_HELPERS, EbuildSpawner};
#[cfg(unix)]
pub use event_loop::{
    CallbackId,
    Completion,
    CompletionError,
    CompletionOrder,
    FifoEventLoop,
    LoopError,
    RetryError,
    RetryPolicy,
    read_to_eof_async,
    retry,
};
pub use fetch::{FetchError, FetchResult, Fetcher, LocalFetcher, Source, fetch_all, fetch_one};
pub use jobserver::{JobToken, Jobserver, JobserverError};
#[cfg(unix)]
pub use locks::{AdvisoryLock, AsyncAdvisoryLock, AsyncLockState, LockError};
pub use merge::{ContentEntry, MergeError, MergeResult, MergeTransaction};
pub use mtimedb::{
    MtimeDb,
    MtimeDbCommitStatus,
    MtimeDbError,
    MtimeDbLoadStatus,
    ResumeOperation,
    ResumeOptionName,
    ResumeOptionValue,
    ResumeOptions,
    ResumePackageKind,
    ResumeState,
    ResumeTask,
};
pub use phase::{
    BuildDirs,
    Phase,
    PhaseContext,
    PhaseOutcome,
    PhaseSpawner,
    build_phases,
    run_build_phases,
};
#[cfg(unix)]
pub use phase_query::{PhaseQueries, QueryReply};
pub use scheduler::{
    PackagePlan,
    RunMode,
    ScheduleResult,
    ScheduleStop,
    ScheduledTask,
    Scheduler,
    TaskRecord,
    TaskStage,
};
pub use spawn::{CommandSpawner, SpawnResult};
pub use unmerge::{UnmergeError, UnmergeResult, unmerge};
