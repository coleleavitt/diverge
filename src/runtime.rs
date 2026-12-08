//! The async runtime boundary.
//!
//! diverge runs on one tokio runtime that the entry point (`src/main.rs`, the
//! theseus adapter's `--emerge` mode) builds with [`build`] and enters for the
//! whole run. Waiting on processes, the network, timers and locks is async on
//! that runtime; the resolver, parsers and other pure computation stay plain
//! synchronous code. Synchronous code reaches async work through [`block_on`],
//! which is only called from synchronous contexts: the main thread or a
//! `spawn_blocking` / worker-pool thread, never from inside a task.

use std::future::{Future, poll_fn};
use std::io;
use std::pin::pin;
use std::sync::OnceLock;
use std::task::Poll;

use tokio::runtime::{Builder, Handle, Runtime};

/// Builds the multi-threaded runtime the entry point enters.
pub fn build() -> io::Result<Runtime> {
    Builder::new_multi_thread().enable_all().build()
}

/// The runtime the caller entered. Library callers that entered none (tests,
/// embedders calling [`crate::run`] directly) share one runtime built on first
/// use, so a child spawned in one call can be awaited in the next.
pub fn handle() -> Handle {
    static LIBRARY_RUNTIME: OnceLock<Runtime> = OnceLock::new();
    Handle::try_current().unwrap_or_else(|_| {
        LIBRARY_RUNTIME
            .get_or_init(|| build().expect("build the library tokio runtime"))
            .handle()
            .clone()
    })
}

/// Runs `future` to completion from synchronous code on [`handle`]'s runtime.
///
/// # Panics
///
/// Panics when called from inside an async task, like
/// [`Handle::block_on`]: async code awaits the future instead.
pub fn block_on<F: Future>(future: F) -> F::Output {
    handle().block_on(future)
}

/// Waits `duration` on the runtime's timer, from synchronous code.
pub fn sleep(duration: std::time::Duration) {
    block_on(async { tokio::time::sleep(duration).await });
}

/// Polls both futures on the current task until both finish (tokio's `join!`
/// without the proc-macro feature). Neither needs to be `'static`, so a
/// child's stdin writer can borrow the caller's buffer.
pub(crate) async fn join<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let mut a = pin!(a);
    let mut b = pin!(b);
    let (mut a_output, mut b_output) = (None, None);
    poll_fn(|context| {
        if a_output.is_none()
            && let Poll::Ready(output) = a.as_mut().poll(context)
        {
            a_output = Some(output);
        }
        if b_output.is_none()
            && let Poll::Ready(output) = b.as_mut().poll(context)
        {
            b_output = Some(output);
        }
        if a_output.is_some() && b_output.is_some() {
            Poll::Ready((a_output.take().unwrap(), b_output.take().unwrap()))
        } else {
            Poll::Pending
        }
    })
    .await
}
