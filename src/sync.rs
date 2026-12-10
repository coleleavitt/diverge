//! Repository synchronization, ported from `portage.sync`.
//!
//! emerge `--sync` updates a repository from its configured source via a sync
//! backend (rsync, git, webrsync, zipfile, local copy). This module models that with
//! fixed-argument production adapters selected by [`SyncDispatcher`] and an
//! injectable [`SyncBackend`]. [`LocalSync`] keeps tests and local repositories
//! independent of network access.
//!
//! Reference:
//! - `research/portage/lib/portage/sync/syncbase.py`
//! - `research/portage/lib/portage/sync/modules/git/`
//! - `research/portage/lib/portage/sync/modules/rsync/`
//! - `research/portage/lib/portage/sync/modules/webrsync/`
//! - `research/portage/lib/portage/sync/modules/zipfile/`
//! - `research/portage/lib/portage/tests/sync/test_sync_local.py`
//! - `research/portage/lib/portage/tests/sync/test_sync_zipfile.py`

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{File, FileTimes, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use md5::{Digest, Md5};
use sha2::Sha256;
use tokio::io::AsyncReadExt as _;

#[cfg(unix)]
use crate::executor::AdvisoryLock;

/// The sync mechanism for a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncType {
    Rsync,
    Git,
    WebRsync,
    ZipFile,
    Local,
}

/// Integrity policy for an rsync repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RsyncVerification {
    /// Require a clear-signed GLEP 74 top-level Manifest and verify its tree.
    Glep74,
}

/// Signed Git object required before a fetched tree can become active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitSignatureVerification {
    /// Verify the signature embedded in the checked-out HEAD commit.
    HeadCommit,
    /// Check out and verify the named annotated tag.
    Tag(String),
}

/// Numeric identity used for repository synchronization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncUser {
    pub uid: u32,
    pub gid: u32,
}

impl SyncUser {
    pub const fn new(uid: u32, gid: u32) -> Self {
        Self { uid, gid }
    }
}

#[derive(Debug, Clone)]
struct RevisionHistoryConfig {
    directory: PathBuf,
    limit: usize,
}

#[derive(Debug, Clone)]
struct RcuConfig {
    store: PathBuf,
    generations: usize,
}

/// Ordered webrsync or zipfile mirrors and their bounded retry delay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorConfig {
    uris: Vec<String>,
    initial_backoff: Duration,
    max_backoff: Duration,
}

impl MirrorConfig {
    pub fn new<I, S>(uris: I) -> Result<Self, SyncError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let uris = uris.into_iter().map(Into::into).collect::<Vec<_>>();
        if uris.is_empty()
            || uris.iter().any(|uri| {
                uri.is_empty()
                    || uri.chars().any(char::is_whitespace)
                    || uri.chars().any(char::is_control)
            })
        {
            return Err(SyncError::InvalidConfig(
                "sync mirrors must be non-empty URI values without whitespace".to_string(),
            ));
        }
        Ok(Self {
            uris,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        })
    }

    pub fn with_backoff(mut self, initial: Duration, maximum: Duration) -> Self {
        self.initial_backoff = initial.min(maximum);
        self.max_backoff = maximum;
        self
    }

    fn delay_after(&self, failed_mirror: usize) -> Duration {
        let multiplier = 1_u32
            .checked_shl(failed_mirror.min(31) as u32)
            .unwrap_or(u32::MAX);
        self.initial_backoff
            .saturating_mul(multiplier)
            .min(self.max_backoff)
    }
}

/// A normalized OpenPGP v4 or v5 fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OpenPgpFingerprint(String);

impl OpenPgpFingerprint {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for OpenPgpFingerprint {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for OpenPgpFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for OpenPgpFingerprint {
    type Err = SyncError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if !matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(SyncError::InvalidConfig(format!(
                "invalid OpenPGP fingerprint: {value:?}"
            )));
        }
        Ok(Self(value.to_ascii_uppercase()))
    }
}

/// Explicit source used to refresh only configured OpenPGP identities or keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenPgpRefreshSource {
    Wkd { identities: Vec<String> },
    Keyserver { uri: String },
}

/// Bounded fixed-argument OpenPGP key refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPgpRefreshPolicy {
    source: OpenPgpRefreshSource,
    command: PathBuf,
    retries: u32,
    timeout: Duration,
}

impl OpenPgpRefreshPolicy {
    pub fn wkd<I, S>(identities: I) -> Result<Self, SyncError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let identities = identities.into_iter().map(Into::into).collect::<Vec<_>>();
        if identities.is_empty()
            || identities.iter().any(|identity| {
                identity.starts_with('-')
                    || !identity.contains('@')
                    || identity.chars().any(char::is_whitespace)
                    || identity.chars().any(char::is_control)
            })
        {
            return Err(SyncError::InvalidConfig(
                "WKD refresh requires explicit email identities without whitespace or control characters"
                    .to_string(),
            ));
        }
        Ok(Self::new(OpenPgpRefreshSource::Wkd { identities }))
    }

    pub fn keyserver(uri: impl Into<String>) -> Result<Self, SyncError> {
        let uri = uri.into();
        if uri.is_empty()
            || uri.starts_with('-')
            || uri.chars().any(char::is_whitespace)
            || uri.chars().any(char::is_control)
        {
            return Err(SyncError::InvalidConfig(
                "OpenPGP keyserver URI is empty or unsafe".to_string(),
            ));
        }
        Ok(Self::new(OpenPgpRefreshSource::Keyserver { uri }))
    }

    fn new(source: OpenPgpRefreshSource) -> Self {
        Self {
            source,
            command: PathBuf::from("gpg"),
            retries: 0,
            timeout: Duration::from_secs(30),
        }
    }

    /// Overrides the GnuPG-compatible refresh executable for a fixed local adapter.
    pub fn with_command(mut self, command: impl Into<PathBuf>) -> Self {
        self.command = command.into();
        self
    }

    /// Retries refresh this many times after the first attempt.
    pub fn with_retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    /// Sets the wall-clock limit for each refresh attempt.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn validate(&self) -> Result<(), SyncError> {
        if self.command.as_os_str().is_empty() {
            return Err(SyncError::InvalidConfig(
                "OpenPGP refresh command path is empty".to_string(),
            ));
        }
        if self.retries > 32 {
            return Err(SyncError::InvalidConfig(
                "OpenPGP refresh retries must not exceed 32".to_string(),
            ));
        }
        if self.timeout.is_zero() || self.timeout > Duration::from_secs(600) {
            return Err(SyncError::InvalidConfig(
                "OpenPGP refresh timeout must be between 1 nanosecond and 10 minutes".to_string(),
            ));
        }
        Ok(())
    }
}

/// Fail-closed policy for signed repository updates.
///
/// Revoked and expired keys or signatures are always rejected. Repository
/// timestamps are required and compared with the persisted last-known-good
/// record to prevent rollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPgpPolicy {
    trusted_fingerprints: BTreeSet<OpenPgpFingerprint>,
    trust_imported_keys: bool,
    state_directory: PathBuf,
    max_signature_age: Option<Duration>,
    max_timestamp_age: Option<Duration>,
    future_skew: Duration,
    refresh: Option<OpenPgpRefreshPolicy>,
}

impl OpenPgpPolicy {
    pub fn new<I, S>(
        trusted_fingerprints: I,
        state_directory: impl Into<PathBuf>,
    ) -> Result<Self, SyncError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let trusted_fingerprints = trusted_fingerprints
            .into_iter()
            .map(|value| value.as_ref().parse())
            .collect::<Result<BTreeSet<_>, _>>()?;
        if trusted_fingerprints.is_empty() {
            return Err(SyncError::InvalidConfig(
                "OpenPGP policy requires at least one trusted fingerprint".to_string(),
            ));
        }
        let state_directory = state_directory.into();
        validate_auxiliary_path(&state_directory, "OpenPGP state directory")?;
        Ok(Self {
            trusted_fingerprints,
            trust_imported_keys: false,
            state_directory,
            max_signature_age: None,
            max_timestamp_age: None,
            future_skew: Duration::from_secs(5 * 60),
            refresh: None,
        })
    }

    /// Trusts valid signatures made by keys from the configured isolated key file.
    ///
    /// This matches Portage's `sync-openpgp-key-path` behavior. The verification
    /// keyring is created for one sync and automatic key retrieval is disabled.
    pub fn from_imported_keys(state_directory: impl Into<PathBuf>) -> Result<Self, SyncError> {
        let state_directory = state_directory.into();
        validate_auxiliary_path(&state_directory, "OpenPGP state directory")?;
        Ok(Self {
            trusted_fingerprints: BTreeSet::new(),
            trust_imported_keys: true,
            state_directory,
            max_signature_age: None,
            max_timestamp_age: None,
            future_skew: Duration::from_secs(5 * 60),
            refresh: None,
        })
    }

    pub fn with_max_signature_age(mut self, age: Duration) -> Self {
        self.max_signature_age = Some(age);
        self
    }

    pub fn with_max_timestamp_age(mut self, age: Duration) -> Self {
        self.max_timestamp_age = Some(age);
        self
    }

    pub fn with_future_skew(mut self, skew: Duration) -> Self {
        self.future_skew = skew;
        self
    }

    pub fn with_refresh(mut self, refresh: OpenPgpRefreshPolicy) -> Self {
        self.refresh = Some(refresh);
        self
    }

    fn validate(&self) -> Result<(), SyncError> {
        if self.trust_imported_keys && self.refresh.is_some() {
            return Err(SyncError::InvalidConfig(
                "OpenPGP key refresh requires explicit trusted fingerprints".to_string(),
            ));
        }
        if self.max_signature_age.is_some_and(|age| age.is_zero()) {
            return Err(SyncError::InvalidConfig(
                "maximum OpenPGP signature age must be greater than zero".to_string(),
            ));
        }
        if self.max_timestamp_age.is_some_and(|age| age.is_zero()) {
            return Err(SyncError::InvalidConfig(
                "maximum repository timestamp age must be greater than zero".to_string(),
            ));
        }
        if self.future_skew > Duration::from_secs(24 * 60 * 60) {
            return Err(SyncError::InvalidConfig(
                "repository future timestamp tolerance must not exceed one day".to_string(),
            ));
        }
        if let Some(refresh) = &self.refresh {
            refresh.validate()?;
        }
        Ok(())
    }
}

impl FromStr for SyncType {
    type Err = SyncError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "rsync" => Ok(Self::Rsync),
            "git" => Ok(Self::Git),
            "webrsync" => Ok(Self::WebRsync),
            "zipfile" => Ok(Self::ZipFile),
            "local" => Ok(Self::Local),
            "" => Err(SyncError::InvalidConfig("missing sync-type".to_string())),
            value => Err(SyncError::UnsupportedType(value.to_string())),
        }
    }
}

/// A repository's sync configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncConfig {
    /// The repository name.
    pub name: String,
    /// The on-disk location to sync into.
    pub location: PathBuf,
    /// The source URI (an rsync URL, git remote, or local path).
    pub uri: String,
    pub sync_type: SyncType,
}

impl SyncConfig {
    /// Rejects incomplete repository configuration before a backend mutates
    /// the destination or starts a process.
    pub fn validate(&self) -> Result<(), SyncError> {
        if self.name.trim().is_empty()
            || !self
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"+_.-".contains(&byte))
        {
            return Err(SyncError::InvalidConfig(
                "repository name must contain only ASCII letters, digits, '+', '_', '.', or '-'"
                    .to_string(),
            ));
        }
        if self.location.as_os_str().is_empty() {
            return Err(SyncError::InvalidConfig(
                "missing repository location".to_string(),
            ));
        }
        if !self.location.is_absolute()
            || self.location.parent().is_none()
            || self.location.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            })
        {
            return Err(SyncError::InvalidConfig(format!(
                "repository location must be a normalized absolute path below the filesystem root: {}",
                self.location.display()
            )));
        }
        if self.uri.trim().is_empty() {
            return Err(SyncError::InvalidConfig("missing sync-uri".to_string()));
        }
        Ok(())
    }
}

/// Runtime controls supplied by the repos.conf/session layer to a configured
/// dispatcher. The unit [`SyncDispatcher`] keeps its compatibility defaults.
#[derive(Debug, Clone)]
pub struct SyncOptions {
    openpgp_key: Option<PathBuf>,
    openpgp_policy: Option<OpenPgpPolicy>,
    rsync_verification: Option<RsyncVerification>,
    git_signature_verification: Option<GitSignatureVerification>,
    mirrors: Option<MirrorConfig>,
    post_sync_config_root: Option<PathBuf>,
    hooks_only_on_change: bool,
    submodules: Vec<crate::cli::SyncSubmodule>,
    repository_umask: u32,
    sync_user: Option<SyncUser>,
    volatile: bool,
    git_depth: u32,
    git_command: PathBuf,
    revision_history: Option<RevisionHistoryConfig>,
    rcu: Option<RcuConfig>,
    webrsync_command: PathBuf,
    retries: u32,
    timeout: Duration,
    zip_max_archive_bytes: u64,
    zip_max_entries: usize,
    zip_max_extracted_bytes: u64,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            openpgp_key: None,
            openpgp_policy: None,
            rsync_verification: None,
            git_signature_verification: None,
            mirrors: None,
            post_sync_config_root: None,
            hooks_only_on_change: false,
            submodules: Vec::new(),
            repository_umask: 0o022,
            sync_user: None,
            volatile: false,
            git_depth: 1,
            git_command: PathBuf::from("git"),
            revision_history: None,
            rcu: None,
            webrsync_command: PathBuf::from("emerge-webrsync"),
            retries: 0,
            timeout: Duration::from_secs(180),
            zip_max_archive_bytes: 1024 * 1024 * 1024,
            zip_max_entries: 500_000,
            zip_max_extracted_bytes: 8 * 1024 * 1024 * 1024,
        }
    }
}

impl SyncOptions {
    fn validate(&self) -> Result<(), SyncError> {
        if self.repository_umask > 0o777 {
            return Err(SyncError::InvalidConfig(format!(
                "sync-umask is outside 0000..0777: {:o}",
                self.repository_umask
            )));
        }
        if self.webrsync_command.as_os_str().is_empty() {
            return Err(SyncError::InvalidConfig(
                "webrsync command path is empty".to_string(),
            ));
        }
        if self.git_command.as_os_str().is_empty() {
            return Err(SyncError::InvalidConfig(
                "git command path is empty".to_string(),
            ));
        }
        if let Some(history) = &self.revision_history {
            validate_auxiliary_path(&history.directory, "revision history directory")?;
            if !(1..=1024).contains(&history.limit) {
                return Err(SyncError::InvalidConfig(
                    "revision history limit must be between 1 and 1024".to_string(),
                ));
            }
        }
        if let Some(rcu) = &self.rcu {
            validate_auxiliary_path(&rcu.store, "sync RCU store")?;
            if !(2..=1024).contains(&rcu.generations) {
                return Err(SyncError::InvalidConfig(
                    "sync RCU generations must be between 2 and 1024".to_string(),
                ));
            }
        }
        if let Some(policy) = &self.openpgp_policy {
            if self.openpgp_key.is_none() {
                return Err(SyncError::InvalidConfig(
                    "OpenPGP policy requires an explicit key file".to_string(),
                ));
            }
            policy.validate()?;
            validate_openpgp_key(self)?;
        }
        validate_sync_user(self.sync_user)?;
        Ok(())
    }

    /// Requires detached OpenPGP verification with the supplied public key.
    pub fn with_openpgp_key(mut self, path: impl Into<PathBuf>) -> Self {
        self.openpgp_key = Some(path.into());
        self
    }

    /// Applies trusted signer, freshness, refresh, and replay policy to signed syncs.
    pub fn with_openpgp_policy(mut self, policy: OpenPgpPolicy) -> Self {
        self.openpgp_policy = Some(policy);
        self
    }

    /// Bounds zip and webrsync snapshot resources before activation.
    pub fn with_zip_limits(
        mut self,
        max_archive_bytes: u64,
        max_entries: usize,
        max_extracted_bytes: u64,
    ) -> Self {
        self.zip_max_archive_bytes = max_archive_bytes;
        self.zip_max_entries = max_entries;
        self.zip_max_extracted_bytes = max_extracted_bytes;
        self
    }

    /// Requires the selected rsync repository integrity policy.
    pub fn with_rsync_verification(mut self, verification: RsyncVerification) -> Self {
        self.rsync_verification = Some(verification);
        self
    }

    /// Requires the selected signed Git object before activation.
    pub fn with_git_signature_verification(
        mut self,
        verification: GitSignatureVerification,
    ) -> Self {
        self.git_signature_verification = Some(verification);
        self
    }

    /// Supplies ordered mirrors for webrsync fallback.
    pub fn with_mirrors(mut self, mirrors: MirrorConfig) -> Self {
        self.mirrors = Some(mirrors);
        self
    }

    /// Enables executable hooks below `<config-root>/etc/portage` for explicit
    /// repository and global post-sync dispatch.
    pub fn with_post_sync_hooks(mut self, config_root: impl Into<PathBuf>) -> Self {
        self.post_sync_config_root = Some(config_root.into());
        self
    }

    /// Runs hooks only when repository contents changed.
    pub fn with_hooks_only_on_change(mut self, enabled: bool) -> Self {
        self.hooks_only_on_change = enabled;
        self
    }

    /// Restricts rsync to Portage's selected `--sync-submodule` paths.
    pub fn with_submodules(
        mut self,
        submodules: impl IntoIterator<Item = crate::cli::SyncSubmodule>,
    ) -> Self {
        self.submodules = submodules.into_iter().collect();
        self
    }

    /// Sets the mode mask used for the repository root and spawned sync tools.
    pub fn with_repository_umask(mut self, umask: u32) -> Self {
        self.repository_umask = umask;
        self
    }

    /// Runs sync tools as this numeric identity and owns activated trees with it.
    pub fn with_sync_user(mut self, user: SyncUser) -> Self {
        self.sync_user = Some(user);
        self
    }

    /// Preserves local Git worktree changes when updating a user-managed repository.
    pub fn with_volatile(mut self, enabled: bool) -> Self {
        self.volatile = enabled;
        self
    }

    /// Whether the repository is volatile (`RepoConfig.volatile`).
    pub fn is_volatile(&self) -> bool {
        self.volatile
    }

    /// Sets clone/fetch depth. Zero requests complete Git history.
    pub fn with_git_depth(mut self, depth: u32) -> Self {
        self.git_depth = depth;
        self
    }

    /// Overrides the Git executable, primarily for fixed local test adapters.
    pub fn with_git_command(mut self, command: impl Into<PathBuf>) -> Self {
        self.git_command = command.into();
        self
    }

    /// Records newest-first repository revisions in a bounded per-repo file.
    pub fn with_revision_history(mut self, directory: impl Into<PathBuf>, limit: usize) -> Self {
        self.revision_history = Some(RevisionHistoryConfig {
            directory: directory.into(),
            limit,
        });
        self
    }

    /// Activates immutable repository generations through an atomic latest symlink.
    pub fn with_rcu_generations(mut self, store: impl Into<PathBuf>, generations: usize) -> Self {
        self.rcu = Some(RcuConfig {
            store: store.into(),
            generations,
        });
        self
    }

    /// Overrides the webrsync helper executable, primarily for local adapters.
    pub fn with_webrsync_command(mut self, command: impl Into<PathBuf>) -> Self {
        self.webrsync_command = command.into();
        self
    }

    /// Retries transfer commands this many times after the first attempt.
    pub fn with_retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    /// Sets the wall-clock limit for each spawned command.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// The outcome of a sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    /// True when the local tree changed.
    pub updated: bool,
    /// Files written/updated (relative paths), for reporting/tests.
    pub changed_files: Vec<String>,
}

/// Error raised during a sync.
#[derive(Debug)]
pub enum SyncError {
    /// A required repository setting is absent or malformed.
    InvalidConfig(String),
    /// The configured sync type has no installed backend.
    UnsupportedType(String),
    /// The configured source does not exist.
    SourceMissing(String),
    /// Another process currently owns this repository's sync lock.
    Locked {
        path: PathBuf,
        holder: String,
    },
    /// The requested sync identity cannot be selected safely.
    Privilege(String),
    /// A subprocess exited unsuccessfully.
    CommandFailed {
        command: String,
        code: Option<i32>,
        signal: Option<i32>,
        attempts: u32,
        stderr: String,
    },
    /// A subprocess exceeded its configured wall-clock timeout.
    CommandTimedOut {
        command: String,
        timeout: Duration,
        attempts: u32,
    },
    /// Requested cryptographic or digest verification could not be completed.
    Verification(String),
    /// A signed candidate is stale, from the future, or replays older state.
    Freshness(String),
    /// A snapshot archive contained an entry that cannot be extracted safely.
    UnsafeArchive(String),
    Io(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) => write!(f, "invalid sync config: {message}"),
            Self::UnsupportedType(value) => write!(f, "unsupported sync-type: '{value}'"),
            Self::SourceMissing(s) => write!(f, "sync source missing: '{s}'"),
            Self::Locked { path, holder } => {
                write!(
                    f,
                    "repository sync lock is held at {}: {holder}",
                    path.display()
                )
            }
            Self::Privilege(message) => write!(f, "sync privilege error: {message}"),
            Self::CommandFailed {
                command,
                code,
                signal,
                attempts,
                stderr,
            } => {
                write!(f, "{command} failed")?;
                if let Some(code) = code {
                    write!(f, " with exit status {code}")?;
                    if let Some(detail) = command_exit_detail(command, *code) {
                        write!(f, " ({detail})")?;
                    }
                } else if let Some(signal) = signal {
                    write!(f, " from signal {signal}")?;
                }
                if *attempts > 1 {
                    write!(f, " after {attempts} attempts")?;
                }
                if !stderr.is_empty() {
                    write!(f, ": {stderr}")?;
                }
                Ok(())
            }
            Self::CommandTimedOut {
                command,
                timeout,
                attempts,
            } => write!(
                f,
                "{command} timed out after {timeout:?} on attempt {attempts}"
            ),
            Self::Verification(message) => write!(f, "sync verification failed: {message}"),
            Self::Freshness(message) => write!(f, "sync freshness check failed: {message}"),
            Self::UnsafeArchive(message) => write!(f, "unsafe sync archive: {message}"),
            Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SyncError {}

fn run_command(
    make_command: impl FnMut() -> Result<Command, SyncError>,
    context: &str,
    options: &SyncOptions,
    retry: bool,
) -> Result<(), SyncError> {
    let attempts = if retry {
        options.retries.saturating_add(1)
    } else {
        1
    };
    let mut make_command = make_command;
    let mut last_error = None;
    for attempt in 1..=attempts {
        let mut command = make_command()?;
        configure_sync_command(&mut command, options)?;
        set_command_umask(&mut command, options.repository_umask);
        match run_command_once(command, context, options.timeout, attempt) {
            Ok(()) => return Ok(()),
            Err(error @ (SyncError::CommandFailed { .. } | SyncError::CommandTimedOut { .. })) => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("at least one command attempt"))
}

fn validate_auxiliary_path(path: &Path, label: &str) -> Result<(), SyncError> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        return Err(SyncError::InvalidConfig(format!(
            "{label} must be a normalized absolute path below the filesystem root: {}",
            path.display()
        )));
    }
    Ok(())
}

