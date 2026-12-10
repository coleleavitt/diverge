//! Install-image to root merge transaction.
//!
//! After a build produces an install image (`D`), emerge merges it into the
//! live root, recording every installed path and applying CONFIG_PROTECT so an
//! admin's edited config files are not clobbered. This module models that as an
//! explicit, isolated-root transaction: it takes the image dir and the target
//! root, detects collisions with files owned by *other* packages, applies
//! CONFIG_PROTECT, and records the merged file list (the VDB `CONTENTS`).
//!
//! Filesystem ownership is explicit: [`MergeTransaction`] carries its image
//! root, target root, and config-protect policy. All tests use temp roots.
//!
//! Reference:
//! - `research/portage/lib/portage/dbapi/vartree.py` (`dblink.merge`,
//!   `treewalk`, `mergeme`, collision-protect, CONFIG_PROTECT handling)
//! - `research/portage/lib/_emerge/EbuildMerge.py`, `PackageMerge.py`

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};

use super::config_protect::ConfigProtect;

// ponytail: libtool archives are normally tiny; use a streaming parser if a
// real package ever needs more than this bound.
const MAX_LAFILE_BYTES: u64 = 8 * 1024 * 1024;
// ponytail: this bounds hostile images without constraining real packages;
// raise it only if a legitimate package reaches the ceiling.
const MAX_TRANSACTION_CHANGES: usize = 1_000_000;

/// One entry recorded in a package's installed-file manifest (VDB CONTENTS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentEntry {
    /// A regular file: relative path plus its md5 and a marker for whether it
    /// was redirected to a `._cfg` protected name.
    File { path: String, protected: bool },
    /// A regular file loaded from an installed package's VDB `CONTENTS`, with
    /// the fingerprint Portage uses to avoid deleting locally modified files.
    RecordedFile {
        path: String,
        digest: String,
        mtime: u64,
    },
    /// A directory.
    Dir { path: String },
    /// A symlink: path and its target.
    Symlink { path: String, target: String },
    /// A symlink loaded from VDB `CONTENTS`, including its recorded mtime.
    RecordedSymlink {
        path: String,
        target: String,
        mtime: u64,
    },
    /// A named pipe recorded by Portage as a `fif` CONTENTS entry.
    Fifo { path: String },
    /// A character or block device recorded as a `dev` CONTENTS entry.
    Device { path: String },
}

impl ContentEntry {
    /// The root-relative path this entry occupies.
    pub fn path(&self) -> &str {
        match self {
            Self::File { path, .. }
            | Self::RecordedFile { path, .. }
            | Self::Dir { path }
            | Self::Symlink { path, .. }
            | Self::RecordedSymlink { path, .. }
            | Self::Fifo { path }
            | Self::Device { path } => path,
        }
    }
}

/// Error raised during a merge.
#[derive(Debug)]
pub enum MergeError {
    /// The install image directory does not exist.
    MissingImage(PathBuf),
    /// A file in the image collides with a file owned by another package.
    Collision { path: String, owner: String },
    /// The image contains a special node that cannot be reproduced safely.
    UnsupportedFileType { path: String, kind: String },
    /// A `FEATURES=fixlafiles` candidate is malformed or exceeds its read cap.
    InvalidLaFile { path: String, reason: String },
    /// An I/O error during the merge.
    Io(String),
}

impl fmt::Display for MergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingImage(path) => write!(f, "install image not found: '{}'", path.display()),
            Self::Collision { path, owner } => {
                write!(f, "file collision at '{path}' (owned by {owner})")
            }
            Self::UnsupportedFileType { path, kind } => {
                write!(f, "unsupported {kind} in install image at '{path}'")
            }
            Self::InvalidLaFile { path, reason } => {
                write!(f, "invalid libtool archive at '{path}': {reason}")
            }
            Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for MergeError {}

/// The result of a successful merge: the recorded CONTENTS list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeResult {
    pub contents: Vec<ContentEntry>,
    /// Updated Portage config-memory mapping (`root-relative path -> incoming MD5`).
    pub config_memory: BTreeMap<String, String>,
    /// Each non-directory that blocked the installation of a directory and
    /// was renamed out of its way (dblink.mergeme, vartree.py:5761-5785):
    /// (the path, its backup name), in merge order.
    pub blocked_directories: Vec<(PathBuf, PathBuf)>,
}

impl MergeResult {
    /// The root-relative paths that were installed.
    pub fn installed_paths(&self) -> Vec<String> {
        self.contents.iter().map(|e| e.path().to_string()).collect()
    }
}

/// A merge transaction from an install image into a target root.
pub struct MergeTransaction<'a> {
    image: PathBuf,
    root: PathBuf,
    protect: &'a ConfigProtect,
    /// cpv -> set of root-relative paths it already owns, for collision checks.
    owned_by_others: Vec<(String, BTreeSet<String>)>,
    replaced_paths: BTreeSet<String>,
    installed_baselines: BTreeMap<String, ProtectedBaseline>,
    config_protect_if_modified: bool,
    config_memory: BTreeMap<String, String>,
    use_config_memory: bool,
    collision_protect: bool,
    protect_owned: bool,
    copy_xattrs: bool,
    exclude_xattrs: Vec<OsString>,
    fix_lafiles: bool,
}

#[derive(Debug, Clone)]
enum ProtectedBaseline {
    FileDigest(String),
    SymlinkTarget(String),
}

#[derive(Debug)]
enum Undo {
    Remove(PathBuf),
    Restore {
        destination: PathBuf,
        backup: PathBuf,
    },
}

#[derive(Debug, Default)]
struct MergeJournal {
    undo: Vec<Undo>,
    cleanup: Vec<PathBuf>,
    visible_backups: Vec<(PathBuf, PathBuf)>,
    next_path: u64,
}

impl MergeJournal {
    fn reserve_action(&mut self, cleanup: bool) -> Result<(), MergeError> {
        if self.undo.len() >= MAX_TRANSACTION_CHANGES {
            return Err(MergeError::Io(format!(
                "merge transaction exceeds {MAX_TRANSACTION_CHANGES} filesystem changes"
            )));
        }
        self.undo
            .try_reserve(1)
            .map_err(|error| MergeError::Io(format!("unable to grow merge journal: {error}")))?;
        if cleanup {
            self.cleanup.try_reserve(1).map_err(|error| {
                MergeError::Io(format!("unable to grow merge backup journal: {error}"))
            })?;
        }
        Ok(())
    }

