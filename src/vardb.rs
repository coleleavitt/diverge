//! Installed-package database (`vartree`) loading from a real `/var/db/pkg`.
//!
//! Each installed package is a directory `<category>/<pf>/` under the VDB root
//! containing one file per metadata key (`SLOT`, `KEYWORDS`, `IUSE`, `USE`,
//! `DEPEND`, `RDEPEND`, ...) whose contents are the value. This loader reads
//! that tree into a [`PackageDb`] tagged as installed.
//!
//! VDB writes happen only after an executor merge against an explicit root.
//!
//! Reference:
//! - `research/portage/lib/portage/dbapi/vartree.py` (`vardbapi`)

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::dbapi::{PackageDb, PackageMetadata};
use crate::executor::merge::ContentEntry;

const MAX_VDB_METADATA_BYTES: u64 = 16 * 1024 * 1024;

/// Error raised while loading the installed-package database.
#[derive(Debug)]
pub enum VardbError {
    /// An I/O error reading the VDB tree.
    Io(String),
}

impl fmt::Display for VardbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for VardbError {}

/// Metadata-file keys read from each installed package directory.
const RAW_METADATA_KEYS: &[&str] = &[
    "DEPEND",
    "RDEPEND",
    "PDEPEND",
    "BDEPEND",
    "IDEPEND",
    "REQUIRED_USE",
    "CHOST",
    "LICENSE",
    // Read by the search output (`_aux_get` of DESCRIPTION and HOMEPAGE).
    "DESCRIPTION",
    "HOMEPAGE",
    "PROPERTIES",
    "RESTRICT",
    "PROVIDES",
    "REQUIRES",
    "NEEDED.ELF.2",
    "DEFINED_PHASES",
    "INHERITED",
    "COUNTER",
    "BUILD_TIME",
    "BUILD_ID",
    "SIZE",
    "BINARY_URI",
    "MERGE_TYPE",
    // With its `+`/`-` defaults, which `config.setcpv(pkg)` reads.
    "IUSE",
];

/// Loads the installed-package database rooted at `vdb_root` (typically
/// `<eroot>/var/db/pkg`). A missing root yields an empty db (nothing installed).
pub fn load(vdb_root: impl AsRef<Path>) -> Result<PackageDb, VardbError> {
    let vdb_root = vdb_root.as_ref();
    let mut db = PackageDb::new();
    if !vdb_root.is_dir() {
        return Ok(db);
    }

    // List the package directories in order, read them in parallel, then
    // insert them in listing order, so the result does not depend on
    // scheduling.
    let mut packages: Vec<(String, PathBuf)> = Vec::new();
    for category in read_dir_sorted(vdb_root)? {
        let cat_path = vdb_root.join(&category);
        let Ok(category_metadata) = std::fs::symlink_metadata(&cat_path) else {
            continue;
        };
        if !category_metadata.is_dir()
            || category_metadata.file_type().is_symlink()
            || category.starts_with('.')
        {
            continue;
        }
        for pf in read_dir_sorted(&cat_path)? {
            if pf.starts_with('.') {
                continue;
            }
            let pkg_dir = cat_path.join(&pf);
            let Ok(package_metadata) = std::fs::symlink_metadata(&pkg_dir) else {
                continue;
            };
            if !package_metadata.is_dir() || package_metadata.file_type().is_symlink() {
                continue;
            }
            packages.push((format!("{category}/{pf}"), pkg_dir));
        }
    }
    let entries =
        crate::parallel::parallel_map(&packages, |(_, pkg_dir)| read_package_dir(pkg_dir));
    for ((cpv, _), metadata) in packages.into_iter().zip(entries) {
        db.insert(cpv, metadata);
    }
    Ok(db)
}

/// Reads one installed package directory into [`PackageMetadata`]; a
/// binary package's build-info directory has the same layout.
pub(crate) fn read_package_dir(pkg_dir: &Path) -> PackageMetadata {
    let read_raw = |key: &str| -> Option<String> {
        let path = pkg_dir.join(key);
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_VDB_METADATA_BYTES {
            return None;
        }
        std::fs::read_to_string(path)
            .ok()
            .map(|value| value.trim_end_matches(['\r', '\n']).to_string())
    };
    let read = |key: &str| -> Option<String> {
        read_raw(key).map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
    };
    let tokens = |key: &str| -> Vec<String> {
        read(key)
            .map(|v| v.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default()
    };

    let (slot, sub_slot) = split_slot(read("SLOT").as_deref().unwrap_or("0"));
    let mut deps = std::collections::BTreeMap::new();
    for key in RAW_METADATA_KEYS {
        let value = if *key == "NEEDED.ELF.2" {
            read_raw(key)
        } else {
            read(key)
        };
        if let Some(value) = value {
            deps.insert((*key).to_string(), value);
        }
    }

    PackageMetadata {
        slot: Some(slot),
        sub_slot,
        repo: read("repository"),
        eapi: read("EAPI").or_else(|| Some("0".to_string())),
        iuse: tokens("IUSE").iter().map(|t| strip_default(t)).collect(),
        use_enabled: tokens("USE"),
        keywords: tokens("KEYWORDS"),
        deps,
    }
}

fn strip_default(token: &str) -> String {
    token.trim_start_matches(['+', '-']).to_string()
}

fn split_slot(slot: &str) -> (String, Option<String>) {
    match slot.split_once('/') {
        Some((s, sub)) => (s.to_string(), Some(sub.to_string())),
        None => (slot.to_string(), None),
    }
}

fn split_cpv_parts(cpv: &str) -> Result<(&str, &str), VardbError> {
    let Some((category, pf)) = cpv.split_once('/') else {
        return Err(VardbError::Io(format!("invalid cpv: '{cpv}'")));
    };
    if !valid_vdb_component(category) || !valid_vdb_component(pf) {
        return Err(VardbError::Io(format!("unsafe cpv: '{cpv}'")));
    }
    Ok((category, pf))
}

fn valid_vdb_component(value: &str) -> bool {
    !value.is_empty() && value != "." && value != ".." && !value.contains('/')
}

fn absolute_clean_path(path: &Path) -> Result<PathBuf, VardbError> {
    if path.as_os_str().is_empty() {
        return Err(VardbError::Io("empty VDB path".to_string()));
    }
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| VardbError::Io(format!("current directory: {error}")))?
            .join(path)
    };
    if path
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(VardbError::Io(format!(
            "unsafe VDB path: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn checked_directory_if_exists(path: &Path) -> Result<Option<PathBuf>, VardbError> {
    let path = absolute_clean_path(path)?;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(VardbError::Io(format!("{}: {error}", current.display())));
            }
        };
        if metadata.file_type().is_symlink() {
            return Err(VardbError::Io(format!(
                "unsafe VDB path contains a symlink: {}",
                current.display()
            )));
        }
        if !metadata.is_dir() {
            return Err(VardbError::Io(format!(
                "VDB path component is not a directory: {}",
                current.display()
            )));
        }
    }
    Ok(Some(path))
}