fn read_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, SyncError> {
    let file =
        File::open(path).map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?;
    if bytes.len() > max_bytes {
        return Err(SyncError::Io(format!(
            "{} exceeds the {max_bytes}-byte limit",
            path.display()
        )));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn apply_path_identity(path: &Path, options: &SyncOptions) -> Result<(), SyncError> {
    use std::os::unix::fs::{chown, lchown};

    let Some(user) = options.sync_user else {
        return Ok(());
    };
    validate_sync_user(Some(user))?;
    if user == effective_ids() {
        return Ok(());
    }
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?;
    let result = if metadata.file_type().is_symlink() {
        lchown(path, Some(user.uid), Some(user.gid))
    } else {
        chown(path, Some(user.uid), Some(user.gid))
    };
    result.map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))
}

#[cfg(not(unix))]
fn apply_path_identity(_path: &Path, options: &SyncOptions) -> Result<(), SyncError> {
    validate_sync_user(options.sync_user)
}

fn apply_tree_identity(path: &Path, options: &SyncOptions) -> Result<(), SyncError> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        for entry in std::fs::read_dir(path)
            .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?
        {
            let entry =
                entry.map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?;
            apply_tree_identity(&entry.path(), options)?;
        }
    }
    apply_path_identity(path, options)
}

#[cfg(unix)]
fn effective_ids() -> SyncUser {
    unsafe extern "C" {
        fn geteuid() -> u32;
        fn getegid() -> u32;
    }

    // SAFETY: geteuid/getegid have no arguments and no failure mode.
    let (uid, gid) = unsafe { (geteuid(), getegid()) };
    SyncUser { uid, gid }
}

