//! End-to-end emerge action ports for the remaining upstream integration rows.
//!
//! References:
//! - `research/portage/lib/portage/tests/emerge/test_actions.py`
//! - `research/portage/lib/portage/tests/emerge/test_emerge_blocker_file_collision.py`
//! - `research/portage/lib/portage/tests/emerge/test_emerge_slot_abi.py`
//! - `research/portage/lib/portage/tests/emerge/test_global_updates.py`
//! - `research/portage/lib/portage/tests/emerge/test_libc_dep_inject.py`
//! - `research/portage/lib/portage/tests/resolver/test_world_warning.py`

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::{ContentEntry, Phase, PhaseOutcome, PhaseSpawner};
use diverge::profile::StackedProfile;
use diverge::session::{RepoConfig, Session};
use diverge::tbz2::{Tbz2, Tbz2Compression};

fn metadata(
    slot: &str,
    sub_slot: Option<&str>,
    repo: Option<&str>,
    deps: &[(&str, &str)],
) -> PackageMetadata {
    PackageMetadata {
        slot: Some(slot.to_string()),
        sub_slot: sub_slot.map(str::to_string),
        repo: repo.map(str::to_string),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        deps: deps
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect(),
        ..PackageMetadata::default()
    }
}

fn write(path: &Path, value: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, value).unwrap();
}

fn session(
    root: &Path,
    available: PackageDb,
    installed: PackageDb,
    variables: HashMap<String, String>,
) -> Session {
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables,
        available,
        installed,
        profile: None,
        repos: Vec::new(),
    }
}

#[test]
fn actions_report_the_realized_libc_and_signal_dispatch_failures() {
    let root = tempfile::tempdir().unwrap();
    let mut installed = PackageDb::new();
    installed.insert(
        "virtual/libc-1",
        metadata("0", None, None, &[("RDEPEND", "sys-libs/musl")]),
    );
    installed.insert("sys-libs/musl-1.2.3", metadata("0", None, None, &[]));
    let session = session(root.path(), PackageDb::new(), installed, HashMap::new());

    let info = session.dispatch(&diverge::parse(["--info"]).unwrap());
    assert!(info.contains("LIBC=musl-1.2.3"), "{info}");

    let failed = session.dispatch(&diverge::parse(["--pretend", "missing/package"]).unwrap());
    assert!(
        failed.contains("there are no ebuilds to satisfy"),
        "{failed}"
    );
    assert!(
        session
            .resolve(&diverge::parse(["missing/package"]).unwrap())
            .error
            .is_some()
    );
}

#[test]
fn blocker_replacement_allows_its_collision_but_other_collisions_are_atomic_for_vdb_and_world() {
    let root = tempfile::tempdir().unwrap();
    write(&root.path().join("usr/lib/file-collision"), "A\n");
    write(&root.path().join("var/lib/portage/world"), "dev-libs/A\n");
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root.path()),
        "dev-libs/A-1",
        &metadata("0", None, None, &[]),
        &[ContentEntry::File {
            path: "usr/lib/file-collision".to_string(),
            protected: false,
        }],
    )
    .unwrap();

    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/B-1",
        metadata("0", None, None, &[("RDEPEND", "!dev-libs/A")]),
    );
    available.insert("dev-libs/C-1", metadata("0", None, None, &[]));
    let installed = diverge::vardb::load(diverge::vardb::vdb_path(root.path())).unwrap();
    let session = session(root.path(), available, installed, HashMap::new());
    let image_b = root.path().join("image-b");
    write(&image_b.join("usr/lib/file-collision"), "B\n");

    session
        .install_image("dev-libs/B-1", &image_b, true)
        .expect("declared blocker owns the colliding path");

    assert_eq!(
        fs::read_to_string(root.path().join("usr/lib/file-collision")).unwrap(),
        "B\n"
    );
    assert!(!root.path().join("var/db/pkg/dev-libs/A-1").exists());
    assert!(root.path().join("var/db/pkg/dev-libs/B-1").is_dir());
    assert_eq!(
        fs::read_to_string(root.path().join("var/lib/portage/world")).unwrap(),
        "dev-libs/A\n"
    );

    let reloaded = Session {
        installed: diverge::vardb::load(diverge::vardb::vdb_path(root.path())).unwrap(),
        ..session
    };
    let image_c = root.path().join("image-c");
    write(&image_c.join("usr/lib/file-collision"), "C\n");
    let world_before = fs::read(root.path().join("var/lib/portage/world")).unwrap();

    let error = reloaded
        .install_image("dev-libs/C-1", &image_c, false)
        .expect_err("an unrelated owner must still collide");

    assert!(error.to_string().contains("collision"), "{error}");
    assert_eq!(
        fs::read_to_string(root.path().join("usr/lib/file-collision")).unwrap(),
        "B\n"
    );
    assert!(root.path().join("var/db/pkg/dev-libs/B-1").is_dir());
    assert!(!root.path().join("var/db/pkg/dev-libs/C-1").exists());
    assert_eq!(
        fs::read(root.path().join("var/lib/portage/world")).unwrap(),
        world_before
    );
}

struct SuccessfulSpawner;

