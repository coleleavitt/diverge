//! Small FIFO callback and completion primitives for executor coordination.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};
use std::{fmt, thread};

use super::async_function::{AsyncFunction, AsyncFunctionError};
use super::cancellation::CancellationToken;

type Callback = Box<dyn FnOnce() + Send + 'static>;
type DoneCallback<T> = Box<dyn FnOnce(Completion<T>) + Send + 'static>;

struct LoopInner {
    owner_pid: u32,
    queue: Mutex<VecDeque<Callback>>,
    ready: Condvar,
}

#[derive(Clone)]
pub struct FifoEventLoop {
    inner: Arc<LoopInner>,
}

impl Default for FifoEventLoop {
    fn default() -> Self {
        Self::new()
    }
}

impl FifoEventLoop {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(LoopInner {
                owner_pid: std::process::id(),
                queue: Mutex::new(VecDeque::new()),
                ready: Condvar::new(),
            }),
        }
    }

    pub fn owner_pid(&self) -> u32 {
        self.inner.owner_pid
    }

    /// Returns fresh process-local state for use after a fork boundary.
    pub fn after_fork(&self) -> Self {
        Self::new()
    }

    pub fn completion<T: Send + Sync + 'static>(&self) -> Completion<T> {
        Completion::new(self)
    }

    pub fn call_soon(&self, callback: impl FnOnce() + Send + 'static) -> Result<(), LoopError> {
        self.ensure_owner()?;
        self.inner
            .queue
            .lock()
            .map_err(|_| LoopError::Poisoned)?
            .push_back(Box::new(callback));
        self.inner.ready.notify_one();
        Ok(())
    }

    pub fn run_until_idle(&self) -> Result<usize, LoopError> {
        self.ensure_owner()?;
        let mut executed = 0;
        loop {
            let callback = self
                .inner
                .queue
                .lock()
                .map_err(|_| LoopError::Poisoned)?
                .pop_front();
            let Some(callback) = callback else {
                return Ok(executed);
            };
            callback();
            executed += 1;
        }
    }

    pub fn run_until_complete<T: Send + Sync + 'static>(
        &self,
        completion: &Completion<T>,
        timeout: Duration,
    ) -> Result<Arc<T>, LoopError> {
        self.ensure_owner()?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(LoopError::InvalidTimeout)?;
        loop {
            if completion.is_settled()? {
                return completion.result().ok_or(LoopError::CompletionLost);
            }
            self.run_one_until(deadline)?;
        }
    }

    fn run_one_until(&self, deadline: Instant) -> Result<(), LoopError> {
        self.ensure_owner()?;
        let mut queue = self.inner.queue.lock().map_err(|_| LoopError::Poisoned)?;
        loop {
            if let Some(callback) = queue.pop_front() {
                drop(queue);
                callback();
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(LoopError::Timeout);
            }
            let (next_queue, wait) = self
                .inner
                .ready
                .wait_timeout(queue, deadline.duration_since(now))
                .map_err(|_| LoopError::Poisoned)?;
            queue = next_queue;
            if wait.timed_out() && queue.is_empty() {
                return Err(LoopError::Timeout);
            }
            if queue.is_empty() {
                return Ok(());
            }
        }
    }

    fn ensure_owner(&self) -> Result<(), LoopError> {
        let current_pid = std::process::id();
        if self.inner.owner_pid == current_pid {
            Ok(())
        } else {
            Err(LoopError::ForkedProcess {
                owner_pid: self.inner.owner_pid,
                current_pid,
            })
        }
    }

    fn wake(&self) {
        self.inner.ready.notify_all();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopError {
    Timeout,
    InvalidTimeout,
    ForkedProcess { owner_pid: u32, current_pid: u32 },
    Closed,
    Poisoned,
    CompletionLost,
}

impl fmt::Display for LoopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("event loop deadline elapsed"),
            Self::InvalidTimeout => f.write_str("event loop timeout is too large"),
            Self::ForkedProcess {
                owner_pid,
                current_pid,
            } => write!(
                f,
                "event loop belongs to process {owner_pid}, current process is {current_pid}"
            ),
            Self::Closed => f.write_str("event loop is closed"),
            Self::Poisoned => f.write_str("event loop state is poisoned"),
            Self::CompletionLost => f.write_str("completion result was lost"),
        }
    }
}

impl std::error::Error for LoopError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CallbackId(u64);