#[cfg(unix)]
fn validate_sync_user(user: Option<SyncUser>) -> Result<(), SyncError> {
    let Some(user) = user else {
        return Ok(());
    };
    let current = effective_ids();
    if current.uid != 0 && user != current {
        return Err(SyncError::Privilege(format!(
            "cannot change uid {} gid {} to uid {} gid {} without root privileges",
            current.uid, current.gid, user.uid, user.gid
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_sync_user(user: Option<SyncUser>) -> Result<(), SyncError> {
    if let Some(user) = user {
        return Err(SyncError::Privilege(format!(
            "cannot select uid {} gid {} on this platform",
            user.uid, user.gid
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn configure_sync_command(command: &mut Command, options: &SyncOptions) -> Result<(), SyncError> {
    use std::os::unix::process::CommandExt;

    validate_sync_user(options.sync_user)?;
    let Some(user) = options.sync_user else {
        return Ok(());
    };
    if user != effective_ids() {
        command.gid(user.gid).uid(user.uid);
        command
            .env("HOME", "/")
            .env("USER", user.uid.to_string())
            .env("LOGNAME", user.uid.to_string());
    }
    Ok(())
}

#[cfg(not(unix))]
fn configure_sync_command(_command: &mut Command, options: &SyncOptions) -> Result<(), SyncError> {
    validate_sync_user(options.sync_user)
}

#[cfg(unix)]
fn set_command_umask(command: &mut Command, mask: u32) {
    use std::os::raw::c_uint;
    use std::os::unix::process::CommandExt;

    unsafe extern "C" {
        fn umask(mask: c_uint) -> c_uint;
    }
    // SAFETY: `umask` is async-signal-safe and the closure captures only a value.
    unsafe {
        command.pre_exec(move || {
            umask(mask as c_uint);
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn set_command_umask(_command: &mut Command, _mask: u32) {}

fn run_command_once(
    command: Command,
    context: &str,
    timeout: Duration,
    attempt: u32,
) -> Result<(), SyncError> {
    run_command_once_with_stdout(command, context, timeout, attempt, Stdio::null())
}

fn run_command_once_with_stdout(
    command: Command,
    context: &str,
    timeout: Duration,
    attempt: u32,
    stdout: Stdio,
) -> Result<(), SyncError> {
    run_command_once_capture_stderr(command, context, timeout, attempt, stdout).map(drop)
}

fn run_command_once_capture_stderr(
    mut command: Command,
    context: &str,
    timeout: Duration,
    attempt: u32,
    stdout: Stdio,
) -> Result<Vec<u8>, SyncError> {
    isolate_process_group(&mut command);
    command.stdout(stdout).stderr(Stdio::piped());
    let (status, stderr) = crate::runtime::block_on(async {
        let mut child = {
            let _runtime = crate::runtime::handle().enter();
            tokio::process::Command::from(command).spawn()
        }
        .map_err(|e| SyncError::Io(format!("{context}: {e}")))?;
        let mut stderr = child.stderr.take().expect("stderr was piped");
        let read_stderr = async move {
            let mut bytes = Vec::new();
            let mut buffer = [0_u8; 16 * 1024];
            while let Ok(read) = stderr.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                let retain = (1024 * 1024_usize).saturating_sub(bytes.len()).min(read);
                bytes.extend_from_slice(&buffer[..retain]);
            }
            bytes
        };
        let wait = async {
            match tokio::time::timeout(timeout, child.wait()).await {
                Ok(Ok(status)) => Ok(Some(status)),
                Ok(Err(error)) => {
                    terminate_command(&mut child).await;
                    Err(SyncError::Io(format!("{context}: {error}")))
                }
                Err(_elapsed) => {
                    terminate_command(&mut child).await;
                    Ok(None)
                }
            }
        };
        let (status, stderr) = crate::runtime::join(wait, read_stderr).await;
        Ok::<_, SyncError>((status?, stderr))
    })?;
    let Some(status) = status else {
        return Err(SyncError::CommandTimedOut {
            command: context.to_string(),
            timeout,
            attempts: attempt,
        });
    };
    if status.success() {
        Ok(stderr)
    } else {
        Err(SyncError::CommandFailed {
            command: context.to_string(),
            code: status.code(),
            signal: exit_signal(&status),
            attempts: attempt,
            stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        })
    }
}

#[cfg(unix)]
fn isolate_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn isolate_process_group(_command: &mut Command) {}

#[cfg(unix)]
async fn terminate_command(child: &mut tokio::process::Child) {
    use std::os::raw::c_int;

    unsafe extern "C" {
        fn kill(pid: c_int, signal: c_int) -> c_int;
    }
    const SIGKILL: c_int = 9;
    if let Some(pid) = child.id() {
        // SAFETY: the child was placed in a process group whose id is its pid.
        let _ = unsafe { kill(-(pid as c_int), SIGKILL) };
    }
    let _ = child.kill().await;
}

#[cfg(not(unix))]
async fn terminate_command(child: &mut tokio::process::Child) {
    let _ = child.kill().await;
}

fn command_exit_detail(command: &str, code: i32) -> Option<&'static str> {
    if command != "rsync" {
        return None;
    }
    match code {
        1 => Some("syntax or usage error"),
        10 => Some("socket I/O error"),
        11 => Some("file I/O error"),
        12 => Some("rsync protocol data stream error"),
        20 => Some("interrupted by signal"),
        23 => Some("partial transfer due to error"),
        24 => Some("partial transfer due to vanished source files"),
        30 => Some("data transfer timeout"),
        35 => Some("connection timeout"),
        _ => None,
    }
}

#[cfg(unix)]
fn exit_signal(status: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &ExitStatus) -> Option<i32> {
    None
}

/// An injectable sync backend. Production backends spawn fixed argv commands;
/// tests can use [`LocalSync`].
pub trait SyncBackend {
    /// Syncs `config.location` from `config.uri`, returning what changed.
    fn sync(&mut self, config: &SyncConfig) -> Result<SyncOutcome, SyncError>;
}

/// Git sync using the repository's configured remote.
#[derive(Debug, Default, Clone)]
pub struct GitSync;

impl SyncBackend for GitSync {
    fn sync(&mut self, config: &SyncConfig) -> Result<SyncOutcome, SyncError> {
        sync_one(config, &SyncOptions::default(), sync_git)
    }
}

/// The repository settings Portage's `GitSync` reads besides
/// `RepoConfig.volatile` (carried by [`SyncOptions::with_volatile`]):
/// `RepoConfig.sync_depth`/`clone_depth`, the `sync-git-*` module options,
/// `PORTAGE_QUIET` and `--verbose`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitRepoSettings {
    pub sync_depth: Option<i64>,
    pub clone_depth: Option<i64>,
    pub clone_extra_opts: Option<String>,
    pub pull_extra_opts: Option<String>,
    /// `sync-git-env`, `sync-git-clone-env` and `sync-git-pull-env`: shell
    /// words of `NAME=value` assignments for the spawned git commands.
    pub env: Option<String>,
    pub clone_env: Option<String>,
    pub pull_env: Option<String>,
    /// `sync-git-verify-max-age-days`, as written.
    pub verify_max_age_days: Option<String>,
    /// `settings.get("PORTAGE_QUIET") == "1"`.
    pub quiet: bool,
    /// `portage.util.noiselimit` is -1 (`--quiet`, _emerge/actions.py:4178-4180),
    /// so `writemsg_level` drops the messages at the default noiselevel 0:
    /// the command lines.
    pub silent: bool,
    /// `"--verbose" in opts`.
    pub verbose: bool,
}

/// What one `GitSync.sync()` call printed and returned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitSyncReport {
    /// The `(exitcode, updated)` pair `GitSync.new`/`GitSync.update` return.
    pub exitcode: i32,
    pub updated: bool,
    /// What `writemsg_level` prints at the default level (the git command
    /// lines) and everything the spawned git processes write: the sync
    /// controller maps their fd 2 onto stdout
    /// (`portage/sync/controller.py:222-228`, bug 566132).
    pub stdout: String,
    /// What `writemsg_level` prints at ERROR level (`!!! git ... error in
    /// <location>`), which goes to stderr.
    pub stderr: String,
}

/// Port of `portage/sync/modules/git/git.py` `GitSync` as `NewBase.sync`
/// (`portage/sync/syncbase.py:363-373`) runs it: `has_bin`, then `new()`
/// when the location has no `.git` (`GitSync.exists`), otherwise `update()`.
/// Both work on the checkout itself, so a volatile repository keeps its local
/// edits and a clone's origin is the `sync-uri` without `file://`.
pub fn portage_git_sync(
    config: &SyncConfig,
    options: &SyncOptions,
    settings: &GitRepoSettings,
) -> GitSyncReport {
    let mut report = GitSyncReport::default();
    // SyncBase.has_bin (syncbase.py:58-79): bin_command is
    // portage.process.find_binary("git").
    let Some(git) = find_binary("git") else {
        report.stderr.push_str(
            "!!! Command not found: git\n!!! Type \"emerge dev-vcs/git\" to enable git support.\n",
        );
        report.exitcode = 1;
        return report;
    };
    let mut run = PortageGitRun {
        git,
        location: &config.location,
        options,
        settings,
        report,
        env: Vec::new(),
    };
    let (exitcode, updated) = if config.location.join(".git").exists() {
        run.update(config)
    } else {
        run.new_clone(config)
    };
    let mut report = run.report;
    report.exitcode = exitcode;
    report.updated = updated;
    report
}

struct PortageGitRun<'a> {
    git: String,
    location: &'a Path,
    options: &'a SyncOptions,
    settings: &'a GitRepoSettings,
    report: GitSyncReport,
    /// What `GitSync` adds to `spawn_kwargs["env"]` (on top of the inherited
    /// environment) for the commands it spawns.
    env: Vec<(String, String)>,
}

impl PortageGitRun<'_> {
    /// `GitSync.new()` (git.py:45-115).
    fn new_clone(&mut self, config: &SyncConfig) -> (i32, bool) {
        if !self.location.exists() && std::fs::create_dir_all(self.location).is_err() {
            return (1, false);
        }
        // sync_uri = sync_uri.removeprefix("file://")
        let sync_uri = config.uri.strip_prefix("file://").unwrap_or(&config.uri);
        self.add_env(self.settings.env.as_deref());
        self.add_env(self.settings.clone_env.as_deref());
        let mut opts = String::new();
        if self.settings.quiet {
            opts.push_str(" --quiet");
        }
        match self.settings.clone_depth {
            Some(0) => {}
            Some(depth) => opts.push_str(&format!(" --depth {depth}")),
            // default
            None => opts.push_str(" --depth 1"),
        }
        if let Some(extra) = non_empty(self.settings.clone_extra_opts.as_deref()) {
            opts.push_str(&format!(" {extra}"));
        }
        let command = format!("{} clone{opts} {} .", self.git, shlex_quote(sync_uri));
        self.info(&command);
        let exitcode = self.spawn_bash(&command);
        if exitcode != 0 {
            self.error(&format!("git clone error in {}", self.location.display()));
            return (exitcode, false);
        }
        self.add_safe_directory();
        if !self.verify_head("-1") {
            return (1, false);
        }
        (0, true)
    }

    /// `GitSync.update()` (git.py:132-430).
    fn update(&mut self, config: &SyncConfig) -> (i32, bool) {
        let quiet = self.settings.quiet;
        // We don't want to operate with a .git outside of the given repo.
        self.env.push((
            "GIT_CEILING_DIRECTORIES".to_string(),
            ceiling_string(self.location),
        ));
        self.add_safe_directory();
        self.add_env(self.settings.env.as_deref());
        self.add_env(self.settings.pull_env.as_deref());
        let mut opts = String::new();
        if quiet {
            opts.push_str(" --quiet");
        } else if self.settings.verbose {
            opts.push_str(" --verbose");
        }
        // Shallow updates by default, but a volatile repository without an
        // explicit sync-depth only when it already is a shallow clone.
        let sync_depth = match self.settings.sync_depth {
            Some(depth) => depth,
            None if self.options.volatile => {
                match self.check_output("git", &["rev-parse", "--is-shallow-repository"]) {
                    Some(shallow) if shallow == "false" => 0,
                    _ => 1,
                }
            }
            None => 1,
        };
        let shallow = sync_depth > 0;
        if shallow {
            opts.push_str(&format!(" --depth {sync_depth}"));
        }
        if let Some(extra) = non_empty(self.settings.pull_extra_opts.as_deref()) {
            opts.push_str(&format!(" {extra}"));
        }
        let git = self.git.clone();
        let Some(remote_branch) = self.check_output(
            &git,
            &[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ],
        ) else {
            self.error(&format!(
                "git rev-parse error in {}",
                self.location.display()
            ));
            return (1, false);
        };
        if shallow {
            // For shallow fetch, unreachable objects may need to be pruned
            // manually (bug 599008).
            let mut gc = vec!["git", "-c", "gc.autodetach=false", "gc", "--auto"];
            if quiet {
                gc.push("--quiet");
            }
            let exitcode = self.spawn(&gc);
            if exitcode != 0 {
                self.error(&format!("git gc error in {}", self.location.display()));
                return (exitcode, false);
            }
        }
        // git_remote = remote_branch.partition("/")[0]
        let remote = remote_branch
            .split_once('/')
            .map_or(remote_branch.as_str(), |(remote, _)| remote)
            .to_string();
        if !self.options.volatile {
            // A repository only Portage manages follows the sync-uri.
            let url = self
                .check_output("git", &["ls-remote", "--get-url", &remote])
                .map(|url| url.trim().to_string());
            if url.as_deref() != Some(config.uri.as_str()) {
                let set_url = ["git", "remote", "set-url", &remote, &config.uri];
                let exitcode = self.spawn(&set_url);
                if exitcode != 0 {
                    self.error(&format!(
                        "could not update git remote {remote}'s url to {}",
                        config.uri
                    ));
                    return (exitcode, false);
                } else if !quiet {
                    self.info(&set_url.join(" "));
                }
            }
        }
        let command = format!("{} fetch {remote}{opts}", self.git);
        if !quiet {
            self.info(&command);
        }
        let previous_rev = self.check_output(&git, &["rev-list", "--max-count=1", "HEAD"]);
        let exitcode = self.spawn_bash(&command);
        if exitcode != 0 {
            self.error(&format!("git fetch error in {}", self.location.display()));
            return (exitcode, false);
        }
        let upstream = format!("refs/remotes/{remote_branch}");
        if !self.verify_head(&upstream) {
            return (1, false);
        }
        if !self.options.volatile {
            // Clean up the repo before trying to sync to upstream, only for
            // volatile=false repositories to avoid losing data.
            let mut clean = vec![git.as_str(), "clean", "--force", "-d", "-x"];
            if quiet {
                clean.push("--quiet");
            }
            let exitcode = self.spawn(&clean);
            if exitcode != 0 {
                self.error(&format!("git clean error in {}", self.location.display()));
                return (exitcode, false);
            }
        }
        // `git diff --quiet` returns 0 on a clean tree and 1 otherwise.
        let is_clean = self.spawn(&[git.as_str(), "diff", "--quiet"]) == 0;
        let mut update: Vec<&str> = if !is_clean && !self.options.volatile {
            vec![git.as_str(), "reset", "--hard"]
        } else if shallow {
            vec![git.as_str(), "reset", "--merge"]
        } else {
            vec![git.as_str(), "merge"]
        };
        update.push(&upstream);
        if quiet {
            update.push("--quiet");
        }
        if !quiet {
            self.info(&update.join(" "));
        }
        let mut exitcode = self.spawn(&update);
        if exitcode != 0 {
            if !self.options.volatile {
                // HACK - sometimes merging results in a tree diverged from
                // upstream, so try to hack around it.
                exitcode = self.spawn(&[git.as_str(), "reset", "--hard", &upstream]);
            }
            if exitcode != 0 {
                self.error(&format!("git merge error in {}", self.location.display()));
                return (exitcode, false);
            }
        }
        let current_rev = self.check_output(&git, &["rev-list", "--max-count=1", "HEAD"]);
        (0, current_rev != previous_rev)
    }

    /// `spawn_kwargs["env"].update(...)` from a `sync-git-*env` option:
    /// `shlex.split`, then each word's `partition("=")`, skipping empty names.
    fn add_env(&mut self, value: Option<&str>) {
        let Some(value) = non_empty(value) else {
            return;
        };
        for word in shell_words::split(value).unwrap_or_default() {
            let (name, value) = word.split_once('=').unwrap_or((word.as_str(), ""));
            if !name.is_empty() {
                self.env.push((name.to_string(), value.to_string()));
            }
        }
    }

    /// `GitSync.add_safe_directory` (git.py:619-645): adds the location to
    /// the system gitconfig's safe.directory unless it is listed. Both
    /// commands keep emerge's stderr.
    fn add_safe_directory(&self) {
        add_safe_directory(&self.git, self.location);
    }

    /// `GitSync.verify_head` (git.py:432-594).
    fn verify_head(&mut self, revision: &str) -> bool {
        if let Some(max_age_days) = non_empty(self.settings.verify_max_age_days.as_deref()) {
            let Some(days) = max_age_days.trim().parse::<i64>().ok().filter(|d| *d > 0) else {
                self.error(&format!(
                    "sync-git-max-age-days must be a positive non-zero integer: {max_age_days}"
                ));
                return false;
            };
            let show = format!("{revision}:metadata/timestamp.chk");
            let git = self.git.clone();
            let Some(timestamp_chk) = self.check_output(&git, &["show", &show]) else {
                // writemsg_level(f"!!! {show_timestamp_chk_file_cmd} failed
                // with {e.returncode}") prints the argv list, no newline.
                self.report
                    .stderr
                    .push_str(&format!("!!! ['{git}', 'show', '{show}'] failed with 128"));
                return false;
            };
            let Ok(timestamp) = parse_portage_timestamp(timestamp_chk.trim()) else {
                return false;
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let max_age = now.saturating_sub(Duration::from_secs(days as u64 * 86_400));
            if timestamp < max_age.as_secs() {
                self.error(&format!(
                    "timestamp (from timestamp.chk) {} is older than max age {}",
                    python_datetime(timestamp, 0),
                    python_datetime(max_age.as_secs(), max_age.subsec_micros())
                ));
                return false;
            }
        }
        let Some(verification) = &self.options.git_signature_verification else {
            return true;
        };
        let object = if revision == "-1" { "HEAD" } else { revision };
        match verify_prepared_git(self.location, object, verification, self.options) {
            Ok(_) => true,
            Err(error) => {
                self.report.stderr.push_str(&format!("!!! {error}\n"));
                false
            }
        }
    }

    /// `writemsg_level(line + "\n")`: stdout, unless noiselimit hides it.
    fn info(&mut self, line: &str) {
        if !self.settings.silent {
            self.report.stdout.push_str(&format!("{line}\n"));
        }
    }

    fn error(&mut self, message: &str) {
        self.report.stderr.push_str(&format!("!!! {message}\n"));
    }

    /// `subprocess.check_output([...], cwd=location)` with the trailing
    /// newlines stripped; `None` when the command fails. Its stderr is
    /// emerge's.
    fn check_output(&self, program: &str, args: &[&str]) -> Option<String> {
        let output = Command::new(program)
            .args(args)
            .current_dir(self.location)
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output()
            .ok()?;
        output.status.success().then(|| {
            String::from_utf8_lossy(&output.stdout)
                .trim_end_matches('\n')
                .to_string()
        })
    }

    /// `portage.process.spawn(argv, cwd=location, **spawn_kwargs)`.
    fn spawn(&mut self, argv: &[&str]) -> i32 {
        let mut command = Command::new(argv[0]);
        command.args(&argv[1..]).current_dir(self.location);
        self.spawn_command(command)
    }

    /// `portage.process.spawn_bash(f"cd {shlex.quote(location)} ; exec
    /// {command}", **spawn_kwargs)`.
    fn spawn_bash(&mut self, command: &str) -> i32 {
        let mut shell = Command::new("/bin/bash");
        shell.arg("-c").arg(format!(
            "cd {} ; exec {command}",
            shlex_quote(&self.location.to_string_lossy())
        ));
        self.spawn_command(shell)
    }

    /// Runs a command with the controller's spawn_kwargs: the sync umask, the
    /// sync user, the added environment, and fd_pipes mapping fd 1 and fd 2
    /// onto stdout (collected here in order).
    fn spawn_command(&mut self, mut command: Command) -> i32 {
        command.envs(self.env.iter().map(|(name, value)| (name, value)));
        set_command_umask(&mut command, self.options.repository_umask);
        if configure_sync_command(&mut command, self.options).is_err() {
            return 1;
        }
        let Ok((mut reader, writer)) = std::io::pipe() else {
            return 1;
        };
        let Ok(error_writer) = writer.try_clone() else {
            return 1;
        };
        command
            .stdin(Stdio::inherit())
            .stdout(writer)
            .stderr(error_writer);
        let child = command.spawn();
        drop(command);
        let Ok(mut child) = child else {
            return 1;
        };
        let mut bytes = Vec::new();
        let _ = reader.read_to_end(&mut bytes);
        self.report
            .stdout
            .push_str(&String::from_utf8_lossy(&bytes));
        match child.wait() {
            Ok(status) => status
                .code()
                .unwrap_or_else(|| exit_signal(&status).map_or(1, |signal| -signal)),
            Err(_) => 1,
        }
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// `GitSync.add_safe_directory` (git.py:619-645): `git config --get
/// safe.directory ^<re.escape(location)>$` with stdout discarded, and when
/// that exits 1, `git config --system --add safe.directory <location>`.
fn add_safe_directory(git: &str, location: &Path) {
    let pattern = format!("^{}$", python_re_escape(&location.to_string_lossy()));
    let listed = Command::new(git)
        .args(["config", "--get", "safe.directory", &pattern])
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status();
    if listed.ok().and_then(|status| status.code()) == Some(1) {
        let _ = Command::new(git)
            .args(["config", "--system", "--add", "safe.directory"])
            .arg(location)
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .status();
    }
}

/// `GitSync._gen_ceiling_string` (git.py:117-130): every parent of the path,
/// nearest first, joined with ':'.
fn ceiling_string(path: &Path) -> String {
    path.ancestors()
        .skip(1)
        .map(|parent| parent.to_string_lossy())
        .collect::<Vec<_>>()
        .join(":")
}

/// `str(datetime)` of a naive UTC datetime: `YYYY-MM-DD HH:MM:SS`, with
/// `.ffffff` only when there are microseconds.
fn python_datetime(seconds: u64, micros: u32) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let mut text = format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    );
    if micros != 0 {
        text.push_str(&format!(".{micros:06}"));
    }
    text
}

/// `get_repo_revision_history(eroot, [repo])`
/// (`portage/sync/revision_history.py`), which `SyncManager.sync` runs after
/// the sync module (`portage/sync/controller.py:163`): a volatile
/// repository's revisions are dropped from `<eroot>/var/lib/portage/repo_revisions`;
/// otherwise `GitSync.retrieve_head` (git.py:596-617) reads HEAD and, when it
/// differs from the newest recorded one, it is put first and the list is cut
/// to 25.
pub fn update_git_revision_history(eroot: &Path, name: &str, location: &Path, volatile: bool) {
    let revision = if volatile {
        None
    } else {
        match retrieve_head("git", location) {
            RetrievedHead::Revision(revision) => Some(revision.trim().to_string()),
            RetrievedHead::Failed | RetrievedHead::NotImplemented => return,
        }
    };
    let file = eroot.join("var/lib/portage/repo_revisions");
    let read = |file: &Path| -> BTreeMap<String, Vec<String>> {
        std::fs::read(file)
            .ok()
            .filter(|bytes| !bytes.is_empty())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    };
    // _update_revisions
    let update = |revisions: &mut BTreeMap<String, Vec<String>>| -> bool {
        match &revision {
            None => revisions.remove(name).is_some_and(|list| !list.is_empty()),
            Some(revision) => {
                let list = revisions.entry(name.to_string()).or_default();
                if list.first() == Some(revision) {
                    return false;
                }
                list.insert(0, revision.clone());
                list.truncate(25);
                true
            }
        }
    };
    let mut revisions = read(&file);
    let parent = file.parent().expect("repo_revisions has a parent");
    // If modified then do over with lock if permissions allow.
    if !update(&mut revisions) || !first_existing_writable(parent) {
        return;
    }
    if !parent.is_dir() {
        // ensure_dirs(..., mode=0o2750, mask=0o2)
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o2750));
        }
    }
    // lockfile(repo_revisions_file) opens it O_CREAT with mode 0o660 under
    // umask 0, and atomic_ofstream keeps the existing file's permissions.
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&file).is_ok_and(|metadata| metadata.len() == 0) {
            let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o660));
        }
    }
    let mut revisions = read(&file);
    update(&mut revisions);
    // json.dump(repo_revisions, f, ensure_ascii=False, sort_keys=True)
    let text = format!(
        "{{{}}}",
        revisions
            .iter()
            .map(|(name, list)| format!(
                "{}: [{}]",
                serde_json::Value::from(name.as_str()),
                list.iter()
                    .map(|revision| serde_json::Value::from(revision.as_str()).to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let temporary = file.with_extension(format!("{}", std::process::id()));
    if std::fs::write(&temporary, text).is_ok() {
        if let Ok(metadata) = std::fs::metadata(&file) {
            let _ = std::fs::set_permissions(&temporary, metadata.permissions());
        }
        let _ = std::fs::rename(&temporary, &file);
    }
    let _ = std::fs::remove_file(&temporary);
}

/// What a sync module's `retrieve_head` returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetrievedHead {
    /// `(os.EX_OK, revision)`, unstripped.
    Revision(String),
    /// A non-OK status.
    Failed,
    /// `SyncBase.retrieve_head` raises NotImplementedError (svn, cvs,
    /// webrsync), or no module has that name.
    NotImplemented,
}

/// The `retrieve_head` of the sync module named `sync_type` for a repository
/// at `location`:
/// - git (git.py:596-617): `add_safe_directory`, then `git rev-list
///   --max-count=1 HEAD`; without git, `(1, False)`.
/// - mercurial (mercurial.py:153-167): `hg id --id --rev tip`.
/// - rsync (rsync.py:558-570): the first word of the first line of
///   metadata/timestamp.commit.
/// - zipfile (zipfile.py:29-36): `.info`'s etag.
pub fn retrieve_head(sync_type: &str, location: &Path) -> RetrievedHead {
    let command_output = |program: &str, args: &[&str]| {
        let output = Command::new(program)
            .args(args)
            .current_dir(location)
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output();
        match output {
            Ok(output) if output.status.success() => {
                RetrievedHead::Revision(String::from_utf8_lossy(&output.stdout).into_owned())
            }
            _ => RetrievedHead::Failed,
        }
    };
    match sync_type {
        "git" => {
            let Some(git) = find_binary("git") else {
                return RetrievedHead::Failed;
            };
            add_safe_directory(&git, location);
            command_output(&git, &["rev-list", "--max-count=1", "HEAD"])
        }
        "mercurial" => match find_binary("hg") {
            Some(hg) => command_output(&hg, &["id", "--id", "--rev", "tip"]),
            None => RetrievedHead::Failed,
        },
        "rsync" => {
            let text = std::fs::read_to_string(location.join("metadata/timestamp.commit"))
                .unwrap_or_default();
            // grabfile's first line; last_sync[0].split()[0]
            text.lines()
                .map(grab_words)
                .find(|words| !words.is_empty())
                .map_or(RetrievedHead::Failed, |words| {
                    RetrievedHead::Revision(words[0].to_string())
                })
        }
        "zipfile" => {
            let text = std::fs::read_to_string(location.join(".info")).unwrap_or_default();
            // grabdict (incremental): info["etag"][0] is the first value of
            // the first line keyed etag with at least one value.
            text.lines()
                .map(grab_words)
                .find(|words| words.len() >= 2 && words[0] == "etag")
                .map_or(RetrievedHead::Failed, |words| {
                    RetrievedHead::Revision(words[1].to_string())
                })
        }
        _ => RetrievedHead::NotImplemented,
    }
}

/// The words `portage.util.grabfile`/`grabdict` keep from one line
/// (util/__init__.py:178-195, 424-436): none for a line starting with '#',
/// otherwise the whitespace-split words up to the first one starting with '#'.
fn grab_words(line: &str) -> Vec<&str> {
    if line.starts_with('#') {
        return Vec::new();
    }
    line.split_whitespace()
        .take_while(|word| !word.starts_with('#'))
        .collect()
}

/// `os.access(first_existing(path), os.W_OK)`.
fn first_existing_writable(path: &Path) -> bool {
    let mut existing = path;
    while !existing.exists() {
        match existing.parent() {
            Some(parent) => existing = parent,
            None => return false,
        }
    }
    let Ok(c_path) = std::ffi::CString::new(existing.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    unsafe extern "C" {
        fn access(path: *const std::ffi::c_char, mode: std::ffi::c_int) -> std::ffi::c_int;
    }
    // SAFETY: c_path is a valid NUL-terminated string for the call.
    unsafe { access(c_path.as_ptr(), 2) == 0 }
}

/// `RepoConfig.volatile` (`portage/repository/config.py:424-461`) as emerge
/// --sync loads it (`portage._sync_mode` clears `missing`): an explicit
/// `volatile` is true only for "true"/"yes". Unset, the repository counts as
/// volatile when its location lies outside /var/db/repos or is owned by
/// neither root nor portage; `Path.owner()` raising (a missing location, an
/// unknown uid) also makes it volatile.
pub fn repository_volatile(setting: Option<&str>, location: &Path) -> bool {
    if let Some(value) = setting {
        return matches!(value, "true" | "yes");
    }
    if !location.to_string_lossy().starts_with("/var/db/repos") {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(location)
            .ok()
            .and_then(|metadata| passwd_name(metadata.uid()));
        !matches!(owner.as_deref(), Some("root" | "portage"))
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `pwd.getpwuid(uid).pw_name` from /etc/passwd.
#[cfg(unix)]
fn passwd_name(uid: u32) -> Option<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let entry_uid = fields.nth(1)?.parse::<u32>().ok()?;
        (entry_uid == uid).then(|| name.to_string())
    })
}

/// `portage.process.find_binary`: the first `<dir>/<name>` on PATH that is an
/// executable file.
pub(crate) fn find_binary(name: &str) -> Option<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .map(|directory| format!("{directory}/{name}"))
        .find(|candidate| {
            std::fs::metadata(candidate).is_ok_and(|metadata| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                }
                #[cfg(not(unix))]
                {
                    metadata.is_file()
                }
            })
        })
}

/// Python's `shlex.quote`: unchanged when every character is in
/// `[A-Za-z0-9_@%+=:,./-]` (`re.ASCII`), otherwise single-quoted with each
/// `'` written as `'"'"'`; `''` for an empty string.
fn shlex_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if value.chars().all(safe) {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Python's `re.escape` (3.7+): backslash-escapes `()[]{}?*+-|^$\.&~#`
/// and whitespace.
fn python_re_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\u{b}\u{c}".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

fn sync_git(config: &SyncConfig, options: &SyncOptions) -> Result<SyncOutcome, SyncError> {
    config.validate()?;
    cleanup_stale_git_staging(&config.location)?;
    if options.openpgp_policy.is_some() && options.git_signature_verification.is_none() {
        return Err(SyncError::Verification(
            "OpenPGP policy requires Git signature verification".to_string(),
        ));
    }
    if let Some(source) = config.uri.strip_prefix("file://") {
        let source = Path::new(source);
        if !source.is_dir() {
            return Err(SyncError::SourceMissing(config.uri.clone()));
        }
        validate_separate_trees(source, &config.location)?;
    } else if Path::new(&config.uri).is_dir() {
        validate_separate_trees(Path::new(&config.uri), &config.location)?;
    }
    if options.git_signature_verification.is_some() {
        validate_required_openpgp_key(options, "Git signature verification")?;
    }
    if let Some(GitSignatureVerification::Tag(tag)) = &options.git_signature_verification {
        validate_git_tag(tag, options)?;
    }

    let before = snapshot_tree(&config.location)?;
    let staging = unique_sibling(&config.location, "git");
    let prepared = if config.location.join(".git").is_dir() {
        update_git_staging(config, &staging, options)
    } else {
        let branch = match &options.git_signature_verification {
            Some(GitSignatureVerification::Tag(tag)) => Some(tag.as_str()),
            _ => None,
        };
        clone_git(config, &staging, options, branch).map(|()| {
            match &options.git_signature_verification {
                Some(GitSignatureVerification::Tag(tag)) => format!("refs/tags/{tag}"),
                _ => "HEAD".to_string(),
            }
        })
    };
    let verify_object = match prepared {
        Ok(object) => object,
        Err(error) => {
            let _ = remove_tree_if_present(&staging);
            return Err(error);
        }
    };
    let evidence = if let Some(verification) = &options.git_signature_verification {
        match verify_prepared_git(&staging, &verify_object, verification, options) {
            Ok(signature) => Some(VerificationEvidence {
                signature,
                repository_timestamp: None,
            }),
            Err(error) => {
                let _ = remove_tree_if_present(&staging);
                return Err(error);
            }
        }
    } else {
        None
    };
    finish_staged_sync(config, options, before, &staging, evidence)
}

fn clone_git(
    config: &SyncConfig,
    staging: &Path,
    options: &SyncOptions,
    branch: Option<&str>,
) -> Result<(), SyncError> {
    run_command(
        || {
            remove_tree_if_present(staging)?;
            std::fs::create_dir_all(staging)
                .map_err(|e| SyncError::Io(format!("{}: {e}", staging.display())))?;
            apply_tree_identity(staging, options)?;
            let mut command = git_command(options);
            command.arg("clone");
            if options.git_depth > 0 {
                command.arg("--depth").arg(options.git_depth.to_string());
            }
            if let Some(branch) = branch {
                command.args(["--branch", branch]);
            }
            command
                .arg("--")
                .arg(&config.uri)
                .arg(".")
                .current_dir(staging);
            Ok(command)
        },
        "git clone",
        options,
        true,
    )
}

fn update_git_staging(
    config: &SyncConfig,
    staging: &Path,
    options: &SyncOptions,
) -> Result<String, SyncError> {
    clone_existing_git(&config.location, staging, options)?;
    if options.volatile {
        replace_git_worktree(&config.location, staging)?;
    }

    let (remote, target, refspec) = match &options.git_signature_verification {
        Some(GitSignatureVerification::Tag(tag)) => {
            let target = format!("refs/tags/{tag}");
            (
                "origin".to_string(),
                target.clone(),
                format!("+{target}:{target}"),
            )
        }
        _ => {
            let upstream = git_output(
                staging,
                options,
                &[
                    "rev-parse",
                    "--abbrev-ref",
                    "--symbolic-full-name",
                    "@{upstream}",
                ],
                "git upstream",
            )?;
            let (remote, branch) = upstream.split_once('/').ok_or_else(|| {
                SyncError::InvalidConfig(format!(
                    "Git upstream is not a remote branch: {upstream:?}"
                ))
            })?;
            validate_git_remote(remote)?;
            let target = format!("refs/remotes/{upstream}");
            validate_git_reference(&target, options)?;
            (
                remote.to_string(),
                target,
                format!("+refs/heads/{branch}:refs/remotes/{upstream}"),
            )
        }
    };

    run_command(
        || {
            let mut command = git_command(options);
            command
                .args(["remote", "set-url", "--"])
                .arg(&remote)
                .arg(&config.uri)
                .current_dir(staging);
            Ok(command)
        },
        "git remote set-url",
        options,
        false,
    )?;
    run_command(
        || {
            let mut command = git_command(options);
            command.arg("fetch");
            if options.git_depth > 0 {
                command.arg("--depth").arg(options.git_depth.to_string());
            } else if staging.join(".git/shallow").is_file() {
                command.arg("--unshallow");
            }
            command
                .args(["--prune", "--force", "--"])
                .arg(&remote)
                .arg(&refspec)
                .current_dir(staging);
            Ok(command)
        },
        "git fetch",
        options,
        true,
    )?;

    if options.volatile {
        let shallow = staging.join(".git/shallow").is_file();
        run_command(
            || {
                let mut command = git_command(options);
                if shallow {
                    command.args(["reset", "--merge"]);
                } else {
                    command.args(["merge", "--no-edit"]);
                }
                command.arg(&target).current_dir(staging);
                Ok(command)
            },
            if shallow { "git reset" } else { "git merge" },
            options,
            false,
        )?;
    } else {
        run_command(
            || {
                let mut command = git_command(options);
                command
                    .args(["reset", "--hard"])
                    .arg(&target)
                    .current_dir(staging);
                Ok(command)
            },
            "git reset",
            options,
            false,
        )?;
        run_command(
            || {
                let mut command = git_command(options);
                command
                    .args(["clean", "--force", "-d", "-x"])
                    .current_dir(staging);
                Ok(command)
            },
            "git clean",
            options,
            false,
        )?;
    }
    Ok(target)
}

fn clone_existing_git(
    source: &Path,
    staging: &Path,
    options: &SyncOptions,
) -> Result<(), SyncError> {
    run_command(
        || {
            remove_tree_if_present(staging)?;
            std::fs::create_dir_all(staging)
                .map_err(|error| SyncError::Io(format!("{}: {error}", staging.display())))?;
            apply_tree_identity(staging, options)?;
            let mut command = git_command(options);
            command
                .args(["clone", "--no-local", "--"])
                .arg(source)
                .arg(".")
                .current_dir(staging);
            Ok(command)
        },
        "git staging clone",
        options,
        false,
    )
}

fn replace_git_worktree(source: &Path, staging: &Path) -> Result<(), SyncError> {
    for entry in std::fs::read_dir(staging)
        .map_err(|error| SyncError::Io(format!("{}: {error}", staging.display())))?
    {
        let entry =
            entry.map_err(|error| SyncError::Io(format!("{}: {error}", staging.display())))?;
        if entry.file_name() != ".git" {
            remove_tree_if_present(&entry.path())?;
        }
    }
    for entry in std::fs::read_dir(source)
        .map_err(|error| SyncError::Io(format!("{}: {error}", source.display())))?
    {
        let entry =
            entry.map_err(|error| SyncError::Io(format!("{}: {error}", source.display())))?;
        if entry.file_name() != ".git" {
            copy_tree_entry(&entry.path(), staging, source)?;
        }
    }
    Ok(())
}

fn verify_prepared_git(
    repository: &Path,
    object: &str,
    verification: &GitSignatureVerification,
    options: &SyncOptions,
) -> Result<VerifiedSignature, SyncError> {
    let key = options
        .openpgp_key
        .as_deref()
        .expect("required key was validated");
    match verification {
        GitSignatureVerification::HeadCommit => {
            verify_git_object(repository, key, "verify-commit", object, options)
        }
        GitSignatureVerification::Tag(_) => {
            verify_git_object(repository, key, "verify-tag", object, options)
        }
    }
}

fn validate_git_tag(tag: &str, options: &SyncOptions) -> Result<(), SyncError> {
    if tag.is_empty() || tag.contains(['\n', '\r']) {
        return Err(SyncError::InvalidConfig(
            "Git verification tag is empty or contains a line break".to_string(),
        ));
    }
    let reference = format!("refs/tags/{tag}");
    validate_git_reference(&reference, options)
        .map_err(|_| SyncError::InvalidConfig(format!("invalid Git tag: {tag}")))
}

fn validate_git_reference(reference: &str, options: &SyncOptions) -> Result<(), SyncError> {
    run_command(
        || {
            let mut command = git_command(options);
            command.arg("check-ref-format").arg(reference);
            Ok(command)
        },
        "git check-ref-format",
        options,
        false,
    )
}

fn validate_git_remote(remote: &str) -> Result<(), SyncError> {
    if remote.is_empty()
        || remote.starts_with('-')
        || !remote
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(SyncError::InvalidConfig(format!(
            "Git upstream remote is unsafe: {remote:?}"
        )));
    }
    Ok(())
}

fn git_output(
    repository: &Path,
    options: &SyncOptions,
    args: &[&str],
    context: &str,
) -> Result<String, SyncError> {
    let output_path = unique_sibling(repository, "git-output");
    let mut command = git_command(options);
    command.args(args).current_dir(repository);
    let result = command_stdout_file(command, context, &output_path, options).and_then(|()| {
        let bytes = read_bounded(&output_path, 4096)?;
        let output = std::str::from_utf8(&bytes)
            .map_err(|_| SyncError::InvalidConfig(format!("{context} output is not UTF-8")))?
            .trim_end_matches(['\r', '\n']);
        if output.is_empty() || output.chars().any(char::is_control) {
            return Err(SyncError::InvalidConfig(format!(
                "{context} output is empty or contains a control character"
            )));
        }
        Ok(output.to_string())
    });
    let cleanup = remove_tree_if_present(&output_path);
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(output), Ok(())) => Ok(output),
    }
}

