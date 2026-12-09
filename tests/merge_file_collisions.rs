//! dblink.treewalk's file collision check (portage/dbapi/vartree.py):
//! the image walk (:4551-4621), _collision_protect (:3927-4122), isowner
//! (_match_contents, :3467-3555) and the report (:4807-4944).

#![cfg(unix)]

use std::collections::HashSet;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;

use diverge::executor::collision::{
    CollisionFeatures,
    CollisionOutcome,
    CollisionScan,
    CollisionScanSettings,
    InstalledContents,
    collision_outcome,
    image_file_lists,
    python_fnmatch,
    scan_collisions,
};

fn file(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn link(root: &Path, path: &str, target: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(target, path).unwrap();
}

fn listdir(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn scan(
    image: &Path,
    root: &Path,
    ignore: &[&str],
    preserved: &HashSet<(u64, u64)>,
    owned: &dyn Fn(&str) -> bool,
) -> CollisionScan {
    let (files, links) = image_file_lists(image).unwrap();
    let ignore: Vec<String> = ignore.iter().map(ToString::to_string).collect();
    scan_collisions(
        &CollisionScanSettings {
            srcroot: image,
            destroot: root,
            eroot: &root.join("pfx"),
            collision_ignore: &ignore,
            preserved_inodes: preserved,
        },
        &files,
        &links,
        owned,
    )
    .unwrap()
}

// os.walk(srcroot): a directory's files (regular files to filelist,
// symlinks to linklist) before its subdirectories, in scandir order; a
// symlink to a directory is in `dirs`, so in neither list, and not walked.
#[test]
fn image_walk_lists_files_and_symlinks_top_down() {
    let tree = tempfile::tempdir().unwrap();
    let image = tree.path().join("image");
    file(&image, "pfx/usr/bin/a", "a");
    file(&image, "pfx/usr/bin/b", "b");
    link(&image, "pfx/usr/bin/c", "missing");
    link(&image, "pfx/usr/lib64", "lib");
    file(&image, "pfx/usr/lib/d", "d");
    file(&image, "pfx/top", "t");

    let (files, links) = image_file_lists(&image).unwrap();

    let mut expected_files = vec!["pfx/top".to_string()];
    for dir in listdir(&image.join("pfx/usr")) {
        match dir.as_str() {
            "bin" => expected_files.extend(
                listdir(&image.join("pfx/usr/bin"))
                    .into_iter()
                    .filter(|name| name != "c")
                    .map(|name| format!("pfx/usr/bin/{name}")),
            ),
            "lib" => expected_files.push("pfx/usr/lib/d".to_string()),
            _ => {}
        }
    }
    assert_eq!(files, expected_files);
    assert_eq!(links, ["pfx/usr/bin/c"]);
}

// A path ROOT lacks is no collision; an existing unowned one is, reported
// "/"-led; one owned by mypkglist (or config-protected) is not.
#[test]
fn existing_unowned_paths_collide() {
    let tree = tempfile::tempdir().unwrap();
    let image = tree.path().join("image");
    let root = tree.path().join("root");
    file(&image, "pfx/usr/bin/new", "n");
    file(&image, "pfx/usr/bin/taken", "t");
    file(&image, "pfx/usr/bin/mine", "m");
    link(&image, "pfx/usr/bin/awk", "gawk");
    file(&root, "pfx/usr/bin/taken", "old");
    file(&root, "pfx/usr/bin/mine", "old");
    link(&root, "pfx/usr/bin/awk", "/usr/bin/gawk");
    let mine = format!("{}/pfx/usr/bin/mine", root.display());

    let found = scan(&image, &root, &[], &HashSet::new(), &|full_path| {
        full_path == mine
    });

    let mut expected = vec!["/pfx/usr/bin/taken".to_string()];
    expected.push("/pfx/usr/bin/awk".to_string());
    assert_eq!(found.collisions, expected);
    assert!(found.symlink_collisions.is_empty());
    assert!(!found.internal_collisions);
}

// COLLISION_IGNORE: fnmatch against the path under EROOT; an entry naming a
// directory under EROOT matches everything below it ("<dir>/*").
#[test]
fn collision_ignore_patterns_and_directories() {
    let tree = tempfile::tempdir().unwrap();
    let image = tree.path().join("image");
    let root = tree.path().join("root");
    for path in ["pfx/lib/modules/x.ko", "pfx/usr/lib/a.pyc", "pfx/usr/lib/b"] {
        file(&image, path, "new");
        file(&root, path, "old");
    }

    let found = scan(
        &image,
        &root,
        &["/lib/modules", "*.py[co]"],
        &HashSet::new(),
        &|_| false,
    );

    assert_eq!(found.collisions, ["/pfx/usr/lib/b"]);
}

// A symlink where ROOT has a directory is a symlink collision (PMS 13.4);
// a non-directory where the image needs a directory reports that
// non-directory once (ENOTDIR).
#[test]
fn symlink_over_directory_and_file_over_parent() {
    let tree = tempfile::tempdir().unwrap();
    let image = tree.path().join("image");
    let root = tree.path().join("root");
    link(&image, "pfx/opt/thing", "elsewhere");
    std::fs::create_dir_all(root.join("pfx/opt/thing")).unwrap();
    file(&image, "pfx/srv/data/one", "1");
    file(&image, "pfx/srv/data/two", "2");
    file(&root, "pfx/srv/data", "a file");

    let found = scan(&image, &root, &[], &HashSet::new(), &|_| false);

    assert_eq!(found.symlink_collisions, ["/pfx/opt/thing"]);
    assert_eq!(found.collisions, ["/pfx/srv/data", "/pfx/opt/thing"]);
}

// A path holding a preserved library is the package's to take over.
#[test]
fn preserved_library_inodes_are_skipped() {
    let tree = tempfile::tempdir().unwrap();
    let image = tree.path().join("image");
    let root = tree.path().join("root");
    file(&image, "pfx/usr/lib/libold.so.1", "new");
    file(&root, "pfx/usr/lib/libold.so.1", "old");
    let metadata = std::fs::symlink_metadata(root.join("pfx/usr/lib/libold.so.1")).unwrap();
    let preserved = HashSet::from([(metadata.dev(), metadata.ino())]);

    let found = scan(&image, &root, &[], &preserved, &|_| false);

    assert!(found.collisions.is_empty());
}

// Two image files landing on one real path through a symlinked directory
// in ROOT are internal collisions when they differ, not when identical.
#[test]
fn internal_collisions_need_differing_files() {
    for (second, differs) in [("same", false), ("other", true)] {
        let tree = tempfile::tempdir().unwrap();
        let image = tree.path().join("image");
        let root = tree.path().join("root");
        std::fs::create_dir_all(root.join("pfx/usr/bin")).unwrap();
        symlink("usr/bin", root.join("pfx/bin")).unwrap();
        file(&image, "pfx/bin/tool", "same");
        file(&image, "pfx/usr/bin/tool", second);

        let found = scan(&image, &root, &[], &HashSet::new(), &|_| false);

        assert_eq!(found.internal_collisions, differs, "{second}");
    }
}

// isowner: the path itself, or a CONTENTS entry with the same basename
// whose parent is the same directory (a symlinked directory).
#[test]
fn isowner_matches_through_symlinked_parents() {
    let tree = tempfile::tempdir().unwrap();
    let root = tree.path();
    std::fs::create_dir_all(root.join("usr/bin")).unwrap();
    symlink("usr/bin", root.join("bin")).unwrap();
    let contents = InstalledContents::new([format!("{}/usr/bin/sh", root.display())]);

    assert!(contents.owns(&format!("{}/usr/bin/sh", root.display())));
    assert!(contents.owns(&format!("{}/bin/sh", root.display())));
    assert!(contents.owns(&format!("{}/usr/bin/../bin/sh", root.display())));
    assert!(!contents.owns(&format!("{}/bin/bash", root.display())));
    assert!(!contents.owns(&format!("{}/sbin/sh", root.display())));
}

// fnmatch.fnmatch: `*` crosses slashes, `[seq]`/`[!seq]` sets with ranges,
// a `[` without `]` is literal, a backslash is an ordinary character.
#[test]
fn python_fnmatch_follows_translate() {
    assert!(python_fnmatch("/lib/modules/a/b.ko", "/lib/modules/*"));
    assert!(python_fnmatch("/usr/lib/x.pyc", "*.py[co]"));
    assert!(!python_fnmatch("/usr/lib/x.pyd", "*.py[co]"));
    assert!(python_fnmatch("/a/x$py.class", "*$py.class"));
    assert!(python_fnmatch("ab", "a[!c]"));
    assert!(!python_fnmatch("ac", "a[!c]"));
    assert!(python_fnmatch("a5", "a[0-9]"));
    assert!(python_fnmatch("a[", "a["));
    assert!(python_fnmatch("a]", "a[]]"));
    assert!(python_fnmatch("a\\b", "a\\b"));
    assert!(python_fnmatch("abc", "a?c"));
    assert!(!python_fnmatch("abc", "a?"));
}

fn collisions(paths: &[&str]) -> CollisionScan {
    CollisionScan {
        collisions: paths.iter().map(ToString::to_string).collect(),
        ..CollisionScan::default()
    }
}

fn text(outcome: &CollisionOutcome) -> Vec<(&'static str, String)> {
    match outcome {
        CollisionOutcome::MergedDespite(lines) => lines.clone(),
        other => panic!("expected a report, got {other:?}"),
    }
}

// protect-owned (make.globals' default) and no installed owner: the
// collision list, the owners search notice, "None of the installed packages
// claim the file(s)." and "merged despite file collisions", as eerror and
// ewarn lines; PORTAGE_QUIET=1 drops the long advice.
#[test]
fn protect_owned_report_without_owners() {
    let scan = collisions(&["/pfx/usr/bin/awk"]);
    let features = CollisionFeatures {
        collision_protect: false,
        protect_owned: true,
    };
    let lines = text(&collision_outcome(
        "app-alternatives/awk-4",
        &scan,
        Path::new("/"),
        features,
        true,
        false,
    ));
    let expected: Vec<(&str, &str)> = vec![
        (
            "ERROR",
            "This package will overwrite one or more files that may belong to other",
        ),
        ("ERROR", "packages (see list below)."),
        ("ERROR", ""),
        ("ERROR", "Detected file collision(s):"),
        ("ERROR", ""),
        ("ERROR", "\t/pfx/usr/bin/awk"),
        ("ERROR", ""),
        (
            "ERROR",
            "Searching all installed packages for file collisions...",
        ),
        ("ERROR", ""),
        ("ERROR", "Press Ctrl-C to Stop"),
        ("ERROR", ""),
        ("WARN", "None of the installed packages claim the file(s)."),
        ("WARN", ""),
        (
            "WARN",
            "Package 'app-alternatives/awk-4' merged despite file collisions. If",
        ),
        (
            "WARN",
            "necessary, refer to your elog messages for the whole content of the",
        ),
        ("WARN", "above message."),
    ];
    let lines: Vec<(&str, &str)> = lines
        .iter()
        .map(|(class, line)| (*class, line.as_str()))
        .collect();
    assert_eq!(lines, expected);

    let verbose = text(&collision_outcome(
        "app-alternatives/awk-4",
        &scan,
        Path::new("/"),
        features,
        false,
        false,
    ));
    assert_eq!(
        verbose[1].1,
        "packages (see list below). You can use a command such as `portageq"
    );
    assert!(
        verbose
            .iter()
            .any(|(_, line)| line.ends_with("completely understood the above message."))
    );
}

// Without collision-protect and protect-owned the message asks to add one,
// and there is no owners search.
#[test]
fn report_without_protect_features() {
    let lines = text(&collision_outcome(
        "cat/pkg-1",
        &collisions(&["/usr/bin/x", "/usr/bin/y"]),
        Path::new("/"),
        CollisionFeatures::default(),
        true,
        false,
    ));
    let joined: Vec<&str> = lines.iter().map(|(_, line)| line.as_str()).collect();
    assert!(joined.contains(&"\t/usr/bin/x"));
    assert!(joined.contains(&"\t/usr/bin/y"));
    assert!(
        joined
            .iter()
            .any(|line| line.contains("\"collision-protect\" or"))
    );
    assert!(!joined.contains(&"Press Ctrl-C to Stop"));
    assert_eq!(lines.last().unwrap().0, "WARN");
}

// treewalk returns 1 for internal collisions, a symlink/directory
// collision, collision-protect, and protect-owned with an owner; with no
// collision it writes nothing.
#[test]
fn aborting_and_clean_outcomes() {
    let owned = CollisionFeatures {
        collision_protect: false,
        protect_owned: true,
    };
    let protect = CollisionFeatures {
        collision_protect: true,
        protect_owned: false,
    };
    let scan = collisions(&["/a"]);
    assert_eq!(
        collision_outcome("c/p-1", &scan, Path::new("/"), owned, false, true),
        CollisionOutcome::Abort
    );
    assert_eq!(
        collision_outcome("c/p-1", &scan, Path::new("/"), protect, false, false),
        CollisionOutcome::Abort
    );
    let symlink = CollisionScan {
        symlink_collisions: vec!["/a".to_string()],
        ..scan.clone()
    };
    assert_eq!(
        collision_outcome("c/p-1", &symlink, Path::new("/"), owned, false, false),
        CollisionOutcome::Abort
    );
    let internal = CollisionScan {
        internal_collisions: true,
        ..CollisionScan::default()
    };
    assert_eq!(
        collision_outcome("c/p-1", &internal, Path::new("/"), owned, false, false),
        CollisionOutcome::Abort
    );
    assert_eq!(
        collision_outcome(
            "c/p-1",
            &CollisionScan::default(),
            Path::new("/"),
            owned,
            false,
            false
        ),
        CollisionOutcome::Clean
    );
}
