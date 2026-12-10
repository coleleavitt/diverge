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
    populate_remote_index,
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

/// `_populate_remote_repo` prints "Local copy of remote index is
/// up-to-date and will be used." only when urlopen raises the 304 of its
/// If-Modified-Since request (bintree.py:1589-1603, 1766-1774). The request
/// carries no other validator (util/_urlopen.py:44-49): an ETag from an
/// earlier answer is never sent back as If-None-Match, so a server that
/// answers 304 only to an exact Last-Modified answers 200 to the
/// TIMESTAMP + 5 s request. A 200 whose index is not newer keeps the cache
/// silently (:1700-1733), and a newer one replaces it (:1796-1803). Only
/// the newer index rewrites the cache: a 304 leaves `changed` False and a
/// kept cache is not `rmt_idx`.
#[test]
fn populate_says_up_to_date_only_for_a_304() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let cached = packages("app-misc/hello-1.gpkg.tar", b"x");
    let not_newer = gzip(&packages("app-misc/other-1.gpkg.tar", b"y"));
    let newer = gzip(
        &String::from_utf8(packages("app-misc/other-1.gpkg.tar", b"y"))
            .unwrap()
            .replace("TIMESTAMP: 1710000000", "TIMESTAMP: 1710000100")
            .into_bytes(),
    );
    // The remote time is the Last-Modified when there is one (:1561-1566).
    for (status, body, last_modified, expected_path, up_to_date) in [
        (
            304,
            Vec::new(),
            "16:00:00",
            "app-misc/hello-1.gpkg.tar",
            true,
        ),
        (
            200,
            not_newer,
            "16:00:00",
            "app-misc/hello-1.gpkg.tar",
            false,
        ),
        (200, newer, "16:01:40", "app-misc/other-1.gpkg.tar", false),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request_text(&mut stream);
            assert!(request.starts_with("GET /Packages.gz "), "{request}");
            assert_eq!(
                header(&request, "If-Modified-Since").as_deref(),
                Some("Sat, 09 Mar 2024 16:00:05 GMT")
            );
            assert!(header(&request, "If-None-Match").is_none(), "{request}");
            respond(
                &mut stream,
                status,
                &body,
                &[
                    ("ETag", "\"packages-v1\"".to_string()),
                    (
                        "Last-Modified",
                        format!("Sat, 09 Mar 2024 {last_modified} GMT"),
                    ),
                ],
            );
        });
        let root = tempfile::tempdir().unwrap();
        let variables =
            HashMap::from([("PORTAGE_BINHOST".to_string(), format!("http://{address}"))]);
        let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
        write_file(&repos[0].index_cache, &cached);

        let populated = populate_remote_index(&repos[0], true);
        server.join().unwrap();

        let index = populated.index.unwrap();
        assert_eq!(index.packages[0].get("PATH"), Some(expected_path));
        let expected = if up_to_date {
            format!(
                "[{}] Local copy of remote index is up-to-date and will be used.\n",
                repos[0].name
            )
        } else {
            String::new()
        };
        assert_eq!(populated.messages, expected, "status {status}");
        let on_disk = fs::read(&repos[0].index_cache).unwrap();
        assert_eq!(
            on_disk == cached,
            expected_path == "app-misc/hello-1.gpkg.tar"
        );
        assert!(
            !repos[0]
                .index_cache
                .with_file_name("Packages.validators")
                .exists()
        );
    }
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

/// `_populate_remote_repo` caches a binhost's index at
/// `${EROOT}/var/cache/edb/binhost/<hostname>/<url path>/Packages`
/// (bintree.py:1470-1484): `urlparse(base_url).hostname` drops the
/// userinfo and port.
#[test]
fn index_cache_lives_under_the_binhost_hostname_and_path() {
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        "https://user:secret@Binhost.Example:8443/releases/amd64/x86-64/".to_string(),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    assert_eq!(
        repos[0].index_cache,
        root.path()
            .join("var/cache/edb/binhost/binhost.example/releases/amd64/x86-64/Packages")
    );
}

/// A cached index within its TTL is used as is, with "[name] Local copy of
/// remote index is within TTL and will be used." (bintree.py:1515-1525,
/// 1766-1774).
#[test]
fn populate_uses_a_cached_index_within_its_ttl_and_says_so() {
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        "http://127.0.0.1:9/binhost".to_string(),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let header = format!("TTL: 3600\nDOWNLOAD_TIMESTAMP: {now}\n");
    write_file(
        &repos[0].index_cache,
        &packages_with_header(&header, "app-misc/hello-1.gpkg.tar", b"x"),
    );

    let populated = populate_remote_index(&repos[0], false);

    assert_eq!(populated.index.unwrap().packages.len(), 1);
    assert_eq!(
        populated.messages,
        format!(
            "[{}] Local copy of remote index is within TTL and will be used.\n",
            repos[0].name
        )
    );
}

/// A binhost that cannot be read is reported, and only --pretend keeps the
/// cached copy (bintree.py:1775-1794).
#[test]
fn populate_reports_an_unreachable_binhost_and_keeps_the_cache_only_for_pretend() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing-binhost");
    let variables = HashMap::from([(
        "PORTAGE_BINHOST".to_string(),
        format!("file://{}", missing.display()),
    )]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    write_file(
        &repos[0].index_cache,
        &packages("app-misc/hello-1.gpkg.tar", b"x"),
    );
    let name = &repos[0].name;
    let error_lead = format!(
        "\n\n!!! [{name}] Error fetching binhost package info from 'file://{}'\n!!! [{name}] ",
        missing.display()
    );

    let merge = populate_remote_index(&repos[0], false);
    assert!(merge.index.is_none());
    assert!(
        merge.messages.starts_with(&error_lead),
        "{}",
        merge.messages
    );

    let pretend = populate_remote_index(&repos[0], true);
    assert_eq!(pretend.index.unwrap().packages.len(), 1);
    assert!(
        pretend.messages.ends_with(&format!(
            "\n\n[{name}] Local copy of unavailable remote index will be used due to --pretend\n"
        )),
        "{}",
        pretend.messages
    );
}