fn verify_git_object(
    repository: &Path,
    key: &Path,
    subcommand: &str,
    object: &str,
    options: &SyncOptions,
) -> Result<VerifiedSignature, SyncError> {
    verify_openpgp_command(
        repository,
        key,
        options,
        &format!("git {subcommand}"),
        |home| {
            let mut command = git_command(options);
            command
                .arg(subcommand)
                .arg("--raw")
                .arg("--")
                .arg(object)
                .env("GNUPGHOME", home)
                .current_dir(repository);
            command
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedSignature {
    signing_fingerprint: OpenPgpFingerprint,
    primary_fingerprint: OpenPgpFingerprint,
    created_unix: u64,
    expires_unix: Option<u64>,
}

#[derive(Debug, Clone)]
struct VerificationEvidence {
    signature: VerifiedSignature,
    repository_timestamp: Option<u64>,
}

fn verify_openpgp_command(
    anchor: &Path,
    key: &Path,
    options: &SyncOptions,
    context: &str,
    make_command: impl FnOnce(&Path) -> Command,
) -> Result<VerifiedSignature, SyncError> {
    let home = prepare_openpgp_home(anchor, key, options)?;
    let result = command_stderr(make_command(&home), context, options)
        .map_err(openpgp_command_error)
        .and_then(|status| parse_openpgp_status(&status, options.openpgp_policy.as_ref()));
    let cleanup = remove_tree_if_present(&home);
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(signature), Ok(())) => Ok(signature),
    }
}

fn prepare_openpgp_home(
    anchor: &Path,
    key: &Path,
    options: &SyncOptions,
) -> Result<PathBuf, SyncError> {
    let home = unique_sibling(anchor, "gnupg");
    let result = (|| {
        std::fs::create_dir(&home)
            .map_err(|error| SyncError::Verification(format!("{}: {error}", home.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| SyncError::Verification(format!("{}: {error}", home.display())))?;
        }
        apply_tree_identity(&home, options)?;
        run_command(
            || {
                let mut command = isolated_gpg(&home);
                command
                    .args(["--import-options", "import-minimal", "--import", "--"])
                    .arg(key);
                Ok(command)
            },
            "gpg import configured verification keys",
            options,
            false,
        )
        .map_err(openpgp_command_error)?;
        if let Some(policy) = &options.openpgp_policy
            && let Some(refresh) = &policy.refresh
        {
            refresh_openpgp_keys(&home, policy, refresh, options)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = remove_tree_if_present(&home);
        return Err(error);
    }
    Ok(home)
}

fn isolated_gpg(home: &Path) -> Command {
    let mut command = Command::new("gpg");
    command
        .env_remove("GNUPGHOME")
        .env("GNUPGHOME", home)
        .args(["--no-options", "--batch", "--no-tty", "--homedir"])
        .arg(home)
        .arg("--no-auto-key-retrieve");
    command
}

fn refresh_openpgp_keys(
    home: &Path,
    policy: &OpenPgpPolicy,
    refresh: &OpenPgpRefreshPolicy,
    options: &SyncOptions,
) -> Result<(), SyncError> {
    let mut refresh_options = options.clone();
    refresh_options.retries = refresh.retries;
    refresh_options.timeout = refresh.timeout;
    run_command(
        || {
            let mut command = Command::new(&refresh.command);
            command
                .env_remove("GNUPGHOME")
                .env("GNUPGHOME", home)
                .args(["--no-options", "--batch", "--no-tty", "--homedir"])
                .arg(home)
                .arg("--no-auto-key-retrieve");
            match &refresh.source {
                OpenPgpRefreshSource::Wkd { identities } => {
                    command
                        .args([
                            "--auto-key-locate",
                            "clear,wkd",
                            "--locate-external-keys",
                            "--",
                        ])
                        .args(identities);
                }
                OpenPgpRefreshSource::Keyserver { uri } => {
                    command
                        .arg("--keyserver")
                        .arg(uri)
                        .args(["--recv-keys", "--"]);
                    for fingerprint in &policy.trusted_fingerprints {
                        command.arg(fingerprint.as_str());
                    }
                }
            }
            Ok(command)
        },
        "OpenPGP key refresh",
        &refresh_options,
        true,
    )
    .map_err(openpgp_command_error)
}

fn openpgp_command_error(error: SyncError) -> SyncError {
    let message = error.to_string();
    let reason = if message.contains("REVKEYSIG") || message.contains("KEYREVOKED") {
        "signing key is revoked"
    } else if message.contains("EXPKEYSIG") || message.contains("KEYEXPIRED") {
        "signing key is expired"
    } else if message.contains("EXPSIG") || message.contains("SIGEXPIRED") {
        "signature is expired"
    } else {
        return SyncError::Verification(message);
    };
    SyncError::Verification(reason.to_string())
}

fn parse_openpgp_status(
    status: &[u8],
    policy: Option<&OpenPgpPolicy>,
) -> Result<VerifiedSignature, SyncError> {
    let status = String::from_utf8_lossy(status);
    for (marker, reason) in [
        ("REVKEYSIG", "signing key is revoked"),
        ("KEYREVOKED", "signing key is revoked"),
        ("EXPKEYSIG", "signing key is expired"),
        ("KEYEXPIRED", "signing key is expired"),
        ("EXPSIG", "signature is expired"),
        ("SIGEXPIRED", "signature is expired"),
    ] {
        if status.lines().any(|line| {
            line.strip_prefix("[GNUPG:] ")
                .is_some_and(|line| line.split_whitespace().next() == Some(marker))
        }) {
            return Err(SyncError::Verification(reason.to_string()));
        }
    }

    let valid = status
        .lines()
        .filter_map(|line| line.strip_prefix("[GNUPG:] VALIDSIG "))
        .collect::<Vec<_>>();
    let [valid] = valid.as_slice() else {
        return Err(SyncError::Verification(format!(
            "expected exactly one valid OpenPGP signature, found {}",
            valid.len()
        )));
    };
    let fields = valid.split_whitespace().collect::<Vec<_>>();
    if fields.len() < 9 {
        return Err(SyncError::Verification(
            "malformed OpenPGP VALIDSIG status".to_string(),
        ));
    }
    let signing_fingerprint = fields[0]
        .parse::<OpenPgpFingerprint>()
        .map_err(|_| SyncError::Verification("invalid signing-key fingerprint".to_string()))?;
    let primary_fingerprint = fields
        .get(9)
        .filter(|value| matches!(value.len(), 40 | 64))
        .map_or_else(
            || Ok(signing_fingerprint.clone()),
            |value| value.parse::<OpenPgpFingerprint>(),
        )
        .map_err(|_| SyncError::Verification("invalid primary-key fingerprint".to_string()))?;
    let created_unix = fields[2]
        .parse::<u64>()
        .map_err(|_| SyncError::Verification("invalid signature creation time".to_string()))?;
    let expires_unix = match fields[3].parse::<u64>() {
        Ok(0) => None,
        Ok(value) => Some(value),
        Err(_) => {
            return Err(SyncError::Verification(
                "invalid signature expiration time".to_string(),
            ));
        }
    };

    if let Some(policy) = policy {
        if !policy.trust_imported_keys
            && !policy.trusted_fingerprints.contains(&signing_fingerprint)
            && !policy.trusted_fingerprints.contains(&primary_fingerprint)
        {
            return Err(SyncError::Verification(format!(
                "signature was made by untrusted key {primary_fingerprint}"
            )));
        }
        let now = unix_now()?;
        if created_unix > now.saturating_add(policy.future_skew.as_secs()) {
            return Err(SyncError::Verification(
                "signature creation time is in the future".to_string(),
            ));
        }
        if policy
            .max_signature_age
            .is_some_and(|age| now.saturating_sub(created_unix) > age.as_secs())
        {
            return Err(SyncError::Verification(
                "signature exceeds the configured maximum age".to_string(),
            ));
        }
        if expires_unix.is_some_and(|expires| expires <= now) {
            return Err(SyncError::Verification("signature is expired".to_string()));
        }
    }

    Ok(VerifiedSignature {
        signing_fingerprint,
        primary_fingerprint,
        created_unix,
        expires_unix,
    })
}

fn unix_now() -> Result<u64, SyncError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| {
            SyncError::Verification(format!("system clock predates Unix epoch: {error}"))
        })
}

fn git_command(options: &SyncOptions) -> Command {
    let mut command = Command::new(&options.git_command);
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CEILING_DIRECTORIES",
        "GNUPGHOME",
    ] {
        command.env_remove(variable);
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        // A detached auto-maintenance process can rewrite the staged object
        // database after `git fetch` exits and race atomic activation.
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "gc.auto")
        .env("GIT_CONFIG_VALUE_0", "0")
        .env("GIT_CONFIG_KEY_1", "maintenance.auto")
        .env("GIT_CONFIG_VALUE_1", "false");
    command
}

/// Rsync sync using Portage's required recursive, timestamp, and exclusion
/// behavior.
#[derive(Debug, Default, Clone)]
pub struct RsyncSync;

impl SyncBackend for RsyncSync {
    fn sync(&mut self, config: &SyncConfig) -> Result<SyncOutcome, SyncError> {
        sync_one(config, &SyncOptions::default(), sync_rsync)
    }
}

fn sync_rsync(config: &SyncConfig, options: &SyncOptions) -> Result<SyncOutcome, SyncError> {
    config.validate()?;
    if options.openpgp_policy.is_some() && options.rsync_verification.is_none() {
        return Err(SyncError::Verification(
            "OpenPGP policy requires rsync Manifest verification".to_string(),
        ));
    }
    let (source, is_local) = rsync_source(&config.uri);
    if is_local {
        let source = Path::new(source);
        if !source.is_dir() {
            return Err(SyncError::SourceMissing(config.uri.clone()));
        }
        validate_separate_trees(source, &config.location)?;
    }

    if options.rsync_verification.is_some() {
        validate_required_openpgp_key(options, "rsync Manifest verification")?;
    }

    let before = snapshot_tree(&config.location)?;
    let staging = unique_sibling(&config.location, "rsync");
    let submodule_paths = sync_submodule_paths(&options.submodules);
    let setup = (|| {
        if let Some(parent) = staging.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| SyncError::Io(format!("{}: {e}", parent.display())))?;
        }
        std::fs::create_dir(&staging)
            .map_err(|e| SyncError::Io(format!("{}: {e}", staging.display())))?;
        if config.location.is_dir() {
            if submodule_paths.is_empty() {
                for name in ["distfiles", "local", "packages"] {
                    let source = config.location.join(name);
                    match std::fs::symlink_metadata(&source) {
                        Ok(_) => copy_tree_entry(&source, &staging, &config.location)?,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(SyncError::Io(format!("{}: {error}", source.display())));
                        }
                    }
                }
            } else {
                copy_tree(&config.location, &staging, &config.location)?;
            }
        }
        apply_tree_identity(&staging, options)?;
        Ok(())
    })();
    if let Err(error) = setup {
        let _ = remove_tree_if_present(&staging);
        return Err(error);
    }
    let source = source.trim_end_matches('/');
    let rsync_timeout = format!("--timeout={}", options.timeout.as_secs().max(1));
    let transfer = run_command(
        || {
            let mut command = Command::new("rsync");
            command
                .args([
                    "--recursive",
                    "--links",
                    "--safe-links",
                    "--perms",
                    "--times",
                    "--omit-dir-times",
                    "--compress",
                    "--force",
                    "--whole-file",
                    "--delete",
                ])
                .arg(&rsync_timeout)
                .args([
                    "--exclude=/distfiles",
                    "--exclude=/local",
                    "--exclude=/packages",
                ]);
            if submodule_paths.is_empty() {
                command.arg("--").arg(format!("{source}/"));
            } else {
                command.arg("--relative").arg("--");
                for path in &submodule_paths {
                    command.arg(format!("{source}/./{path}"));
                }
            }
            command.arg(&staging);
            Ok(command)
        },
        "rsync",
        options,
        true,
    );
    if let Err(error) = transfer {
        let _ = remove_tree_if_present(&staging);
        return Err(error);
    }

    let evidence = if let Some(RsyncVerification::Glep74) = options.rsync_verification {
        let key = options
            .openpgp_key
            .as_deref()
            .expect("required key was validated");
        match verify_glep74_tree(&staging, key, options) {
            Ok(evidence) => Some(evidence),
            Err(error) => {
                let _ = remove_tree_if_present(&staging);
                return Err(error);
            }
        }
    } else {
        None
    };
    finish_staged_sync(config, options, before, &staging, evidence)
}

fn sync_submodule_paths(submodules: &[crate::cli::SyncSubmodule]) -> Vec<&'static str> {
    let mut paths = Vec::new();
    for submodule in submodules {
        let selected: &[&str] = match submodule {
            crate::cli::SyncSubmodule::Glsa => &["metadata/glsa"],
            crate::cli::SyncSubmodule::News => &["metadata/news"],
            crate::cli::SyncSubmodule::Profiles => &["metadata/layout.conf", "profiles"],
        };
        for path in selected {
            if !paths.contains(path) {
                paths.push(*path);
            }
        }
    }
    paths
}

fn rsync_source(uri: &str) -> (&str, bool) {
    if let Some(path) = uri.strip_prefix("file://") {
        return (path, true);
    }
    let remote_shell = uri
        .split_once(':')
        .is_some_and(|(host, _)| !host.is_empty() && !host.contains('/'));
    (
        uri,
        !(uri.contains("://") || uri.contains("::") || remote_shell),
    )
}

/// Web snapshot sync through Portage's production `emerge-webrsync` helper.
#[derive(Debug, Default, Clone)]
pub struct WebRsync;

impl SyncBackend for WebRsync {
    fn sync(&mut self, config: &SyncConfig) -> Result<SyncOutcome, SyncError> {
        sync_one(config, &SyncOptions::default(), sync_webrsync)
    }
}

fn sync_webrsync(config: &SyncConfig, options: &SyncOptions) -> Result<SyncOutcome, SyncError> {
    config.validate()?;
    if config.name != "gentoo" {
        return Err(SyncError::InvalidConfig(
            "webrsync supports only the gentoo repository".to_string(),
        ));
    }
    validate_openpgp_key(options)?;

    let mirrors = options.mirrors.as_ref().map_or_else(
        || vec![config.uri.as_str()],
        |mirrors| mirrors.uris.iter().map(String::as_str).collect(),
    );
    let mut last_error = None;
    for (index, uri) in mirrors.iter().enumerate() {
        let result = sync_webrsync_uri(config, uri, options);
        match result {
            Ok(outcome) => return Ok(outcome),
            Err(error @ SyncError::Verification(_)) if options.openpgp_key.is_some() => {
                return Err(error);
            }
            Err(error) => last_error = Some(error),
        }
        if index + 1 < mirrors.len()
            && let Some(mirrors) = &options.mirrors
        {
            crate::runtime::sleep(mirrors.delay_after(index));
        }
    }
    Err(last_error.unwrap_or_else(|| SyncError::SourceMissing(config.uri.clone())))
}

fn sync_webrsync_uri(
    config: &SyncConfig,
    uri: &str,
    options: &SyncOptions,
) -> Result<SyncOutcome, SyncError> {
    if let Some(path) = uri.strip_prefix("file://").map(Path::new) {
        if path.is_file() {
            return sync_web_snapshot(config, path, options);
        }
        if !path.exists() {
            return Err(SyncError::SourceMissing(uri.to_string()));
        }
        return newest_snapshot(path)?
            .ok_or_else(|| SyncError::SourceMissing(format!("{uri}/snapshots")))
            .and_then(|snapshot| sync_web_snapshot(config, &snapshot, options));
    }
    if options.openpgp_policy.is_some() {
        return Err(SyncError::Verification(
            "typed OpenPGP policy requires direct access to the webrsync signature".to_string(),
        ));
    }

    let before = snapshot_tree(&config.location)?;
    let staging = unique_sibling(&config.location, "webrsync");
    let location = staging.to_str().ok_or_else(|| {
        SyncError::InvalidConfig("webrsync location is not valid UTF-8".to_string())
    })?;
    if location.contains(['\n', '\r']) || uri.chars().any(char::is_whitespace) {
        return Err(SyncError::InvalidConfig(
            "webrsync location and URI must fit one repos.conf value".to_string(),
        ));
    }
    let verification_config = options
        .openpgp_key
        .as_ref()
        .map_or_else(String::new, |key| {
            format!(
                "sync-webrsync-verify-signature = true\nsync-openpgp-key-path = {}\n",
                key.display()
            )
        });
    let repositories = format!(
        "[DEFAULT]\nmain-repo = gentoo\n[gentoo]\nlocation = {location}\n\
         sync-type = webrsync\nsync-uri = {}\n{verification_config}",
        uri
    );
    let transfer = run_command(
        || {
            remove_tree_if_present(&staging)?;
            std::fs::create_dir(&staging)
                .map_err(|error| SyncError::Io(format!("{}: {error}", staging.display())))?;
            apply_tree_identity(&staging, options)?;
            let mut command = Command::new(&options.webrsync_command);
            if let Some(key) = &options.openpgp_key {
                command
                    .env("PORTAGE_SYNC_WEBRSYNC_GPG", "1")
                    .env("PORTAGE_GPG_KEY", key);
            } else {
                command.arg("--no-pgp-verify");
            }
            command
                .env("PORTAGE_REPOSITORIES", &repositories)
                .env("GENTOO_MIRRORS", uri);
            Ok(command)
        },
        "emerge-webrsync",
        options,
        true,
    );
    if let Err(error) = transfer {
        let _ = remove_tree_if_present(&staging);
        return Err(if options.openpgp_key.is_some() {
            SyncError::Verification(error.to_string())
        } else {
            error
        });
    }
    if !staging.is_dir() {
        return Err(SyncError::Io(format!(
            "webrsync helper did not create {}",
            staging.display()
        )));
    }
    finish_staged_sync(config, options, before, &staging, None)
}

/// Zip snapshot sync compatible with Portage's `zipfile` backend.
#[derive(Debug, Default, Clone)]
pub struct ZipFileSync;

impl ZipFileSync {
    /// Returns the ETag recorded by the last successful zip sync.
    pub fn retrieve_head(location: impl AsRef<Path>) -> Result<Option<String>, SyncError> {
        read_zip_etag(location.as_ref())
    }
}

impl SyncBackend for ZipFileSync {
    fn sync(&mut self, config: &SyncConfig) -> Result<SyncOutcome, SyncError> {
        sync_one(config, &SyncOptions::default(), sync_zipfile)
    }
}

enum ZipFetch {
    Modified(Option<String>),
    Unchanged,
}

const MAX_ZIP_SIGNATURE_BYTES: u64 = 16 * 1024 * 1024;

struct HttpResponse {
    status: u16,
    etag: Option<String>,
}

fn sync_zipfile(config: &SyncConfig, options: &SyncOptions) -> Result<SyncOutcome, SyncError> {
    let mirrors = options.mirrors.as_ref().map_or_else(
        || vec![config.uri.as_str()],
        |mirrors| mirrors.uris.iter().map(String::as_str).collect(),
    );
    let mut last_error = None;
    for (index, uri) in mirrors.iter().enumerate() {
        let mut candidate = config.clone();
        candidate.uri = (*uri).to_string();
        match sync_zipfile_uri(&candidate, options) {
            Ok(outcome) => return Ok(outcome),
            Err(error @ SyncError::Verification(_)) if options.openpgp_key.is_some() => {
                return Err(error);
            }
            Err(error) => last_error = Some(error),
        }
        if index + 1 < mirrors.len()
            && let Some(mirrors) = &options.mirrors
        {
            crate::runtime::sleep(mirrors.delay_after(index));
        }
    }
    Err(last_error.unwrap_or_else(|| SyncError::SourceMissing(config.uri.clone())))
}

fn sync_zipfile_uri(config: &SyncConfig, options: &SyncOptions) -> Result<SyncOutcome, SyncError> {
    config.validate()?;
    validate_openpgp_key(options)?;
    if let Some(parent) = config
        .location
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| SyncError::Io(format!("{}: {e}", parent.display())))?;
    }

    let archive = unique_sibling(&config.location, "zip-archive");
    let headers = unique_sibling(&config.location, "zip-headers");
    let signature = sidecar_path(&archive, "gpgsig");
    let result = (|| {
        let previous_etag = if options.openpgp_policy.is_some() {
            None
        } else {
            read_zip_etag(&config.location)?
        };
        let etag = match fetch_zip_archive(
            &config.uri,
            &archive,
            &headers,
            previous_etag.as_deref(),
            options,
        )? {
            ZipFetch::Modified(etag) => etag,
            ZipFetch::Unchanged => {
                return Ok(SyncOutcome {
                    updated: false,
                    changed_files: Vec::new(),
                });
            }
        };

        let evidence = if let Some(key) = &options.openpgp_key {
            fetch_zip_signature(&config.uri, &signature, &headers, options)?;
            Some(VerificationEvidence {
                signature: verify_snapshot_signature(&archive, key, options)?,
                repository_timestamp: None,
            })
        } else {
            None
        };

        let before = snapshot_tree(&config.location)?;
        let staging = extract_zip_archive(&archive, config, options)?;
        let preparation = write_zip_info(&staging, etag.as_deref())
            .and_then(|()| normalize_zip_metadata(&staging, options.repository_umask))
            .and_then(|()| preserve_unchanged_zip_files(&config.location, &staging, &before));
        if let Err(error) = preparation {
            let _ = remove_tree_if_present(&staging);
            return Err(error);
        }
        finish_staged_sync(config, options, before, &staging, evidence)
    })();

    let cleanup = [&signature, &headers, &archive]
        .into_iter()
        .try_for_each(|path| remove_tree_if_present(path));
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(outcome), Ok(())) => Ok(outcome),
    }
}

fn read_zip_etag(location: &Path) -> Result<Option<String>, SyncError> {
    let info = location.join(".info");
    let metadata = match std::fs::symlink_metadata(&info) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SyncError::Io(format!("{}: {error}", info.display()))),
    };
    if !metadata.file_type().is_file() || metadata.len() > 64 * 1024 {
        return Err(SyncError::InvalidConfig(format!(
            "zipfile metadata is not a small regular file: {}",
            info.display()
        )));
    }
    let contents = std::fs::read_to_string(&info)
        .map_err(|e| SyncError::Io(format!("{}: {e}", info.display())))?;
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("etag")
            && let Some(etag) = fields.next()
        {
            return Ok(Some(etag.to_string()));
        }
    }
    Ok(None)
}

fn write_zip_info(staging: &Path, etag: Option<&str>) -> Result<(), SyncError> {
    let contents = etag.map_or_else(String::new, |etag| format!("etag {etag}\n"));
    let info = staging.join(".info");
    std::fs::write(&info, contents).map_err(|e| SyncError::Io(format!("{}: {e}", info.display())))
}

fn normalize_zip_metadata(staging: &Path, umask: u32) -> Result<(), SyncError> {
    fn visit(
        path: &Path,
        staging: &Path,
        umask: u32,
        modified: SystemTime,
    ) -> Result<(), SyncError> {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path)
                .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?
            {
                let entry = entry.map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
                visit(&entry.path(), staging, umask, modified)?;
            }
            #[cfg(unix)]
            if path != staging {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755 & !umask))
                    .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
            }
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666 & !umask))
                    .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
            }
            File::options()
                .write(true)
                .open(path)
                .and_then(|file| file.set_times(FileTimes::new().set_modified(modified)))
                .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
        }
        Ok(())
    }

    visit(staging, staging, umask, SystemTime::now())
}

