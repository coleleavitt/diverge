//! Shared config-file utilities ported from `portage.util`.
//!
//! These reproduce the observable behavior of upstream `normalize_path`,
//! `grabfile`/`grablines`, `grabdict`, `stack_lists`, and `stack_dicts`
//! (`research/portage/lib/portage/util/__init__.py`). The profile/config
//! layer composes these to read `make.conf`, profile files, and the
//! `package.*` config directories.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static ATOMIC_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Port of `portage.util.normalize_path`: collapses redundant separators and
/// `.`/`..` components without resolving symlinks, special-casing a single
/// leading slash (POSIX keeps `//` but not `///`).
pub fn normalize_path(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let leading_slashes = path.bytes().take_while(|&b| b == b'/').count();
    // POSIX: exactly two leading slashes are preserved, one or 3+ collapse to 1.
    let prefix = if leading_slashes == 2 {
        "//"
    } else if leading_slashes >= 1 {
        "/"
    } else {
        ""
    };

    let mut stack: Vec<&str> = Vec::new();
    let absolute = !prefix.is_empty();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => apply_parent_component(&mut stack, absolute),
            other => stack.push(other),
        }
    }

    let joined = stack.join("/");
    if prefix.is_empty() {
        if joined.is_empty() {
            ".".to_string()
        } else {
            joined
        }
    } else {
        format!("{prefix}{joined}")
    }
}

/// Applies a `..` path component to the component stack. An absolute path
/// cannot ascend past root (the `..` is dropped); a relative path keeps a
/// leading `..` run when it cannot cancel a prior component.
fn apply_parent_component(stack: &mut Vec<&str>, absolute: bool) {
    if absolute {
        stack.pop();
    } else if matches!(stack.last(), Some(&"..") | None) {
        stack.push("..");
    } else {
        stack.pop();
    }
}

/// Normalizes one raw line the way `grabfile`/`grabdict` do: collapse internal
/// whitespace, then drop everything at and after the first token that begins
/// with `#`. Returns the resulting space-joined tokens.
pub(crate) fn strip_comment_tokens(line: &str) -> Vec<String> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut kept = Vec::new();
    for token in tokens {
        if token.starts_with('#') {
            break;
        }
        kept.push(token.to_string());
    }
    kept
}

/// Port of `portage.util.grabfile` (non-recursive, no compat-level handling):
/// returns the non-empty, non-comment lines of `content` with whitespace
/// normalized. A line whose first token starts with `#` is dropped entirely.
pub fn grabfile(content: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for raw in content.lines() {
        // A full-line comment (first non-space char is '#') is skipped.
        if raw.trim_start().starts_with('#') {
            continue;
        }
        let tokens = strip_comment_tokens(raw);
        let joined = tokens.join(" ");
        if !joined.is_empty() {
            lines.push(joined);
        }
    }
    lines
}

/// Port of `portage.util.grabdict`: parses `key v1 v2 ...` lines into a map.
///
/// With `incremental`, repeated keys accumulate their values; otherwise the
/// last line wins. With `empty`, lines with only a key (no values) are kept;
/// otherwise they are skipped. Comment handling matches `grabfile`.
pub fn grabdict(content: &str, incremental: bool, empty: bool) -> BTreeMap<String, Vec<String>> {
    let mut dict: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for raw in content.lines() {
        if raw.trim_start().starts_with('#') {
            continue;
        }
        let tokens = strip_comment_tokens(raw);
        if tokens.is_empty() {
            continue;
        }
        if tokens.len() < 2 && !empty {
            continue;
        }
        let (key, values) = tokens.split_first().expect("non-empty checked above");
        let values: Vec<String> = values.to_vec();
        if incremental {
            dict.entry(key.clone()).or_default().extend(values);
        } else {
            dict.insert(key.clone(), values);
        }
    }
    dict
}

/// Port of `prune_incremental` (package/ebuild/_config/helper.py:51-70):
/// drops the tokens before the last `*` or `-*` and keeps the rest, negative
/// tokens included, for a lazily evaluated incremental such as
/// ACCEPT_LICENSE. A trailing `-*` stays, so an empty result still means
/// "nothing configured".
pub fn prune_incremental(tokens: &[String]) -> &[String] {
    match tokens
        .iter()
        .rposition(|token| token == "*" || token == "-*")
    {
        Some(last) if tokens[last] == "-*" && last + 1 < tokens.len() => &tokens[last + 1..],
        Some(last) => &tokens[last..],
        None => tokens,
    }
}

