//! Behavioral port of `research/portage/lib/portage/tests/util/test_socks5.py`.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use diverge::socks5::Socks5ProxyManager;
use tempfile::TempDir;

const TEST_TIMEOUT: Duration = Duration::from_secs(2);

struct HttpOrigin {
    address: SocketAddrV4,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HttpOrigin {
    fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind HTTP origin");
        listener
            .set_nonblocking(true)
            .expect("make HTTP origin nonblocking");
        let address = match listener.local_addr().expect("HTTP origin address") {
            std::net::SocketAddr::V4(address) => address,
            std::net::SocketAddr::V6(_) => panic!("origin unexpectedly bound IPv6"),
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread = thread::spawn(move || {
            while !thread_shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => serve_http_request(&mut stream),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("HTTP origin accept failed: {error}"),
                }
            }
        });
        Self {
            address,
            shutdown,
            thread: Some(thread),
        }
    }
}

impl Drop for HttpOrigin {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        self.thread
            .take()
            .expect("origin thread exists")
            .join()
            .expect("origin thread exits cleanly");
    }
}

fn serve_http_request(stream: &mut TcpStream) {
    stream
        .set_read_timeout(Some(TEST_TIMEOUT))
        .expect("set origin timeout");
    let mut request = Vec::new();
    let mut byte = [0_u8; 1];
    while request.len() < 8192 && !request.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => return,
            Ok(_) => request.push(byte[0]),
            Err(error) => panic!("HTTP origin read failed: {error}"),
        }
    }
    let request = String::from_utf8(request).expect("ASCII HTTP request");
    let path = request
        .split_whitespace()
        .nth(1)
        .expect("request contains a path");
    let body = format!("proxied:{path}");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .expect("write HTTP response");
}

fn connect_to_proxy(path: &Path) -> UnixStream {
    let stream = UnixStream::connect(path).expect("connect to SOCKS5 socket");
    stream
        .set_read_timeout(Some(TEST_TIMEOUT))
        .expect("set client read timeout");
    stream
        .set_write_timeout(Some(TEST_TIMEOUT))
        .expect("set client write timeout");
    stream
}

fn negotiate_no_auth(stream: &mut UnixStream) {
    stream.write_all(&[5, 1, 0]).expect("write greeting");
    let mut reply = [0_u8; 2];
    stream.read_exact(&mut reply).expect("read method reply");
    assert_eq!(reply, [5, 0]);
}

fn request_connect(stream: &mut UnixStream, destination: SocketAddrV4) -> [u8; 10] {
    let mut request = vec![5, 1, 0, 1];
    request.extend(destination.ip().octets());
    request.extend(destination.port().to_be_bytes());
    stream.write_all(&request).expect("write CONNECT request");
    let mut reply = [0_u8; 10];
    stream.read_exact(&mut reply).expect("read CONNECT reply");
    reply
}

fn http_get(proxy: &Path, origin: SocketAddrV4, path: &str) -> Vec<u8> {
    let mut stream = connect_to_proxy(proxy);
    negotiate_no_auth(&mut stream);
    let reply = request_connect(&mut stream, origin);
    assert_eq!(&reply[..4], &[5, 0, 0, 1]);
    assert_ne!(u16::from_be_bytes([reply[8], reply[9]]), 0);
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n\r\n",
        origin.ip(),
        origin.port()
    )
    .expect("write proxied HTTP request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .expect("read proxied HTTP response");
    response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| response[index + 4..].to_vec())
        .expect("HTTP response contains header terminator")
}

fn assert_eof(stream: &mut UnixStream) {
    let mut byte = [0_u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
            ) => {}
        result => panic!("expected closed SOCKS5 connection, got {result:?}"),
    }
}

#[test]
fn repeated_ipv4_connect_requests_reach_a_real_http_origin() {
    let root = TempDir::new().expect("temp root");
    let origin = HttpOrigin::start();
    let mut proxy = Socks5ProxyManager::start(root.path()).expect("start proxy");
    proxy.wait_ready(TEST_TIMEOUT).expect("proxy reports ready");

    for path in ["/index.html", "/second"] {
        assert_eq!(
            http_get(proxy.socket_path(), origin.address, path),
            format!("proxied:{path}").into_bytes()
        );
    }

    proxy.shutdown().expect("clean shutdown");
    assert!(!proxy.is_running());
    assert!(!proxy.socket_path().exists());
}

