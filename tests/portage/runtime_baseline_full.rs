//! Rust-applicable runtime baseline parity derived from:
//! - `research/portage/lib/portage/tests/lazyimport/test_lazy_import_portage_baseline.py`
//! - `research/portage/lib/portage/tests/lint/test_compile_modules.py`
//! - `research/portage/lib/portage/tests/lint/test_import_modules.py`
//! - `research/portage/lib/portage/tests/unicode/test_string_format.py`

use std::any::type_name;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use diverge::dep::DepError;
use diverge::runtime_baseline::{DependencyArg, LazyResult, UseFlagDisplay};

#[test]
fn lazy_result_initializes_once_and_caches_errors() {
    const THREADS: usize = 8;

    let lazy = Arc::new(LazyResult::<usize, String>::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(THREADS));
    let workers = (0..THREADS)
        .map(|_| {
            let lazy = Arc::clone(&lazy);
            let calls = Arc::clone(&calls);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                assert_eq!(
                    *lazy
                        .get_or_init(|| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            Ok(42)
                        })
                        .expect("initializer succeeds"),
                    42
                );
            })
        })
        .collect::<Vec<_>>();

    for worker in workers {
        worker.join().expect("worker did not panic");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let failed = LazyResult::<(), String>::new();
    assert_eq!(
        failed
            .get_or_init(|| Err("deterministic error ‘".to_string()))
            .expect_err("initializer fails"),
        "deterministic error ‘"
    );
    assert_eq!(
        failed
            .get_or_init(|| panic!("cached errors must not retry"))
            .expect_err("cached failure remains visible"),
        "deterministic error ‘"
    );
}

#[test]
fn baseline_process_defers_configuration_loading_until_runtime_use() {
    // Source:
    // research/portage/lib/portage/tests/lazyimport/test_lazy_import_portage_baseline.py
    // Rust has no runtime module-import graph. A fresh process with --help is
    // the corresponding baseline: it must not initialize configuration state.
    let root = tempfile::tempdir().unwrap();
    let not_a_directory = root.path().join("not-a-directory");
    std::fs::write(&not_a_directory, b"sentinel").unwrap();

    let baseline = Command::new(env!("CARGO_BIN_EXE_diverge"))
        .arg("--help")
        .env("PORTAGE_CONFIGROOT", &not_a_directory)
        .env("ROOT", &not_a_directory)
        .output()
        .unwrap();
    assert!(
        baseline.status.success(),
        "{}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    assert!(
        String::from_utf8_lossy(&baseline.stdout)
            .contains("emerge: command-line interface to the Portage system")
    );

    let runtime = Command::new(env!("CARGO_BIN_EXE_diverge"))
        .args(["--search", "portage"])
        .env("PORTAGE_CONFIGROOT", &not_a_directory)
        .env("ROOT", &not_a_directory)
        .output()
        .unwrap();
    assert!(!runtime.status.success());
    assert!(
        String::from_utf8_lossy(&runtime.stderr).contains("configuration root is not a directory"),
        "{}",
        String::from_utf8_lossy(&runtime.stderr)
    );
}

#[test]
fn public_library_and_binary_module_surface_compiles() {
    let public_types = [
        type_name::<diverge::atom::Atom>(),
        type_name::<diverge::binrepo::BinRepo>(),
        type_name::<diverge::cli::EmergeRequest>(),
        type_name::<diverge::color::ColorMode>(),
        type_name::<diverge::config::PortageModulesFile>(),
        type_name::<diverge::dbapi::PackageDb>(),
        type_name::<diverge::dep::Dep>(),
        type_name::<diverge::depgraph::ResolveOutcome>(),
        type_name::<diverge::digraph::Digraph<String>>(),
        type_name::<diverge::dynlibs::DynlibError>(),
        type_name::<diverge::executor::Phase>(),
        type_name::<diverge::file_copy::CopyResult>(),
        type_name::<diverge::gpkg::Gpkg>(),
        type_name::<diverge::manifest::Manifest>(),
        type_name::<diverge::matching::Candidate>(),
        type_name::<diverge::news::NewsItem>(),
        type_name::<diverge::preserved_libs::PreservedLibsRegistry>(),
        type_name::<diverge::profile::ProfileStack>(),
        type_name::<diverge::repository::Repository>(),
        type_name::<diverge::resolver::ResolverFixture>(),
        type_name::<diverge::runtime_baseline::LazyResult<(), ()>>(),
        type_name::<diverge::session::Session>(),
        type_name::<diverge::sets::SetRegistry>(),
        type_name::<diverge::socks5::Socks5ProxyManager>(),
        type_name::<diverge::sync::SyncOptions>(),
        type_name::<diverge::tbz2::Tbz2>(),
        type_name::<diverge::update::UpdateCommand>(),
        type_name::<diverge::util::InstallMask>(),
        type_name::<diverge::vardb::VardbError>(),
        type_name::<diverge::version::Version<'static>>(),
        type_name::<diverge::xattr::SymlinkMode>(),
        type_name::<diverge::xpak::XpakError>(),
    ];
    assert!(
        public_types
            .iter()
            .all(|name| name.starts_with("diverge::"))
    );

    #[cfg(unix)]
    let executor_types = [
        type_name::<diverge::executor::async_function::AsyncFunction<()>>(),
        type_name::<diverge::executor::cancellation::CancellationToken>(),
        type_name::<diverge::executor::config_protect::ConfigProtect>(),
        type_name::<diverge::executor::ebuild_ipc::EbuildIpcError>(),
        type_name::<diverge::executor::ebuild_sh::EbuildSpawner>(),
        type_name::<diverge::executor::event_loop::LoopError>(),
        type_name::<diverge::executor::fetch::Source>(),
        type_name::<diverge::executor::jobserver::Jobserver>(),
        type_name::<diverge::executor::locks::AdvisoryLock>(),
        type_name::<diverge::executor::merge::MergeResult>(),
        type_name::<diverge::executor::mtimedb::MtimeDb>(),
        type_name::<diverge::executor::phase::Phase>(),
        type_name::<diverge::executor::scheduler::ScheduleResult>(),
        type_name::<diverge::executor::spawn::SpawnCommand>(),
        type_name::<diverge::executor::unmerge::UnmergeResult>(),
    ];
    #[cfg(unix)]
    assert!(
        executor_types
            .iter()
            .all(|name| name.starts_with("diverge::"))
    );

    assert!(std::path::Path::new(env!("CARGO_BIN_EXE_diverge")).is_file());
}

#[test]
fn dependency_errors_and_use_flags_format_utf8_without_loss() {
    for value in ["‘", "’"] {
        assert_eq!(DependencyArg::new(value).to_string(), value);
        assert_eq!(DepError(value.to_string()).to_string(), value);

        for enabled in [true, false] {
            for forced in [true, false] {
                let expected = match (enabled, forced) {
                    (true, true) => format!("({value})"),
                    (true, false) => value.to_string(),
                    (false, true) => format!("(-{value})"),
                    (false, false) => format!("-{value}"),
                };
                assert_eq!(
                    UseFlagDisplay::new(value, enabled, forced).to_string(),
                    expected
                );
            }
        }
    }
}
