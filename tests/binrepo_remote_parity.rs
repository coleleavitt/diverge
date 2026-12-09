use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::{Command, Stdio};
use std::{fs, thread};

use diverge::binrepo::{
    BinRepoError,
    IndexRefresh,
    acquire_package,
    acquire_package_with_refresh,
    indexed_package_candidates,
    load_binrepos,
};
use diverge::manifest::checksum_str;

#[test]
fn file_binhost_reads_packages_gz_when_plain_index_is_absent() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("binhost");
    let relative = "app-misc/hello-1.gpkg.tar";
    let package = b"compressed index package\n";
    write_file(&binhost.join(relative), package);
    write_file(
        &binhost.join("Packages.gz"),
        &gzip(&packages(relative, package)),
    );
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        format!("file://{}", binhost.display()),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();

    let acquired = acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir"))
        .unwrap()
        .unwrap();

    assert_eq!(fs::read(acquired).unwrap(), package);
}

#[test]
fn http_binhost_reads_packages_gz_and_downloads_verified_artifact() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let package = b"remote package bytes\n".to_vec();
    let index = gzip(&packages("app-misc/hello-1.gpkg.tar", &package));
    let (base_uri, server) = serve(vec![
        ("/Packages.gz", 200, index),
        ("/app-misc/hello-1.gpkg.tar", 200, package.clone()),
    ]);
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), base_uri)]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();

    let acquired = acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir"))
        .unwrap()
        .unwrap();

    assert_eq!(fs::read(acquired).unwrap(), package);
    server.join().unwrap();
}

#[test]
fn http_binhost_falls_back_to_plain_packages_after_gzip_404() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let package = b"plain remote index package\n".to_vec();
    let index = packages("app-misc/hello-1.gpkg.tar", &package);
    let (base_uri, server) = serve(vec![
        ("/Packages.gz", 404, Vec::new()),
        ("/Packages", 200, index),
        ("/app-misc/hello-1.gpkg.tar", 200, package.clone()),
    ]);
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), base_uri)]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();

    let acquired = acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir"))
        .unwrap()
        .unwrap();

    assert_eq!(fs::read(acquired).unwrap(), package);
    server.join().unwrap();
}

#[test]
fn http_artifact_download_stops_at_indexed_size_and_writes_nothing() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let declared = b"four";
    let oversized = b"five!".to_vec();
    let index = gzip(&packages("app-misc/hello-1.gpkg.tar", declared));
    let (base_uri, server) = serve(vec![
        ("/Packages.gz", 200, index),
        ("/app-misc/hello-1.gpkg.tar", 200, oversized),
    ]);
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), base_uri)]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");

    let error = acquire_package(&repos, "app-misc/hello-1", &pkgdir).unwrap_err();

    assert!(matches!(error, BinRepoError::DownloadTooLarge { limit: 4 }));
    assert!(!pkgdir.join("app-misc/hello-1.gpkg.tar").exists());
    server.join().unwrap();
}

#[test]
fn http_errors_do_not_expose_binhost_credentials() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let (base_uri, server) = serve(vec![("/Packages.gz", 500, Vec::new())]);
    let base_uri = base_uri.replacen("http://", "http://user:secret@", 1);
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), base_uri)]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();

    let error = acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir"))
        .unwrap_err()
        .to_string();

    assert!(!error.contains("secret"), "{error}");
    server.join().unwrap();
}

#[test]
fn cached_index_honors_ttl_and_can_be_explicitly_refreshed() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let package = b"ttl package bytes\n".to_vec();
    let index = packages_with_header("TTL: 3600\n", "app-misc/hello-1.gpkg.tar", &package);
    let (base_uri, server) = serve(vec![
        ("/Packages.gz", 404, Vec::new()),
        ("/Packages", 200, index.clone()),
        ("/app-misc/hello-1.gpkg.tar", 200, package.clone()),
        ("/app-misc/hello-1.gpkg.tar", 200, package.clone()),
        ("/Packages.gz", 404, Vec::new()),
        ("/Packages", 200, index),
        ("/app-misc/hello-1.gpkg.tar", 200, package.clone()),
    ]);
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), base_uri)]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");

    let first = acquire_package(&repos, "app-misc/hello-1", &pkgdir)
        .unwrap()
        .unwrap();
    fs::remove_file(&first).unwrap();
    let second = acquire_package(&repos, "app-misc/hello-1", &pkgdir)
        .unwrap()
        .unwrap();
    fs::remove_file(&second).unwrap();
    let third =
        acquire_package_with_refresh(&repos, "app-misc/hello-1", &pkgdir, IndexRefresh::Always)
            .unwrap()
            .unwrap();

    assert_eq!(fs::read(third).unwrap(), package);
    assert!(repos[0].index_cache.is_file());
    server.join().unwrap();
}

