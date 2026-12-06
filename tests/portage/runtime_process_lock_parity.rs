//! Runtime behavior ported from Portage's async process and lock tests.
//!
//! References:
//! - `research/portage/lib/portage/tests/process/test_AsyncFunction.py`
//! - `research/portage/lib/portage/tests/process/test_pickle.py`
//! - `research/portage/lib/portage/tests/locks/test_asynchronous_lock.py`
//! - `research/portage/lib/portage/tests/locks/test_lock_nonblock.py`

#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use diverge::executor::spawn::{MAX_PROCESS_PAYLOAD_BYTES, ProcessPayload};
use diverge::executor::{
    AdvisoryLock,
    AsyncAdvisoryLock,
    AsyncFunction,
    AsyncFunctionError,
    AsyncLockState,
};

const CHILD_LOCK_ROOT: &str = "DIVERGE_TEST_CHILD_LOCK_ROOT";
const CHILD_LOCK_PATH: &str = "DIVERGE_TEST_CHILD_LOCK_PATH";
const CHILD_ASYNC_STDIN: &str = "DIVERGE_TEST_CHILD_ASYNC_STDIN";

#[test]
fn async_function_propagates_results_errors_and_panics() {
    let mut value = AsyncFunction::start(|| 6 * 7);
    assert_eq!(value.wait().expect("async value"), &42);
    assert_eq!(value.result(), Some(&42));
    assert!(value.poll().expect("repeat poll"));

    let mut error = AsyncFunction::start(|| -> Result<(), &'static str> { Err("expected") });
    assert_eq!(error.wait().expect("worker completed"), &Err("expected"));

    let mut panic = AsyncFunction::start(|| panic!("worker panic"));
    let error = panic.wait().expect_err("panic must cross worker boundary");
    assert_eq!(error, AsyncFunctionError::Panicked("worker panic".into()));
    assert_eq!(panic.result(), None);
}

#[test]
fn async_function_can_be_nested_and_reports_the_current_pid() {
    let parent_pid = std::process::id();
    let mut outer = AsyncFunction::start(move || {
        let mut inner = AsyncFunction::start(std::process::id);
        (*inner.wait().expect("inner result"), std::process::id())
    });

    assert_eq!(
        outer.wait().expect("outer result"),
        &(parent_pid, parent_pid)
    );
}

#[test]
fn async_function_inherits_process_stdin() {
    if std::env::var_os(CHILD_ASYNC_STDIN).is_some() {
        let mut reader = AsyncFunction::start(|| {
            let mut input = String::new();
            std::io::stdin()
                .read_to_string(&mut input)
                .expect("read inherited stdin");
            input
        });
        assert_eq!(reader.wait().expect("stdin result"), "1\n2\n3\n");
        return;
    }

    let mut child = Command::new(std::env::current_exe().expect("test executable"))
        .args(["async_function_inherits_process_stdin", "--nocapture"])
        .env(CHILD_ASYNC_STDIN, "1")
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn stdin helper");
    child
        .stdin
        .take()
        .expect("child stdin")
        .write_all(b"1\n2\n3\n")
        .expect("write child stdin");
    assert!(child.wait().expect("wait for stdin helper").success());
}

#[test]
fn process_payload_round_trips_typed_maps_without_executable_deserialization() {
    let metadata = ProcessPayload::new(BTreeMap::from([("EAPI".into(), "8".into())]));
    let encoded = metadata.encode().expect("encode metadata");
    let metadata_copy = ProcessPayload::decode(&encoded).expect("decode metadata");
    assert_eq!(metadata_copy.len(), metadata.len());
    assert_eq!(metadata_copy, metadata);

    let files = ProcessPayload::new(BTreeMap::from([
        ("pipe_in".into(), "test-value".into()),
        ("pipe_out".into(), "test-value".into()),
    ]));
    let copy =
        ProcessPayload::decode(&files.encode().expect("encode files")).expect("decode files");
    assert_eq!(copy.get("pipe_in"), Some("test-value"));
    assert_eq!(copy, files);

    assert!(ProcessPayload::decode(br#"["not", "a", "map"]"#).is_err());
    assert!(ProcessPayload::decode(&vec![b'x'; MAX_PROCESS_PAYLOAD_BYTES + 1]).is_err());
}

#[test]
fn nonblocking_lock_reports_same_process_contention_and_hardlink_aliases() {
    let dir = tempfile::tempdir().expect("tempdir");
    let relative = Path::new("locks/package.lock");
    std::fs::create_dir(dir.path().join("locks")).expect("lock directory");

    let lock = AdvisoryLock::acquire(dir.path(), relative).expect("first lock");
    let error = AdvisoryLock::try_acquire(dir.path(), relative).expect_err("must contend");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    drop(lock);

    std::fs::hard_link(
        dir.path().join(relative),
        dir.path().join("locks/package-alias.lock"),
    )
    .expect("hardlink alias");
    let lock = AdvisoryLock::acquire(dir.path(), relative).expect("lock original inode");
    let error = AdvisoryLock::try_acquire(dir.path(), Path::new("locks/package-alias.lock"))
        .expect_err("hardlink must contend");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    drop(lock);
}

#[test]
fn nonblocking_lock_reports_cross_process_contention() {
    if let (Some(root), Some(path)) = (
        std::env::var_os(CHILD_LOCK_ROOT),
        std::env::var_os(CHILD_LOCK_PATH),
    ) {
        let error = AdvisoryLock::try_acquire(Path::new(&root), Path::new(&path))
            .expect_err("parent holds lock");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let relative = Path::new("package.lock");
    let lock = AdvisoryLock::acquire(dir.path(), relative).expect("parent lock");
    let status = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "nonblocking_lock_reports_cross_process_contention",
            "--nocapture",
        ])
        .env(CHILD_LOCK_ROOT, dir.path())
        .env(CHILD_LOCK_PATH, relative)
        .status()
        .expect("spawn lock helper");
    assert!(status.success());
    drop(lock);
}

#[test]
fn asynchronous_lock_waits_unlocks_and_cancels_under_contention() {
    let dir = tempfile::tempdir().expect("tempdir");
    let relative = Path::new("package.lock");
    let lock = AdvisoryLock::acquire(dir.path(), relative).expect("first lock");

    let mut waiting = AsyncAdvisoryLock::start(dir.path(), relative);
    thread::sleep(Duration::from_millis(20));
    assert_eq!(waiting.poll(), AsyncLockState::Waiting);
    drop(lock);
    waiting.wait().expect("acquire after release");
    assert_eq!(waiting.poll(), AsyncLockState::Acquired);
    waiting.unlock().expect("async unlock");

    let lock = AdvisoryLock::acquire(dir.path(), relative).expect("replacement lock");
    let mut cancelled = AsyncAdvisoryLock::start(dir.path(), relative);
    thread::sleep(Duration::from_millis(20));
    cancelled.cancel();
    let error = cancelled.wait().expect_err("cancelled waiter must fail");
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(cancelled.poll(), AsyncLockState::Cancelled);
    drop(lock);
}

#[test]
fn rooted_locks_reject_traversal_and_symlink_escape() {
    let root = tempfile::tempdir().expect("root");
    let outside = tempfile::tempdir().expect("outside");

    let error = AdvisoryLock::try_acquire(root.path(), Path::new("../outside.lock"))
        .expect_err("parent traversal");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);

    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).expect("escape symlink");
    let error = AdvisoryLock::try_acquire(root.path(), Path::new("escape/outside.lock"))
        .expect_err("symlink parent");
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(!outside.path().join("outside.lock").exists());
}
