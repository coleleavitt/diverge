use diverge::executor::{ContentEntry, unmerge};

#[test]
fn unmerge_rejects_parent_traversal_from_contents() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let victim = parent.path().join("victim");
    std::fs::write(&victim, b"keep").unwrap();

    let error = unmerge(
        &root,
        &[ContentEntry::File {
            path: "../victim".to_string(),
            protected: false,
        }],
    )
    .unwrap_err();

    assert!(error.to_string().contains("unsafe CONTENTS path"));
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
}

#[cfg(unix)]
#[test]
fn unmerge_rejects_symlinked_parent_that_escapes_root() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("root");
    let outside = parent.path().join("outside");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let victim = outside.join("victim");
    std::fs::write(&victim, b"keep").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("escaped")).unwrap();

    let error = unmerge(
        &root,
        &[ContentEntry::File {
            path: "escaped/victim".to_string(),
            protected: false,
        }],
    )
    .unwrap_err();

    assert!(error.to_string().contains("symlinked parent"));
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
}
