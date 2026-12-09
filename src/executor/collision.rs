//! dblink's file collision check before a merge: `dblink._collision_protect`
//! (`portage/dbapi/vartree.py:3927-4122`), over the image file lists that
//! `dblink.treewalk` gathers with `os.walk` (:4551-4621), and the report
//! treewalk writes for the collisions it found (:4807-4944).
//!
//! `isowner` (`dblink._match_contents`, :3467-3555) is ported here too, as
//! [`InstalledContents::owns`], since both the "owned by an instance being
//! replaced" test and the owners search read it.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::util::normalize_path;

/// What `_collision_protect` returns that treewalk reports on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollisionScan {
    /// `collisions`, in the order found: paths relative to ROOT with one
    /// leading slash (they hold EPREFIX, as the image does).
    pub collisions: Vec<String>,
    /// `symlink_collisions`: image symlinks where ROOT has a directory.
    pub symlink_collisions: Vec<String>,
    /// Whether `internal_collisions` is not empty: two image files that land
    /// on one real path (through a symlinked directory in ROOT) and differ.
    pub internal_collisions: bool,
}

/// The settings `_collision_protect` reads.
pub struct CollisionScanSettings<'a> {
    /// `srcroot`: the image directory `${D}`.
    pub srcroot: &'a Path,
    /// `settings["ROOT"]`.
    pub destroot: &'a Path,
    /// `self._eroot`.
    pub eroot: &'a Path,
    /// `shlex.split(COLLISION_IGNORE)`.
    pub collision_ignore: &'a [String],
    /// `plib_inodes`: (st_dev, st_ino) of every path in the preserved-libs
    /// registry (`_lstat_inode_map`, :4124-4149); empty without preserve-libs.
    pub preserved_inodes: &'a HashSet<(u64, u64)>,
}

/// Python's `os.path.join(ROOT, path.lstrip(sep))` as text: ROOT keeps its
/// trailing slash (settings["ROOT"] always has one).
fn join_root(destroot: &str, path: &str) -> String {
    format!(
        "{}/{}",
        destroot.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// `settings["ROOT"]` as Portage keeps it: normalized, with a trailing slash.
fn root_string(root: &Path) -> String {
    let root = normalize_path(&root.to_string_lossy());
    if root.ends_with('/') {
        root
    } else {
        format!("{root}/")
    }
}

/// treewalk's `os.walk(srcroot)` (vartree.py:4562-4615): top-down, every
/// directory's entries in `os.scandir` order (readdir's), the non-directory
/// entries first, a regular file to `filelist` and a symlink to `linklist`
/// (paths relative to srcroot). `os.walk` puts a symlink to a directory in
/// `dirs` and does not descend into it (followlinks=False), so it is in
/// neither list.
pub fn image_file_lists(srcroot: &Path) -> io::Result<(Vec<String>, Vec<String>)> {
    let mut files = Vec::new();
    let mut links = Vec::new();
    walk_image(srcroot, "", &mut files, &mut links)?;
    Ok((files, links))
}

fn walk_image(
    srcroot: &Path,
    relative: &str,
    files: &mut Vec<String>,
    links: &mut Vec<String>,
) -> io::Result<()> {
    let directory = srcroot.join(relative);
    let mut dirs = Vec::new();
    let mut nondirs = Vec::new();
    for entry in std::fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        let kind = entry.file_type()?;
        // os.scandir's DirEntry.is_dir() follows a symlink.
        let is_dir = if kind.is_symlink() {
            std::fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir())
        } else {
            kind.is_dir()
        };
        if is_dir {
            dirs.push((path, kind.is_symlink()));
        } else {
            nondirs.push(path);
        }
    }
    for path in nondirs {
        let kind = std::fs::symlink_metadata(srcroot.join(&path))?.file_type();
        if kind.is_file() {
            files.push(path);
        } else if kind.is_symlink() {
            links.push(path);
        }
    }
    for (path, symlink) in dirs {
        if !symlink {
            walk_image(srcroot, &path, files, links)?;
        }
    }
    Ok(())
}