fn checked_directory(path: &Path) -> Result<PathBuf, VardbError> {
    checked_directory_if_exists(path)?
        .ok_or_else(|| VardbError::Io(format!("VDB directory does not exist: {}", path.display())))
}

fn ensure_directory_tree(path: &Path) -> Result<PathBuf, VardbError> {
    let path = absolute_clean_path(path)?;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(VardbError::Io(format!(
                    "unsafe VDB path contains a symlink: {}",
                    current.display()
                )));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(VardbError::Io(format!(
                    "VDB path component is not a directory: {}",
                    current.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err(VardbError::Io(format!("{}: {error}", current.display())));
                    }
                }
                checked_directory(&current)?;
            }
            Err(error) => {
                return Err(VardbError::Io(format!("{}: {error}", current.display())));
            }
        }
    }
    checked_directory(&path)
}

struct DirectoryGuard {
    path: PathBuf,
    #[cfg(unix)]
    file: std::fs::File,
}

impl DirectoryGuard {
    fn open(path: &Path) -> Result<Self, VardbError> {
        let path = checked_directory(path)?;
        #[cfg(unix)]
        let file = std::fs::File::open(&path)
            .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
        let guard = Self {
            path,
            #[cfg(unix)]
            file,
        };
        guard.verify()?;
        Ok(guard)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn verify(&self) -> Result<(), VardbError> {
        let path = checked_directory(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let opened = self
                .file
                .metadata()
                .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
            let linked = std::fs::symlink_metadata(&path)
                .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
            if opened.dev() != linked.dev() || opened.ino() != linked.ino() {
                return Err(VardbError::Io(format!(
                    "VDB directory changed during mutation: {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }
}

fn ensure_vdb_directory(parent: &Path, component: &str) -> Result<PathBuf, VardbError> {
    let parent = DirectoryGuard::open(parent)?;
    let path = parent.path().join(component);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(VardbError::Io(format!(
            "unsafe VDB symlink: {}",
            path.display()
        ))),
        Ok(metadata) if metadata.is_dir() => checked_directory(&path),
        Ok(_) => Err(VardbError::Io(format!(
            "VDB path is not a directory: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::create_dir(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(VardbError::Io(format!("{}: {error}", path.display())));
                }
            }
            parent.verify()?;
            checked_directory(&path)
        }
        Err(error) => Err(VardbError::Io(format!("{}: {error}", path.display()))),
    }
}

fn existing_package_dir(vdb_root: &Path, cpv: &str) -> Result<Option<PathBuf>, VardbError> {
    let (category, pf) = split_cpv_parts(cpv)?;
    let Some(vdb_root) = checked_directory_if_exists(vdb_root)? else {
        return Ok(None);
    };
    let category = vdb_root.join(category);
    let category_metadata = match std::fs::symlink_metadata(&category) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(VardbError::Io(format!("{}: {error}", category.display())));
        }
    };
    if category_metadata.file_type().is_symlink() || !category_metadata.is_dir() {
        return Err(VardbError::Io(format!(
            "unsafe VDB category path: {}",
            category.display()
        )));
    }
    let category = checked_directory(&category)?;
    let package = category.join(pf);
    let package_metadata = match std::fs::symlink_metadata(&package) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(VardbError::Io(format!("{}: {error}", package.display())));
        }
    };
    if package_metadata.file_type().is_symlink() || !package_metadata.is_dir() {
        return Err(VardbError::Io(format!(
            "unsafe VDB package path: {}",
            package.display()
        )));
    }
    checked_directory(&package).map(Some)
}

fn valid_metadata_key(key: &str) -> bool {
    !key.is_empty()
        && key != "."
        && key != ".."
        && key.bytes().all(|byte| {
            byte.is_ascii_uppercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'.')
        })
}

fn reserved_metadata_key(key: &str) -> bool {
    matches!(
        key,
        "CATEGORY" | "PF" | "COUNTER" | "SLOT" | "EAPI" | "IUSE" | "USE" | "KEYWORDS" | "CONTENTS"
    )
}

fn validate_install_directory(path: &Path) -> Result<(), VardbError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(VardbError::Io(format!(
            "unsafe VDB package symlink: {}",
            path.display()
        ))),
        Ok(metadata) if metadata.is_dir() => checked_directory(path).map(|_| ()),
        Ok(_) => Err(VardbError::Io(format!(
            "VDB package path is not a directory: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VardbError::Io(format!("{}: {error}", path.display()))),
    }
}

fn create_staging_directory(category_dir: &Path, pf: &str) -> Result<PathBuf, VardbError> {
    let category_dir = DirectoryGuard::open(category_dir)?;
    for attempt in 0..128 {
        category_dir.verify()?;
        let path = category_dir.path().join(format!(
            ".diverge-merging-{pf}-{}-{attempt}",
            std::process::id()
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => {
                category_dir.verify()?;
                return checked_directory(&path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&path)
                    .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(VardbError::Io(format!(
                        "unsafe VDB staging path: {}",
                        path.display()
                    )));
                }
            }
            Err(error) => {
                return Err(VardbError::Io(format!("{}: {error}", path.display())));
            }
        }
    }
    Err(VardbError::Io(format!(
        "unable to allocate VDB staging directory under {}",
        category_dir.path().display()
    )))
}

fn write_install_metadata(
    package_dir: &Path,
    category: &str,
    pf: &str,
    counter: u64,
    metadata: &PackageMetadata,
    contents: &str,
) -> Result<(), VardbError> {
    let write = |key: &str, value: &str| -> Result<(), VardbError> {
        let path = package_dir.join(key);
        write_new_file(&path, format!("{value}\n").as_bytes())
    };
    write("CATEGORY", category)?;
    write("PF", pf)?;
    write("COUNTER", &counter.to_string())?;
    write(
        "SLOT",
        &metadata.aux("SLOT").unwrap_or_else(|| "0".to_string()),
    )?;
    if let Some(eapi) = &metadata.eapi {
        write("EAPI", eapi)?;
    }
    if let Some(repo) = &metadata.repo {
        write("repository", repo)?;
    }
    write("IUSE", &metadata.iuse.join(" "))?;
    write("USE", &metadata.use_enabled.join(" "))?;
    write("KEYWORDS", &metadata.keywords.join(" "))?;
    for (key, value) in &metadata.deps {
        if !reserved_metadata_key(key) {
            write(key, value)?;
        }
    }
    let contents_path = package_dir.join("CONTENTS");
    write_new_file(&contents_path, contents.as_bytes())
}

fn commit_install_directory(staging: &Path, destination: &Path) -> Result<(), VardbError> {
    let parent = destination.parent().ok_or_else(|| {
        VardbError::Io(format!(
            "VDB package has no parent: {}",
            destination.display()
        ))
    })?;
    if staging.parent() != Some(parent) {
        return Err(VardbError::Io(format!(
            "VDB staging path is outside package category: {}",
            staging.display()
        )));
    }
    let parent = DirectoryGuard::open(parent)?;
    checked_directory(staging)?;
    let destination_metadata = match std::fs::symlink_metadata(destination) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(VardbError::Io(format!(
                "{}: {error}",
                destination.display()
            )));
        }
    };
    if destination_metadata.is_none() {
        parent.verify()?;
        std::fs::rename(staging, destination)
            .map_err(|error| VardbError::Io(format!("{}: {error}", destination.display())))?;
        parent.verify()?;
        checked_directory(destination)?;
        return Ok(());
    }
    let destination_metadata = destination_metadata.expect("checked as present");
    if destination_metadata.file_type().is_symlink() || !destination_metadata.is_dir() {
        return Err(VardbError::Io(format!(
            "unsafe VDB package path: {}",
            destination.display()
        )));
    }
    checked_directory(destination)?;
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("package");
    let backup = unused_vdb_path(parent.path(), &format!(".diverge-backup-{name}"))?;
    parent.verify()?;
    std::fs::rename(destination, &backup)
        .map_err(|error| VardbError::Io(format!("{}: {error}", destination.display())))?;
    parent.verify()?;
    if let Err(error) = std::fs::rename(staging, destination) {
        let restore = std::fs::rename(&backup, destination);
        return match restore {
            Ok(()) => Err(VardbError::Io(format!(
                "{}: {error}",
                destination.display()
            ))),
            Err(restore_error) => Err(VardbError::Io(format!(
                "{}: {error}; failed to restore {}: {restore_error}",
                destination.display(),
                backup.display()
            ))),
        };
    }
    parent.verify()?;
    std::fs::remove_dir_all(&backup)
        .map_err(|error| VardbError::Io(format!("{}: {error}", backup.display())))
}