fn preserve_unchanged_zip_files(
    location: &Path,
    staging: &Path,
    before: &BTreeMap<String, SnapshotEntry>,
) -> Result<(), SyncError> {
    let after = snapshot_tree(staging)?;
    for (relative, before_entry) in before {
        if relative == ".info" {
            continue;
        }
        let SnapshotEntry::File {
            digest: before_digest,
            ..
        } = before_entry
        else {
            continue;
        };
        let Some(SnapshotEntry::File {
            digest: after_digest,
            ..
        }) = after.get(relative)
        else {
            continue;
        };
        if before_digest == after_digest {
            let source = location.join(relative);
            let destination = staging.join(relative);
            crate::file_copy::copy_file(&source, &destination).map_err(|e| {
                SyncError::Io(format!(
                    "cannot preserve unchanged zip entry {}: {e}",
                    source.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn fetch_zip_archive(
    uri: &str,
    archive: &Path,
    headers: &Path,
    etag: Option<&str>,
    options: &SyncOptions,
) -> Result<ZipFetch, SyncError> {
    if let Some(source) = local_zip_source(uri)? {
        copy_zip_file(source, archive, options.zip_max_archive_bytes)?;
        return Ok(ZipFetch::Modified(None));
    }

    let response = curl_download(
        uri,
        archive,
        headers,
        etag,
        options.zip_max_archive_bytes,
        options,
        "curl zip snapshot",
    )?;
    match response.status {
        304 => Ok(ZipFetch::Unchanged),
        200..=299 => Ok(ZipFetch::Modified(response.etag)),
        status => Err(SyncError::Io(format!(
            "zip snapshot request returned HTTP {status}"
        ))),
    }
}

fn fetch_zip_signature(
    uri: &str,
    signature: &Path,
    headers: &Path,
    options: &SyncOptions,
) -> Result<(), SyncError> {
    if let Some(source) = local_zip_source(uri)? {
        let source = sidecar_path(source, "gpgsig");
        if !source.is_file() {
            return Err(SyncError::Verification(format!(
                "detached signature is missing: {}",
                source.display()
            )));
        }
        return copy_zip_file(&source, signature, MAX_ZIP_SIGNATURE_BYTES)
            .map_err(|error| SyncError::Verification(error.to_string()));
    }

    let signature_uri = sidecar_uri(uri, "gpgsig");
    let response = curl_download(
        &signature_uri,
        signature,
        headers,
        None,
        MAX_ZIP_SIGNATURE_BYTES,
        options,
        "curl zip signature",
    )
    .map_err(|error| SyncError::Verification(error.to_string()))?;
    if !(200..=299).contains(&response.status) {
        return Err(SyncError::Verification(format!(
            "zip signature request returned HTTP {}",
            response.status
        )));
    }
    Ok(())
}

fn local_zip_source(uri: &str) -> Result<Option<&Path>, SyncError> {
    if let Some(path) = uri.strip_prefix("file://") {
        return Ok(Some(Path::new(path)));
    }
    if uri.starts_with("http://") || uri.starts_with("https://") {
        return Ok(None);
    }
    if uri.contains("://") {
        return Err(SyncError::InvalidConfig(format!(
            "zipfile does not support this sync-uri scheme: {uri}"
        )));
    }
    Ok(Some(Path::new(uri)))
}

fn copy_zip_file(source: &Path, destination: &Path, max_bytes: u64) -> Result<(), SyncError> {
    if !source.is_file() {
        return Err(SyncError::SourceMissing(source.display().to_string()));
    }
    enforce_file_size(source, max_bytes, "zip download")?;
    let mut input =
        File::open(source).map_err(|e| SyncError::Io(format!("{}: {e}", source.display())))?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|e| SyncError::Io(format!("{}: {e}", destination.display())))?;
    let copied = std::io::copy(
        &mut input.by_ref().take(max_bytes.saturating_add(1)),
        &mut output,
    )
    .map_err(|e| SyncError::Io(format!("{}: {e}", destination.display())))?;
    if copied > max_bytes {
        drop(output);
        let _ = std::fs::remove_file(destination);
        return Err(SyncError::UnsafeArchive(format!(
            "zip download exceeds the {max_bytes}-byte limit"
        )));
    }
    Ok(())
}

fn enforce_file_size(path: &Path, max_bytes: u64, context: &str) -> Result<(), SyncError> {
    let size = std::fs::metadata(path)
        .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?
        .len();
    if size > max_bytes {
        return Err(SyncError::UnsafeArchive(format!(
            "{context} is {size} bytes, exceeding the {max_bytes}-byte limit"
        )));
    }
    Ok(())
}

fn sidecar_uri(uri: &str, suffix: &str) -> String {
    let split = uri.find(['?', '#']).unwrap_or(uri.len());
    format!("{}.{suffix}{}", &uri[..split], &uri[split..])
}

fn curl_download(
    uri: &str,
    destination: &Path,
    headers: &Path,
    etag: Option<&str>,
    max_bytes: u64,
    options: &SyncOptions,
    context: &str,
) -> Result<HttpResponse, SyncError> {
    run_command(
        || {
            remove_tree_if_present(destination)?;
            remove_tree_if_present(headers)?;
            prepare_command_output(destination, options)?;
            prepare_command_output(headers, options)?;
            let mut command = Command::new("curl");
            command.args([
                "--disable",
                "--fail",
                "--location",
                "--silent",
                "--show-error",
                "--proto",
                "=http,https",
                "--proto-redir",
                "=http,https",
            ]);
            command
                .arg("--max-filesize")
                .arg(max_bytes.to_string())
                .arg("--dump-header")
                .arg(headers)
                .arg("--output")
                .arg(destination);
            if let Some(etag) = etag {
                command
                    .arg("--header")
                    .arg(format!("If-None-Match: {etag}"));
            }
            command.arg("--").arg(uri);
            Ok(command)
        },
        context,
        options,
        true,
    )?;
    let response = parse_http_response(headers)?;
    if response.status != 304 {
        enforce_file_size(destination, max_bytes, context)?;
    }
    Ok(response)
}

fn prepare_command_output(path: &Path, options: &SyncOptions) -> Result<(), SyncError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?;
    apply_path_identity(path, options)
}

fn parse_http_response(path: &Path) -> Result<HttpResponse, SyncError> {
    let contents =
        std::fs::read(path).map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
    let mut status = None;
    let mut etag = None;
    for raw_line in contents.split(|byte| *byte == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.starts_with(b"HTTP/") {
            let line = std::str::from_utf8(line).map_err(|_| {
                SyncError::Io("HTTP response status is not valid UTF-8".to_string())
            })?;
            status = line
                .split_whitespace()
                .nth(1)
                .and_then(|value| value.parse::<u16>().ok());
            etag = None;
            continue;
        }
        let Some(_) = status else {
            continue;
        };
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("etag") {
            let value = value.trim();
            if value.is_empty()
                || value.chars().any(char::is_control)
                || value.split_whitespace().count() != 1
            {
                return Err(SyncError::Io("invalid ETag response header".to_string()));
            }
            etag = Some(value.to_string());
        }
    }
    let status = status.ok_or_else(|| {
        SyncError::Io(format!(
            "curl produced no HTTP status in {}",
            path.display()
        ))
    })?;
    Ok(HttpResponse { status, etag })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ZipEntryKind {
    Directory,
    File,
}

struct ZipEntry {
    path: PathBuf,
    kind: ZipEntryKind,
}

fn extract_zip_archive(
    archive: &Path,
    config: &SyncConfig,
    options: &SyncOptions,
) -> Result<PathBuf, SyncError> {
    let prefix = inspect_zip_archive(archive, options)?;
    let extracted = unique_sibling(&config.location, "zip-extract");
    let staging = unique_sibling(&config.location, "zip");
    std::fs::create_dir(&extracted)
        .map_err(|e| SyncError::Io(format!("{}: {e}", extracted.display())))?;
    apply_tree_identity(&extracted, options)?;

    let result = (|| {
        run_command(
            || {
                let mut command = Command::new("unzip");
                command
                    .args(["-qq", "-o", "--"])
                    .arg(archive)
                    .arg("-d")
                    .arg(&extracted)
                    .env("LC_ALL", "C")
                    .env_remove("UNZIP")
                    .env_remove("UNZIPOPT");
                Ok(command)
            },
            "unzip repository snapshot",
            options,
            false,
        )
        .map_err(zip_archive_command_error)?;
        validate_extracted_zip_tree(&extracted)?;
        enforce_extracted_zip_limits(
            &extracted,
            options.zip_max_entries,
            options.zip_max_extracted_bytes,
        )?;

        let source = if prefix.as_os_str().is_empty() {
            extracted.clone()
        } else {
            extracted.join(&prefix)
        };
        if !source.is_dir() {
            return Err(SyncError::UnsafeArchive(format!(
                "zip snapshot root is missing: {}",
                prefix.display()
            )));
        }
        std::fs::rename(&source, &staging)
            .map_err(|e| SyncError::Io(format!("{}: {e}", staging.display())))?;
        if !prefix.as_os_str().is_empty() {
            remove_tree_if_present(&extracted)?;
        }
        validate_extracted_zip_tree(&staging)?;
        validate_zip_repo_name(&staging, &config.name)
    })();

    if let Err(error) = result {
        let _ = remove_tree_if_present(&staging);
        let _ = remove_tree_if_present(&extracted);
        return Err(error);
    }
    Ok(staging)
}

fn inspect_zip_archive(archive: &Path, options: &SyncOptions) -> Result<PathBuf, SyncError> {
    let header_path = sidecar_path(archive, "header");
    let totals_path = sidecar_path(archive, "totals");
    let names_path = sidecar_path(archive, "names");
    let listing_path = sidecar_path(archive, "listing");
    let result = (|| {
        let mut header = Command::new("zipinfo");
        header
            .args(["-h", "--"])
            .arg(archive)
            .env("LC_ALL", "C")
            .env_remove("ZIPINFO")
            .env_remove("ZIPINFOOPT");
        command_stdout_file(header, "zipinfo header", &header_path, options)
            .map_err(zip_archive_command_error)?;

        let mut totals = Command::new("zipinfo");
        totals
            .args(["-t", "--"])
            .arg(archive)
            .env("LC_ALL", "C")
            .env_remove("ZIPINFO")
            .env_remove("ZIPINFOOPT");
        command_stdout_file(totals, "zipinfo totals", &totals_path, options)
            .map_err(zip_archive_command_error)?;

        let (entries, extracted_bytes) = parse_zip_summary(
            &read_small_zipinfo(&header_path)?,
            &read_small_zipinfo(&totals_path)?,
        )?;
        if entries > options.zip_max_entries {
            return Err(SyncError::UnsafeArchive(format!(
                "zip snapshot has {entries} entries, exceeding the {}-entry limit",
                options.zip_max_entries
            )));
        }
        if extracted_bytes > options.zip_max_extracted_bytes {
            return Err(SyncError::UnsafeArchive(format!(
                "zip snapshot expands to {extracted_bytes} bytes, exceeding the {}-byte limit",
                options.zip_max_extracted_bytes
            )));
        }

        let mut names = Command::new("zipinfo");
        names
            .args(["-1", "--"])
            .arg(archive)
            .env("LC_ALL", "C")
            .env_remove("ZIPINFO")
            .env_remove("ZIPINFOOPT");
        command_stdout_file(names, "zipinfo names", &names_path, options)
            .map_err(zip_archive_command_error)?;

        let mut listing = Command::new("zipinfo");
        listing
            .args(["-l", "--"])
            .arg(archive)
            .env("LC_ALL", "C")
            .env_remove("ZIPINFO")
            .env_remove("ZIPINFOOPT");
        command_stdout_file(listing, "zipinfo listing", &listing_path, options)
            .map_err(zip_archive_command_error)?;

        let names = parse_zip_names(
            &std::fs::read(&names_path)
                .map_err(|e| SyncError::Io(format!("{}: {e}", names_path.display())))?,
        )?;
        let listing = std::fs::read_to_string(&listing_path)
            .map_err(|e| SyncError::UnsafeArchive(format!("zipinfo output: {e}")))?;
        let kinds = parse_zip_kinds(&listing, names.len())?;
        if names.len() != entries {
            return Err(SyncError::UnsafeArchive(
                "zip entry count changed between inspection passes".to_string(),
            ));
        }
        validate_zip_entries(names, kinds)
    })();

    let cleanup = [&listing_path, &names_path, &totals_path, &header_path]
        .into_iter()
        .try_for_each(|path| remove_tree_if_present(path));
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(prefix), Ok(())) => Ok(prefix),
    }
}

fn read_small_zipinfo(path: &Path) -> Result<String, SyncError> {
    let metadata =
        std::fs::metadata(path).map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
    if metadata.len() > 64 * 1024 {
        return Err(SyncError::UnsafeArchive(
            "zipinfo summary exceeds 64 KiB".to_string(),
        ));
    }
    std::fs::read_to_string(path)
        .map_err(|e| SyncError::UnsafeArchive(format!("zipinfo output: {e}")))
}

fn parse_zip_summary(header: &str, totals: &str) -> Result<(usize, u64), SyncError> {
    let entries = header
        .rsplit_once("number of entries:")
        .and_then(|(_, value)| value.split_whitespace().next())
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| SyncError::UnsafeArchive("zipinfo entry count is missing".to_string()))?;
    let mut fields = totals.trim().split(',');
    let total_entries = fields
        .next()
        .and_then(|field| field.split_whitespace().next())
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| SyncError::UnsafeArchive("zipinfo totals count is invalid".to_string()))?;
    let extracted_bytes = fields
        .next()
        .and_then(|field| field.split_whitespace().next())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| SyncError::UnsafeArchive("zipinfo expanded size is invalid".to_string()))?;
    if entries != total_entries {
        return Err(SyncError::UnsafeArchive(
            "zipinfo summary entry counts disagree".to_string(),
        ));
    }
    Ok((entries, extracted_bytes))
}

fn enforce_extracted_zip_limits(
    root: &Path,
    max_entries: usize,
    max_bytes: u64,
) -> Result<(), SyncError> {
    let mut pending = vec![root.to_path_buf()];
    let mut entries = 0_usize;
    let mut bytes = 0_u64;
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory)
            .map_err(|e| SyncError::Io(format!("{}: {e}", directory.display())))?
        {
            let entry = entry.map_err(|e| SyncError::Io(e.to_string()))?;
            let metadata = std::fs::symlink_metadata(entry.path())
                .map_err(|e| SyncError::Io(format!("{}: {e}", entry.path().display())))?;
            entries = entries.checked_add(1).ok_or_else(|| {
                SyncError::UnsafeArchive("zip extracted entry count overflowed".to_string())
            })?;
            if entries > max_entries {
                return Err(SyncError::UnsafeArchive(format!(
                    "zip extraction produced more than {max_entries} entries"
                )));
            }
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                bytes = bytes.checked_add(metadata.len()).ok_or_else(|| {
                    SyncError::UnsafeArchive("zip extracted size overflowed".to_string())
                })?;
                if bytes > max_bytes {
                    return Err(SyncError::UnsafeArchive(format!(
                        "zip extraction exceeds the {max_bytes}-byte limit"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn command_stdout_file(
    mut command: Command,
    context: &str,
    path: &Path,
    options: &SyncOptions,
) -> Result<(), SyncError> {
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
    configure_sync_command(&mut command, options)?;
    set_command_umask(&mut command, options.repository_umask);
    run_command_once_with_stdout(command, context, options.timeout, 1, Stdio::from(output))
}

fn command_stderr(
    mut command: Command,
    context: &str,
    options: &SyncOptions,
) -> Result<Vec<u8>, SyncError> {
    configure_sync_command(&mut command, options)?;
    set_command_umask(&mut command, options.repository_umask);
    run_command_once_capture_stderr(command, context, options.timeout, 1, Stdio::null())
}

fn zip_archive_command_error(error: SyncError) -> SyncError {
    match error {
        error @ (SyncError::CommandFailed { .. } | SyncError::CommandTimedOut { .. }) => {
            SyncError::UnsafeArchive(error.to_string())
        }
        error => error,
    }
}

fn parse_zip_names(contents: &[u8]) -> Result<Vec<String>, SyncError> {
    let contents = std::str::from_utf8(contents)
        .map_err(|_| SyncError::UnsafeArchive("zip entry names are not valid UTF-8".to_string()))?;
    if contents.contains('\r') {
        return Err(SyncError::UnsafeArchive(
            "zip entry name contains a carriage return".to_string(),
        ));
    }
    let contents = contents.strip_suffix('\n').unwrap_or(contents);
    if contents.is_empty() {
        return Ok(Vec::new());
    }
    Ok(contents.split('\n').map(str::to_string).collect())
}

fn parse_zip_kinds(listing: &str, expected_entries: usize) -> Result<Vec<ZipEntryKind>, SyncError> {
    let lines = listing.lines().collect::<Vec<_>>();
    let (header_index, declared_entries) = lines
        .iter()
        .enumerate()
        .find_map(|(index, line)| {
            line.split_once("number of entries: ")
                .and_then(|(_, count)| {
                    count
                        .split_whitespace()
                        .next()
                        .and_then(|count| count.parse::<usize>().ok())
                        .map(|count| (index, count))
                })
        })
        .ok_or_else(|| SyncError::UnsafeArchive("zipinfo entry count is missing".to_string()))?;
    if declared_entries != expected_entries
        || lines.len() <= header_index.saturating_add(declared_entries + 1)
    {
        return Err(SyncError::UnsafeArchive(
            "zip entry listing count does not match the archive".to_string(),
        ));
    }

    let mut kinds = Vec::with_capacity(declared_entries);
    for line in &lines[header_index + 1..=header_index + declared_entries] {
        let mode = line
            .split_whitespace()
            .next()
            .and_then(|mode| mode.chars().next())
            .ok_or_else(|| SyncError::UnsafeArchive("invalid zipinfo entry row".to_string()))?;
        kinds.push(match mode {
            'd' => ZipEntryKind::Directory,
            '-' | '?' => ZipEntryKind::File,
            _ => {
                return Err(SyncError::UnsafeArchive(format!(
                    "zip entry has unsupported type marker {mode:?}"
                )));
            }
        });
    }
    let summary = lines[header_index + declared_entries + 1];
    if !summary.starts_with(&format!("{declared_entries} file")) {
        return Err(SyncError::UnsafeArchive(
            "zip entry listing contains an embedded line break".to_string(),
        ));
    }
    Ok(kinds)
}

fn validate_zip_entries(
    names: Vec<String>,
    kinds: Vec<ZipEntryKind>,
) -> Result<PathBuf, SyncError> {
    let mut entries = Vec::with_capacity(names.len());
    let mut paths = BTreeMap::new();
    for (name, kind) in names.into_iter().zip(kinds) {
        let path = validate_zip_path(&name, kind)?;
        if paths.insert(path.clone(), kind).is_some() {
            return Err(SyncError::UnsafeArchive(format!(
                "duplicate zip entry: {}",
                path.display()
            )));
        }
        entries.push(ZipEntry { path, kind });
    }

    for entry in &entries {
        let mut parent = entry.path.parent();
        while let Some(path) = parent.filter(|path| !path.as_os_str().is_empty()) {
            if paths.get(path) == Some(&ZipEntryKind::File) {
                return Err(SyncError::UnsafeArchive(format!(
                    "zip entry is nested below a file: {}",
                    entry.path.display()
                )));
            }
            parent = path.parent();
        }
    }

    let mut prefixes = BTreeSet::new();
    for entry in &entries {
        if entry.kind == ZipEntryKind::Directory
            && entry
                .path
                .file_name()
                .is_some_and(|name| name == "profiles")
        {
            prefixes.insert(
                entry
                    .path
                    .parent()
                    .unwrap_or_else(|| Path::new(""))
                    .to_path_buf(),
            );
        }
        if entry.kind == ZipEntryKind::File
            && entry
                .path
                .file_name()
                .is_some_and(|name| name == "repo_name")
            && entry
                .path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "profiles")
        {
            prefixes.insert(
                entry
                    .path
                    .parent()
                    .and_then(Path::parent)
                    .unwrap_or_else(|| Path::new(""))
                    .to_path_buf(),
            );
        }
    }
    if prefixes.len() != 1 {
        return Err(SyncError::UnsafeArchive(
            "zip archive must contain one repository profiles directory".to_string(),
        ));
    }
    let prefix = prefixes.pop_first().expect("one prefix");
    if !prefix.as_os_str().is_empty() {
        for entry in &entries {
            if entry.path == prefix {
                if entry.kind == ZipEntryKind::Directory {
                    continue;
                }
            } else if entry.path.starts_with(&prefix)
                || (entry.kind == ZipEntryKind::Directory && prefix.starts_with(&entry.path))
            {
                continue;
            }
            return Err(SyncError::UnsafeArchive(format!(
                "zip entry is outside repository root {}: {}",
                prefix.display(),
                entry.path.display()
            )));
        }
    }
    Ok(prefix)
}

fn validate_zip_path(name: &str, kind: ZipEntryKind) -> Result<PathBuf, SyncError> {
    if name.is_empty()
        || name.starts_with('/')
        || name.contains('\\')
        || name.chars().any(char::is_control)
    {
        return Err(SyncError::UnsafeArchive(format!(
            "unsafe zip entry path: {name:?}"
        )));
    }
    let directory_marker = name.ends_with('/');
    if directory_marker && kind != ZipEntryKind::Directory {
        return Err(SyncError::UnsafeArchive(format!(
            "zip file entry ends with a directory marker: {name:?}"
        )));
    }
    let name = name.strip_suffix('/').unwrap_or(name);
    let components = name.split('/').collect::<Vec<_>>();
    if components.is_empty()
        || components
            .iter()
            .any(|component| component.is_empty() || matches!(*component, "." | ".."))
        || components[0].ends_with(':')
    {
        return Err(SyncError::UnsafeArchive(format!(
            "unsafe zip entry path: {name:?}"
        )));
    }
    Ok(components.into_iter().collect())
}

fn validate_extracted_zip_tree(root: &Path) -> Result<(), SyncError> {
    let metadata = std::fs::symlink_metadata(root)
        .map_err(|e| SyncError::UnsafeArchive(format!("{}: {e}", root.display())))?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(SyncError::UnsafeArchive(format!(
            "extracted zip root is not a directory: {}",
            root.display()
        )));
    }
    for entry in std::fs::read_dir(root)
        .map_err(|e| SyncError::UnsafeArchive(format!("{}: {e}", root.display())))?
    {
        let entry =
            entry.map_err(|e| SyncError::UnsafeArchive(format!("{}: {e}", root.display())))?;
        let file_type = entry
            .file_type()
            .map_err(|e| SyncError::UnsafeArchive(format!("{}: {e}", entry.path().display())))?;
        if file_type.is_dir() {
            validate_extracted_zip_tree(&entry.path())?;
        } else if !file_type.is_file() {
            return Err(SyncError::UnsafeArchive(format!(
                "extracted zip entry is not a regular file: {}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

fn validate_zip_repo_name(staging: &Path, repo_name: &str) -> Result<(), SyncError> {
    let path = staging.join("profiles/repo_name");
    let extracted = std::fs::read_to_string(&path)
        .map_err(|e| SyncError::UnsafeArchive(format!("{}: {e}", path.display())))?;
    if extracted.lines().next().map(str::trim) != Some(repo_name) {
        return Err(SyncError::UnsafeArchive(format!(
            "zip snapshot repository name does not match {repo_name}"
        )));
    }
    Ok(())
}

/// Production sync backend that selects the adapter configured for each repo.
#[derive(Debug, Default, Clone)]
pub struct SyncDispatcher;

/// A dispatcher carrying the per-repository sync controls that do not fit the
/// compatibility [`SyncConfig`] shape yet.
#[derive(Debug, Clone)]
pub struct ConfiguredSyncDispatcher {
    options: SyncOptions,
}

impl SyncDispatcher {
    pub fn configured(options: SyncOptions) -> ConfiguredSyncDispatcher {
        ConfiguredSyncDispatcher { options }
    }
}

impl ConfiguredSyncDispatcher {
    /// Runs `<config-root>/etc/portage/postsync.d` once after all requested
    /// repositories have completed. Global hooks receive no arguments.
    pub fn run_global_post_sync_hooks(&self) -> Result<(), SyncError> {
        run_hook_directory(&self.options, "postsync.d", None)
    }
}

impl SyncBackend for SyncDispatcher {
    fn sync(&mut self, config: &SyncConfig) -> Result<SyncOutcome, SyncError> {
        sync_dispatch(config, &SyncOptions::default())
    }
}

impl SyncBackend for ConfiguredSyncDispatcher {
    fn sync(&mut self, config: &SyncConfig) -> Result<SyncOutcome, SyncError> {
        sync_dispatch(config, &self.options)
    }
}

fn validate_sync_paths(config: &SyncConfig, options: &SyncOptions) -> Result<(), SyncError> {
    let location = canonical_location_slot(&config.location)?;
    for (path, label) in options
        .revision_history
        .as_ref()
        .map(|history| (&history.directory, "revision history directory"))
        .into_iter()
        .chain(
            options
                .rcu
                .as_ref()
                .map(|rcu| (&rcu.store, "sync RCU store")),
        )
        .chain(
            options
                .openpgp_policy
                .as_ref()
                .map(|policy| (&policy.state_directory, "OpenPGP state directory")),
        )
    {
        let auxiliary = canonical_target(path)?;
        if auxiliary.starts_with(&location) || location.starts_with(&auxiliary) {
            return Err(SyncError::InvalidConfig(format!(
                "{label} overlaps repository location: {} and {}",
                path.display(),
                config.location.display()
            )));
        }
    }
    Ok(())
}

fn canonical_location_slot(path: &Path) -> Result<PathBuf, SyncError> {
    let parent = path.parent().ok_or_else(|| {
        SyncError::InvalidConfig(format!(
            "repository location has no parent: {}",
            path.display()
        ))
    })?;
    let mut resolved = canonical_target(parent)?;
    resolved.push(
        path.file_name()
            .expect("validated repository location has a file name"),
    );
    Ok(resolved)
}

#[cfg(unix)]
struct RepositorySyncLock {
    _lock: AdvisoryLock,
}

#[cfg(unix)]
impl RepositorySyncLock {
    fn acquire(config: &SyncConfig, options: &SyncOptions) -> Result<Self, SyncError> {
        let parent = config
            .location
            .parent()
            .expect("validated location has parent");
        std::fs::create_dir_all(parent)
            .map_err(|error| SyncError::Io(format!("{}: {error}", parent.display())))?;
        let relative = repository_lock_name(&config.location);
        let lock_path = parent.join(&relative);
        let lock = match AdvisoryLock::try_acquire(parent, &relative) {
            Ok(lock) => lock,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(SyncError::Locked {
                    path: lock_path.clone(),
                    holder: lock_holder_diagnostic(&lock_path),
                });
            }
            Err(error) => {
                return Err(SyncError::Io(format!(
                    "cannot acquire repository sync lock {}: {error}",
                    lock_path.display()
                )));
            }
        };
        write_lock_holder(&lock_path, config)?;
        apply_path_identity(&lock_path, options)?;
        Ok(Self { _lock: lock })
    }
}

#[cfg(not(unix))]
struct RepositorySyncLock;

#[cfg(not(unix))]
impl RepositorySyncLock {
    fn acquire(_config: &SyncConfig, _options: &SyncOptions) -> Result<Self, SyncError> {
        Ok(Self)
    }
}

fn repository_lock_name(location: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(
        location
            .file_name()
            .expect("validated repository location has a file name"),
    );
    name.push(".diverge-sync.lock");
    PathBuf::from(name)
}

fn write_lock_holder(path: &Path, config: &SyncConfig) -> Result<(), SyncError> {
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let contents = format!(
        "pid={}\nstarted_unix={started}\nrepository={}\n",
        std::process::id(),
        config.name
    );
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?;
    std::io::Write::write_all(&mut file, contents.as_bytes())
        .and_then(|()| file.sync_data())
        .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))
}

fn lock_holder_diagnostic(path: &Path) -> String {
    let Ok(contents) = read_bounded(path, 4096) else {
        return "holder metadata is unavailable".to_string();
    };
    let text = String::from_utf8_lossy(&contents);
    let pid = text
        .lines()
        .find_map(|line| line.strip_prefix("pid="))
        .and_then(|value| value.parse::<u32>().ok());
    match pid {
        Some(pid) if process_is_alive(pid) == Some(false) => {
            format!("recorded holder pid {pid} is stale while the lock remains held")
        }
        Some(pid) => format!("held by pid {pid}"),
        None => "holder metadata is malformed".to_string(),
    }
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> Option<bool> {
    use std::os::raw::c_int;

    unsafe extern "C" {
        fn kill(pid: c_int, signal: c_int) -> c_int;
    }
    let pid = c_int::try_from(pid).ok()?;
    // SAFETY: signal zero performs existence/permission checking only.
    if unsafe { kill(pid, 0) } == 0 {
        Some(true)
    } else {
        let error = std::io::Error::last_os_error();
        Some(error.kind() == std::io::ErrorKind::PermissionDenied)
    }
}

#[cfg(not(unix))]
fn process_is_alive(_pid: u32) -> Option<bool> {
    None
}

fn sync_dispatch(config: &SyncConfig, options: &SyncOptions) -> Result<SyncOutcome, SyncError> {
    let backend = match config.sync_type {
        SyncType::Rsync => sync_rsync,
        SyncType::Git => sync_git,
        SyncType::WebRsync => sync_webrsync,
        SyncType::ZipFile => sync_zipfile,
        SyncType::Local => sync_local,
    };
    let outcome = sync_one(config, options, backend)?;
    run_repository_post_sync_hooks(config, options, outcome.updated)?;
    Ok(outcome)
}

/// Runs `repo.postsync.d` for one synced repository unless
/// `sync-hooks-only-on-change` is set and nothing changed.
pub fn run_repository_post_sync_hooks(
    config: &SyncConfig,
    options: &SyncOptions,
    updated: bool,
) -> Result<(), SyncError> {
    if options.post_sync_config_root.is_some() && (!options.hooks_only_on_change || updated) {
        run_post_sync_hooks(config, options)?;
    }
    Ok(())
}

fn sync_one(
    config: &SyncConfig,
    options: &SyncOptions,
    backend: fn(&SyncConfig, &SyncOptions) -> Result<SyncOutcome, SyncError>,
) -> Result<SyncOutcome, SyncError> {
    config.validate()?;
    options.validate()?;
    validate_sync_paths(config, options)?;
    let _lock = RepositorySyncLock::acquire(config, options)?;
    backend(config, options)
}

fn validate_openpgp_key(options: &SyncOptions) -> Result<(), SyncError> {
    if let Some(key) = &options.openpgp_key {
        let metadata = std::fs::metadata(key).map_err(|error| {
            SyncError::Verification(format!(
                "OpenPGP key is missing or unreadable: {}: {error}",
                key.display()
            ))
        })?;
        if !metadata.file_type().is_file() || metadata.len() > 16 * 1024 * 1024 {
            return Err(SyncError::Verification(format!(
                "OpenPGP key is not a regular file of at most 16 MiB: {}",
                key.display()
            )));
        }
        if key.to_str().is_none_or(|path| path.contains(['\n', '\r'])) {
            return Err(SyncError::InvalidConfig(
                "OpenPGP key path cannot be represented in repos.conf".to_string(),
            ));
        }
    }
    Ok(())
}

fn validate_required_openpgp_key(options: &SyncOptions, purpose: &str) -> Result<(), SyncError> {
    if options.openpgp_key.is_none() {
        return Err(SyncError::Verification(format!(
            "{purpose} requires an OpenPGP key"
        )));
    }
    validate_openpgp_key(options)
}

fn newest_snapshot(source: &Path) -> Result<Option<PathBuf>, SyncError> {
    let snapshots = if source.join("snapshots").is_dir() {
        source.join("snapshots")
    } else {
        source.to_path_buf()
    };
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(&snapshots)
        .map_err(|e| SyncError::Io(format!("{}: {e}", snapshots.display())))?
    {
        let entry = entry.map_err(|e| SyncError::Io(format!("{}: {e}", snapshots.display())))?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if path.is_file()
            && [".tar", ".tar.xz", ".tar.bz2"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
            && (name.starts_with("gentoo-") || name.starts_with("portage-"))
        {
            candidates.push(path);
        }
    }
    candidates.sort();
    Ok(candidates.pop())
}

fn sync_web_snapshot(
    config: &SyncConfig,
    snapshot: &Path,
    options: &SyncOptions,
) -> Result<SyncOutcome, SyncError> {
    enforce_file_size(snapshot, options.zip_max_archive_bytes, "webrsync snapshot")?;
    verify_snapshot_checksum(snapshot)?;
    let evidence = options
        .openpgp_key
        .as_ref()
        .map(|key| verify_snapshot_signature(snapshot, key, options))
        .transpose()?
        .map(|signature| VerificationEvidence {
            signature,
            repository_timestamp: None,
        });

    let before = snapshot_tree(&config.location)?;
    let staging = unique_sibling(&config.location, "snapshot");
    std::fs::create_dir(&staging)
        .map_err(|e| SyncError::Io(format!("{}: {e}", staging.display())))?;
    if let Err(error) = extract_snapshot(snapshot, &staging, &config.name, options) {
        let _ = remove_tree_if_present(&staging);
        return Err(error);
    }
    finish_staged_sync(config, options, before, &staging, evidence)
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(".");
    value.push(suffix);
    PathBuf::from(value)
}

fn verify_snapshot_checksum(snapshot: &Path) -> Result<(), SyncError> {
    let sidecar = sidecar_path(snapshot, "md5sum");
    let manifest = std::fs::read_to_string(&sidecar)
        .map_err(|e| SyncError::Verification(format!("cannot read {}: {e}", sidecar.display())))?;
    let expected = manifest
        .split_whitespace()
        .next()
        .filter(|value| value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| {
            SyncError::Verification(format!("invalid checksum manifest: {}", sidecar.display()))
        })?;
    let actual = digest_file::<Md5>(snapshot)?;
    if !expected.eq_ignore_ascii_case(&actual) {
        return Err(SyncError::Verification(format!(
            "MD5 mismatch for {}",
            snapshot.display()
        )));
    }
    Ok(())
}

fn verify_snapshot_signature(
    snapshot: &Path,
    key: &Path,
    options: &SyncOptions,
) -> Result<VerifiedSignature, SyncError> {
    let signature = sidecar_path(snapshot, "gpgsig");
    if !signature.is_file() {
        return Err(SyncError::Verification(format!(
            "detached signature is missing: {}",
            signature.display()
        )));
    }
    verify_openpgp_command(
        snapshot,
        key,
        options,
        "gpg verify detached signature",
        |home| {
            let mut command = isolated_gpg(home);
            command
                .args(["--status-fd", "2", "--verify", "--"])
                .arg(&signature)
                .arg(snapshot);
            command
        },
    )
}

fn verify_glep74_tree(
    root: &Path,
    key: &Path,
    options: &SyncOptions,
) -> Result<VerificationEvidence, SyncError> {
    let manifest = root.join("Manifest");
    if !manifest.is_file() {
        return Err(SyncError::Verification(format!(
            "GLEP 74 Manifest is missing: {}",
            manifest.display()
        )));
    }
    let verified = unique_sibling(&root.join(".manifest"), "verified");
    let signature =
        verify_openpgp_command(root, key, options, "gpg verify rsync Manifest", |home| {
            let mut command = isolated_gpg(home);
            command
                .args(["--status-fd", "2", "--output"])
                .arg(&verified)
                .args(["--decrypt", "--"])
                .arg(&manifest);
            command
        });
    let signature = match signature {
        Ok(signature) => signature,
        Err(error) => {
            let _ = std::fs::remove_file(&verified);
            return Err(error);
        }
    };
    if !verified.is_file() {
        let _ = std::fs::remove_file(&verified);
        return Err(SyncError::Verification(
            "OpenPGP verifier produced no GLEP 74 Manifest".to_string(),
        ));
    }
    let content = std::fs::read_to_string(&verified)
        .map_err(|e| SyncError::Verification(format!("{}: {e}", verified.display())));
    let _ = std::fs::remove_file(&verified);
    let content = content?;

    let mut expected = BTreeSet::from(["Manifest".to_string()]);
    let mut ignored = Vec::new();
    let mut visited = BTreeSet::new();
    let mut repository_timestamp = None;
    verify_glep74_manifest(
        root,
        Path::new("Manifest"),
        &content,
        &mut expected,
        &mut ignored,
        &mut visited,
        &mut repository_timestamp,
    )?;
    let repository_timestamp = repository_timestamp.ok_or_else(|| {
        SyncError::Verification("GLEP 74 Manifest has no TIMESTAMP entry".to_string())
    })?;

    for path in snapshot_tree(root)?.keys() {
        if expected.contains(path) || ignored.iter().any(|prefix| path_is_within(path, prefix)) {
            continue;
        }
        return Err(SyncError::Verification(format!(
            "file is not covered by GLEP 74 Manifest: {path}"
        )));
    }
    Ok(VerificationEvidence {
        signature,
        repository_timestamp: Some(repository_timestamp),
    })
}

#[allow(clippy::too_many_arguments)]
fn verify_glep74_manifest(
    root: &Path,
    manifest_relative: &Path,
    content: &str,
    expected: &mut BTreeSet<String>,
    ignored: &mut Vec<String>,
    visited: &mut BTreeSet<PathBuf>,
    repository_timestamp: &mut Option<u64>,
) -> Result<(), SyncError> {
    if !visited.insert(manifest_relative.to_path_buf()) {
        return Err(SyncError::Verification(format!(
            "recursive GLEP 74 Manifest: {}",
            manifest_relative.display()
        )));
    }
    let base = manifest_relative.parent().unwrap_or_else(|| Path::new(""));
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let fields = line.split_whitespace().collect::<Vec<_>>();
        match fields.as_slice() {
            ["TIMESTAMP", timestamp] if valid_glep74_timestamp(timestamp) => {
                let timestamp = parse_iso8601_utc(timestamp)?;
                if repository_timestamp.replace(timestamp).is_some() {
                    return Err(SyncError::Verification(
                        "GLEP 74 Manifest contains multiple TIMESTAMP entries".to_string(),
                    ));
                }
            }
            ["IGNORE", encoded] => {
                let relative = manifest_entry_path(base, encoded)?;
                ignored.push(relative.to_string_lossy().into_owned());
            }
            [kind @ ("DATA" | "MANIFEST"), encoded, size, hashes @ ..]
                if hashes.len() >= 2 && hashes.len().is_multiple_of(2) =>
            {
                let relative = manifest_entry_path(base, encoded)?;
                let display = relative.to_string_lossy().into_owned();
                if !expected.insert(display.clone()) {
                    return Err(SyncError::Verification(format!(
                        "duplicate GLEP 74 Manifest entry: {display}"
                    )));
                }
                verify_glep74_file(root, &relative, size, hashes)?;
                if *kind == "MANIFEST" {
                    let nested = std::fs::read_to_string(root.join(&relative)).map_err(|e| {
                        SyncError::Verification(format!("{}: {e}", relative.display()))
                    })?;
                    verify_glep74_manifest(
                        root,
                        &relative,
                        &nested,
                        expected,
                        ignored,
                        visited,
                        repository_timestamp,
                    )?;
                }
            }
            ["DIST", _, _, hashes @ ..] if hashes.len() >= 2 && hashes.len().is_multiple_of(2) => {}
            _ => {
                return Err(SyncError::Verification(format!(
                    "invalid GLEP 74 Manifest line: {line}"
                )));
            }
        }
    }
    Ok(())
}

fn manifest_entry_path(base: &Path, encoded: &str) -> Result<PathBuf, SyncError> {
    use std::path::Component;

    let decoded = decode_manifest_path(encoded)?;
    let path = base.join(decoded);
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(SyncError::Verification(format!(
            "unsafe GLEP 74 Manifest path: {encoded}"
        )));
    }
    Ok(path)
}

fn decode_manifest_path(encoded: &str) -> Result<String, SyncError> {
    let mut decoded = String::new();
    let mut chars = encoded.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            decoded.push(character);
            continue;
        }
        let marker = chars.next().ok_or_else(|| {
            SyncError::Verification(format!("invalid Manifest escape in {encoded}"))
        })?;
        let digits = match marker {
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => {
                return Err(SyncError::Verification(format!(
                    "invalid Manifest escape in {encoded}"
                )));
            }
        };
        let value = (0..digits)
            .map(|_| chars.next())
            .collect::<Option<String>>()
            .and_then(|digits| u32::from_str_radix(&digits, 16).ok())
            .and_then(char::from_u32)
            .filter(|character| *character != '\0')
            .ok_or_else(|| {
                SyncError::Verification(format!("invalid Manifest escape in {encoded}"))
            })?;
        decoded.push(value);
    }
    Ok(decoded)
}

fn verify_glep74_file(
    root: &Path,
    relative: &Path,
    size: &str,
    hashes: &[&str],
) -> Result<(), SyncError> {
    let expected_size = size
        .parse::<u64>()
        .map_err(|_| SyncError::Verification(format!("invalid size for {}", relative.display())))?;
    let path = root.join(relative);
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(|e| SyncError::Verification(format!("{}: {e}", relative.display())))?;
    if !metadata.file_type().is_file() || metadata.len() != expected_size {
        return Err(SyncError::Verification(format!(
            "size or type mismatch for {}",
            relative.display()
        )));
    }
    let data = std::fs::read(&path)
        .map_err(|e| SyncError::Verification(format!("{}: {e}", relative.display())))?;
    let mut checked = false;
    for [algorithm, expected] in hashes.as_chunks::<2>().0 {
        let Some(actual) = crate::manifest::checksum_str(&data, algorithm) else {
            continue;
        };
        checked = true;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(SyncError::Verification(format!(
                "{} mismatch for {}",
                algorithm,
                relative.display()
            )));
        }
    }
    if !checked {
        return Err(SyncError::Verification(format!(
            "no supported digest for {}",
            relative.display()
        )));
    }
    Ok(())
}

fn valid_glep74_timestamp(value: &str) -> bool {
    value.len() == 20
        && value.as_bytes()[4] == b'-'
        && value.as_bytes()[7] == b'-'
        && value.as_bytes()[10] == b'T'
        && value.as_bytes()[13] == b':'
        && value.as_bytes()[16] == b':'
        && value.as_bytes()[19] == b'Z'
        && value.bytes().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19) || byte.is_ascii_digit()
        })
}

fn parse_iso8601_utc(value: &str) -> Result<u64, SyncError> {
    if !valid_glep74_timestamp(value) {
        return Err(SyncError::Verification(format!(
            "invalid GLEP 74 timestamp: {value}"
        )));
    }
    let parse = |range: std::ops::Range<usize>| {
        value[range]
            .parse::<u32>()
            .map_err(|_| SyncError::Verification(format!("invalid GLEP 74 timestamp: {value}")))
    };
    let year = parse(0..4)?;
    let month = parse(5..7)?;
    let day = parse(8..10)?;
    let hour = parse(11..13)?;
    let minute = parse(14..16)?;
    let second = parse(17..19)?;
    utc_timestamp(year, month, day, hour, minute, second)
        .ok_or_else(|| SyncError::Verification(format!("invalid GLEP 74 timestamp: {value}")))
}

fn utc_timestamp(
    year: u32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<u64> {
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let month_days = [
        31,
        28 + u32::from(is_leap_year(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day == 0 || day > month_days[(month - 1) as usize] {
        return None;
    }
    let years = (1970..year)
        .map(|year| 365_u64 + u64::from(is_leap_year(year)))
        .sum::<u64>();
    let months = month_days[..(month - 1) as usize]
        .iter()
        .map(|days| u64::from(*days))
        .sum::<u64>();
    (years + months + u64::from(day - 1))
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3_600 + u64::from(minute) * 60 + u64::from(second))
}

fn is_leap_year(year: u32) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn path_is_within(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn digest_file<D>(path: &Path) -> Result<String, SyncError>
where
    D: Digest + Default,
{
    let mut file =
        File::open(path).map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
    let mut digest = D::default();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn extract_snapshot(
    snapshot: &Path,
    staging: &Path,
    repo_name: &str,
    options: &SyncOptions,
) -> Result<(), SyncError> {
    use std::path::Component;

    let decompressed = decompress_snapshot(snapshot, staging, options)?;
    let archive_path = decompressed.as_deref().unwrap_or(snapshot);
    let file = File::open(archive_path)
        .map_err(|e| SyncError::Io(format!("{}: {e}", archive_path.display())))?;
    let mut archive = tar::Archive::new(file);
    let entries = archive.entries().map_err(|e| {
        SyncError::UnsafeArchive(format!("cannot read {}: {e}", snapshot.display()))
    })?;
    let mut archive_root = None;
    let mut entry_count = 0_usize;
    let mut extracted_bytes = 0_u64;
    for entry in entries {
        let mut entry = entry.map_err(|e| SyncError::UnsafeArchive(e.to_string()))?;
        entry_count = entry_count.checked_add(1).ok_or_else(|| {
            SyncError::UnsafeArchive("snapshot entry count overflowed".to_string())
        })?;
        if entry_count > options.zip_max_entries {
            return Err(SyncError::UnsafeArchive(format!(
                "snapshot has more than {} entries",
                options.zip_max_entries
            )));
        }
        let entry_type = entry.header().entry_type();
        if entry_type.is_file() {
            extracted_bytes = extracted_bytes
                .checked_add(
                    entry
                        .header()
                        .size()
                        .map_err(|e| SyncError::UnsafeArchive(e.to_string()))?,
                )
                .ok_or_else(|| {
                    SyncError::UnsafeArchive("snapshot expanded size overflowed".to_string())
                })?;
            if extracted_bytes > options.zip_max_extracted_bytes {
                return Err(SyncError::UnsafeArchive(format!(
                    "snapshot expands beyond the {}-byte limit",
                    options.zip_max_extracted_bytes
                )));
            }
        }
        let path = entry
            .path()
            .map_err(|e| SyncError::UnsafeArchive(e.to_string()))?;
        let mut components = path.components();
        let Some(Component::Normal(root)) = components.next() else {
            return Err(SyncError::UnsafeArchive(format!(
                "entry has no safe snapshot root: {}",
                path.display()
            )));
        };
        if archive_root
            .get_or_insert_with(|| root.to_os_string())
            .as_os_str()
            != root
        {
            return Err(SyncError::UnsafeArchive(
                "archive contains multiple top-level roots".to_string(),
            ));
        }

        let mut relative = PathBuf::new();
        for component in components {
            let Component::Normal(component) = component else {
                return Err(SyncError::UnsafeArchive(format!(
                    "entry escapes the snapshot root: {}",
                    path.display()
                )));
            };
            relative.push(component);
        }
        if relative.as_os_str().is_empty() {
            if !entry.header().entry_type().is_dir() {
                return Err(SyncError::UnsafeArchive(
                    "snapshot root entry is not a directory".to_string(),
                ));
            }
            continue;
        }
        if relative.components().next().is_some_and(|component| {
            matches!(
                component.as_os_str().to_str(),
                Some("distfiles" | "local" | "packages")
            )
        }) {
            continue;
        }

        let destination = staging.join(&relative);
        if entry_type.is_dir() {
            std::fs::create_dir_all(&destination)
                .map_err(|e| SyncError::Io(format!("{}: {e}", destination.display())))?;
        } else if entry_type.is_file() {
            let parent = destination.parent().expect("relative file has parent");
            std::fs::create_dir_all(parent)
                .map_err(|e| SyncError::Io(format!("{}: {e}", parent.display())))?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&destination)
                .map_err(|e| SyncError::UnsafeArchive(format!("{}: {e}", relative.display())))?;
            std::io::copy(&mut entry, &mut output)
                .map_err(|e| SyncError::Io(format!("{}: {e}", destination.display())))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
                std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(mode))
                    .map_err(|e| SyncError::Io(format!("{}: {e}", destination.display())))?;
            }
        } else {
            return Err(SyncError::UnsafeArchive(format!(
                "unsupported entry type for {}",
                path.display()
            )));
        }
    }

    let repo_name_path = staging.join("profiles/repo_name");
    let extracted_name = std::fs::read_to_string(&repo_name_path)
        .map_err(|e| SyncError::UnsafeArchive(format!("{}: {e}", repo_name_path.display())))?;
    if extracted_name.lines().next().map(str::trim) != Some(repo_name) {
        return Err(SyncError::UnsafeArchive(format!(
            "snapshot repository name does not match {repo_name}"
        )));
    }
    if let Some(path) = decompressed {
        std::fs::remove_file(&path)
            .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
    }
    Ok(())
}

fn decompress_snapshot(
    snapshot: &Path,
    staging: &Path,
    options: &SyncOptions,
) -> Result<Option<PathBuf>, SyncError> {
    let Some(name) = snapshot.file_name().and_then(|name| name.to_str()) else {
        return Err(SyncError::UnsafeArchive(
            "snapshot filename is not valid UTF-8".to_string(),
        ));
    };
    let program = if name.ends_with(".tar.xz") {
        "xz"
    } else if name.ends_with(".tar.bz2") {
        "bzip2"
    } else if name.ends_with(".tar") {
        return Ok(None);
    } else {
        return Err(SyncError::UnsafeArchive(format!(
            "unsupported snapshot format: {name}"
        )));
    };

    let output_path = staging.join(".diverge-snapshot.tar");
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output_path)
        .map_err(|e| SyncError::Io(format!("{}: {e}", output_path.display())))?;
    let mut command = Command::new(program);
    command
        .args(["--decompress", "--stdout", "--"])
        .arg(snapshot);
    let output_limit = options
        .zip_max_extracted_bytes
        .saturating_add((options.zip_max_entries as u64).saturating_mul(1024))
        .saturating_add(10 * 1024);
    configure_sync_command(&mut command, options)?;
    set_command_umask(&mut command, options.repository_umask);
    set_command_file_size_limit(&mut command, output_limit);
    if let Err(error) =
        run_command_once_with_stdout(command, program, options.timeout, 1, Stdio::from(output))
    {
        let _ = std::fs::remove_file(&output_path);
        return Err(SyncError::UnsafeArchive(error.to_string()));
    }
    enforce_file_size(&output_path, output_limit, "decompressed snapshot")?;
    Ok(Some(output_path))
}

#[cfg(target_os = "linux")]
pub(crate) fn set_command_file_size_limit(command: &mut Command, max_bytes: u64) {
    use std::os::raw::c_int;
    use std::os::unix::process::CommandExt;

    #[repr(C)]
    struct RLimit64 {
        current: u64,
        maximum: u64,
    }
    unsafe extern "C" {
        fn prlimit64(
            pid: c_int,
            resource: c_int,
            new_limit: *const RLimit64,
            old_limit: *mut RLimit64,
        ) -> c_int;
    }
    const RLIMIT_FSIZE: c_int = 1;
    let requested = max_bytes;
    // SAFETY: both libc calls use a correctly laid out rlimit value, and only
    // async-signal-safe syscalls run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            let mut limits = RLimit64 {
                current: 0,
                maximum: 0,
            };
            if prlimit64(0, RLIMIT_FSIZE, std::ptr::null(), &mut limits) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            limits.current = requested.min(limits.maximum);
            if prlimit64(0, RLIMIT_FSIZE, &limits, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn set_command_file_size_limit(_command: &mut Command, _max_bytes: u64) {}

static SYNC_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn unique_sibling(location: &Path, label: &str) -> PathBuf {
    let parent = location.parent().unwrap_or_else(|| Path::new("."));
    let name = location
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repository");
    loop {
        let id = SYNC_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{name}.diverge-{label}-{}-{id}",
            std::process::id()
        ));
        if !candidate.exists() {
            return candidate;
        }
    }
}

fn cleanup_stale_git_staging(location: &Path) -> Result<(), SyncError> {
    let parent = location.parent().unwrap_or_else(|| Path::new("."));
    let name = location
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repository");
    let prefix = format!(".{name}.diverge-git-");
    let entries = std::fs::read_dir(parent)
        .map_err(|error| SyncError::Io(format!("{}: {error}", parent.display())))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| SyncError::Io(format!("{}: {error}", parent.display())))?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|candidate| candidate.starts_with(&prefix))
        {
            remove_tree_if_present(&entry.path())?;
        }
    }
    Ok(())
}

