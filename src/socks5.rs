//! Root-confined SOCKS5 proxy used to provide network access through a Unix socket.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddrV4, TcpStream};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_ACTIVE_CONNECTIONS: usize = 128;
const RELAY_BUFFER_SIZE: usize = 16 * 1024;

static SOCKET_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A running no-authentication, IPv4 `CONNECT` SOCKS5 proxy.
///
/// The listener is bound below `<root>/portage`, and all listener and client
/// threads are joined by [`shutdown`](Self::shutdown) and [`Drop`].
pub struct Socks5ProxyManager {
    socket_path: PathBuf,
    socket_identity: SocketIdentity,
    shutdown: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    listener_thread: Option<JoinHandle<io::Result<()>>>,
}

impl Socks5ProxyManager {
    /// Starts a proxy below `root` and waits until its accept loop is ready.
    pub fn start(root: impl AsRef<Path>) -> io::Result<Self> {
        let socket_dir = prepare_socket_directory(root.as_ref())?;
        let (listener, socket_path, socket_identity) = bind_unique_socket(&socket_dir)?;
        if let Err(error) = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)) {
            drop(listener);
            remove_owned_socket(&socket_path, socket_identity);
            return Err(error);
        }

        let shutdown = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_running = Arc::clone(&running);
        let thread_path = socket_path.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);

        let listener_thread = match thread::Builder::new()
            .name("diverge-socks5-listener".into())
            .spawn(move || {
                let _socket_cleanup = SocketCleanup {
                    path: thread_path,
                    identity: socket_identity,
                };
                thread_running.store(true, Ordering::Release);
                let _running_cleanup = RunningCleanup(Arc::clone(&thread_running));
                let _ = ready_tx.send(());
                run_listener(listener, &thread_shutdown)
            }) {
            Ok(thread) => thread,
            Err(error) => {
                remove_owned_socket(&socket_path, socket_identity);
                return Err(error);
            }
        };

        if ready_rx.recv_timeout(STARTUP_TIMEOUT).is_err() {
            shutdown.store(true, Ordering::Release);
            let _ = UnixStream::connect(&socket_path);
            let _ = listener_thread.join();
            remove_owned_socket(&socket_path, socket_identity);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "SOCKS5 listener did not become ready",
            ));
        }

        Ok(Self {
            socket_path,
            socket_identity,
            shutdown,
            running,
            listener_thread: Some(listener_thread),
        })
    }

    /// Returns the Unix-domain socket path clients should connect to.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns whether the accept loop is still running.
    pub fn is_running(&self) -> bool {
        self.listener_thread.is_some() && self.running.load(Ordering::Acquire)
    }

    /// Waits until the Unix socket accepts a connection or `timeout` expires.
    pub fn wait_ready(&self, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "timeout is too large"))?;
        loop {
            if !self.is_running() {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "SOCKS5 listener is not running",
                ));
            }
            match UnixStream::connect(&self.socket_path) {
                Ok(stream) => {
                    drop(stream);
                    return Ok(());
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "SOCKS5 listener did not become ready",
                ));
            }
            thread::sleep(IO_POLL_INTERVAL);
        }
    }

    /// Stops accepting connections, interrupts active clients, and joins all workers.
    pub fn shutdown(&mut self) -> io::Result<()> {
        let Some(listener_thread) = self.listener_thread.take() else {
            remove_owned_socket(&self.socket_path, self.socket_identity);
            return Ok(());
        };

        self.shutdown.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.socket_path);
        let result = listener_thread
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("SOCKS5 listener thread panicked")));
        self.running.store(false, Ordering::Release);
        remove_owned_socket(&self.socket_path, self.socket_identity);
        result
    }
}

impl Drop for Socks5ProxyManager {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[derive(Clone, Copy)]
struct SocketIdentity {
    device: u64,
    inode: u64,
}

struct SocketCleanup {
    path: PathBuf,
    identity: SocketIdentity,
}

struct RunningCleanup(Arc<AtomicBool>);

impl Drop for RunningCleanup {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        remove_owned_socket(&self.path, self.identity);
    }
}

