//! Binary packages assembled from one installed VDB entry and its live ROOT.
//!
//! This is the quickpkg data-plane only. Resolver selection and emerge option
//! policy remain Session concerns; callers pass the selected CPV, source root,
//! destination package directory, and already-resolved package options.
//!
//! Reference:
//! - `research/portage/bin/quickpkg`
//! - `research/portage/lib/portage/dbapi/vartree.py` (`dblink.quickpkg`)
//! - `research/portage/lib/portage/gpkg.py` (`gpkg._quickpkg`)

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::{self, Cursor};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use crate::binrepo::{BinpkgEmitOptions, emit_gpkg, emit_tbz2};
use crate::executor::config_protect::ConfigProtect;
use crate::executor::merge::ContentEntry;
use crate::gpkg::{Gpkg, GpkgCompression};
use crate::tbz2::{Tbz2, Tbz2Compression};

const CONFIG_PLACEHOLDER: &[u8] =
    b"# empty file because --include-config=n when `quickpkg` was used\n";
const MAX_CONTENTS_ENTRIES: usize = 1_000_000;
const MAX_METADATA_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_METADATA_BYTES: u64 = 256 * 1024 * 1024;

/// The binary package container and compression selected by Portage settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickpkgFormat {
    Gpkg(GpkgCompression),
    Xpak(Tbz2Compression),
}

impl QuickpkgFormat {
    /// Parses `BINPKG_FORMAT`/`BINPKG_COMPRESS` without duplicating writer
    /// compression policy in Session.
    pub fn parse(format: &str, compression: &str) -> Result<Self, QuickpkgError> {
        match format.trim().to_ascii_lowercase().as_str() {
            "gpkg" => GpkgCompression::from_name(compression)
                .map(Self::Gpkg)
                .map_err(|error| QuickpkgError::InvalidFormat(error.to_string())),
            "xpak" | "tbz2" => Tbz2Compression::from_name(compression)
                .map(Self::Xpak)
                .map_err(|error| QuickpkgError::InvalidFormat(error.to_string())),
            other => Err(QuickpkgError::InvalidFormat(other.to_string())),
        }
    }

    fn stores_xattrs(self) -> bool {
        matches!(self, Self::Xpak(_))
    }
}

/// Packaging policy already resolved from make.conf and emerge options.
#[derive(Debug, Clone)]
pub struct QuickpkgOptions {
    pub format: QuickpkgFormat,
    pub include_config: bool,
    pub include_unmodified_config: bool,
    pub config_protect: Vec<String>,
    pub config_protect_mask: Vec<String>,
    pub xattrs: bool,
    pub xattr_exclude: Vec<OsString>,
    pub emit: BinpkgEmitOptions,
}

impl Default for QuickpkgOptions {
    fn default() -> Self {
        Self {
            format: QuickpkgFormat::Gpkg(GpkgCompression::None),
            include_config: false,
            include_unmodified_config: false,
            config_protect: Vec::new(),
            config_protect_mask: Vec::new(),
            xattrs: false,
            xattr_exclude: Vec::new(),
            emit: BinpkgEmitOptions::default(),
        }
    }
}

/// A recoverable inconsistency between VDB `CONTENTS` and the current root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickpkgDiagnostic {
    Missing {
        path: String,
    },
    Modified {
        path: String,
        expected: String,
        actual: String,
    },
}

/// The activated package and warnings Portage would surface to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickpkgResult {
    pub path: PathBuf,
    pub build_id: Option<u64>,
    pub excluded_config: Vec<String>,
    pub diagnostics: Vec<QuickpkgDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickpkgError {
    InvalidFormat(String),
    InvalidCpv(String),
    MissingVdbEntry(String),
    MissingContents(PathBuf),
    InvalidContents(String),
    UnsafePath(String),
    UnsupportedFileType { path: String, kind: String },
    Io(String),
    Package(String),
}

impl fmt::Display for QuickpkgError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat(value) => write!(formatter, "invalid quickpkg format: {value}"),
            Self::InvalidCpv(cpv) => write!(formatter, "invalid quickpkg CPV '{cpv}'"),
            Self::MissingVdbEntry(cpv) => write!(formatter, "installed package not found: {cpv}"),
            Self::MissingContents(path) => {
                write!(
                    formatter,
                    "installed package has no CONTENTS: {}",
                    path.display()
                )
            }
            Self::InvalidContents(message) => write!(formatter, "invalid VDB CONTENTS: {message}"),
            Self::UnsafePath(path) => write!(formatter, "unsafe quickpkg path '{path}'"),
            Self::UnsupportedFileType { path, kind } => {
                write!(formatter, "unsupported {kind} at '{path}'")
            }
            Self::Io(message) => write!(formatter, "quickpkg I/O: {message}"),
            Self::Package(message) => write!(formatter, "quickpkg emission: {message}"),
        }
    }
}