/// A user who may not write the cache directory still gets the fetched
/// index: the failed cache write is ignored when the directory is not
/// writable (bintree.py:1799-1808).
#[test]
fn populate_ignores_a_cache_the_user_cannot_write() {
    if Command::new("curl").arg("--version").output().is_err() || running_as_root() {
        return;
    }
    let index = packages("app-misc/hello-1.gpkg.tar", b"x");
    let (base_uri, server) = serve(vec![
        ("/Packages.gz", 404, Vec::new()),
        ("/Packages", 200, index),
    ]);
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), base_uri)]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    let cache_root = root.path().join("var/cache/edb");
    fs::create_dir_all(&cache_root).unwrap();
    fs::set_permissions(&cache_root, fs::Permissions::from_mode(0o555)).unwrap();

    let populated = populate_remote_index(&repos[0], true);
    fs::set_permissions(&cache_root, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(populated.index.unwrap().packages.len(), 1);
    assert_eq!(populated.messages, "");
    assert!(!repos[0].index_cache.exists());
    server.join().unwrap();
}

/// `_populate_remote_repo` asks for the index with urlopen and
/// `if_modified_since=local_timestamp`, which sends the time 5 seconds
/// after the cached TIMESTAMP (util/_urlopen.py:11-13, 48-49, 66-69), also
/// when make.conf sets FETCHCOMMAND: only a binrepos.conf fetchcommand
/// takes the index (bintree.py:1542-1560). A 200 answer whose TIMESTAMP is
/// not newer leaves the cached index in use, without a message
/// (:1700-1733); a Last-Modified older than the cache gets the
/// If-Modified-Since warning (:1561-1588).
#[test]
fn populate_asks_since_the_cached_timestamp_and_keeps_a_cache_as_new() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    for (last_modified, warned) in [
        (None, false),
        (Some("Sat, 09 Mar 2024 16:00:00 GMT"), false),
        (Some("Sat, 09 Mar 2024 13:13:20 GMT"), true),
    ] {
        let remote = gzip(&packages_with_header(
            "",
            "app-misc/other-1.gpkg.tar",
            b"newer package list",
        ));
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request_text(&mut stream);
            assert!(
                request.starts_with("GET /binhost/Packages.gz "),
                "{request}"
            );
            assert_eq!(
                header(&request, "If-Modified-Since").as_deref(),
                Some("Sat, 09 Mar 2024 16:00:05 GMT")
            );
            let headers: Vec<(&str, String)> = last_modified
                .map(|date| ("Last-Modified", date.to_string()))
                .into_iter()
                .collect();
            respond(&mut stream, 200, &remote, &headers);
        });
        let root = tempfile::tempdir().unwrap();
        let variables = HashMap::from([
            (
                "PORTAGE_BINHOST".to_string(),
                format!("http://{address}/binhost"),
            ),
            (
                "FETCHCOMMAND".to_string(),
                "false \"${URI}\" \"${DISTDIR}/${FILE}\"".to_string(),
            ),
        ]);
        let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
        write_file(
            &repos[0].index_cache,
            &packages("app-misc/hello-1.gpkg.tar", b"x"),
        );

        let populated = populate_remote_index(&repos[0], false);
        server.join().unwrap();

        let index = populated.index.unwrap();
        assert_eq!(index.packages.len(), 1);
        assert_eq!(index.packages[0].get("CPV"), Some("app-misc/hello-1"));
        let warning = format!(
            "[{}] WARNING: Service 127.0.0.1 did not respect If-Modified-Since. \
             Consider asking the service operator to enable support for \
             If-Modified-Since or using another service.\n",
            repos[0].name
        );
        let expected = if warned { warning.as_str() } else { "" };
        assert_eq!(populated.messages, expected);
    }
}

/// A 200 answer is read up to its index header first (`rmt_idx.readHeader`,
/// bintree.py:1700-1733); when the cached index is at least as new the
/// body is never read (`readBody` is skipped), so even a broken body
/// leaves the cached index in use.
#[test]
fn populate_reads_only_the_header_of_an_index_not_newer_than_the_cache() {
    if Command::new("curl").arg("--version").output().is_err() {
        return;
    }
    let mut body = packages_with_header("", "app-misc/other-1.gpkg.tar", b"remote");
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..(256 * 1024) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        body.push(b'a' + (state % 26) as u8);
    }
    let mut remote = gzip(&body);
    remote.truncate(remote.len() - 1024);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_request_text(&mut stream);
        assert!(request.starts_with("GET /Packages.gz "), "{request}");
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            remote.len()
        );
        let _ = stream.write_all(&remote);
    });
    let root = tempfile::tempdir().unwrap();
    let variables = HashMap::from([("PORTAGE_BINHOST".to_string(), format!("http://{address}"))]);
    let repos = load_binrepos(root.path(), root.path(), &variables).unwrap();
    write_file(
        &repos[0].index_cache,
        &packages("app-misc/hello-1.gpkg.tar", b"x"),
    );

    let populated = populate_remote_index(&repos[0], false);
    server.join().unwrap();

    assert_eq!(populated.messages, "");
    let index = populated.index.unwrap();
    assert_eq!(index.packages.len(), 1);
    assert_eq!(index.packages[0].get("CPV"), Some("app-misc/hello-1"));
}

fn running_as_root() -> bool {
    std::os::unix::fs::MetadataExt::uid(&fs::metadata("/proc/self").unwrap()) == 0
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
