#![cfg(unix)]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::ContentEntry;
use diverge::session::Session;

const OLD_CPV: &str = "app-misc/demo-1";
const NEW_CPV: &str = "app-misc/demo-2";
const CONFIG_PATH: &str = "opt/demo/settings.conf";

#[test]
fn session_restores_filesystem_vdb_and_config_memory_after_vdb_failure() {
    let fixture = fixture(true);
    let root = fixture.root.path();
    let before = snapshot(root);
    let old_vdb = snapshot(&root.join("var/db/pkg/app-misc/demo-1"));
    let old_config = fs::read(root.join("var/lib/portage/config")).unwrap();
    let old_inode = fs::metadata(root.join("opt/demo/tool")).unwrap().ino();

    let error = fixture
        .session
        .install_image(NEW_CPV, fixture.image.path(), true)
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("VDB package path is not a directory"),
        "{error}"
    );
    assert_eq!(snapshot(root), before);
    assert_eq!(snapshot(&root.join("var/db/pkg/app-misc/demo-1")), old_vdb);
    assert!(!root.join("var/db/pkg/app-misc/demo-2").exists());
    assert_eq!(
        diverge::vardb::read_config_memory(&diverge::vardb::vdb_path(root)).unwrap(),
        fixture.original_memory
    );
    assert_eq!(
        fs::read(root.join("var/lib/portage/config")).unwrap(),
        old_config
    );
    assert_eq!(
        fs::metadata(root.join("opt/demo/tool")).unwrap().ino(),
        old_inode
    );
    assert_no_staging_artifacts(root);
}

#[test]
fn session_commit_keeps_new_tree_and_discards_backups() {
    let fixture = fixture(false);
    let root = fixture.root.path();

    fixture
        .session
        .install_image(NEW_CPV, fixture.image.path(), true)
        .unwrap();

    let tool = root.join("opt/demo/tool");
    let hardlink = root.join("opt/demo/tool-hard");
    assert_eq!(fs::read(&tool).unwrap(), b"new tool\n");
    assert_eq!(fs::read(&hardlink).unwrap(), b"new tool\n");
    assert_eq!(
        fs::metadata(&tool).unwrap().ino(),
        fs::metadata(&hardlink).unwrap().ino()
    );
    assert_eq!(fs::metadata(&tool).unwrap().mode() & 0o7777, 0o640);
    assert_eq!(
        fs::read_link(root.join("opt/demo/current")).unwrap(),
        Path::new("libnew.so")
    );
    assert_eq!(
        fs::read(root.join("opt/demo/settings.conf")).unwrap(),
        b"local settings\n"
    );
    assert_eq!(
        fs::read(root.join("opt/demo/._cfg0000_settings.conf")).unwrap(),
        b"new package settings\n"
    );
    assert_eq!(
        snapshot(&root.join("opt/demo"))
            .keys()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        vec![
            "._cfg0000_settings.conf",
            "added",
            "current",
            "libnew.so",
            "settings.conf",
            "tool",
            "tool-hard",
        ]
    );
    assert!(!root.join("var/db/pkg/app-misc/demo-1").exists());
    assert!(root.join("var/db/pkg/app-misc/demo-2").is_dir());

    let mut expected_memory = fixture.original_memory;
    expected_memory.insert(CONFIG_PATH.to_string(), fixture.new_config_digest);
    assert_eq!(
        diverge::vardb::read_config_memory(&diverge::vardb::vdb_path(root)).unwrap(),
        expected_memory
    );
    assert_no_staging_artifacts(root);
}

#[test]
fn broad_config_protect_keeps_originals_during_stale_unmerge() {
    let mut fixture = fixture(false);
    fixture
        .session
        .variables
        .insert("CONFIG_PROTECT".to_string(), "/opt/demo".to_string());
    let root = fixture.root.path();
    let unchanged = "opt/demo/unchanged.conf";
    write(&root.join(unchanged), b"same settings\n");
    write(&fixture.image.path().join(unchanged), b"same settings\n");
    let vdb = diverge::vardb::vdb_path(root);
    let mut contents = diverge::vardb::read_contents(&vdb, OLD_CPV);
    contents.push(file(unchanged));
    diverge::vardb::record_install(&vdb, OLD_CPV, &metadata(), &contents).unwrap();
    let mut memory = diverge::vardb::read_config_memory(&vdb).unwrap();
    memory.insert(unchanged.to_string(), digest(b"same settings\n"));
    diverge::vardb::write_config_memory(&vdb, &memory).unwrap();
    write(&root.join(unchanged), b"local unchanged settings\n");

    fixture
        .session
        .install_image(NEW_CPV, fixture.image.path(), true)
        .unwrap();

    assert_eq!(
        fs::read(root.join("opt/demo/settings.conf")).unwrap(),
        b"local settings\n"
    );
    assert_eq!(
        fs::read(root.join("opt/demo/._cfg0000_settings.conf")).unwrap(),
        b"new package settings\n"
    );
    assert_eq!(
        fs::read(root.join(unchanged)).unwrap(),
        b"local unchanged settings\n"
    );
}

struct Fixture {
    root: tempfile::TempDir,
    image: tempfile::TempDir,
    session: Session,
    original_memory: BTreeMap<String, String>,
    new_config_digest: String,
}

