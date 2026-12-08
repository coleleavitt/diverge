//! Observable ebuild runtime equivalents for Portage's remaining ebuild rows.
//!
//! References:
//! - `research/portage/lib/portage/tests/ebuild/test_array_fromfile_eof.py`
//! - `research/portage/lib/portage/tests/ebuild/test_config.py`
//! - `research/portage/lib/portage/tests/ebuild/test_doebuild_fd_pipes.py`
//! - `research/portage/lib/portage/tests/ebuild/test_ipc_daemon.py`

#![cfg(unix)]

use std::io::{self, Cursor, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use diverge::executor::ebuild_sh::EbuildSpawner;
use diverge::executor::phase::{BuildDirs, Phase, PhaseContext, PhaseSpawner};
use diverge::executor::{EbuildIpcDaemon, EbuildIpcError, read_to_eof_bounded};

fn allow_unsandboxed_test_ebuilds() {
    // This integration target already runs real ebuild tests under this opt-in.
    unsafe { std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1") };
}

fn context(ebuild: &Path, build: &Path) -> PhaseContext {
    PhaseContext {
        ebuild: ebuild.to_path_buf(),
        cpv: "app-misc/pkg-1".to_string(),
        eapi: "8".to_string(),
        root: build.join("root"),
        eprefix: String::new(),
        eprefix: String::new(),
        dirs: BuildDirs::new(build, ebuild.parent().unwrap_or(ebuild)),
        use_flags: Vec::new(),
    }
}

struct LegacyEofReader(Cursor<Vec<u8>>);

impl Read for LegacyEofReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.0.read(buffer)?;
        if read == 0 {
            Err(io::Error::from(io::ErrorKind::UnexpectedEof))
        } else {
            Ok(read)
        }
    }
}

#[test]
fn eof_reader_preserves_partial_data_and_enforces_its_bound() {
    let expected = b"an arbitrary string".to_vec();
    let mut reader = LegacyEofReader(Cursor::new(expected.clone()));

    assert_eq!(
        read_to_eof_bounded(&mut reader, expected.len()).unwrap(),
        expected
    );
    assert_eq!(
        read_to_eof_bounded(&mut Cursor::new(&expected), expected.len() - 1)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn installed_lifecycle_phases_use_the_saved_environment() {
    allow_unsandboxed_test_ebuilds();
    let dir = tempfile::tempdir().unwrap();
    let package_dir = dir.path().join("var/db/pkg/app-misc/pkg-1");
    std::fs::create_dir_all(&package_dir).unwrap();
    let ebuild = package_dir.join("pkg-1.ebuild");
    std::fs::write(
        &ebuild,
        concat!(
            "pkg_config() { printf 'live-config\\n' >> \"${T}/configured\"; }\n",
            "pkg_prerm() { printf 'live-prerm\\n' >> \"${T}/configured\"; }\n",
            "pkg_postrm() { printf 'live-postrm\\n' >> \"${T}/configured\"; }\n",
        ),
    )
    .unwrap();
    let saved = package_dir.join("saved-environment");
    std::fs::write(
        &saved,
        concat!(
            "EAPI=8\n",
            "SAVED_VALUE=vdb\n",
            "record_phase() {\n",
            "  printf '%s:%s:%s/%s\\n' \"${EBUILD_PHASE}\" \"${SAVED_VALUE}\" \"${CATEGORY}\" \"${PF}\" >> \"${T}/configured\"\n",
            "}\n",
            "pkg_config() { record_phase; }\n",
            "pkg_prerm() { record_phase; }\n",
            "pkg_postrm() { record_phase; }\n",
        ),
    )
    .unwrap();
    let compressed = Command::new("bzip2")
        .args(["-c", "--"])
        .arg(&saved)
        .output()
        .expect("run bzip2");
    assert!(compressed.status.success());
    std::fs::write(package_dir.join("environment.bz2"), compressed.stdout).unwrap();

    let context = context(&package_dir, &dir.path().join("build"));
    let mut spawner = EbuildSpawner::new();
    for phase in [Phase::PkgConfig, Phase::PkgPrerm, Phase::PkgPostrm] {
        let outcome = spawner.run_phase(phase, &context.environment(phase));
        assert!(outcome.success, "{phase:?}: {:?}", outcome.message);
    }
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("configured")).unwrap(),
        concat!(
            "config:vdb:app-misc/pkg-1\n",
            "prerm:vdb:app-misc/pkg-1\n",
            "postrm:vdb:app-misc/pkg-1\n",
        )
    );
}

#[test]
fn phase_output_can_be_mapped_to_an_explicit_file_descriptor() {
    allow_unsandboxed_test_ebuilds();
    let dir = tempfile::tempdir().unwrap();
    let ebuild = dir.path().join("pkg-1.ebuild");
    std::fs::write(
        &ebuild,
        "src_compile() { printf '%s\\n' \"${EBUILD_PHASE}\" >&200; }\n",
    )
    .unwrap();
    let context = context(&ebuild, &dir.path().join("build"));
    let (mut reader, writer) = UnixStream::pair().unwrap();

    let outcome = EbuildSpawner::new().run_phase_with_fd_pipes(
        Phase::SrcCompile,
        &context.environment(Phase::SrcCompile),
        [(200, writer.as_fd())],
    );
    drop(writer);
    let mut output = String::new();
    reader.read_to_string(&mut output).unwrap();

    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(output, "compile\n");
}

#[test]
fn bounded_ipc_propagates_replies_errors_and_exit_codes() {
    for exit_code in [0, 1, 2] {
        let (mut client, daemon) = EbuildIpcDaemon::pair(64, Duration::from_secs(2)).unwrap();
        let server = thread::spawn(move || {
            daemon.serve(|request| match request {
                b"ping" => Ok(b"pong".to_vec()),
                b"fail" => Err("requested failure".to_string()),
                _ => Err("unknown request".to_string()),
            })
        });

        assert_eq!(client.request(b"ping").unwrap(), b"pong");
        assert!(matches!(
            client.request(b"fail"),
            Err(EbuildIpcError::Remote(message)) if message == "requested failure"
        ));
        assert!(matches!(
            client.request(&[0; 64]),
            Err(EbuildIpcError::MessageTooLarge {
                size: 65,
                limit: 64
            })
        ));
        client.exit(exit_code).unwrap();
        assert_eq!(server.join().unwrap().unwrap(), exit_code);
    }
}