fn unused_vdb_path(parent: &Path, prefix: &str) -> Result<PathBuf, VardbError> {
    let parent = DirectoryGuard::open(parent)?;
    for attempt in 0..128 {
        parent.verify()?;
        let path = parent
            .path()
            .join(format!("{prefix}-{}-{attempt}", std::process::id()));
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(VardbError::Io(format!(
                    "unsafe VDB temporary path: {}",
                    path.display()
                )));
            }
            Ok(_) => continue,
            Err(error) => {
                return Err(VardbError::Io(format!("{}: {error}", path.display())));
            }
        }
    }
    Err(VardbError::Io(format!(
        "unable to allocate VDB backup path under {}",
        parent.path().display()
    )))
}

fn write_new_file(path: &Path, content: &[u8]) -> Result<(), VardbError> {
    let parent = path
        .parent()
        .ok_or_else(|| VardbError::Io(format!("VDB file has no parent: {}", path.display())))?;
    let parent = DirectoryGuard::open(parent)?;
    parent.verify()?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
    file.write_all(content)
        .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
    parent.verify()
}

fn write_temporary_file(
    parent: &Path,
    prefix: &str,
    content: &[u8],
) -> Result<PathBuf, VardbError> {
    let parent = DirectoryGuard::open(parent)?;
    for attempt in 0..128 {
        parent.verify()?;
        let path = parent
            .path()
            .join(format!("{prefix}-{}-{attempt}", std::process::id()));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&path)
                    .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
                if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                    return Err(VardbError::Io(format!(
                        "unsafe VDB temporary path: {}",
                        path.display()
                    )));
                }
                continue;
            }
            Err(error) => {
                return Err(VardbError::Io(format!("{}: {error}", path.display())));
            }
        };
        if let Err(error) = file.write_all(content) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(VardbError::Io(format!("{}: {error}", path.display())));
        }
        parent.verify()?;
        return Ok(path);
    }
    Err(VardbError::Io(format!(
        "unable to allocate VDB temporary file under {}",
        parent.path().display()
    )))
}