impl std::error::Error for QuickpkgError {}

/// Packages one installed CPV from `source_root` and atomically activates it
/// below `pkgdir`, including a refreshed Portage `Packages` index.
pub fn package(
    source_root: impl AsRef<Path>,
    pkgdir: impl AsRef<Path>,
    cpv: &str,
    options: &QuickpkgOptions,
) -> Result<QuickpkgResult, QuickpkgError> {
    let source_root = directory_no_symlinks(source_root.as_ref(), false)?;
    let pkgdir = prepare_pkgdir(pkgdir.as_ref())?;
    let (category, pf) = cpv_parts(cpv)?;
    let vdb = canonical_under(&source_root, &source_root.join("var/db/pkg"), "VDB root")?;
    let package_dir = checked_vdb_entry(&source_root, &vdb, category, pf, cpv)?;
    let contents = read_contents(&vdb, &package_dir, cpv)?;
    let mut metadata = read_metadata(&package_dir)?;
    metadata.insert("CPV".to_string(), cpv.as_bytes().to_vec());
    metadata.insert("CATEGORY".to_string(), category.as_bytes().to_vec());
    metadata.insert("PF".to_string(), pf.as_bytes().to_vec());

    let protect_values = options
        .config_protect
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mask_values = options
        .config_protect_mask
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let protect = ConfigProtect::new(&protect_values, &mask_values);
    let (image, diagnostics, excluded_config) =
        image_archive(&source_root, &contents, &protect, options)?;

    let emitted = match options.format {
        QuickpkgFormat::Gpkg(compression) => {
            metadata.insert("BINPKG_FORMAT".to_string(), b"gpkg".to_vec());
            let mut emit = options.emit.clone();
            emit.compression = compression;
            emit_gpkg(&pkgdir, Gpkg::new(metadata, image), &emit)
        }
        QuickpkgFormat::Xpak(compression) => {
            metadata.insert("BINPKG_FORMAT".to_string(), b"xpak".to_vec());
            emit_tbz2(
                &pkgdir,
                Tbz2::new(metadata, image),
                compression,
                &options.emit,
            )
        }
    }
    .map_err(|error| QuickpkgError::Package(error.to_string()))?;

    Ok(QuickpkgResult {
        path: emitted.path,
        build_id: emitted.build_id,
        excluded_config,
        diagnostics,
    })
}

fn cpv_parts(cpv: &str) -> Result<(&str, &str), QuickpkgError> {
    let Some((category, pf)) = cpv.split_once('/') else {
        return Err(QuickpkgError::InvalidCpv(cpv.to_string()));
    };
    if !safe_component(category) || !safe_component(pf) {
        return Err(QuickpkgError::InvalidCpv(cpv.to_string()));
    }
    Ok((category, pf))
}

fn safe_component(value: &str) -> bool {
    !value.is_empty() && value != "." && value != ".." && !value.contains('/')
}

fn directory_no_symlinks(path: &Path, create: bool) -> Result<PathBuf, QuickpkgError> {
    if path.as_os_str().is_empty() {
        return Err(QuickpkgError::UnsafePath(path.display().to_string()));
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| QuickpkgError::Io(format!("current directory: {error}")))?
            .join(path)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::RootDir | Component::Normal(_) => current.push(component.as_os_str()),
            Component::CurDir => continue,
            Component::ParentDir | Component::Prefix(_) => {
                return Err(QuickpkgError::UnsafePath(path.display().to_string()));
            }
        }
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(io_error(&current, error)),
                }
                fs::symlink_metadata(&current).map_err(|error| io_error(&current, error))?
            }
            Err(error) => return Err(io_error(&current, error)),
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(QuickpkgError::UnsafePath(current.display().to_string()));
        }
    }
    let canonical = fs::canonicalize(&current).map_err(|error| io_error(&current, error))?;
    if canonical != current {
        return Err(QuickpkgError::UnsafePath(path.display().to_string()));
    }
    Ok(current)
}

