use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs;
#[cfg(target_os = "linux")]
use std::io::{Read, Write, pipe};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::{ContentEntry, Phase, PhaseOutcome, PhaseSpawner, ScheduledTask};
use diverge::session::Session;

static MAKEFLAGS_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct GateState {
    started: usize,
    cancel_calls: usize,
    released: bool,
}

#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

struct BlockingSpawner(Arc<Gate>);

impl PhaseSpawner for BlockingSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        if phase == Phase::PkgSetup {
            let mut state = self.0.state.lock().unwrap();
            state.started += 1;
            self.0.changed.notify_all();
            while !state.released {
                state = self.0.changed.wait(state).unwrap();
            }
        }
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

#[derive(Default)]
struct OkSpawner;

impl PhaseSpawner for OkSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

#[test]
fn cancellation_stops_parallel_session_and_saves_resume_in_plan_order() {
    let _lock = MAKEFLAGS_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _makeflags = EnvVar::remove("MAKEFLAGS");
    let root = tempfile::tempdir().unwrap();
    let cpvs = ["app-misc/a-1", "app-misc/b-1", "app-misc/c-1"];
    let session = session(root.path(), &cpvs);
    let request = diverge::parse([
        "--jobs=2",
        "=app-misc/a-1",
        "=app-misc/b-1",
        "=app-misc/c-1",
    ])
    .unwrap();
    let gate = Arc::new(Gate::default());
    let worker_gate = Arc::clone(&gate);
    let (token_sender, token_receiver) = mpsc::channel();

    let report = std::thread::scope(|scope| {
        let run = scope.spawn(move || {
            let factory_gate = Arc::clone(&worker_gate);
            let mut factory = move |_cpv: &str, _token| {
                let cancel_gate = Arc::clone(&factory_gate);
                ScheduledTask::new(Box::new(BlockingSpawner(Arc::clone(&factory_gate))))
                    .with_cancel(move || {
                        let mut state = cancel_gate.state.lock().unwrap();
                        state.cancel_calls += 1;
                        state.released = true;
                        cancel_gate.changed.notify_all();
                    })
            };
            let mut scheduler_ready = move |token| token_sender.send(token).unwrap();
            session
                .merge_action_with_scheduler_controls(
                    &request,
                    &mut OkSpawner,
                    &mut factory,
                    &mut scheduler_ready,
                    |_| None,
                )
                .unwrap()
        });

        let cancellation = token_receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        let state = gate.state.lock().unwrap();
        let (state, started) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(2), |state| state.started < 2)
            .unwrap();
        assert!(
            !started.timed_out(),
            "parallel package builds did not start"
        );
        drop(state);
        assert!(cancellation.cancel());
        run.join().unwrap()
    });

    assert_eq!(report.failed, None);
    assert_eq!(report.merged, Vec::<String>::new());
    assert_eq!(report.remaining, cpvs);
    assert_eq!(gate.state.lock().unwrap().started, 2);
    assert_eq!(gate.state.lock().unwrap().cancel_calls, 2);
    assert_eq!(
        fs::read_to_string(root.path().join("var/cache/diverge/resume-list")).unwrap(),
        "app-misc/a-1\napp-misc/b-1\napp-misc/c-1\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn inherited_jobserver_gates_session_launches_and_returns_token() {
    let _lock = MAKEFLAGS_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let (mut token_reader, mut token_writer) = pipe().unwrap();
    let _makeflags = EnvVar::set(
        "MAKEFLAGS",
        format!(
            "-j --jobserver-auth={},{}",
            token_reader.as_raw_fd(),
            token_writer.as_raw_fd()
        ),
    );
    let root = tempfile::tempdir().unwrap();
    let cpvs = ["app-misc/a-1", "app-misc/b-1"];
    let session = session(root.path(), &cpvs);
    let images = images(root.path(), &cpvs);
    let request = diverge::parse(["--jobs=2", "=app-misc/a-1", "=app-misc/b-1"]).unwrap();
    let gate = Arc::new(Gate::default());
    let worker_gate = Arc::clone(&gate);

    let report = std::thread::scope(|scope| {
        let run = scope.spawn(move || {
            let mut factory = move |_cpv: &str, _token| {
                ScheduledTask::new(Box::new(BlockingSpawner(Arc::clone(&worker_gate))))
            };
            session
                .merge_action_with_scheduler_controls(
                    &request,
                    &mut OkSpawner,
                    &mut factory,
                    &mut |_| {},
                    |cpv| images.get(cpv).cloned(),
                )
                .unwrap()
        });

        let state = gate.state.lock().unwrap();
        let (state, first) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(2), |state| state.started < 1)
            .unwrap();
        assert!(!first.timed_out(), "implicit jobserver slot did not launch");
        let (state, second) = gate
            .changed
            .wait_timeout_while(state, Duration::from_millis(50), |state| state.started == 1)
            .unwrap();
        assert!(
            second.timed_out(),
            "second package launched without a token"
        );
        drop(state);

        token_writer.write_all(b"T").unwrap();
        let state = gate.state.lock().unwrap();
        let (mut state, second) = gate
            .changed
            .wait_timeout_while(state, Duration::from_secs(2), |state| state.started < 2)
            .unwrap();
        assert!(
            !second.timed_out(),
            "jobserver token did not launch a package"
        );
        state.released = true;
        gate.changed.notify_all();
        drop(state);
        run.join().unwrap()
    });

    assert_eq!(report.merged, cpvs);
    let mut returned = [0];
    token_reader.read_exact(&mut returned).unwrap();
    assert_eq!(returned, *b"T");
}

