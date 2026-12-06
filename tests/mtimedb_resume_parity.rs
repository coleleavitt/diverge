use std::fs;
use std::path::Path;

use diverge::executor::{
    MtimeDb,
    MtimeDbCommitStatus,
    MtimeDbLoadStatus,
    ResumeOperation,
    ResumeOptionName,
    ResumeOptionValue,
    ResumeOptions,
    ResumePackageKind,
    ResumeState,
    ResumeTask,
};

#[test]
fn missing_mtimedb_loads_an_empty_root_scoped_state() {
    let root = tempfile::tempdir().expect("temp root");

    let mut db = MtimeDb::load(root.path()).expect("load missing mtimedb");

    assert_eq!(db.load_status(), &MtimeDbLoadStatus::Missing);
    assert_eq!(
        db.path(),
        root.path().join("var/cache/edb/mtimedb").as_path()
    );
    assert!(db.resume().is_none());
    assert!(db.resume_backup().is_none());
    assert!(!db.path().exists());
    assert_eq!(db.commit().unwrap(), MtimeDbCommitStatus::Unchanged);
    assert!(!db.path().exists());
}

#[test]
fn first_commit_creates_the_fixture_scoped_cache_tree() {
    let root = tempfile::tempdir().expect("temp root");
    let mut db = MtimeDb::load(root.path()).unwrap();
    db.set_resume(ResumeState::new(
        vec!["@world".into()],
        vec![ResumeTask::new(
            ResumePackageKind::Ebuild,
            Path::new("/"),
            "app-misc/hello-1",
            ResumeOperation::Merge,
        )],
        ResumeOptions::new(),
    ));

    assert_eq!(db.commit().unwrap(), MtimeDbCommitStatus::Written);
    assert!(root.path().join("var/cache/edb/mtimedb").is_file());
}

#[test]
fn current_json_loads_typed_resume_tasks_and_options() {
    let root = tempfile::tempdir().expect("temp root");
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        r#"{
            "info": {},
            "ldpath": {},
            "resume": {
                "favorites": ["@world"],
                "mergelist": [
                    ["ebuild", "/", "app-misc/hello-1", "merge"],
                    ["binary", "/", "sys-libs/zlib-1.3.1", "merge"]
                ],
                "myopts": {
                    "--deep": true,
                    "--jobs": 4,
                    "--load-average": 2.5,
                    "--regex-search-auto": "y",
                    "--rebuild-exclude": ["sys-devel/gcc", "sys-libs/glibc"]
                }
            },
            "starttime": 0,
            "updates": {},
            "version": "3.0.65"
        }"#,
    )
    .unwrap();

    let db = MtimeDb::load(root.path()).expect("load current mtimedb");
    let resume = db.resume().expect("resume state");

    assert_eq!(db.load_status(), &MtimeDbLoadStatus::CurrentJson);
    assert_eq!(resume.favorites(), &["@world"]);
    assert_eq!(
        resume.mergelist(),
        &[
            ResumeTask::new(
                ResumePackageKind::Ebuild,
                Path::new("/"),
                "app-misc/hello-1",
                ResumeOperation::Merge,
            ),
            ResumeTask::new(
                ResumePackageKind::Binary,
                Path::new("/"),
                "sys-libs/zlib-1.3.1",
                ResumeOperation::Merge,
            ),
        ]
    );
    assert_eq!(
        resume.options().get("--deep"),
        Some(&ResumeOptionValue::Bool(true))
    );
    assert_eq!(
        resume.options().get("--jobs"),
        Some(&ResumeOptionValue::Integer(4))
    );
    assert_eq!(
        resume.options().get("--load-average"),
        Some(&ResumeOptionValue::Float(2.5))
    );
    assert_eq!(
        resume.options().get("--regex-search-auto"),
        Some(&ResumeOptionValue::String("y".into()))
    );
    assert_eq!(
        resume.options().get("--rebuild-exclude"),
        Some(&ResumeOptionValue::StringList(vec![
            "sys-devel/gcc".into(),
            "sys-libs/glibc".into(),
        ]))
    );
}