fn canonical_under(root: &Path, path: &Path, label: &str) -> Result<PathBuf, QuickpkgError> {
    let canonical = fs::canonicalize(path).map_err(|error| io_error(path, error))?;
    if !canonical.starts_with(root) || !canonical.is_dir() {
        return Err(QuickpkgError::UnsafePath(format!(
            "{label}: {}",
            path.display()
        )));
    }
    Ok(canonical)
}

fn prepare_pkgdir(path: &Path) -> Result<PathBuf, QuickpkgError> {
    let path = directory_no_symlinks(path, true)?;
    if path == Path::new("/") {
        return Err(QuickpkgError::UnsafePath(path.display().to_string()));
    }
    Ok(path)
}

fn checked_vdb_entry(
    root: &Path,
    vdb: &Path,
    category: &str,
    pf: &str,
    cpv: &str,
) -> Result<PathBuf, QuickpkgError> {
    let category_path = vdb.join(category);
    let category_metadata = match fs::symlink_metadata(&category_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(QuickpkgError::MissingVdbEntry(cpv.to_string()));
        }
        Err(error) => return Err(io_error(&category_path, error)),
    };
    if category_metadata.file_type().is_symlink() || !category_metadata.is_dir() {
        return Err(QuickpkgError::UnsafePath(
            category_path.display().to_string(),
        ));
    }
    let package_path = category_path.join(pf);
    let package_metadata = match fs::symlink_metadata(&package_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(QuickpkgError::MissingVdbEntry(cpv.to_string()));
        }
        Err(error) => return Err(io_error(&package_path, error)),
    };
    if package_metadata.file_type().is_symlink() || !package_metadata.is_dir() {
        return Err(QuickpkgError::UnsafePath(
            package_path.display().to_string(),
        ));
    }
    let package_path =
        fs::canonicalize(&package_path).map_err(|error| io_error(&package_path, error))?;
    if !package_path.starts_with(root) {
        return Err(QuickpkgError::UnsafePath(
            package_path.display().to_string(),
        ));
    }
    Ok(package_path)
}

fn read_contents(
    vdb: &Path,
    package_dir: &Path,
    cpv: &str,
) -> Result<Vec<ContentEntry>, QuickpkgError> {
    let path = package_dir.join("CONTENTS");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(QuickpkgError::MissingContents(path));
        }
        Err(error) => return Err(io_error(&path, error)),
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_METADATA_FILE_BYTES
    {
        return Err(QuickpkgError::UnsafePath(path.display().to_string()));
    }
    let text = fs::read_to_string(&path).map_err(|error| io_error(&path, error))?;
    let mut entries = crate::vardb::read_contents(vdb, cpv);
    let rows = text.lines().filter(|line| !line.trim().is_empty()).count();
    if entries.len() != rows {
        return Err(QuickpkgError::InvalidContents(format!(
            "{} contains {} rows but only {} parsed",
            path.display(),
            rows,
            entries.len()
        )));
    }
    if entries.len() > MAX_CONTENTS_ENTRIES {
        return Err(QuickpkgError::InvalidContents(format!(
            "{} has more than {MAX_CONTENTS_ENTRIES} entries",
            path.display()
        )));
    }
    entries.sort_by(|left, right| left.path().cmp(right.path()));
    let mut seen = BTreeSet::new();
    for entry in &entries {
        validate_contents_entry(entry)?;
        if !seen.insert(entry.path()) {
            return Err(QuickpkgError::InvalidContents(format!(
                "duplicate /{}",
                entry.path()
            )));
        }
    }
    Ok(entries)
}

fn validate_contents_entry(entry: &ContentEntry) -> Result<(), QuickpkgError> {
    let path = Path::new(entry.path());
    if path.is_absolute()
        || path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(QuickpkgError::UnsafePath(entry.path().to_string()));
    }
    if let ContentEntry::RecordedFile { digest, .. } = entry
        && (digest.len() != 32 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(QuickpkgError::InvalidContents(format!(
            "invalid MD5 for /{}",
            entry.path()
        )));
    }
    Ok(())
}

fn read_metadata(package_dir: &Path) -> Result<BTreeMap<String, Vec<u8>>, QuickpkgError> {
    let mut metadata = BTreeMap::new();
    let mut total = 0u64;
    collect_metadata(package_dir, &mut metadata, &mut total)?;
    Ok(metadata)
}