#[test]
fn requested_xpak_format_is_emitted_and_found_for_usepkgonly() {
    let root = tempfile::tempdir().unwrap();
    let cpvs = ["app-misc/a-1"];
    let session = session(root.path(), &cpvs);
    let images = images(root.path(), &cpvs);
    let build = diverge::parse(["--buildpkgonly", "--pkg-format=xpak", "=app-misc/a-1"]).unwrap();

    let report = session
        .merge_action(&build, &mut OkSpawner, |cpv| images.get(cpv).cloned())
        .unwrap();

    assert_eq!(report.packaged, cpvs);
    assert!(
        root.path()
            .join("var/cache/binpkgs/app-misc/a-1.tbz2")
            .is_file()
    );
    assert!(
        !root
            .path()
            .join("var/cache/binpkgs/app-misc/a-1.gpkg.tar")
            .exists()
    );

    let usepkg = diverge::parse(["--usepkgonly", "=app-misc/a-1"]).unwrap();
    let report = session
        .merge_action(&usepkg, &mut OkSpawner, |_| None)
        .unwrap();

    assert_eq!(report.merged, cpvs);
    assert_eq!(
        fs::read_to_string(root.path().join("usr/share/session/a-1")).unwrap(),
        "app-misc/a-1\n"
    );
}