fn next_install_counter(vdb_root: &Path) -> Result<u64, VardbError> {
    let vdb_root = checked_directory(vdb_root)?;
    let mut maximum = 0u64;
    for category in read_dir_sorted(&vdb_root)? {
        if category.starts_with('.') {
            continue;
        }
        let category = checked_directory(&vdb_root.join(category))?;
        for package in read_dir_sorted(&category)? {
            if package.starts_with('.') {
                continue;
            }
            let package = checked_directory(&category.join(package))?;
            let counter = package.join("COUNTER");
            let Some(value) = read_regular_metadata(&counter)? else {
                continue;
            };
            let value = value.trim().parse::<u64>().map_err(|_| {
                VardbError::Io(format!("invalid VDB counter: {}", counter.display()))
            })?;
            maximum = maximum.max(value);
        }
    }
    maximum
        .checked_add(1)
        .ok_or_else(|| VardbError::Io("VDB counter overflow".to_string()))
}

fn read_dir_sorted(path: &Path) -> Result<Vec<String>, VardbError> {
    let mut names: Vec<String> = std::fs::read_dir(path)
        .map_err(|e| VardbError::Io(format!("{}: {e}", path.display())))?
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();
    names.sort();
    Ok(names)
}

/// The conventional VDB path under an EROOT (`<eroot>/var/db/pkg`).
pub fn vdb_path(eroot: &Path) -> PathBuf {
    eroot.join("var/db/pkg")
}

/// Creates the conventional VDB directory without following symlinked path
/// components. Returns the canonical package database root.
pub fn prepare_vdb_root(eroot: &Path) -> Result<PathBuf, VardbError> {
    let root = checked_directory(eroot)?;
    let var = ensure_vdb_directory(&root, "var")?;
    let db = ensure_vdb_directory(&var, "db")?;
    ensure_vdb_directory(&db, "pkg")
}

/// Records a newly-merged package into the VDB at `vdb_root`: writes the
/// per-key metadata files and the `CONTENTS` manifest. Mirrors what
/// `dblink.merge` records in `/var/db/pkg/<cat>/<pf>/`.
///
/// `cpv` is `category/package-version`; `contents` is the merged file list
/// (typically a [`crate::executor::merge::MergeResult`]'s `contents`). This
/// only ever writes under `vdb_root`, which callers must keep isolated in tests.
pub fn record_install(
    vdb_root: &Path,
    cpv: &str,
    metadata: &PackageMetadata,
    contents: &[ContentEntry],
) -> Result<(), VardbError> {
    record_install_with_prefix(vdb_root, "", cpv, metadata, contents)
}

/// [`record_install`] under a prefix: Portage's CONTENTS paths are absolute
/// below ROOT, so they start with `EPREFIX` (`eprefix`, empty without a
/// prefix) while `contents` is relative to `EROOT`.
pub fn record_install_with_prefix(
    vdb_root: &Path,
    eprefix: &str,
    cpv: &str,
    metadata: &PackageMetadata,
    contents: &[ContentEntry],
) -> Result<(), VardbError> {
    let (category, pf) = split_cpv_parts(cpv)?;
    for key in metadata.deps.keys() {
        if !valid_metadata_key(key) {
            return Err(VardbError::Io(format!("unsafe VDB metadata key: '{key}'")));
        }
    }
    let vdb_root = ensure_directory_tree(vdb_root)?;
    let category_dir = ensure_vdb_directory(&vdb_root, category)?;
    let pkg_dir = category_dir.join(pf);
    validate_install_directory(&pkg_dir)?;
    let counter = next_install_counter(&vdb_root)?;
    let staging = create_staging_directory(&category_dir, pf)?;
    let write_result = write_install_metadata(
        &staging,
        category,
        pf,
        counter,
        metadata,
        &render_contents(&vdb_root, eprefix, contents),
    );
    if let Err(error) = write_result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    if let Err(error) = commit_install_directory(&staging, &pkg_dir) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    Ok(())
}

/// The fields the consolidated `metadata` file carries
/// (vartree.py `_METADATA_FILE_FIELDS`, :78-104).
const METADATA_FILE_FIELDS: &[&str] = &[
    "BDEPEND",
    "BUILD_ID",
    "BUILD_TIME",
    "CHOST",
    "COUNTER",
    "DEFINED_PHASES",
    "DEPEND",
    "DESCRIPTION",
    "EAPI",
    "HOMEPAGE",
    "IDEPEND",
    "IUSE",
    "KEYWORDS",
    "LICENSE",
    "PDEPEND",
    "PROPERTIES",
    "PROVIDES",
    "RDEPEND",
    "REQUIRES",
    "RESTRICT",
    "SLOT",
    "USE",
    "repository",
];

