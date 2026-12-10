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
    /// What `_unmerge_pkgfiles` logs with `_elog("elog", "postrm", ...)`
    /// about directory symlinks (vartree.py:3197-3215, 3256-3295):
    /// (class, line) pairs of phase postrm.
    pub elog: Vec<super::collision::ElogLine>,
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
    unmerge_replaced(root, contents, owned_by_others, &[], &[])
}

/// [`unmerge_with_owners`] for an instance another one replaces:
/// `others_in_slot` are the paths of the package instances left in its slot
/// (dblink.unmerge's `others_in_slot`), and `orphaned_symlinks` the
/// directory symlinks [`orphaned_dir_symlinks`] found among the entries the
/// caller already left out because those instances claim them.
pub fn unmerge_replaced(
    root: impl AsRef<Path>,
    contents: &[ContentEntry],
    owned_by_others: &[&str],
    others_in_slot: &[&str],
    orphaned_symlinks: &[String],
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
    let own_paths: BTreeSet<&str> = contents.iter().map(ContentEntry::path).collect();
    let mut protected_symlinks: BTreeSet<String> = orphaned_symlinks.iter().cloned().collect();

    // Portage processes symlinks second-to-last and directories last. A
    // "dir" entry that is a symlink on disk is unmerged as one (`elif
    // file_type == "sym" or (file_type == "dir" and islink)`,
    // vartree.py:3079).
    let is_symlink = |path: &str| -> Result<bool, UnmergeError> {
        Ok(
            match std::fs::symlink_metadata(safe_contents_path(&root, path)?) {
                Ok(metadata) => metadata.file_type().is_symlink(),
                Err(_) => false,
            },
        )
    };
    let mut nondirs = Vec::new();
    for entry in contents {
        if !matches!(entry, ContentEntry::Dir { .. }) || is_symlink(entry.path())? {
            nondirs.push(entry);
        }
    }
    nondirs.sort_by_key(|entry| {
        matches!(
            entry,
            ContentEntry::Symlink { .. } | ContentEntry::RecordedSymlink { .. }
        )
    });
    for &entry in &nondirs {
        // The directory-symlink check of the "sym" branch (vartree.py:3083-3134)
        // comes before the port's other-owner rule, so a symlink another
        // package installed files through is reported as protected.
        if matches!(
            entry,
            ContentEntry::Symlink { .. }
                | ContentEntry::RecordedSymlink { .. }
                | ContentEntry::Dir { .. }
        ) && keeps_directory_symlink(&root, entry.path(), &own_paths)?
        {
            protected_symlinks.insert(entry.path().to_string());
            continue;
        }
        if owned_by_others.contains(entry.path()) {
            kept_files.push(entry.path().to_string());
            continue;
        }
        match entry {
            ContentEntry::File { path, .. }
            | ContentEntry::Symlink { path, .. }
            | ContentEntry::Dir { path } => {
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
        }
    }

    // Remove owned directories deepest-first if now empty.
    let mut dirs: Vec<&String> = contents
        .iter()
        .filter(|entry| !nondirs.contains(entry))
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

    let mut elog = Vec::new();
    if !protected_symlinks.is_empty() {
        unmerge_protected_symlinks(
            &root,
            &mut protected_symlinks,
            &owned_by_others,
            others_in_slot,
            &mut removed,
            &mut elog,
        )?;
    }
    if !protected_symlinks.is_empty() {
        // vartree.py:3197-3215
        let mut lines = crate::session::python_textwrap(
            "One or more symlinks to directories have been preserved in order to ensure \
             that files installed via these symlinks remain accessible. This indicates that \
             the mentioned symlink(s) may be obsolete remnants of an old install, and it may \
             be appropriate to replace a given symlink with the directory that it points to.",
            72,
        );
        lines.push(String::new());
        lines.extend(
            protected_symlinks
                .iter()
                .map(|path| format!("\t{}", root.join(path).display())),
        );
        lines.push(String::new());
        elog.extend(lines.into_iter().map(|line| ("LOG", line)));
    }

    Ok(UnmergeResult {
        removed,
        kept_dirs,
        kept_files,
        elog,
    })
}

/// The entries of a replaced instance's CONTENTS that are symlinks to
/// directories on disk while an instance left in the slot lists them as a
/// "dir": those it installed files through. dblink._unmerge_pkgfiles keeps
/// such a path (it is owned by the other instance) and adds it to
/// `protected_symlinks` (vartree.py:3029-3061):
///
/// ```python
/// if (is_owned and islink and file_type in ("sym", "dir")
///         and statobj and stat.S_ISDIR(statobj.st_mode)):
///     symlink_orphan = False
///     for dblnk in others_in_slot:
///         parent_contents_key = dblnk._match_contents(relative_path)
///         ...
///         if dblnk.getcontents()[parent_contents_key][0] == "dir":
///             symlink_orphan = True
/// ```
pub fn orphaned_dir_symlinks(
    root: impl AsRef<Path>,
    contents: &[ContentEntry],
    others_in_slot: &[ContentEntry],
) -> Result<Vec<String>, UnmergeError> {
    let root = root.as_ref();
    let other_dirs: BTreeSet<&str> = others_in_slot
        .iter()
        .filter(|entry| matches!(entry, ContentEntry::Dir { .. }))
        .map(ContentEntry::path)
        .collect();
    let mut orphaned = Vec::new();
    for entry in contents {
        if !matches!(
            entry,
            ContentEntry::Symlink { .. }
                | ContentEntry::RecordedSymlink { .. }
                | ContentEntry::Dir { .. }
        ) || !other_dirs.contains(entry.path())
        {
            continue;
        }
        let path = safe_contents_path(root, entry.path())?;
        let is_link = std::fs::symlink_metadata(&path)
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        if is_link && path.is_dir() {
            orphaned.push(entry.path().to_string());
        }
    }
    Ok(orphaned)
}

/// Whether dblink._unmerge_pkgfiles keeps the symlink at `path` because it
/// points to a directory holding something other than regular files this
/// package owns (vartree.py:3083-3134, bug #326685):
///
/// ```python
/// if islink and statobj and stat.S_ISDIR(statobj.st_mode) and obj.startswith(real_root):
///     ...
///     if target_dir_contents:
///         all_owned = True
///         for child in target_dir_contents:
///             child = os.path.join(relative_path, child)
///             if not self.isowner(child):
///                 all_owned = False; break
///             try: child_lstat = os.lstat(...)
///             except OSError: continue
///             if not stat.S_ISREG(child_lstat.st_mode):
///                 all_owned = False; break
///         if not all_owned:
///             protected_symlinks.setdefault(...).append(relative_path)
/// ```
fn keeps_directory_symlink(
    root: &Path,
    path: &str,
    own_paths: &BTreeSet<&str>,
) -> Result<bool, UnmergeError> {
    let destination = safe_contents_path(root, path)?;
    let is_link = std::fs::symlink_metadata(&destination)
        .is_ok_and(|metadata| metadata.file_type().is_symlink());
    if !is_link || !destination.is_dir() {
        return Ok(false);
    }
    let Ok(children) = std::fs::read_dir(&destination) else {
        return Ok(false);
    };
    for child in children {
        let Ok(child) = child else {
            continue;
        };
        let relative = format!("{path}/{}", child.file_name().to_string_lossy());
        if !own_paths.contains(relative.as_str()) {
            return Ok(true);
        }
        match std::fs::symlink_metadata(child.path()) {
            Ok(metadata) if !metadata.file_type().is_file() => return Ok(true),
            _ => {}
        }
    }
    Ok(false)
}

/// dblink._unmerge_protected_symlinks (vartree.py:3229-3321): keep every
/// protected symlink when an instance left in the slot owns one of them;
/// otherwise log the search, and when no other installed package owns
/// them, remove them and then the parent directories they leave empty.
fn unmerge_protected_symlinks(
    root: &Path,
    protected_symlinks: &mut BTreeSet<String>,
    owned_by_others: &BTreeSet<&str>,
    others_in_slot: &[&str],
    removed: &mut Vec<String>,
    elog: &mut Vec<super::collision::ElogLine>,
) -> Result<(), UnmergeError> {
    if protected_symlinks
        .iter()
        .any(|path| others_in_slot.contains(&path.as_str()))
    {
        return Ok(());
    }
    let mut msg = vec![
        String::new(),
        "Directory symlink(s) may need protection:".to_string(),
        String::new(),
    ];
    msg.extend(
        protected_symlinks
            .iter()
            .map(|path| format!("\t{}", root.join(path).display())),
    );
    msg.extend(
        [
            "",
            "Use the UNINSTALL_IGNORE variable to exempt specific symlinks",
            "from the following search (see the make.conf man page).",
            "",
            "Searching all installed packages for files installed via above symlink(s)...",
            "",
        ]
        .map(str::to_string),
    );
    elog.extend(msg.into_iter().map(|line| ("LOG", line)));
    if protected_symlinks
        .iter()
        .any(|path| owned_by_others.contains(path.as_str()))
    {
        return Ok(());
    }
    elog.extend(
        [
            "The above directory symlink(s) are all safe to remove. Removing them now...",
            "",
        ]
        .map(|line| ("LOG", line.to_string())),
    );
    let mut parents = BTreeSet::new();
    for path in std::mem::take(protected_symlinks) {
        let mut parent = Path::new(&path).parent();
        while let Some(dir) = parent.filter(|dir| !dir.as_os_str().is_empty()) {
            parents.insert(dir.to_string_lossy().into_owned());
            parent = dir.parent();
        }
        if remove_path(&safe_contents_path(root, &path)?, false)? {
            removed.push(path);
        }
    }
    // _unmerge_dirs pops the sorted set from its end: the deepest first.
    for dir in parents.iter().rev() {
        let destination = safe_contents_path(root, dir)?;
        if is_empty_dir(&destination) && remove_path(&destination, true)? {
            removed.push(dir.clone());
        }
    }
    Ok(())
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
                // A package may install through a directory symlink it
                // found in ROOT (dblink.mergeme keeps "a symlink to an
                // existing directory", vartree.py:5755-5760), so CONTENTS
                // lists paths below it; it must still resolve inside ROOT.
                Ok(metadata)
                    if metadata.file_type().is_symlink()
                        && !destination
                            .canonicalize()
                            .is_ok_and(|target| target.starts_with(root) && target.is_dir()) =>
                {
                    return Err(unsafe_contents_path(
                        path,
                        "symlinked parent is not allowed",
                    ));
                }
                Ok(metadata) if metadata.file_type().is_symlink() => {}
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