#[test]
fn legacy_json_migrates_keys_and_list_options() {
    let root = tempfile::tempdir().expect("temp root");
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        r#"{
            "old": {"profiles/updates/1Q-2026": 123},
            "cur": {"obsolete": true},
            "resume": {
                "favorites": ["@world"],
                "mergelist": [["ebuild", "/", "app-misc/hello-1", "merge"]],
                "myopts": ["--deep", "--update"]
            }
        }"#,
    )
    .unwrap();

    let db = MtimeDb::load(root.path()).expect("load legacy JSON mtimedb");
    let options = db.resume().unwrap().options();

    assert_eq!(db.load_status(), &MtimeDbLoadStatus::LegacyJson);
    assert_eq!(options.get("--deep"), Some(&ResumeOptionValue::Bool(true)));
    assert_eq!(
        options.get("--update"),
        Some(&ResumeOptionValue::Bool(true))
    );
}

#[test]
fn protocol_two_pickle_loads_as_legacy_resume_state() {
    // Python 3: pickle.dumps(fixture, protocol=2), matching Portage's legacy writer.
    const PICKLE: &[u8] = &[
        0x80, 0x02, 0x7d, 0x71, 0x00, 0x28, 0x58, 0x06, 0x00, 0x00, 0x00, 0x72, 0x65, 0x73, 0x75,
        0x6d, 0x65, 0x71, 0x01, 0x7d, 0x71, 0x02, 0x28, 0x58, 0x09, 0x00, 0x00, 0x00, 0x66, 0x61,
        0x76, 0x6f, 0x72, 0x69, 0x74, 0x65, 0x73, 0x71, 0x03, 0x5d, 0x71, 0x04, 0x58, 0x06, 0x00,
        0x00, 0x00, 0x40, 0x77, 0x6f, 0x72, 0x6c, 0x64, 0x71, 0x05, 0x61, 0x58, 0x09, 0x00, 0x00,
        0x00, 0x6d, 0x65, 0x72, 0x67, 0x65, 0x6c, 0x69, 0x73, 0x74, 0x71, 0x06, 0x5d, 0x71, 0x07,
        0x5d, 0x71, 0x08, 0x28, 0x58, 0x06, 0x00, 0x00, 0x00, 0x62, 0x69, 0x6e, 0x61, 0x72, 0x79,
        0x71, 0x09, 0x58, 0x01, 0x00, 0x00, 0x00, 0x2f, 0x71, 0x0a, 0x58, 0x13, 0x00, 0x00, 0x00,
        0x73, 0x79, 0x73, 0x2d, 0x6c, 0x69, 0x62, 0x73, 0x2f, 0x7a, 0x6c, 0x69, 0x62, 0x2d, 0x31,
        0x2e, 0x33, 0x2e, 0x31, 0x71, 0x0b, 0x58, 0x05, 0x00, 0x00, 0x00, 0x6d, 0x65, 0x72, 0x67,
        0x65, 0x71, 0x0c, 0x65, 0x61, 0x58, 0x06, 0x00, 0x00, 0x00, 0x6d, 0x79, 0x6f, 0x70, 0x74,
        0x73, 0x71, 0x0d, 0x5d, 0x71, 0x0e, 0x28, 0x58, 0x06, 0x00, 0x00, 0x00, 0x2d, 0x2d, 0x64,
        0x65, 0x65, 0x70, 0x71, 0x0f, 0x58, 0x08, 0x00, 0x00, 0x00, 0x2d, 0x2d, 0x75, 0x73, 0x65,
        0x70, 0x6b, 0x67, 0x71, 0x10, 0x65, 0x75, 0x58, 0x03, 0x00, 0x00, 0x00, 0x6f, 0x6c, 0x64,
        0x71, 0x11, 0x7d, 0x71, 0x12, 0x58, 0x18, 0x00, 0x00, 0x00, 0x70, 0x72, 0x6f, 0x66, 0x69,
        0x6c, 0x65, 0x73, 0x2f, 0x75, 0x70, 0x64, 0x61, 0x74, 0x65, 0x73, 0x2f, 0x31, 0x51, 0x2d,
        0x32, 0x30, 0x32, 0x36, 0x71, 0x13, 0x4b, 0x7b, 0x73, 0x58, 0x06, 0x00, 0x00, 0x00, 0x76,
        0x65, 0x6e, 0x64, 0x6f, 0x72, 0x71, 0x14, 0x7d, 0x71, 0x15, 0x58, 0x04, 0x00, 0x00, 0x00,
        0x6b, 0x65, 0x65, 0x70, 0x71, 0x16, 0x58, 0x03, 0x00, 0x00, 0x00, 0x79, 0x65, 0x73, 0x71,
        0x17, 0x73, 0x75, 0x2e,
    ];
    let root = tempfile::tempdir().expect("temp root");
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, PICKLE).unwrap();

    let db = MtimeDb::load(root.path()).expect("load pickle mtimedb");
    let resume = db.resume().unwrap();

    assert_eq!(db.load_status(), &MtimeDbLoadStatus::LegacyPickle);
    assert_eq!(
        resume.mergelist()[0].package_kind(),
        &ResumePackageKind::Binary
    );
    assert_eq!(resume.mergelist()[0].cpv(), "sys-libs/zlib-1.3.1");
    assert_eq!(
        resume.options().get("--usepkg"),
        Some(&ResumeOptionValue::Bool(true))
    );
}

