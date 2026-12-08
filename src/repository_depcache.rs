//! Portage's dependency cache: the metadata `EbuildMetadataPhase` regenerated
//! for ebuilds that no current pregenerated cache describes, kept on disk under
//! `PORTAGE_DEPCACHEDIR` (default `${EPREFIX}/var/cache/edb/dep`).
//!
//! One entry per ebuild at `<depcachedir>/<repository location>/<cat>/<pf>`,
//! in `portage.cache.flat_hash.mtime_md5_database`'s format: sorted
//! `KEY=value` lines for the non-empty `portage.auxdbkeys` (without
//! `INHERITED`), `_eclasses_` as `name<TAB>eclass dir<TAB>md5` triples and the
//! ebuild's `_md5_`. Reading and writing the same format lets emerge and
//! diverge reuse each other's entries.
//!
//! Reference:
//! - `research/portage/lib/portage/cache/flat_hash.py` (`_getitem`, `_setitem`)
//! - `research/portage/lib/portage/cache/template.py` (`__getitem__`,
//!   `reconstruct_eclasses`, `serialize_eclasses`, `validate_entry`)
//! - `research/portage/lib/portage/dbapi/porttree.py` (`_pull_valid_cache`,
//!   `_write_cache`)

use std::collections::HashMap;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{EclassProvenance, MAX_SOURCE_BYTES};

/// `fs_template.FsBased` permissions for a shared cache: entries `0664`,
/// created directories `perms | 0755`.
const ENTRY_MODE: u32 = 0o664;
const DIR_MODE: u32 = 0o775;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// One repository's part of a dependency cache directory.
#[derive(Debug)]
pub(super) struct DepCache {
    /// The configured `PORTAGE_DEPCACHEDIR`; nothing is written outside it.
    base: PathBuf,
    /// The label directory: `labels` joined with the repository location.
    location: PathBuf,
    /// Cleared after a write fails for lack of permission: like Portage's
    /// volatile auxdb, the run then keeps regenerated metadata in memory only.
    writable: AtomicBool,
}

/// A parsed entry, before validation against the ebuild and its eclasses.
pub(super) struct Entry {
    /// Every `KEY=value` line except the validation fields.
    pub(super) values: HashMap<String, String>,
    pub(super) ebuild_md5: String,
    /// `(name, md5)` per inherited eclass, in the entry's order.
    pub(super) eclasses: Vec<(String, String)>,
}

