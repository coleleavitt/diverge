//! Event-loop and future behavior ported from Portage's utility tests.
//!
//! References:
//! - `research/portage/lib/portage/tests/util/eventloop/test_call_soon_fifo.py`
//! - `research/portage/lib/portage/tests/util/futures/asyncio/test_event_loop_in_fork.py`
//! - `research/portage/lib/portage/tests/util/futures/asyncio/test_pipe_closed.py`
//! - `research/portage/lib/portage/tests/util/futures/asyncio/test_run_until_complete.py`
//! - `research/portage/lib/portage/tests/util/futures/asyncio/test_subprocess_exec.py`
//! - `research/portage/lib/portage/tests/util/futures/asyncio/test_wakeup_fd_sigchld.py`
//! - `research/portage/lib/portage/tests/util/futures/test_done_callback.py`
//! - `research/portage/lib/portage/tests/util/futures/test_done_callback_after_exit.py`
//! - `research/portage/lib/portage/tests/util/futures/test_iter_completed.py`
//! - `research/portage/lib/portage/tests/util/futures/test_retry.py`

#![cfg(unix)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use diverge::executor::spawn::{SpawnCommand, StderrMode};
use diverge::executor::{
    AsyncFunction,
    CancellationToken,
    CompletionOrder,
    FifoEventLoop,
    RetryError,
    RetryPolicy,
    read_to_eof_async,
    retry,
};
use diverge::runtime::block_on;

const CHILD_FRESH_LOOP: &str = "DIVERGE_TEST_CHILD_FRESH_LOOP";
const CHILD_SIGNAL_STORM: &str = "DIVERGE_TEST_CHILD_SIGNAL_STORM";

#[test]
fn call_soon_is_fifo_and_run_until_complete_flushes_callbacks() {
    let event_loop = FifoEventLoop::new();
    let finished = event_loop.completion();
    let output = Arc::new(Mutex::new(Vec::new()));

    for value in 0..10 {
        let output = Arc::clone(&output);
        let finished = finished.clone();
        event_loop
            .call_soon(move || {
                output.lock().expect("output lock").push(value);
                if value == 9 {
                    finished.set_result(()).expect("finish queue");
                }
            })
            .expect("schedule callback");
    }

    event_loop
        .run_until_complete(&finished, Duration::from_secs(1))
        .expect("run FIFO callbacks");
    assert_eq!(
        *output.lock().expect("output lock"),
        (0..10).collect::<Vec<_>>()
    );

    let first = event_loop.completion();
    let callback_finished = event_loop.completion();
    let callback_finished_clone = callback_finished.clone();
    first
        .add_done_callback(move |_| {
            callback_finished_clone
                .set_result("done")
                .expect("done callback result");
        })
        .expect("register done callback");
    let first_clone = first.clone();
    event_loop
        .call_soon(move || first_clone.set_result(()).expect("first result"))
        .expect("schedule completion");
    event_loop
        .run_until_complete(&first, Duration::from_secs(1))
        .expect("run first completion");
    assert_eq!(callback_finished.result().as_deref(), Some(&"done"));
}

#[test]
fn done_callbacks_are_removable_exactly_once_and_work_after_completion() {
    let event_loop = FifoEventLoop::new();
    let future = event_loop.completion();
    let removed_calls = Arc::new(AtomicUsize::new(0));
    let kept_calls = Arc::new(AtomicUsize::new(0));

    let removed_calls_clone = Arc::clone(&removed_calls);
    let removed = future
        .add_done_callback(move |_| {
            removed_calls_clone.fetch_add(1, Ordering::SeqCst);
        })
        .expect("register removable callback");
    let kept_calls_clone = Arc::clone(&kept_calls);
    future
        .add_done_callback(move |_| {
            kept_calls_clone.fetch_add(1, Ordering::SeqCst);
        })
        .expect("register retained callback");
    assert!(future.remove_done_callback(removed));
    assert!(!future.remove_done_callback(removed));

    future.set_result(7).expect("complete future");
    event_loop
        .run_until_complete(&future, Duration::from_secs(1))
        .expect("run callbacks");
    assert_eq!(removed_calls.load(Ordering::SeqCst), 0);
    assert_eq!(kept_calls.load(Ordering::SeqCst), 1);

    for expected in 2..=4 {
        let kept_calls_clone = Arc::clone(&kept_calls);
        future
            .add_done_callback(move |_| {
                kept_calls_clone.fetch_add(1, Ordering::SeqCst);
            })
            .expect("register late callback");
        event_loop.run_until_idle().expect("run late callback");
        assert_eq!(kept_calls.load(Ordering::SeqCst), expected);
    }
}