impl PhaseSpawner for SuccessfulSpawner {
    fn run_phase(&mut self, phase: Phase, _environment: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

#[test]
fn slot_abi_rebuild_records_the_provider_subslot_selected_by_the_resolver() {
    let root = tempfile::tempdir().unwrap();
    for (cpv, package) in [
        ("dev-libs/glib-1.2.10", metadata("1", None, None, &[])),
        (
            "dev-libs/glib-2.30.2",
            metadata("2", Some("2.30"), None, &[]),
        ),
        (
            "dev-libs/dbus-glib-0.98",
            metadata(
                "0",
                None,
                None,
                &[
                    ("DEPEND", "dev-libs/glib:2/2.30="),
                    ("RDEPEND", "dev-libs/glib:2/2.30="),
                ],
            ),
        ),
    ] {
        diverge::vardb::record_install(&diverge::vardb::vdb_path(root.path()), cpv, &package, &[])
            .unwrap();
    }
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/glib-2.32.3",
        metadata("2", Some("2.32"), None, &[]),
    );
    available.insert(
        "dev-libs/dbus-glib-0.98",
        metadata(
            "0",
            None,
            None,
            &[
                ("DEPEND", "dev-libs/glib:2="),
                ("RDEPEND", "dev-libs/glib:2="),
            ],
        ),
    );
    let installed = diverge::vardb::load(diverge::vardb::vdb_path(root.path())).unwrap();
    // test_slot_abi.py's world: `_complete_graph` reaches dbus-glib.
    let world = root.path().join("var/lib/portage/world");
    fs::create_dir_all(world.parent().unwrap()).unwrap();
    fs::write(&world, "dev-libs/glib:1\ndev-libs/dbus-glib\n").unwrap();
    let session = session(root.path(), available, installed, HashMap::new());
    for cpv in ["dev-libs/glib-2.32.3", "dev-libs/dbus-glib-0.98"] {
        fs::create_dir_all(root.path().join("images").join(cpv)).unwrap();
    }
    let request = diverge::parse(["--oneshot", "dev-libs/glib"]).unwrap();
    assert_eq!(
        session.resolve(&request).mergelist,
        ["dev-libs/glib-2.32.3", "dev-libs/dbus-glib-0.98"]
    );

    let report = session
        .merge_action(&request, &mut SuccessfulSpawner, |cpv| {
            Some(root.path().join("images").join(cpv))
        })
        .unwrap();

    assert_eq!(
        report.merged,
        ["dev-libs/glib-2.32.3", "dev-libs/dbus-glib-0.98"]
    );
    assert_eq!(
        fs::read_to_string(
            root.path()
                .join("var/db/pkg/dev-libs/dbus-glib-0.98/RDEPEND")
        )
        .unwrap(),
        "dev-libs/glib:2/2.32=\n"
    );
}

#[test]
fn global_updates_are_ordered_across_vdb_binpkg_dependencies_and_world() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    write(
        &repo.join("profiles/updates/10-first"),
        "move app-misc/old app-misc/middle\n",
    );
    write(
        &repo.join("profiles/updates/20-second"),
        "move app-misc/middle app-misc/new\nslotmove app-misc/new 0 1\n",
    );
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root.path()),
        "app-misc/old-1",
        &metadata("0", None, Some("gentoo"), &[]),
        &[],
    )
    .unwrap();
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root.path()),
        "app-misc/consumer-1",
        &metadata("0", None, Some("gentoo"), &[("RDEPEND", "app-misc/old:0")]),
        &[],
    )
    .unwrap();
    write(
        &root.path().join("var/lib/portage/world"),
        "app-misc/old:0\n",
    );
    let pkgdir = root.path().join("var/cache/binpkgs");
    let binpkg = write_xpak(&pkgdir, "app-misc/consumer-1", "gentoo", "app-misc/old:0");
    let mut session = Session::load(root.path(), root.path()).unwrap();
    session.repos = vec![RepoConfig {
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

    let output = session.dispatch(&diverge::parse(["--moo"]).unwrap());

    assert!(
        output.contains("Applied 3 global update command(s)"),
        "{output}"
    );
    assert!(root.path().join("var/db/pkg/app-misc/new-1").is_dir());
    assert_eq!(
        fs::read_to_string(root.path().join("var/db/pkg/app-misc/new-1/SLOT")).unwrap(),
        "1\n"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("var/db/pkg/app-misc/consumer-1/RDEPEND")).unwrap(),
        "app-misc/new:1\n"
    );
    let fresh = diverge::vardb::load(diverge::vardb::vdb_path(root.path())).unwrap();
    assert_eq!(
        fresh.match_str("app-misc/new:1").unwrap(),
        ["app-misc/new-1"]
    );
    assert_eq!(
        fresh
            .metadata("app-misc/new-1")
            .and_then(|metadata| metadata.repo.as_deref()),
        Some("gentoo")
    );
    assert_eq!(
        fs::read_to_string(root.path().join("var/lib/portage/world")).unwrap(),
        "app-misc/new:1\n"
    );
    let package = Tbz2::decode(&fs::read(binpkg).unwrap()).unwrap();
    assert_eq!(
        String::from_utf8(package.metadata["RDEPEND"].clone())
            .unwrap()
            .trim(),
        "app-misc/new:1"
    );
}