impl DepCache {
    /// The cache for the repository at `canonical_repo` (its realpath, as
    /// `RepoConfig` stores it) under `labels`, a directory inside `base`, or
    /// `None` when the location cannot be a label.
    pub(super) fn new(base: &Path, labels: &Path, canonical_repo: &Path) -> Option<Self> {
        let mut location = labels.to_path_buf();
        for component in canonical_repo.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(part) => location.push(part),
                _ => return None,
            }
        }
        Some(Self {
            base: base.to_path_buf(),
            location,
            writable: AtomicBool::new(true),
        })
    }

    fn entry_path(&self, category: &str, pf: &str) -> Option<PathBuf> {
        let plain =
            |name: &str| !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\0']);
        (plain(category) && plain(pf)).then(|| self.location.join(category).join(pf))
    }

    /// Reads `<cat>/<pf>` the way `template.database.__getitem__` does. `None`
    /// for a missing entry and for every entry Portage treats as corrupt or
    /// that carries no md5 validation data.
    pub(super) fn read(&self, category: &str, pf: &str) -> Option<Entry> {
        let path = self.entry_path(category, pf)?;
        let metadata = std::fs::metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() > MAX_SOURCE_BYTES {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        parse_entry(&String::from_utf8_lossy(&bytes))
    }

    /// `flat_hash.database._setitem`: writes the entry to a temporary file in
    /// its directory and renames it into place. Failures are not reported,
    /// as Portage's volatile fallback reports none either.
    pub(super) fn write(&self, category: &str, pf: &str, body: &str) {
        if !self.writable.load(Ordering::Relaxed) {
            return;
        }
        let Some(path) = self.entry_path(category, pf) else {
            return;
        };
        if let Err(error) = self.write_entry(&path, pf, body)
            && matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            )
        {
            self.writable.store(false, Ordering::Relaxed);
        }
    }

    fn write_entry(&self, path: &Path, pf: &str, body: &str) -> std::io::Result<()> {
        let dir = self.entry_dir(path)?;
        let temp = dir.join(format!(
            ".{pf}.{}.{}",
            std::process::id(),
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(ENTRY_MODE);
        let result = options.open(&temp).and_then(|mut file| {
            file.write_all(body.as_bytes())?;
            #[cfg(unix)]
            file.set_permissions(std::fs::Permissions::from_mode(ENTRY_MODE))?;
            std::fs::rename(&temp, dir.join(pf))
        });
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

impl DepCache {
    /// The directory of the entry at `path`, created below the existing
    /// `PORTAGE_DEPCACHEDIR` one component at a time. A component that is
    /// not a plain directory (a symlink planted in the cache, say) is an
    /// error, so nothing is created or written outside the cache.
    fn entry_dir(&self, path: &Path) -> std::io::Result<PathBuf> {
        let mut dir = self.base.canonicalize()?;
        let relative = path
            .parent()
            .and_then(|parent| parent.strip_prefix(&self.base).ok())
            .ok_or_else(|| std::io::Error::other("cache entry outside PORTAGE_DEPCACHEDIR"))?;
        for component in relative.components() {
            let Component::Normal(part) = component else {
                return Err(std::io::Error::other("invalid cache directory component"));
            };
            dir.push(part);
            match std::fs::symlink_metadata(&dir) {
                Ok(metadata) if metadata.is_dir() => continue,
                Ok(_) => return Err(std::io::Error::other("cache path is not a directory")),
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                Err(_) => {}
            }
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(DIR_MODE);
            if let Err(error) = builder.create(&dir)
                && error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(error);
            }
            // A concurrent writer may have created it; it must still be a
            // plain directory.
            if !std::fs::symlink_metadata(&dir)?.is_dir() {
                return Err(std::io::Error::other("cache path is not a directory"));
            }
        }
        Ok(dir)
    }
}

/// `flat_hash._parse_data` plus `template.__getitem__` for the md5 chf: every
/// line must hold a `=`, later keys win, and `_eclasses_` must be complete
/// `name dir md5` triples with 32-character digests.
fn parse_entry(text: &str) -> Option<Entry> {
    let mut lines = text.split('\n').collect::<Vec<_>>();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let mut values = HashMap::new();
    for line in lines {
        let (key, value) = line.split_once('=')?;
        values.insert(key.to_string(), value.to_string());
    }
    // An entry without `_md5_` is mtime-validated: Portage has written md5
    // entries only since 2.2, so such an entry is regenerated instead.
    let ebuild_md5 = values.remove("_md5_")?;
    let eclasses = match values.remove("_eclasses_") {
        Some(serialized) => reconstruct_eclasses(&serialized)?,
        None => Vec::new(),
    };
    // `template.__getitem__` rejects an `_mtime_` that int() cannot read.
    if let Some(mtime) = values.remove("_mtime_")
        && !mtime.is_empty()
        && !python_int(&mtime)
    {
        return None;
    }
    values.remove("INHERITED");
    Some(Entry {
        values,
        ebuild_md5,
        eclasses,
    })
}

/// Whether Python's `int()` accepts `text`: surrounding whitespace, a sign,
/// and decimal digits with single underscores between them.
fn python_int(text: &str) -> bool {
    let digits = text.trim();
    let digits = digits.strip_prefix(['+', '-']).unwrap_or(digits);
    !digits.is_empty()
        && digits
            .split('_')
            .all(|group| !group.is_empty() && group.chars().all(|c| c.is_ascii_digit()))
}

/// `template.reconstruct_eclasses(chf_type="md5", paths=True)`; the eclass
/// directories are read and discarded.
fn reconstruct_eclasses(serialized: &str) -> Option<Vec<(String, String)>> {
    let fields = serialized
        .trim_matches(|c: char| c.is_whitespace())
        .split('\t')
        .collect::<Vec<_>>();
    if fields == [""] {
        return Some(Vec::new());
    }
    if fields.len() % 3 != 0 {
        return None;
    }
    let mut eclasses: Vec<(String, String)> = Vec::with_capacity(fields.len() / 3);
    for triple in fields.chunks(3) {
        let (name, md5) = (triple[0], triple[2]);
        if md5.chars().count() != 32 {
            return None;
        }
        // A dict: a repeated name keeps its first position, last value.
        match eclasses.iter_mut().find(|(existing, _)| existing == name) {
            Some(entry) => entry.1 = md5.to_string(),
            None => eclasses.push((name.to_string(), md5.to_string())),
        }
    }
    Some(eclasses)
}

/// `template.serialize_eclasses(chf_type="md5", paths=True)` and
/// `flat_hash._setitem`: the body of the entry Portage writes for this
/// metadata (`values` are the depend phase's `auxdbkeys`).
pub(super) fn entry_body(
    values: &std::collections::BTreeMap<String, String>,
    eclasses: &[EclassProvenance],
    ebuild_md5: &str,
) -> String {
    let mut fields = std::collections::BTreeMap::new();
    for key in super::CACHE_KEYS {
        if let Some(value) = values.get(*key).filter(|value| !value.is_empty()) {
            fields.insert(*key, value.clone());
        }
    }
    let mut ordered = eclasses.iter().collect::<Vec<_>>();
    ordered.sort_by(|left, right| left.name.cmp(&right.name));
    let serialized = ordered
        .iter()
        .map(|eclass| format!("{}\t{}\t{}", eclass.name, eclass.dir.display(), eclass.md5))
        .collect::<Vec<_>>()
        .join("\t");
    if !serialized.is_empty() {
        fields.insert("_eclasses_", serialized);
    }
    fields.insert("_md5_", ebuild_md5.to_string());
    fields
        .into_iter()
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect()
}
