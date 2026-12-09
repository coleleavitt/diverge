//! dblink.mergeme's view of an image's symlinks (vartree.py:5476-5691):
//! the first-pass walk order and `myabsto`.

#![cfg(unix)]

use std::os::unix::fs::symlink;
use std::path::Path;

use diverge::executor::merge::{ImageSymlink, image_symlinks_in_merge_order};

fn link(image: &Path, path: &str, target: &str) {
    let path = image.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(target, path).unwrap();
}

fn names_popped(dir: &Path) -> Vec<String> {
    // mergelist = os.listdir(...); while mergelist: mergelist.pop()
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.reverse();
    names
}

// myabsto = abssymlink(mysrc, target=myto) with srcroot and the leading
// slash removed: a relative target joins the link's directory and is
// normalized; an absolute one is kept; a target normalized above srcroot
// keeps its absolute path (removeprefix finds no srcroot).
#[test]
fn absto_follows_abssymlink_and_the_srcroot_prefix() {
    let tree = tempfile::tempdir().unwrap();
    let image = tree.path().join("image");
    link(&image, "pfx/usr/bin/rel", "peer");
    link(&image, "pfx/usr/sbin/up", "../lib/./x");
    link(&image, "pfx/usr/libexec/abs", "/pfx/etc/foo");
    link(&image, "pfx/var/out", "../../../outside");

    let found = image_symlinks_in_merge_order(&image, "/pfx");
    let absto = |path: &str| {
        found
            .iter()
            .find(|symlink| symlink.relative_path == path)
            .map(|symlink| symlink.absto.clone())
            .unwrap()
    };
    assert_eq!(absto("pfx/usr/bin/rel"), "pfx/usr/bin/peer");
    assert_eq!(absto("pfx/usr/sbin/up"), "pfx/usr/lib/x");
    assert_eq!(absto("pfx/usr/libexec/abs"), "pfx/etc/foo");
    let outside = tree.path().join("outside");
    assert_eq!(
        absto("pfx/var/out"),
        outside.to_string_lossy().trim_start_matches('/')
    );
}

// Each directory's entries are popped from the end of os.listdir's list,
// and a directory is walked as soon as it is popped.
#[test]
fn symlinks_come_in_the_first_pass_walk_order() {
    let tree = tempfile::tempdir().unwrap();
    let image = tree.path().join("image");
    for name in ["a", "b", "c"] {
        link(&image, &format!("bin/{name}"), "missing");
        link(&image, &format!("lib/{name}"), "missing");
    }
    link(&image, "top", "missing");

    let mut expected = Vec::new();
    for top in names_popped(&image) {
        if top == "top" {
            expected.push("top".to_string());
            continue;
        }
        for name in names_popped(&image.join(&top)) {
            expected.push(format!("{top}/{name}"));
        }
    }
    let found: Vec<String> = image_symlinks_in_merge_order(&image, "")
        .into_iter()
        .map(|ImageSymlink { relative_path, .. }| relative_path)
        .collect();
    assert_eq!(found, expected);
}
