//! GNU make jobserver participation for package-level scheduler jobs.

#[cfg(target_os = "linux")]
use std::fs::{File, OpenOptions};
#[cfg(target_os = "linux")]
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::{fmt, io};

/// Failure to parse or connect to inherited GNU make jobserver descriptors.
#[derive(Debug)]
pub enum JobserverError {
    InvalidAuth(String),
    InvalidDescriptor { fd: i32, source: io::Error },
    NotPipe(i32),
    UnsupportedAuth(String),
    Io(io::Error),
}

impl fmt::Display for JobserverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAuth(auth) => write!(f, "invalid jobserver authentication: {auth}"),
            Self::InvalidDescriptor { fd, source } => {
                write!(f, "cannot open jobserver descriptor {fd}: {source}")
            }
            Self::NotPipe(fd) => write!(f, "jobserver descriptor {fd} is not a pipe"),
            Self::UnsupportedAuth(auth) => {
                write!(f, "unsupported jobserver authentication: {auth}")
            }
            Self::Io(source) => write!(f, "jobserver I/O failed: {source}"),
        }
    }
}

impl std::error::Error for JobserverError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidDescriptor { source, .. } | Self::Io(source) => Some(source),
            _ => None,
        }
    }
}

/// A client for a jobserver inherited through `MAKEFLAGS`.
///
/// The inherited client starts with GNU make's implicit job slot. Additional
/// slots consume one byte from the advertised pipe and return it when dropped.
#[derive(Debug)]
pub struct Jobserver {
    #[cfg(target_os = "linux")]
    read: File,
    #[cfg(target_os = "linux")]
    write: Arc<Mutex<File>>,
    implicit_available: Arc<AtomicBool>,
}

impl Jobserver {
    /// Connects to the last `--jobserver-auth=R,W` descriptor pair in
    /// `makeflags`, falling back to the legacy `--jobserver-fds=R,W` spelling.
    pub fn from_makeflags(makeflags: &str) -> Result<Option<Self>, JobserverError> {
        let Some(auth) = jobserver_auth(makeflags) else {
            return Ok(None);
        };
        let (read_fd, write_fd) = parse_descriptors(auth)?;

        #[cfg(target_os = "linux")]
        {
            const O_NONBLOCK: i32 = 0o4000;

            let read = OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open(format!("/dev/fd/{read_fd}"))
                .map_err(|source| JobserverError::InvalidDescriptor {
                    fd: read_fd,
                    source,
                })?;
            let write = OpenOptions::new()
                .write(true)
                .custom_flags(O_NONBLOCK)
                .open(format!("/dev/fd/{write_fd}"))
                .map_err(|source| JobserverError::InvalidDescriptor {
                    fd: write_fd,
                    source,
                })?;
            if !read
                .metadata()
                .map_err(JobserverError::Io)?
                .file_type()
                .is_fifo()
            {
                return Err(JobserverError::NotPipe(read_fd));
            }
            if !write
                .metadata()
                .map_err(JobserverError::Io)?
                .file_type()
                .is_fifo()
            {
                return Err(JobserverError::NotPipe(write_fd));
            }
            Ok(Some(Self {
                read,
                write: Arc::new(Mutex::new(write)),
                implicit_available: Arc::new(AtomicBool::new(true)),
            }))
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (read_fd, write_fd);
            Err(JobserverError::UnsupportedAuth(auth.to_string()))
        }
    }

    /// Acquires an immediately available job slot without blocking.
    pub fn try_acquire(&mut self) -> Result<Option<JobToken>, JobserverError> {
        if self
            .implicit_available
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Ok(Some(JobToken {
                release: TokenRelease::Implicit(Arc::clone(&self.implicit_available)),
            }));
        }

        #[cfg(target_os = "linux")]
        {
            let mut byte = [0];
            loop {
                match (&self.read).read(&mut byte) {
                    Ok(1) => {
                        return Ok(Some(JobToken {
                            release: TokenRelease::Pipe {
                                write: Arc::clone(&self.write),
                                byte: byte[0],
                            },
                        }));
                    }
                    Ok(0) => {
                        return Err(JobserverError::Io(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "jobserver pipe closed",
                        )));
                    }
                    Ok(_) => unreachable!("single-byte jobserver read returned too much data"),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(JobserverError::Io(error)),
                }
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            Ok(None)
        }
    }
}

/// An acquired jobserver slot. Dropping it returns the slot to its owner.
#[derive(Debug)]
pub struct JobToken {
    release: TokenRelease,
}

#[derive(Debug)]
enum TokenRelease {
    Implicit(Arc<AtomicBool>),
    #[cfg(target_os = "linux")]
    Pipe {
        write: Arc<Mutex<File>>,
        byte: u8,
    },
}

impl Drop for JobToken {
    fn drop(&mut self) {
        match &self.release {
            TokenRelease::Implicit(available) => available.store(true, Ordering::Release),
            #[cfg(target_os = "linux")]
            TokenRelease::Pipe { write, byte } => {
                if let Ok(mut write) = write.lock() {
                    let _ = write.write_all(&[*byte]);
                }
            }
        }
    }
}

fn jobserver_auth(makeflags: &str) -> Option<&str> {
    let mut auth = None;
    let mut legacy = None;
    for flag in makeflags.split_whitespace() {
        if let Some(value) = flag.strip_prefix("--jobserver-auth=") {
            auth = Some(value);
        } else if let Some(value) = flag.strip_prefix("--jobserver-fds=") {
            legacy = Some(value);
        }
    }
    auth.or(legacy)
}

fn parse_descriptors(auth: &str) -> Result<(i32, i32), JobserverError> {
    if auth.starts_with("fifo:") {
        return Err(JobserverError::UnsupportedAuth(auth.to_string()));
    }
    let Some((read, write)) = auth.split_once(',') else {
        return Err(JobserverError::InvalidAuth(auth.to_string()));
    };
    if write.contains(',') {
        return Err(JobserverError::InvalidAuth(auth.to_string()));
    }
    let read = read
        .parse::<i32>()
        .ok()
        .filter(|fd| *fd >= 0)
        .ok_or_else(|| JobserverError::InvalidAuth(auth.to_string()))?;
    let write = write
        .parse::<i32>()
        .ok()
        .filter(|fd| *fd >= 0)
        .ok_or_else(|| JobserverError::InvalidAuth(auth.to_string()))?;
    Ok((read, write))
}