    fn staging_path(&mut self, parent: &Path, kind: &str) -> Result<PathBuf, MergeError> {
        for _ in 0..128 {
            let candidate = parent.join(format!(
                ".diverge-{kind}-{}-{}",
                std::process::id(),
                self.next_path
            ));
            self.next_path += 1;
            match std::fs::symlink_metadata(&candidate) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(candidate);
                }
                Ok(_) => continue,
                Err(error) => {
                    return Err(MergeError::Io(format!("{}: {error}", candidate.display())));
                }
            }
        }
        Err(MergeError::Io(format!(
            "unable to allocate transaction path under {}",
            parent.display()
        )))
    }

    fn created(&mut self, path: &Path) {
        self.undo.push(Undo::Remove(path.to_path_buf()));
    }

    fn move_to_visible_backup(
        &mut self,
        destination: &Path,
        backup: &Path,
    ) -> Result<(), MergeError> {
        self.reserve_action(false)?;
        std::fs::rename(destination, backup)
            .map_err(|error| MergeError::Io(format!("{}: {error}", destination.display())))?;
        self.undo.push(Undo::Restore {
            destination: destination.to_path_buf(),
            backup: backup.to_path_buf(),
        });
        self.visible_backups
            .push((destination.to_path_buf(), backup.to_path_buf()));
        Ok(())
    }

    fn activate(&mut self, staged: &Path, destination: &Path) -> Result<(), MergeError> {
        if staged.parent() != destination.parent() {
            return Err(MergeError::Io(format!(
                "staged path {} is not beside destination {}",
                staged.display(),
                destination.display()
            )));
        }

        let replaced = match std::fs::symlink_metadata(destination) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                return Err(MergeError::Io(format!(
                    "{} exists and is a directory",
                    destination.display()
                )));
            }
            Ok(_) => {
                self.reserve_action(true)?;
                let parent = destination.parent().unwrap_or_else(|| Path::new("."));
                let backup = self.staging_path(parent, "rollback")?;
                std::fs::rename(destination, &backup).map_err(|error| {
                    MergeError::Io(format!("{}: {error}", destination.display()))
                })?;
                self.undo.push(Undo::Restore {
                    destination: destination.to_path_buf(),
                    backup: backup.clone(),
                });
                self.cleanup.push(backup);
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.reserve_action(false)?;
                false
            }
            Err(error) => {
                return Err(MergeError::Io(format!(
                    "{}: {error}",
                    destination.display()
                )));
            }
        };

        std::fs::rename(staged, destination)
            .map_err(|error| MergeError::Io(format!("{}: {error}", destination.display())))?;
        if !replaced {
            self.created(destination);
        }
        Ok(())
    }

    fn rollback(&mut self) -> Result<(), MergeError> {
        let mut first_error = None;
        while let Some(action) = self.undo.pop() {
            let result = match action {
                Undo::Remove(path) => remove_any(&path),
                Undo::Restore {
                    destination,
                    backup,
                } => remove_any(&destination).and_then(|()| std::fs::rename(backup, destination)),
            };
            if let Err(error) = result
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        if let Some(error) = first_error {
            Err(MergeError::Io(format!("merge rollback failed: {error}")))
        } else {
            Ok(())
        }
    }

    fn commit(mut self) {
        self.undo.clear();
        for backup in self.cleanup {
            let _ = remove_any(&backup);
        }
    }
}

/// A filesystem merge whose rollback journal is retained until its caller has
/// durably recorded associated package metadata.
#[must_use = "dropping a pending merge rolls back its filesystem changes"]
pub struct PendingMerge {
    result: MergeResult,
    journal: Option<MergeJournal>,
}

impl PendingMerge {
    pub fn result(&self) -> &MergeResult {
        &self.result
    }

    pub fn result_mut(&mut self) -> &mut MergeResult {
        &mut self.result
    }

    /// Makes the merged filesystem state permanent and removes backups.
    pub fn commit(mut self) -> MergeResult {
        if let Some(journal) = self.journal.take() {
            journal.commit();
        }
        std::mem::take(&mut self.result)
    }

    /// Restores every replaced filesystem object and removes newly-created
    /// paths from this merge.
    pub fn rollback(mut self) -> Result<(), MergeError> {
        self.journal
            .take()
            .map_or(Ok(()), |mut journal| journal.rollback())
    }
}

impl Drop for PendingMerge {
    fn drop(&mut self) {
        if let Some(mut journal) = self.journal.take() {
            let _ = journal.rollback();
        }
    }
}

impl<'a> MergeTransaction<'a> {
    /// Creates a transaction merging `image` into `root` under `protect`.
    pub fn new(
        image: impl Into<PathBuf>,
        root: impl Into<PathBuf>,
        protect: &'a ConfigProtect,
    ) -> Self {
        Self {
            image: image.into(),
            root: root.into(),
            protect,
            owned_by_others: Vec::new(),
            replaced_paths: BTreeSet::new(),
            installed_baselines: BTreeMap::new(),
            config_protect_if_modified: false,
            config_memory: BTreeMap::new(),
            use_config_memory: true,
            collision_protect: false,
            protect_owned: false,
            copy_xattrs: false,
            exclude_xattrs: Vec::new(),
            fix_lafiles: false,
        }
    }

    /// Registers paths owned by an already-installed package, so a collision is
    /// reported if the new image would overwrite one of them.
    pub fn with_existing_owner(mut self, cpv: impl Into<String>, paths: &[&str]) -> Self {
        self.protect_owned = true;
        self.owned_by_others.insert(
            0,
            (
                cpv.into(),
                paths
                    .iter()
                    .map(|p| p.trim_start_matches('/').to_string())
                    .collect(),
            ),
        );
        self
    }

    /// Enables or disables `FEATURES=protect-owned` collision failures.
    pub fn with_protect_owned(mut self, enabled: bool) -> Self {
        self.protect_owned = enabled;
        self
    }

    /// Enables or disables `FEATURES=collision-protect` for any pre-existing
    /// unprotected filesystem object, whether or not a package owns it.
    pub fn with_collision_protect(mut self, enabled: bool) -> Self {
        self.collision_protect = enabled;
        self
    }

    /// Registers paths owned by package instances being replaced. Portage does
    /// not treat these as collisions during an upgrade.
    pub fn with_replaced_paths(mut self, paths: &[&str]) -> Self {
        self.replaced_paths.extend(
            paths
                .iter()
                .map(|path| path.trim_start_matches('/').to_string()),
        );
        self
    }

    /// Supplies the installed instance's CONTENTS. This is independent of
    /// `config-protect-if-modified`: Portage also uses it to notice a config
    /// file that an administrator deleted or renamed.
    pub fn with_installed_contents(mut self, contents: &[ContentEntry]) -> Self {
        self.load_installed_baselines(contents);
        self
    }