#[test]
fn event_loop_state_is_process_local_and_can_be_reset_after_fork() {
    if let Some(parent_pid) = std::env::var_os(CHILD_FRESH_LOOP) {
        assert_ne!(
            std::process::id().to_string(),
            parent_pid.to_string_lossy().as_ref()
        );
        let event_loop = FifoEventLoop::new();
        assert_eq!(event_loop.owner_pid(), std::process::id());
        let finished = event_loop.completion();
        let finished_clone = finished.clone();
        event_loop
            .call_soon(move || finished_clone.set_result(0).expect("child result"))
            .expect("child callback");
        assert_eq!(
            *event_loop
                .run_until_complete(&finished, Duration::from_secs(1))
                .expect("child loop"),
            0
        );
        return;
    }

    let event_loop = FifoEventLoop::new();
    let queued = Arc::new(AtomicUsize::new(0));
    let queued_clone = Arc::clone(&queued);
    event_loop
        .call_soon(move || {
            queued_clone.fetch_add(1, Ordering::SeqCst);
        })
        .expect("parent callback");
    assert_eq!(
        event_loop
            .after_fork()
            .run_until_idle()
            .expect("fresh queue"),
        0
    );
    assert_eq!(event_loop.run_until_idle().expect("parent queue"), 1);

    let status = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "event_loop_state_is_process_local_and_can_be_reset_after_fork",
            "--nocapture",
        ])
        .env(CHILD_FRESH_LOOP, std::process::id().to_string())
        .status()
        .expect("spawn child loop test");
    assert!(status.success());
}

#[test]
fn closed_pipe_readers_complete_on_eof_and_enforce_bounds() {
    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let mut read = read_to_eof_async(reader, 64);
    assert!(!read.poll().expect("reader pending"));
    writer.write_all(b"pipe data").expect("write pipe");
    drop(writer);
    assert_eq!(
        read.wait()
            .expect("reader task")
            .as_ref()
            .expect("pipe read"),
        b"pipe data"
    );

    let (reader, mut writer) = UnixStream::pair().expect("socket pair");
    let mut read = read_to_eof_async(reader, 4);
    writer.write_all(b"too long").expect("write socket");
    drop(writer);
    assert_eq!(
        read.wait()
            .expect("reader task")
            .as_ref()
            .expect_err("bound must fail")
            .kind(),
        std::io::ErrorKind::InvalidData
    );

    let (reader, mut writer) = std::io::pipe().expect("writer pipe");
    drop(reader);
    let mut write = AsyncFunction::start(move || writer.write_all(b"closed peer"));
    assert_eq!(
        write
            .wait()
            .expect("writer task")
            .as_ref()
            .expect_err("closed reader must wake writer")
            .kind(),
        std::io::ErrorKind::BrokenPipe
    );
}

#[test]
fn subprocess_communication_handles_input_and_stderr_modes() {
    let output = block_on(SpawnCommand::new("/bin/cat").env_clear().communicate(
        b"hello world",
        StderrMode::Separate,
        Duration::from_secs(2),
    ))
    .expect("cat communicate");
    assert_eq!(output.stdout, b"hello world");
    assert!(output.stderr.is_empty());
    assert_eq!(output.status.return_code(), Some(0));

    let separate = block_on(
        SpawnCommand::new("/bin/sh")
            .args(["-c", "printf foo; printf bar >&2"])
            .env_clear()
            .communicate(&[], StderrMode::Separate, Duration::from_secs(2)),
    )
    .expect("separate stderr");
    assert_eq!(separate.stdout, b"foo");
    assert_eq!(separate.stderr, b"bar");

    let merged = block_on(
        SpawnCommand::new("/bin/sh")
            .args(["-c", "printf foo; printf bar >&2"])
            .env_clear()
            .communicate(&[], StderrMode::Merged, Duration::from_secs(2)),
    )
    .expect("merged stderr");
    assert_eq!(merged.stdout, b"foobar");
    assert!(merged.stderr.is_empty());
}

#[test]
fn subprocess_timeout_kills_and_reaps_the_child() {
    let started = Instant::now();
    let error = block_on(
        SpawnCommand::new("/bin/sh")
            .args(["-c", "sleep 10 & wait"])
            .env_clear()
            .communicate(&[], StderrMode::Separate, Duration::from_millis(30)),
    )
    .expect_err("sleep must time out");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn sigchld_storm_does_not_break_bounded_subprocess_completion() {
    if std::env::var_os(CHILD_SIGNAL_STORM).is_some() {
        let mut child = AsyncFunction::start(|| {
            block_on(
                SpawnCommand::new("/bin/sleep")
                    .arg("0.02")
                    .env_clear()
                    .communicate(&[], StderrMode::Separate, Duration::from_secs(2)),
            )
        });
        for _ in 0..8192 {
            send_signal(std::process::id(), 17).expect("send SIGCHLD");
        }
        assert_eq!(
            child
                .wait()
                .expect("subprocess task")
                .as_ref()
                .expect("subprocess output")
                .status
                .return_code(),
            Some(0)
        );
        return;
    }

    let status = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "sigchld_storm_does_not_break_bounded_subprocess_completion",
            "--nocapture",
        ])
        .env(CHILD_SIGNAL_STORM, "1")
        .status()
        .expect("spawn signal helper");
    assert!(status.success());
}