/// `_collision_protect` (vartree.py:3927-4122). `owned` is the test the loop
/// makes for a path no preserved library holds: `ver.isowner(f)` for each
/// package of `mypkglist` (the instances in the slot and the blockers),
/// then `self.isprotected(full_path)`; it gets `full_path`.
///
/// The read-only filesystem set (`dirs_ro`, :4010-4019) is not computed:
/// the merge root is the case tree, which the merge must be able to write.
pub fn scan_collisions(
    settings: &CollisionScanSettings<'_>,
    file_list: &[String],
    symlink_list: &[String],
    owned: &dyn Fn(&str) -> bool,
) -> io::Result<CollisionScan> {
    let destroot = root_string(settings.destroot);
    let eroot = root_string(settings.eroot);
    // :3935-3940
    let collision_ignore: Vec<String> = settings
        .collision_ignore
        .iter()
        .map(|pattern| {
            if settings
                .eroot
                .join(pattern.trim_start_matches('/'))
                .is_dir()
            {
                format!("{}/*", normalize_path(pattern))
            } else {
                pattern.clone()
            }
        })
        .collect();
    let mut scan = CollisionScan::default();
    let mut real_relative_paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let entries = file_list
        .iter()
        .map(|f| (f, false))
        .chain(symlink_list.iter().map(|f| (f, true)));
    for (f, symlink) in entries {
        let mut f = f.clone();
        let mut dest_path = normalize_path(&join_root(&destroot, &f));
        // Relative path with symbolic links resolved only in parent
        // directories (:4000-4008).
        let (parent, basename) = dest_path.rsplit_once('/').unwrap_or(("", &dest_path));
        let real_parent = python_realpath(if parent.is_empty() { "/" } else { parent });
        let real = format!("{}/{basename}", real_parent.trim_end_matches('/'));
        let real_relative = real.get(destroot.len()..).unwrap_or_default().to_string();
        real_relative_paths
            .entry(real_relative)
            .or_default()
            .push(f.trim_start_matches('/').to_string());

        let dest_lstat = match std::fs::symlink_metadata(&dest_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if error.raw_os_error() == Some(ENOTDIR) => {
                // A non-directory is where this package expects a directory
                // (:4027-4050).
                let mut parent_path = dest_path.clone();
                let mut found = None;
                while parent_path.len() > destroot.len() {
                    parent_path = parent_path.rsplit_once('/').map_or_else(
                        || "/".to_string(),
                        |(head, _)| {
                            if head.is_empty() {
                                "/".to_string()
                            } else {
                                head.to_string()
                            }
                        },
                    );
                    match std::fs::symlink_metadata(&parent_path) {
                        Ok(metadata) => {
                            found = Some(metadata);
                            break;
                        }
                        Err(error) if error.raw_os_error() == Some(ENOTDIR) => {}
                        Err(error) => return Err(error),
                    }
                }
                let Some(metadata) = found else {
                    return Err(io::Error::other(format!(
                        "unable to find non-directory parent for '{dest_path}'"
                    )));
                };
                dest_path = parent_path;
                f = format!("/{}", dest_path.get(destroot.len()..).unwrap_or_default());
                if scan.collisions.contains(&f) {
                    continue;
                }
                metadata
            }
            Err(error) => return Err(error),
        };
        if !f.starts_with('/') {
            f = format!("/{f}");
        }
        // :4056-4062, banned by PMS (bug #326685).
        if dest_lstat.is_dir() && symlink {
            scan.symlink_collisions.push(f.clone());
            scan.collisions.push(f);
            continue;
        }
        // :4064-4076: the package takes over a preserved library.
        if settings
            .preserved_inodes
            .contains(&(dest_lstat.dev(), dest_lstat.ino()))
        {
            continue;
        }
        let full_path = join_root(&destroot, &f);
        if owned(&full_path) {
            continue;
        }
        // f_match = full_path[len(self._eroot) - 1 :]
        let f_match = full_path
            .get(eroot.len().saturating_sub(1)..)
            .unwrap_or_default();
        if !collision_ignore
            .iter()
            .any(|pattern| python_fnmatch(f_match, pattern))
        {
            scan.collisions.push(f);
        }
    }
    // :4096-4111
    for mut files in real_relative_paths.into_values() {
        if files.len() < 2 {
            continue;
        }
        files.sort();
        for pair in files.windows(2) {
            let file1 = settings.srcroot.join(&pair[0]);
            let file2 = settings.srcroot.join(&pair[1]);
            if files_differ(&file1, &file2)? {
                scan.internal_collisions = true;
            }
        }
    }
    Ok(scan)
}

const ENOTDIR: i32 = 20;