struct CompletionState<T> {
    result: Option<Arc<T>>,
    callbacks: BTreeMap<CallbackId, DoneCallback<T>>,
    pending_callbacks: usize,
    next_callback_id: u64,
}

pub struct Completion<T> {
    state: Arc<Mutex<CompletionState<T>>>,
    event_loop: Weak<LoopInner>,
}

impl<T> Clone for Completion<T> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            event_loop: self.event_loop.clone(),
        }
    }
}

impl<T: Send + Sync + 'static> Completion<T> {
    fn new(event_loop: &FifoEventLoop) -> Self {
        Self {
            state: Arc::new(Mutex::new(CompletionState {
                result: None,
                callbacks: BTreeMap::new(),
                pending_callbacks: 0,
                next_callback_id: 0,
            })),
            event_loop: Arc::downgrade(&event_loop.inner),
        }
    }

    pub fn set_result(&self, value: T) -> Result<(), CompletionError> {
        let callbacks = {
            let mut state = self.state.lock().map_err(|_| LoopError::Poisoned)?;
            if state.result.is_some() {
                return Err(CompletionError::AlreadyCompleted);
            }
            state.result = Some(Arc::new(value));
            let callbacks = std::mem::take(&mut state.callbacks)
                .into_values()
                .collect::<Vec<_>>();
            state.pending_callbacks = callbacks.len();
            callbacks
        };
        self.event_loop()?.wake();

        let mut first_error = None;
        for callback in callbacks {
            if let Err(error) = self.schedule_callback(callback) {
                self.callback_finished();
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), |error| Err(error.into()))
    }

    pub fn add_done_callback(
        &self,
        callback: impl FnOnce(Completion<T>) + Send + 'static,
    ) -> Result<CallbackId, CompletionError> {
        let callback = Box::new(callback) as DoneCallback<T>;
        let (id, ready_callback) = {
            let mut state = self.state.lock().map_err(|_| LoopError::Poisoned)?;
            let id = CallbackId(state.next_callback_id);
            state.next_callback_id = state.next_callback_id.wrapping_add(1);
            if state.result.is_some() {
                state.pending_callbacks += 1;
                (id, Some(callback))
            } else {
                state.callbacks.insert(id, callback);
                (id, None)
            }
        };
        if let Some(callback) = ready_callback
            && let Err(error) = self.schedule_callback(callback)
        {
            self.callback_finished();
            return Err(error.into());
        }
        Ok(id)
    }

    pub fn remove_done_callback(&self, id: CallbackId) -> bool {
        self.state
            .lock()
            .map(|mut state| state.callbacks.remove(&id).is_some())
            .unwrap_or(false)
    }

    pub fn is_done(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.result.is_some())
            .unwrap_or(false)
    }

    pub fn result(&self) -> Option<Arc<T>> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.result.clone())
    }

    fn is_settled(&self) -> Result<bool, LoopError> {
        let state = self.state.lock().map_err(|_| LoopError::Poisoned)?;
        Ok(state.result.is_some() && state.pending_callbacks == 0)
    }

    fn schedule_callback(&self, callback: DoneCallback<T>) -> Result<(), LoopError> {
        let event_loop = self.event_loop()?;
        let callback_completion = self.clone();
        let pending_completion = self.clone();
        event_loop.call_soon(move || {
            let result = catch_unwind(AssertUnwindSafe(|| callback(callback_completion)));
            pending_completion.callback_finished();
            if let Err(panic) = result {
                resume_unwind(panic);
            }
        })
    }

    fn callback_finished(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.pending_callbacks = state.pending_callbacks.saturating_sub(1);
        }
        if let Ok(event_loop) = self.event_loop() {
            event_loop.wake();
        }
    }

    fn event_loop(&self) -> Result<FifoEventLoop, LoopError> {
        self.event_loop
            .upgrade()
            .map(|inner| FifoEventLoop { inner })
            .ok_or(LoopError::Closed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionError {
    AlreadyCompleted,
    Loop(LoopError),
}

impl From<LoopError> for CompletionError {
    fn from(error: LoopError) -> Self {
        Self::Loop(error)
    }
}

impl fmt::Display for CompletionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyCompleted => f.write_str("completion already has a result"),
            Self::Loop(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CompletionError {}

pub struct CompletionOrder<T> {
    event_loop: FifoEventLoop,
    receiver: Receiver<Completion<T>>,
    remaining: usize,
}

impl<T: Send + Sync + 'static> CompletionOrder<T> {
    pub fn new(
        event_loop: &FifoEventLoop,
        completions: impl IntoIterator<Item = Completion<T>>,
    ) -> Result<Self, CompletionError> {
        let completions = completions.into_iter().collect::<Vec<_>>();
        let remaining = completions.len();
        let (sender, receiver) = sync_channel(remaining.max(1));
        for completion in completions {
            let sender = sender.clone();
            completion.add_done_callback(move |completion| {
                let _ = sender.send(completion);
            })?;
        }
        drop(sender);
        Ok(Self {
            event_loop: event_loop.clone(),
            receiver,
            remaining,
        })
    }

    pub fn next_timeout(&mut self, timeout: Duration) -> Result<Option<Completion<T>>, LoopError> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(LoopError::InvalidTimeout)?;
        loop {
            match self.receiver.try_recv() {
                Ok(completion) => {
                    self.remaining -= 1;
                    return Ok(Some(completion));
                }
                Err(TryRecvError::Empty) => self.event_loop.run_one_until(deadline)?,
                Err(TryRecvError::Disconnected) => return Err(LoopError::CompletionLost),
            }
        }
    }
}

pub fn read_to_eof_async<R: Read + Send + 'static>(
    mut reader: R,
    limit: usize,
) -> AsyncFunction<io::Result<Vec<u8>>> {
    AsyncFunction::start(move || super::ebuild_ipc::read_to_eof_bounded(&mut reader, limit))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    max_attempts: usize,
    attempt_timeout: Duration,
    overall_timeout: Option<Duration>,
    initial_delay: Duration,
    maximum_delay: Duration,
}