fn prepare_socket_directory(root: &Path) -> io::Result<PathBuf> {
    let root = fs::canonicalize(root)?;
    if !fs::metadata(&root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("SOCKS5 root is not a directory: {}", root.display()),
        ));
    }

    let socket_dir = root.join("portage");
    match fs::symlink_metadata(&socket_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "SOCKS5 socket directory is not a real directory: {}",
                    socket_dir.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(&socket_dir)?;
        }
        Err(error) => return Err(error),
    }
    fs::set_permissions(&socket_dir, fs::Permissions::from_mode(0o700))?;

    let canonical_dir = fs::canonicalize(&socket_dir)?;
    if !canonical_dir.starts_with(&root) || !canonical_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SOCKS5 socket directory escapes the supplied root",
        ));
    }
    Ok(canonical_dir)
}

fn bind_unique_socket(socket_dir: &Path) -> io::Result<(UnixListener, PathBuf, SocketIdentity)> {
    for _ in 0..128 {
        let sequence = SOCKET_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = socket_dir.join(format!(
            ".diverge.{}.{}.net.sock",
            std::process::id(),
            sequence
        ));
        match UnixListener::bind(&path) {
            Ok(listener) => {
                let metadata = fs::symlink_metadata(&path)?;
                if !metadata.file_type().is_socket() {
                    return Err(io::Error::other(
                        "Unix listener path is not a socket after bind",
                    ));
                }
                return Ok((
                    listener,
                    path,
                    SocketIdentity {
                        device: metadata.dev(),
                        inode: metadata.ino(),
                    },
                ));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::AddrInUse
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "could not allocate a unique SOCKS5 socket",
    ))
}

fn remove_owned_socket(path: &Path, identity: SocketIdentity) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_socket()
        && metadata.dev() == identity.device
        && metadata.ino() == identity.inode
    {
        let _ = fs::remove_file(path);
    }
}