    /// Enables `FEATURES=config-protect-if-modified` using the replaced
    /// package's fingerprinted VDB CONTENTS as the installed baseline.
    pub fn with_config_protect_if_modified(mut self, contents: &[ContentEntry]) -> Self {
        self.config_protect_if_modified = true;
        self.load_installed_baselines(contents);
        self
    }

    fn load_installed_baselines(&mut self, contents: &[ContentEntry]) {
        for entry in contents {
            match entry {
                ContentEntry::RecordedFile { path, digest, .. } => {
                    self.installed_baselines
                        .insert(path.clone(), ProtectedBaseline::FileDigest(digest.clone()));
                }
                ContentEntry::RecordedSymlink { path, target, .. } => {
                    self.installed_baselines.insert(
                        path.clone(),
                        ProtectedBaseline::SymlinkTarget(target.clone()),
                    );
                }
                _ => {}
            }
        }
    }

    /// Supplies Portage's persistent config-memory digest mapping.
    pub fn with_config_memory(mut self, config_memory: &BTreeMap<String, String>) -> Self {
        self.config_memory = config_memory.clone();
        self
    }

    /// Implements emerge's `--noconfmem`: remembered updates are not skipped.
    pub fn without_config_memory(mut self) -> Self {
        self.use_config_memory = false;
        self
    }

    /// Enables `FEATURES=xattr`, excluding exact attribute names configured by
    /// `PORTAGE_XATTR_EXCLUDE`.
    pub fn with_xattrs<I, S>(mut self, exclude: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.copy_xattrs = true;
        self.exclude_xattrs = exclude
            .into_iter()
            .map(|name| name.as_ref().to_os_string())
            .collect();
        self
    }

    /// Enables `FEATURES=fixlafiles` rewriting for regular `.la` image files.
    pub fn with_fix_lafiles(mut self, enabled: bool) -> Self {
        self.fix_lafiles = enabled;
        self
    }

    /// Returns the owner cpv of a path already owned by another package.
    fn collision_owner(&self, rel: &str) -> Option<&str> {
        self.owned_by_others
            .iter()
            .find(|(_, paths)| paths.contains(rel))
            .map(|(cpv, _)| cpv.as_str())
    }

    fn protected_path_was_modified(&self, rel: &str, dest: &Path) -> bool {
        if !self.config_protect_if_modified {
            return true;
        }
        match self.installed_baselines.get(rel) {
            Some(ProtectedBaseline::FileDigest(expected)) => {
                let Ok(Some(actual)) = crate::manifest::checksum_file(dest, "MD5") else {
                    return true;
                };
                !actual.eq_ignore_ascii_case(expected)
            }
            Some(ProtectedBaseline::SymlinkTarget(expected)) => match std::fs::read_link(dest) {
                Ok(target) => target.to_string_lossy() != expected.as_str(),
                Err(_) => true,
            },
            None => true,
        }
    }

    fn copy_extended_attributes(
        &self,
        src: &Path,
        dest: &Path,
        mode: crate::xattr::SymlinkMode,
    ) -> Result<(), MergeError> {
        if !self.copy_xattrs {
            return Ok(());
        }
        let excluded_names = self.excluded_extended_attributes(src, mode)?;
        let excluded: Vec<&OsStr> = excluded_names.iter().map(OsString::as_os_str).collect();
        crate::xattr::copy(src, dest, mode, &excluded)
            .map_err(|error| MergeError::Io(format!("{}: {error}", dest.display())))
    }

    fn excluded_extended_attributes(
        &self,
        src: &Path,
        mode: crate::xattr::SymlinkMode,
    ) -> Result<Vec<OsString>, MergeError> {
        if !self.copy_xattrs || self.exclude_xattrs.is_empty() {
            return Ok(Vec::new());
        }
        let names = crate::xattr::list(src, mode)
            .map_err(|error| MergeError::Io(format!("{}: {error}", src.display())))?;
        let mut excluded = Vec::new();
        for name in names {
            for pattern in &self.exclude_xattrs {
                if crate::xattr::matches_pattern(&name, pattern)
                    .map_err(|error| MergeError::Io(error.to_string()))?
                {
                    excluded.push(name);
                    break;
                }
            }
        }
        Ok(excluded)
    }

    fn preflight_collisions(&self) -> Result<(), MergeError> {
        if !(self.collision_protect || self.protect_owned) {
            return Ok(());
        }
        self.preflight_collision_dir(&self.image)
    }