#[test]
fn libc_dependency_is_injected_only_for_elf_consumers_and_appends_to_rdepend() {
    let root = tempfile::tempdir().unwrap();
    for (cpv, package) in [
        ("sys-libs/glibc-2.38", metadata("0", None, None, &[])),
        (
            "virtual/libc-1",
            metadata("0", None, None, &[("RDEPEND", "sys-libs/glibc")]),
        ),
    ] {
        diverge::vardb::record_install(&diverge::vardb::vdb_path(root.path()), cpv, &package, &[])
            .unwrap();
    }
    let mut available = PackageDb::new();
    available.insert("dev-libs/A-1", metadata("0", None, None, &[]));
    available.insert("dev-libs/B-1", metadata("0", None, None, &[]));
    available.insert(
        "dev-libs/E-1",
        metadata("0", None, None, &[("RDEPEND", ">=dev-libs/D-1")]),
    );
    available.insert("sys-libs/glibc-2.38", metadata("0", None, None, &[]));
    let installed = diverge::vardb::load(diverge::vardb::vdb_path(root.path())).unwrap();
    let session = session(root.path(), available, installed, HashMap::new());

    for cpv in ["dev-libs/A-1", "dev-libs/E-1", "sys-libs/glibc-2.38"] {
        write(
            &root
                .path()
                .join("images")
                .join(cpv)
                .join("usr/bin")
                .join(cpv.replace('/', "-")),
            b"\x7fELFfixture",
        );
        session
            .install_image(cpv, &root.path().join("images").join(cpv), true)
            .unwrap();
    }
    write(
        &root.path().join("images/dev-libs/B-1/usr/share/doc/readme"),
        "not elf\n",
    );
    session
        .install_image(
            "dev-libs/B-1",
            &root.path().join("images/dev-libs/B-1"),
            true,
        )
        .unwrap();

    assert_eq!(
        fs::read_to_string(root.path().join("var/db/pkg/dev-libs/A-1/RDEPEND")).unwrap(),
        ">=sys-libs/glibc-2.38\n"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("var/db/pkg/dev-libs/E-1/RDEPEND")).unwrap(),
        ">=dev-libs/D-1 >=sys-libs/glibc-2.38\n"
    );
    assert!(!root.path().join("var/db/pkg/dev-libs/B-1/RDEPEND").exists());
    assert!(
        !root
            .path()
            .join("var/db/pkg/sys-libs/glibc-2.38/RDEPEND")
            .exists()
    );
}

#[test]
fn session_wires_fixlafiles_from_features() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("dev-libs/foo-1", metadata("0", None, None, &[]));
    let variables = HashMap::from([("FEATURES".to_string(), "fixlafiles".to_string())]);
    let session = session(root.path(), available, PackageDb::new(), variables);
    let image = root.path().join("image");
    write(
        &image.join("usr/lib64/libfoo.la"),
        "dependency_libs=' /usr/lib64/libbar.la -lc'\n",
    );

    session
        .install_image("dev-libs/foo-1", &image, true)
        .unwrap();

    assert_eq!(
        fs::read_to_string(root.path().join("usr/lib64/libfoo.la")).unwrap(),
        "dependency_libs=' -L/usr/lib64 -lbar -lc'\n"
    );
}

#[test]
fn session_persists_config_memory_and_uses_installed_contents_for_deleted_configs() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    write(&root.path().join("etc/app.conf"), "local\n");
    diverge::vardb::record_install(
        &vdb,
        "app-misc/config-1",
        &metadata("0", None, None, &[]),
        &[ContentEntry::RecordedFile {
            path: "etc/deleted.conf".to_string(),
            digest: diverge::manifest::checksum_str(b"old\n", "MD5").unwrap(),
            mtime: 0,
        }],
    )
    .unwrap();
    let mut available = PackageDb::new();
    available.insert("app-misc/config-2", metadata("0", None, None, &[]));
    available.insert("app-misc/config-3", metadata("0", None, None, &[]));
    let installed = diverge::vardb::load(&vdb).unwrap();
    let variables = HashMap::from([
        ("CONFIG_PROTECT".to_string(), "/etc".to_string()),
        ("FEATURES".to_string(), "protect-owned".to_string()),
    ]);
    let session = session(root.path(), available, installed, variables);
    let first = root.path().join("image-2");
    write(&first.join("etc/app.conf"), "package\n");
    write(&first.join("etc/deleted.conf"), "new\n");

    session
        .install_image("app-misc/config-2", &first, true)
        .unwrap();

    assert_eq!(
        fs::read_to_string(root.path().join("etc/._cfg0000_app.conf")).unwrap(),
        "package\n"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("etc/._cfg0000_deleted.conf")).unwrap(),
        "new\n"
    );
    let digest = diverge::manifest::checksum_str(b"package\n", "MD5").unwrap();
    assert_eq!(
        diverge::vardb::read_config_memory(&vdb).unwrap(),
        BTreeMap::from([
            ("etc/app.conf".to_string(), digest.clone()),
            (
                "etc/deleted.conf".to_string(),
                diverge::manifest::checksum_str(b"new\n", "MD5").unwrap(),
            ),
        ])
    );
    assert!(
        fs::read_to_string(root.path().join("var/lib/portage/config"))
            .unwrap()
            .contains(&format!("/etc/app.conf {digest}"))
    );

    fs::remove_file(root.path().join("etc/._cfg0000_app.conf")).unwrap();
    let second = root.path().join("image-3");
    write(&second.join("etc/app.conf"), "package\n");
    session
        .install_image("app-misc/config-3", &second, true)
        .unwrap();

    assert_eq!(
        fs::read_to_string(root.path().join("etc/app.conf")).unwrap(),
        "local\n"
    );
    assert!(!root.path().join("etc/._cfg0000_app.conf").exists());
}