/// `os.path.realpath(path)` (not strict) for a normalized absolute path:
/// the symlinks of its longest existing prefix resolved, the rest appended
/// as it is.
fn python_realpath(path: &str) -> String {
    let mut existing = path.to_string();
    let mut rest: Vec<String> = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&existing) {
            let mut real = real.to_string_lossy().into_owned();
            for component in rest.iter().rev() {
                real = format!("{}/{component}", real.trim_end_matches('/'));
            }
            return real;
        }
        match existing.rsplit_once('/') {
            Some((head, tail)) if !existing.is_empty() && existing != "/" => {
                rest.push(tail.to_string());
                existing = if head.is_empty() {
                    "/".to_string()
                } else {
                    head.to_string()
                };
            }
            _ => return path.to_string(),
        }
    }
}

/// `compare_files(file1, file2, skipped_types=("atime", "mtime", "ctime"))`
/// is not empty (portage/util/_compare_files.py).
fn files_differ(file1: &Path, file2: &Path) -> io::Result<bool> {
    let stat1 = std::fs::symlink_metadata(file1)?;
    let stat2 = std::fs::symlink_metadata(file2)?;
    if (stat1.dev(), stat1.ino()) == (stat2.dev(), stat2.ino()) {
        return Ok(false);
    }
    const S_IFMT: u32 = 0o170_000;
    let type_differs = stat1.mode() & S_IFMT != stat2.mode() & S_IFMT;
    if type_differs
        || stat1.mode() & 0o7777 != stat2.mode() & 0o7777
        || stat1.uid() != stat2.uid()
        || stat1.gid() != stat2.gid()
        || stat1.rdev() != stat2.rdev()
    {
        return Ok(true);
    }
    let xattrs = |path: &Path| {
        crate::xattr::get_all(path, crate::xattr::SymlinkMode::NoFollow).map(|mut all| {
            all.sort();
            all
        })
    };
    if let (Ok(first), Ok(second)) = (xattrs(file1), xattrs(file2))
        && first != second
    {
        return Ok(true);
    }
    if stat1.len() != stat2.len() {
        return Ok(true);
    }
    let content = |path: &Path, symlink: bool| -> io::Result<Vec<u8>> {
        if symlink {
            Ok(std::fs::read_link(path)?
                .into_os_string()
                .into_encoded_bytes())
        } else {
            std::fs::read(path)
        }
    };
    Ok(content(file1, stat1.file_type().is_symlink())?
        != content(file2, stat2.file_type().is_symlink())?)
}

/// Python's `fnmatch.fnmatch(name, pattern)` on POSIX (fnmatch.translate):
/// `*` matches any run of characters, slashes included, `?` one character,
/// `[seq]` / `[!seq]` a character set with ranges (a `[` with no closing `]`
/// is literal), and everything else, a backslash too, matches itself.
pub fn python_fnmatch(name: &str, pattern: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    fnmatch_at(&name, &pattern)
}

fn fnmatch_at(name: &[char], pattern: &[char]) -> bool {
    let Some((&first, rest)) = pattern.split_first() else {
        return name.is_empty();
    };
    match first {
        '*' => (0..=name.len()).any(|skip| fnmatch_at(&name[skip..], rest)),
        '?' => !name.is_empty() && fnmatch_at(&name[1..], rest),
        '[' => match char_set(rest) {
            Some((matcher, after)) => {
                name.first().is_some_and(|&ch| matcher(ch)) && fnmatch_at(&name[1..], after)
            }
            None => name.first() == Some(&'[') && fnmatch_at(&name[1..], rest),
        },
        literal => name.first() == Some(&literal) && fnmatch_at(&name[1..], rest),
    }
}

/// fnmatch.translate's `[...]`: `pattern` starts after the `[`. Returns the
/// set's test and the pattern after its `]`, or None when there is no `]`.
fn char_set(pattern: &[char]) -> Option<(impl Fn(char) -> bool, &[char])> {
    let mut index = 0;
    if pattern.get(index) == Some(&'!') {
        index += 1;
    }
    // A `]` right after `[` or `[!` is part of the set.
    if pattern.get(index) == Some(&']') {
        index += 1;
    }
    while pattern.get(index).is_some_and(|&ch| ch != ']') {
        index += 1;
    }
    if index >= pattern.len() {
        return None;
    }
    let (negate, body) = match pattern[..index].split_first() {
        Some((&'!', body)) => (true, body.to_vec()),
        _ => (false, pattern[..index].to_vec()),
    };
    let mut ranges = Vec::new();
    let mut position = 0;
    while position < body.len() {
        if position + 2 < body.len() && body[position + 1] == '-' {
            ranges.push((body[position], body[position + 2]));
            position += 3;
        } else {
            ranges.push((body[position], body[position]));
            position += 1;
        }
    }
    let matcher =
        move |ch: char| ranges.iter().any(|&(low, high)| low <= ch && ch <= high) != negate;
    Some((matcher, &pattern[index + 1..]))
}

