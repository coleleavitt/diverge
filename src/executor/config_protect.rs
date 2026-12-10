//! CONFIG_PROTECT resolution, ported from Portage's `ConfigProtect` and
//! `new_protect_filename`.
//!
//! A path is "protected" when it lies under a `CONFIG_PROTECT` entry and is not
//! overridden by a longer `CONFIG_PROTECT_MASK` entry. When merging a protected
//! file that already exists, emerge writes the new version to a sibling
//! `._cfg<NNNN>_<name>` file instead of overwriting, so the admin can merge it
//! later.
//!
//! The `._cfg????_*` files such merges leave behind are found again by
//! [`updated_config_notice`], the port of `_emerge/chk_updated_cfg_files.py`
//! over `portage.util.find_updated_config_files`.
//!
//! Reference: `research/portage/lib/portage/util/__init__.py`
//! (`ConfigProtect.isprotected`, `new_protect_filename`,
//! `find_updated_config_files`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::util::normalize_path;

/// Resolves whether destination paths are config-protected.
#[derive(Debug, Clone)]
pub struct ConfigProtect {
    protect: Vec<String>,
    protect_mask: Vec<String>,
    /// `ConfigProtect._dirs`: the entries that are directories. A path
    /// matches one of them by lying under it; any other entry only by
    /// being it (util/__init__.py:1793-1800, 1805-1812).
    dirs: BTreeSet<String>,
    /// `case_insensitive` (FEATURES=case-insensitive-fs): the path and the
    /// mask entries are compared lowercased (:1767-1768, 1789-1790).
    case_insensitive: bool,
}

impl ConfigProtect {
    /// Builds a resolver from `CONFIG_PROTECT` and `CONFIG_PROTECT_MASK` token
    /// lists. Each entry is normalized to a single leading slash. With no
    /// root to look at, every entry counts as a directory.
    pub fn new(protect: &[&str], protect_mask: &[&str]) -> Self {
        let norm = |entries: &[&str]| -> Vec<String> {
            entries
                .iter()
                .filter(|e| !e.is_empty())
                .map(|e| normalize_path(&format!("/{}", e.trim_start_matches('/'))))
                .collect()
        };
        let protect = norm(protect);
        let protect_mask = norm(protect_mask);
        let dirs = protect.iter().chain(&protect_mask).cloned().collect();
        Self {
            protect,
            protect_mask,
            dirs,
            case_insensitive: false,
        }
    }