#[test]
fn session_wires_collision_features_and_rolls_back_new_files_on_vdb_failure() {
    let root = tempfile::tempdir().unwrap();
    write(&root.path().join("usr/bin/tool"), "unowned\n");
    let mut available = PackageDb::new();
    available.insert("app-misc/tool-1", metadata("0", None, None, &[]));
    let image = root.path().join("tool-image");
    write(&image.join("usr/bin/tool"), "package\n");
    let collision_session = session(
        root.path(),
        available,
        PackageDb::new(),
        HashMap::from([("FEATURES".to_string(), "collision-protect".to_string())]),
    );

    let error = collision_session
        .install_image("app-misc/tool-1", &image, false)
        .expect_err("collision-protect must reject an unowned file");
    assert!(error.to_string().contains("collision"), "{error}");
    assert_eq!(
        fs::read_to_string(root.path().join("usr/bin/tool")).unwrap(),
        "unowned\n"
    );
    assert!(!root.path().join("var/db/pkg/app-misc/tool-1").exists());
    assert!(!root.path().join("var/lib/portage/world").exists());

    let rollback_root = tempfile::tempdir().unwrap();
    let mut invalid = metadata("0", None, None, &[]);
    invalid
        .deps
        .insert("unsafe-key".to_string(), "value".to_string());
    let mut available = PackageDb::new();
    available.insert("app-misc/rollback-1", invalid);
    let rollback_session = session(
        rollback_root.path(),
        available,
        PackageDb::new(),
        HashMap::new(),
    );
    let rollback_image = rollback_root.path().join("image");
    write(&rollback_image.join("usr/share/rollback/new"), "new\n");

    let error = rollback_session
        .install_image("app-misc/rollback-1", &rollback_image, false)
        .expect_err("unsafe VDB metadata must fail recording");

    assert!(
        error.to_string().contains("unsafe VDB metadata key"),
        "{error}"
    );
    assert!(!rollback_root.path().join("usr/share/rollback/new").exists());
    assert!(
        !rollback_root
            .path()
            .join("var/db/pkg/app-misc/rollback-1")
            .exists()
    );
    assert!(!rollback_root.path().join("var/lib/portage/world").exists());
}

