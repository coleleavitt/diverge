//! Common install and removal lifecycle behavior.
//!
//! References:
//! - `research/portage/lib/portage/dbapi/vartree.py::dblink.unmerge`
//! - `research/portage/lib/portage/dbapi/vartree.py::dblink.merge`

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::{ContentEntry, Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::{PostTransactionCommand, PostTransactionCommandRunner, Session};

const CPV: &str = "app-misc/lifecycle-1";
const INSTALLED_PATH: &str = "usr/lib/liblifecycle.so";

fn write(path: &Path, value: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, value).expect("write fixture");
}

fn package_metadata(defined_phases: &str) -> PackageMetadata {
    let deps = if defined_phases.is_empty() {
        BTreeMap::new()
    } else {
        BTreeMap::from([("DEFINED_PHASES".to_string(), defined_phases.to_string())])
    };
    PackageMetadata {
        slot: Some("0".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        deps,
        ..PackageMetadata::default()
    }
}

fn installed_fixture(defined_phases: &str, with_ebuild: bool) -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(&root.join(INSTALLED_PATH), CPV);
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        CPV,
        &package_metadata(defined_phases),
        &[ContentEntry::File {
            path: INSTALLED_PATH.to_string(),
            protected: false,
        }],
    )
    .expect("record install");
    if with_ebuild {
        write(
            &root.join("var/db/pkg/app-misc/lifecycle-1/lifecycle-1.ebuild"),
            "EAPI=8\n",
        );
    }
    write(&root.join("etc/env.d/00lifecycle"), "PATH=/usr/bin\n");
    write(&root.join("etc/ld.so.conf"), "/usr/lib\n");
    write(
        &root.join("usr/share/info/lifecycle.info"),
        "INFO-DIR-SECTION Test\n",
    );
    temp
}

struct RemovalSpawner {
    root: PathBuf,
    fail: Option<Phase>,
    events: Rc<RefCell<Vec<String>>>,
}

impl PhaseSpawner for RemovalSpawner {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        let vdb = self.root.join("var/db/pkg/app-misc/lifecycle-1");
        match phase {
            Phase::PkgPrerm => {
                assert!(self.root.join(INSTALLED_PATH).is_file());
                assert!(vdb.is_dir());
            }
            Phase::PkgPostrm => {
                assert!(!self.root.join(INSTALLED_PATH).exists());
                assert!(!vdb.exists());
            }
            other => panic!("unexpected removal phase: {other:?}"),
        }
        assert_eq!(env.get("EAPI").map(String::as_str), Some("8"));
        assert_eq!(env.get("ROOT").map(Path::new), Some(self.root.as_path()));
        assert!(
            env.get("EBUILD")
                .is_some_and(|path| Path::new(path).is_file())
        );
        self.events.borrow_mut().push(phase.func_name().to_string());
        PhaseOutcome {
            exit_code: None,
            phase,
            success: self.fail != Some(phase),
            message: (self.fail == Some(phase)).then(|| "fixture failure".to_string()),
        }
    }
}

struct RecordingCommands {
    root: PathBuf,
    expect_installed: bool,
    events: Rc<RefCell<Vec<String>>>,
}

impl PostTransactionCommandRunner for RecordingCommands {
    fn run(&mut self, command: &PostTransactionCommand) -> Result<(), String> {
        assert_eq!(
            self.root.join("var/db/pkg/app-misc/lifecycle-1").is_dir(),
            self.expect_installed
        );
        let program = command
            .program
            .file_name()
            .expect("program")
            .to_string_lossy()
            .into_owned();
        match program.as_str() {
            // Only EROOT/sbin/ldconfig runs (with -X -r ROOT); env-update is
            // native and leaves its files in EROOT/etc instead.
            "ldconfig" => {
                assert_eq!(command.program, self.root.join("sbin/ldconfig"));
                assert_eq!(command.args[..2], ["-X", "-r"]);
                assert_eq!(command.args[2], self.root.as_os_str());
            }
            "install-info" => {
                assert!(
                    command.args[0].to_string_lossy().contains(
                        self.root
                            .join("usr/share/info/dir")
                            .to_string_lossy()
                            .as_ref()
                    )
                );
                assert_eq!(
                    Path::new(&command.args[1]),
                    self.root.join("usr/share/info/lifecycle.info")
                );
            }
            other => panic!("unexpected post-transaction command: {other}"),
        }
        self.events.borrow_mut().push(program);
        Ok(())
    }
}