    fn preflight_collision_dir(&self, dir: &Path) -> Result<(), MergeError> {
        let entries = std::fs::read_dir(dir)
            .map_err(|error| MergeError::Io(format!("{}: {error}", dir.display())))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| MergeError::Io(format!("{}: {error}", dir.display())))?;
            let source = entry.path();
            let kind = entry
                .file_type()
                .map_err(|error| MergeError::Io(format!("{}: {error}", source.display())))?;
            let rel = self.relative(&source);
            let destination = self.root.join(&rel);
            if kind.is_dir() {
                match std::fs::symlink_metadata(&destination) {
                    // _collision_protect checks only the image's files and
                    // symlinks (vartree.py:3986-3988); lstat of a file below a
                    // directory symlink succeeds, so the symlink itself is
                    // no collision.
                    Ok(metadata) if metadata.file_type().is_symlink() && destination.is_dir() => {}
                    Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
                        self.check_existing_collision(&rel)?;
                        continue;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(MergeError::Io(format!(
                            "{}: {error}",
                            destination.display()
                        )));
                    }
                }
                self.preflight_collision_dir(&source)?;
                continue;
            }
            if !(kind.is_file() || kind.is_symlink()) {
                continue;
            }
            match std::fs::symlink_metadata(&destination) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(MergeError::Io(format!(
                        "{}: {error}",
                        destination.display()
                    )));
                }
                Ok(_) => {}
            }
            self.check_existing_collision(&rel)?;
        }
        Ok(())
    }

    fn check_existing_collision(&self, rel: &str) -> Result<(), MergeError> {
        if self.replaced_paths.contains(rel) || self.protect.is_protected(&format!("/{rel}")) {
            return Ok(());
        }
        if self.protect_owned
            && let Some(owner) = self.collision_owner(rel)
        {
            return Err(MergeError::Collision {
                path: rel.to_string(),
                owner: owner.to_string(),
            });
        }
        if self.collision_protect {
            return Err(MergeError::Collision {
                path: rel.to_string(),
                owner: self
                    .collision_owner(rel)
                    .unwrap_or("unowned filesystem object")
                    .to_string(),
            });
        }
        Ok(())
    }

    /// Executes the merge: walk the image depth-first, create directories,
    /// copy files (redirecting protected existing configs to `._cfg` names),
    /// and reproduce symlinks. Returns the recorded CONTENTS.
    pub fn run(&self) -> Result<MergeResult, MergeError> {
        Ok(self.run_pending()?.commit())
    }

    /// Executes the merge while retaining its rollback journal. Callers that
    /// persist VDB/config state after filesystem installation should commit only
    /// after those writes succeed. Dropping the pending merge rolls it back.
    pub fn run_pending(&self) -> Result<PendingMerge, MergeError> {
        if !self.image.is_dir() {
            return Err(MergeError::MissingImage(self.image.clone()));
        }
        reject_unsafe_root(&self.root)?;

        let mut journal = MergeJournal::default();
        let mut config_memory = self.config_memory.clone();
        let result = (|| {
            ensure_dir(&self.root, &self.root, &mut journal)?;
            self.preflight_collisions()?;
            let mut contents = Vec::new();
            let mut hardlinks = HashMap::new();
            self.merge_dir(
                &self.image,
                &mut contents,
                &mut hardlinks,
                &mut config_memory,
                &mut journal,
            )?;
            contents.sort_by(|a, b| a.path().cmp(b.path()));
            Ok(MergeResult {
                contents,
                config_memory,
                blocked_directories: journal.visible_backups.clone(),
            })
        })();

        match result {
            Ok(result) => Ok(PendingMerge {
                result,
                journal: Some(journal),
            }),
            Err(error) => match journal.rollback() {
                Ok(()) => Err(error),
                Err(rollback) => Err(MergeError::Io(format!("{error}; {rollback}"))),
            },
        }
    }

    fn merge_dir(
        &self,
        dir: &Path,
        contents: &mut Vec<ContentEntry>,
        hardlinks: &mut HashMap<(u64, u64, bool), PathBuf>,
        config_memory: &mut BTreeMap<String, String>,
        journal: &mut MergeJournal,
    ) -> Result<(), MergeError> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| MergeError::Io(format!("{}: {e}", dir.display())))?
            .collect::<Result<_, _>>()
            .map_err(|e| MergeError::Io(format!("{}: {e}", dir.display())))?;
        entries.sort_by_key(|entry| {
            let symlink = entry.file_type().is_ok_and(|kind| kind.is_symlink());
            (symlink, entry.file_name())
        });

        for entry in entries {
            let src = entry.path();
            let rel = self.relative(&src);
            let file_type = entry
                .file_type()
                .map_err(|e| MergeError::Io(format!("{}: {e}", src.display())))?;

            if file_type.is_symlink() {
                self.merge_symlink(&src, &rel, contents, config_memory, journal)?;
            } else if file_type.is_dir() {
                self.merge_subdir(&src, &rel, contents, hardlinks, config_memory, journal)?;
            } else if file_type.is_file() {
                self.merge_file(&src, &rel, contents, hardlinks, config_memory, journal)?;
            } else {
                self.merge_special(&src, &rel, contents, journal)?;
            }
        }
        Ok(())
    }

    fn merge_subdir(
        &self,
        src: &Path,
        rel: &str,
        contents: &mut Vec<ContentEntry>,
        hardlinks: &mut HashMap<(u64, u64, bool), PathBuf>,
        config_memory: &mut BTreeMap<String, String>,
        journal: &mut MergeJournal,
    ) -> Result<(), MergeError> {
        let dest = self.root.join(rel);
        // dblink.mergeme (vartree.py:5755-5760): "a symlink to an existing
        // directory will work for us; keep it", the package merges through
        // it. Any other non-directory is renamed out of the way.
        let dest_existed = match std::fs::symlink_metadata(&dest) {
            Ok(metadata) if metadata.file_type().is_symlink() && dest.is_dir() => {
                directory_symlink_in_root(&self.root, &dest)?;
                true
            }
            Ok(metadata) if metadata.is_dir() => true,
            Ok(_) => {
                let backup = new_backup_path(&dest)?;
                journal.move_to_visible_backup(&dest, &backup)?;
                false
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(MergeError::Io(format!("{}: {error}", dest.display())));
            }
        };
        ensure_dir(&self.root, &dest, journal)?;
        contents.push(ContentEntry::Dir {
            path: rel.to_string(),
        });
        self.merge_dir(src, contents, hardlinks, config_memory, journal)?;
        if !dest_existed {
            let permissions = std::fs::metadata(src)
                .map_err(|e| MergeError::Io(format!("{}: {e}", src.display())))?
                .permissions();
            copy_owner(src, &dest, false)?;
            std::fs::set_permissions(&dest, permissions)
                .map_err(|e| MergeError::Io(format!("{}: {e}", dest.display())))?;
            self.copy_extended_attributes(src, &dest, crate::xattr::SymlinkMode::Follow)?;
        }
        Ok(())
    }

    fn merge_symlink(
        &self,
        src: &Path,
        rel: &str,
        contents: &mut Vec<ContentEntry>,
        config_memory: &mut BTreeMap<String, String>,
        journal: &mut MergeJournal,
    ) -> Result<(), MergeError> {
        let target = std::fs::read_link(src)
            .map_err(|e| MergeError::Io(format!("{}: {e}", src.display())))?;
        let source_digest = digest_bytes(target.as_os_str().as_encoded_bytes())?;
        let dest = self.root.join(rel);
        let abs = format!("/{rel}");
        let destination_metadata = std::fs::symlink_metadata(&dest).ok();
        let dest_exists = destination_metadata.is_some();
        let protected_scope = self.protect.is_protected(&abs)
            && (dest_exists || self.installed_baselines.contains_key(rel));
        let mut reused = false;
        let final_dest = if protected_scope
            && !(dest_exists
                && (!self.protected_path_was_modified(rel, &dest)
                    || symlink_target_matches(&dest, &target)))
        {
            let basename = file_name(rel);
            if let Some(existing) = matching_protected_symlink(&dest, &basename, &target) {
                reused = true;
                config_memory.insert(rel.to_string(), source_digest.clone());
                existing
            } else if dest_exists
                && self.use_config_memory
                && config_memory.get(rel) == Some(&source_digest)
            {
                let metadata = std::fs::symlink_metadata(src)
                    .map_err(|error| MergeError::Io(format!("{}: {error}", src.display())))?;
                contents.push(ContentEntry::RecordedSymlink {
                    path: rel.to_string(),
                    target: target.to_string_lossy().into_owned(),
                    mtime: modified_seconds(&metadata).unwrap_or(0),
                });
                return Ok(());
            } else {
                config_memory.insert(rel.to_string(), source_digest);
                let siblings = siblings_of(&dest);
                let name = ConfigProtect::protect_filename(&basename, &siblings, true);
                dest.with_file_name(name)
            }
        } else if destination_metadata
            .is_some_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
        {
            config_memory.remove(rel);
            new_backup_path(&dest)?
        } else {
            config_memory.remove(rel);
            dest
        };
        if reused {
            contents.push(ContentEntry::Symlink {
                path: self.relative(&final_dest),
                target: target.to_string_lossy().into_owned(),
            });
            return Ok(());
        }

        ensure_parent(&self.root, &final_dest, journal)?;
        let parent = final_dest.parent().unwrap_or_else(|| Path::new("."));
        let staged = journal.staging_path(parent, "symlink")?;
        let stage_result = (|| {
            symlink(&target, &staged)?;
            copy_owner(src, &staged, true)?;
            self.copy_extended_attributes(src, &staged, crate::xattr::SymlinkMode::NoFollow)?;
            journal.activate(&staged, &final_dest)
        })();
        if stage_result.is_err() {
            let _ = remove_any(&staged);
        }
        stage_result?;
        contents.push(ContentEntry::Symlink {
            path: self.relative(&final_dest),
            target: target.to_string_lossy().into_owned(),
        });
        Ok(())
    }

    fn merge_special(
        &self,
        src: &Path,
        rel: &str,
        contents: &mut Vec<ContentEntry>,
        journal: &mut MergeJournal,
    ) -> Result<(), MergeError> {
        let dest = self.root.join(rel);
        let kind = special_file_kind(src, rel)?;
        match std::fs::symlink_metadata(&dest) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ensure_parent(&self.root, &dest, journal)?;
                let parent = dest.parent().unwrap_or_else(|| Path::new("."));
                let staged = journal.staging_path(parent, "special")?;
                let stage_result = (|| {
                    clone_special_file(src, &staged, rel, kind)?;
                    self.copy_extended_attributes(src, &staged, crate::xattr::SymlinkMode::Follow)?;
                    journal.activate(&staged, &dest)
                })();
                if stage_result.is_err() {
                    let _ = remove_any(&staged);
                }
                stage_result?;
            }
            Err(error) => {
                return Err(MergeError::Io(format!("{}: {error}", dest.display())));
            }
        }
        match kind {
            SpecialFileKind::Fifo => contents.push(ContentEntry::Fifo {
                path: rel.to_string(),
            }),
            SpecialFileKind::Device => contents.push(ContentEntry::Device {
                path: rel.to_string(),
            }),
        }
        Ok(())
    }

    fn merge_file(
        &self,
        src: &Path,
        rel: &str,
        contents: &mut Vec<ContentEntry>,
        hardlinks: &mut HashMap<(u64, u64, bool), PathBuf>,
        config_memory: &mut BTreeMap<String, String>,
        journal: &mut MergeJournal,
    ) -> Result<(), MergeError> {
        let rewritten = self.rewritten_lafile(src, rel)?;
        let dest = self.root.join(rel);
        ensure_parent(&self.root, &dest, journal)?;

        let abs = format!("/{rel}");
        let mut protected = false;
        let mut reused = false;
        let source_digest = file_digest(src, rewritten.as_deref())?;
        let destination_metadata = std::fs::symlink_metadata(&dest).ok();
        let dest_exists = destination_metadata.is_some();
        let protected_scope = self.protect.is_protected(&abs)
            && (dest_exists || self.installed_baselines.contains_key(rel));
        let final_dest = if protected_scope
            && !(dest_exists
                && (!self.protected_path_was_modified(rel, &dest)
                    || installed_file_matches(src, rewritten.as_deref(), &dest)))
        {
            let basename = file_name(rel);
            if let Some(existing) =
                matching_protected_file(&dest, &basename, src, rewritten.as_deref())
            {
                protected = true;
                reused = true;
                config_memory.insert(rel.to_string(), source_digest.clone());
                existing
            } else if dest_exists
                && self.use_config_memory
                && config_memory.get(rel) == Some(&source_digest)
            {
                let metadata = std::fs::metadata(src)
                    .map_err(|error| MergeError::Io(format!("{}: {error}", src.display())))?;
                contents.push(ContentEntry::RecordedFile {
                    path: rel.to_string(),
                    digest: source_digest,
                    mtime: modified_seconds(&metadata).unwrap_or(0),
                });
                return Ok(());
            } else {
                protected = true;
                config_memory.insert(rel.to_string(), source_digest);
                let siblings = siblings_of(&dest);
                let name = ConfigProtect::protect_filename(&basename, &siblings, true);
                dest.with_file_name(name)
            }
        } else if destination_metadata
            .is_some_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
        {
            config_memory.remove(rel);
            new_backup_path(&dest)?
        } else {
            config_memory.remove(rel);
            dest.clone()
        };

        if reused {
            contents.push(self.file_entry(rel, &final_dest, protected)?);
            return Ok(());
        }

        prepare_file_destination(&self.root, &final_dest)?;
        let metadata = std::fs::metadata(src)
            .map_err(|e| MergeError::Io(format!("{}: {e}", src.display())))?;
        let identity = hardlink_identity(&metadata)
            .map(|(device, inode)| (device, inode, rewritten.is_some()));
        let linked = match identity.and_then(|key| hardlinks.get(&key)) {
            Some(candidate) => atomic_hardlink_replace(candidate, &final_dest, journal)?,
            None => false,
        };
        if !linked {
            let excluded_names =
                self.excluded_extended_attributes(src, crate::xattr::SymlinkMode::Follow)?;
            let excluded: Vec<&OsStr> = excluded_names.iter().map(OsString::as_os_str).collect();
            let result = atomic_copy_replace(
                src,
                &final_dest,
                crate::file_copy::CopyOptions {
                    copy_xattrs: self.copy_xattrs,
                    exclude_xattrs: &excluded,
                },
                rewritten.as_deref(),
                journal,
            )?;
            if !result.ownership_preserved {
                return Err(MergeError::Io(format!(
                    "{}: unable to preserve file ownership",
                    final_dest.display()
                )));
            }
        } else {
            self.copy_extended_attributes(src, &final_dest, crate::xattr::SymlinkMode::Follow)?;
        }
        if let Some(identity) = identity {
            hardlinks.insert(identity, final_dest.clone());
        }

        contents.push(self.file_entry(rel, &final_dest, protected)?);
        Ok(())
    }

    /// The CONTENTS entry of a merged file. dblink records a protected
    /// config under its real name (`obj /etc/foo.conf <md5> <mtime>`, the
    /// new version's digest and mtime) although it was written as
    /// `._cfgNNNN_foo.conf`.
    fn file_entry(
        &self,
        rel: &str,
        final_dest: &Path,
        protected: bool,
    ) -> Result<ContentEntry, MergeError> {
        if !protected {
            return Ok(ContentEntry::File {
                path: self.relative(final_dest),
                protected,
            });
        }
        let io =
            |error: std::io::Error| MergeError::Io(format!("{}: {error}", final_dest.display()));
        // MD5 is always a supported algorithm, so the digest is always Some.
        let digest = crate::manifest::checksum_file(final_dest, "MD5")
            .map_err(io)?
            .unwrap_or_default();
        let mtime = std::fs::metadata(final_dest)
            .and_then(|metadata| metadata.modified())
            .map_err(io)?
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        Ok(ContentEntry::RecordedFile {
            path: rel.trim_start_matches('/').to_string(),
            digest,
            mtime,
        })
    }

    fn rewritten_lafile(&self, src: &Path, rel: &str) -> Result<Option<Vec<u8>>, MergeError> {
        use std::io::Read;

        if !self.fix_lafiles
            || !src
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().ends_with(b".la"))
        {
            return Ok(None);
        }
        let file = std::fs::File::open(src)
            .map_err(|error| MergeError::Io(format!("{}: {error}", src.display())))?;
        let size = file
            .metadata()
            .map_err(|error| MergeError::Io(format!("{}: {error}", src.display())))?
            .len();
        if size > MAX_LAFILE_BYTES {
            return Err(MergeError::InvalidLaFile {
                path: rel.to_string(),
                reason: format!("file exceeds {MAX_LAFILE_BYTES} byte limit"),
            });
        }
        let mut contents = Vec::with_capacity(size as usize);
        file.take(MAX_LAFILE_BYTES + 1)
            .read_to_end(&mut contents)
            .map_err(|error| MergeError::Io(format!("{}: {error}", src.display())))?;
        if contents.len() as u64 > MAX_LAFILE_BYTES {
            return Err(MergeError::InvalidLaFile {
                path: rel.to_string(),
                reason: format!("file exceeds {MAX_LAFILE_BYTES} byte limit"),
            });
        }
        crate::util::rewrite_lafile(&contents).map_err(|error| MergeError::InvalidLaFile {
            path: rel.to_string(),
            reason: error.to_string(),
        })
    }

    fn relative(&self, path: &Path) -> String {
        // Path relative to whichever root it lives under (image or target).
        let stripped = path
            .strip_prefix(&self.image)
            .or_else(|_| path.strip_prefix(&self.root))
            .unwrap_or(path);
        stripped.to_string_lossy().into_owned()
    }
}