#[cfg(unix)]
#[test]
fn vdb_fault_restores_replaced_bytes_modes_vdb_and_config_memory() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    write(&root.path().join("usr/bin/tool"), "old\n");
    fs::set_permissions(
        root.path().join("usr/bin/tool"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    write(&root.path().join("etc/app.conf"), "local\n");
    let old_metadata = metadata("0", None, None, &[]);
    diverge::vardb::record_install(
        &vdb,
        "app-misc/tool-1",
        &old_metadata,
        &[
            ContentEntry::File {
                path: "usr/bin/tool".to_string(),
                protected: false,
            },
            ContentEntry::RecordedFile {
                path: "etc/app.conf".to_string(),
                digest: diverge::manifest::checksum_str(b"package-old\n", "MD5").unwrap(),
                mtime: 0,
            },
        ],
    )
    .unwrap();
    let original_memory = BTreeMap::from([(
        "etc/app.conf".to_string(),
        diverge::manifest::checksum_str(b"remembered\n", "MD5").unwrap(),
    )]);
    diverge::vardb::write_config_memory(&vdb, &original_memory).unwrap();
    write(
        &root.path().join("var/lib/portage/world"),
        "app-misc/tool\n",
    );
    let old_contents = fs::read(vdb.join("app-misc/tool-1/CONTENTS")).unwrap();
    let old_slot = fs::read(vdb.join("app-misc/tool-1/SLOT")).unwrap();

    let mut invalid = metadata("0", None, None, &[]);
    invalid
        .deps
        .insert("unsafe-key".to_string(), "value".to_string());
    let mut available = PackageDb::new();
    available.insert("app-misc/tool-2", invalid);
    let installed = diverge::vardb::load(&vdb).unwrap();
    let session = session(
        root.path(),
        available,
        installed,
        HashMap::from([
            ("CONFIG_PROTECT".to_string(), "/etc".to_string()),
            ("FEATURES".to_string(), "protect-owned".to_string()),
        ]),
    );
    let image = root.path().join("image");
    write(&image.join("usr/bin/tool"), "new\n");
    fs::set_permissions(
        image.join("usr/bin/tool"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    write(&image.join("usr/bin/new-file"), "new\n");
    write(&image.join("etc/app.conf"), "package-new\n");

    let error = session
        .install_image("app-misc/tool-2", &image, false)
        .expect_err("VDB fault must abort the pending merge");

    assert!(
        error.to_string().contains("unsafe VDB metadata key"),
        "{error}"
    );
    assert_eq!(
        fs::read(root.path().join("usr/bin/tool")).unwrap(),
        b"old\n"
    );
    assert_eq!(
        fs::metadata(root.path().join("usr/bin/tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    assert!(!root.path().join("usr/bin/new-file").exists());
    assert!(!root.path().join("etc/._cfg0000_app.conf").exists());
    assert_eq!(
        fs::read(root.path().join("etc/app.conf")).unwrap(),
        b"local\n"
    );
    assert_eq!(
        fs::read(vdb.join("app-misc/tool-1/CONTENTS")).unwrap(),
        old_contents
    );
    assert_eq!(
        fs::read(vdb.join("app-misc/tool-1/SLOT")).unwrap(),
        old_slot
    );
    assert!(!vdb.join("app-misc/tool-2").exists());
    assert_eq!(
        diverge::vardb::read_config_memory(&vdb).unwrap(),
        original_memory
    );
    assert_eq!(
        fs::read_to_string(root.path().join("var/lib/portage/world")).unwrap(),
        "app-misc/tool\n"
    );
}

#[test]
fn unmerge_preserves_paths_owned_by_an_installed_package_that_remains() {
    let root = tempfile::tempdir().unwrap();
    let vdb = diverge::vardb::vdb_path(root.path());
    write(&root.path().join("usr/share/shared"), "shared\n");
    write(&root.path().join("usr/share/only-a"), "a\n");
    diverge::vardb::record_install(
        &vdb,
        "app-misc/a-1",
        &metadata("0", None, None, &[]),
        &[
            ContentEntry::File {
                path: "usr/share/shared".to_string(),
                protected: false,
            },
            ContentEntry::File {
                path: "usr/share/only-a".to_string(),
                protected: false,
            },
        ],
    )
    .unwrap();
    diverge::vardb::record_install(
        &vdb,
        "app-misc/b-1",
        &metadata("0", None, None, &[]),
        &[ContentEntry::File {
            path: "usr/share/shared".to_string(),
            protected: false,
        }],
    )
    .unwrap();
    let installed = diverge::vardb::load(&vdb).unwrap();
    let session = session(root.path(), PackageDb::new(), installed, HashMap::new());
    let contents = diverge::vardb::read_contents(&vdb, "app-misc/a-1");

    session.unmerge_package("app-misc/a-1", &contents).unwrap();

    assert_eq!(
        fs::read_to_string(root.path().join("usr/share/shared")).unwrap(),
        "shared\n"
    );
    assert!(!root.path().join("usr/share/only-a").exists());
    assert!(!vdb.join("app-misc/a-1").exists());
    assert!(vdb.join("app-misc/b-1").is_dir());
}

#[cfg(unix)]
#[test]
fn session_populates_build_identity_and_owns_standard_build_directories() {
    use std::os::unix::fs::MetadataExt;

    #[derive(Default)]
    struct RecordingSpawner {
        environments: Vec<BTreeMap<String, String>>,
    }

    impl PhaseSpawner for RecordingSpawner {
        fn run_phase(
            &mut self,
            phase: Phase,
            environment: &BTreeMap<String, String>,
        ) -> PhaseOutcome {
            self.environments.push(environment.clone());
            PhaseOutcome {
                exit_code: None,
                phase,
                success: true,
                message: None,
            }
        }
    }

    let root = tempfile::tempdir().unwrap();
    let owner = fs::metadata(root.path()).unwrap();
    let uid = owner.uid();
    let gid = owner.gid();
    let mut available = PackageDb::new();
    available.insert("app-misc/build-1", metadata("0", None, None, &[]));
    let session = session(
        root.path(),
        available,
        PackageDb::new(),
        HashMap::from([
            ("PORTAGE_BUILD_UID".to_string(), uid.to_string()),
            ("PORTAGE_BUILD_GID".to_string(), gid.to_string()),
        ]),
    );
    let image = root.path().join("image");
    write(&image.join("usr/share/build"), "built\n");
    let request = diverge::parse(["--oneshot", "=app-misc/build-1"]).unwrap();
    let mut spawner = RecordingSpawner::default();

    session
        .merge_action(&request, &mut spawner, |_| Some(image.clone()))
        .unwrap();

    assert!(!spawner.environments.is_empty());
    assert!(spawner.environments.iter().all(|environment| {
        environment.get("PORTAGE_BUILD_UID") == Some(&uid.to_string())
            && environment.get("PORTAGE_BUILD_GID") == Some(&gid.to_string())
    }));
    let build = root.path().join("var/tmp/portage/app-misc/build-1");
    for path in [build.clone(), build.join("work"), build.join("temp")] {
        let metadata = fs::metadata(path).unwrap();
        assert_eq!((metadata.uid(), metadata.gid()), (uid, gid));
    }
    assert!(!build.join("image").exists());
}

#[test]
fn session_selects_requested_build_id_across_multiple_binhosts() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("app-misc/binhost-1", metadata("0", None, None, &[]));
    let image_one = root.path().join("image-one");
    let image_two = root.path().join("image-two");
    write(&image_one.join("usr/share/binhost"), "host-one\n");
    write(&image_two.join("usr/share/binhost"), "host-two\n");

    let emit = |pkgdir: &str, image: &Path| {
        let emit_session = session(
            root.path(),
            available.clone(),
            PackageDb::new(),
            HashMap::from([
                ("ARCH".to_string(), "amd64".to_string()),
                ("PKGDIR".to_string(), pkgdir.to_string()),
                ("FEATURES".to_string(), "binpkg-multi-instance".to_string()),
                ("BINPKG_FORMAT".to_string(), "gpkg".to_string()),
            ]),
        );
        emit_session
            .merge_action(
                &diverge::parse(["--buildpkgonly", "=app-misc/binhost-1"]).unwrap(),
                &mut SuccessfulSpawner,
                |_| Some(image.to_path_buf()),
            )
            .unwrap();
    };
    emit("binhost-one", &image_one);
    emit("binhost-two", &image_one);
    emit("binhost-two", &image_two);

    write(
        &root.path().join("etc/portage/binrepos.conf"),
        format!(
            "[one]\nsync-uri = file://{}\npriority = 10\n\n[two]\nsync-uri = file://{}\npriority = 20\n",
            root.path().join("binhost-one").display(),
            root.path().join("binhost-two").display(),
        ),
    );
    let merge_session = session(
        root.path(),
        available,
        PackageDb::new(),
        HashMap::from([
            ("ARCH".to_string(), "amd64".to_string()),
            ("PKGDIR".to_string(), "var/cache/binpkgs".to_string()),
        ]),
    );
    let request = diverge::parse([
        "--getbinpkgonly=y",
        "--use-ebuild-visibility=y",
        "=app-misc/binhost-1-2",
    ])
    .unwrap();

    let report = merge_session
        .merge_action(&request, &mut SuccessfulSpawner, |_| None)
        .unwrap();

    assert_eq!(report.merged, ["app-misc/binhost-1"]);
    assert_eq!(
        fs::read_to_string(root.path().join("usr/share/binhost")).unwrap(),
        "host-two\n"
    );
    // Without PORTAGE_BINHOST the fetched package stays in the binhost's
    // own cache location (binrepo/config.py:161-168, bintree.getname).
    assert!(
        root.path()
            .join("var/cache/binhost/two/app-misc/binhost/binhost-1-2.gpkg.tar")
            .is_file()
    );
}

#[test]
fn security_set_expands_repository_glsas_and_persists_successful_advisories() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let glsa = repo.join("metadata/glsa");
    write(
        &glsa.join("glsa-202607-01.xml"),
        glsa_xml("202607-01", "app-misc/vulnerable", "2", "2"),
    );
    let mut available = PackageDb::new();
    available.insert(
        "app-misc/vulnerable-2",
        metadata("0", None, Some("gentoo"), &[]),
    );
    let mut installed = PackageDb::new();
    installed.insert(
        "app-misc/vulnerable-1",
        metadata("0", None, Some("gentoo"), &[]),
    );
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root.path()),
        "app-misc/vulnerable-1",
        installed.metadata("app-misc/vulnerable-1").unwrap(),
        &[],
    )
    .unwrap();
    let session = Session {
        repos: vec![RepoConfig {
            name: "gentoo".to_string(),
            aliases: Vec::new(),
            masters: Vec::new(),
            location: repo,
            sync_type: None,
            sync_uri: None,
            auto_sync: true,
            sync_openpgp_key_path: None,
            sync_hooks_only_on_change: false,
        }],
        ..session(root.path(), available, installed, HashMap::new())
    };
    let request = diverge::parse(["@security"]).unwrap();
    assert_eq!(
        session.resolve(&request).mergelist,
        ["app-misc/vulnerable-2"]
    );
    let image = root.path().join("image");
    fs::create_dir_all(&image).unwrap();

    let report = session
        .merge_action(&request, &mut SuccessfulSpawner, |_| Some(image.clone()))
        .unwrap();

    assert_eq!(report.merged, ["app-misc/vulnerable-2"]);
    assert_eq!(
        fs::read_to_string(root.path().join("var/lib/portage/glsa_injected")).unwrap(),
        "202607-01\n"
    );
    assert!(!root.path().join("var/lib/portage/world").exists());
    let reloaded = Session {
        installed: diverge::vardb::load(diverge::vardb::vdb_path(root.path())).unwrap(),
        ..session
    };
    assert!(reloaded.resolve(&request).mergelist.is_empty());
}

#[test]
fn profile_set_packages_are_clean_and_depclean_roots_without_redefining_system() {
    let root = tempfile::tempdir().unwrap();
    let keep = metadata("0", None, None, &[]);
    let drop = metadata("0", None, None, &[]);
    let mut installed = PackageDb::new();
    installed.insert("app-misc/keep-1", keep.clone());
    installed.insert("app-misc/drop-1", drop.clone());
    let mut available = PackageDb::new();
    available.insert("app-misc/keep-1", keep);
    available.insert("app-misc/drop-1", drop);
    let profile = StackedProfile {
        profile_set: vec!["app-misc/keep".to_string()],
        ..StackedProfile::default()
    };
    let session = Session {
        profile: Some(profile),
        ..session(root.path(), available, installed, HashMap::new())
    };
    let request = diverge::parse(["--depclean", "--pretend"]).unwrap();

    let preview = session.depclean_report(&request);
    assert!(!preview.contains("app-misc/keep-1"), "{preview}");
    assert!(preview.contains("app-misc/drop-1"), "{preview}");
    assert_eq!(session.clean_action().unwrap(), ["app-misc/drop-1"]);
    // No sets.conf in the root: SetConfig.getSets() is empty
    // (_emerge/actions.py:4111-4115, _sets/__init__.py load_default_config).
    assert_eq!(session.list_sets(), "");
}

#[test]
fn world_set_warns_for_missing_ebuilds_without_failing_resolution() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("var/lib/portage/world"),
        "app-misc/i-do-not-exist\n",
    );
    let mut installed = PackageDb::new();
    installed.insert("app-misc/i-do-not-exist-1", metadata("0", None, None, &[]));
    let session = session(root.path(), PackageDb::new(), installed, HashMap::new());
    let request = diverge::parse(["--pretend", "--update", "--deep", "@world"]).unwrap();

    let outcome = session.resolve(&request);
    assert_eq!(outcome.error, None);
    assert!(outcome.mergelist.is_empty());
    let output = session.pretend(&request);
    assert!(
        output.contains("!!! Problems have been detected with your world file"),
        "{output}"
    );
    assert!(
        output.contains("!!! Please run emaint --check world"),
        "{output}"
    );
    assert!(output.contains("app-misc/i-do-not-exist"), "{output}");
}