fn repository_revision(
    config: &SyncConfig,
    root: &Path,
    snapshot: &BTreeMap<String, SnapshotEntry>,
    options: &SyncOptions,
) -> Result<Option<String>, SyncError> {
    if options.revision_history.is_none()
        && options.openpgp_policy.is_none()
        && config.sync_type != SyncType::Git
    {
        return Ok(None);
    }
    if config.sync_type == SyncType::Git {
        if !root.join(".git").is_dir() {
            return Ok(None);
        }
        return git_output(root, options, &["rev-parse", "HEAD"], "git revision").map(Some);
    }
    Ok(Some(snapshot_revision(snapshot)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LastKnownGood {
    revision: String,
    repository_timestamp: u64,
    signature: VerifiedSignature,
}

fn validate_openpgp_candidate(
    config: &SyncConfig,
    options: &SyncOptions,
    staging: &Path,
    before_revision: Option<&str>,
    after_revision: Option<&str>,
    evidence: Option<VerificationEvidence>,
) -> Result<Option<LastKnownGood>, SyncError> {
    let Some(policy) = &options.openpgp_policy else {
        return Ok(None);
    };
    let evidence = evidence.ok_or_else(|| {
        SyncError::Verification("OpenPGP policy requires verified signature evidence".to_string())
    })?;
    let revision = after_revision.ok_or_else(|| {
        SyncError::Verification("cannot determine verified repository revision".to_string())
    })?;
    let repository_timestamp = match evidence.repository_timestamp {
        Some(timestamp) => timestamp,
        None => read_repository_timestamp(staging)?.ok_or_else(|| {
            SyncError::Freshness("verified repository contains no metadata timestamp".to_string())
        })?,
    };
    let now = unix_now()?;
    if repository_timestamp > now.saturating_add(policy.future_skew.as_secs()) {
        return Err(SyncError::Freshness(
            "repository timestamp is in the future".to_string(),
        ));
    }
    if policy
        .max_timestamp_age
        .is_some_and(|age| now.saturating_sub(repository_timestamp) > age.as_secs())
    {
        return Err(SyncError::Freshness(
            "repository timestamp exceeds the configured maximum age".to_string(),
        ));
    }

    let stored = read_last_known_good(config, policy)?;
    let current_timestamp = read_repository_timestamp(&config.location)?;
    let replay_floor = stored
        .as_ref()
        .map(|state| state.repository_timestamp)
        .into_iter()
        .chain(current_timestamp)
        .max();
    if replay_floor.is_some_and(|timestamp| repository_timestamp < timestamp) {
        return Err(SyncError::Freshness(format!(
            "repository timestamp {repository_timestamp} replays state older than {}",
            replay_floor.expect("replay floor exists")
        )));
    }
    if stored.as_ref().is_some_and(|state| {
        state.repository_timestamp == repository_timestamp && state.revision != revision
    }) || current_timestamp == Some(repository_timestamp)
        && before_revision.is_some_and(|before| before != revision)
    {
        return Err(SyncError::Freshness(
            "repository revision changed without advancing its timestamp".to_string(),
        ));
    }

    Ok(Some(LastKnownGood {
        revision: revision.to_string(),
        repository_timestamp,
        signature: evidence.signature,
    }))
}

fn read_repository_timestamp(root: &Path) -> Result<Option<u64>, SyncError> {
    if !root.is_dir() {
        return Ok(None);
    }
    let timestamp_x = root.join("metadata/timestamp.x");
    if let Some(contents) = read_timestamp_file(&timestamp_x)? {
        return contents
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .map(Some)
            .ok_or_else(|| {
                SyncError::Freshness(format!(
                    "invalid repository timestamp: {}",
                    timestamp_x.display()
                ))
            });
    }
    let timestamp_chk = root.join("metadata/timestamp.chk");
    if let Some(contents) = read_timestamp_file(&timestamp_chk)? {
        return parse_portage_timestamp(contents.trim()).map(Some);
    }
    Ok(None)
}

fn read_timestamp_file(path: &Path) -> Result<Option<String>, SyncError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SyncError::Io(format!("{}: {error}", path.display()))),
    };
    if !metadata.file_type().is_file() || metadata.len() > 4096 {
        return Err(SyncError::Freshness(format!(
            "repository timestamp is not a small regular file: {}",
            path.display()
        )));
    }
    let bytes = read_bounded(path, 4096)?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| SyncError::Freshness(format!("{} is not UTF-8", path.display())))
}