#[test]
fn commit_preserves_unknown_data_and_writes_portage_permissions() {
    let root = tempfile::tempdir().expect("temp root");
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        r#"{
            "resume": {
                "favorites": ["@world"],
                "mergelist": [["ebuild", "/", "app-misc/hello-1", "merge"]],
                "myopts": {"--deep": true},
                "future-resume-key": {"keep": true}
            },
            "vendor-key": {"keep": 42}
        }"#,
    )
    .unwrap();

    let mut db = MtimeDb::load(root.path()).unwrap();
    db.resume_mut().unwrap().options_mut().insert(
        ResumeOptionName::new("--jobs").unwrap(),
        ResumeOptionValue::Integer(3),
    );

    assert_eq!(db.commit().unwrap(), MtimeDbCommitStatus::Written);
    assert_eq!(db.commit().unwrap(), MtimeDbCommitStatus::Unchanged);

    let written: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).expect("valid JSON");
    assert_eq!(written["vendor-key"]["keep"], 42);
    assert_eq!(written["resume"]["future-resume-key"]["keep"], true);
    assert_eq!(written["resume"]["myopts"]["--jobs"], 3);
    assert_eq!(written["version"], env!("CARGO_PKG_VERSION"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
    assert!(fs::read_dir(path.parent().unwrap()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("diverge-part")
    }));
}

#[test]
fn corrupt_state_recovers_without_overwriting_until_changed() {
    let root = tempfile::tempdir().expect("temp root");
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let corrupt = b"{ definitely not valid mtimedb";
    fs::write(&path, corrupt).unwrap();

    let mut db = MtimeDb::load(root.path()).expect("recover corrupt mtimedb");

    match db.load_status() {
        MtimeDbLoadStatus::RecoveredCorrupt { message } => {
            assert!(message.contains("JSON"));
            assert!(message.contains("pickle"));
        }
        status => panic!("unexpected load status: {status:?}"),
    }
    assert!(db.resume().is_none());
    assert_eq!(db.commit().unwrap(), MtimeDbCommitStatus::Unchanged);
    assert_eq!(fs::read(&path).unwrap(), corrupt);

    db.set_resume(ResumeState::new(
        vec!["@world".into()],
        vec![ResumeTask::new(
            ResumePackageKind::Ebuild,
            Path::new("/"),
            "app-misc/hello-1",
            ResumeOperation::Merge,
        )],
        ResumeOptions::new(),
    ));
    assert_eq!(db.commit().unwrap(), MtimeDbCommitStatus::Written);
    assert!(serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).is_ok());
}

#[test]
fn empty_file_loads_defaults_without_becoming_corruption() {
    let root = tempfile::tempdir().expect("temp root");
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, []).unwrap();

    let db = MtimeDb::load(root.path()).unwrap();

    assert_eq!(db.load_status(), &MtimeDbLoadStatus::Empty);
    assert!(db.resume().is_none());
}

#[cfg(unix)]
#[test]
fn load_rejects_an_mtimedb_symlink_that_escapes_the_root() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().expect("temp root");
    let outside = tempfile::NamedTempFile::new().unwrap();
    fs::write(outside.path(), b"{}").unwrap();
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(outside.path(), &path).unwrap();

    let error = MtimeDb::load(root.path()).expect_err("symlink must be rejected");

    assert!(error.to_string().contains("symlink"));
    assert_eq!(fs::read(outside.path()).unwrap(), b"{}");
}

