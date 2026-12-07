//! Root-scoped advisory locks and an asynchronous waiter.

use std::ffi::c_int;
#[cfg(target_os = "linux")]
use std::ffi::{CString, c_char};
use std::fmt;
#[cfg(not(target_os = "linux"))]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::fd::FromRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(not(target_os = "linux"))]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const LOCK_EX: c_int = 2;
const LOCK_NB: c_int = 4;
const LOCK_UN: c_int = 8;
#[cfg(target_os = "linux")]
const O_CLOEXEC: c_int = 0x8_0000;
#[cfg(target_os = "linux")]
const O_CREAT: c_int = 0x40;
#[cfg(target_os = "linux")]
const O_DIRECTORY: c_int = 0x1_0000;
#[cfg(target_os = "linux")]
const O_NOFOLLOW: c_int = 0x2_0000;
#[cfg(target_os = "linux")]
const O_RDWR: c_int = 2;

unsafe extern "C" {
    fn flock(fd: c_int, operation: c_int) -> c_int;
    #[cfg(target_os = "linux")]
    fn openat(dirfd: c_int, pathname: *const c_char, flags: c_int, ...) -> c_int;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockError {
    kind: std::io::ErrorKind,
    message: String,
}

impl LockError {
    pub fn kind(&self) -> std::io::ErrorKind {
        self.kind
    }

    fn new(kind: std::io::ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl From<std::io::Error> for LockError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.kind(), error.to_string())
    }
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LockError {}

#[derive(Debug)]
pub struct AdvisoryLock {
    file: File,
    path: PathBuf,
    locked: bool,
    /// Portage's `lockdir`/`lockfile(wantnewlockfile=True)`: the lock file is
    /// removed when the lock is released, so nothing is left behind.
    remove_on_release: bool,
}

impl AdvisoryLock {
    pub fn acquire(root: impl AsRef<Path>, path: impl AsRef<Path>) -> Result<Self, LockError> {
        Self::acquire_inner(root.as_ref(), path.as_ref(), false)
    }

    pub fn try_acquire(root: impl AsRef<Path>, path: impl AsRef<Path>) -> Result<Self, LockError> {
        Self::acquire_inner(root.as_ref(), path.as_ref(), true)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn unlock(mut self) -> Result<(), LockError> {
        self.release()
    }

    /// A lock on `path` whose file is removed on release, like the
    /// `<dir>.portage_lockfile` Portage's `lockdir` takes on the vdb.
    pub fn acquire_removable(
        root: impl AsRef<Path>,
        path: impl AsRef<Path>,
    ) -> Result<Self, LockError> {
        loop {
            let mut lock = Self::acquire_inner(root.as_ref(), path.as_ref(), false)?;
            lock.remove_on_release = true;
            // portage.locks.lockfile: a holder may have removed the file while
            // this process waited on it; the lock then guards nothing.
            if lock.still_linked() {
                return Ok(lock);
            }
            lock.remove_on_release = false;
            drop(lock);
        }
    }

    fn still_linked(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(&self.path), self.file.metadata()) {
            (Ok(on_disk), Ok(held)) => on_disk.dev() == held.dev() && on_disk.ino() == held.ino(),
            _ => false,
        }
    }

    fn acquire_inner(root: &Path, path: &Path, nonblocking: bool) -> Result<Self, LockError> {
        let (file, path) = open_rooted_lock(root, path)?;
        lock_fd(&file, nonblocking)?;
        Ok(Self {
            file,
            path,
            locked: true,
            remove_on_release: false,
        })
    }

    fn release(&mut self) -> Result<(), LockError> {
        if self.locked {
            if self.remove_on_release {
                // Removed while still held, as portage.locks.unlockfile does.
                let _ = std::fs::remove_file(&self.path);
            }
            flock_retry(self.file.as_raw_fd(), LOCK_UN, false)?;
            self.locked = false;
        }
        Ok(())
    }
}

impl Drop for AdvisoryLock {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncLockState {
    Waiting,
    Acquired,
    Released,
    Cancelled,
    Failed,
}

pub struct AsyncAdvisoryLock {
    receiver: Receiver<Result<AdvisoryLock, LockError>>,
    worker: Option<JoinHandle<()>>,
    cancelled: Arc<AtomicBool>,
    outcome: Option<Result<AdvisoryLock, LockError>>,
    released: bool,
}

impl AsyncAdvisoryLock {
    pub fn start(root: impl AsRef<Path>, path: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        let path = path.as_ref().to_path_buf();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let (sender, receiver) = sync_channel(1);
        let worker = thread::spawn(move || {
            let outcome = loop {
                if worker_cancelled.load(Ordering::Acquire) {
                    break Err(cancelled_error());
                }
                match AdvisoryLock::try_acquire(&root, &path) {
                    Ok(lock) => {
                        if worker_cancelled.load(Ordering::Acquire) {
                            drop(lock);
                            break Err(cancelled_error());
                        }
                        break Ok(lock);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => break Err(error),
                }
            };
            let _ = sender.send(outcome);
        });

        Self {
            receiver,
            worker: Some(worker),
            cancelled,
            outcome: None,
            released: false,
        }
    }

    pub fn poll(&mut self) -> AsyncLockState {
        self.receive(false);
        self.state()
    }

    pub fn wait(&mut self) -> Result<(), LockError> {
        if self.released {
            return Ok(());
        }
        self.receive(true);
        self.join_finished_worker();
        match self
            .outcome
            .as_ref()
            .expect("blocking receive sets outcome")
        {
            Ok(_) => Ok(()),
            Err(error) => Err(error.clone()),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn unlock(&mut self) -> Result<(), LockError> {
        self.wait()?;
        if let Some(Ok(lock)) = self.outcome.take() {
            lock.unlock()?;
            self.released = true;
        }
        Ok(())
    }

    fn receive(&mut self, blocking: bool) {
        if self.outcome.is_some() || self.released {
            return;
        }

        let received = if blocking {
            Some(self.receiver.recv().unwrap_or_else(|_| {
                Err(LockError::new(
                    std::io::ErrorKind::BrokenPipe,
                    "asynchronous lock worker disconnected",
                ))
            }))
        } else {
            match self.receiver.try_recv() {
                Ok(outcome) => Some(outcome),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(LockError::new(
                    std::io::ErrorKind::BrokenPipe,
                    "asynchronous lock worker disconnected",
                ))),
            }
        };

        if let Some(outcome) = received {
            self.outcome = Some(outcome);
            self.join_finished_worker();
        }
    }

    fn state(&self) -> AsyncLockState {
        if self.released {
            AsyncLockState::Released
        } else {
            match &self.outcome {
                None => AsyncLockState::Waiting,
                Some(Ok(_)) => AsyncLockState::Acquired,
                Some(Err(error)) if error.kind() == std::io::ErrorKind::Interrupted => {
                    AsyncLockState::Cancelled
                }
                Some(Err(_)) => AsyncLockState::Failed,
            }
        }
    }

    fn join_finished_worker(&mut self) {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            let _ = self.worker.take().expect("checked worker").join();
        }
    }
}

impl Drop for AsyncAdvisoryLock {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn cancelled_error() -> LockError {
    LockError::new(
        std::io::ErrorKind::Interrupted,
        "asynchronous lock acquisition cancelled",
    )
}

fn validate_relative_lock_path(relative: &Path) -> Result<(), LockError> {
    if relative.as_os_str().is_empty() || relative.is_absolute() {
        return Err(LockError::new(
            std::io::ErrorKind::InvalidInput,
            "lock path must be non-empty and relative",
        ));
    }
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(LockError::new(
            std::io::ErrorKind::InvalidInput,
            format!("unsafe lock path: {}", relative.display()),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_rooted_lock(root: &Path, relative: &Path) -> Result<(File, PathBuf), LockError> {
    validate_relative_lock_path(relative)?;
    let root = fs::canonicalize(root).map_err(LockError::from)?;
    if !root.is_dir() {
        return Err(LockError::new(
            std::io::ErrorKind::NotADirectory,
            format!("lock root is not a directory: {}", root.display()),
        ));
    }

    let mut directory = File::open(&root).map_err(LockError::from)?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(component) = component else {
            unreachable!("validated relative path")
        };
        if components.peek().is_some() {
            directory = openat_component(
                &directory,
                component,
                O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
                false,
            )?;
        } else {
            let file = openat_component(
                &directory,
                component,
                O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC,
                true,
            )?;
            if !file.metadata().map_err(LockError::from)?.is_file() {
                return Err(LockError::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("lock path is not a file: {}", relative.display()),
                ));
            }
            return Ok((file, root.join(relative)));
        }
    }
    unreachable!("validated path has a final component")
}

#[cfg(target_os = "linux")]
fn openat_component(
    directory: &File,
    name: &std::ffi::OsStr,
    flags: c_int,
    create: bool,
) -> Result<File, LockError> {
    let name = CString::new(name.as_bytes()).map_err(|_| {
        LockError::new(
            std::io::ErrorKind::InvalidInput,
            "lock path contains a null byte",
        )
    })?;
    // SAFETY: `directory` is live, `name` is nul-terminated, and creation mode
    // is supplied for the only call that includes O_CREAT.
    let fd = if create {
        unsafe { openat(directory.as_raw_fd(), name.as_ptr(), flags, 0o660 as c_int) }
    } else {
        unsafe { openat(directory.as_raw_fd(), name.as_ptr(), flags) }
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(20 | 40)) {
            return Err(LockError::new(
                std::io::ErrorKind::PermissionDenied,
                "lock path contains a symlink or non-directory parent",
            ));
        }
        return Err(error.into());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(not(target_os = "linux"))]
fn open_rooted_lock(root: &Path, relative: &Path) -> Result<(File, PathBuf), LockError> {
    validate_relative_lock_path(relative)?;
    let root = fs::canonicalize(root).map_err(LockError::from)?;
    if !root.is_dir() {
        return Err(LockError::new(
            std::io::ErrorKind::NotADirectory,
            format!("lock root is not a directory: {}", root.display()),
        ));
    }

    let mut path = root.clone();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(component) = component else {
            unreachable!("validated relative path")
        };
        path.push(component);
        if components.peek().is_some() {
            let metadata = fs::symlink_metadata(&path).map_err(LockError::from)?;
            if metadata.file_type().is_symlink() {
                return Err(LockError::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("lock path has a symlink parent: {}", path.display()),
                ));
            }
            if !metadata.is_dir() {
                return Err(LockError::new(
                    std::io::ErrorKind::NotADirectory,
                    format!("lock path parent is not a directory: {}", path.display()),
                ));
            }
        }
    }
    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(LockError::new(
            std::io::ErrorKind::PermissionDenied,
            format!("lock path is a symlink: {}", path.display()),
        ));
    }

    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    let file = options.open(&path).map_err(LockError::from)?;
    let opened = file.metadata().map_err(LockError::from)?;
    let linked = fs::metadata(&path).map_err(LockError::from)?;
    if !opened.is_file() || opened.dev() != linked.dev() || opened.ino() != linked.ino() {
        return Err(LockError::new(
            std::io::ErrorKind::PermissionDenied,
            format!("lock path changed while opening: {}", path.display()),
        ));
    }
    let canonical = fs::canonicalize(&path).map_err(LockError::from)?;
    if !canonical.starts_with(&root) {
        return Err(LockError::new(
            std::io::ErrorKind::PermissionDenied,
            format!("lock path escapes root: {}", path.display()),
        ));
    }
    Ok((file, path))
}

fn lock_fd(file: &File, nonblocking: bool) -> Result<(), LockError> {
    let operation = LOCK_EX | if nonblocking { LOCK_NB } else { 0 };
    flock_retry(file.as_raw_fd(), operation, nonblocking)
}

fn flock_retry(fd: c_int, operation: c_int, nonblocking: bool) -> Result<(), LockError> {
    loop {
        // SAFETY: `fd` belongs to a live `File`, and operation is a valid flock command.
        if unsafe { flock(fd, operation) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if nonblocking && error.kind() == std::io::ErrorKind::WouldBlock {
            return Err(LockError::new(
                std::io::ErrorKind::WouldBlock,
                "lock is already held",
            ));
        }
        return Err(error.into());
    }
}