#[test]
fn never_refresh_rejects_a_symlinked_index_cache_without_touching_its_target() {
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        "file:///does-not-matter".to_string(),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let outside = root.path().join("outside-Packages");
    let index = packages("app-misc/hello-1.gpkg.tar", b"package\n");
    write_file(&outside, &index);
    fs::create_dir_all(repos[0].index_cache.parent().unwrap()).unwrap();
    symlink(&outside, &repos[0].index_cache).unwrap();

    let error = indexed_package_candidates(&repos, IndexRefresh::Never).unwrap_err();

    assert!(matches!(error, BinRepoError::UnsafePath(_)));
    assert_eq!(fs::read(outside).unwrap(), index);
}

#[test]
fn never_refresh_rejects_an_oversized_index_cache() {
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        "file:///does-not-matter".to_string(),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    fs::create_dir_all(repos[0].index_cache.parent().unwrap()).unwrap();
    fs::File::create(&repos[0].index_cache)
        .unwrap()
        .set_len(256 * 1024 * 1024 + 1)
        .unwrap();

    let error = indexed_package_candidates(&repos, IndexRefresh::Never).unwrap_err();

    assert!(matches!(
        error,
        BinRepoError::DownloadTooLarge { limit: 268_435_456 }
    ));
}

#[test]
fn stale_cached_http_index_uses_conditional_refresh() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let package = b"conditional package bytes\n".to_vec();
    let index = packages("app-misc/hello-1.gpkg.tar", &package);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let expected_package = package.clone();
    let server = thread::spawn(move || {
        for (status, body) in [(404, Vec::new()), (200, index)] {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request_text(&mut stream);
            assert!(request.starts_with(if status == 404 {
                "GET /Packages.gz "
            } else {
                "GET /Packages "
            }));
            respond(&mut stream, status, &body, &[]);
        }
        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).0, "/app-misc/hello-1.gpkg.tar");
        respond(&mut stream, 200, &expected_package, &[]);

        let (mut stream, _) = listener.accept().unwrap();
        let gzip_request = read_request_text(&mut stream);
        assert!(gzip_request.starts_with("GET /Packages.gz "));
        assert!(
            header(&gzip_request, "If-Modified-Since").is_some(),
            "{gzip_request}"
        );
        respond(&mut stream, 404, &[], &[]);

        let (mut stream, _) = listener.accept().unwrap();
        let index_request = read_request_text(&mut stream);
        assert!(index_request.starts_with("GET /Packages "));
        assert!(header(&index_request, "If-Modified-Since").is_some());
        respond(&mut stream, 304, &[], &[]);

        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).0, "/app-misc/hello-1.gpkg.tar");
        respond(&mut stream, 200, &expected_package, &[]);
    });
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), format!("http://{address}"))]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");

    let first = acquire_package(&repos, "app-misc/hello-1", &pkgdir)
        .unwrap()
        .unwrap();
    fs::remove_file(first).unwrap();
    let second =
        acquire_package_with_refresh(&repos, "app-misc/hello-1", &pkgdir, IndexRefresh::Always)
            .unwrap()
            .unwrap();

    assert_eq!(fs::read(second).unwrap(), package);
    server.join().unwrap();
}

