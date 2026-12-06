//! Bounded request/reply IPC used by ebuild runtime helpers.
//!
//! Portage uses FIFOs and pickled messages. Diverge only needs the observable
//! contract here: one bounded request at a time, a reply before exit handling,
//! and explicit propagation of transport, handler, and exit status.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

const REQUEST: u8 = 0;
const EXIT: u8 = 1;
const OK: u8 = 2;
const ERROR: u8 = 3;

/// Reads until EOF while retaining bytes returned before a legacy
/// `UnexpectedEof`, and rejects input larger than `limit`.
pub fn read_to_eof_bounded<R: Read>(reader: &mut R, limit: usize) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0; 8192];

    loop {
        let remaining = limit.saturating_sub(output.len());
        let read_len = remaining.saturating_add(1).min(buffer.len());
        match reader.read(&mut buffer[..read_len]) {
            Ok(0) => return Ok(output),
            Ok(read) => {
                output.extend_from_slice(&buffer[..read]);
                if output.len() > limit {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("input exceeds {limit}-byte limit"),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(output),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Client half of a bounded, sequential request/reply channel.
#[derive(Debug)]
pub struct EbuildIpcClient {
    stream: UnixStream,
    message_limit: usize,
}

/// Server half of a bounded, sequential request/reply channel.
#[derive(Debug)]
pub struct EbuildIpcDaemon {
    stream: UnixStream,
    message_limit: usize,
}

/// IPC transport, framing, or remote-handler failure.
#[derive(Debug)]
pub enum EbuildIpcError {
    Io(io::Error),
    Closed,
    MessageTooLarge { size: usize, limit: usize },
    Protocol(String),
    Remote(String),
}

impl fmt::Display for EbuildIpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "ebuild IPC I/O error: {error}"),
            Self::Closed => f.write_str("ebuild IPC channel closed without a reply"),
            Self::MessageTooLarge { size, limit } => {
                write!(f, "ebuild IPC message is {size} bytes; limit is {limit}")
            }
            Self::Protocol(message) => write!(f, "ebuild IPC protocol error: {message}"),
            Self::Remote(message) => write!(f, "ebuild IPC handler error: {message}"),
        }
    }
}

impl std::error::Error for EbuildIpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for EbuildIpcError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl EbuildIpcDaemon {
    /// Creates a channel with a hard per-message byte limit and I/O deadline.
    pub fn pair(message_limit: usize, timeout: Duration) -> io::Result<(EbuildIpcClient, Self)> {
        if message_limit < 5 || message_limit > u32::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ebuild IPC message limit must be between 5 and u32::MAX bytes",
            ));
        }
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ebuild IPC timeout must be non-zero",
            ));
        }

        let (client, daemon) = UnixStream::pair()?;
        for stream in [&client, &daemon] {
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(timeout))?;
        }
        Ok((
            EbuildIpcClient {
                stream: client,
                message_limit,
            },
            Self {
                stream: daemon,
                message_limit,
            },
        ))
    }

    /// Serves requests until the client sends `exit`, then acknowledges the
    /// request before returning its exit code.
    pub fn serve(
        mut self,
        mut handler: impl FnMut(&[u8]) -> Result<Vec<u8>, String>,
    ) -> Result<i32, EbuildIpcError> {
        loop {
            let frame =
                read_frame(&mut self.stream, self.message_limit)?.ok_or(EbuildIpcError::Closed)?;
            let Some((&kind, payload)) = frame.split_first() else {
                self.send_error("empty request")?;
                continue;
            };

            match kind {
                REQUEST => match handler(payload) {
                    Ok(reply) if reply.len().saturating_add(1) <= self.message_limit => {
                        write_frame(&mut self.stream, OK, &reply, self.message_limit)?;
                    }
                    Ok(reply) => self.send_error(&format!(
                        "reply is {} bytes; limit is {}",
                        reply.len().saturating_add(1),
                        self.message_limit
                    ))?,
                    Err(error) => self.send_error(&error)?,
                },
                EXIT if payload.len() == 4 => {
                    let code = i32::from_be_bytes(payload.try_into().expect("checked length"));
                    write_frame(
                        &mut self.stream,
                        EXIT,
                        &code.to_be_bytes(),
                        self.message_limit,
                    )?;
                    return Ok(code);
                }
                EXIT => self.send_error("exit request must contain one i32")?,
                _ => self.send_error("unknown request type")?,
            }
        }
    }

    fn send_error(&mut self, message: &str) -> Result<(), EbuildIpcError> {
        let available = self.message_limit - 1;
        let bytes = message.as_bytes();
        write_frame(
            &mut self.stream,
            ERROR,
            &bytes[..bytes.len().min(available)],
            self.message_limit,
        )
    }
}

impl EbuildIpcClient {
    /// Sends one request and waits for its reply.
    pub fn request(&mut self, request: &[u8]) -> Result<Vec<u8>, EbuildIpcError> {
        write_frame(&mut self.stream, REQUEST, request, self.message_limit)?;
        let frame =
            read_frame(&mut self.stream, self.message_limit)?.ok_or(EbuildIpcError::Closed)?;
        decode_reply(frame, OK)
    }

    /// Requests daemon exit and verifies its acknowledgement.
    pub fn exit(&mut self, code: i32) -> Result<(), EbuildIpcError> {
        write_frame(
            &mut self.stream,
            EXIT,
            &code.to_be_bytes(),
            self.message_limit,
        )?;
        let frame =
            read_frame(&mut self.stream, self.message_limit)?.ok_or(EbuildIpcError::Closed)?;
        let payload = decode_reply(frame, EXIT)?;
        if payload.as_slice() != code.to_be_bytes() {
            return Err(EbuildIpcError::Protocol(
                "exit acknowledgement did not match request".to_string(),
            ));
        }
        Ok(())
    }
}

fn decode_reply(frame: Vec<u8>, expected: u8) -> Result<Vec<u8>, EbuildIpcError> {
    let Some((&kind, payload)) = frame.split_first() else {
        return Err(EbuildIpcError::Protocol("empty reply".to_string()));
    };
    match kind {
        ERROR => Err(EbuildIpcError::Remote(
            String::from_utf8_lossy(payload).into_owned(),
        )),
        kind if kind == expected => Ok(payload.to_vec()),
        _ => Err(EbuildIpcError::Protocol(format!(
            "unexpected reply type {kind}"
        ))),
    }
}

fn write_frame(
    writer: &mut impl Write,
    kind: u8,
    payload: &[u8],
    limit: usize,
) -> Result<(), EbuildIpcError> {
    let size = payload.len().saturating_add(1);
    if size > limit || size > u32::MAX as usize {
        return Err(EbuildIpcError::MessageTooLarge { size, limit });
    }
    writer.write_all(&(size as u32).to_be_bytes())?;
    writer.write_all(&[kind])?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

fn read_frame(reader: &mut impl Read, limit: usize) -> Result<Option<Vec<u8>>, EbuildIpcError> {
    let mut header = [0; 4];
    let mut filled = 0;
    while filled < header.len() {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "partial ebuild IPC frame header",
                )
                .into());
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }

    let size = u32::from_be_bytes(header) as usize;
    if size > limit {
        return Err(EbuildIpcError::MessageTooLarge { size, limit });
    }
    let mut frame = vec![0; size];
    reader.read_exact(&mut frame)?;
    Ok(Some(frame))
}