fn collect_metadata(
    directory: &Path,
    metadata: &mut BTreeMap<String, Vec<u8>>,
    total: &mut u64,
) -> Result<(), QuickpkgError> {
    let mut entries = fs::read_dir(directory)
        .map_err(|error| io_error(directory, error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| io_error(directory, error))?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let file_metadata = fs::symlink_metadata(&path).map_err(|error| io_error(&path, error))?;
        if file_metadata.file_type().is_symlink() {
            return Err(QuickpkgError::UnsafePath(path.display().to_string()));
        }
        if file_metadata.is_dir() {
            collect_metadata(&path, metadata, total)?;
            continue;
        }
        if !file_metadata.is_file() || file_metadata.len() > MAX_METADATA_FILE_BYTES {
            return Err(QuickpkgError::UnsafePath(path.display().to_string()));
        }
        *total = total
            .checked_add(file_metadata.len())
            .ok_or_else(|| QuickpkgError::UnsafePath(path.display().to_string()))?;
        if *total > MAX_METADATA_BYTES {
            return Err(QuickpkgError::UnsafePath(format!(
                "VDB metadata exceeds {MAX_METADATA_BYTES} bytes"
            )));
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|name| QuickpkgError::UnsafePath(name.to_string_lossy().into_owned()))?;
        if !safe_component(&name) || metadata.contains_key(&name) {
            return Err(QuickpkgError::UnsafePath(path.display().to_string()));
        }
        metadata.insert(
            name,
            fs::read(&path).map_err(|error| io_error(&path, error))?,
        );
    }
    Ok(())
}

fn image_archive(
    root: &Path,
    contents: &[ContentEntry],
    protect: &ConfigProtect,
    options: &QuickpkgOptions,
) -> Result<(Vec<u8>, Vec<QuickpkgDiagnostic>, Vec<String>), QuickpkgError> {
    let mut bytes = Vec::new();
    let mut diagnostics = Vec::new();
    let mut excluded_config = Vec::new();
    let mut hardlinks = HashMap::new();
    {
        let mut builder = tar::Builder::new(&mut bytes);
        builder.follow_symlinks(false);
        if matches!(options.format, QuickpkgFormat::Gpkg(_)) {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o755);
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
            header.set_entry_type(tar::EntryType::Directory);
            builder
                .append_data(&mut header, "image", io::empty())
                .map_err(|error| archive_error("image", error))?;
        }

        for entry in contents {
            let logical_path = format!("/{}", entry.path());
            let Some(mut live_path) = resolve_live_path(root, Path::new(entry.path()))? else {
                diagnostics.push(QuickpkgDiagnostic::Missing { path: logical_path });
                continue;
            };
            let mut current =
                fs::symlink_metadata(&live_path).map_err(|error| io_error(&live_path, error))?;
            if matches!(entry, ContentEntry::Dir { .. }) && current.file_type().is_symlink() {
                let target =
                    fs::canonicalize(&live_path).map_err(|error| io_error(&live_path, error))?;
                if !target.starts_with(root) || !target.is_dir() {
                    return Err(QuickpkgError::UnsafePath(live_path.display().to_string()));
                }
                live_path = target;
                current = fs::metadata(&live_path).map_err(|error| io_error(&live_path, error))?;
            }

            let actual_digest = if current.is_file()
                && (matches!(entry, ContentEntry::RecordedFile { .. })
                    || (protect.is_protected(&logical_path) && options.include_unmodified_config))
            {
                crate::manifest::checksum_file(&live_path, "MD5")
                    .map_err(|error| io_error(&live_path, error))?
            } else {
                None
            };
            diagnose_entry(
                entry,
                &live_path,
                &current,
                actual_digest.as_deref(),
                &mut diagnostics,
            )?;

            let protected = protect.is_protected(&logical_path);
            let recorded_digest = match entry {
                ContentEntry::RecordedFile { digest, .. } => Some(digest.as_str()),
                _ => None,
            };
            let placeholder = current.is_file()
                && protected
                && !options.include_config
                && !(options.include_unmodified_config
                    && recorded_digest == actual_digest.as_deref());
            if placeholder {
                excluded_config.push(logical_path.clone());
            }

            let archive_path = match options.format {
                QuickpkgFormat::Gpkg(_) => Path::new("image").join(entry.path()),
                QuickpkgFormat::Xpak(_) => PathBuf::from(entry.path()),
            };
            append_live_entry(
                &mut builder,
                &live_path,
                &archive_path,
                &current,
                placeholder,
                options,
                &mut hardlinks,
            )?;
        }
        builder
            .finish()
            .map_err(|error| archive_error("image", error))?;
    }
    let padding = (10 * 1024 - bytes.len() % (10 * 1024)) % (10 * 1024);
    bytes.resize(bytes.len() + padding, 0);
    Ok((bytes, diagnostics, excluded_config))
}