/// Records a merged package as dblink.treewalk does (vartree.py:5002-5012,
/// 5161-5168): every file of `inforoot` (the build-info directory of the
/// build or the binary package) copied into the new entry, `COUNTER`
/// (written without a newline), `CONTENTS`, then the consolidated
/// `metadata` file as the entry's last write, and the entry moved into
/// place. `needed` replaces the copied `NEEDED.ELF.2` (the libraries
/// preserve-libs keeps in the new entry).
pub fn record_install_from_build_info(
    vdb_root: &Path,
    eprefix: &str,
    cpv: &str,
    inforoot: &Path,
    needed: Option<&str>,
    contents: &[ContentEntry],
) -> Result<(), VardbError> {
    let (category, pf) = split_cpv_parts(cpv)?;
    let vdb_root = ensure_directory_tree(vdb_root)?;
    let category_dir = ensure_vdb_directory(&vdb_root, category)?;
    let pkg_dir = category_dir.join(pf);
    validate_install_directory(&pkg_dir)?;
    let counter = next_install_counter(&vdb_root)?;
    let staging = create_staging_directory(&category_dir, pf)?;
    let written = (|| {
        copy_build_info(inforoot, &staging)?;
        if let Some(needed) = needed {
            let path = staging.join("NEEDED.ELF.2");
            std::fs::write(&path, needed)
                .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
        }
        // open(..., mode="w") over what the build-info held (a binary
        // package's own COUNTER or CONTENTS).
        for (name, content) in [
            ("COUNTER", counter.to_string()),
            ("CONTENTS", render_contents(&vdb_root, eprefix, contents)),
        ] {
            let path = staging.join(name);
            std::fs::write(&path, content)
                .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
        }
        consolidate_metadata_file(&staging)
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    if let Err(error) = commit_install_directory(&staging, &pkg_dir) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    Ok(())
}

/// `for x in os.listdir(inforoot): self.copyfile(inforoot + "/" + x)`
/// (vartree.py:5002-5003; dblink.copyfile is shutil.copyfile, :6184-6185,
/// which follows symlinks and fails on a directory).
fn copy_build_info(inforoot: &Path, destination: &Path) -> Result<(), VardbError> {
    let io =
        |path: &Path, error: std::io::Error| VardbError::Io(format!("{}: {error}", path.display()));
    for entry in std::fs::read_dir(inforoot).map_err(|error| io(inforoot, error))? {
        let entry = entry.map_err(|error| io(inforoot, error))?;
        let source = entry.path();
        if std::fs::metadata(&source)
            .map_err(|error| io(&source, error))?
            .is_dir()
        {
            return Err(VardbError::Io(format!(
                "{}: build-info entry is a directory",
                source.display()
            )));
        }
        let target = destination.join(entry.file_name());
        std::fs::copy(&source, &target).map_err(|error| io(&target, error))?;
    }
    Ok(())
}

/// `_consolidate_to_metadata_file(dbdir)` (vartree.py:233-284) as merge and
/// aux_update call it: unless `dbdir/metadata` still validates, it is
/// rewritten from the per-field files (`_write_metadata_file`, :209-230:
/// `#format=1`, the fields sorted with their whitespace collapsed, written
/// atomically) and stamped with the directory's st_mtime_ns
/// (`_stamp_metadata_file`, :184-206). The per-field files stay.
pub fn consolidate_metadata_file(dbdir: &Path) -> Result<(), VardbError> {
    let io =
        |path: &Path, error: std::io::Error| VardbError::Io(format!("{}: {error}", path.display()));
    let path = dbdir.join("metadata");
    if metadata_file_valid(&path, dbdir) {
        return Ok(());
    }
    let mut data = BTreeMap::new();
    for entry in std::fs::read_dir(dbdir).map_err(|error| io(dbdir, error))? {
        let entry = entry.map_err(|error| io(dbdir, error))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !METADATA_FILE_FIELDS.contains(&name.as_str()) {
            continue;
        }
        // An unreadable field is left out (`except OSError: pass`).
        if let Ok(bytes) = std::fs::read(entry.path()) {
            let value = String::from_utf8_lossy(&bytes)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            data.insert(name, value);
        }
    }
    if data.is_empty() {
        return Ok(());
    }
    let mut content = String::from("#format=1\n");
    for (key, value) in &data {
        content.push_str(&format!("{key}={value}\n"));
    }
    crate::util::write_atomic(&path, content.as_bytes()).map_err(|error| io(&path, error))?;
    let stamp = format!(
        "#dir_mtime={}\n",
        mtime_ns(dbdir).map_err(|error| io(dbdir, error))?
    );
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(stamp.as_bytes()))
        .map_err(|error| io(&path, error))
}

/// The end of vardbapi.aux_update (vartree.py:1137-1150): a package whose
/// per-field files changed gets its metadata file rebuilt when it has one;
/// an OSError there is ignored (`except OSError: pass`).
pub(crate) fn rebuild_metadata_file_after_update(dbdir: &Path) {
    if dbdir.join("metadata").exists() {
        let _ = consolidate_metadata_file(dbdir);
    }
}

/// `_read_metadata_file(path) is not None` (vartree.py:116-181): a
/// `#format=1` file whose `#dir_mtime=` matches the directory.
fn metadata_file_valid(path: &Path, dbdir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut version = None;
    let mut dir_mtime = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("#format=") {
            match value.parse::<i64>() {
                Ok(1) => version = Some(1),
                _ => return false,
            }
        } else if let Some(value) = line.strip_prefix("#dir_mtime=") {
            match value.parse::<i128>() {
                Ok(value) => dir_mtime = Some(value),
                Err(_) => return false,
            }
        }
    }
    version.is_some() && dir_mtime.is_some() && dir_mtime == mtime_ns(dbdir).ok()
}