fn run_listener(listener: UnixListener, shutdown: &Arc<AtomicBool>) -> io::Result<()> {
    let mut workers = Vec::<JoinHandle<()>>::new();
    let mut failure = None;

    while !shutdown.load(Ordering::Acquire) {
        reap_finished_workers(&mut workers, &mut failure);
        if failure.is_some() {
            shutdown.store(true, Ordering::Release);
            break;
        }

        match listener.accept() {
            Ok((client, _)) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                reap_finished_workers(&mut workers, &mut failure);
                if failure.is_some() {
                    shutdown.store(true, Ordering::Release);
                    break;
                }
                if workers.len() >= MAX_ACTIVE_CONNECTIONS {
                    drop(client);
                    continue;
                }
                let worker_shutdown = Arc::clone(shutdown);
                match thread::Builder::new()
                    .name("diverge-socks5-client".into())
                    .spawn(move || handle_client(client, &worker_shutdown))
                {
                    Ok(worker) => workers.push(worker),
                    Err(error) => {
                        failure = Some(error);
                        shutdown.store(true, Ordering::Release);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                failure = Some(error);
                shutdown.store(true, Ordering::Release);
            }
        }
    }

    drop(listener);
    for worker in workers {
        if worker.join().is_err() && failure.is_none() {
            failure = Some(io::Error::other("SOCKS5 client worker panicked"));
        }
    }
    failure.map_or(Ok(()), Err)
}

fn reap_finished_workers(workers: &mut Vec<JoinHandle<()>>, failure: &mut Option<io::Error>) {
    let mut index = 0;
    while index < workers.len() {
        if workers[index].is_finished() {
            if workers.swap_remove(index).join().is_err() && failure.is_none() {
                *failure = Some(io::Error::other("SOCKS5 client worker panicked"));
            }
        } else {
            index += 1;
        }
    }
}

fn handle_client(mut client: UnixStream, shutdown: &AtomicBool) {
    let deadline = match Instant::now().checked_add(HANDSHAKE_TIMEOUT) {
        Some(deadline) => deadline,
        None => return,
    };

    let mut greeting = [0_u8; 2];
    if read_exact_until(&mut client, &mut greeting, deadline, shutdown).is_err() || greeting[0] != 5
    {
        return;
    }

    let mut methods = [0_u8; u8::MAX as usize];
    let method_count = greeting[1] as usize;
    if read_exact_until(
        &mut client,
        &mut methods[..method_count],
        deadline,
        shutdown,
    )
    .is_err()
    {
        return;
    }
    let method = if methods[..method_count].contains(&0) {
        0
    } else {
        0xff
    };
    if write_all_until(&mut client, &[5, method], deadline, shutdown).is_err() || method == 0xff {
        return;
    }

    let mut request = [0_u8; 4];
    if read_exact_until(&mut client, &mut request, deadline, shutdown).is_err() {
        return;
    }
    let [version, command, reserved, address_type] = request;
    if version != 5 || reserved != 0 {
        return;
    }
    if command != 1 {
        let _ = write_reply(&mut client, 7, Ipv4Addr::UNSPECIFIED, 0, shutdown);
        return;
    }
    if address_type != 1 {
        let _ = write_reply(&mut client, 8, Ipv4Addr::UNSPECIFIED, 0, shutdown);
        return;
    }

    let mut destination = [0_u8; 6];
    if read_exact_until(&mut client, &mut destination, deadline, shutdown).is_err() {
        return;
    }
    let address = SocketAddrV4::new(
        Ipv4Addr::new(
            destination[0],
            destination[1],
            destination[2],
            destination[3],
        ),
        u16::from_be_bytes([destination[4], destination[5]]),
    );

    if shutdown.load(Ordering::Acquire) {
        return;
    }
    let mut remote = match TcpStream::connect_timeout(&address.into(), CONNECT_TIMEOUT) {
        Ok(remote) => remote,
        Err(error) => {
            let _ = write_reply(
                &mut client,
                connect_error_status(&error),
                Ipv4Addr::UNSPECIFIED,
                0,
                shutdown,
            );
            return;
        }
    };
    let _ = remote.set_nodelay(true);

    let (bound_address, bound_port) = match remote.local_addr() {
        Ok(address) => match address.ip() {
            IpAddr::V4(ip) => (ip, address.port()),
            IpAddr::V6(_) => {
                let _ = write_reply(&mut client, 1, Ipv4Addr::UNSPECIFIED, 0, shutdown);
                return;
            }
        },
        Err(_) => {
            let _ = write_reply(&mut client, 1, Ipv4Addr::UNSPECIFIED, 0, shutdown);
            return;
        }
    };
    if write_reply(&mut client, 0, bound_address, bound_port, shutdown).is_err() {
        return;
    }

    if client.set_read_timeout(None).is_err()
        || client.set_write_timeout(None).is_err()
        || client.set_nonblocking(true).is_err()
        || remote.set_read_timeout(None).is_err()
        || remote.set_write_timeout(None).is_err()
        || remote.set_nonblocking(true).is_err()
    {
        return;
    }
    let _ = relay_bidirectional(&mut client, &mut remote, shutdown);
}

fn connect_error_status(error: &io::Error) -> u8 {
    match error.kind() {
        io::ErrorKind::PermissionDenied => 2,
        io::ErrorKind::NetworkUnreachable => 3,
        io::ErrorKind::HostUnreachable => 4,
        io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut => 5,
        _ => 1,
    }
}

fn write_reply(
    client: &mut UnixStream,
    status: u8,
    address: Ipv4Addr,
    port: u16,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    let deadline = Instant::now()
        .checked_add(HANDSHAKE_TIMEOUT)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "timeout is too large"))?;
    let octets = address.octets();
    let port = port.to_be_bytes();
    write_all_until(
        client,
        &[
            5, status, 0, 1, octets[0], octets[1], octets[2], octets[3], port[0], port[1],
        ],
        deadline,
        shutdown,
    )
}