/// Port of `portage.util.stack_lists` (incremental): stacks lists with later
/// entries preferred, supporting `-value` removal and `-*` clear. Preserves
/// first-seen order of surviving tokens, matching upstream's dict semantics.
pub fn stack_lists(lists: &[Vec<String>], incremental: bool) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    for sub_list in lists {
        for token in sub_list {
            if incremental {
                if token == "-*" {
                    order.clear();
                } else if let Some(stripped) = token.strip_prefix('-') {
                    order.retain(|existing| existing != stripped);
                } else if !order.contains(token) {
                    order.push(token.clone());
                }
            } else if !order.contains(token) {
                order.push(token.clone());
            }
        }
    }
    order
}

/// Port of `portage.util.stack_dicts`: merges dicts of `key -> string`. A key
/// repeated in a later dict is appended (space-joined) when `incremental` or
/// the key is in `incrementals`; otherwise the later value overwrites.
/// A `None` entry aborts and returns `None` (mirrors `ignore_none == 0`).
pub fn stack_dicts(
    dicts: &[Option<BTreeMap<String, String>>],
    incremental: bool,
    incrementals: &[&str],
    ignore_none: bool,
) -> Option<BTreeMap<String, String>> {
    let mut final_dict: BTreeMap<String, String> = BTreeMap::new();
    for entry in dicts {
        let Some(mydict) = entry else {
            if ignore_none {
                continue;
            } else {
                return None;
            }
        };
        for (k, v) in mydict {
            let append = incremental || incrementals.contains(&k.as_str());
            if append && final_dict.contains_key(k) {
                let combined = format!("{} {}", final_dict[k], v);
                final_dict.insert(k.clone(), combined);
            } else {
                final_dict.insert(k.clone(), v.clone());
            }
        }
    }
    Some(final_dict)
}

/// Returns the first occurrence of each value without requiring it to be hashable.
pub fn unique_array<T: PartialEq>(values: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut unique = Vec::new();
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    unique
}

/// Stacks maps of list values with Portage's incremental removal semantics.
pub fn stack_dictlist(
    dicts: &[Option<BTreeMap<String, Vec<String>>>],
    incremental: bool,
    incrementals: &[&str],
) -> BTreeMap<String, Vec<String>> {
    let mut result = BTreeMap::<String, Vec<String>>::new();
    for dict in dicts.iter().flatten() {
        for (key, values) in dict {
            let stacked = result.entry(key.clone()).or_default();
            for value in values.iter().filter(|value| !value.is_empty()) {
                if incremental || incrementals.contains(&key.as_str()) {
                    if value == "-*" {
                        stacked.clear();
                        continue;
                    }
                    if let Some(removed) = value.strip_prefix('-') {
                        stacked.retain(|existing| existing != removed);
                        continue;
                    }
                }
                if !stacked.contains(value) {
                    stacked.push(value.clone());
                }
            }
            if stacked.is_empty() {
                result.remove(key);
            }
        }
    }
    result
}

/// `portage.const.VCS_DIRS` (const.py:279): version control directories
/// that recursive config reads and `find_config_file` skip.
pub(crate) const VCS_DIRS: &[&str] = &["CVS", "RCS", "SCCS", ".bzr", ".git", ".hg", ".svn"];

/// `portage.util._recursive_basename_filter` (util/__init__.py:625-626):
/// a recursive config read skips dot files and `~` backups.
pub(crate) fn recursive_basename_filter(name: &str) -> bool {
    !name.starts_with('.') && !name.ends_with('~')
}

/// Writes through a temporary sibling and atomically renames it into place.
///
/// The callback form makes write failures explicit: an error removes the
/// temporary file and leaves the target untouched.
pub fn atomic_write_with<F>(path: impl AsRef<Path>, follow_links: bool, writer: F) -> io::Result<()>
where
    F: FnOnce(&mut File) -> io::Result<()>,
{
    let requested = path.as_ref();
    let destination = atomic_destination(requested, follow_links);
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let basename = destination
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target has no file name"))?;
    let previous = std::fs::metadata(&destination).ok();
    let (temporary, mut file) = create_atomic_sibling(parent, basename)?;

    let result = (|| {
        writer(&mut file)?;
        file.flush()?;
        if let Some(metadata) = previous {
            preserve_mode(&file, &metadata)?;
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, &destination)?;
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Atomically replaces a file with the supplied bytes and follows symlinks.
pub fn write_atomic(path: impl AsRef<Path>, contents: &[u8]) -> io::Result<()> {
    atomic_write_with(path, true, |file| file.write_all(contents))
}

fn create_atomic_sibling(parent: &Path, basename: &std::ffi::OsStr) -> io::Result<(PathBuf, File)> {
    for _ in 0..128 {
        let sequence = ATOMIC_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            ".{}.diverge-{}-{sequence}",
            basename.to_string_lossy(),
            std::process::id()
        );
        let path = parent.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate an atomic output file",
    ))
}

fn atomic_destination(path: &Path, follow_links: bool) -> PathBuf {
    if !follow_links {
        return path.to_path_buf();
    }
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return path.to_path_buf();
    };
    if !metadata.file_type().is_symlink() {
        return path.to_path_buf();
    }
    let Ok(target) = std::fs::read_link(path) else {
        return path.to_path_buf();
    };
    let target = if target.is_absolute() {
        target
    } else {
        path.parent().unwrap_or_else(|| Path::new(".")).join(target)
    };
    let Some(file_name) = target.file_name() else {
        return path.to_path_buf();
    };
    target
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .map_or_else(|| path.to_path_buf(), |parent| parent.join(file_name))
}

