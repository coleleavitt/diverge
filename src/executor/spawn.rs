//! Real process spawner for ebuild phases.
//!
//! [`CommandSpawner`] implements [`super::phase::PhaseSpawner`] by spawning an
//! `ebuild.sh`-style script through [`tokio::process::Command`] with a fixed argv
//! (`[script, phase_func]`) and an explicit, fully-controlled environment.
//! Nothing is ever concatenated into a shell string — the script path and the
//! phase function name are passed as distinct argv entries, and the environment
//! is exactly the phase variables plus a minimal allowlist.
//!
//! Reference:
//! - `research/portage/lib/_emerge/EbuildProcess.py`, `AbstractEbuildProcess.py`
//! - `research/portage/lib/portage/tests/ebuild/test_spawn.py`
//! - `research/portage/lib/portage/tests/process/test_ForkProcess.py`
//! - `research/portage/lib/portage/tests/process/test_PipeLogger.py`
//! - `research/portage/lib/portage/tests/process/test_spawn_returnproc.py`
//! - `research/portage/lib/portage/tests/process/test_spawn_fail_e2big.py`
//! - `research/portage/lib/portage/tests/process/test_spawn_warn_large_env.py`
//! - `research/portage/lib/portage/tests/process/test_unshare_net.py`

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fmt, io, thread};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

use super::phase::{Phase, PhaseOutcome, PhaseSpawner, phase_argv};

/// Portage's threshold for warning that an environment is approaching Linux
/// exec limits.
pub const LARGE_ENVIRONMENT_BYTES: usize = 96 * 1024;

/// Upper bound for data exchanged as a structured process result.
pub const MAX_PROCESS_PAYLOAD_BYTES: usize = 1024 * 1024;

pub const MAX_SUBPROCESS_INPUT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SUBPROCESS_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StderrMode {
    Separate,
    Merged,
}

/// A data-only replacement for Python's arbitrary-code-capable pickle payloads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessPayload {
    fields: BTreeMap<String, String>,
}

impl ProcessPayload {
    pub fn new(fields: BTreeMap<String, String>) -> Self {
        Self { fields }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.fields.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    pub fn encode(&self) -> Result<Vec<u8>, ProcessPayloadError> {
        let encoded = serde_json::to_vec(&self.fields).map_err(ProcessPayloadError::Invalid)?;
        validate_payload_size(encoded.len())?;
        Ok(encoded)
    }

    pub fn decode(encoded: &[u8]) -> Result<Self, ProcessPayloadError> {
        validate_payload_size(encoded.len())?;
        let fields = serde_json::from_slice(encoded).map_err(ProcessPayloadError::Invalid)?;
        Ok(Self { fields })
    }
}

#[derive(Debug)]
pub enum ProcessPayloadError {
    TooLarge { size: usize, maximum: usize },
    Invalid(serde_json::Error),
}

impl fmt::Display for ProcessPayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { size, maximum } => {
                write!(f, "process payload is {size} bytes; maximum is {maximum}")
            }
            Self::Invalid(error) => write!(f, "invalid process payload: {error}"),
        }
    }
}

impl std::error::Error for ProcessPayloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(error) => Some(error),
            Self::TooLarge { .. } => None,
        }
    }
}

fn validate_payload_size(size: usize) -> Result<(), ProcessPayloadError> {
    if size > MAX_PROCESS_PAYLOAD_BYTES {
        Err(ProcessPayloadError::TooLarge {
            size,
            maximum: MAX_PROCESS_PAYLOAD_BYTES,
        })
    } else {
        Ok(())
    }
}

/// An owned, fixed-argv command description.
///
/// Unlike [`StdCommand`], this value is cloneable and can cross a worker boundary
/// before it is converted into an operating-system process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnCommand {
    program: OsString,
    args: Vec<OsString>,
    env: BTreeMap<OsString, OsString>,
    env_clear: bool,
    warn_on_large_env: bool,
    unshare_net: bool,
}

