//! Unmerge: removing an installed package's recorded files from a root.
//!
//! Given the package's CONTENTS list (the files/dirs/symlinks it owns) and the
//! target root, this removes its files and symlinks, then removes any
//! directories it owned that are now empty (deepest first), mirroring emerge's
//! `dblink.unmerge`. Directories that still hold files owned by other packages
//! are left in place.
//!
//! Reference: `research/portage/lib/portage/dbapi/vartree.py` (`dblink.unmerge`)
//! and `research/portage/lib/_emerge/PackageUninstall.py`.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use super::merge::ContentEntry;

/// Error raised during an unmerge.
#[derive(Debug)]
pub enum UnmergeError {
    Io(String),
}

impl fmt::Display for UnmergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for UnmergeError {}

/// The result of an unmerge: which paths were removed and which directories
/// were kept because they were not empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnmergeResult {
    pub removed: Vec<String>,
    pub kept_dirs: Vec<String>,
    /// Files whose current type, mtime, or digest no longer matches CONTENTS.
    pub kept_files: Vec<String>,
}

/// Removes the files/symlinks listed in `contents` from `root`, then removes
/// now-empty owned directories (deepest first). Missing files are tolerated
/// (the package state may be partially merged), matching emerge's resilience.
pub fn unmerge(
    root: impl AsRef<Path>,
    contents: &[ContentEntry],
) -> Result<UnmergeResult, UnmergeError> {
    unmerge_with_owners(root, contents, &[])
}

/// Unmerges while preserving paths now claimed by another installed package.
pub fn unmerge_with_owners(
    root: impl AsRef<Path>,
    contents: &[ContentEntry],
    owned_by_others: &[&str],
) -> Result<UnmergeResult, UnmergeError> {
    let root = root.as_ref().canonicalize().map_err(|e| {
        UnmergeError::Io(format!(
            "unable to resolve unmerge root {}: {e}",
            root.as_ref().display()
        ))
    })?;
    if root == Path::new("/") && std::env::var_os("DIVERGE_ALLOW_ROOT").is_none() {
        return Err(UnmergeError::Io(
            "refusing to unmerge from ROOT=/ (set DIVERGE_ALLOW_ROOT to override)".to_string(),
        ));
    }
    let owned_by_others: BTreeSet<_> = owned_by_others
        .iter()
        .map(|path| path.trim_start_matches('/'))
        .collect();
    let mut removed = Vec::new();
    let mut kept_dirs = Vec::new();
    let mut kept_files = Vec::new();

    // Portage processes symlinks second-to-last and directories last.
    let mut nondirs: Vec<_> = contents
        .iter()
        .filter(|entry| !matches!(entry, ContentEntry::Dir { .. }))
        .collect();
    nondirs.sort_by_key(|entry| {
        matches!(
            entry,
            ContentEntry::Symlink { .. } | ContentEntry::RecordedSymlink { .. }
        )
    });
    for entry in nondirs {
        if owned_by_others.contains(entry.path()) {
            kept_files.push(entry.path().to_string());
            continue;
        }
        match entry {
            ContentEntry::File { path, .. } | ContentEntry::Symlink { path, .. } => {
                if remove_path(&safe_contents_path(&root, path)?, false)? {
                    removed.push(path.clone());
                }
            }
            ContentEntry::RecordedFile {
                path,
                digest,
                mtime,
            } => {
                let destination = safe_contents_path(&root, path)?;
                match recorded_file_matches(&destination, digest, *mtime)? {
                    None => {}
                    Some(false) => kept_files.push(path.clone()),
                    Some(true) if remove_path(&destination, false)? => removed.push(path.clone()),
                    Some(true) => {}
                }
            }
            ContentEntry::RecordedSymlink {
                path,
                target,
                mtime,
            } => {
                let destination = safe_contents_path(&root, path)?;
                match recorded_symlink_matches(&destination, target, *mtime)? {
                    None => {}
                    Some(false) => kept_files.push(path.clone()),
                    Some(true) if remove_path(&destination, false)? => removed.push(path.clone()),
                    Some(true) => {}
                }
            }
            ContentEntry::Fifo { path } | ContentEntry::Device { path } => {
                let destination = safe_contents_path(&root, path)?;
                match std::fs::symlink_metadata(&destination) {
                    Ok(_) => kept_files.push(path.clone()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(UnmergeError::Io(format!(
                            "{}: {error}",
                            destination.display()
                        )));
                    }
                }
            }
            ContentEntry::Dir { .. } => {}
        }
    }

    // Remove owned directories deepest-first if now empty.
    let mut dirs: Vec<&String> = contents
        .iter()
        .filter_map(|e| match e {
            ContentEntry::Dir { path } => Some(path),
            _ => None,
        })
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(depth(p)));

    for dir in dirs {
        if owned_by_others.contains(dir.as_str()) {
            kept_dirs.push(dir.clone());
            continue;
        }
        let dest = safe_contents_path(&root, dir)?;
        if !is_empty_dir(&dest) {
            kept_dirs.push(dir.clone());
        } else if remove_path(&dest, true)? {
            removed.push(dir.clone());
        }
    }

    Ok(UnmergeResult {
        removed,
        kept_dirs,
        kept_files,
    })
}