#[cfg(unix)]
fn preserve_mode(file: &File, metadata: &std::fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    file.set_permissions(std::fs::Permissions::from_mode(metadata.mode() & 0o7777))
}

#[cfg(not(unix))]
fn preserve_mode(file: &File, metadata: &std::fs::Metadata) -> io::Result<()> {
    file.set_permissions(metadata.permissions())
}

#[derive(Debug, Clone)]
struct InstallMaskPattern {
    inclusive: bool,
    pattern: String,
    anchored: bool,
}

/// Ordered INSTALL_MASK rules. Later matching exclusions override inclusions.
#[derive(Debug, Clone, Default)]
pub struct InstallMask {
    patterns: Vec<InstallMaskPattern>,
}

impl InstallMask {
    pub fn new(specification: &str) -> Self {
        let patterns = specification
            .split_whitespace()
            .map(|raw| {
                let (inclusive, pattern) = raw
                    .strip_prefix('-')
                    .map_or((true, raw), |pattern| (false, pattern));
                InstallMaskPattern {
                    inclusive,
                    anchored: pattern.starts_with('/'),
                    pattern: pattern.to_string(),
                }
            })
            .collect();
        Self { patterns }
    }

    pub fn matches(&self, path: &str) -> bool {
        let mut matched = false;
        for rule in &self.patterns {
            let applies = if rule.anchored {
                let pattern = if path.ends_with('/') {
                    format!("{}/", rule.pattern.trim_end_matches('/'))
                } else {
                    rule.pattern.clone()
                };
                let pattern = pattern.strip_prefix('/').unwrap_or(&pattern);
                glob_matches(path, pattern)
                    || glob_matches(path, &format!("{}/*", pattern.trim_end_matches('/')))
            } else {
                glob_matches(path.rsplit('/').next().unwrap_or(path), &rule.pattern)
            };
            if applies {
                matched = rule.inclusive;
            }
        }
        matched
    }
}

fn glob_matches(value: &str, pattern: &str) -> bool {
    crate::xattr::matches_pattern(value, pattern).unwrap_or(false)
}