impl SpawnCommand {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_owned(),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_clear: false,
            warn_on_large_env: false,
            unshare_net: false,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env
            .insert(key.as_ref().to_owned(), value.as_ref().to_owned());
        self
    }

    pub fn envs<I, K, V>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.env.extend(
            vars.into_iter()
                .map(|(key, value)| (key.as_ref().to_owned(), value.as_ref().to_owned())),
        );
        self
    }

    pub fn env_clear(mut self) -> Self {
        self.env_clear = true;
        self
    }

    pub fn warn_on_large_env(mut self, warn: bool) -> Self {
        self.warn_on_large_env = warn;
        self
    }

    /// Requires the child to execute in a new network and UTS namespace.
    pub fn unshare_net(mut self, unshare: bool) -> Self {
        self.unshare_net = unshare;
        self
    }

    /// Starts the process with inherited standard streams.
    pub fn spawn(&self) -> Result<SpawnProcess, SpawnError> {
        self.spawn_inner(None)
    }

    /// Starts the process and publishes its process group to `control` before
    /// returning, so another scheduler thread can cancel it safely.
    pub fn spawn_controlled(
        &self,
        control: &ProcessGroupControl,
    ) -> Result<SpawnProcess, SpawnError> {
        self.spawn_inner(Some(control))
    }

    fn spawn_inner(
        &self,
        control: Option<&ProcessGroupControl>,
    ) -> Result<SpawnProcess, SpawnError> {
        let stats = self.environment_stats();
        let mut command = self
            .command()
            .map_err(|source| SpawnError::from_spawn(source, &stats, self.unshare_net))?;
        let child = spawn_child(&mut command)
            .map_err(|source| SpawnError::from_spawn(source, &stats, self.unshare_net))?;
        let mut process = SpawnProcess::new(child, control.cloned())
            .map_err(|source| SpawnError::new(source, None))?;
        process.large_environment_warning = self.warning(&stats);
        Ok(process)
    }

    /// Runs the process while draining stdout and stderr concurrently.
    pub async fn output(&self) -> Result<SpawnOutput, SpawnError> {
        let stats = self.environment_stats();
        let mut command = self
            .command()
            .map_err(|source| SpawnError::from_spawn(source, &stats, self.unshare_net))?;
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = spawn_child(&mut command)
            .map_err(|source| SpawnError::from_spawn(source, &stats, self.unshare_net))?;
        let output = child
            .wait_with_output()
            .await
            .map_err(|source| SpawnError::new(source, None))?;

        Ok(SpawnOutput {
            status: output.status.into(),
            stdout: output.stdout,
            stderr: output.stderr,
            large_environment_warning: self.warning(&stats),
        })
    }

    /// Exchanges bounded input and output with a child and kills it if the
    /// deadline elapses. Standard error can be captured separately or merged
    /// into the same kernel pipe as standard output.
    pub async fn communicate(
        &self,
        input: &[u8],
        stderr_mode: StderrMode,
        timeout: Duration,
    ) -> Result<SpawnOutput, SpawnError> {
        if timeout.is_zero() {
            return Err(SpawnError::new(
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "subprocess timeout must be non-zero",
                ),
                None,
            ));
        }
        if input.len() > MAX_SUBPROCESS_INPUT_BYTES {
            return Err(SpawnError::new(
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "subprocess input is {} bytes; maximum is {MAX_SUBPROCESS_INPUT_BYTES}",
                        input.len()
                    ),
                ),
                None,
            ));
        }

        match stderr_mode {
            StderrMode::Separate => self.communicate_separate(input, timeout).await,
            StderrMode::Merged => self.communicate_merged(input, timeout).await,
        }
    }

    async fn communicate_separate(
        &self,
        input: &[u8],
        timeout: Duration,
    ) -> Result<SpawnOutput, SpawnError> {
        let stats = self.environment_stats();
        let mut command = self
            .command()
            .map_err(|source| SpawnError::from_spawn(source, &stats, self.unshare_net))?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = spawn_child(&mut command)
            .map_err(|source| SpawnError::from_spawn(source, &stats, self.unshare_net))?;
        let stdin = child.stdin.take().expect("piped child stdin");
        let stdout = child.stdout.take().expect("piped child stdout");
        let stderr = child.stderr.take().expect("piped child stderr");

        let input_writer = tokio::spawn(write_input(stdin, input.to_vec()));
        let stdout_reader = tokio::spawn(read_bounded(stdout, MAX_SUBPROCESS_OUTPUT_BYTES));
        let stderr_reader = tokio::spawn(read_bounded(stderr, MAX_SUBPROCESS_OUTPUT_BYTES));

        let status = wait_for_child(&mut child, timeout).await;
        let input_result = join_io(input_writer, "subprocess stdin writer").await;
        let stdout = join_io(stdout_reader, "subprocess stdout reader").await;
        let stderr = join_io(stderr_reader, "subprocess stderr reader").await;

        let status = status.map_err(|source| SpawnError::new(source, None))?;
        ignore_closed_stdin(input_result).map_err(|source| SpawnError::new(source, None))?;
        Ok(SpawnOutput {
            status: status.into(),
            stdout: stdout.map_err(|source| SpawnError::new(source, None))?,
            stderr: stderr.map_err(|source| SpawnError::new(source, None))?,
            large_environment_warning: self.warning(&stats),
        })
    }

    async fn communicate_merged(
        &self,
        input: &[u8],
        timeout: Duration,
    ) -> Result<SpawnOutput, SpawnError> {
        let stats = self.environment_stats();
        let (reader, writer) = io::pipe().map_err(|source| SpawnError::new(source, None))?;
        let stderr = writer
            .try_clone()
            .map_err(|source| SpawnError::new(source, None))?;
        let mut command = self
            .command()
            .map_err(|source| SpawnError::from_spawn(source, &stats, self.unshare_net))?;
        command.stdin(Stdio::piped()).stdout(writer).stderr(stderr);
        let mut child = spawn_child(&mut command)
            .map_err(|source| SpawnError::from_spawn(source, &stats, self.unshare_net))?;
        // The child holds the only write ends now.
        drop(command);
        let reader = async_pipe_reader(reader).map_err(|source| SpawnError::new(source, None))?;
        let stdin = child.stdin.take().expect("piped child stdin");

        let input_writer = tokio::spawn(write_input(stdin, input.to_vec()));
        let output_reader = tokio::spawn(read_bounded(reader, MAX_SUBPROCESS_OUTPUT_BYTES));

        let status = wait_for_child(&mut child, timeout).await;
        let input_result = join_io(input_writer, "subprocess stdin writer").await;
        let stdout = join_io(output_reader, "subprocess output reader").await;

        let status = status.map_err(|source| SpawnError::new(source, None))?;
        ignore_closed_stdin(input_result).map_err(|source| SpawnError::new(source, None))?;
        Ok(SpawnOutput {
            status: status.into(),
            stdout: stdout.map_err(|source| SpawnError::new(source, None))?,
            stderr: Vec::new(),
            large_environment_warning: self.warning(&stats),
        })
    }

    /// Runs the process with stdout and stderr sharing one pipe, copying every
    /// byte to `log` while also returning the combined output.
    pub async fn output_tee<W: Write>(
        &self,
        log: &mut W,
    ) -> io::Result<(SpawnOutput, PipeLogStats)> {
        let environment_stats = self.environment_stats();
        let (reader, writer) = io::pipe()?;
        let stderr = writer.try_clone()?;
        let mut command = self.command().map_err(|source| {
            SpawnError::from_spawn(source, &environment_stats, self.unshare_net).into_io_error()
        })?;
        command.stdout(writer).stderr(stderr);
        let mut child = spawn_child(&mut command).map_err(|source| {
            SpawnError::from_spawn(source, &environment_stats, self.unshare_net).into_io_error()
        })?;
        drop(command);

        let mut captured = Vec::new();
        let log_result = pipe_log_async(async_pipe_reader(reader)?, log, &mut captured).await;
        let status_result = child.wait().await;
        let pipe_stats = log_result?;
        let status = status_result?;

        Ok((
            SpawnOutput {
                status: status.into(),
                stdout: captured,
                stderr: Vec::new(),
                large_environment_warning: self.warning(&environment_stats),
            },
            pipe_stats,
        ))
    }

    fn command(&self) -> io::Result<Command> {
        let mut command = StdCommand::new(&self.program);
        command.args(&self.args);
        if self.env_clear {
            command.env_clear();
        }
        command.envs(&self.env);
        if self.unshare_net {
            configure_network_isolation(&mut command)?;
        }
        configure_child_process_group(&mut command);
        Ok(command.into())
    }

    fn environment_stats(&self) -> EnvironmentStats {
        let mut env = if self.env_clear {
            BTreeMap::new()
        } else {
            std::env::vars_os().collect()
        };
        env.extend(self.env.clone());
        EnvironmentStats::calculate(&env)
    }

    fn warning(&self, stats: &EnvironmentStats) -> Option<EnvironmentStats> {
        (self.warn_on_large_env && stats.size > LARGE_ENVIRONMENT_BYTES).then(|| stats.clone())
    }
}