#[test]
fn unmerge_orders_prerm_removal_postrm_and_root_scoped_hooks() {
    let temp = installed_fixture("prerm postrm", true);
    let root = temp.path();
    let session = Session::load(root, root).expect("session");
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut phases = RemovalSpawner {
        root: root.to_path_buf(),
        fail: None,
        events: Rc::clone(&events),
    };
    let mut commands = RecordingCommands {
        root: root.to_path_buf(),
        expect_installed: false,
        events: Rc::clone(&events),
    };

    let removed = session
        .unmerge_action_with_lifecycle(
            &["app-misc/lifecycle".to_string()],
            &mut phases,
            &mut commands,
        )
        .expect("unmerge");

    assert_eq!(removed, [CPV]);
    assert_eq!(
        *events.borrow(),
        ["pkg_prerm", "pkg_postrm", "install-info"]
    );
    // env-update (portage/util/env_update.py) ran after the removal.
    assert!(root.join("etc/profile.env").is_file());
    assert!(root.join("etc/ld.so.conf").is_file());
}

#[test]
fn clean_prune_and_depclean_use_the_same_installed_lifecycle() {
    for action in ["clean", "prune", "depclean"] {
        let temp = installed_fixture("prerm postrm", true);
        let root = temp.path();
        if action == "prune" {
            diverge::vardb::record_install(
                &diverge::vardb::vdb_path(root),
                "app-misc/lifecycle-2",
                &package_metadata(""),
                &[],
            )
            .expect("newer installed version");
        }
        let session = Session::load(root, root).expect("session");
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut phases = RemovalSpawner {
            root: root.to_path_buf(),
            fail: None,
            events: Rc::clone(&events),
        };
        let mut commands = RecordingCommands {
            root: root.to_path_buf(),
            expect_installed: false,
            events: Rc::new(RefCell::new(Vec::new())),
        };

        let removed = match action {
            "clean" => session.clean_action_with_lifecycle(&mut phases, &mut commands),
            "prune" => session.prune_action_with_lifecycle(&mut phases, &mut commands),
            "depclean" => session.depclean_action_with_lifecycle(
                &EmergeRequest::parse(["--depclean"]).expect("request"),
                &mut phases,
                &mut commands,
            ),
            _ => unreachable!(),
        }
        .unwrap_or_else(|error| panic!("{action}: {error}"));

        assert_eq!(removed, [CPV], "{action}");
        assert_eq!(*events.borrow(), ["pkg_prerm", "pkg_postrm"], "{action}");
    }
}

#[test]
fn prerm_failure_aborts_before_filesystem_or_vdb_removal() {
    let temp = installed_fixture("prerm postrm", true);
    let root = temp.path();
    let session = Session::load(root, root).expect("session");
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut phases = RemovalSpawner {
        root: root.to_path_buf(),
        fail: Some(Phase::PkgPrerm),
        events: Rc::clone(&events),
    };
    let mut commands = RecordingCommands {
        root: root.to_path_buf(),
        expect_installed: true,
        events: Rc::clone(&events),
    };

    let error = session
        .unmerge_action_with_lifecycle(
            &["app-misc/lifecycle".to_string()],
            &mut phases,
            &mut commands,
        )
        .expect_err("prerm must abort");

    assert!(
        error.to_string().contains("package was not removed"),
        "{error}"
    );
    assert!(root.join(INSTALLED_PATH).is_file());
    assert!(root.join("var/db/pkg/app-misc/lifecycle-1").is_dir());
    assert_eq!(*events.borrow(), ["pkg_prerm"]);
}

#[test]
fn postrm_failure_is_reported_after_removal_and_hooks_still_run() {
    let temp = installed_fixture("prerm postrm", true);
    let root = temp.path();
    let session = Session::load(root, root).expect("session");
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut phases = RemovalSpawner {
        root: root.to_path_buf(),
        fail: Some(Phase::PkgPostrm),
        events: Rc::clone(&events),
    };
    let mut commands = RecordingCommands {
        root: root.to_path_buf(),
        expect_installed: false,
        events: Rc::clone(&events),
    };

    let error = session
        .unmerge_action_with_lifecycle(
            &["app-misc/lifecycle".to_string()],
            &mut phases,
            &mut commands,
        )
        .expect_err("postrm failure is reported");

    assert!(error.to_string().contains("filesystem and VDB"), "{error}");
    assert!(error.to_string().contains("pkg_postrm failed"), "{error}");
    assert!(!root.join(INSTALLED_PATH).exists());
    assert!(!root.join("var/db/pkg/app-misc/lifecycle-1").exists());
    assert_eq!(
        events.borrow().last().map(String::as_str),
        Some("install-info")
    );
}