/// Removes matching entries below an install image without following symlinks.
pub fn install_mask_dir(base: impl AsRef<Path>, mask: &InstallMask) -> io::Result<()> {
    let base = base.as_ref();
    let mut pending = vec![base.to_path_buf()];
    let mut directories = Vec::new();
    while let Some(parent) = pending.pop() {
        directories.push(parent.clone());
        for entry in std::fs::read_dir(&parent)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            let Ok(relative) = path.strip_prefix(base) else {
                continue;
            };
            let Some(relative) = relative.to_str() else {
                continue;
            };
            if mask.matches(relative) {
                std::fs::remove_file(path)?;
            }
        }
    }
    for directory in directories.into_iter().rev() {
        if directory == base {
            continue;
        }
        let Ok(relative) = directory.strip_prefix(base) else {
            continue;
        };
        let Some(relative) = relative.to_str() else {
            continue;
        };
        if mask.matches(&format!("{relative}/")) {
            match std::fs::remove_dir(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

/// Invalid libtool archive metadata encountered by [`rewrite_lafile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaFileError(pub String);

impl std::fmt::Display for LaFileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for LaFileError {}

/// Rewrites a libtool archive's dependency fields using Portage ordering.
///
/// `Ok(None)` means the input was already canonical. The parser intentionally
/// operates on bytes so package metadata with an unrelated encoding survives.
pub fn rewrite_lafile(contents: &[u8]) -> Result<Option<Vec<u8>>, LaFileError> {
    let dependency = parse_lafile_assignment(contents, b"dependency_libs")?
        .ok_or_else(|| LaFileError("missing or invalid dependency_libs".to_string()))?;
    let inherited = parse_lafile_assignment(contents, b"inherited_linker_flags")?;

    let mut libraries = Vec::<Vec<u8>>::new();
    let mut inherited_flags = inherited
        .as_deref()
        .map(split_ascii_fields)
        .unwrap_or_default();
    let mut rpaths = Vec::<Vec<u8>>::new();
    let mut library_paths = Vec::<Vec<u8>>::new();

    for entry in split_ascii_fields(&dependency) {
        if entry.starts_with(b"-l") {
            push_unique(&mut libraries, entry);
        } else if entry.ends_with(b".la") {
            let (directory, basename) = split_byte_path(&entry);
            if directory.is_empty() || !basename.starts_with(b"lib") {
                push_unique(&mut libraries, entry);
            } else {
                let mut library = b"-l".to_vec();
                library.extend_from_slice(&basename[3..basename.len() - 3]);
                push_unique(&mut libraries, library);
                let mut path = b"-L".to_vec();
                path.extend_from_slice(directory);
                push_unique(&mut library_paths, path);
            }
        } else if entry.starts_with(b"-L") {
            push_unique(&mut library_paths, canonical_library_path(&entry));
        } else if entry.starts_with(b"-R") {
            push_unique(&mut rpaths, entry);
        } else if is_inherited_linker_flag(&entry) {
            if inherited.is_some() {
                push_unique(&mut inherited_flags, entry);
            } else {
                push_unique(&mut libraries, entry);
            }
        } else {
            return Err(LaFileError(format!(
                "unexpected dependency_libs entry '{}'",
                String::from_utf8_lossy(&entry)
            )));
        }
    }

    let expected_dependency = joined_lafile_values([&rpaths, &library_paths, &libraries]);
    let expected_inherited = joined_lafile_values([&inherited_flags]);
    let mut rewritten = contents.to_vec();
    let mut changed = false;
    if dependency != expected_dependency {
        rewritten = replace_lafile_assignment(&rewritten, b"dependency_libs", &expected_dependency);
        changed = true;
    }
    if let Some(inherited) = inherited
        && inherited != expected_inherited
    {
        rewritten =
            replace_lafile_assignment(&rewritten, b"inherited_linker_flags", &expected_inherited);
        changed = true;
    }
    Ok(changed.then_some(rewritten))
}

/// Primitive shelf values supported by Portage's portable pickle dump stream.
pub type ShelfValues = BTreeMap<String, serde_pickle::Value>;

/// Writes one Python-compatible `(key, value)` pickle object per shelf entry.
pub fn dump_shelf_records(path: impl AsRef<Path>, values: &ShelfValues) -> io::Result<()> {
    const MAX_SHELF_RECORDS: usize = 1_000_000;
    if values.len() > MAX_SHELF_RECORDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shelf contains more than 1000000 records",
        ));
    }
    atomic_write_with(path, true, |file| {
        for (key, value) in values {
            let record = serde_pickle::Value::Tuple(vec![
                serde_pickle::Value::String(key.clone()),
                value.clone(),
            ]);
            serde_pickle::value_to_writer(file, &record, serde_pickle::SerOptions::new())
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        }
        Ok(())
    })
}

/// Restores a bounded sequence of Python-compatible shelf pickle records.
pub fn restore_shelf_records(path: impl AsRef<Path>) -> io::Result<ShelfValues> {
    const MAX_SHELF_BYTES: u64 = 64 * 1024 * 1024;
    const MAX_SHELF_RECORDS: usize = 1_000_000;
    let path = path.as_ref();
    let metadata = std::fs::metadata(path)?;
    if metadata.len() > MAX_SHELF_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "shelf dump exceeds 64 MiB",
        ));
    }
    let bytes = std::fs::read(path)?;
    if bytes.is_empty() {
        return Ok(BTreeMap::new());
    }
    if bytes.last() != Some(&b'.') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated shelf pickle stream",
        ));
    }

    let mut deserializer =
        serde_pickle::Deserializer::new(bytes.as_slice(), serde_pickle::DeOptions::new());
    let mut values = BTreeMap::new();
    loop {
        deserializer.reset_memo();
        let record = match deserializer.deserialize_value() {
            Ok(record) => record,
            Err(serde_pickle::Error::Eval(serde_pickle::ErrorCode::EOFWhileParsing, _)) => break,
            Err(error) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, error));
            }
        };
        let serde_pickle::Value::Tuple(mut fields) = record else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shelf record is not a key/value tuple",
            ));
        };
        if fields.len() != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shelf record does not contain two fields",
            ));
        }
        let value = fields.pop().expect("two fields checked");
        let serde_pickle::Value::String(key) = fields.pop().expect("two fields checked") else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shelf key is not a string",
            ));
        };
        values.insert(key, value);
        if values.len() > MAX_SHELF_RECORDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shelf dump contains more than 1000000 records",
            ));
        }
    }
    Ok(values)
}