/// Starts `command` on the runtime the caller runs on (see
/// [`crate::runtime::handle`]), which reaps it.
fn spawn_child(command: &mut Command) -> io::Result<Child> {
    let _runtime = crate::runtime::handle().enter();
    command.spawn()
}

/// Runs `command` like [`StdCommand::output`] does when no stdio is
/// configured: stdin is closed and stdout and stderr are captured.
pub async fn output(command: StdCommand) -> io::Result<Output> {
    let mut command = Command::from(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn_child(&mut command)?.wait_with_output().await
}

/// Runs `command` with the stdio it configured, collecting the streams it
/// pipes (unconfigured streams are inherited, as with [`StdCommand::spawn`]).
pub async fn configured_output(command: StdCommand) -> io::Result<Output> {
    spawn_child(&mut Command::from(command))?
        .wait_with_output()
        .await
}

/// Runs `command` like [`StdCommand::status`]: every stream is inherited
/// unless configured.
pub async fn status(command: StdCommand) -> io::Result<ExitStatus> {
    spawn_child(&mut Command::from(command))?.wait().await
}

/// What [`pipe_through`] saw of a child it fed.
#[derive(Debug)]
pub struct PipedOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Stdout passed the limit; the child was killed.
    pub over_limit: bool,
    /// The first error reading stdout or stderr.
    pub read: io::Result<()>,
    /// Writing the input to stdin (a child that exits early closes it).
    pub write: io::Result<()>,
    pub status: io::Result<ExitStatus>,
}