#[derive(Debug, Clone, Copy)]
enum SpecialFileKind {
    Fifo,
    Device,
}

#[cfg(target_os = "linux")]
fn special_file_kind(src: &Path, rel: &str) -> Result<SpecialFileKind, MergeError> {
    use std::os::unix::fs::FileTypeExt;

    let file_type = std::fs::symlink_metadata(src)
        .map_err(|error| MergeError::Io(format!("{}: {error}", src.display())))?
        .file_type();
    if file_type.is_fifo() {
        Ok(SpecialFileKind::Fifo)
    } else if file_type.is_char_device() || file_type.is_block_device() {
        Ok(SpecialFileKind::Device)
    } else {
        Err(MergeError::UnsupportedFileType {
            path: rel.to_string(),
            kind: if file_type.is_socket() {
                "socket"
            } else {
                "special file"
            }
            .to_string(),
        })
    }
}

#[cfg(target_os = "linux")]
fn clone_special_file(
    src: &Path,
    dest: &Path,
    _rel: &str,
    _kind: SpecialFileKind,
) -> Result<(), MergeError> {
    use std::ffi::{CString, c_char};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = std::fs::symlink_metadata(src)
        .map_err(|error| MergeError::Io(format!("{}: {error}", src.display())))?;
    let path = CString::new(dest.as_os_str().as_bytes())
        .map_err(|_| MergeError::Io(format!("{} contains a NUL byte", dest.display())))?;
    unsafe extern "C" {
        fn mknod(pathname: *const c_char, mode: u32, dev: u64) -> i32;
    }
    if unsafe { mknod(path.as_ptr(), metadata.mode(), metadata.rdev()) } != 0 {
        return Err(MergeError::Io(format!(
            "{}: {}",
            dest.display(),
            std::io::Error::last_os_error()
        )));
    }
    copy_owner(src, dest, false)?;
    std::fs::set_permissions(
        dest,
        std::fs::Permissions::from_mode(metadata.mode() & 0o7777),
    )
    .map_err(|error| MergeError::Io(format!("{}: {error}", dest.display())))?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn special_file_kind(_src: &Path, rel: &str) -> Result<SpecialFileKind, MergeError> {
    Err(MergeError::UnsupportedFileType {
        path: rel.to_string(),
        kind: "special file on this platform".to_string(),
    })
}

#[cfg(not(target_os = "linux"))]
fn clone_special_file(
    _src: &Path,
    _dest: &Path,
    rel: &str,
    _kind: SpecialFileKind,
) -> Result<(), MergeError> {
    Err(MergeError::UnsupportedFileType {
        path: rel.to_string(),
        kind: "special file on this platform".to_string(),
    })
}

#[cfg(unix)]
fn hardlink_identity(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    (metadata.nlink() > 1).then(|| (metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn hardlink_identity(_metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn atomic_hardlink_replace(
    candidate: &Path,
    dest: &Path,
    journal: &mut MergeJournal,
) -> Result<bool, MergeError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let temporary = journal.staging_path(parent, "hardlink")?;
    match std::fs::hard_link(candidate, &temporary) {
        Ok(()) => {
            if let Err(error) = journal.activate(&temporary, dest) {
                let _ = remove_any(&temporary);
                return Err(error);
            }
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

fn atomic_copy_replace(
    source: &Path,
    destination: &Path,
    options: crate::file_copy::CopyOptions<'_>,
    replacement: Option<&[u8]>,
    journal: &mut MergeJournal,
) -> Result<crate::file_copy::CopyResult, MergeError> {
    use std::io::Write;

    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let temporary = journal.staging_path(parent, "copy")?;
    let result = match crate::file_copy::copy_file_with(source, &temporary, options) {
        Ok(result) => result,
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            return Err(MergeError::Io(format!(
                "{}: {error}",
                destination.display()
            )));
        }
    };
    if !result.ownership_preserved {
        let _ = std::fs::remove_file(&temporary);
        return Ok(result);
    }
    if let Some(replacement) = replacement {
        let update_result = (|| {
            let source_metadata = std::fs::metadata(source)?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&temporary)?;
            file.write_all(replacement)?;
            file.flush()?;
            std::fs::set_permissions(&temporary, source_metadata.permissions())?;
            file.set_times(std::fs::FileTimes::new().set_modified(source_metadata.modified()?))?;
            if options.copy_xattrs {
                crate::xattr::copy(
                    source,
                    &temporary,
                    crate::xattr::SymlinkMode::Follow,
                    options.exclude_xattrs,
                )?;
            }
            file.sync_all()
        })();
        if let Err(error) = update_result {
            let _ = std::fs::remove_file(&temporary);
            return Err(MergeError::Io(format!(
                "{}: {error}",
                destination.display()
            )));
        }
    }
    if let Err(error) = journal.activate(&temporary, destination) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(result)
}

#[cfg(unix)]
fn copy_owner(src: &Path, dest: &Path, symlink: bool) -> Result<(), MergeError> {
    use std::os::unix::fs::MetadataExt;

    let source = std::fs::symlink_metadata(src)
        .map_err(|error| MergeError::Io(format!("{}: {error}", src.display())))?;
    let destination = std::fs::symlink_metadata(dest)
        .map_err(|error| MergeError::Io(format!("{}: {error}", dest.display())))?;
    if source.uid() == destination.uid() && source.gid() == destination.gid() {
        return Ok(());
    }
    let result = if symlink {
        std::os::unix::fs::lchown(dest, Some(source.uid()), Some(source.gid()))
    } else {
        std::os::unix::fs::chown(dest, Some(source.uid()), Some(source.gid()))
    };
    result.map_err(|error| MergeError::Io(format!("{}: {error}", dest.display())))
}

#[cfg(not(unix))]
fn copy_owner(_src: &Path, _dest: &Path, _symlink: bool) -> Result<(), MergeError> {
    Ok(())
}

fn ensure_parent(root: &Path, dest: &Path, journal: &mut MergeJournal) -> Result<(), MergeError> {
    if let Some(parent) = dest.parent() {
        ensure_dir(root, parent, journal)?;
    }
    Ok(())
}

fn ensure_dir(root: &Path, dir: &Path, journal: &mut MergeJournal) -> Result<(), MergeError> {
    if !dir.starts_with(root) {
        return Err(MergeError::Io(format!(
            "{} escapes merge root {}",
            dir.display(),
            root.display()
        )));
    }
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => directory_symlink_in_root(root, dir),
        Ok(metadata) if metadata.is_dir() => ensure_under_root(root, dir),
        Ok(_) => Err(MergeError::Io(format!(
            "{} exists and is not a directory",
            dir.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if dir == root {
                journal.reserve_action(false)?;
                std::fs::create_dir(dir)
                    .map_err(|e| MergeError::Io(format!("{}: {e}", dir.display())))?;
                journal.created(dir);
                return ensure_under_root(root, dir);
            }
            if let Some(parent) = dir.parent()
                && parent != dir
            {
                ensure_dir(root, parent, journal)?;
            }
            journal.reserve_action(false)?;
            std::fs::create_dir(dir)
                .map_err(|e| MergeError::Io(format!("{}: {e}", dir.display())))?;
            journal.created(dir);
            ensure_under_root(root, dir)
        }
        Err(e) => Err(MergeError::Io(format!("{}: {e}", dir.display()))),
    }
}

/// A directory symlink in ROOT that a merge writes through, as dblink.mergeme
/// does for "a symlink to an existing directory" (vartree.py:5755-5760).
/// mergeme follows it wherever it points; diverge refuses one that does
/// not resolve to a directory inside ROOT, so no merge escapes it.
fn directory_symlink_in_root(root: &Path, link: &Path) -> Result<(), MergeError> {
    if link.is_dir() && ensure_under_root(root, link).is_ok() {
        Ok(())
    } else {
        Err(MergeError::Io(format!(
            "{} is a symlink in merge root that does not resolve to a directory inside it",
            link.display()
        )))
    }
}

fn reject_unsafe_root(root: &Path) -> Result<(), MergeError> {
    let resolved = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => root.to_path_buf(),
        Err(error) => return Err(MergeError::Io(format!("{}: {error}", root.display()))),
    };
    if resolved == Path::new("/") && std::env::var_os("DIVERGE_ALLOW_ROOT").is_none() {
        Err(MergeError::Io(
            "refusing to merge into ROOT=/ (set DIVERGE_ALLOW_ROOT to override)".to_string(),
        ))
    } else {
        Ok(())
    }
}

fn remove_any(path: &Path) -> std::io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_file(path)
    }
}

fn prepare_file_destination(root: &Path, dest: &Path) -> Result<(), MergeError> {
    ensure_under_root(root, dest.parent().unwrap_or(root))
}

fn ensure_under_root(root: &Path, path: &Path) -> Result<(), MergeError> {
    let root = root
        .canonicalize()
        .map_err(|e| MergeError::Io(format!("{}: {e}", root.display())))?;
    let path = path
        .canonicalize()
        .map_err(|e| MergeError::Io(format!("{}: {e}", path.display())))?;
    if path.starts_with(&root) {
        Ok(())
    } else {
        Err(MergeError::Io(format!(
            "{} escapes merge root {}",
            path.display(),
            root.display()
        )))
    }
}

fn file_name(rel: &str) -> String {
    rel.rsplit('/').next().unwrap_or(rel).to_string()
}

/// A symlink of an install image, as dblink.mergeme sees it: its path
/// relative to `D` (`relative_path`) and the path its target resolves to,
/// relative to `D` as well (`myabsto`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSymlink {
    pub relative_path: String,
    pub absto: String,
}

/// The symlinks under `${D}/<eprefix>` in the order dblink.mergeme walks
/// them on its first pass (vartree.py:5476-5488): `os.listdir` of each
/// directory, items popped from the end of that list, and a directory
/// merged (recursively) as soon as it is popped (:5714-5830). A symlink
/// whose target is missing is put on the "second hand" list in this order
/// (:5654-5659), and _merge_contents' later passes (:5373-5399) merge what
/// is still missing in that same order, so the "does not exist" QA
/// notices follow it. `read_dir` returns the directory's entries in
/// readdir order, as os.listdir does.
pub fn image_symlinks_in_merge_order(image: &Path, eprefix: &str) -> Vec<ImageSymlink> {
    let start = eprefix.trim_start_matches('/');
    let mut out = Vec::new();
    walk_image_symlinks(image, start, &mut out);
    out
}

/// One mergeme call on the directory `directory` (its `stufftomerge`).
fn walk_image_symlinks(image: &Path, directory: &str, out: &mut Vec<ImageSymlink>) {
    let Ok(entries) = std::fs::read_dir(image.join(directory)) else {
        return;
    };
    // mergelist = [join(stufftomerge, child) for child in os.listdir(...)]
    let mut mergelist: Vec<(String, std::fs::FileType)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if directory.is_empty() {
                name
            } else {
                format!("{directory}/{name}")
            };
            entry.file_type().ok().map(|kind| (relative, kind))
        })
        .collect();
    // while mergelist: relative_path = mergelist.pop()
    while let Some((relative_path, kind)) = mergelist.pop() {
        if kind.is_symlink() {
            let Ok(target) = std::fs::read_link(image.join(&relative_path)) else {
                continue;
            };
            out.push(ImageSymlink {
                absto: image_symlink_absto(image, &relative_path, &target.to_string_lossy()),
                relative_path,
            });
        } else if kind.is_dir() {
            walk_image_symlinks(image, &relative_path, out);
        }
    }
}