#[test]
fn world_set_warning_obeys_ebuild_reachability_and_explicit_excludes() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("var/lib/portage/world"),
        "app-misc/i-do-exist\n",
    );
    let mut available = PackageDb::new();
    available.insert("app-misc/i-do-exist-2", metadata("0", None, None, &[]));
    let mut installed = PackageDb::new();
    installed.insert("app-misc/i-do-exist-1", metadata("0", None, None, &[]));
    let session = session(root.path(), available, installed, HashMap::new());

    let update = diverge::parse(["--pretend", "--update", "--deep", "@world"]).unwrap();
    let output = session.pretend(&update);
    assert!(output.contains("app-misc/i-do-exist-2"), "{output}");
    assert!(!output.contains("Problems have been detected"), "{output}");
    assert!(!output.contains("masked or don't exist"), "{output}");

    let excluded = diverge::parse([
        "--pretend",
        "--update",
        "--deep",
        "--exclude",
        "app-misc/i-do-exist",
        "@world",
    ])
    .unwrap();
    let output = session.pretend(&excluded);
    // An empty merge list; without --verbose emerge prints no counters.
    assert!(!output.contains("[ebuild"), "{output}");
    assert!(!output.contains("Total:"), "{output}");
    assert!(!output.contains("Problems have been detected"), "{output}");
    assert!(!output.contains("masked or don't exist"), "{output}");

    let excluded = diverge::parse([
        "--pretend",
        "--verbose",
        "--update",
        "--deep",
        "--exclude",
        "app-misc/i-do-exist",
        "@world",
    ])
    .unwrap();
    let output = session.pretend(&excluded);
    // PackageCounters.__str__ for an empty merge list.
    assert!(
        output.contains("Total: 0 packages, Size of downloads: 0 KiB"),
        "{output}"
    );
    assert!(!output.contains("Problems have been detected"), "{output}");
    assert!(!output.contains("masked or don't exist"), "{output}");
}