/// Runs `command` with the stdio it configured: writes `input` to a piped
/// stdin while reading a piped stdout (killing the child once it passes
/// `stdout_limit` bytes) and a piped stderr, then waits for it.
pub async fn pipe_through(
    command: StdCommand,
    input: &[u8],
    stdout_limit: u64,
) -> io::Result<PipedOutput> {
    let mut child = spawn_child(&mut Command::from(command))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let write = async {
        match stdin {
            Some(mut stdin) => stdin.write_all(input).await,
            None => Ok(()),
        }
    };
    let read = async {
        let read_stdout = async {
            let mut bytes = Vec::new();
            let result = match stdout {
                Some(stdout) => stdout
                    .take(stdout_limit.saturating_add(1))
                    .read_to_end(&mut bytes)
                    .await
                    .map(drop),
                None => Ok(()),
            };
            let over_limit = bytes.len() as u64 > stdout_limit;
            if over_limit {
                let _ = child.start_kill();
            }
            (bytes, over_limit, result)
        };
        let read_stderr = async {
            let mut bytes = Vec::new();
            let result = match stderr {
                Some(mut stderr) => stderr.read_to_end(&mut bytes).await.map(drop),
                None => Ok(()),
            };
            (bytes, result)
        };
        crate::runtime::join(read_stdout, read_stderr).await
    };
    let (write, ((stdout, over_limit, stdout_read), (stderr, stderr_read))) =
        crate::runtime::join(write, read).await;
    let status = child.wait().await;
    Ok(PipedOutput {
        stdout,
        stderr,
        over_limit,
        read: stdout_read.and(stderr_read),
        write,
        status,
    })
}

/// Our end of a pipe whose write end a child holds, as an async reader.
fn async_pipe_reader(reader: io::PipeReader) -> io::Result<tokio::net::unix::pipe::Receiver> {
    tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())
}

async fn write_input(mut stdin: tokio::process::ChildStdin, input: Vec<u8>) -> io::Result<()> {
    stdin.write_all(&input).await
}

async fn join_io<T>(
    worker: tokio::task::JoinHandle<io::Result<T>>,
    name: &'static str,
) -> io::Result<T> {
    worker
        .await
        .map_err(|_| io::Error::other(format!("{name} panicked")))?
}