#[test]
fn completion_order_yields_the_actual_cross_thread_finish_order() {
    let event_loop = FifoEventLoop::new();
    let completions = [
        event_loop.completion(),
        event_loop.completion(),
        event_loop.completion(),
    ];
    let mut releases = Vec::new();
    let (ack_sender, ack_receiver) = mpsc::channel();
    for (value, completion) in completions.iter().cloned().enumerate() {
        let (release_sender, release_receiver) = mpsc::channel();
        releases.push(release_sender);
        let ack_sender = ack_sender.clone();
        thread::spawn(move || {
            release_receiver.recv().expect("release worker");
            completion.set_result(value).expect("complete worker");
            ack_sender.send(()).expect("ack completion");
        });
    }
    drop(ack_sender);

    let mut order = CompletionOrder::new(&event_loop, completions).expect("completion order");
    for index in [2, 1, 0] {
        releases[index].send(()).expect("release completion");
        ack_receiver.recv().expect("completion ack");
    }

    let actual = (0..3)
        .map(|_| {
            order
                .next_timeout(Duration::from_secs(1))
                .expect("next completion")
                .expect("completion remains")
                .result()
                .expect("completion result")
        })
        .map(|value| *value)
        .collect::<Vec<_>>();
    assert_eq!(actual, vec![2, 1, 0]);
    assert!(
        order
            .next_timeout(Duration::from_millis(1))
            .expect("completed iterator")
            .is_none()
    );
}

#[test]
fn retry_succeeds_or_exhausts_at_the_configured_attempt_bound() {
    let cancellation = CancellationToken::default();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);
    let policy = RetryPolicy::new(4)
        .with_attempt_timeout(Duration::from_millis(100))
        .with_backoff(Duration::from_millis(1), Duration::from_millis(2));
    let result = retry(policy, &cancellation, move |_, _| {
        let attempt = attempts_clone.fetch_add(1, Ordering::SeqCst) + 1;
        if attempt < 3 {
            Err("not yet")
        } else {
            Ok("success")
        }
    })
    .expect("third attempt succeeds");
    assert_eq!(result, "success");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);
    let error = retry(
        RetryPolicy::new(4)
            .with_attempt_timeout(Duration::from_millis(100))
            .with_backoff(Duration::ZERO, Duration::ZERO),
        &CancellationToken::default(),
        move |_, _| -> Result<(), &'static str> {
            attempts_clone.fetch_add(1, Ordering::SeqCst);
            Err("expected")
        },
    )
    .expect_err("retry must exhaust");
    assert!(matches!(
        error,
        RetryError::Exhausted {
            attempts: 4,
            last_error: "expected"
        }
    ));
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
}

#[test]
fn retry_timeouts_and_external_cancellation_are_bounded() {
    let started = Instant::now();
    let error = retry(
        RetryPolicy::new(2)
            .with_attempt_timeout(Duration::from_millis(20))
            .with_backoff(Duration::ZERO, Duration::ZERO),
        &CancellationToken::default(),
        |_, attempt_cancel| -> Result<(), ()> {
            while !attempt_cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            Err(())
        },
    )
    .expect_err("attempts must time out");
    assert!(matches!(error, RetryError::AttemptTimedOut { attempts: 2 }));
    assert!(started.elapsed() < Duration::from_secs(1));

    let overall = retry(
        RetryPolicy::new(100)
            .with_attempt_timeout(Duration::from_millis(100))
            .with_overall_timeout(Duration::from_millis(30))
            .with_backoff(Duration::from_millis(1), Duration::from_millis(2)),
        &CancellationToken::default(),
        |_, _| -> Result<(), &'static str> { Err("still failing") },
    )
    .expect_err("overall retry deadline");
    assert!(matches!(
        overall,
        RetryError::OverallTimedOut {
            last_error: Some("still failing"),
            ..
        }
    ));

    let cancellation = CancellationToken::default();
    let worker_cancellation = cancellation.clone();
    let worker = thread::spawn(move || {
        retry(
            RetryPolicy::new(100).with_attempt_timeout(Duration::from_secs(1)),
            &worker_cancellation,
            |_, attempt_cancel| -> Result<(), ()> {
                while !attempt_cancel.is_cancelled() {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(())
            },
        )
    });
    thread::sleep(Duration::from_millis(30));
    cancellation.cancel();
    assert!(matches!(
        worker.join().expect("retry worker"),
        Err(RetryError::Cancelled { .. })
    ));
}

fn send_signal(pid: u32, signal: i32) -> std::io::Result<()> {
    unsafe extern "C" {
        #[link_name = "kill"]
        fn libc_kill(pid: i32, signal: i32) -> i32;
    }
    let pid = i32::try_from(pid)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "pid too large"))?;
    // SAFETY: the pid is this helper process and SIGCHLD is a valid signal.
    if unsafe { libc_kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