/// `os.stat(path).st_mtime_ns`.
fn mtime_ns(path: &Path) -> std::io::Result<i128> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path)?;
    Ok(i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()))
}

/// Reads a recorded package's `CONTENTS` manifest back into [`ContentEntry`]
/// values (the inverse of [`record_install`]'s `render_contents`). Returns an
/// empty list when the package or its CONTENTS file is absent.
pub fn read_contents(vdb_root: &Path, cpv: &str) -> Vec<ContentEntry> {
    read_contents_with_prefix(vdb_root, "", cpv)
}

/// [`read_contents`] under a prefix: the `EPREFIX` the CONTENTS paths
/// start with is removed, so the entries are relative to `EROOT`.
pub fn read_contents_with_prefix(vdb_root: &Path, eprefix: &str, cpv: &str) -> Vec<ContentEntry> {
    let Ok(Some(pkg_dir)) = existing_package_dir(vdb_root, cpv) else {
        return Vec::new();
    };
    let path = pkg_dir.join("CONTENTS");
    let Ok(Some(text)) = read_regular_metadata(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| parse_contents_line(line, eprefix))
        .collect()
}

/// Loads Portage's persistent CONFIG_PROTECT memory from
/// `<eroot>/var/lib/portage/config`.
///
/// Portage stores one absolute root-relative path and MD5 digest per line. The
/// executor uses paths without the leading slash, so this function normalizes
/// at the VDB boundary.
pub fn read_config_memory(vdb_root: &Path) -> Result<BTreeMap<String, String>, VardbError> {
    let root = config_memory_root(vdb_root)?;
    let path = root.join("var/lib/portage/config");
    let Some(text) = read_regular_metadata(&path)? else {
        return Ok(BTreeMap::new());
    };
    let mut memory = BTreeMap::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(path) = fields.next() else {
            continue;
        };
        let Some(digest) = fields.next() else {
            continue;
        };
        if path == "IGNORE" {
            continue;
        }
        let path = config_memory_path(path)?;
        let digest = config_memory_digest(digest)?;
        memory.insert(path, digest);
    }
    Ok(memory)
}

/// Atomically persists Portage's CONFIG_PROTECT memory under the install root.
pub fn write_config_memory(
    vdb_root: &Path,
    memory: &BTreeMap<String, String>,
) -> Result<(), VardbError> {
    let root = config_memory_root(vdb_root)?;
    let var = ensure_vdb_directory(&root, "var")?;
    let lib = ensure_vdb_directory(&var, "lib")?;
    let portage = ensure_vdb_directory(&lib, "portage")?;
    let destination = portage.join("config");
    match std::fs::symlink_metadata(&destination) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(VardbError::Io(format!(
                "config memory path is not a regular file: {}",
                destination.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(VardbError::Io(format!(
                "{}: {error}",
                destination.display()
            )));
        }
    }

    let mut rendered = String::new();
    for (path, digest) in memory {
        let path = config_memory_path(path)?;
        let digest = config_memory_digest(digest)?;
        rendered.push('/');
        rendered.push_str(&path);
        rendered.push(' ');
        rendered.push_str(&digest);
        rendered.push('\n');
    }
    let portage = DirectoryGuard::open(&portage)?;
    let temporary = write_temporary_file(portage.path(), ".diverge-config", rendered.as_bytes())?;
    portage.verify()?;
    if let Err(error) = std::fs::rename(&temporary, &destination) {
        let _ = std::fs::remove_file(&temporary);
        return Err(VardbError::Io(format!(
            "{}: {error}",
            destination.display()
        )));
    }
    portage.verify()?;
    Ok(())
}

fn config_memory_root(vdb_root: &Path) -> Result<PathBuf, VardbError> {
    let vdb_root = checked_directory(vdb_root)?;
    let root = installed_root(&vdb_root)
        .ok_or_else(|| VardbError::Io(format!("non-standard VDB root: {}", vdb_root.display())))?;
    let root = checked_directory(&root)?;
    if !vdb_root.starts_with(&root) {
        return Err(VardbError::Io(format!(
            "VDB root is outside install root: {}",
            vdb_root.display()
        )));
    }
    Ok(root)
}

fn config_memory_path(path: &str) -> Result<String, VardbError> {
    let path = path.trim_start_matches('/');
    if path.is_empty()
        || Path::new(path)
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(VardbError::Io(format!(
            "unsafe config memory path: '{path}'"
        )));
    }
    Ok(path.to_string())
}

fn config_memory_digest(digest: &str) -> Result<String, VardbError> {
    if digest.len() != 32 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(VardbError::Io(format!(
            "invalid config memory digest: '{digest}'"
        )));
    }
    Ok(digest.to_ascii_lowercase())
}