async fn read_bounded(
    mut reader: impl AsyncRead + Unpin + Send,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        let remaining = limit.saturating_sub(output.len());
        let read_len = remaining.saturating_add(1).min(buffer.len());
        match reader.read(&mut buffer[..read_len]).await {
            Ok(0) => return Ok(output),
            Ok(read) => {
                output.extend_from_slice(&buffer[..read]);
                if output.len() > limit {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("subprocess output exceeds {limit}-byte limit"),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Waits for `child`, killing its process group once `timeout` elapses.
async fn wait_for_child(child: &mut Child, timeout: Duration) -> io::Result<ExitStatus> {
    if let Ok(status) = tokio::time::timeout(timeout, child.wait()).await {
        return status;
    }
    if let Err(error) = kill_timed_out_child(child)
        && child.try_wait()?.is_none()
    {
        return Err(error);
    }
    let _ = child.wait().await;
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "subprocess deadline elapsed",
    ))
}

#[cfg(unix)]
fn configure_child_process_group(command: &mut StdCommand) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_child_process_group(_command: &mut StdCommand) {}

#[cfg(unix)]
fn kill_timed_out_child(child: &mut Child) -> io::Result<()> {
    const SIGKILL: i32 = 9;
    if child
        .id()
        .is_some_and(|pid| signal_process_group(pid, SIGKILL).is_ok())
    {
        Ok(())
    } else {
        child.start_kill()
    }
}

#[cfg(not(unix))]
fn kill_timed_out_child(child: &mut Child) -> io::Result<()> {
    child.start_kill()
}

fn ignore_closed_stdin(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

/// Byte counts for the environment passed to `exec`, including `=` and the
/// terminating null byte for each entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentStats {
    pub size: usize,
    pub largest_name: Option<OsString>,
    pub largest_size: usize,
}

impl EnvironmentStats {
    fn calculate(env: &BTreeMap<OsString, OsString>) -> Self {
        let mut stats = Self {
            size: 0,
            largest_name: None,
            largest_size: 0,
        };

        for (name, value) in env {
            let size = name.as_encoded_bytes().len() + value.as_encoded_bytes().len() + 2;
            stats.size += size;
            if size > stats.largest_size {
                stats.largest_name = Some(name.clone());
                stats.largest_size = size;
            }
        }

        stats
    }
}

/// A process-start failure with Portage-style E2BIG environment diagnostics.
#[derive(Debug)]
pub struct SpawnError {
    source: io::Error,
    environment_stats: Option<EnvironmentStats>,
    network_isolation_requested: bool,
}

impl SpawnError {
    fn new(source: io::Error, environment_stats: Option<EnvironmentStats>) -> Self {
        Self {
            source,
            environment_stats,
            network_isolation_requested: false,
        }
    }

    fn from_spawn(
        source: io::Error,
        stats: &EnvironmentStats,
        network_isolation_requested: bool,
    ) -> Self {
        let environment_stats =
            (source.kind() == io::ErrorKind::ArgumentListTooLong).then(|| stats.clone());
        Self {
            source,
            environment_stats,
            network_isolation_requested,
        }
    }

    pub fn kind(&self) -> io::ErrorKind {
        self.source.kind()
    }

    pub fn raw_os_error(&self) -> Option<i32> {
        self.source.raw_os_error()
    }

    pub fn environment_stats(&self) -> Option<&EnvironmentStats> {
        self.environment_stats.as_ref()
    }

    pub fn network_isolation_requested(&self) -> bool {
        self.network_isolation_requested
    }

    fn into_io_error(self) -> io::Error {
        io::Error::new(self.kind(), self)
    }
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(stats) = &self.environment_stats else {
            let context = if self.network_isolation_requested {
                " with network isolation"
            } else {
                ""
            };
            return write!(f, "failed to spawn fixed argv{context}: {}", self.source);
        };
        let largest_name = stats
            .largest_name
            .as_deref()
            .unwrap_or_else(|| OsStr::new("<none>"))
            .to_string_lossy();
        write!(
            f,
            "spawn failed with E2BIG: {}. Child process environment size: {} bytes. \
             Largest environment variable: {} ({} bytes)",
            self.source, stats.size, largest_name, stats.largest_size
        )
    }
}

impl std::error::Error for SpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// A completed process status, including Unix signal exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpawnStatus {
    success: bool,
    code: Option<i32>,
    signal: Option<i32>,
}

impl SpawnStatus {
    pub fn success(self) -> bool {
        self.success
    }

    pub fn code(self) -> Option<i32> {
        self.code
    }

    pub fn signal(self) -> Option<i32> {
        self.signal
    }

    /// Returns the conventional process return code (`-signal` on Unix).
    pub fn return_code(self) -> Option<i32> {
        self.code.or_else(|| self.signal.map(|signal| -signal))
    }
}

impl From<ExitStatus> for SpawnStatus {
    fn from(status: ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            status.signal()
        };
        #[cfg(not(unix))]
        let signal = None;