fn resolve_live_path(root: &Path, relative: &Path) -> Result<Option<PathBuf>, QuickpkgError> {
    let logical = root.join(relative);
    let parent = logical
        .parent()
        .expect("validated CONTENTS path has a parent");
    let parent = match fs::canonicalize(parent) {
        Ok(parent) => parent,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(parent, error)),
    };
    if !parent.starts_with(root) {
        return Err(QuickpkgError::UnsafePath(logical.display().to_string()));
    }
    let path = parent.join(
        logical
            .file_name()
            .expect("validated CONTENTS path has a name"),
    );
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(&path, error)),
    }
}

fn diagnose_entry(
    entry: &ContentEntry,
    live_path: &Path,
    current: &Metadata,
    actual_digest: Option<&str>,
    diagnostics: &mut Vec<QuickpkgDiagnostic>,
) -> Result<(), QuickpkgError> {
    let path = format!("/{}", entry.path());
    let expected_kind = expected_kind(entry);
    let actual_kind = file_kind(current);
    let kind_matches = match entry {
        ContentEntry::File { .. } | ContentEntry::RecordedFile { .. } => current.is_file(),
        ContentEntry::Dir { .. } => current.is_dir(),
        ContentEntry::Symlink { .. } | ContentEntry::RecordedSymlink { .. } => {
            current.file_type().is_symlink()
        }
        ContentEntry::Fifo { .. } => current.file_type().is_fifo(),
        ContentEntry::Device { .. } => {
            current.file_type().is_char_device() || current.file_type().is_block_device()
        }
    };
    if !kind_matches {
        diagnostics.push(QuickpkgDiagnostic::Modified {
            path,
            expected: expected_kind.to_string(),
            actual: actual_kind.to_string(),
        });
        return Ok(());
    }
    match entry {
        ContentEntry::RecordedFile { digest, .. }
            if actual_digest.is_some_and(|actual| !actual.eq_ignore_ascii_case(digest)) =>
        {
            diagnostics.push(QuickpkgDiagnostic::Modified {
                path,
                expected: digest.clone(),
                actual: actual_digest.unwrap().to_string(),
            });
        }
        ContentEntry::Symlink { target, .. } | ContentEntry::RecordedSymlink { target, .. } => {
            let actual = fs::read_link(live_path).map_err(|error| io_error(live_path, error))?;
            if actual != Path::new(target) {
                diagnostics.push(QuickpkgDiagnostic::Modified {
                    path,
                    expected: target.clone(),
                    actual: actual.to_string_lossy().into_owned(),
                });
            }
        }
        _ => {}
    }
    Ok(())
}

fn expected_kind(entry: &ContentEntry) -> &'static str {
    match entry {
        ContentEntry::File { .. } | ContentEntry::RecordedFile { .. } => "regular file",
        ContentEntry::Dir { .. } => "directory",
        ContentEntry::Symlink { .. } | ContentEntry::RecordedSymlink { .. } => "symlink",
        ContentEntry::Fifo { .. } => "FIFO",
        ContentEntry::Device { .. } => "device",
    }
}

fn file_kind(metadata: &Metadata) -> &'static str {
    let kind = metadata.file_type();
    if kind.is_file() {
        "regular file"
    } else if kind.is_dir() {
        "directory"
    } else if kind.is_symlink() {
        "symlink"
    } else if kind.is_fifo() {
        "FIFO"
    } else if kind.is_char_device() {
        "character device"
    } else if kind.is_block_device() {
        "block device"
    } else if kind.is_socket() {
        "socket"
    } else {
        "unknown file type"
    }
}