fn read_exact_until(
    stream: &mut UnixStream,
    mut buffer: &mut [u8],
    deadline: Instant,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    while !buffer.is_empty() {
        set_read_slice(stream, deadline, shutdown)?;
        match stream.read(buffer) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(read) => buffer = &mut buffer[read..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn write_all_until(
    stream: &mut UnixStream,
    mut buffer: &[u8],
    deadline: Instant,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    while !buffer.is_empty() {
        set_write_slice(stream, deadline, shutdown)?;
        match stream.write(buffer) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(written) => buffer = &buffer[written..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn set_read_slice(stream: &UnixStream, deadline: Instant, shutdown: &AtomicBool) -> io::Result<()> {
    let timeout = remaining_slice(deadline, shutdown)?;
    stream.set_read_timeout(Some(timeout))
}

fn set_write_slice(
    stream: &UnixStream,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    let timeout = remaining_slice(deadline, shutdown)?;
    stream.set_write_timeout(Some(timeout))
}

fn remaining_slice(deadline: Instant, shutdown: &AtomicBool) -> io::Result<Duration> {
    if shutdown.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "SOCKS5 proxy is shutting down",
        ));
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "SOCKS5 handshake timed out",
        ));
    }
    Ok(remaining.min(IO_POLL_INTERVAL))
}

struct RelayBuffer {
    bytes: [u8; RELAY_BUFFER_SIZE],
    start: usize,
    end: usize,
}

impl RelayBuffer {
    fn new() -> Self {
        Self {
            bytes: [0; RELAY_BUFFER_SIZE],
            start: 0,
            end: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

fn relay_bidirectional(
    client: &mut UnixStream,
    remote: &mut TcpStream,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    let mut client_to_remote = RelayBuffer::new();
    let mut remote_to_client = RelayBuffer::new();
    let mut client_eof = false;
    let mut remote_eof = false;
    let mut remote_write_closed = false;
    let mut client_write_closed = false;

    loop {
        if shutdown.load(Ordering::Acquire) {
            let _ = client.shutdown(Shutdown::Both);
            let _ = remote.shutdown(Shutdown::Both);
            return Ok(());
        }

        let mut progress = transfer_once(client, remote, &mut client_to_remote, &mut client_eof)?;
        progress |= transfer_once(remote, client, &mut remote_to_client, &mut remote_eof)?;

        if client_eof && client_to_remote.is_empty() && !remote_write_closed {
            let _ = remote.shutdown(Shutdown::Write);
            remote_write_closed = true;
            progress = true;
        }
        if remote_eof && remote_to_client.is_empty() && !client_write_closed {
            let _ = client.shutdown(Shutdown::Write);
            client_write_closed = true;
            progress = true;
        }
        if client_eof && remote_eof && client_to_remote.is_empty() && remote_to_client.is_empty() {
            return Ok(());
        }
        if !progress {
            thread::sleep(IO_POLL_INTERVAL);
        }
    }
}

fn transfer_once<R: Read, W: Write>(
    source: &mut R,
    destination: &mut W,
    pending: &mut RelayBuffer,
    source_eof: &mut bool,
) -> io::Result<bool> {
    if !pending.is_empty() {
        match destination.write(&pending.bytes[pending.start..pending.end]) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(written) => {
                pending.start += written;
                if pending.is_empty() {
                    pending.start = 0;
                    pending.end = 0;
                }
                return Ok(true);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
    }
    if *source_eof {
        return Ok(false);
    }
    match source.read(&mut pending.bytes) {
        Ok(0) => {
            *source_eof = true;
            Ok(true)
        }
        Ok(read) => {
            pending.end = read;
            Ok(true)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}