fn parse_contents_line(line: &str, eprefix: &str) -> Option<ContentEntry> {
    let contents_path = |path: &str| contents_path(path, eprefix);
    if let Some(path) = line.strip_prefix("dir ") {
        return Some(ContentEntry::Dir {
            path: contents_path(path)?,
        });
    }
    if let Some(path) = line.strip_prefix("fif ") {
        return Some(ContentEntry::Fifo {
            path: contents_path(path)?,
        });
    }
    if let Some(path) = line.strip_prefix("dev ") {
        return Some(ContentEntry::Device {
            path: contents_path(path)?,
        });
    }
    if let Some(value) = line.strip_prefix("obj ") {
        let mut fields = value.rsplitn(3, ' ');
        let mtime = fields.next()?.parse().ok()?;
        let digest = fields.next()?;
        let path = contents_path(fields.next()?)?;
        return Some(ContentEntry::RecordedFile {
            path,
            digest: digest.to_ascii_lowercase(),
            mtime,
        });
    }
    if let Some(value) = line.strip_prefix("sym ") {
        let (entry, mtime) = value.rsplit_once(' ')?;
        let mtime = mtime.parse().ok()?;
        let (path, target) = entry.rsplit_once(" -> ")?;
        if target.is_empty() {
            return None;
        }
        return Some(ContentEntry::RecordedSymlink {
            path: contents_path(path)?,
            target: target.to_string(),
            mtime,
        });
    }
    None
}

fn contents_path(path: &str, eprefix: &str) -> Option<String> {
    let path = (!eprefix.is_empty())
        .then(|| {
            path.strip_prefix(eprefix)
                .filter(|rest| rest.starts_with('/'))
        })
        .flatten()
        .unwrap_or(path);
    path.strip_prefix('/')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
}

/// Removes a package's VDB entry directory (after an unmerge). A missing entry
/// is not an error.
pub fn remove_install(vdb_root: &Path, cpv: &str) -> Result<(), VardbError> {
    let Some(pkg_dir) = existing_package_dir(vdb_root, cpv)? else {
        return Ok(());
    };
    let parent = pkg_dir.parent().ok_or_else(|| {
        VardbError::Io(format!("VDB package has no parent: {}", pkg_dir.display()))
    })?;
    let parent = DirectoryGuard::open(parent)?;
    checked_directory(&pkg_dir)?;
    parent.verify()?;
    match std::fs::remove_dir_all(&pkg_dir) {
        Ok(()) => parent.verify(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => parent.verify(),
        Err(error) => Err(VardbError::Io(format!("{}: {error}", pkg_dir.display()))),
    }
}

/// Removes root-relative paths from one installed package's `CONTENTS` file.
/// A missing package is tolerated. Replacement is atomic and never follows a
/// hostile `CONTENTS` symlink.
pub fn remove_from_contents(
    vdb_root: &Path,
    cpv: &str,
    paths: &std::collections::BTreeSet<String>,
) -> Result<(), VardbError> {
    remove_from_contents_with_prefix(vdb_root, "", cpv, paths)
}

/// [`remove_from_contents`] under a prefix (see [`read_contents_with_prefix`]).
pub fn remove_from_contents_with_prefix(
    vdb_root: &Path,
    eprefix: &str,
    cpv: &str,
    paths: &std::collections::BTreeSet<String>,
) -> Result<(), VardbError> {
    if paths.is_empty() {
        return Ok(());
    }
    let Some(package_dir) = existing_package_dir(vdb_root, cpv)? else {
        return Ok(());
    };
    let mut contents = read_contents_with_prefix(vdb_root, eprefix, cpv);
    contents.retain(|entry| !paths.contains(entry.path()));
    let rendered = render_contents(vdb_root, eprefix, &contents);
    replace_package_file(&package_dir, "CONTENTS", rendered.as_bytes())?;

    let needed_path = package_dir.join("NEEDED.ELF.2");
    if let Some(needed) = read_regular_metadata(&needed_path)? {
        let retained: Vec<&str> = needed
            .lines()
            .filter(|line| {
                crate::dynlibs::NeededElfEntry::parse(line)
                    .map(|entry| {
                        !paths.contains(
                            crate::util::normalize_path(&entry.filename).trim_start_matches('/'),
                        )
                    })
                    .unwrap_or(true)
            })
            .collect();
        if retained.len() != needed.lines().count() {
            let mut rendered = retained.join("\n");
            if !rendered.is_empty() {
                rendered.push('\n');
            }
            replace_package_file(&package_dir, "NEEDED.ELF.2", rendered.as_bytes())?;
        }
    }
    Ok(())
}

/// Applies ordered repository update commands to installed dependency metadata.
/// Package directory moves are handled separately by [`crate::update::move_ent`].
pub fn apply_dependency_updates(
    vdb_root: &Path,
    commands: &[(String, crate::update::UpdateCommand)],
) -> Result<usize, VardbError> {
    const DEPENDENCY_KEYS: &[&str] = &["DEPEND", "RDEPEND", "PDEPEND", "BDEPEND", "IDEPEND"];

    if commands.is_empty() {
        return Ok(0);
    }
    let Some(vdb_root) = checked_directory_if_exists(vdb_root)? else {
        return Ok(0);
    };
    let mut changed = 0usize;
    for category in read_dir_sorted(&vdb_root)? {
        if category.starts_with('.') {
            continue;
        }
        let category_path = checked_directory(&vdb_root.join(category))?;
        for package in read_dir_sorted(&category_path)? {
            if package.starts_with('.') {
                continue;
            }
            let package_path = checked_directory(&category_path.join(package))?;
            let repository = read_regular_metadata(&package_path.join("repository"))?
                .map(|value| value.trim().to_string())
                .unwrap_or_default();
            let updates: Vec<_> = commands
                .iter()
                .filter(|(repo, _)| repo == &repository)
                .map(|(_, command)| command.clone())
                .collect();
            if updates.is_empty() {
                continue;
            }
            let changed_before = changed;
            for key in DEPENDENCY_KEYS {
                let path = package_path.join(key);
                let Some(content) = read_regular_metadata(&path)? else {
                    continue;
                };
                let updated = crate::update::update_dbentries(&updates, &content);
                if updated != content {
                    replace_package_file(&package_path, key, updated.as_bytes())?;
                    changed += 1;
                }
            }
            if changed > changed_before {
                rebuild_metadata_file_after_update(&package_path);
            }
        }
    }
    Ok(changed)
}

fn read_regular_metadata(path: &Path) -> Result<Option<String>, VardbError> {
    let linked = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(VardbError::Io(format!("{}: {error}", path.display()))),
    };
    if !linked.file_type().is_file() {
        return Err(VardbError::Io(format!(
            "VDB metadata path is not a regular file: {}",
            path.display()
        )));
    }
    if linked.len() > MAX_VDB_METADATA_BYTES {
        return Err(VardbError::Io(format!(
            "VDB metadata exceeds {MAX_VDB_METADATA_BYTES} bytes: {}",
            path.display()
        )));
    }
    let mut file = std::fs::File::open(path)
        .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
    let opened = file
        .metadata()
        .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
    if !opened.is_file() || !same_file(&opened, &linked) {
        return Err(VardbError::Io(format!(
            "VDB metadata changed while opening: {}",
            path.display()
        )));
    }
    let mut content = String::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_VDB_METADATA_BYTES + 1)
        .read_to_string(&mut content)
        .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
    if content.len() as u64 > MAX_VDB_METADATA_BYTES {
        return Err(VardbError::Io(format!(
            "VDB metadata exceeds {MAX_VDB_METADATA_BYTES} bytes: {}",
            path.display()
        )));
    }
    let after = std::fs::symlink_metadata(path)
        .map_err(|error| VardbError::Io(format!("{}: {error}", path.display())))?;
    if !after.file_type().is_file() || !same_file(&opened, &after) {
        return Err(VardbError::Io(format!(
            "VDB metadata changed while reading: {}",
            path.display()
        )));
    }
    Ok(Some(content))
}