fn parse_portage_timestamp(value: &str) -> Result<u64, SyncError> {
    let fields = value.split_whitespace().collect::<Vec<_>>();
    let [weekday, day, month, year, time, offset] = fields.as_slice() else {
        return Err(SyncError::Freshness(format!(
            "invalid Portage timestamp: {value:?}"
        )));
    };
    if weekday.len() != 4 || !weekday.ends_with(',') {
        return Err(SyncError::Freshness(format!(
            "invalid Portage timestamp: {value:?}"
        )));
    }
    let day = day
        .parse::<u32>()
        .map_err(|_| SyncError::Freshness(format!("invalid Portage timestamp: {value:?}")))?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|candidate| candidate == month)
    .map(|index| index as u32 + 1)
    .ok_or_else(|| SyncError::Freshness(format!("invalid Portage timestamp: {value:?}")))?;
    let year = year
        .parse::<u32>()
        .map_err(|_| SyncError::Freshness(format!("invalid Portage timestamp: {value:?}")))?;
    let clock = time
        .split(':')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| SyncError::Freshness(format!("invalid Portage timestamp: {value:?}")))?;
    let [hour, minute, second] = clock.as_slice() else {
        return Err(SyncError::Freshness(format!(
            "invalid Portage timestamp: {value:?}"
        )));
    };
    let offset_bytes = offset.as_bytes();
    if offset_bytes.len() != 5
        || !matches!(offset_bytes[0], b'+' | b'-')
        || !offset_bytes[1..].iter().all(u8::is_ascii_digit)
    {
        return Err(SyncError::Freshness(format!(
            "invalid Portage timestamp: {value:?}"
        )));
    }
    let offset_hour = offset[1..3]
        .parse::<u32>()
        .map_err(|_| SyncError::Freshness(format!("invalid Portage timestamp: {value:?}")))?;
    let offset_minute = offset[3..5]
        .parse::<u32>()
        .map_err(|_| SyncError::Freshness(format!("invalid Portage timestamp: {value:?}")))?;
    if offset_hour > 23 || offset_minute > 59 {
        return Err(SyncError::Freshness(format!(
            "invalid Portage timestamp: {value:?}"
        )));
    }
    let local = utc_timestamp(year, month, day, *hour, *minute, *second)
        .ok_or_else(|| SyncError::Freshness(format!("invalid Portage timestamp: {value:?}")))?;
    let offset_seconds = u64::from(offset_hour) * 3_600 + u64::from(offset_minute) * 60;
    match offset_bytes[0] {
        b'+' => local.checked_sub(offset_seconds),
        b'-' => local.checked_add(offset_seconds),
        _ => unreachable!(),
    }
    .ok_or_else(|| SyncError::Freshness(format!("invalid Portage timestamp: {value:?}")))
}

fn openpgp_state_path(config: &SyncConfig, policy: &OpenPgpPolicy) -> PathBuf {
    policy
        .state_directory
        .join(format!("{}.openpgp.json", config.name))
}

fn read_last_known_good(
    config: &SyncConfig,
    policy: &OpenPgpPolicy,
) -> Result<Option<LastKnownGood>, SyncError> {
    let path = openpgp_state_path(config, policy);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SyncError::Io(format!("{}: {error}", path.display()))),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(SyncError::Verification(format!(
            "OpenPGP state is not a regular file: {}",
            path.display()
        )));
    }
    let value = serde_json::from_slice::<serde_json::Value>(&read_bounded(&path, 64 * 1024)?)
        .map_err(|error| SyncError::Verification(format!("{}: {error}", path.display())))?;
    let field = |name: &str| {
        value
            .get(name)
            .ok_or_else(|| SyncError::Verification(format!("{} lacks {name}", path.display())))
    };
    if field("version")?.as_u64() != Some(1)
        || field("repository")?.as_str() != Some(config.name.as_str())
    {
        return Err(SyncError::Verification(format!(
            "OpenPGP state identity is invalid: {}",
            path.display()
        )));
    }
    let fingerprint = |name: &str| {
        field(name)?
            .as_str()
            .ok_or_else(|| {
                SyncError::Verification(format!("{} has invalid {name}", path.display()))
            })?
            .parse::<OpenPgpFingerprint>()
            .map_err(|_| SyncError::Verification(format!("{} has invalid {name}", path.display())))
    };
    let number = |name: &str| {
        field(name)?.as_u64().ok_or_else(|| {
            SyncError::Verification(format!("{} has invalid {name}", path.display()))
        })
    };
    Ok(Some(LastKnownGood {
        revision: field("revision")?
            .as_str()
            .ok_or_else(|| {
                SyncError::Verification(format!("{} has invalid revision", path.display()))
            })?
            .to_string(),
        repository_timestamp: number("repository_timestamp")?,
        signature: VerifiedSignature {
            signing_fingerprint: fingerprint("signing_fingerprint")?,
            primary_fingerprint: fingerprint("primary_fingerprint")?,
            created_unix: number("signature_created")?,
            expires_unix: field("signature_expires")?
                .as_u64()
                .filter(|value| *value != 0),
        },
    }))
}

fn record_last_known_good(
    config: &SyncConfig,
    options: &SyncOptions,
    state: &LastKnownGood,
) -> Result<(), SyncError> {
    let policy = options
        .openpgp_policy
        .as_ref()
        .expect("state is created only for an OpenPGP policy");
    std::fs::create_dir_all(&policy.state_directory)
        .map_err(|error| SyncError::Io(format!("{}: {error}", policy.state_directory.display())))?;
    reject_symlink(&policy.state_directory, "OpenPGP state directory")?;
    set_repository_root_permissions(&policy.state_directory, options.repository_umask)?;
    apply_path_identity(&policy.state_directory, options)?;

    let path = openpgp_state_path(config, policy);
    let bytes = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "repository": config.name,
        "revision": state.revision,
        "repository_timestamp": state.repository_timestamp,
        "signing_fingerprint": state.signature.signing_fingerprint.as_str(),
        "primary_fingerprint": state.signature.primary_fingerprint.as_str(),
        "signature_created": state.signature.created_unix,
        "signature_expires": state.signature.expires_unix.unwrap_or(0),
    }))
    .map_err(|error| SyncError::Io(format!("serialize OpenPGP state: {error}")))?;
    let temporary = unique_sibling(&path, "openpgp-state");
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| SyncError::Io(format!("{}: {error}", temporary.display())))?;
        std::io::Write::write_all(&mut file, &bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| SyncError::Io(format!("{}: {error}", temporary.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &temporary,
                std::fs::Permissions::from_mode(0o666 & !options.repository_umask),
            )
            .map_err(|error| SyncError::Io(format!("{}: {error}", temporary.display())))?;
        }
        apply_path_identity(&temporary, options)?;
        std::fs::rename(&temporary, &path)
            .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))
    })();
    if result.is_err() {
        let _ = remove_tree_if_present(&temporary);
    }
    result
}

fn snapshot_revision(snapshot: &BTreeMap<String, SnapshotEntry>) -> String {
    let mut digest = Sha256::new();
    for (path, entry) in snapshot {
        digest.update((path.len() as u64).to_be_bytes());
        digest.update(path.as_bytes());
        match entry {
            SnapshotEntry::File { digest: file, mode } => {
                digest.update([0]);
                digest.update(mode.to_be_bytes());
                digest.update(file.as_bytes());
            }
            SnapshotEntry::Symlink(target) => {
                digest.update([1]);
                digest.update(target.as_os_str().as_encoded_bytes());
            }
        }
    }
    format!("{:x}", digest.finalize())
}

fn record_revision(
    config: &SyncConfig,
    options: &SyncOptions,
    revision: &str,
) -> Result<(), SyncError> {
    let Some(history) = &options.revision_history else {
        return Ok(());
    };
    std::fs::create_dir_all(&history.directory)
        .map_err(|error| SyncError::Io(format!("{}: {error}", history.directory.display())))?;
    reject_symlink(&history.directory, "revision history directory")?;
    set_repository_root_permissions(&history.directory, options.repository_umask)?;
    apply_path_identity(&history.directory, options)?;

    let path = history.directory.join(format!("{}.json", config.name));
    let mut revisions = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(SyncError::InvalidConfig(format!(
                    "revision history is not a regular file: {}",
                    path.display()
                )));
            }
            serde_json::from_slice::<Vec<String>>(&read_bounded(&path, 1024 * 1024)?)
                .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(SyncError::Io(format!("{}: {error}", path.display()))),
    };
    if revisions.first().is_some_and(|current| current == revision) {
        return Ok(());
    }
    revisions.retain(|stored| stored != revision);
    revisions.insert(0, revision.to_string());
    revisions.truncate(history.limit);

    let bytes = serde_json::to_vec(&revisions)
        .map_err(|error| SyncError::Io(format!("serialize revision history: {error}")))?;
    let temporary = unique_sibling(&path, "history");
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| SyncError::Io(format!("{}: {error}", temporary.display())))?;
        std::io::Write::write_all(&mut file, &bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| SyncError::Io(format!("{}: {error}", temporary.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &temporary,
                std::fs::Permissions::from_mode(0o666 & !options.repository_umask),
            )
            .map_err(|error| SyncError::Io(format!("{}: {error}", temporary.display())))?;
        }
        apply_path_identity(&temporary, options)?;
        std::fs::rename(&temporary, &path)
            .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))
    })();
    if result.is_err() {
        let _ = remove_tree_if_present(&temporary);
    }
    result
}