#[test]
fn missing_ebuild_warning_is_limited_to_world_target_origins() {
    let root = tempfile::tempdir().unwrap();
    let mut installed = PackageDb::new();
    installed.insert("app-misc/i-do-not-exist-1", metadata("0", None, None, &[]));
    let session = session(root.path(), PackageDb::new(), installed, HashMap::new());

    let world = diverge::parse(["--pretend", "--update", "--deep", "@world"]).unwrap();
    let output = session.pretend(&world);
    assert!(!output.contains("Problems have been detected"), "{output}");
    assert!(!output.contains("masked or don't exist"), "{output}");

    let explicit = diverge::parse([
        "--pretend",
        "--update",
        "--deep",
        "app-misc/explicitly-missing",
    ])
    .unwrap();
    let output = session.pretend(&explicit);
    assert!(
        output.contains("there are no ebuilds to satisfy"),
        "{output}"
    );
    assert!(!output.contains("Problems have been detected"), "{output}");
}

#[test]
fn installed_dependency_without_ebuild_is_not_reported_as_a_world_entry() {
    let root = tempfile::tempdir().unwrap();
    write(&root.path().join("var/lib/portage/world"), "app-misc/foo\n");
    let mut available = PackageDb::new();
    available.insert(
        "app-misc/foo-1",
        metadata("0", None, None, &[("RDEPEND", "dev-libs/bar")]),
    );
    let mut installed = PackageDb::new();
    installed.insert(
        "app-misc/foo-1",
        metadata("0", None, None, &[("RDEPEND", "dev-libs/bar")]),
    );
    installed.insert("dev-libs/bar-1", metadata("0", None, None, &[]));
    let session = session(root.path(), available, installed, HashMap::new());
    let request = diverge::parse(["--pretend", "--update", "--deep", "@world"]).unwrap();

    let output = session.pretend(&request);
    assert!(!output.contains("Problems have been detected"), "{output}");
    assert!(!output.contains("masked or don't exist"), "{output}");
}

