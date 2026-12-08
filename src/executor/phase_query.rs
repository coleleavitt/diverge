//! has_version / best_version for ebuild phases: Portage's ebuild IPC
//! (`__ebuild_ipc` in phase-helpers.sh, answered by
//! `lib/portage/package/ebuild/_ipc/QueryCommand.py` in the emerge process).
//!
//! The phase writes one request to the FIFO `${PORTAGE_BUILDDIR}/.ipc/in`
//! (NUL-separated: command, root, atom) and reads the reply from
//! `${PORTAGE_BUILDDIR}/.ipc/out` (NUL-separated: exit code, stdout,
//! stderr). A thread of the spawning process answers through
//! [`PhaseQueries`] until the phase is over.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const O_NONBLOCK: i32 = 0o4000;
const ENXIO: i32 = 6;
const RETRY: Duration = Duration::from_millis(5);

/// What QueryCommand.__call__ returns: `(stdout, stderr, returncode)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryReply {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// The package database an ebuild's has_version and best_version query.
pub trait PhaseQueries: Send + Sync + std::fmt::Debug {
    /// QueryCommand for `command` (`has_version` or `best_version`), the
    /// root the helper resolved and the atom.
    fn query(&self, command: &str, root: &str, atom: &str) -> QueryReply;
}

/// The FIFO pair and the thread answering it during one phase.
pub(crate) struct QueryServer {
    request: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl QueryServer {
    /// Creates `<build_dir>/.ipc/{in,out}` (owned by `owner` when the phase
    /// drops privileges) and starts answering.
    pub(crate) fn start(
        build_dir: &Path,
        owner: Option<(u32, u32)>,
        queries: Arc<dyn PhaseQueries>,
    ) -> io::Result<Self> {
        let dir = build_dir.join(".ipc");
        std::fs::create_dir_all(&dir)?;
        let request = dir.join("in");
        let reply = dir.join("out");
        for fifo in [&request, &reply] {
            match std::fs::remove_file(fifo) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            make_fifo(fifo)?;
        }
        if let Some((uid, gid)) = owner {
            for path in [&dir, &request, &reply] {
                std::os::unix::fs::chown(path, Some(uid), Some(gid))?;
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let request = request.clone();
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || serve(&request, &reply, &stop, queries.as_ref()))
        };
        Ok(Self {
            request,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for QueryServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let Some(thread) = self.thread.take() else {
            return;
        };
        // An empty command ends the thread, which is (or will be) waiting
        // to open the request FIFO, unless it already ended.
        while !thread.is_finished() {
            match OpenOptions::new()
                .write(true)
                .custom_flags(O_NONBLOCK)
                .open(&self.request)
            {
                Ok(mut fifo) => {
                    let _ = fifo.write_all(b"\0");
                    break;
                }
                Err(error) if error.raw_os_error() == Some(ENXIO) => std::thread::sleep(RETRY),
                Err(_) => break,
            }
        }
        let _ = thread.join();
    }
}

fn serve(request: &Path, reply: &Path, stop: &AtomicBool, queries: &dyn PhaseQueries) {
    loop {
        let mut bytes = Vec::new();
        let read = File::open(request)
            .and_then(|fifo| fifo.take(MAX_REQUEST_BYTES).read_to_end(&mut bytes));
        if read.is_err() {
            return;
        }
        let fields: Vec<String> = bytes
            .split(|byte| *byte == 0)
            .map(|field| String::from_utf8_lossy(field).into_owned())
            .collect();
        let command = fields.first().map_or("", String::as_str);
        if command.is_empty() {
            return;
        }
        let answer = match fields.as_slice() {
            [command, root, atom, ..] => queries.query(command, root, atom),
            _ => QueryReply {
                stdout: String::new(),
                stderr: format!("{command}: malformed request\n"),
                code: 3,
            },
        };
        let message = format!("{}\0{}\0{}\0", answer.code, answer.stdout, answer.stderr);
        // The phase opens the reply FIFO right after it wrote the request.
        loop {
            match OpenOptions::new()
                .write(true)
                .custom_flags(O_NONBLOCK)
                .open(reply)
            {
                Ok(mut fifo) => {
                    let _ = fifo.write_all(message.as_bytes());
                    break;
                }
                Err(error) if error.raw_os_error() == Some(ENXIO) => {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(RETRY);
                }
                Err(_) => return,
            }
        }
    }
}

fn make_fifo(path: &Path) -> io::Result<()> {
    unsafe extern "C" {
        fn mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
    }
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "FIFO path contains NUL"))?;
    // SAFETY: `path` is a valid NUL-terminated string for the call.
    if unsafe { mkfifo(path.as_ptr(), 0o600) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