#[test]
fn only_genuine_remaining_session_options_report_as_unwired() {
    let root = tempfile::tempdir().unwrap();
    let session = session(root.path(), &["app-misc/a-1"]);
    let options = [
        ("--ignore-world=y", "--ignore-world"),
        ("--with-bdeps-auto=y", "--with-bdeps-auto"),
        ("--sysroot=/tmp/sysroot", "--sysroot"),
        ("--autounmask-backtrack=y", "--autounmask-backtrack"),
        ("--autounmask-use=y", "--autounmask-use"),
        ("--autounmask-keep-masks=y", "--autounmask-keep-masks"),
    ];

    for (argument, option) in options {
        for pretend in [false, true] {
            let mut args = vec![argument];
            if pretend {
                args.push("--pretend");
            }
            args.push("=app-misc/a-1");
            let output = session.dispatch(&diverge::parse(args).unwrap());
            assert!(
                output.contains("not yet wired") && output.contains(option),
                "{argument} pretend={pretend}: {output}"
            );
        }
    }

    let wired = [
        "--newrepo",
        "--changed-deps=n",
        "--changed-deps-report=n",
        "--changed-slot=y",
        "--complete-graph-if-new-use=n",
        "--complete-graph-if-new-ver=n",
        "--depclean-lib-check=y",
        "--dynamic-deps=n",
        "--fail-clean=y",
        "--ignore-built-slot-operator-deps=y",
        "--rebuilt-binaries=n",
        "--backtrack=3",
        "--jobs-tmpdir-require-free-gb=1",
        "--rebuilt-binaries-timestamp=1",
        "--reinstall-atoms=app-misc/a",
        "--useoldpkg-atoms=app-misc/a",
        "--rebuild-if-new-slot=n",
        "--autounmask-keep-keywords=y",
        // create_depgraph_params.py:89 (`autounmask_keep_license`), read by
        // _autounmask_levels (depgraph.py:7509-7511).
        "--autounmask-license=y",
        // create_depgraph_params.py:120, read by _merge_order_bias
        // (depgraph.py:9322) and _serialize_tasks (:10112-10118).
        "--implicit-system-deps=n",
        // _display_autounmask's check_if_latest atoms (depgraph.py:
        // 10864-10876, 10913-10921).
        "--autounmask-unrestricted-atoms=y",
    ];
    for option in wired {
        let output =
            session.dispatch(&diverge::parse(["--pretend", option, "=app-misc/a-1"]).unwrap());
        assert!(!output.contains("not yet wired"), "{option}: {output}");
    }

    let misuse = session.dispatch(
        &diverge::parse(["--pretend", "--sync-submodule=news", "=app-misc/a-1"]).unwrap(),
    );
    assert!(misuse.contains("only valid with --sync"), "{misuse}");

    let package_moves =
        diverge::parse(["--pretend", "--package-moves=n", "=app-misc/a-1"]).unwrap();
    assert!(!session.dispatch(&package_moves).contains("not yet wired"));

    let display = diverge::parse([
        "--pretend",
        "--tree",
        "--columns",
        "--verbose",
        "=app-misc/a-1",
    ])
    .unwrap();
    assert!(!session.dispatch(&display).contains("not yet wired"));
}