/// An installed package's CONTENTS for `dblink.isowner`: its paths under
/// ROOT (EPREFIX included), normalized.
pub struct InstalledContents {
    paths: HashSet<String>,
    basenames: HashSet<String>,
    parent_inodes: std::cell::OnceCell<BTreeMap<(u64, u64), Vec<String>>>,
}

impl InstalledContents {
    /// `paths` are full paths (ROOT joined with the CONTENTS entry).
    pub fn new(paths: impl IntoIterator<Item = String>) -> Self {
        let paths: HashSet<String> = paths
            .into_iter()
            .map(|path| normalize_path(&path))
            .collect();
        let basenames = paths
            .iter()
            .map(|path| path.rsplit('/').next().unwrap_or(path).to_string())
            .collect();
        Self {
            paths,
            basenames,
            parent_inodes: std::cell::OnceCell::new(),
        }
    }

    /// `dblink._match_contents(destfile) is not False` (vartree.py:3467-3555)
    /// for a destfile already joined to ROOT: the path itself, or, as a
    /// symlinked directory may name a parent differently, an entry with the
    /// same basename whose parent directory is the same inode (stat follows
    /// symlinks).
    pub fn owns(&self, full_path: &str) -> bool {
        let destfile = normalize_path(full_path);
        if self.paths.contains(&destfile) {
            return true;
        }
        if self.paths.is_empty() {
            return false;
        }
        let (parent, basename) = destfile.rsplit_once('/').unwrap_or(("", &destfile));
        if !self.basenames.contains(basename) {
            return false;
        }
        let parent = if parent.is_empty() { "/" } else { parent };
        let Ok(parent_stat) = std::fs::metadata(parent) else {
            return false;
        };
        let inodes = self.parent_inodes.get_or_init(|| {
            let mut inodes: BTreeMap<(u64, u64), Vec<String>> = BTreeMap::new();
            let mut seen = HashSet::new();
            for path in &self.paths {
                let p_path = path
                    .rsplit_once('/')
                    .map_or("/", |(head, _)| if head.is_empty() { "/" } else { head });
                if !seen.insert(p_path.to_string()) {
                    continue;
                }
                if let Ok(metadata) = std::fs::metadata(p_path) {
                    inodes
                        .entry((metadata.dev(), metadata.ino()))
                        .or_default()
                        .push(p_path.to_string());
                }
            }
            inodes
        });
        inodes
            .get(&(parent_stat.dev(), parent_stat.ino()))
            .is_some_and(|parents| {
                parents.iter().any(|p_path| {
                    self.paths
                        .contains(&format!("{}/{basename}", p_path.trim_end_matches('/')))
                })
            })
    }
}

/// The FEATURES treewalk's collision report reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CollisionFeatures {
    pub collision_protect: bool,
    pub protect_owned: bool,
}

/// An elog message treewalk writes for phase "preinst": the elog class
/// (`WARN` for ewarn, `ERROR` for eerror) and the line.
pub type ElogLine = (&'static str, String);

/// What treewalk does with the collisions it found (vartree.py:4753-4944).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollisionOutcome {
    /// No collision: nothing is written.
    Clean,
    /// "Package '...' merged despite file collisions": the merge goes on
    /// after these messages.
    MergedDespite(Vec<ElogLine>),
    /// treewalk returns 1 here: internal collisions (:4753-4790), a
    /// symlink/directory collision (:4921-4923), collision-protect, or
    /// protect-owned with an installed owner (:4924-4929). Those reports are
    /// not ported; the merge transaction refuses these merges itself.
    Abort,
}