#[test]
fn missing_world_ebuild_warns_when_it_blocks_a_subslot_rebuild() {
    let root = tempfile::tempdir().unwrap();
    write(
        &root.path().join("var/lib/portage/world"),
        "app-misc/i-do-not-exist\napp-misc/bar\n",
    );
    let built_deps = [
        ("RDEPEND", "dev-libs/libfoo:0/1="),
        ("DEPEND", "dev-libs/libfoo:0/1="),
    ];
    let mut installed = PackageDb::new();
    installed.insert(
        "app-misc/i-do-not-exist-1",
        metadata("0", None, None, &built_deps),
    );
    installed.insert("app-misc/bar-1", metadata("0", None, None, &built_deps));
    installed.insert("dev-libs/libfoo-1", metadata("0", Some("1"), None, &[]));
    let mut available = PackageDb::new();
    available.insert(
        "app-misc/bar-1",
        metadata(
            "0",
            None,
            None,
            &[
                ("RDEPEND", "dev-libs/libfoo:="),
                ("DEPEND", "dev-libs/libfoo:="),
            ],
        ),
    );
    available.insert("dev-libs/libfoo-2", metadata("0", Some("2"), None, &[]));
    let session = session(root.path(), available, installed, HashMap::new());
    let request = diverge::parse(["--pretend", "--update", "--deep", "@world"]).unwrap();

    let outcome = session.resolve(&request);
    assert_eq!(outcome.error, None, "{:?}", outcome.error);
    assert!(outcome.mergelist.is_empty(), "{:?}", outcome.mergelist);
    let output = session.pretend(&request);
    assert!(
        output.contains("!!! Problems have been detected with your world file"),
        "{output}"
    );
    assert!(output.contains("app-misc/i-do-not-exist"), "{output}");
}

#[test]
fn session_wires_numeric_depth_and_update_if_installed() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/A-2",
        metadata("0", None, None, &[("RDEPEND", "dev-libs/B")]),
    );
    available.insert(
        "dev-libs/B-2",
        metadata("0", None, None, &[("RDEPEND", "dev-libs/C")]),
    );
    available.insert("dev-libs/C-2", metadata("0", None, None, &[]));
    available.insert("app-misc/uninstalled-1", metadata("0", None, None, &[]));
    let mut installed = PackageDb::new();
    installed.insert(
        "dev-libs/A-1",
        metadata("0", None, None, &[("RDEPEND", "dev-libs/B")]),
    );
    installed.insert(
        "dev-libs/B-1",
        metadata("0", None, None, &[("RDEPEND", "dev-libs/C")]),
    );
    installed.insert("dev-libs/C-1", metadata("0", None, None, &[]));
    let session = session(root.path(), available, installed, HashMap::new());

    let depth = diverge::parse(["--pretend", "--update", "--deep=1", "dev-libs/A"]).unwrap();
    let params = session.resolve_params(&depth);
    assert_eq!(params.depth, Some(1));
    assert!(!params.deep);
    assert_eq!(
        session.resolve(&depth).mergelist,
        ["dev-libs/B-2", "dev-libs/A-2"]
    );
    assert!(!session.pretend(&depth).contains("not yet wired"));

    let update_if_installed =
        diverge::parse(["--pretend", "--update-if-installed", "app-misc/uninstalled"]).unwrap();
    let params = session.resolve_params(&update_if_installed);
    assert!(params.update);
    assert!(params.update_if_installed);
    assert!(session.resolve(&update_if_installed).mergelist.is_empty());
    assert!(
        !session
            .pretend(&update_if_installed)
            .contains("not yet wired")
    );
}

fn write_xpak(pkgdir: &Path, cpv: &str, repo: &str, rdepend: &str) -> std::path::PathBuf {
    let (category, pf) = cpv.split_once('/').unwrap();
    let metadata = BTreeMap::from([
        ("CPV".to_string(), cpv.as_bytes().to_vec()),
        ("CATEGORY".to_string(), category.as_bytes().to_vec()),
        ("PF".to_string(), pf.as_bytes().to_vec()),
        ("EAPI".to_string(), b"8".to_vec()),
        ("SLOT".to_string(), b"0".to_vec()),
        ("repository".to_string(), repo.as_bytes().to_vec()),
        ("BUILD_TIME".to_string(), b"1".to_vec()),
        ("RDEPEND".to_string(), rdepend.as_bytes().to_vec()),
    ]);
    let package = Tbz2::new(metadata, image_tar())
        .try_encode_with_compression(Tbz2Compression::None)
        .unwrap();
    let path = pkgdir.join(category).join(format!("{pf}.tbz2"));
    write(&path, package);
    path
}

fn image_tar() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut archive = tar::Builder::new(&mut bytes);
        let payload = b"binary payload\n";
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(payload.len() as u64);
        header.set_cksum();
        archive
            .append_data(&mut header, "usr/bin/fixture", &payload[..])
            .unwrap();
        archive.finish().unwrap();
    }
    bytes
}

fn glsa_xml(id: &str, package: &str, vulnerable: &str, unaffected: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE glsa SYSTEM "http://www.gentoo.org/dtd/glsa.dtd">
<glsa id="{id}">
  <title>Security test</title>
  <synopsis>Security test</synopsis>
  <product type="ebuild">Gentoo</product>
  <announced>July 10, 2026</announced>
  <revised count="1">July 10, 2026</revised>
  <affected>
    <package name="{package}" auto="yes" arch="amd64">
      <unaffected range="ge" slot="*">{unaffected}</unaffected>
      <vulnerable range="lt" slot="*">{vulnerable}</vulnerable>
    </package>
  </affected>
  <description><p>Security test.</p></description>
  <impact type="normal"><p>Security test.</p></impact>
  <workaround><p>None.</p></workaround>
  <resolution><p>Upgrade &gt; now.</p></resolution>
  <references></references>
</glsa>
"#
    )
}
