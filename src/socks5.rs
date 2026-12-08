//! Root-confined SOCKS5 proxy used to provide network access through a Unix socket.

use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::{fs, io};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::task::{JoinHandle, JoinSet};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_ACTIVE_CONNECTIONS: usize = 128;

static SOCKET_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A running no-authentication, IPv4 `CONNECT` SOCKS5 proxy.
///
/// The listener is bound below `<root>/portage` and served by a task on the
/// runtime ([`crate::runtime::handle`]), one task per client. [`shutdown`]
/// (Self::shutdown) and [`Drop`] cancel the listener, which drops every client
/// connection, and wait until the socket is removed.
pub struct Socks5ProxyManager {
    socket_path: PathBuf,
    socket_identity: SocketIdentity,
    running: Arc<AtomicBool>,
    listener_task: Option<JoinHandle<io::Result<()>>>,
}

impl Socks5ProxyManager {
    /// Starts a proxy below `root`; it accepts connections on return.
    pub fn start(root: impl AsRef<Path>) -> io::Result<Self> {
        let socket_dir = prepare_socket_directory(root.as_ref())?;
        let (listener, socket_path, socket_identity) = bind_unique_socket(&socket_dir)?;
        let cleanup = SocketCleanup {
            path: socket_path.clone(),
            identity: socket_identity,
        };
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let runtime = crate::runtime::handle();
        let listener = {
            let _runtime = runtime.enter();
            UnixListener::from_std(listener)?
        };

        let running = Arc::new(AtomicBool::new(true));
        let task_running = RunningCleanup(Arc::clone(&running));
        let listener_task = runtime.spawn(async move {
            let _socket_cleanup = cleanup;
            let _running_cleanup = task_running;
            run_listener(listener).await
        });

        Ok(Self {
            socket_path,
            socket_identity,
            running,
            listener_task: Some(listener_task),
        })
    }

    /// Returns the Unix-domain socket path clients should connect to.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns whether the accept loop is still running.
    pub fn is_running(&self) -> bool {
        self.listener_task.is_some() && self.running.load(Ordering::Acquire)
    }

    /// Waits until the Unix socket accepts a connection or `timeout` expires.
    pub fn wait_ready(&self, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "timeout is too large"))?;
        crate::runtime::block_on(async {
            loop {
                if !self.is_running() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "SOCKS5 listener is not running",
                    ));
                }
                match std::os::unix::net::UnixStream::connect(&self.socket_path) {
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
                tokio::time::sleep(READY_POLL_INTERVAL).await;
            }
        })
    }

    /// Stops accepting connections, drops active clients, and waits for the
    /// listener task. Returns the listener's failure if it stopped on one.
    pub fn shutdown(&mut self) -> io::Result<()> {
        let Some(listener_task) = self.listener_task.take() else {
            remove_owned_socket(&self.socket_path, self.socket_identity);
            return Ok(());
        };

        listener_task.abort();
        let result = match crate::runtime::block_on(listener_task) {
            Ok(result) => result,
            Err(error) if error.is_cancelled() => Ok(()),
            Err(_) => Err(io::Error::other("SOCKS5 listener task panicked")),
        };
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

fn bind_unique_socket(
    socket_dir: &Path,
) -> io::Result<(std::os::unix::net::UnixListener, PathBuf, SocketIdentity)> {
    for _ in 0..128 {
        let sequence = SOCKET_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = socket_dir.join(format!(
            ".diverge.{}.{}.net.sock",
            std::process::id(),
            sequence
        ));
        match std::os::unix::net::UnixListener::bind(&path) {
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

async fn run_listener(listener: UnixListener) -> io::Result<()> {
    let mut clients = JoinSet::new();
    loop {
        let (client, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        while let Some(finished) = clients.try_join_next() {
            if finished.is_err() {
                return Err(io::Error::other("SOCKS5 client worker panicked"));
            }
        }
        if clients.len() >= MAX_ACTIVE_CONNECTIONS {
            drop(client);
            continue;
        }
        clients.spawn(handle_client(client));
    }
}

async fn handle_client(mut client: UnixStream) {
    let Ok(Some(address)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, negotiate(&mut client)).await
    else {
        return;
    };

    let mut remote = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await
    {
        Ok(Ok(remote)) => remote,
        Ok(Err(error)) => {
            let _ = write_reply(
                &mut client,
                connect_error_status(&error),
                Ipv4Addr::UNSPECIFIED,
                0,
            )
            .await;
            return;
        }
        Err(_elapsed) => {
            let error = io::Error::from(io::ErrorKind::TimedOut);
            let _ = write_reply(
                &mut client,
                connect_error_status(&error),
                Ipv4Addr::UNSPECIFIED,
                0,
            )
            .await;
            return;
        }
    };
    let _ = remote.set_nodelay(true);

    let (bound_address, bound_port) = match remote.local_addr() {
        Ok(address) => match address.ip() {
            IpAddr::V4(ip) => (ip, address.port()),
            IpAddr::V6(_) => {
                let _ = write_reply(&mut client, 1, Ipv4Addr::UNSPECIFIED, 0).await;
                return;
            }
        },
        Err(_) => {
            let _ = write_reply(&mut client, 1, Ipv4Addr::UNSPECIFIED, 0).await;
            return;
        }
    };
    if write_reply(&mut client, 0, bound_address, bound_port)
        .await
        .is_err()
    {
        return;
    }
    // Each direction's EOF shuts down the other side's write half.
    let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
}

/// Reads the greeting and the CONNECT request (answering the method choice
/// and refusing unsupported requests); `None` means the connection is done.
async fn negotiate(client: &mut UnixStream) -> Option<SocketAddrV4> {
    let mut greeting = [0_u8; 2];
    if client.read_exact(&mut greeting).await.is_err() || greeting[0] != 5 {
        return None;
    }

    let mut methods = [0_u8; u8::MAX as usize];
    let method_count = greeting[1] as usize;
    client.read_exact(&mut methods[..method_count]).await.ok()?;
    let method = if methods[..method_count].contains(&0) {
        0
    } else {
        0xff
    };
    if client.write_all(&[5, method]).await.is_err() || method == 0xff {
        return None;
    }

    let mut request = [0_u8; 4];
    client.read_exact(&mut request).await.ok()?;
    let [version, command, reserved, address_type] = request;
    if version != 5 || reserved != 0 {
        return None;
    }
    if command != 1 {
        let _ = write_reply(client, 7, Ipv4Addr::UNSPECIFIED, 0).await;
        return None;
    }
    if address_type != 1 {
        let _ = write_reply(client, 8, Ipv4Addr::UNSPECIFIED, 0).await;
        return None;
    }

    let mut destination = [0_u8; 6];
    client.read_exact(&mut destination).await.ok()?;
    Some(SocketAddrV4::new(
        Ipv4Addr::new(
            destination[0],
            destination[1],
            destination[2],
            destination[3],
        ),
        u16::from_be_bytes([destination[4], destination[5]]),
    ))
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

async fn write_reply(
    client: &mut UnixStream,
    status: u8,
    address: Ipv4Addr,
    port: u16,
) -> io::Result<()> {
    let octets = address.octets();
    let port = port.to_be_bytes();
    let reply = [
        5, status, 0, 1, octets[0], octets[1], octets[2], octets[3], port[0], port[1],
    ];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, client.write_all(&reply))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SOCKS5 handshake timed out"))?
}