/// treewalk's report on a [`CollisionScan`] (vartree.py:4753-4944).
/// `owners_found` is `bool(owners)` of the owners search (:4872-4890), only
/// read when the search runs; `portage_quiet` is PORTAGE_QUIET == "1".
pub fn collision_outcome(
    cpv: &str,
    scan: &CollisionScan,
    destroot: &Path,
    features: CollisionFeatures,
    portage_quiet: bool,
    owners_found: bool,
) -> CollisionOutcome {
    if scan.internal_collisions {
        return CollisionOutcome::Abort;
    }
    if scan.collisions.is_empty() {
        // `if symlink_collisions:` (:4792) adds to collisions as well, so
        // nothing is reported without a collision.
        return CollisionOutcome::Clean;
    }
    let CollisionFeatures {
        collision_protect,
        protect_owned,
    } = features;
    let search = collision_protect || protect_owned || !scan.symlink_collisions.is_empty();
    // :4920-4929: `elif collision_protect or protect_owned and owners:`
    if !scan.symlink_collisions.is_empty() || collision_protect || (protect_owned && owners_found) {
        return CollisionOutcome::Abort;
    }
    let destroot = root_string(destroot);
    let mut lines: Vec<ElogLine> = Vec::new();
    // :4810-4842
    let mut msg = String::from(
        "This package will overwrite one or more files that may belong to other packages (see list below).",
    );
    if !(collision_protect || protect_owned) {
        msg.push_str(
            " Add either \"collision-protect\" or \"protect-owned\" to FEATURES in make.conf \
             if you would like the merge to abort in cases like this. See the make.conf man \
             page for more information about these features.",
        );
    }
    if !portage_quiet {
        msg.push_str(
            " You can use a command such as `portageq owners / <filename>` to identify the \
             installed package that owns a file. If portageq reports that only one package \
             owns a file then do NOT file a bug report. A bug report is only useful if it \
             identifies at least two or more packages that are known to install the same \
             file(s). If a collision occurs and you can not explain where the file came from \
             then you should simply ignore the collision since there is not enough information \
             to determine if a real problem exists. Please do NOT file a bug report at \
             https://bugs.gentoo.org/ unless you report exactly which two packages install the \
             same file(s). See https://wiki.gentoo.org/wiki/Knowledge_Base:Blockers for tips on \
             how to solve the problem. And once again, please do NOT file a bug report unless \
             you have completely understood the above message.",
        );
    }
    // :4847-4858 (collision_protect is false here, so no "NOT merged" line)
    let mut error: Vec<String> = crate::session::python_textwrap(&msg, 70);
    error.push(String::new());
    error.push("Detected file collision(s):".to_string());
    error.push(String::new());
    error.extend(
        scan.collisions
            .iter()
            .map(|f| format!("\t{}", join_root(&destroot, f))),
    );
    lines.extend(error.into_iter().map(|line| ("ERROR", line)));
    if search {
        // :4861-4870
        for line in [
            "",
            "Searching all installed packages for file collisions...",
            "",
            "Press Ctrl-C to Stop",
            "",
        ] {
            lines.push(("ERROR", line.to_string()));
        }
        // :4892-4907: no owner (an owner aborted above), and
        // collision_message_type stays ewarn.
        lines.push((
            "WARN",
            "None of the installed packages claim the file(s).".to_string(),
        ));
        lines.push(("WARN", String::new()));
    }
    // :4930-4944
    let summary = format!(
        "Package '{cpv}' merged despite file collisions. If necessary, refer to your elog \
         messages for the whole content of the above message."
    );
    lines.extend(
        crate::session::python_textwrap(&summary, 70)
            .into_iter()
            .map(|line| ("WARN", line)),
    );
    CollisionOutcome::MergedDespite(lines)
}

/// The preserved-libs registry paths' inodes (`_lstat_inode_map`,
/// vartree.py:4124-4149): each path is lstat'ed under ROOT.
pub fn preserved_inodes<'a>(
    destroot: &Path,
    paths: impl IntoIterator<Item = &'a str>,
) -> HashSet<(u64, u64)> {
    paths
        .into_iter()
        .filter_map(|path| {
            std::fs::symlink_metadata(destroot.join(path.trim_start_matches('/'))).ok()
        })
        .map(|metadata| (metadata.dev(), metadata.ino()))
        .collect()
}

/// `os.path.join(ROOT, entry)` for an installed CONTENTS entry the port keeps
/// relative to EROOT.
pub fn contents_full_path(eroot: &Path, entry: &str) -> String {
    let mut path = PathBuf::from(eroot);
    path.push(entry.trim_start_matches('/'));
    path.to_string_lossy().into_owned()
}
