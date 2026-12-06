//! Signal-safe cooperative cancellation state shared by schedulers and tasks.

use std::io;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::atomic::{AtomicI32, Ordering};

const REQUESTED: i32 = i32::MIN;

#[cfg(unix)]
const SIGINT: i32 = 2;
#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
const SIG_ERR: usize = usize::MAX;

#[cfg(unix)]
static SIGNAL_INSTALLATION: Mutex<SignalInstallation> = Mutex::new(SignalInstallation {
    users: 0,
    previous_sigint: 0,
    previous_sigterm: 0,
});
#[cfg(unix)]
static SIGNAL_HANDLER_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);
#[cfg(unix)]
static SIGNAL_EPOCH: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
struct SignalInstallation {
    users: usize,
    previous_sigint: usize,
    previous_sigterm: usize,
}

/// Why scheduler cancellation was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancellationReason {
    Requested,
    Signal(i32),
}

/// A cloneable cancellation flag suitable for setting from a signal hook.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    state: Arc<AtomicI32>,
}

impl CancellationToken {
    /// Requests ordinary cooperative cancellation. The first reason wins.
    pub fn cancel(&self) -> bool {
        self.set(REQUESTED)
    }

    /// Records a positive process signal number. The first reason wins.
    pub fn cancel_for_signal(&self, signal: i32) -> bool {
        assert!(signal > 0, "signal number must be positive");
        self.set(signal)
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) != 0
    }

    pub fn reason(&self) -> Option<CancellationReason> {
        match self.state.load(Ordering::Acquire) {
            0 => None,
            REQUESTED => Some(CancellationReason::Requested),
            signal => Some(CancellationReason::Signal(signal)),
        }
    }

    fn set(&self, value: i32) -> bool {
        self.state
            .compare_exchange(0, value, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// Process-global signal handlers scoped to one scheduler run.
///
/// Concurrent schedulers share one SIGINT/SIGTERM installation. The handler
/// itself only updates lock-free atomics; cancellation callbacks and process
/// signalling happen later on scheduler threads.
pub(super) struct ScopedSignalHandlers {
    token: CancellationToken,
    #[cfg(unix)]
    seen_epoch: AtomicUsize,
}

impl ScopedSignalHandlers {
    pub(super) fn install(token: CancellationToken) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let mut installation = SIGNAL_INSTALLATION
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if installation.users == 0 {
                PENDING_SIGNAL.store(0, Ordering::Release);
                SIGNAL_HANDLER_ACTIVE.store(true, Ordering::Release);
                installation.previous_sigint = match install_handler(SIGINT) {
                    Ok(previous) => previous,
                    Err(error) => {
                        SIGNAL_HANDLER_ACTIVE.store(false, Ordering::Release);
                        return Err(error);
                    }
                };
                installation.previous_sigterm = match install_handler(SIGTERM) {
                    Ok(previous) => previous,
                    Err(error) => {
                        restore_handler(SIGINT, installation.previous_sigint);
                        SIGNAL_HANDLER_ACTIVE.store(false, Ordering::Release);
                        return Err(error);
                    }
                };
            }
            installation.users += 1;
            let epoch = SIGNAL_EPOCH.load(Ordering::Acquire);
            let seen_epoch = if PENDING_SIGNAL.load(Ordering::Acquire) == 0 {
                epoch
            } else {
                epoch.wrapping_sub(1)
            };

            Ok(Self {
                token,
                seen_epoch: AtomicUsize::new(seen_epoch),
            })
        }

        #[cfg(not(unix))]
        {
            Ok(Self { token })
        }
    }

    /// Transfers signal state into the scheduler's ordinary cancellation token.
    pub(super) fn forward(&self) {
        #[cfg(unix)]
        {
            let epoch = SIGNAL_EPOCH.load(Ordering::Acquire);
            if self.seen_epoch.swap(epoch, Ordering::AcqRel) != epoch {
                let signal = PENDING_SIGNAL.load(Ordering::Acquire);
                if signal > 0 {
                    self.token.cancel_for_signal(signal);
                }
            }
        }

        #[cfg(not(unix))]
        let _ = &self.token;
    }
}

#[cfg(unix)]
impl Drop for ScopedSignalHandlers {
    fn drop(&mut self) {
        let mut installation = SIGNAL_INSTALLATION
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        installation.users -= 1;
        if installation.users == 0 {
            SIGNAL_HANDLER_ACTIVE.store(false, Ordering::Release);
            restore_handler(SIGTERM, installation.previous_sigterm);
            restore_handler(SIGINT, installation.previous_sigint);
            PENDING_SIGNAL.store(0, Ordering::Release);
        }
    }
}

#[cfg(unix)]
extern "C" fn record_signal(signal: i32) {
    if SIGNAL_HANDLER_ACTIVE.load(Ordering::Acquire)
        && PENDING_SIGNAL
            .compare_exchange(0, signal, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        SIGNAL_EPOCH.fetch_add(1, Ordering::Release);
    }
}

#[cfg(unix)]
fn install_handler(signal: i32) -> io::Result<usize> {
    let previous = set_signal_handler(signal, record_signal as *const () as usize);
    if previous == SIG_ERR {
        Err(io::Error::last_os_error())
    } else {
        Ok(previous)
    }
}

#[cfg(unix)]
fn restore_handler(signal: i32, handler: usize) {
    let _ = set_signal_handler(signal, handler);
}

#[cfg(unix)]
fn set_signal_handler(signal: i32, handler: usize) -> usize {
    unsafe extern "C" {
        #[link_name = "signal"]
        fn libc_signal(signal: i32, handler: usize) -> usize;
    }

    // SAFETY: `handler` is either our C-ABI function or a value returned by
    // signal(2), and access is serialized for the whole installed lifetime.
    unsafe { libc_signal(signal, handler) }
}