#[test]
fn config_protect_if_modified_combines_replaced_package_contents() {
    let root = tempfile::tempdir().unwrap();
    write(&root.path().join("etc/one.conf"), "installed one\n");
    write(&root.path().join("etc/two.conf"), "installed two\n");
    let metadata = PackageMetadata {
        slot: Some("0".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    };
    let vdb = diverge::vardb::vdb_path(root.path());
    diverge::vardb::record_install(
        &vdb,
        "app-misc/a-1",
        &metadata,
        &[ContentEntry::File {
            path: "etc/one.conf".to_string(),
            protected: false,
        }],
    )
    .unwrap();
    diverge::vardb::record_install(
        &vdb,
        "app-misc/a-2",
        &metadata,
        &[ContentEntry::File {
            path: "etc/two.conf".to_string(),
            protected: false,
        }],
    )
    .unwrap();
    write(&root.path().join("etc/two.conf"), "local edit\n");

    let image = root.path().join("image");
    write(&image.join("etc/one.conf"), "new one\n");
    write(&image.join("etc/two.conf"), "new two\n");
    let mut available = PackageDb::new();
    available.insert("app-misc/a-3", metadata.clone());
    let mut installed = PackageDb::new();
    installed.insert("app-misc/a-1", metadata.clone());
    installed.insert("app-misc/a-2", metadata);
    let session = Session {
        config_root: root.path().to_path_buf(),
        eroot: root.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [
            ("ARCH".to_string(), "amd64".to_string()),
            ("CONFIG_PROTECT".to_string(), "/etc".to_string()),
            (
                "FEATURES".to_string(),
                "config-protect-if-modified".to_string(),
            ),
        ]
        .into_iter()
        .collect(),
        available,
        installed,
        profile: None,
        repos: Vec::new(),
    };

    session.install_image("app-misc/a-3", &image, true).unwrap();

    assert_eq!(
        fs::read_to_string(root.path().join("etc/one.conf")).unwrap(),
        "new one\n"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("etc/two.conf")).unwrap(),
        "local edit\n"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("etc/._cfg0000_two.conf")).unwrap(),
        "new two\n"
    );
    assert!(!root.path().join("etc/._cfg0000_one.conf").exists());
    assert!(!vdb.join("app-misc/a-1").exists());
    assert!(!vdb.join("app-misc/a-2").exists());
    assert!(vdb.join("app-misc/a-3").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn session_xattr_feature_copies_attributes_and_honors_exact_exclusions() {
    use diverge::xattr::{self, SymlinkMode};

    let root = tempfile::tempdir().unwrap();
    let image = root.path().join("image");
    let source = image.join("usr/bin/a");
    write(&source, "payload\n");
    if xattr::set(&source, "user.diverge-kept", b"kept", SymlinkMode::Follow).is_err() {
        return;
    }
    xattr::set(
        &source,
        "user.diverge-excluded",
        b"excluded",
        SymlinkMode::Follow,
    )
    .unwrap();
    let mut session = session(root.path(), &["app-misc/a-1"]);
    session
        .variables
        .insert("FEATURES".to_string(), "xattr".to_string());
    session.variables.insert(
        "PORTAGE_XATTR_EXCLUDE".to_string(),
        "user.diverge-excluded".to_string(),
    );

    session.install_image("app-misc/a-1", &image, true).unwrap();

    let installed = root.path().join("usr/bin/a");
    assert_eq!(
        xattr::get(&installed, "user.diverge-kept", SymlinkMode::Follow).unwrap(),
        b"kept"
    );
    assert!(xattr::get(&installed, "user.diverge-excluded", SymlinkMode::Follow).is_err());
}

#[test]
fn profile_soname_provided_is_wired_into_session_resolution() {
    let root = tempfile::tempdir().unwrap();
    let profile_dir = root.path().join("profile");
    write(
        &profile_dir.join("soname.provided"),
        "x86_64 libprovided.so.1\n",
    );
    let profile = diverge::profile::StackedProfile::from_dir(&profile_dir).unwrap();
    let mut metadata = PackageMetadata {
        slot: Some("0".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    };
    metadata.deps.insert(
        "REQUIRES".to_string(),
        "x86_64: libprovided.so.1".to_string(),
    );
    let mut available = PackageDb::new();
    available.insert("app-misc/consumer-1", metadata);
    let session = Session {
        config_root: root.path().to_path_buf(),
        eroot: root.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed: PackageDb::new(),
        profile: Some(profile),
        repos: Vec::new(),
    };
    let request = diverge::parse(["--ignore-soname-deps=n", "=app-misc/consumer-1"]).unwrap();

    let outcome = session.resolve(&request);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/consumer-1"]);
}

#[test]
fn sync_applies_ordered_package_moves_unless_disabled() {
    let enabled = sync_move_fixture(false);
    assert!(
        enabled
            .output
            .contains("Applied 3 global update command(s)")
    );
    assert!(
        enabled
            .root
            .path()
            .join("var/db/pkg/app-misc/new-1")
            .is_dir()
    );
    assert_eq!(
        fs::read_to_string(enabled.root.path().join("var/db/pkg/app-misc/new-1/SLOT")).unwrap(),
        "1\n"
    );

    let disabled = sync_move_fixture(true);
    assert!(!disabled.output.contains("Applied"));
    assert!(
        disabled
            .root
            .path()
            .join("var/db/pkg/app-misc/old-1")
            .is_dir()
    );
    assert!(
        !disabled
            .root
            .path()
            .join("var/db/pkg/app-misc/new-1")
            .exists()
    );
}

#[test]
fn pretend_does_not_apply_global_package_moves() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    write(
        &repo.join("profiles/updates/10-move"),
        "move app-misc/old app-misc/new\n",
    );
    let metadata = PackageMetadata {
        slot: Some("0".to_string()),
        repo: Some("gentoo".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    };
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root.path()),
        "app-misc/old-1",
        &metadata,
        &[],
    )
    .unwrap();
    let mut session = Session::load(root.path(), root.path()).unwrap();
    session.available.insert("app-misc/old-1", metadata);
    session.repos = vec![diverge::session::RepoConfig {
        name: "gentoo".to_string(),
        aliases: Vec::new(),
        masters: Vec::new(),
        location: repo,
        sync_type: None,
        sync_uri: None,
        auto_sync: true,
        sync_openpgp_key_path: None,
        sync_hooks_only_on_change: false,
    }];

    let output = session.dispatch(&diverge::parse(["--pretend", "app-misc/old"]).unwrap());

    assert!(!output.contains("Global update error"), "{output}");
    assert!(!output.contains("Applied 1 global update"), "{output}");
    assert!(root.path().join("var/db/pkg/app-misc/old-1").is_dir());
    assert!(!root.path().join("var/db/pkg/app-misc/new-1").exists());
}