impl RetryPolicy {
    pub fn new(max_attempts: usize) -> Self {
        Self {
            max_attempts,
            attempt_timeout: Duration::from_secs(30),
            overall_timeout: None,
            initial_delay: Duration::from_millis(10),
            maximum_delay: Duration::from_secs(1),
        }
    }

    pub fn with_attempt_timeout(mut self, timeout: Duration) -> Self {
        self.attempt_timeout = timeout;
        self
    }

    pub fn with_overall_timeout(mut self, timeout: Duration) -> Self {
        self.overall_timeout = Some(timeout);
        self
    }

    pub fn with_backoff(mut self, initial: Duration, maximum: Duration) -> Self {
        self.initial_delay = initial;
        self.maximum_delay = maximum;
        self
    }

    fn validate(self) -> Result<Self, &'static str> {
        if !(1..=10_000).contains(&self.max_attempts) {
            return Err("max_attempts must be between 1 and 10000");
        }
        if self.attempt_timeout.is_zero() {
            return Err("attempt_timeout must be non-zero");
        }
        if self
            .overall_timeout
            .is_some_and(|timeout| timeout.is_zero())
        {
            return Err("overall_timeout must be non-zero");
        }
        if self.maximum_delay < self.initial_delay {
            return Err("maximum_delay must not be less than initial_delay");
        }
        Ok(self)
    }

    fn delay_after(self, attempt: usize) -> Duration {
        let shift = u32::try_from(attempt.saturating_sub(1).min(31)).expect("bounded shift");
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        self.initial_delay
            .saturating_mul(factor)
            .min(self.maximum_delay)
    }
}

#[derive(Debug)]
pub enum RetryError<E> {
    InvalidPolicy(&'static str),
    Cancelled {
        attempts: usize,
    },
    AttemptTimedOut {
        attempts: usize,
    },
    OverallTimedOut {
        attempts: usize,
        last_error: Option<E>,
    },
    Exhausted {
        attempts: usize,
        last_error: E,
    },
    Worker(AsyncFunctionError),
}

impl<E: fmt::Display> fmt::Display for RetryError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPolicy(message) => write!(f, "invalid retry policy: {message}"),
            Self::Cancelled { attempts } => write!(f, "retry cancelled after {attempts} attempts"),
            Self::AttemptTimedOut { attempts } => {
                write!(f, "retry attempt timed out after {attempts} attempts")
            }
            Self::OverallTimedOut { attempts, .. } => {
                write!(f, "retry deadline elapsed after {attempts} attempts")
            }
            Self::Exhausted {
                attempts,
                last_error,
            } => write!(f, "retry exhausted after {attempts} attempts: {last_error}"),
            Self::Worker(error) => error.fmt(f),
        }
    }
}

impl<E: fmt::Debug + fmt::Display + 'static> std::error::Error for RetryError<E> {}