    /// `ConfigProtect(myroot, protect_list, mask_list, case_insensitive)`
    /// as `updateprotect` builds it (util/__init__.py:1746-1780): each entry
    /// is joined to `root`; a protect entry is kept only when its parent
    /// directory exists (bug #523684) and a mask entry only when it exists
    /// (lstat); an entry that is, or links to, a directory goes in `dirs`.
    /// [`Self::is_protected`] then takes absolute paths under `root`.
    pub fn in_root(
        root: &Path,
        protect: &[String],
        protect_mask: &[String],
        case_insensitive: bool,
    ) -> Self {
        let join = |entry: &str| {
            normalize_path(&format!(
                "{}/{}",
                root.to_string_lossy(),
                entry.trim_start_matches('/')
            ))
        };
        let is_dir = |path: &str| std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir());
        let mut dirs = BTreeSet::new();
        let mut kept_protect = Vec::new();
        for entry in protect {
            let ppath = join(entry);
            if Path::new(&ppath)
                .parent()
                .is_some_and(|parent| parent.is_dir())
            {
                kept_protect.push(ppath.clone());
            }
            if is_dir(&ppath) {
                dirs.insert(ppath);
            }
        }
        let mut kept_mask = Vec::new();
        for entry in protect_mask {
            let mut ppath = join(entry);
            if case_insensitive {
                ppath = ppath.to_lowercase();
            }
            let Ok(metadata) = std::fs::symlink_metadata(&ppath) else {
                continue;
            };
            if metadata.is_dir() || is_dir(&ppath) {
                dirs.insert(ppath.clone());
            }
            kept_mask.push(ppath);
        }
        Self {
            protect: kept_protect,
            protect_mask: kept_mask,
            dirs,
            case_insensitive,
        }
    }

    /// Port of `ConfigProtect.isprotected` (util/__init__.py:1782-1815).
    /// `obj` must be an absolute path (single leading slash). Returns true
    /// when the path is protected and not masked. The longest matching
    /// protect entry wins, but a `protect_mask` entry at least as long flips
    /// it back to unprotected.
    pub fn is_protected(&self, obj: &str) -> bool {
        let lowered;
        let obj = if self.case_insensitive {
            lowered = obj.to_lowercase();
            lowered.as_str()
        } else {
            obj
        };
        // Python compares str lengths, in code points.
        let len = |path: &str| path.chars().count();
        let mut masked = 0usize;
        let mut protected = 0usize;
        for ppath in &self.protect {
            if len(ppath) > masked && obj.starts_with(ppath.as_str()) {
                if !self.matches_entry(obj, ppath) {
                    continue;
                }
                protected = len(ppath);
                for pmpath in &self.protect_mask {
                    if len(pmpath) >= protected
                        && obj.starts_with(pmpath.as_str())
                        && self.matches_entry(obj, pmpath)
                    {
                        masked = len(pmpath);
                    }
                }
            }
        }
        protected > masked
    }

    /// The test after `obj.startswith(entry)`: a directory entry matches
    /// itself and the paths under it ("/etc/foo does not match
    /// /etc/foobaz"), any other entry only itself.
    fn matches_entry(&self, obj: &str, entry: &str) -> bool {
        if self.dirs.contains(entry) {
            obj == entry || obj.starts_with(&format!("{entry}/"))
        } else {
            obj == entry
        }
    }

    /// Port of `new_protect_filename`'s numbering (util/__init__.py:
    /// 1831-1857): given the destination's base name and the names in its
    /// directory, the `._cfg<NNNN>_<name>` name one past the highest
    /// `._cfg` number already used for it. `pfile[5:9]` is read with
    /// Python's `int()`; `pfile[10:]` must be the name.
    ///
    /// `dest_exists` (or `force`) decides whether a new name is made at
    /// all: without it the plain destination is returned unchanged.
    pub fn protect_filename(dest_basename: &str, siblings: &[String], dest_exists: bool) -> String {
        if !dest_exists {
            return dest_basename.to_string();
        }
        let mut prot_num: i64 = -1;
        for pfile in siblings {
            let chars: Vec<char> = pfile.chars().collect();
            let slice = |from: usize, to: usize| -> String {
                chars[from.min(chars.len())..to.min(chars.len())]
                    .iter()
                    .collect()
            };
            if slice(0, 5) != "._cfg" || slice(10, chars.len()) != dest_basename {
                continue;
            }
            if let Some(number) = python_int(&slice(5, 9)) {
                prot_num = prot_num.max(number);
            }
        }
        let next = prot_num + 1;
        format!("._cfg{next:04}_{dest_basename}")
    }
}

/// Python's `int(text)` for the four characters `new_protect_filename`
/// reads: surrounding whitespace, an optional sign, decimal digits with
/// single underscores between them. `None` where Python raises ValueError.
fn python_int(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    let value: i64 = digits.replace('_', "").parse().ok()?;
    Some(if negative { -value } else { value })
}

/// `chk_updated_cfg_files` over `find_updated_config_files`: for each
/// writable protected path, the `._cfg????_*` files `find` lists (a
/// directory: recursively, dot directories pruned; a file: its
/// `._cfg????_<name>` siblings), `*~` and `*.bak` skipped.
pub(crate) fn updated_config_notice(eroot: &Path, protected: &[String]) -> String {
    let mut out = String::new();
    for entry in protected {
        let path = eroot.join(entry.trim_start_matches('/'));
        if !crate::util::writable_by_this_process(&path) {
            continue;
        }
        let is_dir = std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir());
        let mut found: Vec<PathBuf> = Vec::new();
        if is_dir {
            find_cfg_files(&path, &mut found);
        } else if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            let name = name.to_string_lossy().into_owned();
            if let Ok(entries) = std::fs::read_dir(parent) {
                for sibling in entries.filter_map(Result::ok) {
                    let sibling_name = sibling.file_name().to_string_lossy().into_owned();
                    if is_cfg_name(&sibling_name) && sibling_name.get(10..) == Some(name.as_str()) {
                        found.push(sibling.path());
                    }
                }
            }
        }
        if found.is_empty() {
            continue;
        }
        out.push_str("\n * IMPORTANT: ");
        if !is_dir {
            out.push_str(&format!(
                "config file '{}' needs updating.\n",
                path.display()
            ));
        } else if let [single] = found.as_slice() {
            let name = single
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let target = single.with_file_name(name.get(10..).unwrap_or_default());
            out.push_str(&format!(
                "config file '{}' needs updating.\n",
                target.display()
            ));
        } else {
            out.push_str(&format!(
                "{} config files in '{}' need updating.\n",
                found.len(),
                path.display()
            ));
        }
    }
    if !out.is_empty() {
        out.push_str(" * See the CONFIGURATION FILES and CONFIGURATION FILES UPDATE TOOLS\n");
        out.push_str(" * sections of the emerge man page to learn how to update config files.\n");
    }
    out
}