#[test]
fn malformed_and_unsupported_protocol_messages_fail_closed() {
    let root = TempDir::new().expect("temp root");
    let proxy = Socks5ProxyManager::start(root.path()).expect("start proxy");

    let mut wrong_version = connect_to_proxy(proxy.socket_path());
    wrong_version
        .write_all(&[4, 1, 0])
        .expect("write invalid greeting");
    assert_eof(&mut wrong_version);

    let mut no_supported_auth = connect_to_proxy(proxy.socket_path());
    no_supported_auth
        .write_all(&[5, 2, 1, 2])
        .expect("write unsupported methods");
    let mut method_reply = [0_u8; 2];
    no_supported_auth
        .read_exact(&mut method_reply)
        .expect("read method rejection");
    assert_eq!(method_reply, [5, 0xff]);
    assert_eof(&mut no_supported_auth);

    let mut bad_reserved = connect_to_proxy(proxy.socket_path());
    negotiate_no_auth(&mut bad_reserved);
    bad_reserved
        .write_all(&[5, 1, 1, 1])
        .expect("write malformed request");
    assert_eof(&mut bad_reserved);

    for (header, expected_status) in [([5, 2, 0, 1], 7), ([5, 1, 0, 3], 8), ([5, 1, 0, 4], 8)] {
        let mut stream = connect_to_proxy(proxy.socket_path());
        negotiate_no_auth(&mut stream);
        stream.write_all(&header).expect("write rejected request");
        let mut reply = [0_u8; 10];
        stream.read_exact(&mut reply).expect("read rejection");
        assert_eq!(reply, [5, expected_status, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eof(&mut stream);
    }
}

#[test]
fn connection_failure_uses_the_socks5_refused_reply() {
    let unused = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("reserve local port");
    let address = match unused.local_addr().expect("reserved address") {
        std::net::SocketAddr::V4(address) => address,
        std::net::SocketAddr::V6(_) => panic!("reserved address unexpectedly IPv6"),
    };
    drop(unused);

    let root = TempDir::new().expect("temp root");
    let proxy = Socks5ProxyManager::start(root.path()).expect("start proxy");
    let mut stream = connect_to_proxy(proxy.socket_path());
    negotiate_no_auth(&mut stream);
    assert_eq!(
        request_connect(&mut stream, address),
        [5, 5, 0, 1, 0, 0, 0, 0, 0, 0]
    );
    assert_eof(&mut stream);
}

#[test]
fn bidirectional_forwarding_crosses_multiple_relay_buffers() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind echo origin");
    let address = match listener.local_addr().expect("echo origin address") {
        std::net::SocketAddr::V4(address) => address,
        std::net::SocketAddr::V6(_) => panic!("echo origin unexpectedly IPv6"),
    };
    let origin = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept echo connection");
        let mut buffer = [0_u8; 8192];
        loop {
            let read = stream.read(&mut buffer).expect("read echo payload");
            if read == 0 {
                break;
            }
            stream.write_all(&buffer[..read]).expect("echo payload");
        }
    });

    let root = TempDir::new().expect("temp root");
    let proxy = Socks5ProxyManager::start(root.path()).expect("start proxy");
    let mut stream = connect_to_proxy(proxy.socket_path());
    negotiate_no_auth(&mut stream);
    assert_eq!(&request_connect(&mut stream, address)[..4], &[5, 0, 0, 1]);

    let payload: Vec<u8> = (0..128 * 1024).map(|index| (index % 251) as u8).collect();
    let expected = payload.clone();
    let mut writer = stream.try_clone().expect("clone SOCKS5 client");
    let sender = thread::spawn(move || {
        writer.write_all(&payload).expect("write large payload");
        writer
            .shutdown(Shutdown::Write)
            .expect("finish large payload");
    });
    let mut echoed = Vec::new();
    stream
        .read_to_end(&mut echoed)
        .expect("read echoed payload");
    sender.join().expect("payload sender exits");
    origin.join().expect("echo origin exits");
    assert_eq!(echoed, expected);
}

#[test]
fn incomplete_handshake_expires_within_the_protocol_deadline() {
    let root = TempDir::new().expect("temp root");
    let proxy = Socks5ProxyManager::start(root.path()).expect("start proxy");
    let mut stream = connect_to_proxy(proxy.socket_path());
    stream.write_all(&[5]).expect("write partial greeting");

    let started = Instant::now();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("extend timeout beyond server deadline");
    assert_eof(&mut stream);
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(1));
    assert!(elapsed < Duration::from_secs(3));
}

#[test]
fn shutdown_and_drop_interrupt_workers_and_remove_the_socket() {
    let root = TempDir::new().expect("temp root");
    let mut proxy = Socks5ProxyManager::start(root.path()).expect("start proxy");
    let socket_path = proxy.socket_path().to_path_buf();
    let mut incomplete = connect_to_proxy(&socket_path);
    incomplete.write_all(&[5]).expect("start partial greeting");

    let started = Instant::now();
    proxy.shutdown().expect("shutdown with active worker");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eof(&mut incomplete);
    assert!(!socket_path.exists());
    proxy.shutdown().expect("shutdown is idempotent");

    let dropped_socket: PathBuf;
    let mut dropped_client;
    {
        let dropped_proxy = Socks5ProxyManager::start(root.path()).expect("restart proxy");
        dropped_socket = dropped_proxy.socket_path().to_path_buf();
        dropped_client = connect_to_proxy(&dropped_socket);
        dropped_client
            .write_all(&[5])
            .expect("start second partial greeting");
    }
    assert_eof(&mut dropped_client);
    assert!(!dropped_socket.exists());
}

#[test]
fn manager_owned_by_another_thread_drops_all_runtime_state() {
    let root = TempDir::new().expect("temp root");
    let root_path = root.path().to_path_buf();
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = mpsc::sync_channel(1);
    let owner = thread::spawn(move || {
        let proxy = Socks5ProxyManager::start(root_path).expect("start threaded proxy");
        ready_tx
            .send(proxy.socket_path().to_path_buf())
            .expect("publish socket path");
        stop_rx.recv().expect("receive owner shutdown");
        drop(proxy);
    });

    let socket_path = ready_rx.recv().expect("threaded proxy is ready");
    let client = connect_to_proxy(&socket_path);
    stop_tx.send(()).expect("stop threaded owner");
    owner.join().expect("threaded owner exits");
    drop(client);
    assert!(!socket_path.exists());
}

#[test]
fn socket_directory_cannot_escape_the_supplied_root() {
    let root = TempDir::new().expect("temp root");
    let outside = TempDir::new().expect("outside directory");
    symlink(outside.path(), root.path().join("portage")).expect("create escaping symlink");

    let error = match Socks5ProxyManager::start(root.path()) {
        Ok(_) => panic!("escaping socket directory should be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(
        fs::read_dir(outside.path())
            .expect("read outside")
            .next()
            .is_none()
    );
}