        Self {
            success: status.success(),
            code: status.code(),
            signal,
        }
    }
}

/// A running child returned by [`SpawnCommand::spawn`].
#[derive(Debug)]
pub struct SpawnProcess {
    child: Child,
    pid: u32,
    process_group: ProcessGroup,
    control: Option<ProcessGroupControl>,
    status: Option<SpawnStatus>,
    large_environment_warning: Option<EnvironmentStats>,
}

/// A cloneable signal-only handle for the process group created by
/// [`SpawnCommand::spawn`].
#[derive(Debug, Clone)]
pub struct ProcessGroup {
    pid: u32,
    running: Arc<AtomicBool>,
}

/// A scheduler-owned slot for whichever package process group is currently
/// running. It contains no child handle and never waits while holding its lock.
#[derive(Debug, Clone, Default)]
pub struct ProcessGroupControl {
    state: Arc<Mutex<ProcessGroupState>>,
}

#[derive(Debug, Default)]
struct ProcessGroupState {
    current: Option<ProcessGroup>,
    requested: Option<ProcessGroupSignal>,
}

#[derive(Debug, Clone, Copy)]
enum ProcessGroupSignal {
    Terminate,
    Kill,
}

impl ProcessGroupControl {
    /// Spawns an already-configured command in a new process group and tracks
    /// it before returning to the caller.
    pub fn spawn_command(&self, mut command: StdCommand) -> io::Result<SpawnProcess> {
        configure_child_process_group(&mut command);
        let child = spawn_child(&mut command.into())?;
        SpawnProcess::new(child, Some(self.clone()))
    }

    pub fn terminate(&self) -> io::Result<()> {
        self.signal(ProcessGroupSignal::Terminate)
    }

    pub fn kill(&self) -> io::Result<()> {
        self.signal(ProcessGroupSignal::Kill)
    }

    fn register(&self, process_group: ProcessGroup) -> io::Result<()> {
        let requested = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state
                .current
                .as_ref()
                .is_some_and(|group| group.running.load(Ordering::Acquire))
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "process control already tracks a running process group",
                ));
            }
            state.current = Some(process_group.clone());
            state.requested
        };
        if let Some(requested) = requested
            && let Err(error) = requested.send(&process_group)
        {
            self.clear(process_group.id());
            return Err(error);
        }
        Ok(())
    }

    fn signal(&self, requested: ProcessGroupSignal) -> io::Result<()> {
        let (current, effective) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !matches!(state.requested, Some(ProcessGroupSignal::Kill)) {
                state.requested = Some(requested);
            }
            (state.current.clone(), state.requested.unwrap_or(requested))
        };
        current.map_or(Ok(()), |group| effective.send(&group))
    }

    fn clear(&self, pid: u32) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.current.as_ref().is_some_and(|group| group.pid == pid) {
            state.current = None;
        }
    }
}

impl ProcessGroupSignal {
    fn send(self, process_group: &ProcessGroup) -> io::Result<()> {
        match self {
            Self::Terminate => process_group.terminate(),
            Self::Kill => process_group.kill(),
        }
    }
}

impl ProcessGroup {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            running: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn id(&self) -> u32 {
        self.pid
    }

    /// Sends SIGTERM to the leader and every descendant still in its group.
    pub fn terminate(&self) -> io::Result<()> {
        self.signal(15)
    }

    /// Sends SIGKILL to the leader and every descendant still in its group.
    pub fn kill(&self) -> io::Result<()> {
        self.signal(9)
    }

    #[cfg(unix)]
    fn signal(&self, signal: i32) -> io::Result<()> {
        if !self.running.load(Ordering::Acquire) {
            return Ok(());
        }
        signal_process_group(self.pid, signal)
    }

    #[cfg(not(unix))]
    fn signal(&self, _signal: i32) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "process-group signals require Unix",
        ))
    }

    fn mark_finished(&self) {
        self.running.store(false, Ordering::Release);
    }
}

impl SpawnProcess {
    /// Tracks a just-spawned child, registering its process group with
    /// `control`. A group `control` refuses is killed; the runtime reaps it.
    fn new(child: Child, control: Option<ProcessGroupControl>) -> io::Result<Self> {
        let pid = child.id().expect("a child that was never waited has a pid");
        let process_group = ProcessGroup::new(pid);
        if let Some(control) = &control
            && let Err(error) = control.register(process_group.clone())
        {
            let _ = process_group.kill();
            process_group.mark_finished();
            return Err(error);
        }
        Ok(Self {
            child,
            pid,
            process_group,
            control,
            status: None,
            large_environment_warning: None,
        })
    }