#[cfg(unix)]
fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file(_left: &std::fs::Metadata, _right: &std::fs::Metadata) -> bool {
    true
}

fn replace_package_file(package_dir: &Path, name: &str, content: &[u8]) -> Result<(), VardbError> {
    let package_dir = DirectoryGuard::open(package_dir)?;
    let destination = package_dir.path().join(name);
    match std::fs::symlink_metadata(&destination) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(VardbError::Io(format!(
                "VDB metadata path is not a regular file: {}",
                destination.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(VardbError::Io(format!(
                "{}: {error}",
                destination.display()
            )));
        }
    }
    let temporary = write_temporary_file(package_dir.path(), &format!(".diverge-{name}"), content)?;
    package_dir.verify()?;
    if let Err(error) = std::fs::rename(&temporary, &destination) {
        let _ = std::fs::remove_file(&temporary);
        return Err(VardbError::Io(format!(
            "{}: {error}",
            destination.display()
        )));
    }
    package_dir.verify()
}

/// Renders a CONTENTS manifest in Portage's format: `dir <path>`,
/// `obj <path> <md5> <mtime>`, and `sym <path> -> <target> <mtime>`.
fn render_contents(vdb_root: &Path, eprefix: &str, contents: &[ContentEntry]) -> String {
    let installed_root = installed_root(vdb_root);
    let mut out = String::new();
    for entry in contents {
        match entry {
            ContentEntry::Dir { path } => out.push_str(&format!("dir {eprefix}/{path}\n")),
            ContentEntry::File { path, .. } => {
                let (digest, mtime) = installed_root
                    .as_ref()
                    .and_then(|root| file_fingerprint(&root.join(path)))
                    .unwrap_or_else(|| ("0".to_string(), 0));
                out.push_str(&format!("obj {eprefix}/{path} {digest} {mtime}\n"));
            }
            ContentEntry::RecordedFile {
                path,
                digest,
                mtime,
            } => out.push_str(&format!("obj {eprefix}/{path} {digest} {mtime}\n")),
            ContentEntry::Symlink { path, target } => {
                let mtime = installed_root
                    .as_ref()
                    .and_then(|root| std::fs::symlink_metadata(root.join(path)).ok())
                    .and_then(|metadata| modified_seconds(&metadata))
                    .unwrap_or(0);
                out.push_str(&format!("sym {eprefix}/{path} -> {target} {mtime}\n"));
            }
            ContentEntry::RecordedSymlink {
                path,
                target,
                mtime,
            } => out.push_str(&format!("sym {eprefix}/{path} -> {target} {mtime}\n")),
            ContentEntry::Fifo { path } => out.push_str(&format!("fif {eprefix}/{path}\n")),
            ContentEntry::Device { path } => out.push_str(&format!("dev {eprefix}/{path}\n")),
        }
    }
    out
}

fn installed_root(vdb_root: &Path) -> Option<PathBuf> {
    if !vdb_root.ends_with("var/db/pkg") {
        return None;
    }
    let mut root = vdb_root.to_path_buf();
    for _ in 0..3 {
        root.pop();
    }
    Some(root)
}

fn file_fingerprint(path: &Path) -> Option<(String, u64)> {
    let digest = crate::manifest::checksum_file(path, "MD5").ok()??;
    let mtime = std::fs::metadata(path)
        .ok()
        .and_then(|metadata| modified_seconds(&metadata))
        .unwrap_or(0);
    Some((digest, mtime))
}

fn modified_seconds(metadata: &std::fs::Metadata) -> Option<u64> {
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}