#[test]
fn resume_policy_merges_current_options_and_skips_the_first_merge() {
    let mut saved = ResumeOptions::new();
    for name in ["--ask", "--color", "--skipfirst", "--tree", "--deep"] {
        saved.insert(
            ResumeOptionName::new(name).unwrap(),
            ResumeOptionValue::Bool(true),
        );
    }
    saved.insert(
        ResumeOptionName::new("--jobs").unwrap(),
        ResumeOptionValue::Integer(2),
    );
    let mut state = ResumeState::new(
        vec!["@world".into()],
        vec![
            ResumeTask::new(
                ResumePackageKind::Installed,
                Path::new("/"),
                "sys-libs/old-1",
                ResumeOperation::NoMerge,
            ),
            ResumeTask::new(
                ResumePackageKind::Ebuild,
                Path::new("/"),
                "app-misc/first-1",
                ResumeOperation::Merge,
            ),
            ResumeTask::new(
                ResumePackageKind::Ebuild,
                Path::new("/"),
                "app-misc/second-1",
                ResumeOperation::Merge,
            ),
        ],
        saved,
    );
    let mut current = ResumeOptions::new();
    current.insert(
        ResumeOptionName::new("--jobs").unwrap(),
        ResumeOptionValue::Integer(8),
    );
    current.insert(
        ResumeOptionName::new("--pretend").unwrap(),
        ResumeOptionValue::Bool(true),
    );

    let merged = state.options_for_resume(&current);
    let skipped = state.skip_first_merge().expect("first merge task");

    for transient in ["--ask", "--color", "--skipfirst", "--tree"] {
        assert!(!merged.contains_key(transient));
    }
    assert_eq!(merged.get("--deep"), Some(&ResumeOptionValue::Bool(true)));
    assert_eq!(merged.get("--jobs"), Some(&ResumeOptionValue::Integer(8)));
    assert_eq!(
        merged.get("--pretend"),
        Some(&ResumeOptionValue::Bool(true))
    );
    assert_eq!(skipped.cpv(), "app-misc/first-1");
    assert_eq!(state.mergelist()[0].cpv(), "sys-libs/old-1");
    assert_eq!(state.mergelist()[1].cpv(), "app-misc/second-1");
}

#[test]
fn resume_backup_can_be_promoted_as_portage_does() {
    let root = tempfile::tempdir().expect("temp root");
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        r#"{
            "resume_backup": {
                "favorites": ["@world"],
                "mergelist": [["ebuild", "/", "app-misc/hello-1", "merge"]],
                "myopts": {"--deep": true}
            }
        }"#,
    )
    .unwrap();

    let mut db = MtimeDb::load(root.path()).unwrap();
    assert!(db.resume().is_none());
    assert!(db.promote_resume_backup());
    assert_eq!(
        db.resume().unwrap().mergelist()[0].cpv(),
        "app-misc/hello-1"
    );
    assert!(db.resume_backup().is_none());
}

#[test]
fn failed_commit_leaves_the_previous_file_intact() {
    let root = tempfile::tempdir().expect("temp root");
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = br#"{
        "resume": {
            "favorites": ["@world"],
            "mergelist": [["ebuild", "/", "app-misc/hello-1", "merge"]],
            "myopts": {"--deep": true}
        }
    }"#;
    fs::write(&path, original).unwrap();
    let mut db = MtimeDb::load(root.path()).unwrap();
    db.resume_mut().unwrap().options_mut().insert(
        ResumeOptionName::new("--load-average").unwrap(),
        ResumeOptionValue::Float(f64::NAN),
    );

    let error = db.commit().expect_err("NaN is not representable in JSON");

    assert!(error.to_string().contains("non-finite"));
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn invalid_primary_resume_keeps_a_valid_backup() {
    let root = tempfile::tempdir().expect("temp root");
    let path = root.path().join("var/cache/edb/mtimedb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        r#"{
            "resume": {"favorites": ["@world"], "mergelist": [], "myopts": {}},
            "resume_backup": {
                "favorites": ["@world"],
                "mergelist": [["ebuild", "/", "app-misc/recover-1", "merge"]],
                "myopts": {"--deep": true}
            }
        }"#,
    )
    .unwrap();

    let mut db = MtimeDb::load(root.path()).unwrap();

    assert!(matches!(
        db.load_status(),
        MtimeDbLoadStatus::RecoveredCorrupt { message } if message.contains("resume mergelist is empty")
    ));
    assert!(db.resume().is_none());
    assert!(db.resume_backup().is_some());
    assert!(db.promote_resume_backup());
    assert_eq!(
        db.resume().unwrap().mergelist()[0].cpv(),
        "app-misc/recover-1"
    );
}