fn fixture(obstruct_new_vdb: bool) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let image = tempfile::tempdir().unwrap();
    let payload = root.path().join("opt/demo");

    write(&payload.join("tool"), b"old tool\n");
    fs::hard_link(payload.join("tool"), payload.join("tool-hard")).unwrap();
    fs::set_permissions(payload.join("tool"), fs::Permissions::from_mode(0o751)).unwrap();
    write(&payload.join("libold.so"), b"old library\n");
    write(&payload.join("old-only"), b"old only\n");
    write(&payload.join("settings.conf"), b"old package settings\n");
    fs::set_permissions(
        payload.join("settings.conf"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    symlink("libold.so", payload.join("current")).unwrap();
    fs::set_permissions(&payload, fs::Permissions::from_mode(0o750)).unwrap();

    let vdb = diverge::vardb::vdb_path(root.path());
    diverge::vardb::record_install(
        &vdb,
        OLD_CPV,
        &metadata(),
        &[
            ContentEntry::Dir { path: "opt".into() },
            ContentEntry::Dir {
                path: "opt/demo".into(),
            },
            file("opt/demo/tool"),
            file("opt/demo/tool-hard"),
            file("opt/demo/libold.so"),
            file("opt/demo/old-only"),
            file(CONFIG_PATH),
            ContentEntry::Symlink {
                path: "opt/demo/current".into(),
                target: "libold.so".into(),
            },
        ],
    )
    .unwrap();
    write(&payload.join("settings.conf"), b"local settings\n");

    let original_memory = BTreeMap::from([(
        CONFIG_PATH.to_string(),
        digest(b"previous package update\n"),
    )]);
    diverge::vardb::write_config_memory(&vdb, &original_memory).unwrap();

    let image_payload = image.path().join("opt/demo");
    write(&image_payload.join("tool"), b"new tool\n");
    fs::hard_link(image_payload.join("tool"), image_payload.join("tool-hard")).unwrap();
    fs::set_permissions(
        image_payload.join("tool"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    write(&image_payload.join("libnew.so"), b"new library\n");
    write(&image_payload.join("added"), b"new only\n");
    write(
        &image_payload.join("settings.conf"),
        b"new package settings\n",
    );
    symlink("libnew.so", image_payload.join("current")).unwrap();
    if obstruct_new_vdb {
        // Activated first; record_install then rejects it after config memory was written.
        write(
            &image.path().join("var/db/pkg/app-misc/demo-2"),
            b"not a directory\n",
        );
    }

    let mut available = PackageDb::new();
    available.insert(NEW_CPV, metadata());
    let session = Session {
        config_root: root.path().to_path_buf(),
        eroot: root.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [(
            "CONFIG_PROTECT".to_string(),
            "/opt/demo/settings.conf".to_string(),
        )]
        .into_iter()
        .collect(),
        available,
        installed: diverge::vardb::load(&vdb).unwrap(),
        profile: None,
        repos: Vec::new(),
    };

    Fixture {
        root,
        image,
        session,
        original_memory,
        new_config_digest: digest(b"new package settings\n"),
    }
}

fn metadata() -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".into()),
        eapi: Some("8".into()),
        keywords: vec!["amd64".into()],
        ..Default::default()
    }
}

fn file(path: &str) -> ContentEntry {
    ContentEntry::File {
        path: path.into(),
        protected: false,
    }
}

fn digest(bytes: &[u8]) -> String {
    diverge::manifest::checksum_str(bytes, "MD5").unwrap()
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

#[derive(Debug, PartialEq, Eq)]
enum Node {
    Directory(u32),
    File {
        bytes: Vec<u8>,
        mode: u32,
        hardlink_to: Option<PathBuf>,
    },
    Symlink(PathBuf),
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Node> {
    fn visit(
        root: &Path,
        directory: &Path,
        nodes: &mut BTreeMap<PathBuf, Node>,
        hardlinks: &mut HashMap<(u64, u64), PathBuf>,
    ) {
        let mut entries = fs::read_dir(directory)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let node = if metadata.file_type().is_symlink() {
                Node::Symlink(fs::read_link(&path).unwrap())
            } else if metadata.is_dir() {
                visit(root, &path, nodes, hardlinks);
                Node::Directory(metadata.mode() & 0o7777)
            } else if metadata.is_file() {
                let identity = (metadata.dev(), metadata.ino());
                let hardlink_to = (metadata.nlink() > 1)
                    .then(|| hardlinks.get(&identity).cloned())
                    .flatten();
                hardlinks
                    .entry(identity)
                    .or_insert_with(|| relative.clone());
                Node::File {
                    bytes: fs::read(&path).unwrap(),
                    mode: metadata.mode() & 0o7777,
                    hardlink_to,
                }
            } else {
                panic!("unsupported fixture object at {}", path.display());
            };
            nodes.insert(relative, node);
        }
    }

    let mut nodes = BTreeMap::new();
    visit(root, root, &mut nodes, &mut HashMap::new());
    nodes
}

fn assert_no_staging_artifacts(root: &Path) {
    for path in snapshot(root).keys() {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // The vdb lock (var/db/pkg.portage_lockfile) is removed on release
        // too, as Portage's lockdir does: nothing at all is left behind.
        assert!(
            !name.starts_with(".diverge-") && !name.ends_with(".portage_lockfile"),
            "staging artifact remained at {}",
            root.join(path).display()
        );
    }
}