/// `myabsto` (vartree.py:5609-5612): abssymlink(mysrc, target=myto), with
/// the `srcroot` prefix and leading slashes removed. abssymlink
/// (portage/__init__.py) joins a relative target to the link's directory
/// and normalizes the result with os.path.normpath.
fn image_symlink_absto(image: &Path, relative_path: &str, target: &str) -> String {
    // srcroot = normalize_path(srcroot).rstrip(sep) + sep (:5468)
    let srcroot = format!(
        "{}/",
        normpath(&image.to_string_lossy()).trim_end_matches('/')
    );
    let mysrc = format!("{srcroot}{relative_path}");
    let joined = if target.starts_with('/') {
        target.to_string()
    } else {
        let dir = mysrc.rsplit_once('/').map_or("", |(dir, _)| dir);
        format!("{dir}/{target}")
    };
    let absto = normpath(&joined);
    absto
        .strip_prefix(&srcroot)
        .unwrap_or(&absto)
        .trim_start_matches('/')
        .to_string()
}

/// os.path.normpath for an absolute path (one leading slash kept).
fn normpath(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    if path.starts_with('/') {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn new_backup_path(path: &Path) -> Result<PathBuf, MergeError> {
    for counter in 0..10_000 {
        let mut candidate = path.as_os_str().to_os_string();
        candidate.push(format!(".backup.{counter:04}"));
        let candidate = PathBuf::from(candidate);
        match std::fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(error) => {
                return Err(MergeError::Io(format!("{}: {error}", candidate.display())));
            }
        }
    }
    Err(MergeError::Io(format!(
        "unable to allocate backup path for {}",
        path.display()
    )))
}

fn regular_files_equal(left: &Path, right: &Path) -> bool {
    use std::io::Read;

    let Ok(left_metadata) = std::fs::symlink_metadata(left) else {
        return false;
    };
    let Ok(right_metadata) = std::fs::symlink_metadata(right) else {
        return false;
    };
    if !left_metadata.file_type().is_file()
        || !right_metadata.file_type().is_file()
        || left_metadata.len() != right_metadata.len()
    {
        return false;
    }
    let Ok(mut left) = std::fs::File::open(left) else {
        return false;
    };
    let Ok(mut right) = std::fs::File::open(right) else {
        return false;
    };
    let mut left_buffer = [0u8; 64 * 1024];
    let mut right_buffer = [0u8; 64 * 1024];
    let mut remaining = left_metadata.len();
    while remaining != 0 {
        let chunk = remaining.min(left_buffer.len() as u64) as usize;
        if left.read_exact(&mut left_buffer[..chunk]).is_err()
            || right.read_exact(&mut right_buffer[..chunk]).is_err()
            || left_buffer[..chunk] != right_buffer[..chunk]
        {
            return false;
        }
        remaining -= chunk as u64;
    }
    true
}

fn digest_bytes(bytes: &[u8]) -> Result<String, MergeError> {
    crate::manifest::checksum_str(bytes, "MD5")
        .ok_or_else(|| MergeError::Io("MD5 digest support is unavailable".to_string()))
}

fn file_digest(path: &Path, replacement: Option<&[u8]>) -> Result<String, MergeError> {
    if let Some(replacement) = replacement {
        return digest_bytes(replacement);
    }
    crate::manifest::checksum_file(path, "MD5")
        .map_err(|error| MergeError::Io(format!("{}: {error}", path.display())))?
        .ok_or_else(|| MergeError::Io("MD5 digest support is unavailable".to_string()))
}

fn modified_seconds(metadata: &std::fs::Metadata) -> Option<u64> {
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

fn regular_file_equals_bytes(path: &Path, expected: &[u8]) -> bool {
    use std::io::Read;

    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_file() || metadata.len() != expected.len() as u64 {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buffer = [0u8; 64 * 1024];
    for expected in expected.chunks(buffer.len()) {
        if file.read_exact(&mut buffer[..expected.len()]).is_err()
            || buffer[..expected.len()] != *expected
        {
            return false;
        }
    }
    true
}

fn installed_file_matches(source: &Path, replacement: Option<&[u8]>, installed: &Path) -> bool {
    replacement.map_or_else(
        || regular_files_equal(source, installed),
        |replacement| regular_file_equals_bytes(installed, replacement),
    )
}

fn matching_protected_file(
    dest: &Path,
    basename: &str,
    src: &Path,
    replacement: Option<&[u8]>,
) -> Option<PathBuf> {
    protected_sibling_paths(dest, basename)
        .into_iter()
        .find(|candidate| installed_file_matches(src, replacement, candidate))
}

fn symlink_target_matches(path: &Path, target: &Path) -> bool {
    std::fs::read_link(path).is_ok_and(|existing| existing == target)
}

fn matching_protected_symlink(dest: &Path, basename: &str, target: &Path) -> Option<PathBuf> {
    protected_sibling_paths(dest, basename)
        .into_iter()
        .find(|candidate| symlink_target_matches(candidate, target))
}

fn protected_sibling_paths(dest: &Path, basename: &str) -> Vec<PathBuf> {
    let Some(parent) = dest.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| is_protected_update_name(name, basename))
        })
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}

fn is_protected_update_name(name: &str, basename: &str) -> bool {
    let Some(value) = name.strip_prefix("._cfg") else {
        return false;
    };
    let bytes = value.as_bytes();
    bytes.len() >= 5
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'_'
        && &value[5..] == basename
}

fn siblings_of(dest: &Path) -> Vec<String> {
    let Some(parent) = dest.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect()
}

#[cfg(unix)]
fn symlink(target: &Path, dest: &Path) -> Result<(), MergeError> {
    std::os::unix::fs::symlink(target, dest)
        .map_err(|e| MergeError::Io(format!("{}: {e}", dest.display())))
}

#[cfg(not(unix))]
fn symlink(_target: &Path, dest: &Path) -> Result<(), MergeError> {
    Err(MergeError::Io(format!(
        "symlinks unsupported on this platform: {}",
        dest.display()
    )))
}