fn reject_symlink(path: &Path, label: &str) -> Result<(), SyncError> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| SyncError::Io(format!("{}: {error}", path.display())))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(SyncError::InvalidConfig(format!(
            "{label} is not a real directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn finish_staged_sync(
    config: &SyncConfig,
    options: &SyncOptions,
    before: BTreeMap<String, SnapshotEntry>,
    staging: &Path,
    evidence: Option<VerificationEvidence>,
) -> Result<SyncOutcome, SyncError> {
    set_repository_root_permissions(staging, options.repository_umask)?;
    apply_tree_identity(staging, options)?;
    let after = match snapshot_tree(staging) {
        Ok(after) => after,
        Err(error) => {
            let _ = remove_tree_if_present(staging);
            return Err(error);
        }
    };
    let changed_files = changed_paths(&before, &after);
    let before_revision = repository_revision(config, &config.location, &before, options)?;
    let after_revision = repository_revision(config, staging, &after, options)?;
    let state = match validate_openpgp_candidate(
        config,
        options,
        staging,
        before_revision.as_deref(),
        after_revision.as_deref(),
        evidence,
    ) {
        Ok(state) => state,
        Err(error) => {
            let _ = remove_tree_if_present(staging);
            return Err(error);
        }
    };
    if changed_files.is_empty() && before_revision == after_revision {
        remove_tree_if_present(staging)?;
        if config.location.exists() {
            set_repository_root_permissions(&config.location, options.repository_umask)?;
            apply_tree_identity(&config.location, options)?;
        }
        if let Some(state) = &state {
            record_last_known_good(config, options, state)?;
        }
        return Ok(SyncOutcome {
            updated: false,
            changed_files,
        });
    }
    let activation = if let Some(rcu) = &options.rcu {
        activate_rcu_tree(staging, &config.location, rcu, options)
    } else {
        activate_tree(staging, &config.location)
    };
    if let Err(error) = activation {
        let _ = remove_tree_if_present(staging);
        return Err(error);
    }
    if let Some(revision) = after_revision {
        record_revision(config, options, &revision)?;
    }
    if let Some(state) = &state {
        record_last_known_good(config, options, state)?;
    }
    Ok(SyncOutcome {
        updated: true,
        changed_files,
    })
}

#[cfg(unix)]
fn set_repository_root_permissions(path: &Path, umask: u32) -> Result<(), SyncError> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o777 & !umask))
        .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))
}

#[cfg(not(unix))]
fn set_repository_root_permissions(_path: &Path, _umask: u32) -> Result<(), SyncError> {
    Ok(())
}

fn validate_separate_trees(source: &Path, location: &Path) -> Result<(), SyncError> {
    let source = std::fs::canonicalize(source)
        .map_err(|e| SyncError::Io(format!("{}: {e}", source.display())))?;
    let location = canonical_target(location)?;
    if source.starts_with(&location) || location.starts_with(&source) {
        return Err(SyncError::InvalidConfig(format!(
            "sync source and repository location overlap: {} and {}",
            source.display(),
            location.display()
        )));
    }
    Ok(())
}

fn canonical_target(path: &Path) -> Result<PathBuf, SyncError> {
    if path.exists() {
        return std::fs::canonicalize(path)
            .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())));
    }
    let mut ancestor = path;
    let mut missing = Vec::new();
    while !ancestor.exists() {
        let name = ancestor.file_name().ok_or_else(|| {
            SyncError::InvalidConfig(format!(
                "cannot resolve repository path: {}",
                path.display()
            ))
        })?;
        missing.push(name.to_os_string());
        ancestor = ancestor.parent().ok_or_else(|| {
            SyncError::InvalidConfig(format!(
                "cannot resolve repository path: {}",
                path.display()
            ))
        })?;
    }
    let mut resolved = std::fs::canonicalize(ancestor)
        .map_err(|e| SyncError::Io(format!("{}: {e}", ancestor.display())))?;
    for name in missing.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

#[cfg(unix)]
fn activate_rcu_tree(
    staging: &Path,
    location: &Path,
    rcu: &RcuConfig,
    options: &SyncOptions,
) -> Result<(), SyncError> {
    let snapshots = rcu.store.join("snapshots");
    let latest = rcu.store.join("latest");
    std::fs::create_dir_all(&snapshots)
        .map_err(|error| SyncError::Io(format!("{}: {error}", snapshots.display())))?;
    reject_symlink(&rcu.store, "sync RCU store")?;
    reject_symlink(&snapshots, "sync RCU snapshots directory")?;
    set_repository_root_permissions(&rcu.store, options.repository_umask)?;
    set_repository_root_permissions(&snapshots, options.repository_umask)?;
    apply_path_identity(&rcu.store, options)?;
    apply_path_identity(&snapshots, options)?;

    let managed_location = match std::fs::symlink_metadata(location) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let location_target = std::fs::canonicalize(location)
                .map_err(|error| SyncError::Io(format!("{}: {error}", location.display())))?;
            let latest_target = std::fs::canonicalize(&latest)
                .map_err(|error| SyncError::Io(format!("{}: {error}", latest.display())))?;
            if location_target != latest_target {
                return Err(SyncError::InvalidConfig(format!(
                    "repository location is not managed by its RCU store: {}",
                    location.display()
                )));
            }
            true
        }
        Ok(metadata) if metadata.is_dir() => false,
        Ok(_) => {
            return Err(SyncError::InvalidConfig(format!(
                "repository location is not a directory or managed symlink: {}",
                location.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(SyncError::Io(format!("{}: {error}", location.display()))),
    };
    let old_latest = match std::fs::symlink_metadata(&latest) {
        Ok(metadata) if metadata.file_type().is_symlink() => Some(
            std::fs::read_link(&latest)
                .map_err(|error| SyncError::Io(format!("{}: {error}", latest.display())))?,
        ),
        Ok(_) => {
            return Err(SyncError::InvalidConfig(format!(
                "sync RCU latest path is not a symlink: {}",
                latest.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(SyncError::Io(format!("{}: {error}", latest.display()))),
    };

    let mut ids = rcu_generation_ids(&snapshots)?;
    let mut next_id = ids
        .last()
        .copied()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| {
            SyncError::Io(format!(
                "RCU generation id overflow in {}",
                snapshots.display()
            ))
        })?;
    let mut migrated = None;
    if !managed_location && location.is_dir() {
        let generation = snapshots.join(next_id.to_string());
        let migration = (|| {
            std::fs::create_dir(&generation)
                .map_err(|error| SyncError::Io(format!("{}: {error}", generation.display())))?;
            copy_tree(location, &generation, location)?;
            let permissions = std::fs::metadata(location)
                .map_err(|error| SyncError::Io(format!("{}: {error}", location.display())))?
                .permissions();
            std::fs::set_permissions(&generation, permissions)
                .map_err(|error| SyncError::Io(format!("{}: {error}", generation.display())))?;
            apply_tree_identity(&generation, options)
        })();
        if let Err(error) = migration {
            let _ = remove_tree_if_present(&generation);
            return Err(error);
        }
        migrated = Some(generation);
        ids.push(next_id);
        next_id = next_id.checked_add(1).ok_or_else(|| {
            SyncError::Io(format!(
                "RCU generation id overflow in {}",
                snapshots.display()
            ))
        })?;
    }

    let generation = snapshots.join(next_id.to_string());
    if let Err(error) = move_or_copy_tree(staging, &generation) {
        if let Some(migrated) = &migrated {
            let _ = remove_tree_if_present(migrated);
        }
        return Err(error);
    }
    if let Err(error) = apply_tree_identity(&generation, options) {
        let _ = remove_tree_if_present(&generation);
        if let Some(migrated) = &migrated {
            let _ = remove_tree_if_present(migrated);
        }
        return Err(error);
    }
    ids.push(next_id);

    let backup =
        (!managed_location && location.exists()).then(|| unique_sibling(location, "rcu-old"));
    let mut latest_changed = false;
    let mut location_changed = false;
    let activation = (|| {
        replace_symlink(Path::new("snapshots").join(next_id.to_string()), &latest)?;
        latest_changed = true;
        apply_path_identity(&latest, options)?;

        if !managed_location {
            if let Some(backup) = &backup {
                std::fs::rename(location, backup)
                    .map_err(|error| SyncError::Io(format!("{}: {error}", location.display())))?;
            }
            if let Some(parent) = location.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| SyncError::Io(format!("{}: {error}", parent.display())))?;
            }
            replace_symlink(&latest, location)?;
            location_changed = true;
            apply_path_identity(location, options)?;
        }
        Ok(())
    })();

    if let Err(error) = activation {
        if location_changed {
            let _ = std::fs::remove_file(location);
        }
        if let Some(backup) = &backup
            && backup.exists()
        {
            let _ = std::fs::rename(backup, location);
        }
        if latest_changed {
            if let Some(target) = &old_latest {
                let _ = replace_symlink(target, &latest);
            } else {
                let _ = std::fs::remove_file(&latest);
            }
        }
        let _ = remove_tree_if_present(&generation);
        if let Some(migrated) = &migrated {
            let _ = remove_tree_if_present(migrated);
        }
        return Err(error);
    }

    if let Some(backup) = &backup {
        remove_tree_if_present(backup)?;
    }
    prune_rcu_generations(&snapshots, &mut ids, rcu.generations)
}

#[cfg(not(unix))]
fn activate_rcu_tree(
    _staging: &Path,
    _location: &Path,
    _rcu: &RcuConfig,
    _options: &SyncOptions,
) -> Result<(), SyncError> {
    Err(SyncError::InvalidConfig(
        "sync RCU generations require symlink support".to_string(),
    ))
}

#[cfg(unix)]
fn replace_symlink(target: impl AsRef<Path>, path: &Path) -> Result<(), SyncError> {
    use std::os::unix::fs::symlink;

    let temporary = unique_sibling(path, "symlink");
    symlink(target, &temporary)
        .map_err(|error| SyncError::Io(format!("{}: {error}", temporary.display())))?;
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(SyncError::Io(format!("{}: {error}", path.display())));
    }
    Ok(())
}

fn rcu_generation_ids(snapshots: &Path) -> Result<Vec<u64>, SyncError> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(snapshots)
        .map_err(|error| SyncError::Io(format!("{}: {error}", snapshots.display())))?
    {
        let entry =
            entry.map_err(|error| SyncError::Io(format!("{}: {error}", snapshots.display())))?;
        let metadata = std::fs::symlink_metadata(entry.path())
            .map_err(|error| SyncError::Io(format!("{}: {error}", entry.path().display())))?;
        let id = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u64>().ok());
        if !metadata.is_dir() || metadata.file_type().is_symlink() || id.is_none() {
            return Err(SyncError::InvalidConfig(format!(
                "unexpected entry in sync RCU snapshots directory: {}",
                entry.path().display()
            )));
        }
        ids.push(id.expect("validated generation id"));
    }
    ids.sort_unstable();
    Ok(ids)
}

fn move_or_copy_tree(source: &Path, destination: &Path) -> Result<(), SyncError> {
    match std::fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(18) => {
            std::fs::create_dir(destination).map_err(|create_error| {
                SyncError::Io(format!("{}: {create_error}", destination.display()))
            })?;
            if let Err(copy_error) = copy_tree(source, destination, source) {
                let _ = remove_tree_if_present(destination);
                return Err(copy_error);
            }
            remove_tree_if_present(source)
        }
        Err(error) => Err(SyncError::Io(format!(
            "cannot move {} to {}: {error}",
            source.display(),
            destination.display()
        ))),
    }
}

fn prune_rcu_generations(
    snapshots: &Path,
    ids: &mut Vec<u64>,
    retain: usize,
) -> Result<(), SyncError> {
    ids.sort_unstable();
    while ids.len() > retain {
        let id = ids.remove(0);
        remove_tree_if_present(&snapshots.join(id.to_string()))?;
    }
    Ok(())
}

fn activate_tree(staging: &Path, location: &Path) -> Result<(), SyncError> {
    if let Some(parent) = location.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| SyncError::Io(format!("{}: {e}", parent.display())))?;
    }
    if std::fs::symlink_metadata(location).is_err() {
        return std::fs::rename(staging, location)
            .map_err(|e| SyncError::Io(format!("{}: {e}", location.display())));
    }

    #[cfg(target_os = "linux")]
    match exchange_trees(staging, location) {
        Ok(()) => {
            remove_tree_if_present(staging)?;
            return Ok(());
        }
        Err(error) if matches!(error.raw_os_error(), Some(18 | 22 | 38 | 95)) => {
            // Fall through for filesystems without rename exchange support.
        }
        Err(error) => {
            return Err(SyncError::Io(format!(
                "cannot activate {}: {error}",
                location.display()
            )));
        }
    }

    let backup = unique_sibling(location, "old");
    std::fs::rename(location, &backup)
        .map_err(|e| SyncError::Io(format!("{}: {e}", location.display())))?;
    if let Err(error) = std::fs::rename(staging, location) {
        let rollback = std::fs::rename(&backup, location);
        return Err(SyncError::Io(format!(
            "cannot activate {}: {error}; rollback: {rollback:?}",
            location.display()
        )));
    }
    remove_tree_if_present(&backup)
}

#[cfg(target_os = "linux")]
fn exchange_trees(left: &Path, right: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn renameat2(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }
    const AT_FDCWD: c_int = -100;
    const RENAME_EXCHANGE: c_uint = 2;
    let left = CString::new(left.as_os_str().as_bytes())?;
    let right = CString::new(right.as_os_str().as_bytes())?;
    // SAFETY: both C strings are NUL-terminated and remain alive for the call.
    let result = unsafe {
        renameat2(
            AT_FDCWD,
            left.as_ptr(),
            AT_FDCWD,
            right.as_ptr(),
            RENAME_EXCHANGE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn remove_tree_if_present(path: &Path) -> Result<(), SyncError> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    let result = if metadata.is_dir() && !metadata.file_type().is_symlink() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    result.map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))
}

fn run_post_sync_hooks(config: &SyncConfig, options: &SyncOptions) -> Result<(), SyncError> {
    run_hook_directory(options, "repo.postsync.d", Some(config))
}

fn run_hook_directory(
    options: &SyncOptions,
    directory: &str,
    config: Option<&SyncConfig>,
) -> Result<(), SyncError> {
    let config_root = options
        .post_sync_config_root
        .as_ref()
        .expect("hooks requested with config root");
    let hooks_root = config_root.join("etc/portage").join(directory);
    if !hooks_root.exists() {
        return Ok(());
    }
    let canonical_root = std::fs::canonicalize(config_root)
        .map_err(|e| SyncError::Io(format!("{}: {e}", config_root.display())))?;
    let canonical_hooks = std::fs::canonicalize(&hooks_root)
        .map_err(|e| SyncError::Io(format!("{}: {e}", hooks_root.display())))?;
    if !canonical_hooks.starts_with(&canonical_root) {
        return Err(SyncError::InvalidConfig(format!(
            "post-sync hooks escape config root: {}",
            hooks_root.display()
        )));
    }
    let mut hooks = Vec::new();
    collect_hooks(&canonical_hooks, &mut hooks)?;
    hooks.sort();
    let mut hook_options = options.clone();
    hook_options.sync_user = None;
    let mut last_error = None;
    for hook in hooks {
        let context = format!("post-sync hook {}", hook.display());
        let result = run_command(
            || {
                let mut command = Command::new(&hook);
                if let Some(config) = config {
                    command
                        .arg(&config.name)
                        .arg(&config.uri)
                        .arg(&config.location);
                }
                command.env("PORTAGE_CONFIGROOT", config_root);
                Ok(command)
            },
            &context,
            &hook_options,
            false,
        );
        if let Err(error) = result {
            last_error = Some(error);
        }
    }
    last_error.map_or(Ok(()), Err)
}

fn collect_hooks(directory: &Path, hooks: &mut Vec<PathBuf>) -> Result<(), SyncError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(SyncError::Io(format!("{}: {error}", directory.display())));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|e| SyncError::Io(format!("{}: {e}", directory.display())))?;
        let file_type = entry
            .file_type()
            .map_err(|e| SyncError::Io(format!("{}: {e}", entry.path().display())))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.')
            || name.ends_with('~')
            || (file_type.is_dir() && matches!(name.as_ref(), "CVS" | "RCS" | "SCCS"))
        {
            continue;
        }
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_hooks(&entry.path(), hooks)?;
        } else if file_type.is_file() && is_executable(&entry.path())? {
            hooks.push(entry.path());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> Result<bool, SyncError> {
    use std::os::unix::fs::PermissionsExt;
    let metadata =
        std::fs::metadata(path).map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
    Ok(metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> Result<bool, SyncError> {
    Ok(true)
}

/// A sync backend that recursively copies a local source tree into the repo
/// location (models `sync-type = local` and is the test double for others).
#[derive(Debug, Default, Clone)]
pub struct LocalSync;

impl SyncBackend for LocalSync {
    fn sync(&mut self, config: &SyncConfig) -> Result<SyncOutcome, SyncError> {
        sync_one(config, &SyncOptions::default(), sync_local)
    }
}

fn sync_local(config: &SyncConfig, options: &SyncOptions) -> Result<SyncOutcome, SyncError> {
    config.validate()?;
    if options.openpgp_policy.is_some() {
        return Err(SyncError::InvalidConfig(
            "OpenPGP policy is not applicable to local sync".to_string(),
        ));
    }
    let source = Path::new(&config.uri);
    if !source.is_dir() {
        return Err(SyncError::SourceMissing(config.uri.clone()));
    }
    validate_separate_trees(source, &config.location)?;
    let before = snapshot_tree(&config.location)?;
    let staging = unique_sibling(&config.location, "local");
    if let Some(parent) = staging.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| SyncError::Io(format!("{}: {e}", parent.display())))?;
    }
    std::fs::create_dir(&staging)
        .map_err(|e| SyncError::Io(format!("{}: {e}", staging.display())))?;
    if let Err(error) = copy_tree(source, &staging, source) {
        let _ = remove_tree_if_present(&staging);
        return Err(error);
    }
    finish_staged_sync(config, options, before, &staging, None)
}

/// Recursively copies a tree without following symlinks.
fn copy_tree(dir: &Path, dest_root: &Path, source_root: &Path) -> Result<(), SyncError> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| SyncError::Io(format!("{}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| SyncError::Io(format!("{}: {e}", dir.display())))?;
        copy_tree_entry(&entry.path(), dest_root, source_root)?;
    }
    Ok(())
}

fn copy_tree_entry(src: &Path, dest_root: &Path, source_root: &Path) -> Result<(), SyncError> {
    let rel = src
        .strip_prefix(source_root)
        .map_err(|_| SyncError::Io("path escaped source root".to_string()))?
        .to_path_buf();
    let dest = dest_root.join(&rel);
    let metadata = std::fs::symlink_metadata(src)
        .map_err(|e| SyncError::Io(format!("{}: {e}", src.display())))?;
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        std::fs::create_dir(&dest)
            .map_err(|e| SyncError::Io(format!("{}: {e}", dest.display())))?;
        copy_tree(src, dest_root, source_root)?;
        std::fs::set_permissions(&dest, metadata.permissions())
            .map_err(|e| SyncError::Io(format!("{}: {e}", dest.display())))?;
    } else if file_type.is_file() {
        std::fs::copy(src, &dest).map_err(|e| SyncError::Io(format!("{}: {e}", dest.display())))?;
    } else if file_type.is_symlink() {
        copy_safe_symlink(src, &dest, &rel)?;
    } else {
        return Err(SyncError::InvalidConfig(format!(
            "local sync source contains a special file: {}",
            src.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn copy_safe_symlink(src: &Path, dest: &Path, relative: &Path) -> Result<(), SyncError> {
    use std::os::unix::fs::symlink;
    use std::path::Component;

    let target =
        std::fs::read_link(src).map_err(|e| SyncError::Io(format!("{}: {e}", src.display())))?;
    if target.is_absolute() {
        return Err(SyncError::InvalidConfig(format!(
            "local sync symlink escapes its source: {}",
            relative.display()
        )));
    }
    let mut depth = relative
        .parent()
        .map_or(0, |path| path.components().count());
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => {
                return Err(SyncError::InvalidConfig(format!(
                    "local sync symlink escapes its source: {}",
                    relative.display()
                )));
            }
        }
    }
    symlink(target, dest).map_err(|e| SyncError::Io(format!("{}: {e}", dest.display())))
}

#[cfg(not(unix))]
fn copy_safe_symlink(_src: &Path, _dest: &Path, relative: &Path) -> Result<(), SyncError> {
    Err(SyncError::InvalidConfig(format!(
        "local sync symlinks are unsupported on this platform: {}",
        relative.display()
    )))
}

#[derive(PartialEq, Eq)]
enum SnapshotEntry {
    File { digest: String, mode: u32 },
    Symlink(PathBuf),
}

fn snapshot_tree(root: &Path) -> Result<BTreeMap<String, SnapshotEntry>, SyncError> {
    let mut snapshot = BTreeMap::new();
    if root.is_dir() {
        collect_snapshot(root, root, &mut snapshot)?;
    }
    Ok(snapshot)
}

fn collect_snapshot(
    root: &Path,
    dir: &Path,
    snapshot: &mut BTreeMap<String, SnapshotEntry>,
) -> Result<(), SyncError> {
    for entry in
        std::fs::read_dir(dir).map_err(|e| SyncError::Io(format!("{}: {e}", dir.display())))?
    {
        let entry = entry.map_err(|e| SyncError::Io(format!("{}: {e}", dir.display())))?;
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .map_err(|_| SyncError::Io("path escaped repository root".to_string()))?;
        if relative
            .components()
            .next()
            .is_some_and(|part| part.as_os_str() == ".git")
        {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
        if file_type.is_dir() {
            collect_snapshot(root, &path, snapshot)?;
        } else if file_type.is_file() {
            let metadata = entry
                .metadata()
                .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?;
            snapshot.insert(
                relative.to_string_lossy().into_owned(),
                SnapshotEntry::File {
                    digest: digest_file::<Sha256>(&path)?,
                    mode: snapshot_mode(&metadata),
                },
            );
        } else if file_type.is_symlink() {
            snapshot.insert(
                relative.to_string_lossy().into_owned(),
                SnapshotEntry::Symlink(
                    std::fs::read_link(&path)
                        .map_err(|e| SyncError::Io(format!("{}: {e}", path.display())))?,
                ),
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
fn snapshot_mode(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;

    metadata.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn snapshot_mode(_metadata: &std::fs::Metadata) -> u32 {
    0
}

fn changed_paths(
    before: &BTreeMap<String, SnapshotEntry>,
    after: &BTreeMap<String, SnapshotEntry>,
) -> Vec<String> {
    before
        .keys()
        .chain(after.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}