#[test]
fn http_validators_survive_repo_reload_and_drive_304_refresh() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let package = b"validator package bytes\n".to_vec();
    let index = gzip(&packages("app-misc/hello-1.gpkg.tar", &package));
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let expected_package = package.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let initial = read_request_text(&mut stream);
        assert!(initial.starts_with("GET /Packages.gz "));
        assert!(header(&initial, "If-None-Match").is_none());
        respond(
            &mut stream,
            200,
            &index,
            &[
                ("ETag", "\"packages-v1\"".to_string()),
                ("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT".to_string()),
            ],
        );

        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).0, "/app-misc/hello-1.gpkg.tar");
        respond(&mut stream, 200, &expected_package, &[]);

        let (mut stream, _) = listener.accept().unwrap();
        let conditional = read_request_text(&mut stream);
        assert!(conditional.starts_with("GET /Packages.gz "));
        assert_eq!(
            header(&conditional, "If-None-Match").as_deref(),
            Some("\"packages-v1\"")
        );
        assert_eq!(
            header(&conditional, "If-Modified-Since").as_deref(),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );
        respond(
            &mut stream,
            304,
            &[],
            &[("ETag", "\"packages-v1\"".to_string())],
        );

        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).0, "/app-misc/hello-1.gpkg.tar");
        respond(&mut stream, 200, &expected_package, &[]);
    });
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), format!("http://{address}"))]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");

    let first = acquire_package(&repos, "app-misc/hello-1", &pkgdir)
        .unwrap()
        .unwrap();
    let validators = repos[0].index_cache.with_file_name("Packages.validators");
    assert!(validators.is_file());
    fs::remove_file(first).unwrap();
    drop(repos);

    let reloaded = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let second =
        acquire_package_with_refresh(&reloaded, "app-misc/hello-1", &pkgdir, IndexRefresh::Always)
            .unwrap()
            .unwrap();

    assert_eq!(fs::read(second).unwrap(), package);
    let persisted = fs::read_to_string(validators).unwrap();
    assert!(persisted.contains("packages-v1"), "{persisted}");
    assert!(
        persisted.contains("Wed, 21 Oct 2015 07:28:00 GMT"),
        "{persisted}"
    );
    server.join().unwrap();
}

#[test]
fn not_modified_without_cached_index_fails_closed() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).0, "/Packages.gz");
        respond(&mut stream, 304, &[], &[]);
    });
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), format!("http://{address}"))]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();

    let error =
        acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir")).unwrap_err();

    assert!(matches!(error, BinRepoError::DownloadFailed(_)), "{error}");
    assert!(!repos[0].index_cache.exists());
    server.join().unwrap();
}

#[test]
fn interrupted_http_package_download_resumes_with_range() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let package = b"0123456789abcdefghijklmnopqrstuvwxyz".to_vec();
    let split = 13;
    let index = packages_with_header("TTL: 3600\n", "app-misc/hello-1.gpkg.tar", &package);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let expected_package = package.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).0, "/Packages.gz");
        respond(&mut stream, 404, &[], &[]);

        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).0, "/Packages");
        respond(&mut stream, 200, &index, &[]);

        let (mut stream, _) = listener.accept().unwrap();
        let request = read_request(&mut stream);
        assert_eq!(request.0, "/app-misc/hello-1.gpkg.tar");
        assert!(request.1.is_none());
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            expected_package.len()
        )
        .unwrap();
        stream.write_all(&expected_package[..split]).unwrap();
        drop(stream);

        let (mut stream, _) = listener.accept().unwrap();
        let request = read_request(&mut stream);
        assert_eq!(request.0, "/app-misc/hello-1.gpkg.tar");
        assert_eq!(request.1.as_deref(), Some("bytes=13-"));
        respond(
            &mut stream,
            206,
            &expected_package[split..],
            &[(
                "Content-Range",
                format!(
                    "bytes {split}-{}/{}",
                    expected_package.len() - 1,
                    expected_package.len()
                ),
            )],
        );
    });
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), format!("http://{address}"))]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");

    let first = acquire_package(&repos, "app-misc/hello-1", &pkgdir).unwrap_err();
    assert!(matches!(first, BinRepoError::DownloadFailed(_)));
    let partial = partial_path(&pkgdir, &package);
    assert_eq!(fs::metadata(&partial).unwrap().len(), split as u64);

    let acquired = acquire_package(&repos, "app-misc/hello-1", &pkgdir)
        .unwrap()
        .unwrap();

    assert_eq!(fs::read(acquired).unwrap(), package);
    assert!(!partial.exists());
    server.join().unwrap();
}