#[test]
fn removal_respects_defined_phases_and_missing_installed_ebuild() {
    for (defined, with_ebuild, expected) in [
        ("postrm", true, vec!["pkg_postrm"]),
        ("prerm postrm", false, Vec::new()),
    ] {
        let temp = installed_fixture(defined, with_ebuild);
        let root = temp.path();
        let session = Session::load(root, root).expect("session");
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut phases = RemovalSpawner {
            root: root.to_path_buf(),
            fail: None,
            events: Rc::clone(&events),
        };
        let mut commands = RecordingCommands {
            root: root.to_path_buf(),
            expect_installed: false,
            events: Rc::new(RefCell::new(Vec::new())),
        };

        session
            .unmerge_action_with_lifecycle(
                &["app-misc/lifecycle".to_string()],
                &mut phases,
                &mut commands,
            )
            .expect("unmerge");

        assert_eq!(*events.borrow(), expected);
    }
}

struct MergeSpawner {
    root: PathBuf,
    events: Rc<RefCell<Vec<String>>>,
}

impl PhaseSpawner for MergeSpawner {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        if phase == Phase::PkgPreinst {
            assert!(!self.root.join("usr/bin/lifecycle").exists());
            assert!(!self.root.join("var/db/pkg/app-misc/lifecycle-1").exists());
        } else if phase == Phase::PkgPostinst {
            assert!(self.root.join("usr/bin/lifecycle").is_file());
            assert!(self.root.join("var/db/pkg/app-misc/lifecycle-1").is_dir());
        }
        self.events.borrow_mut().push(phase.func_name().to_string());
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

#[test]
fn merge_orders_preinst_filesystem_postinst_then_hooks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let image = root.join("image");
    write(&image.join("usr/bin/lifecycle"), "installed");
    write(&image.join("etc/env.d/00lifecycle"), "PATH=/usr/bin\n");
    write(&image.join("etc/ld.so.conf"), "/usr/lib\n");
    write(
        &image.join("usr/share/info/lifecycle.info"),
        "INFO-DIR-SECTION Test\n",
    );
    let mut available = PackageDb::new();
    available.insert(CPV, package_metadata("preinst postinst"));
    let session = Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: BTreeMap::from([("ARCH".to_string(), "amd64".to_string())])
            .into_iter()
            .collect(),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };
    let request = EmergeRequest::parse(["app-misc/lifecycle"]).expect("request");
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut phases = MergeSpawner {
        root: root.to_path_buf(),
        events: Rc::clone(&events),
    };
    let mut commands = RecordingCommands {
        root: root.to_path_buf(),
        expect_installed: true,
        events: Rc::clone(&events),
    };

    let report = session
        .merge_action_with_post_transaction_runner(&request, &mut phases, &mut commands, |_| {
            Some(image.clone())
        })
        .expect("merge");

    assert_eq!(report.merged, [CPV]);
    let events = events.borrow();
    let preinst = events
        .iter()
        .position(|event| event == "pkg_preinst")
        .unwrap();
    let postinst = events
        .iter()
        .position(|event| event == "pkg_postinst")
        .unwrap();
    assert!(preinst < postinst, "{events:?}");
    // env-update (portage/util/env_update.py) ran after the merge.
    assert!(root.join("etc/profile.env").is_file());
}

#[test]
fn install_generates_soname_metadata_and_reload_preserves_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let build = root.join("var/tmp/portage/app-misc/lifecycle-1");
    let image = build.join("image");
    write(&image.join("usr/lib/liblifecycle.so.1"), "library");
    write(&image.join("usr/bin/lifecycle"), "binary");
    write(
        &build.join("build-info/NEEDED.ELF.2"),
        concat!(
            "X86_64;/usr/lib/liblifecycle.so.1;liblifecycle.so.1;;;x86_64\n",
            "X86_64;/usr/bin/lifecycle;;/usr/lib;liblifecycle.so.1,libc.so.6;x86_64\n",
        ),
    );
    let mut metadata = package_metadata("");
    metadata
        .deps
        .insert("PROVIDES".to_string(), "x86_64: stale.so".to_string());
    let mut available = PackageDb::new();
    available.insert(CPV, metadata);
    let session = Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: Default::default(),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };

    session.install_image(CPV, &image, true).expect("install");
    let reloaded = Session::load(root, root).expect("reload");
    let installed = reloaded
        .installed
        .metadata(CPV)
        .expect("installed metadata");

    assert_eq!(installed.raw("PROVIDES"), Some("x86_64: liblifecycle.so.1"));
    assert_eq!(installed.raw("REQUIRES"), Some("x86_64: libc.so.6"));
    assert_eq!(
        installed.provides().expect("parsed PROVIDES"),
        vec![diverge::dep::SonameAtom::new("x86_64", "liblifecycle.so.1",)]
    );
}
