//! Bounded background function execution with explicit result propagation.

use std::any::Any;
use std::fmt;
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
    worker: Option<tokio::task::JoinHandle<T>>,
    outcome: Option<Result<T, AsyncFunctionError>>,
}

impl<T: Send + 'static> AsyncFunction<T> {
    /// Starts one function as a blocking task on the runtime; the process's
    /// inherited fds stay as they are.
    pub fn start(function: impl FnOnce() -> T + Send + 'static) -> Self {
        Self {
            worker: Some(crate::runtime::handle().spawn_blocking(function)),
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
        if self.outcome.is_none()
            && let Some(worker) = self.worker.as_mut()
        {
            let finished = crate::runtime::block_on(async {
                tokio::time::timeout(timeout, worker).await.ok()
            });
            let Some(finished) = finished else {
                return Ok(None);
            };
            self.worker = None;
            self.outcome = Some(finished.map_err(join_error));
        }
        match self.outcome.as_ref().expect("receive sets outcome") {
            Ok(value) => Ok(Some(value)),
            Err(error) => Err(error.clone()),
        }
    }

    /// Waits for completion and consumes the task to return its owned result.
    pub fn into_result(mut self) -> Result<T, AsyncFunctionError> {
        self.receive(true);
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
        let Some(worker) = self
            .worker
            .take_if(|worker| blocking || worker.is_finished())
        else {
            return;
        };
        self.outcome = Some(crate::runtime::block_on(worker).map_err(join_error));
    }
}

fn join_error(error: tokio::task::JoinError) -> AsyncFunctionError {
    match error.try_into_panic() {
        Ok(panic) => AsyncFunctionError::Panicked(panic_message(panic.as_ref())),
        Err(_) => AsyncFunctionError::WorkerDisconnected,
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
