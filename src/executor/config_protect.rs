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

use std::path::{Path, PathBuf};

use crate::util::normalize_path;

/// Resolves whether destination paths are config-protected.
#[derive(Debug, Clone)]
pub struct ConfigProtect {
    protect: Vec<String>,
    protect_mask: Vec<String>,
}

impl ConfigProtect {
    /// Builds a resolver from `CONFIG_PROTECT` and `CONFIG_PROTECT_MASK` token
    /// lists. Each entry is normalized to a single leading slash.
    pub fn new(protect: &[&str], protect_mask: &[&str]) -> Self {
        let norm = |entries: &[&str]| -> Vec<String> {
            entries
                .iter()
                .filter(|e| !e.is_empty())
                .map(|e| normalize_path(&format!("/{}", e.trim_start_matches('/'))))
                .collect()
        };
        Self {
            protect: norm(protect),
            protect_mask: norm(protect_mask),
        }
    }

    /// Port of `ConfigProtect.isprotected`. `obj` must be an absolute path
    /// (single leading slash). Returns true when the path is protected and not
    /// masked. The longest matching protect entry wins, but a `protect_mask`
    /// entry at least as long flips it back to unprotected.
    pub fn is_protected(&self, obj: &str) -> bool {
        let mut masked = 0usize;
        let mut protected = 0usize;

        for ppath in &self.protect {
            if ppath.len() > masked && path_under(obj, ppath) {
                protected = ppath.len();
                for pmpath in &self.protect_mask {
                    if pmpath.len() >= protected && path_under(obj, pmpath) {
                        masked = pmpath.len();
                    }
                }
            }
        }
        protected > masked
    }

    /// Port of `new_protect_filename`: given the destination path and the list
    /// of sibling filenames already present in its directory, returns the
    /// `._cfg<NNNN>_<name>` filename to write the new config version to.
    ///
    /// `dest_exists` indicates whether the plain destination already exists; if
    /// not (and not forced) the plain destination is returned unchanged.
    pub fn protect_filename(dest_basename: &str, siblings: &[String], dest_exists: bool) -> String {
        if !dest_exists {
            return dest_basename.to_string();
        }
        // Find the highest existing ._cfgNNNN_<name> counter.
        let mut prot_num: i64 = -1;
        for pfile in siblings {
            let Some(rest) = pfile.strip_prefix("._cfg") else {
                continue;
            };
            if rest.len() < 5 {
                continue;
            }
            let (digits, suffix) = rest.split_at(4);
            // suffix begins with '_'; the remainder must equal the real name.
            let Some(name) = suffix.strip_prefix('_') else {
                continue;
            };
            if name != dest_basename {
                continue;
            }
            if let Ok(n) = digits.parse::<i64>() {
                prot_num = prot_num.max(n);
            }
        }
        let next = prot_num + 1;
        format!("._cfg{next:04}_{dest_basename}")
    }
}

/// True when `obj` is `ppath` itself or lies beneath it (`ppath/...`).
fn path_under(obj: &str, ppath: &str) -> bool {
    obj == ppath || obj.starts_with(&format!("{ppath}/"))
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