    pub fn id(&self) -> u32 {
        self.pid
    }

    pub fn process_group(&self) -> ProcessGroup {
        self.process_group.clone()
    }

    /// Checks for completion without blocking and caches a completed status.
    pub fn poll(&mut self) -> io::Result<Option<SpawnStatus>> {
        if self.status.is_none() {
            self.status = self.child.try_wait()?.map(Into::into);
            if self.status.is_some() {
                self.mark_finished();
            }
        }
        Ok(self.status)
    }

    /// Waits for completion. Repeated calls return the cached status.
    pub async fn wait(&mut self) -> io::Result<SpawnStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let status = self.child.wait().await?.into();
        self.mark_finished();
        self.status = Some(status);
        Ok(status)
    }

    /// Waits while collecting streams that the caller configured as piped.
    pub async fn wait_with_output(self) -> io::Result<Output> {
        let Self {
            child,
            process_group,
            control,
            ..
        } = self;
        let output = child.wait_with_output().await;
        process_group.mark_finished();
        if let Some(control) = control {
            control.clear(process_group.id());
        }
        output
    }

    /// Requests graceful termination with SIGTERM on Unix.
    pub fn terminate(&mut self) -> io::Result<()> {
        if self.poll()?.is_some() {
            return Ok(());
        }

        #[cfg(unix)]
        if let Err(error) = self.process_group.terminate()
            && self.poll()?.is_none()
        {
            return Err(error);
        }
        #[cfg(not(unix))]
        self.child.start_kill()?;
        Ok(())
    }

    pub fn kill(&mut self) -> io::Result<()> {
        if self.poll()?.is_none() {
            #[cfg(unix)]
            if let Err(error) = self.process_group.kill()
                && self.poll()?.is_none()
            {
                return Err(error);
            }
            #[cfg(not(unix))]
            self.child.start_kill()?;
        }
        Ok(())
    }

    pub fn large_environment_warning(&self) -> Option<&EnvironmentStats> {
        self.large_environment_warning.as_ref()
    }

    fn mark_finished(&self) {
        self.process_group.mark_finished();
        if let Some(control) = &self.control {
            control.clear(self.process_group.id());
        }
    }
}

