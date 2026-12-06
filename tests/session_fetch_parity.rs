use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use diverge::manifest::{Manifest, ManifestError, checksum_str};

// Upstream behavior: research/portage/lib/portage/tests/ebuild/test_fetch.py
// and research/portage/lib/portage/package/ebuild/fetch.py.

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn fixture(
    root: &Path,
    src_uri: &str,
    restrict: &str,
    iuse: &str,
    use_value: &str,
    mirrors: &str,
    distfiles: &[(&str, &[u8])],
) {
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/fetcher/fetcher-1.ebuild"),
        format!(
            "EAPI=\"8\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"{iuse}\"\nSRC_URI=\"{src_uri}\"\nRESTRICT=\"{restrict}\"\n"
        ),
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/fetcher-1"),
        format!(
            "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nIUSE={iuse}\nSRC_URI={src_uri}\nRESTRICT={restrict}\n"
        ),
    );
    let manifest = distfiles
        .iter()
        .map(|(name, data)| {
            format!(
                "DIST {name} {} SHA512 {}",
                data.len(),
                checksum_str(data, "SHA512").unwrap()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    write(&repo.join("app-misc/fetcher/Manifest"), manifest);
    write(
        &root.join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        format!(
            "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\nACCEPT_RESTRICT=\"*\"\nUSE=\"{use_value}\"\nGENTOO_MIRRORS=\"{mirrors}\"\nDISTDIR=\"/var/cache/distfiles\"\n"
        ),
    );
}

fn fetch(root: &Path) -> String {
    let session = diverge::session::Session::load(root, root).unwrap();
    let request = diverge::parse(["--fetchonly", "app-misc/fetcher"]).unwrap();
    session.dispatch(&request)
}

fn fetch_with_path(root: &Path, path: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_diverge"))
        .args(["--fetchonly", "app-misc/fetcher"])
        .env("PORTAGE_CONFIGROOT", root)
        .env("ROOT", root)
        .env("PATH", path)
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn append_make_conf(root: &Path, content: &str) {
    let path = root.join("etc/portage/make.conf");
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(content.as_bytes()).unwrap();
}

#[cfg(unix)]
fn write_executable(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;

    write(path, content);
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

#[derive(Clone, Debug)]
struct Request {
    path: String,
    range: Option<String>,
}

struct HttpServer {
    address: SocketAddrV4,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl HttpServer {
    fn start(routes: HashMap<String, Vec<u8>>, delay: Duration) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = match listener.local_addr().unwrap() {
            std::net::SocketAddr::V4(address) => address,
            _ => unreachable!(),
        };
        let requests = Arc::new(Mutex::new(Vec::new()));
        let worker_requests = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            while !worker_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        serve(&mut stream, &routes, delay, &worker_requests);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            address,
            requests,
            stop,
            worker: Some(worker),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.address, path)
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

fn serve(
    stream: &mut TcpStream,
    routes: &HashMap<String, Vec<u8>>,
    delay: Duration,
    requests: &Mutex<Vec<Request>>,
) {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut input = Vec::new();
    let mut buffer = [0u8; 1024];
    while !input.windows(4).any(|window| window == b"\r\n\r\n") {
        let Ok(read) = stream.read(&mut buffer) else {
            return;
        };
        if read == 0 || input.len() > 64 * 1024 {
            return;
        }
        input.extend_from_slice(&buffer[..read]);
    }
    let headers = String::from_utf8_lossy(&input);
    let path = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let range = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("range")
            .then(|| value.trim().to_string())
    });
    requests.lock().unwrap().push(Request {
        path: path.clone(),
        range: range.clone(),
    });
    thread::sleep(delay);

    let Some(body) = routes.get(&path) else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let offset = range
        .as_deref()
        .and_then(|value| value.strip_prefix("bytes="))
        .and_then(|value| value.strip_suffix('-'))
        .and_then(|value| value.parse::<usize>().ok());
    if let Some(offset) = offset {
        if offset > body.len() {
            let _ = stream.write_all(
                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        let response = &body[offset..];
        let headers = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {offset}-{}/{}\r\nConnection: close\r\n\r\n",
            response.len(),
            body.len().saturating_sub(1),
            body.len()
        );
        let _ = stream.write_all(headers.as_bytes());
        let _ = stream.write_all(response);
    } else {
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(headers.as_bytes());
        let _ = stream.write_all(body);
    }
}

#[test]
fn use_conditionals_and_rename_arrows_select_distfiles() {
    let temp = tempfile::tempdir().unwrap();
    let upstream = temp.path().join("upstream");
    let renamed = b"renamed payload";
    let negated = b"negated payload";
    write(&upstream.join("source.tar"), renamed);
    write(&upstream.join("other.tar"), negated);
    let src_uri = format!(
        "feature? ( file://{} -> renamed.tar ) disabled? ( file:///missing -> disabled.tar ) !disabled? ( file://{} -> other.tar )",
        upstream.join("source.tar").display(),
        upstream.join("other.tar").display()
    );
    fixture(
        temp.path(),
        &src_uri,
        "",
        "feature disabled",
        "feature",
        "",
        &[("renamed.tar", renamed), ("other.tar", negated)],
    );

    let report = fetch(temp.path());

    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    assert_eq!(
        fs::read(temp.path().join("var/cache/distfiles/renamed.tar")).unwrap(),
        renamed
    );
    assert_eq!(
        fs::read(temp.path().join("var/cache/distfiles/other.tar")).unwrap(),
        negated
    );
    assert!(
        !temp
            .path()
            .join("var/cache/distfiles/disabled.tar")
            .exists()
    );
}

#[test]
fn package_use_stable_force_selects_conditional_distfile() {
    let temp = tempfile::tempdir().unwrap();
    let upstream = temp.path().join("upstream");
    let stable = b"stable policy payload";
    let fallback = b"fallback payload";
    write(&upstream.join("stable.tar"), stable);
    write(&upstream.join("fallback.tar"), fallback);
    let src_uri = format!(
        "policy? ( file://{} ) !policy? ( file://{} )",
        upstream.join("stable.tar").display(),
        upstream.join("fallback.tar").display()
    );
    fixture(
        temp.path(),
        &src_uri,
        "",
        "policy",
        "",
        "",
        &[("stable.tar", stable), ("fallback.tar", fallback)],
    );
    write(
        &temp
            .path()
            .join("etc/portage/make.profile/package.use.stable.force"),
        "app-misc/fetcher policy\n",
    );

    let report = fetch(temp.path());

    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    assert_eq!(
        fs::read(temp.path().join("var/cache/distfiles/stable.tar")).unwrap(),
        stable
    );
    assert!(
        !temp
            .path()
            .join("var/cache/distfiles/fallback.tar")
            .exists()
    );
}

#[test]
fn rename_arrows_require_eapi_two_or_newer() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.tar");
    write(&source, b"payload");
    fixture(
        temp.path(),
        &format!("file://{} -> renamed.tar", source.display()),
        "",
        "",
        "",
        "",
        &[("renamed.tar", b"payload")],
    );
    let repo = temp.path().join("var/db/repos/gentoo");
    for path in [
        repo.join("app-misc/fetcher/fetcher-1.ebuild"),
        repo.join("metadata/md5-cache/app-misc/fetcher-1"),
    ] {
        let metadata = fs::read_to_string(&path).unwrap();
        write(
            &path,
            metadata
                .replacen("EAPI=\"8\"", "EAPI=\"0\"", 1)
                .replacen("EAPI=8", "EAPI=0", 1),
        );
    }

    let report = fetch(temp.path());

    assert!(
        report.contains("arrows are not supported by EAPI 0"),
        "{report}"
    );
    assert!(!temp.path().join("var/cache/distfiles/renamed.tar").exists());
}

#[test]
fn mirrors_are_ordered_before_primary_and_bad_payloads_are_not_activated() {
    let good = b"correct payload".to_vec();
    let bad = b"corrupt payload".to_vec();
    assert_eq!(good.len(), bad.len());
    let server = HttpServer::start(
        HashMap::from([
            ("/mirror/pkg.tar".to_string(), bad),
            ("/upstream/source.tar".to_string(), good.clone()),
        ]),
        Duration::ZERO,
    );
    let temp = tempfile::tempdir().unwrap();
    fixture(
        temp.path(),
        &format!("{} -> pkg.tar", server.url("/upstream/source.tar")),
        "",
        "",
        "",
        &server.url("/mirror"),
        &[("pkg.tar", &good)],
    );

    let report = fetch(temp.path());

    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    assert_eq!(
        fs::read(temp.path().join("var/cache/distfiles/pkg.tar")).unwrap(),
        good
    );
    assert!(
        !temp
            .path()
            .join("var/cache/distfiles/pkg.tar.part")
            .exists()
    );
    let requests = server.requests();
    assert_eq!(requests[0].path, "/mirror/pkg.tar");
    assert_eq!(requests.last().unwrap().path, "/upstream/source.tar");
}

#[test]
fn named_mirrors_expand_after_gentoo_mirrors() {
    let payload = b"named mirror payload".to_vec();
    let corrupt = vec![b'x'; payload.len()];
    let server = HttpServer::start(
        HashMap::from([
            ("/gentoo/pkg.tar".to_string(), corrupt),
            ("/named/releases/source.tar".to_string(), payload.clone()),
        ]),
        Duration::ZERO,
    );
    let temp = tempfile::tempdir().unwrap();
    fixture(
        temp.path(),
        "mirror://project/releases/source.tar -> pkg.tar",
        "",
        "",
        "",
        &server.url("/gentoo"),
        &[("pkg.tar", &payload)],
    );
    write(
        &temp
            .path()
            .join("var/db/repos/gentoo/profiles/thirdpartymirrors"),
        format!("project {}\n", server.url("/named")),
    );

    let report = fetch(temp.path());

    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    let requests = server.requests();
    assert_eq!(requests[0].path, "/gentoo/pkg.tar");
    assert_eq!(requests[1].path, "/named/releases/source.tar");
    assert_eq!(
        fs::read(temp.path().join("var/cache/distfiles/pkg.tar")).unwrap(),
        payload
    );
}

#[test]
fn mirror_rotation_is_seeded_and_repeatable() {
    let payload = b"expected mirror payload".to_vec();
    let server = HttpServer::start(
        HashMap::from([
            ("/one/pkg.tar".to_string(), vec![b'1'; payload.len()]),
            ("/two/pkg.tar".to_string(), vec![b'2'; payload.len()]),
            ("/three/pkg.tar".to_string(), vec![b'3'; payload.len()]),
        ]),
        Duration::ZERO,
    );
    let run = |seed: u64| {
        let temp = tempfile::tempdir().unwrap();
        fixture(
            temp.path(),
            "pkg.tar",
            "",
            "",
            "",
            &format!(
                "{} {} {}",
                server.url("/one"),
                server.url("/two"),
                server.url("/three")
            ),
            &[("pkg.tar", &payload)],
        );
        append_make_conf(
            temp.path(),
            &format!("DIVERGE_FETCH_SEED=\"{seed}\"\nDIVERGE_FETCH_NOW=\"1000\"\n"),
        );
        let start = server.requests().len();

        let report = fetch(temp.path());

        assert!(report.contains("fetch failed"), "{report}");
        server.requests()[start..]
            .iter()
            .map(|request| request.path.clone())
            .collect::<Vec<_>>()
    };

    let first = run(1);
    let repeated = run(1);
    let different = run(2);

    assert_eq!(first, repeated);
    assert_ne!(first, different);
    assert_eq!(first.len(), 3);
}

#[test]
fn failed_mirrors_back_off_until_the_injected_clock_advances() {
    let payload = b"mirror backoff payload".to_vec();
    let server = HttpServer::start(
        HashMap::from([
            ("/bad/pkg.tar".to_string(), vec![b'x'; payload.len()]),
            ("/primary/source.tar".to_string(), payload.clone()),
        ]),
        Duration::ZERO,
    );
    let temp = tempfile::tempdir().unwrap();
    fixture(
        temp.path(),
        &format!("{} -> pkg.tar", server.url("/primary/source.tar")),
        "",
        "",
        "",
        &server.url("/bad"),
        &[("pkg.tar", &payload)],
    );
    append_make_conf(
        temp.path(),
        "DIVERGE_FETCH_SEED=\"7\"\nDIVERGE_FETCH_NOW=\"1000\"\n",
    );

    let first = fetch(temp.path());
    assert!(first.contains(">>> Fetched"), "{first}");
    fs::remove_file(temp.path().join("var/cache/distfiles/pkg.tar")).unwrap();
    let second = fetch(temp.path());
    assert!(second.contains(">>> Fetched"), "{second}");

    append_make_conf(temp.path(), "DIVERGE_FETCH_NOW=\"1031\"\n");
    fs::remove_file(temp.path().join("var/cache/distfiles/pkg.tar")).unwrap();
    let third = fetch(temp.path());
    assert!(third.contains(">>> Fetched"), "{third}");

    let paths = server
        .requests()
        .iter()
        .map(|request| request.path.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            "/bad/pkg.tar",
            "/primary/source.tar",
            "/primary/source.tar",
            "/bad/pkg.tar",
            "/primary/source.tar",
        ]
    );
    let cache = fs::read_to_string(
        temp.path()
            .join("var/cache/distfiles/.mirror-failures.json"),
    )
    .unwrap();
    assert!(cache.contains("\"count\":2"), "{cache}");
    assert!(!cache.contains("127.0.0.1"), "{cache}");
}

#[cfg(unix)]
#[test]
fn readonly_distdirs_reuse_safe_files_and_copy_untrusted_paths() {
    use std::os::unix::fs::PermissionsExt;

    let payload = b"read-only distfile";
    let temp = tempfile::tempdir().unwrap();
    fixture(
        temp.path(),
        "file:///missing/source.tar -> pkg.tar",
        "",
        "",
        "",
        "",
        &[("pkg.tar", payload)],
    );
    let readonly = temp.path().join("readonly");
    write(&readonly.join("pkg.tar"), payload);
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();
    append_make_conf(temp.path(), "PORTAGE_RO_DISTDIRS=\"/readonly\"\n");

    let report = fetch(temp.path());

    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    let distdir = temp.path().join("var/cache/distfiles");
    assert_eq!(fs::read(distdir.join("pkg.tar")).unwrap(), payload);
    assert!(
        fs::symlink_metadata(distdir.join("pkg.tar"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(distdir.join("pkg.tar")).unwrap(),
        readonly.join("pkg.tar")
    );

    fs::remove_dir_all(distdir.join(".locks")).unwrap();
    fs::set_permissions(&distdir, fs::Permissions::from_mode(0o555)).unwrap();
    let report = fetch(temp.path());
    fs::set_permissions(&distdir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    assert!(!distdir.join(".locks").exists());

    let fallback = tempfile::tempdir().unwrap();
    fixture(
        fallback.path(),
        "file:///missing/source.tar -> pkg.tar",
        "",
        "",
        "",
        "",
        &[("pkg.tar", payload)],
    );
    let untrusted = fallback.path().join("readonly");
    write(&untrusted.join("pkg.tar"), payload);
    fs::set_permissions(&untrusted, fs::Permissions::from_mode(0o777)).unwrap();
    append_make_conf(fallback.path(), "PORTAGE_RO_DISTDIRS=\"/readonly\"\n");

    let report = fetch(fallback.path());

    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    let copied = fallback.path().join("var/cache/distfiles/pkg.tar");
    assert!(
        !fs::symlink_metadata(&copied)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(copied).unwrap(), payload);
}

#[cfg(unix)]
#[test]
fn protocol_specific_fetch_commands_use_fixed_argv() {
    for (protocol, command_key, uri) in [
        (
            "ftp",
            "FETCHCOMMAND",
            "ftp://user:secret@example.invalid/source?token=hidden",
        ),
        (
            "sftp",
            "FETCHCOMMAND_SFTP",
            "sftp://user@example.invalid/source",
        ),
        (
            "rsync",
            "FETCHCOMMAND_RSYNC",
            "rsync://user@example.invalid/module/source",
        ),
    ] {
        let payload = vec![protocol.as_bytes()[0]; 4096];
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let marker = temp.path().join("ran");
        let helper = temp.path().join("fetch-helper");
        write(&source, &payload);
        write_executable(
            &helper,
            &format!(
                "#!/bin/sh\nset -eu\nprintf x > {}\ncp {} \"$2\"\n",
                marker.display(),
                source.display()
            ),
        );
        fixture(
            temp.path(),
            &format!("{uri} -> pkg.tar"),
            "",
            "",
            "",
            "",
            &[("pkg.tar", &payload)],
        );
        append_make_conf(
            temp.path(),
            &format!(
                "{command_key}=\"{} \\\\${{URI}} \\\\${{DISTDIR}}/\\\\${{FILE}}\"\n",
                helper.display()
            ),
        );

        let report = fetch(temp.path());

        assert!(
            report.contains(">>> Fetched app-misc/fetcher-1"),
            "{report}"
        );
        assert!(marker.exists());
        assert_eq!(
            fs::read(temp.path().join("var/cache/distfiles/pkg.tar")).unwrap(),
            payload
        );
    }
}

#[cfg(unix)]
#[test]
fn ssh_uses_noninteractive_sftp_scp_argv_and_rejects_unsafe_paths() {
    let payload = vec![b's'; 16 * 1024];
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("bin");
    let source = temp.path().join("source");
    let argv_log = temp.path().join("scp-argv");
    let shell_marker = temp.path().join("shell-ran");
    let shell_payload = temp.path().join("shell-payload");
    write(&source, &payload);
    write_executable(
        &bin.join("scp"),
        &format!(
            "#!/bin/sh\nset -eu\n: > {log}\nfor arg do printf '%s\\n' \"$arg\" >> {log}; done\nlast=\nfor last do :; done\n/bin/cp {source} \"$last\"\n",
            log = argv_log.display(),
            source = source.display(),
        ),
    );
    write_executable(
        &shell_payload,
        &format!("#!/bin/sh\nprintf x > {}\n", shell_marker.display()),
    );
    fixture(
        temp.path(),
        "ssh://builder@example.invalid:2222/releases/source.tar -> pkg.tar",
        "",
        "",
        "",
        "",
        &[("pkg.tar", &payload)],
    );
    append_make_conf(
        temp.path(),
        &format!(
            "FETCHCOMMAND_SSH=\"/bin/sh {} \\${{URI}} \\${{FILE}}\"\n",
            shell_payload.display()
        ),
    );

    let report = fetch_with_path(temp.path(), &bin);

    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    assert!(!shell_marker.exists());
    let argv = fs::read_to_string(&argv_log).unwrap();
    let args = argv.lines().collect::<Vec<_>>();
    assert!(args.contains(&"-B"));
    assert!(args.windows(2).any(|args| args == ["-F", "/dev/null"]));
    assert!(args.contains(&"-oBatchMode=yes"));
    assert!(args.contains(&"-oStrictHostKeyChecking=yes"));
    assert!(!args.contains(&"-O"));
    assert!(args.windows(2).any(|args| args == ["-P", "2222"]));
    assert!(
        args.windows(2)
            .any(|args| args == ["--", "builder@example.invalid:/releases/source.tar"])
    );
    assert!(args.last().unwrap().ends_with("pkg.tar.part"));
    assert_eq!(
        fs::read(temp.path().join("var/cache/distfiles/pkg.tar")).unwrap(),
        payload
    );

    let unsafe_root = tempfile::tempdir().unwrap();
    fixture(
        unsafe_root.path(),
        "ssh://builder@example.invalid/releases/../secret -> pkg.tar",
        "",
        "",
        "",
        "",
        &[("pkg.tar", b"secret")],
    );
    fs::remove_file(&argv_log).unwrap();

    let report = fetch_with_path(unsafe_root.path(), &bin);

    assert!(report.contains("unsafe source URI path"), "{report}");
    assert!(!argv_log.exists());

    let unsafe_host = tempfile::tempdir().unwrap();
    fixture(
        unsafe_host.path(),
        "ssh://builder@bad_host.invalid/releases/source.tar -> pkg.tar",
        "",
        "",
        "",
        "",
        &[("pkg.tar", b"secret")],
    );

    let report = fetch_with_path(unsafe_host.path(), &bin);

    assert!(report.contains("unsafe ssh host"), "{report}");
    assert!(!argv_log.exists());
}

#[cfg(unix)]
#[test]
fn sftp_shell_template_falls_back_to_fixed_curl_argv() {
    let payload = vec![b'f'; 16 * 1024];
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("bin");
    let source = temp.path().join("source");
    let argv_log = temp.path().join("curl-argv");
    let shell_marker = temp.path().join("shell-ran");
    let shell_payload = temp.path().join("shell-payload");
    write(&source, &payload);
    write_executable(
        &bin.join("curl"),
        &format!(
            "#!/bin/sh\nset -eu\n: > {log}\nfor arg do printf '%s\\n' \"$arg\" >> {log}; done\n/bin/cat {source}\n",
            log = argv_log.display(),
            source = source.display(),
        ),
    );
    write_executable(
        &shell_payload,
        &format!("#!/bin/sh\nprintf x > {}\n", shell_marker.display()),
    );
    fixture(
        temp.path(),
        "sftp://builder@example.invalid/releases/source.tar -> pkg.tar",
        "",
        "",
        "",
        "",
        &[("pkg.tar", &payload)],
    );
    append_make_conf(
        temp.path(),
        &format!(
            "FETCHCOMMAND_SFTP=\"/bin/sh {} \\${{URI}} \\${{FILE}}\"\n",
            shell_payload.display()
        ),
    );

    let report = fetch_with_path(temp.path(), &bin);

    assert!(report.contains(">>> Fetched"), "{report}");
    assert!(!shell_marker.exists());
    let argv = fs::read_to_string(argv_log).unwrap();
    let args = argv.lines().collect::<Vec<_>>();
    assert_eq!(args.first(), Some(&"--disable"));
    assert!(args.windows(2).any(|args| args == ["--proto", "=sftp"]));
    assert!(args.windows(2).any(|args| {
        args == [
            "--url",
            "sftp://builder@example.invalid/releases/source.tar",
        ]
    }));
}

#[cfg(unix)]
#[test]
fn resume_command_is_selected_for_an_existing_partial() {
    let payload = vec![b'r'; 4096];
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let fetch_marker = temp.path().join("fetch-ran");
    let resume_marker = temp.path().join("resume-ran");
    let fetch_helper = temp.path().join("fetch-helper");
    let resume_helper = temp.path().join("resume-helper");
    write(&source, &payload);
    write_executable(
        &fetch_helper,
        &format!(
            "#!/bin/sh\nprintf f > {}\ncp {} \"$2\"\n",
            fetch_marker.display(),
            source.display()
        ),
    );
    write_executable(
        &resume_helper,
        &format!(
            "#!/bin/sh\nprintf r > {}\ncp {} \"$2\"\n",
            resume_marker.display(),
            source.display()
        ),
    );
    fixture(
        temp.path(),
        "ftp://example.invalid/source -> pkg.tar",
        "",
        "",
        "",
        "",
        &[("pkg.tar", &payload)],
    );
    append_make_conf(
        temp.path(),
        &format!(
            "FETCHCOMMAND=\"{} \\\\${{URI}} \\\\${{DISTDIR}}/\\\\${{FILE}}\"\nRESUMECOMMAND=\"{} \\\\${{URI}} \\\\${{DISTDIR}}/\\\\${{FILE}}\"\n",
            fetch_helper.display(),
            resume_helper.display()
        ),
    );
    write(
        &temp.path().join("var/cache/distfiles/pkg.tar.part"),
        &payload[..32],
    );

    let report = fetch(temp.path());

    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    assert!(resume_marker.exists());
    assert!(!fetch_marker.exists());
}

#[cfg(unix)]
#[test]
fn configured_commands_reject_shells_and_bound_output_size() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("injected");
    fixture(
        temp.path(),
        "ftp://user:secret@example.invalid/source?token=hunter2 -> pkg.tar",
        "",
        "",
        "",
        "",
        &[("pkg.tar", b"small")],
    );
    append_make_conf(
        temp.path(),
        &format!(
            "FETCHCOMMAND_FTP=\"sh -c touch-{} runner \\\\${{URI}} \\\\${{FILE}}\"\n",
            marker.display()
        ),
    );
    let report = fetch(temp.path());
    assert!(!marker.exists());
    assert!(!report.contains("secret"), "{report}");
    assert!(!report.contains("hunter2"), "{report}");

    let bounded = tempfile::tempdir().unwrap();
    let oversized = bounded.path().join("oversized");
    let helper = bounded.path().join("fetch-helper");
    write(&oversized, vec![b'x'; 4096]);
    write_executable(
        &helper,
        &format!("#!/bin/sh\nset -eu\ncp {} \"$2\"\n", oversized.display()),
    );
    fixture(
        bounded.path(),
        "ftp://example.invalid/source -> pkg.tar",
        "",
        "",
        "",
        "",
        &[("pkg.tar", b"small")],
    );
    append_make_conf(
        bounded.path(),
        &format!(
            "FETCHCOMMAND_FTP=\"{} \\\\${{URI}} \\\\${{DISTDIR}}/\\\\${{FILE}}\"\n",
            helper.display()
        ),
    );
    let report = fetch(bounded.path());
    assert!(report.contains("all sources failed"), "{report}");
    assert!(!bounded.path().join("var/cache/distfiles/pkg.tar").exists());
}

#[test]
fn partial_download_resumes_with_http_range() {
    let payload = b"a resumable distfile".to_vec();
    let server = HttpServer::start(
        HashMap::from([("/source.tar".to_string(), payload.clone())]),
        Duration::ZERO,
    );
    let temp = tempfile::tempdir().unwrap();
    fixture(
        temp.path(),
        &format!("{} -> pkg.tar", server.url("/source.tar")),
        "",
        "",
        "",
        "",
        &[("pkg.tar", &payload)],
    );
    write(
        &temp.path().join("var/cache/distfiles/pkg.tar.part"),
        &payload[..5],
    );

    let report = fetch(temp.path());

    assert!(
        report.contains(">>> Fetched app-misc/fetcher-1"),
        "{report}"
    );
    assert_eq!(
        fs::read(temp.path().join("var/cache/distfiles/pkg.tar")).unwrap(),
        payload
    );
    assert_eq!(server.requests()[0].range.as_deref(), Some("bytes=5-"));
}

#[test]
fn mirror_and_fetch_restrictions_control_network_candidates() {
    let payload = b"restricted payload".to_vec();
    let server = HttpServer::start(
        HashMap::from([
            ("/mirror/pkg.tar".to_string(), payload.clone()),
            ("/primary/source.tar".to_string(), payload.clone()),
        ]),
        Duration::ZERO,
    );
    let mirror_restricted = tempfile::tempdir().unwrap();
    fixture(
        mirror_restricted.path(),
        &format!("{} -> pkg.tar", server.url("/primary/source.tar")),
        "mirror",
        "",
        "",
        &server.url("/mirror"),
        &[("pkg.tar", &payload)],
    );
    assert!(fetch(mirror_restricted.path()).contains(">>> Fetched app-misc/fetcher-1"));
    assert_eq!(server.requests()[0].path, "/primary/source.tar");

    let fetch_restricted = tempfile::tempdir().unwrap();
    fixture(
        fetch_restricted.path(),
        &format!("{} -> pkg.tar", server.url("/primary/source.tar")),
        "fetch",
        "",
        "",
        "",
        &[("pkg.tar", &payload)],
    );
    let before = server.requests().len();
    let report = fetch(fetch_restricted.path());
    assert!(report.contains("RESTRICT=fetch"), "{report}");
    assert_eq!(server.requests().len(), before);

    let fetch_override = tempfile::tempdir().unwrap();
    fixture(
        fetch_override.path(),
        &format!("fetch+{} -> pkg.tar", server.url("/primary/source.tar")),
        "fetch",
        "",
        "",
        "",
        &[("pkg.tar", &payload)],
    );
    assert!(fetch(fetch_override.path()).contains(">>> Fetched app-misc/fetcher-1"));

    let primary_first = tempfile::tempdir().unwrap();
    fixture(
        primary_first.path(),
        &format!("{} -> pkg.tar", server.url("/primary/source.tar")),
        "primaryuri",
        "",
        "",
        &server.url("/mirror"),
        &[("pkg.tar", &payload)],
    );
    let before = server.requests().len();
    assert!(fetch(primary_first.path()).contains(">>> Fetched app-misc/fetcher-1"));
    assert_eq!(server.requests()[before].path, "/primary/source.tar");
}

#[cfg(unix)]
#[test]
fn distdir_symlinks_and_unsafe_rename_targets_are_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.tar");
    write(&source, b"payload");
    fixture(
        temp.path(),
        &format!("file://{} -> ../escape.tar", source.display()),
        "",
        "",
        "",
        "",
        &[("escape.tar", b"payload")],
    );
    fs::create_dir_all(temp.path().join("var/cache")).unwrap();
    symlink(outside.path(), temp.path().join("var/cache/distfiles")).unwrap();

    let report = fetch(temp.path());

    assert!(
        report.contains("symlink") || report.contains("unsafe"),
        "{report}"
    );
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());

    let unsafe_target = tempfile::tempdir().unwrap();
    let source = unsafe_target.path().join("source.tar");
    write(&source, b"payload");
    fixture(
        unsafe_target.path(),
        &format!("file://{} -> ../escape.tar", source.display()),
        "",
        "",
        "",
        "",
        &[("escape.tar", b"payload")],
    );
    let report = fetch(unsafe_target.path());
    assert!(report.contains("unsafe distfile name"), "{report}");
    assert!(!unsafe_target.path().join("var/cache/escape.tar").exists());
}

#[test]
fn diagnostics_redact_credentials_and_oversized_downloads_stay_partial() {
    let oversized = vec![b'x'; 128 * 1024];
    let server = HttpServer::start(
        HashMap::from([("/large.tar?token=hunter2".to_string(), oversized)]),
        Duration::ZERO,
    );
    let temp = tempfile::tempdir().unwrap();
    let credentialed = format!(
        "http://user:secret@{}/large.tar?token=hunter2 -> pkg.tar",
        server.address
    );
    fixture(
        temp.path(),
        &credentialed,
        "",
        "",
        "",
        "",
        &[("pkg.tar", b"tiny")],
    );

    let report = fetch(temp.path());

    assert!(!report.contains("user"), "{report}");
    assert!(!report.contains("secret"), "{report}");
    assert!(!report.contains("hunter2"), "{report}");
    assert!(report.contains("***@"), "{report}");
    assert!(!temp.path().join("var/cache/distfiles/pkg.tar").exists());
    assert_eq!(
        fs::metadata(temp.path().join("var/cache/distfiles/pkg.tar.part"))
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn per_distfile_lock_avoids_duplicate_concurrent_downloads() {
    let payload = b"locked payload".to_vec();
    let server = HttpServer::start(
        HashMap::from([("/source.tar".to_string(), payload.clone())]),
        Duration::from_millis(100),
    );
    let temp = tempfile::tempdir().unwrap();
    fixture(
        temp.path(),
        &format!("{} -> pkg.tar", server.url("/source.tar")),
        "",
        "",
        "",
        "",
        &[("pkg.tar", &payload)],
    );
    let root = temp.path().to_path_buf();
    let barrier = Arc::new(Barrier::new(3));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let root = root.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                fetch(&root)
            })
        })
        .collect();
    barrier.wait();
    for worker in workers {
        let report = worker.join().unwrap();
        assert!(
            report.contains(">>> Fetched app-misc/fetcher-1"),
            "{report}"
        );
    }

    assert_eq!(server.requests().len(), 1);
    assert_eq!(
        fs::read(temp.path().join("var/cache/distfiles/pkg.tar")).unwrap(),
        payload
    );
}

#[cfg(unix)]
#[test]
fn manifest_streaming_verification_rejects_symlinks() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let data = b"streamed manifest payload";
    let file = temp.path().join("payload");
    write(&file, data);
    let manifest = Manifest::parse(&format!(
        "MISC payload 1 SHA512 {}\nDIST payload {} SHA512 {}",
        checksum_str(b"x", "SHA512").unwrap(),
        data.len(),
        checksum_str(data, "SHA512").unwrap()
    ))
    .unwrap();
    manifest.verify_distfile("payload", &file).unwrap();

    let link = temp.path().join("link");
    symlink(&file, &link).unwrap();
    assert!(matches!(
        manifest.verify_file("payload", link),
        Err(ManifestError::UnsafePath(_))
    ));
}