#[test]
fn resume_rejects_a_mismatched_content_range() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let package = b"0123456789abcdefghijklmnopqrstuvwxyz".to_vec();
    let split = 13;
    let index = packages_with_header("TTL: 3600\n", "app-misc/hello-1.gpkg.tar", &package);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let expected_package = package.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).0, "/Packages.gz");
        respond(&mut stream, 404, &[], &[]);
        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).0, "/Packages");
        respond(&mut stream, 200, &index, &[]);
        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_request(&mut stream).1.as_deref(), Some("bytes=13-"));
        respond(
            &mut stream,
            206,
            &expected_package[split..],
            &[(
                "Content-Range",
                format!(
                    "bytes 0-{}/{}",
                    expected_package.len() - split - 1,
                    expected_package.len()
                ),
            )],
        );
    });
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), format!("http://{address}"))]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let pkgdir = root.path().join("pkgdir");
    let partial = partial_path(&pkgdir, &package);
    fs::create_dir_all(partial.parent().unwrap()).unwrap();
    fs::write(&partial, &package[..split]).unwrap();

    let error = acquire_package(&repos, "app-misc/hello-1", &pkgdir).unwrap_err();
    assert!(matches!(error, BinRepoError::DownloadFailed(_)), "{error}");
    assert!(!partial.exists());
    server.join().unwrap();
}

#[test]
fn custom_fetchcommand_runs_as_fixed_argv_and_is_bounded() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("custom-binhost");
    let package = b"custom transport package\n";
    write_file(&binhost.join("app-misc/hello-1.gpkg.tar"), package);
    write_file(
        &binhost.join("Packages.gz"),
        &gzip(&packages("app-misc/hello-1.gpkg.tar", package)),
    );
    let helper = root.path().join("fetch-helper");
    fs::write(
        &helper,
        b"#!/bin/sh\nset -eu\nroot=$1\nuri=$2\nout=$3\nrelative=${uri#custom://repo/}\ncat \"$root/$relative\" > \"$out\"\n",
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let config = root.path().join("etc/portage/binrepos.conf");
    write_file(
        &config,
        format!(
            "[custom]\nsync-uri = custom://repo\nfetchcommand = {} {} ${{URI}} ${{DISTDIR}}/${{FILE}}\n",
            helper.display(),
            binhost.display()
        )
        .as_bytes(),
    );
    let repos = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap();

    let acquired = acquire_package(&repos, "app-misc/hello-1", &root.path().join("pkgdir"))
        .unwrap()
        .unwrap();

    assert_eq!(fs::read(acquired).unwrap(), package);

    write_file(
        &config,
        br#"[unsafe]
sync-uri = custom://repo
fetchcommand = /bin/sh -c 'cat "$1"'
"#,
    );
    let error = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap_err();
    assert!(matches!(error, BinRepoError::Config(_)));
}