#[cfg(target_os = "linux")]
fn configure_network_isolation(command: &mut StdCommand) -> io::Result<()> {
    use std::os::unix::process::CommandExt;

    // SAFETY: the hook only invokes async-signal-safe unshare(2) and reads errno.
    unsafe {
        command.pre_exec(|| {
            const CLONE_NEWUTS: i32 = 0x0400_0000;
            const CLONE_NEWNET: i32 = 0x4000_0000;
            unsafe extern "C" {
                fn unshare(flags: i32) -> i32;
            }

            if unshare(CLONE_NEWNET | CLONE_NEWUTS) == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn configure_network_isolation(_command: &mut StdCommand) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "network namespace isolation requires Linux",
    ))
}

#[cfg(unix)]
fn signal_process_group(pid: u32, signal: i32) -> io::Result<()> {
    let pid = i32::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "child pid exceeds i32"))?;

    unsafe extern "C" {
        #[link_name = "kill"]
        fn libc_kill(pid: i32, signal: i32) -> i32;
    }

    // SAFETY: `pid` came from `Child::id`; the negative value targets the
    // process group established before exec.
    if unsafe { libc_kill(-pid, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Captured bytes and status from [`SpawnCommand::output`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnOutput {
    pub status: SpawnStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub large_environment_warning: Option<EnvironmentStats>,
}

/// Counters from [`pipe_log`], exposed so tests and diagnostics can prove that
/// nonblocking and partial-write paths were exercised.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PipeLogStats {
    pub bytes: usize,
    pub partial_writes: usize,
    pub would_block_retries: usize,
}

/// Copies `input` to both `log` and `mirror` without dropping bytes on partial
/// writes, interrupts, or temporary `WouldBlock` errors.
pub fn pipe_log<R: Read, L: Write, M: Write>(
    mut input: R,
    mut log: L,
    mut mirror: M,
) -> io::Result<PipeLogStats> {
    let mut stats = PipeLogStats::default();
    let mut buffer = [0; 16 * 1024];

    loop {
        let read = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        stats.bytes += read;
        write_all_retry(&mut log, &buffer[..read], &mut stats)?;
        write_all_retry(&mut mirror, &buffer[..read], &mut stats)?;
    }

    flush_retry(&mut log, &mut stats)?;
    flush_retry(&mut mirror, &mut stats)?;
    Ok(stats)
}

/// [`pipe_log`] for a child's pipe read on the runtime.
async fn pipe_log_async<L: Write, M: Write>(
    mut input: impl AsyncRead + Unpin,
    mut log: L,
    mut mirror: M,
) -> io::Result<PipeLogStats> {
    let mut stats = PipeLogStats::default();
    let mut buffer = [0; 16 * 1024];

    loop {
        let read = match input.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        stats.bytes += read;
        write_all_retry(&mut log, &buffer[..read], &mut stats)?;
        write_all_retry(&mut mirror, &buffer[..read], &mut stats)?;
    }

    flush_retry(&mut log, &mut stats)?;
    flush_retry(&mut mirror, &mut stats)?;
    Ok(stats)
}

fn write_all_retry(
    writer: &mut impl Write,
    mut bytes: &[u8],
    stats: &mut PipeLogStats,
) -> io::Result<()> {
    while !bytes.is_empty() {
        match writer.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => {
                if written < bytes.len() {
                    stats.partial_writes += 1;
                }
                bytes = &bytes[written..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                stats.would_block_retries += 1;
                // ponytail: generic Write has no readiness API; use fd polling if this is hot.
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn flush_retry(writer: &mut impl Write, stats: &mut PipeLogStats) -> io::Result<()> {
    loop {
        match writer.flush() {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                stats.would_block_retries += 1;
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Spawns ebuild phases by executing a script with a structured argv and the
/// phase environment. The script receives the phase function name as its only
/// argument.
#[derive(Debug, Clone)]
pub struct CommandSpawner {
    /// Path to the `ebuild.sh`-style entry script.
    ebuild_sh: PathBuf,
    /// Extra environment variables always present (e.g. `PATH`), kept minimal.
    base_env: BTreeMap<String, String>,
}

impl CommandSpawner {
    /// Creates a spawner for the given entry script. The base environment
    /// contains only a conservative `PATH` unless extended via
    /// [`Self::with_base_env`].
    pub fn new(ebuild_sh: impl Into<PathBuf>) -> Self {
        Self {
            ebuild_sh: ebuild_sh.into(),
            base_env: super::phase::minimal_base_env(),
        }
    }

    /// Adds or overrides a base environment variable.
    pub fn with_base_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.base_env.insert(key.into(), value.into());
        self
    }

    /// The argv that would be used for `phase` (exposed for inspection/tests).
    pub fn argv(&self, phase: Phase) -> Vec<String> {
        phase_argv(&self.ebuild_sh, phase)
    }

    /// Spawns `phase`, returning the captured stdout/stderr on completion.
    /// This is the lower-level entry point [`PhaseSpawner::run_phase`] wraps.
    pub fn spawn_capture(
        &self,
        phase: Phase,
        env: &BTreeMap<String, String>,
    ) -> std::io::Result<SpawnResult> {
        let argv = self.argv(phase);
        let program = &argv[0];
        let args = &argv[1..];

        let output = crate::runtime::block_on(
            SpawnCommand::new(program)
                .args(args)
                .envs(&self.base_env)
                .envs(env)
                .env_clear()
                .output(),
        )
        .map_err(SpawnError::into_io_error)?;

        Ok(SpawnResult {
            success: output.status.success(),
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// The captured result of a real phase spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnResult {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl PhaseSpawner for CommandSpawner {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        match self.spawn_capture(phase, env) {
            Ok(result) => PhaseOutcome {
                exit_code: None,
                phase,
                success: result.success,
                message: if result.success {
                    None
                } else {
                    Some(format!(
                        "phase {} failed (code {:?}): {}",
                        phase.func_name(),
                        result.code,
                        result.stderr.trim()
                    ))
                },
            },
            Err(err) => PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(format!("failed to spawn {}: {err}", phase.func_name())),
            },
        }
    }
}

/// Returns true when `path` is an executable file (used to validate an ebuild
/// entry script before spawning).
pub fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}