/// `find <dir> -name '.*' -type d -prune -o -name '._cfg????_*' ! -name
/// '.*~' ! -iname '.*.bak' -print0`, in the order find visits (directory
/// order, depth first).
fn find_cfg_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if is_dir && name.starts_with('.') {
            continue;
        }
        if is_cfg_name(&name) {
            out.push(path.clone());
        }
        if is_dir {
            find_cfg_files(&path, out);
        }
    }
}

/// `._cfg????_*`, not `.*~` and not `.*.bak` (case-insensitive).
fn is_cfg_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 10
        && name.starts_with("._cfg")
        && bytes[9] == b'_'
        && !name.ends_with('~')
        && !name.to_ascii_lowercase().ends_with(".bak")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `updateprotect` (util/__init__.py:1752-1762): a protect entry whose
    /// parent directory does not exist is dropped; one that is not a
    /// directory matches only itself (:1797-1800).
    #[test]
    fn in_root_keeps_entries_as_updateprotect_does() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("etc/portage")).unwrap();
        let protect = ConfigProtect::in_root(
            root.path(),
            &[
                "/etc/portage/package.use".to_string(),
                "/nope/x".to_string(),
            ],
            &[],
            false,
        );
        let base = root.path().to_string_lossy().into_owned();
        assert!(protect.is_protected(&format!("{base}/etc/portage/package.use")));
        assert!(!protect.is_protected(&format!("{base}/etc/portage/package.use/zz")));
        assert!(!protect.is_protected(&format!("{base}/nope/x")));
    }

    /// A mask entry counts only when it exists (:1769-1780); then it masks
    /// what lies under it. FEATURES=case-insensitive-fs lowercases the path
    /// and the mask entries (:1767-1768, :1789-1790).
    #[test]
    fn in_root_masks_only_existing_entries() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("etc/portage")).unwrap();
        let base = root.path().to_string_lossy().into_owned();
        let file = format!("{base}/etc/portage/package.use");
        let missing_mask = ConfigProtect::in_root(
            root.path(),
            &["/etc".to_string()],
            &["/etc/portage/gone".to_string(), "/etc/missing".to_string()],
            false,
        );
        assert!(missing_mask.is_protected(&file));
        let mask = ConfigProtect::in_root(
            root.path(),
            &["/etc".to_string()],
            &["/etc/portage".to_string()],
            false,
        );
        assert!(!mask.is_protected(&file));
        if base == base.to_lowercase() {
            let insensitive = ConfigProtect::in_root(
                root.path(),
                &["/etc".to_string()],
                &["/etc/portage".to_string()],
                true,
            );
            assert!(!insensitive.is_protected(&format!("{base}/etc/PORTAGE/package.use")));
        }
    }

    /// new_protect_filename (util/__init__.py:1839-1857): `pfile[5:9]`
    /// through `int()`, `pfile[10:]` the name; the character between is
    /// not checked.
    #[test]
    fn protect_filename_reads_the_number_like_python() {
        let siblings = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ConfigProtect::protect_filename("a", &siblings(&["._cfg0003_a", "._cfg0001_a"]), true),
            "._cfg0004_a"
        );
        assert_eq!(
            ConfigProtect::protect_filename("a", &siblings(&["._cfg0007Xa"]), true),
            "._cfg0008_a"
        );
        assert_eq!(
            ConfigProtect::protect_filename(
                "a",
                &siblings(&["._cfg 12 _a", "._cfg00x2_a", "._cfg0009_b"]),
                true
            ),
            "._cfg0013_a"
        );
        assert_eq!(
            ConfigProtect::protect_filename("é", &siblings(&["._cfgé"]), true),
            "._cfg0000_é"
        );
        assert_eq!(ConfigProtect::protect_filename("a", &[], false), "a");
    }
}