#[test]
fn configured_non_http_resumecommand_continues_the_identity_keyed_partial() {
    let root = tempfile::tempdir().unwrap();
    let binhost = root.path().join("custom-binhost");
    let relative = "app-misc/hello-1.gpkg.tar";
    let package = b"custom transport package resumed in place\n";
    write_file(&binhost.join(relative), package);
    write_file(
        &binhost.join("Packages.gz"),
        &gzip(&packages(relative, package)),
    );
    let helper = root.path().join("fetch-helper");
    fs::write(
        &helper,
        b"#!/bin/sh\nset -eu\nroot=$1\nmode=$2\nuri=$3\nout=$4\nrelative=${uri#custom://repo/}\nif [ \"$mode\" = resume ]; then\n  size=$(wc -c < \"$out\")\n  dd if=\"$root/$relative\" bs=1 skip=\"$size\" status=none >> \"$out\"\n  printf resumed > \"$root/resume-called\"\nelse\n  cp \"$root/$relative\" \"$out\"\nfi\n",
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let config = root.path().join("etc/portage/binrepos.conf");
    write_file(
        &config,
        format!(
            "[custom]\nsync-uri = custom://repo\nfetch-command = {} {} fetch ${{URI}} ${{DISTDIR}}/${{FILE}}\nresume-command = {} {} resume ${{URI}} ${{DISTDIR}}/${{FILE}}\n",
            helper.display(),
            binhost.display(),
            helper.display(),
            binhost.display(),
        )
        .as_bytes(),
    );
    let repos = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap();
    let pkgdir = root.path().join("pkgdir");
    // The fetch goes to the binhost's cache location (no PORTAGE_BINHOST:
    // binrepo/config.py:161-168), where the partial download waits.
    let partial = partial_path(repos[0].location.as_deref().unwrap(), package);
    fs::create_dir_all(partial.parent().unwrap()).unwrap();
    fs::write(&partial, &package[..13]).unwrap();

    let acquired = acquire_package(&repos, "app-misc/hello-1", &pkgdir)
        .unwrap()
        .unwrap();

    assert_eq!(fs::read(acquired).unwrap(), package);
    assert_eq!(fs::read(binhost.join("resume-called")).unwrap(), b"resumed");
    assert!(!partial.exists());

    write_file(
        &config,
        format!(
            "[custom]\nsync-uri = custom://repo\nfetch-command = {} {} fetch ${{URI}} ${{DISTDIR}}/${{FILE}}\nresume-command = /bin/sh -c 'cat $1' ${{URI}} ${{FILE}}\n",
            helper.display(),
            binhost.display(),
        )
        .as_bytes(),
    );
    let error = load_binrepos(root.path(), root.path(), &HashMap::new()).unwrap_err();
    assert!(matches!(error, BinRepoError::Config(_)));
}

fn packages(relative: &str, package: &[u8]) -> Vec<u8> {
    packages_with_header("", relative, package)
}

fn packages_with_header(header: &str, relative: &str, package: &[u8]) -> Vec<u8> {
    format!(
        "VERSION: 0\nTIMESTAMP: 1710000000\nPACKAGES: 1\n{header}\nCPV: app-misc/hello-1\nPATH: {relative}\nSIZE: {}\nSHA512: {}\n\n",
        package.len(),
        checksum_str(package, "SHA512").unwrap(),
    )
    .into_bytes()
}

fn gzip(input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("gzip")
        .args(["-n", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    output.stdout
}

fn serve(responses: Vec<(&'static str, u16, Vec<u8>)>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for (path, status, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let request_path = request_path(&mut stream);
            assert_eq!(request_path, path);
            let reason = if status == 200 { "OK" } else { "Not Found" };
            write!(
                stream,
                "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(&body).unwrap();
        }
    });
    (format!("http://{address}"), handle)
}

fn request_path(stream: &mut TcpStream) -> String {
    read_request(stream).0
}

fn read_request(stream: &mut TcpStream) -> (String, Option<String>) {
    let request = read_request_text(stream);
    let first_line = request.lines().next().unwrap();
    let path = first_line.split_whitespace().nth(1).unwrap().to_string();
    let range = header(&request, "Range");
    (path, range)
}

fn read_request_text(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut byte = [0];
    while !request.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        request.push(byte[0]);
    }
    String::from_utf8(request).unwrap()
}

fn header(request: &str, wanted: &str) -> Option<String> {
    request.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case(wanted)
            .then(|| value.trim().to_string())
    })
}

fn respond(stream: &mut TcpStream, status: u16, body: &[u8], headers: &[(&str, String)]) {
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        304 => "Not Modified",
        _ => "Not Found",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\n",
        body.len()
    )
    .unwrap();
    for (name, value) in headers {
        write!(stream, "{name}: {value}\r\n").unwrap();
    }
    write!(stream, "Connection: close\r\n\r\n").unwrap();
    stream.write_all(body).unwrap();
}

fn write_file(path: &std::path::Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn partial_path(pkgdir: &std::path::Path, package: &[u8]) -> std::path::PathBuf {
    let identity = checksum_str(package, "SHA512").unwrap();
    let tag = checksum_str(identity.as_bytes(), "MD5").unwrap();
    pkgdir
        .join("app-misc")
        .join(format!(".hello-1.gpkg.tar.diverge-part-{tag}"))
}