#[test]
fn sync_skips_package_moves_at_root_without_counting_a_sync_failure() {
    let _lock = MAKEFLAGS_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _allow_root = EnvVar::remove("DIVERGE_ALLOW_ROOT");
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    write(
        &repo.join("profiles/updates/10-move"),
        "move app-misc/old app-misc/new\n",
    );
    let session = Session {
        config_root: root.path().to_path_buf(),
        eroot: PathBuf::from("/"),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: HashMap::new(),
        available: PackageDb::new(),
        installed: PackageDb::new(),
        profile: None,
        repos: vec![diverge::session::RepoConfig {
            name: "gentoo".to_string(),
            aliases: Vec::new(),
            masters: Vec::new(),
            location: repo,
            sync_type: Some("local".to_string()),
            sync_uri: Some("unused".to_string()),
            auto_sync: true,
            sync_openpgp_key_path: None,
            sync_hooks_only_on_change: false,
        }],
    };

    let output = session.sync_action(&mut SuccessfulSync);

    assert!(
        output.contains("Global package updates skipped"),
        "{output}"
    );
    assert!(output.contains("1 synced, 0 failed"), "{output}");
}

struct SuccessfulSync;

impl diverge::sync::SyncBackend for SuccessfulSync {
    fn sync(
        &mut self,
        _config: &diverge::sync::SyncConfig,
    ) -> Result<diverge::sync::SyncOutcome, diverge::sync::SyncError> {
        Ok(diverge::sync::SyncOutcome {
            updated: false,
            changed_files: Vec::new(),
        })
    }
}

struct SyncMoveResult {
    root: tempfile::TempDir,
    output: String,
}

fn sync_move_fixture(disabled: bool) -> SyncMoveResult {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("var/db/repos/gentoo");
    write(&source.join("profiles/repo_name"), "gentoo\n");
    write(
        &source.join("profiles/updates/10-first"),
        "move app-misc/old app-misc/middle\n",
    );
    write(
        &source.join("profiles/updates/20-second"),
        "move app-misc/middle app-misc/new\nslotmove app-misc/new 0 1\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\nsync-type = local\nsync-uri = {}\n",
            destination.display(),
            source.display()
        ),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );
    let metadata = PackageMetadata {
        slot: Some("0".to_string()),
        repo: Some("gentoo".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    };
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root.path()),
        "app-misc/old-1",
        &metadata,
        &[],
    )
    .unwrap();
    let session = Session::load(root.path(), root.path()).unwrap();
    let request = if disabled {
        diverge::parse(["--sync", "--package-moves=n"]).unwrap()
    } else {
        diverge::parse(["--sync"]).unwrap()
    };
    let output = session.dispatch(&request);
    assert!(
        output.contains("Action: sync for repo: gentoo, returned code = 0\n"),
        "{output}"
    );
    SyncMoveResult { root, output }
}

fn session(root: &Path, cpvs: &[&str]) -> Session {
    let mut available = PackageDb::new();
    for cpv in cpvs {
        available.insert(
            *cpv,
            PackageMetadata {
                slot: Some("0".to_string()),
                repo: Some("gentoo".to_string()),
                eapi: Some("8".to_string()),
                keywords: vec!["amd64".to_string()],
                ..PackageMetadata::default()
            },
        );
    }
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    }
}

fn images(root: &Path, cpvs: &[&str]) -> HashMap<String, PathBuf> {
    cpvs.iter()
        .map(|cpv| {
            let image = root.join("images").join(cpv);
            let pf = cpv.rsplit_once('/').unwrap().1;
            write(
                &image.join("usr/share/session").join(pf),
                &format!("{cpv}\n"),
            );
            ((*cpv).to_string(), image)
        })
        .collect()
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

struct EnvVar {
    name: &'static str,
    previous: Option<OsString>,
}

impl EnvVar {
    fn set(name: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(name);
        unsafe { std::env::set_var(name, value) };
        Self { name, previous }
    }

    fn remove(name: &'static str) -> Self {
        let previous = std::env::var_os(name);
        unsafe { std::env::remove_var(name) };
        Self { name, previous }
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        if let Some(value) = &self.previous {
            unsafe { std::env::set_var(self.name, value) };
        } else {
            unsafe { std::env::remove_var(self.name) };
        }
    }
}