fn recorded_file_matches(
    path: &Path,
    expected_digest: &str,
    expected_mtime: u64,
) -> Result<Option<bool>, UnmergeError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(UnmergeError::Io(format!("{}: {error}", path.display()))),
    };
    if !metadata.file_type().is_file() || modified_seconds(&metadata) != Some(expected_mtime) {
        return Ok(Some(false));
    }
    let digest = crate::manifest::checksum_file(path, "MD5")
        .map_err(|error| UnmergeError::Io(format!("{}: {error}", path.display())))?
        .unwrap_or_default();
    Ok(Some(digest.eq_ignore_ascii_case(expected_digest)))
}

fn recorded_symlink_matches(
    path: &Path,
    expected_target: &str,
    expected_mtime: u64,
) -> Result<Option<bool>, UnmergeError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(UnmergeError::Io(format!("{}: {error}", path.display()))),
    };
    if !metadata.file_type().is_symlink() || modified_seconds(&metadata) != Some(expected_mtime) {
        return Ok(Some(false));
    }
    let target = std::fs::read_link(path)
        .map_err(|error| UnmergeError::Io(format!("{}: {error}", path.display())))?;
    Ok(Some(target.to_string_lossy() == expected_target))
}

fn modified_seconds(metadata: &std::fs::Metadata) -> Option<u64> {
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

fn safe_contents_path(root: &Path, path: &str) -> Result<PathBuf, UnmergeError> {
    let relative = Path::new(path);
    if relative.as_os_str().is_empty() || relative.is_absolute() {
        return Err(unsafe_contents_path(path, "path must be relative"));
    }

    let mut destination = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(unsafe_contents_path(path, "path traversal is not allowed"));
        };
        destination.push(name);

        if components.peek().is_some() {
            match std::fs::symlink_metadata(&destination) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(unsafe_contents_path(
                        path,
                        "symlinked parent is not allowed",
                    ));
                }
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(unsafe_contents_path(path, "parent is not a directory"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(UnmergeError::Io(format!(
                        "{}: {error}",
                        destination.display()
                    )));
                }
            }
        }
    }
    Ok(destination)
}

fn unsafe_contents_path(path: &str, reason: &str) -> UnmergeError {
    UnmergeError::Io(format!("unsafe CONTENTS path '{path}': {reason}"))
}

/// Removes a file or directory, tolerating a missing path. Returns whether
/// something was actually removed.
fn remove_path(dest: &Path, is_dir: bool) -> Result<bool, UnmergeError> {
    let result = if is_dir {
        std::fs::remove_dir(dest)
    } else {
        std::fs::remove_file(dest)
    };
    match result {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(UnmergeError::Io(format!("{}: {e}", dest.display()))),
    }
}

fn depth(path: &str) -> usize {
    path.matches('/').count()
}

fn is_empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false)
}