pub fn retry<T, E, F>(
    policy: RetryPolicy,
    cancellation: &CancellationToken,
    operation: F,
) -> Result<T, RetryError<E>>
where
    T: Send + 'static,
    E: Send + 'static,
    F: Fn(usize, CancellationToken) -> Result<T, E> + Send + Sync + 'static,
{
    let policy = policy.validate().map_err(RetryError::InvalidPolicy)?;
    let started = Instant::now();
    let overall_deadline = policy
        .overall_timeout
        .map(|timeout| {
            started
                .checked_add(timeout)
                .ok_or(RetryError::InvalidPolicy("overall timeout is too large"))
        })
        .transpose()?;
    started
        .checked_add(policy.maximum_delay)
        .ok_or(RetryError::InvalidPolicy("retry delay is too large"))?;
    let operation = Arc::new(operation);
    let mut last_error = None;

    for attempt in 1..=policy.max_attempts {
        if cancellation.is_cancelled() {
            return Err(RetryError::Cancelled {
                attempts: attempt - 1,
            });
        }
        if deadline_elapsed(overall_deadline) {
            return Err(RetryError::OverallTimedOut {
                attempts: attempt - 1,
                last_error,
            });
        }

        let attempt_cancellation = CancellationToken::default();
        let worker_cancellation = attempt_cancellation.clone();
        let operation = Arc::clone(&operation);
        let mut worker = AsyncFunction::start(move || operation(attempt, worker_cancellation));
        let attempt_deadline = Instant::now()
            .checked_add(policy.attempt_timeout)
            .ok_or(RetryError::InvalidPolicy("attempt timeout is too large"))?;
        let mut timed_out = false;

        loop {
            if cancellation.is_cancelled() {
                attempt_cancellation.cancel();
                let _ = worker.wait_timeout(Duration::from_millis(10));
                return Err(RetryError::Cancelled { attempts: attempt });
            }
            if deadline_elapsed(overall_deadline) {
                attempt_cancellation.cancel();
                let _ = worker.wait_timeout(Duration::from_millis(10));
                return Err(RetryError::OverallTimedOut {
                    attempts: attempt,
                    last_error,
                });
            }
            let now = Instant::now();
            if now >= attempt_deadline {
                attempt_cancellation.cancel();
                let _ = worker.wait_timeout(Duration::from_millis(10));
                timed_out = true;
                break;
            }
            let wait = attempt_deadline
                .duration_since(now)
                .min(Duration::from_millis(10));
            match worker.wait_timeout(wait) {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(error) => return Err(RetryError::Worker(error)),
            }
        }

        if timed_out {
            if attempt == policy.max_attempts {
                return Err(RetryError::AttemptTimedOut { attempts: attempt });
            }
        } else {
            match worker.into_result().map_err(RetryError::Worker)? {
                Ok(value) => return Ok(value),
                Err(error) => {
                    last_error = Some(error);
                    if attempt == policy.max_attempts {
                        return Err(RetryError::Exhausted {
                            attempts: attempt,
                            last_error: last_error.expect("attempt failed"),
                        });
                    }
                }
            }
        }

        let pause = policy.delay_after(attempt);
        if let Err(reason) = wait_for_retry(pause, cancellation, overall_deadline) {
            return match reason {
                RetryPause::Cancelled => Err(RetryError::Cancelled { attempts: attempt }),
                RetryPause::TimedOut => Err(RetryError::OverallTimedOut {
                    attempts: attempt,
                    last_error,
                }),
            };
        }
    }
    unreachable!("validated retry loop has at least one attempt")
}

enum RetryPause {
    Cancelled,
    TimedOut,
}

fn wait_for_retry(
    duration: Duration,
    cancellation: &CancellationToken,
    overall_deadline: Option<Instant>,
) -> Result<(), RetryPause> {
    let delay_deadline = Instant::now()
        .checked_add(duration)
        .unwrap_or_else(Instant::now);
    loop {
        if cancellation.is_cancelled() {
            return Err(RetryPause::Cancelled);
        }
        if deadline_elapsed(overall_deadline) {
            return Err(RetryPause::TimedOut);
        }
        let now = Instant::now();
        if now >= delay_deadline {
            return Ok(());
        }
        thread::sleep(
            delay_deadline
                .duration_since(now)
                .min(Duration::from_millis(10)),
        );
    }
}

fn deadline_elapsed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}