fn parse_lafile_assignment(contents: &[u8], name: &[u8]) -> Result<Option<Vec<u8>>, LaFileError> {
    let mut prefix = name.to_vec();
    prefix.extend_from_slice(b"='");
    let mut value = None;
    for line in contents.split(|byte| *byte == b'\n') {
        if !line.starts_with(&prefix) || !line.ends_with(b"'") {
            continue;
        }
        if value.is_some() {
            return Err(LaFileError(format!(
                "duplicated {} entry",
                String::from_utf8_lossy(name)
            )));
        }
        value = Some(line[prefix.len()..line.len() - 1].to_vec());
    }
    Ok(value)
}

fn split_ascii_fields(value: &[u8]) -> Vec<Vec<u8>> {
    value
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

fn split_byte_path(path: &[u8]) -> (&[u8], &[u8]) {
    path.iter()
        .rposition(|byte| *byte == b'/')
        .map_or((&[][..], path), |separator| {
            (&path[..separator], &path[separator + 1..])
        })
}

fn push_unique(values: &mut Vec<Vec<u8>>, value: Vec<u8>) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn canonical_library_path(entry: &[u8]) -> Vec<u8> {
    let path = String::from_utf8_lossy(&entry[2..]);
    let path = path.replace("X11R6/lib", "lib").replace("local/lib", "lib");
    format!("-L{}", normalize_path(&path)).into_bytes()
}

fn is_inherited_linker_flag(entry: &[u8]) -> bool {
    [
        b"-mt".as_slice(),
        b"-mthreads",
        b"-kthread",
        b"-Kthread",
        b"-pthread",
        b"-pthreads",
        b"--thread-safe",
        b"-threads",
    ]
    .into_iter()
    .any(|prefix| entry.starts_with(prefix))
}

fn joined_lafile_values<'a>(groups: impl IntoIterator<Item = &'a Vec<Vec<u8>>>) -> Vec<u8> {
    let mut result = Vec::new();
    for value in groups.into_iter().flatten() {
        result.push(b' ');
        result.extend_from_slice(value);
    }
    result
}

fn replace_lafile_assignment(contents: &[u8], name: &[u8], value: &[u8]) -> Vec<u8> {
    let mut needle = name.to_vec();
    needle.extend_from_slice(b"='");
    let Some(start) = contents
        .windows(needle.len())
        .position(|window| window == needle)
    else {
        return contents.to_vec();
    };
    let value_start = start + needle.len();
    let Some(value_end) = contents[value_start..]
        .iter()
        .position(|byte| *byte == b'\'')
    else {
        return contents.to_vec();
    };
    let value_end = value_start + value_end;
    let mut result = Vec::with_capacity(contents.len() - (value_end - value_start) + value.len());
    result.extend_from_slice(&contents[..value_start]);
    result.extend_from_slice(value);
    result.extend_from_slice(&contents[value_end..]);
    result
}

/// `os.access(path, W_OK)`: the access(2) call itself, which also sees
/// read-only mounts, ACLs and capabilities that the mode bits do not.
pub(crate) fn writable_by_this_process(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int};
    use std::os::unix::ffi::OsStrExt;

    const W_OK: c_int = 2;
    unsafe extern "C" {
        fn access(path: *const c_char, mode: c_int) -> c_int;
    }
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
    unsafe { access(path.as_ptr(), W_OK) == 0 }
}

/// portage.data._unprivileged_mode (data.py:112-115) on
/// `first_existing(eroot)`, as config.__init__ calls it (config.py:1058-1066):
/// not root, and the directory is writable but not world-writable.
#[cfg(unix)]
pub(crate) fn unprivileged_mode(eroot: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    unsafe extern "C" {
        fn getuid() -> u32;
    }
    let mut existing = eroot;
    while !existing.exists() {
        match existing.parent() {
            Some(parent) => existing = parent,
            None => return false,
        }
    }
    let Ok(metadata) = std::fs::metadata(existing) else {
        return false;
    };
    // SAFETY: getuid has no arguments and no failure mode.
    let uid = unsafe { getuid() };
    uid != 0 && writable_by_this_process(existing) && metadata.permissions().mode() & 0o002 == 0
}
