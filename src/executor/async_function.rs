//! Bounded background function execution with explicit result propagation.

use std::any::Any;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsyncFunctionError {
    Panicked(String),
    WorkerDisconnected,
}

impl fmt::Display for AsyncFunctionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Panicked(message) => write!(f, "background function panicked: {message}"),
            Self::WorkerDisconnected => write!(f, "background function disconnected"),
        }
    }
}

impl std::error::Error for AsyncFunctionError {}

pub struct AsyncFunction<T> {
    receiver: Receiver<Result<T, AsyncFunctionError>>,
    worker: Option<JoinHandle<()>>,
    outcome: Option<Result<T, AsyncFunctionError>>,
}

impl<T: Send + 'static> AsyncFunction<T> {
    /// Starts one function on a worker thread. The capacity-one channel keeps
    /// result delivery bounded while preserving the process's inherited fds.
    pub fn start(function: impl FnOnce() -> T + Send + 'static) -> Self {
        let (sender, receiver) = sync_channel(1);
        let worker = thread::spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(function))
                .map_err(|panic| AsyncFunctionError::Panicked(panic_message(panic.as_ref())));
            let _ = sender.send(outcome);
        });
        Self {
            receiver,
            worker: Some(worker),
            outcome: None,
        }
    }

    /// Returns `false` while the function is still running.
    pub fn poll(&mut self) -> Result<bool, AsyncFunctionError> {
        self.receive(false);
        match &self.outcome {
            None => Ok(false),
            Some(Ok(_)) => Ok(true),
            Some(Err(error)) => Err(error.clone()),
        }
    }

    /// Waits for completion and keeps the result available for repeated reads.
    pub fn wait(&mut self) -> Result<&T, AsyncFunctionError> {
        self.receive(true);
        self.join_finished_worker();
        match self
            .outcome
            .as_ref()
            .expect("blocking receive sets outcome")
        {
            Ok(value) => Ok(value),
            Err(error) => Err(error.clone()),
        }
    }

    /// Waits for at most `timeout`, returning `None` when the worker is still
    /// running. A completed result remains available through [`Self::result`].
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<&T>, AsyncFunctionError> {
        if self.outcome.is_none() {
            match self.receiver.recv_timeout(timeout) {
                Ok(outcome) => self.outcome = Some(outcome),
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    self.outcome = Some(Err(AsyncFunctionError::WorkerDisconnected));
                }
            }
        }
        self.join_finished_worker();
        match self.outcome.as_ref().expect("receive sets outcome") {
            Ok(value) => Ok(Some(value)),
            Err(error) => Err(error.clone()),
        }
    }

    /// Waits for completion and consumes the task to return its owned result.
    pub fn into_result(mut self) -> Result<T, AsyncFunctionError> {
        self.receive(true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.outcome.take().expect("blocking receive sets outcome")
    }

    pub fn result(&self) -> Option<&T> {
        self.outcome
            .as_ref()
            .and_then(|outcome| outcome.as_ref().ok())
    }

    fn receive(&mut self, blocking: bool) {
        if self.outcome.is_some() {
            return;
        }

        let received = if blocking {
            Some(
                self.receiver
                    .recv()
                    .unwrap_or(Err(AsyncFunctionError::WorkerDisconnected)),
            )
        } else {
            match self.receiver.try_recv() {
                Ok(outcome) => Some(outcome),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err(AsyncFunctionError::WorkerDisconnected))
                }
            }
        };

        if let Some(outcome) = received {
            self.outcome = Some(outcome);
            self.join_finished_worker();
        }
    }

    fn join_finished_worker(&mut self) {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            let _ = self.worker.take().expect("checked worker").join();
        }
    }
}

fn panic_message(panic: &(dyn Any + Send)) -> String {
    if let Some(message) = panic.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}