fn append_live_entry(
    builder: &mut tar::Builder<&mut Vec<u8>>,
    source: &Path,
    archive_path: &Path,
    metadata: &Metadata,
    placeholder: bool,
    options: &QuickpkgOptions,
    hardlinks: &mut HashMap<(u64, u64), PathBuf>,
) -> Result<(), QuickpkgError> {
    let kind = metadata.file_type();
    if kind.is_file() {
        append_xattrs(builder, source, options)?;
        let identity = (metadata.dev(), metadata.ino());
        if !placeholder
            && metadata.nlink() > 1
            && let Some(target) = hardlinks.get(&identity)
        {
            let mut header = tar::Header::new_gnu();
            header.set_metadata(metadata);
            header.set_size(0);
            header.set_entry_type(tar::EntryType::Link);
            return builder
                .append_link(&mut header, archive_path, target)
                .map_err(|error| archive_error(archive_path, error));
        }

        let mut header = tar::Header::new_gnu();
        header.set_metadata(metadata);
        header.set_entry_type(tar::EntryType::Regular);
        if placeholder {
            header.set_size(CONFIG_PLACEHOLDER.len() as u64);
            builder
                .append_data(&mut header, archive_path, Cursor::new(CONFIG_PLACEHOLDER))
                .map_err(|error| archive_error(archive_path, error))?;
        } else {
            let file = File::open(source).map_err(|error| io_error(source, error))?;
            let current = file.metadata().map_err(|error| io_error(source, error))?;
            if !current.is_file() {
                return Err(QuickpkgError::UnsafePath(source.display().to_string()));
            }
            header.set_metadata(&current);
            header.set_size(current.len());
            header.set_entry_type(tar::EntryType::Regular);
            builder
                .append_data(&mut header, archive_path, file)
                .map_err(|error| archive_error(archive_path, error))?;
            if current.nlink() > 1 {
                hardlinks.insert((current.dev(), current.ino()), archive_path.to_path_buf());
            }
        }
        return Ok(());
    }
    if kind.is_dir() || kind.is_symlink() {
        return builder
            .append_path_with_name(source, archive_path)
            .map_err(|error| archive_error(archive_path, error));
    }
    if kind.is_fifo() || kind.is_char_device() || kind.is_block_device() {
        let mut header = tar::Header::new_gnu();
        header.set_metadata(metadata);
        header.set_size(0);
        header.set_entry_type(if kind.is_fifo() {
            tar::EntryType::Fifo
        } else if kind.is_char_device() {
            tar::EntryType::Char
        } else {
            tar::EntryType::Block
        });
        let device = metadata.rdev();
        let major = ((device >> 32) & 0xffff_f000) | ((device >> 8) & 0x0000_0fff);
        let minor = ((device >> 12) & 0xffff_ff00) | (device & 0x0000_00ff);
        header
            .set_device_major(major as u32)
            .and_then(|()| header.set_device_minor(minor as u32))
            .map_err(|error| archive_error(archive_path, error))?;
        return builder
            .append_data(&mut header, archive_path, io::empty())
            .map_err(|error| archive_error(archive_path, error));
    }
    Err(QuickpkgError::UnsupportedFileType {
        path: source.display().to_string(),
        kind: file_kind(metadata).to_string(),
    })
}

fn append_xattrs(
    builder: &mut tar::Builder<&mut Vec<u8>>,
    source: &Path,
    options: &QuickpkgOptions,
) -> Result<(), QuickpkgError> {
    if !options.xattrs || !options.format.stores_xattrs() {
        return Ok(());
    }
    let mut attributes = Vec::new();
    for name in crate::xattr::list(source, crate::xattr::SymlinkMode::Follow)
        .map_err(|error| io_error(source, error))?
    {
        let mut excluded = false;
        for pattern in &options.xattr_exclude {
            if crate::xattr::matches_pattern(&name, pattern)
                .map_err(|error| io_error(source, error))?
            {
                excluded = true;
                break;
            }
        }
        if excluded {
            continue;
        }
        let name = name
            .into_string()
            .map_err(|name| QuickpkgError::UnsafePath(name.to_string_lossy().into_owned()))?;
        if name.contains(['\n', '\r', '=']) {
            return Err(QuickpkgError::UnsafePath(name));
        }
        let value = crate::xattr::get(source, &name, crate::xattr::SymlinkMode::Follow)
            .map_err(|error| io_error(source, error))?;
        attributes.push((format!("SCHILY.xattr.{name}"), value));
    }
    builder
        .append_pax_extensions(
            attributes
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_slice())),
        )
        .map_err(|error| archive_error(source, error))
}

fn archive_error(path: impl AsRef<Path>, error: io::Error) -> QuickpkgError {
    QuickpkgError::Io(format!("{}: {error}", path.as_ref().display()))
}

fn io_error(path: &Path, error: io::Error) -> QuickpkgError {
    QuickpkgError::Io(format!("{}: {error}", path.display()))
}
