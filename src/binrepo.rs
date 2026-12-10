//! Portage binary repository configuration, Packages indexes, and acquisition.
//!
//! Reference:
//! - `research/portage/lib/portage/getbinpkg.py` (`PackageIndex`)
//! - `research/portage/lib/portage/binrepo/config.py`
//! - `research/portage/lib/portage/dbapi/bintree.py`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::{Read, Seek, SeekFrom, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::AsyncReadExt as _;

use crate::gpkg::{Gpkg, GpkgCompression, GpkgSignaturePolicy, GpkgSigningConfig};
use crate::tbz2::{Tbz2, Tbz2Compression};

const MAX_COMPRESSED_INDEX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_XPAK_METADATA_BYTES: u64 = 256 * 1024 * 1024;
const MAX_HTTP_VALIDATOR_CACHE_BYTES: u64 = 64 * 1024;
const MAX_HTTP_VALIDATOR_BYTES: usize = 8 * 1024;
const DEFAULT_GPG_VERIFY_COMMAND: &str = "/usr/bin/gpg --verify --batch --no-tty --no-auto-check-trustdb --status-fd 2 [PORTAGE_CONFIG] [SIGNATURE]";

/// A parsed Portage `Packages` index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagesIndex {
    pub header: BTreeMap<String, String>,
    pub packages: Vec<PackageEntry>,
}

/// One package stanza from a [`PackagesIndex`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEntry {
    fields: BTreeMap<String, String>,
}

/// One configured binary repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinRepo {
    pub name: String,
    pub sync_uri: String,
    pub priority: Option<i32>,
    pub location: Option<PathBuf>,
    pub frozen: bool,
    pub verify_signature: bool,
    pub gpg_verify_command: String,
    pub gpg_home: PathBuf,
    pub index_cache: PathBuf,
    pub fetch_command: Option<Vec<String>>,
    /// Whether binrepos.conf sets this repository's own fetchcommand
    /// (`repo.fetchcommand`). Without one, `_populate_remote_repo` reads an
    /// http(s) index with `_urlopen` and `if_modified_since` (bintree.py:
    /// 1542-1560), and FETCHCOMMAND only fetches the packages.
    pub index_fetch_command: bool,
    pub resume_command: Option<Vec<String>>,
}

/// Controls whether a cached remote `Packages` index may be reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexRefresh {
    IfExpired,
    Always,
    Never,
}

/// Typed cache fields added to a downloaded `Packages` index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexCacheMetadata {
    pub timestamp: u64,
    pub downloaded_at: Option<u64>,
    pub ttl: Option<u64>,
}

/// Whether a binary candidate is being considered for a user argument or a
/// dependency pulled in by that argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryPackageRole {
    Argument,
    Dependency,
}

/// Resolver-supplied visibility of the corresponding source ebuild.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EbuildAvailability {
    Visible,
    Unavailable,
}

/// Repository-layer inputs that do not require the repository to know about
/// resolver internals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinarySelectionInput<'a> {
    pub cpv: &'a str,
    pub role: BinaryPackageRole,
    pub ebuild: EbuildAvailability,
    pub build_id: Option<NonZeroU64>,
}

impl<'a> BinarySelectionInput<'a> {
    pub fn new(cpv: &'a str, role: BinaryPackageRole, ebuild: EbuildAvailability) -> Self {
        Self {
            cpv,
            role,
            ebuild,
            build_id: None,
        }
    }

    pub fn with_build_id(mut self, build_id: NonZeroU64) -> Self {
        self.build_id = Some(build_id);
        self
    }
}

/// Binary-candidate policy supplied by Session/Resolver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryRepositoryPolicy {
    pub nobindeps: bool,
    pub require_visible_ebuild: bool,
    pub signature: GpkgSignaturePolicy,
}

impl Default for BinaryRepositoryPolicy {
    fn default() -> Self {
        Self {
            nobindeps: false,
            require_visible_ebuild: true,
            signature: GpkgSignaturePolicy::VerifyIfPresent,
        }
    }
}

impl BinaryRepositoryPolicy {
    pub fn allows(self, input: BinarySelectionInput<'_>) -> bool {
        !(self.nobindeps && input.role == BinaryPackageRole::Dependency)
            && !(self.require_visible_ebuild && input.ebuild == EbuildAvailability::Unavailable)
    }
}

/// Options for emitting a binary package and regenerating its Portage index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinpkgEmitOptions {
    pub compression: GpkgCompression,
    pub multi_instance: bool,
    pub compress_index: bool,
    pub signing: Option<GpkgSigningConfig>,
    /// What the emit sets in the Packages header; an empty value removes
    /// the key (bintree._update_pkgindex_header's `header.pop`).
    pub index_header: BTreeMap<String, String>,
    /// Header values a Packages file without them starts from
    /// (`_pkgindex_default_header_data`).
    pub index_defaults: BTreeMap<String, String>,
}

impl Default for BinpkgEmitOptions {
    fn default() -> Self {
        Self {
            compression: GpkgCompression::None,
            multi_instance: false,
            compress_index: false,
            signing: None,
            index_header: BTreeMap::new(),
            index_defaults: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmittedBinpkg {
    pub path: PathBuf,
    pub build_id: Option<u64>,
}

/// Error raised while reading or using a binary repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinRepoError {
    MissingField(&'static str),
    InvalidField { field: &'static str, value: String },
    Config(String),
    Io(String),
    NotFound(String),
    UnsupportedUri(String),
    DownloadFailed(String),
    DownloadTooLarge { limit: u64 },
    UnsafePath(String),
    SizeMismatch { expected: u64, actual: u64 },
    ChecksumMismatch(&'static str),
    NoUsableChecksum,
    Package(String),
}

/// One inconsistency found by [`check_packages_index`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinhostIssue {
    MissingIndex(PathBuf),
    InvalidIndex { path: PathBuf, reason: String },
    MissingPackage(String),
    StalePackage(String),
    ChangedPackage(String),
    MissingCompressedIndex(PathBuf),
    StaleCompressedIndex,
    UnexpectedCompressedIndex(PathBuf),
    InvalidCompressedIndex(String),
}

/// Read-only result of checking a local Portage binary-package repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinhostMaintenanceReport {
    issues: Vec<BinhostIssue>,
}

impl BinhostMaintenanceReport {
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }

    pub fn issues(&self) -> &[BinhostIssue] {
        &self.issues
    }
}

impl fmt::Display for BinRepoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField(field) => write!(f, "binary package is missing {field}"),
            Self::InvalidField { field, value } => {
                write!(f, "invalid binary package {field} value '{value}'")
            }
            Self::Config(message) => write!(f, "binary repository config: {message}"),
            Self::Io(message) => write!(f, "binary repository I/O: {message}"),
            Self::NotFound(path) => write!(f, "binary repository file not found: {path}"),
            Self::UnsupportedUri(uri) => write!(f, "unsupported binary repository URI '{uri}'"),
            Self::DownloadFailed(message) => write!(f, "binary package download failed: {message}"),
            Self::DownloadTooLarge { limit } => {
                write!(f, "binary package download exceeded {limit} bytes")
            }
            Self::UnsafePath(path) => write!(f, "unsafe binary repository path '{path}'"),
            Self::SizeMismatch { expected, actual } => {
                write!(
                    f,
                    "binary package size mismatch: expected {expected}, got {actual}"
                )
            }
            Self::ChecksumMismatch(algorithm) => {
                write!(f, "binary package {algorithm} checksum mismatch")
            }
            Self::NoUsableChecksum => f.write_str("binary package has no usable checksum"),
            Self::Package(message) => write!(f, "binary package emission failed: {message}"),
        }
    }
}

impl std::error::Error for BinRepoError {}

/// Finds `cpv` in the configured repositories and downloads a verified package
/// to its indexed relative path below `pkgdir`.
pub fn acquire_package(
    repos: &[BinRepo],
    cpv: &str,
    pkgdir: &Path,
) -> Result<Option<PathBuf>, BinRepoError> {
    acquire_package_with_refresh(repos, cpv, pkgdir, IndexRefresh::IfExpired)
}

pub fn acquire_package_with_refresh(
    repos: &[BinRepo],
    cpv: &str,
    pkgdir: &Path,
    refresh: IndexRefresh,
) -> Result<Option<PathBuf>, BinRepoError> {
    acquire_selected_package_with_refresh(
        repos,
        BinarySelectionInput::new(
            cpv,
            BinaryPackageRole::Argument,
            EbuildAvailability::Visible,
        ),
        BinaryRepositoryPolicy::default(),
        pkgdir,
        refresh,
    )
}

/// Selects and acquires one binary instance using resolver-supplied role,
/// ebuild visibility, BUILD_ID, and repository policy.
pub fn acquire_selected_package_with_refresh(
    repos: &[BinRepo],
    input: BinarySelectionInput<'_>,
    policy: BinaryRepositoryPolicy,
    pkgdir: &Path,
    refresh: IndexRefresh,
) -> Result<Option<PathBuf>, BinRepoError> {
    let mut repos = repos.iter().collect::<Vec<_>>();
    repos.sort_by(|left, right| {
        left.priority
            .unwrap_or(0)
            .cmp(&right.priority.unwrap_or(0))
            .then_with(|| left.name.cmp(&right.name))
    });
    let mut first_error = None;
    for repo in repos.into_iter().rev() {
        let index = match load_index(repo, refresh) {
            Ok(index) => index,
            Err(BinRepoError::NotFound(_)) => continue,
            Err(err) => {
                first_error.get_or_insert(err);
                continue;
            }
        };
        let effective_signature = match policy.signature {
            GpkgSignaturePolicy::Ignore => GpkgSignaturePolicy::Ignore,
            GpkgSignaturePolicy::Require => GpkgSignaturePolicy::Require,
            GpkgSignaturePolicy::VerifyIfPresent if repo.verify_signature => {
                GpkgSignaturePolicy::Require
            }
            GpkgSignaturePolicy::VerifyIfPresent => GpkgSignaturePolicy::VerifyIfPresent,
        };
        let selection_policy = BinaryRepositoryPolicy {
            signature: effective_signature,
            ..policy
        };
        let Some(package) = index.select(input, selection_policy) else {
            continue;
        };
        let base_uri =
            match resolve_base_uri(&repo.sync_uri, index.header.get("URI").map(String::as_str)) {
                Ok(uri) => uri,
                Err(err) => {
                    first_error.get_or_insert(err);
                    continue;
                }
            };
        let mut effective_repo = (*repo).clone();
        effective_repo.verify_signature = effective_signature == GpkgSignaturePolicy::Require;
        // bintree.getname: a repository with a local location other than
        // PKGDIR (get_local_repo_location, bintree.py:2742-2755) keeps the
        // fetched package there, and Binpkg._verifier_exit only renames it
        // into place (Binpkg.py:238-240); else it goes into PKGDIR.
        let destination_dir = repo
            .location
            .as_deref()
            .filter(|location| {
                crate::util::normalize_path(&location.to_string_lossy())
                    != crate::util::normalize_path(&pkgdir.to_string_lossy())
            })
            .unwrap_or(pkgdir);
        match acquire_entry(&effective_repo, &base_uri, package, destination_dir) {
            Ok(path) => return Ok(Some(path)),
            Err(err) => {
                first_error.get_or_insert(err);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

/// One repository's `Packages` index, fetched or cached per `refresh`.
pub fn load_repository_index(
    repo: &BinRepo,
    refresh: IndexRefresh,
) -> Result<PackagesIndex, BinRepoError> {
    load_index(repo, refresh)
}

/// Loads all indexed package instances from configured repositories. Selection
/// remains a separate operation so resolver code can retain duplicate CPVs and
/// BUILD_IDs.
pub fn indexed_package_candidates(
    repos: &[BinRepo],
    refresh: IndexRefresh,
) -> Result<Vec<PackageEntry>, BinRepoError> {
    let mut candidates = Vec::new();
    let mut first_error = None;
    for repo in repos {
        match load_index(repo, refresh) {
            Ok(index) => candidates.extend(index.packages),
            Err(BinRepoError::NotFound(_)) => {}
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    if candidates.is_empty()
        && let Some(error) = first_error
    {
        return Err(error);
    }
    Ok(candidates)
}

/// Loads `binrepos.conf` and appends implicit repositories from
/// `PORTAGE_BINHOST`, matching Portage's priority and de-duplication rules.
pub fn load_binrepos(
    config_root: &Path,
    eroot: &Path,
    variables: &HashMap<String, String>,
) -> Result<Vec<BinRepo>, BinRepoError> {
    let mut defaults = BTreeMap::from([
        ("frozen".to_string(), "false".to_string()),
        (
            "PORTAGE_CONFIGROOT".to_string(),
            config_root.display().to_string(),
        ),
        ("ROOT".to_string(), eroot.display().to_string()),
        ("EROOT".to_string(), eroot.display().to_string()),
        ("EPREFIX".to_string(), eroot.display().to_string()),
    ]);
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    // bintree.populate reads the global binrepos.conf (an installed
    // Portage's global_config_path, whose [DEFAULT] sets verify-signature
    // = true), then the user's (bintree.py:933-950).
    let global = config_root.join("usr/share/portage/config/binrepos.conf");
    let global = global.is_file().then_some(global);
    for path in global.into_iter().chain(config_files(
        &config_root.join("etc/portage/binrepos.conf"),
    )?) {
        let content = std::fs::read_to_string(&path)
            .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
        parse_ini(&content, &path, &mut defaults, &mut sections)?;
    }

    let mut repos = Vec::new();
    let mut uris = HashSet::new();
    let gpg_verify_command = variables
        .get("BINPKG_GPG_VERIFY_BASE_COMMAND")
        .cloned()
        .unwrap_or_else(|| DEFAULT_GPG_VERIFY_COMMAND.to_string());
    let gpg_home = variables
        .get("BINPKG_GPG_VERIFY_GPG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_root.join("etc/portage/gnupg"));
    for (name, values) in sections {
        let value = |key: &str| {
            values
                .get(key)
                .or_else(|| defaults.get(key))
                .map(|value| interpolate(value, &defaults, variables))
        };
        let Some(sync_uri) = value("sync-uri") else {
            continue;
        };
        let sync_uri = normalize_uri(&sync_uri);
        uris.insert(sync_uri.clone());
        let index_cache = index_cache_path(eroot, &sync_uri);
        let repo_fetch_command = value("fetch-command").or_else(|| value("fetchcommand"));
        let index_fetch_command = repo_fetch_command.is_some();
        let fetch_command = repo_fetch_command
            .or_else(|| configured_fetch_command(&sync_uri, variables))
            .map(|command| parse_fetch_command(&command))
            .transpose()?;
        let resume_command = value("resume-command")
            .or_else(|| value("resumecommand"))
            .or_else(|| configured_resume_command(&sync_uri, variables))
            .map(|command| parse_resume_command(&command))
            .transpose()?;
        repos.push(BinRepo {
            name,
            sync_uri,
            priority: value("priority").and_then(|value| value.parse().ok()),
            location: value("location").map(PathBuf::from),
            frozen: value("frozen").is_some_and(|value| parse_bool(&value)),
            verify_signature: value("verify-signature").is_some_and(|value| parse_bool(&value)),
            gpg_verify_command: gpg_verify_command.clone(),
            gpg_home: gpg_home.clone(),
            index_cache,
            fetch_command,
            index_fetch_command,
            resume_command,
        });
    }

    // BinRepoConfigLoader (binrepo/config.py:161-168): without
    // PORTAGE_BINHOST, a binrepos.conf repository with no location keeps
    // its packages in ${EPREFIX}/var/cache/binhost/<name>.
    if variables
        .get("PORTAGE_BINHOST")
        .is_none_or(|value| value.is_empty())
    {
        let eprefix = &defaults["EPREFIX"];
        for repo in &mut repos {
            if repo.location.is_none() {
                repo.location = Some(PathBuf::from(format!(
                    "{eprefix}/var/cache/binhost/{}",
                    repo.name
                )));
            }
        }
    }

    let mut priority = 0;
    for uri in variables
        .get("PORTAGE_BINHOST")
        .into_iter()
        .flat_map(|value| value.split_whitespace())
        .rev()
    {
        let uri = normalize_uri(uri);
        if uris.insert(uri.clone()) {
            priority += 1;
            let index_cache = index_cache_path(eroot, &uri);
            let fetch_command = configured_fetch_command(&uri, variables)
                .map(|command| parse_fetch_command(&command))
                .transpose()?;
            let resume_command = configured_resume_command(&uri, variables)
                .map(|command| parse_resume_command(&command))
                .transpose()?;
            repos.push(BinRepo {
                name: crate::manifest::checksum_str(uri.as_bytes(), "MD5").unwrap(),
                sync_uri: uri,
                priority: Some(priority),
                location: None,
                frozen: false,
                verify_signature: false,
                gpg_verify_command: gpg_verify_command.clone(),
                gpg_home: gpg_home.clone(),
                index_cache,
                fetch_command,
                index_fetch_command: false,
                resume_command,
            });
        }
    }

    repos.sort_by(|left, right| {
        left.priority
            .unwrap_or(0)
            .cmp(&right.priority.unwrap_or(0))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(repos)
}

impl PackagesIndex {
    /// Parses Portage's blank-line-delimited `Packages` format.
    pub fn parse(input: &str) -> Result<Self, BinRepoError> {
        let mut stanzas = parse_stanzas(input).into_iter();
        let header = stanzas.next().unwrap_or_default();
        let packages = stanzas
            .filter(|stanza| stanza.contains_key("CPV"))
            .map(|mut fields| {
                for key in ["CHOST", "repository"] {
                    if let Some(value) = header.get(key) {
                        fields
                            .entry(key.to_string())
                            .or_insert_with(|| value.clone());
                    }
                }
                PackageEntry { fields }
            })
            .collect();
        Ok(Self { header, packages })
    }

    pub fn package(&self, cpv: &str) -> Option<&PackageEntry> {
        self.package_for(cpv, false)
    }

    pub fn select(
        &self,
        input: BinarySelectionInput<'_>,
        policy: BinaryRepositoryPolicy,
    ) -> Option<&PackageEntry> {
        if !policy.allows(input) {
            return None;
        }
        self.packages
            .iter()
            .filter(|package| package.get("CPV") == Some(input.cpv))
            .filter(|package| {
                input.build_id.is_none_or(|wanted| {
                    package_build_id(package).is_some_and(|actual| actual == wanted)
                })
            })
            .filter(|package| {
                policy.signature != GpkgSignaturePolicy::Require || !package_is_xpak(package)
            })
            .max_by(compare_package_instances)
    }

    pub fn cache_metadata(&self) -> Result<IndexCacheMetadata, BinRepoError> {
        let timestamp = self
            .header
            .get("TIMESTAMP")
            .ok_or(BinRepoError::MissingField("TIMESTAMP"))?
            .parse()
            .map_err(|_| BinRepoError::InvalidField {
                field: "TIMESTAMP",
                value: self.header["TIMESTAMP"].clone(),
            })?;
        Ok(IndexCacheMetadata {
            timestamp,
            downloaded_at: optional_header_number(&self.header, "DOWNLOAD_TIMESTAMP"),
            ttl: optional_header_number(&self.header, "TTL"),
        })
    }

    pub(crate) fn package_for(&self, cpv: &str, require_signature: bool) -> Option<&PackageEntry> {
        self.select(
            BinarySelectionInput::new(
                cpv,
                BinaryPackageRole::Argument,
                EbuildAvailability::Visible,
            ),
            BinaryRepositoryPolicy {
                signature: if require_signature {
                    GpkgSignaturePolicy::Require
                } else {
                    GpkgSignaturePolicy::VerifyIfPresent
                },
                ..BinaryRepositoryPolicy::default()
            },
        )
    }
}

impl PackageEntry {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(String::as_str)
    }

    pub fn path(&self) -> Result<&str, BinRepoError> {
        self.get("PATH").ok_or(BinRepoError::MissingField("PATH"))
    }

    pub fn size(&self) -> Result<u64, BinRepoError> {
        let value = self.get("SIZE").ok_or(BinRepoError::MissingField("SIZE"))?;
        value.parse().map_err(|_| BinRepoError::InvalidField {
            field: "SIZE",
            value: value.to_string(),
        })
    }

    pub fn build_id(&self) -> Option<NonZeroU64> {
        package_build_id(self)
    }

    fn verify(&self, bytes: &[u8]) -> Result<(), BinRepoError> {
        let expected = self.size()?;
        let actual = bytes.len() as u64;
        if actual != expected {
            return Err(BinRepoError::SizeMismatch { expected, actual });
        }
        let mut checked = false;
        for algorithm in ["MD5", "SHA1", "SHA256", "SHA512", "BLAKE2B"] {
            let Some(expected) = self.get(algorithm) else {
                continue;
            };
            checked = true;
            let actual = crate::manifest::checksum_str(bytes, algorithm).unwrap();
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(BinRepoError::ChecksumMismatch(algorithm));
            }
        }
        if checked {
            Ok(())
        } else {
            Err(BinRepoError::NoUsableChecksum)
        }
    }
}

/// Emits one gpkg below `pkgdir` and atomically regenerates `Packages`.
pub fn emit_gpkg(
    pkgdir: &Path,
    mut package: Gpkg,
    options: &BinpkgEmitOptions,
) -> Result<EmittedBinpkg, BinRepoError> {
    let cpv = metadata_cpv(&package.metadata)?;
    validate_index_value("CPV", &cpv)?;
    let timestamp = unix_time();
    package
        .metadata
        .entry("BUILD_TIME".to_string())
        .or_insert_with(|| timestamp.to_string().into_bytes());
    let root = ensure_directory_no_symlinks(pkgdir)?;
    let (path, build_id, reserved) =
        allocate_package_path(&root, &cpv, options.multi_instance, "gpkg.tar", "gpkg.tar")?;
    if let Some(build_id) = build_id {
        package
            .metadata
            .insert("BUILD_ID".to_string(), build_id.to_string().into_bytes());
    }
    let encoded = match &options.signing {
        Some(signing) => package.try_encode_signed(options.compression, signing),
        None => package.try_encode_with_compression(options.compression),
    }
    .map_err(|err| {
        if reserved.is_some() {
            let _ = remove_file_below(&root, &path);
        }
        BinRepoError::Package(err.to_string())
    })?;

    write_allocated(&root, &path, reserved, &encoded)?;
    update_packages_index(&root, &path, options)?;
    Ok(EmittedBinpkg { path, build_id })
}

/// Emits one XPAK package using Portage's legacy or multi-instance layout.
pub fn emit_tbz2(
    pkgdir: &Path,
    mut package: Tbz2,
    compression: Tbz2Compression,
    options: &BinpkgEmitOptions,
) -> Result<EmittedBinpkg, BinRepoError> {
    if options.signing.is_some() {
        return Err(BinRepoError::Package(
            "XPAK packages do not support signatures".to_string(),
        ));
    }
    let cpv = metadata_cpv(&package.metadata)?;
    validate_index_value("CPV", &cpv)?;
    package
        .metadata
        .entry("BUILD_TIME".to_string())
        .or_insert_with(|| unix_time().to_string().into_bytes());
    let root = ensure_directory_no_symlinks(pkgdir)?;
    let (path, build_id, reserved) =
        allocate_package_path(&root, &cpv, options.multi_instance, "tbz2", "xpak")?;
    if let Some(build_id) = build_id {
        package
            .metadata
            .insert("BUILD_ID".to_string(), build_id.to_string().into_bytes());
    }
    let encoded = package
        .try_encode_with_compression(compression)
        .map_err(|err| {
            if reserved.is_some() {
                let _ = remove_file_below(&root, &path);
            }
            BinRepoError::Package(err.to_string())
        })?;
    write_allocated(&root, &path, reserved, &encoded)?;
    update_packages_index(&root, &path, options)?;
    Ok(EmittedBinpkg { path, build_id })
}

/// Replaces XPAK metadata atomically, breaking package hardlinks and refreshing
/// the repository index like Portage's `aux_update`/`recompose_mem` path.
pub fn update_xpak_metadata(
    pkgdir: &Path,
    path: &Path,
    updates: &BTreeMap<String, Vec<u8>>,
    options: &BinpkgEmitOptions,
) -> Result<PackagesIndex, BinRepoError> {
    if options.signing.is_some() {
        return Err(BinRepoError::Package(
            "XPAK packages do not support signatures".to_string(),
        ));
    }
    let root = existing_directory_no_symlinks(pkgdir)?;
    let path = checked_file_below(&root, path, false)?;
    let permissions = std::fs::metadata(&path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?
        .permissions();
    let bytes = std::fs::read(&path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    let updated = Tbz2::update_metadata(&bytes, updates)
        .map_err(|err| BinRepoError::Package(err.to_string()))?;
    write_atomic_below(&root, &path, &updated)?;
    std::fs::set_permissions(&path, permissions)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    update_packages_index(&root, &path, options)
}

/// Checks a local Portage binary-package repository without modifying it.
///
/// Package metadata reads are bounded, package hashes are streamed, and the
/// compressed index must have the same contents and modification time as the
/// uncompressed index when `compress` is enabled.
pub fn check_packages_index(
    pkgdir: &Path,
    compress: bool,
) -> Result<BinhostMaintenanceReport, BinRepoError> {
    let root = existing_directory_no_symlinks(pkgdir)?;
    let expected = scan_package_entries(&root)?;
    let index_path = root.join("Packages");
    let compressed_path = root.join("Packages.gz");
    let mut issues = Vec::new();

    let index_bytes = read_optional_regular_file_bounded(&index_path, MAX_INDEX_BYTES)?;
    let index = match index_bytes.as_deref() {
        None => {
            issues.push(BinhostIssue::MissingIndex(index_path.clone()));
            None
        }
        Some(bytes) => match std::str::from_utf8(bytes)
            .map_err(|err| err.to_string())
            .and_then(|text| PackagesIndex::parse(text).map_err(|err| err.to_string()))
            .and_then(|index| {
                validate_maintenance_index(&index)
                    .map(|()| index)
                    .map_err(|err| err.to_string())
            }) {
            Ok(index) => Some(index),
            Err(reason) => {
                issues.push(BinhostIssue::InvalidIndex {
                    path: index_path.clone(),
                    reason,
                });
                None
            }
        },
    };

    if let Some(index) = index.as_ref() {
        compare_package_entries(index, &expected, &mut issues);
    }

    let compressed_bytes =
        read_optional_regular_file_bounded(&compressed_path, MAX_COMPRESSED_INDEX_BYTES)?;
    match (compress, compressed_bytes) {
        (false, Some(_)) => issues.push(BinhostIssue::UnexpectedCompressedIndex(compressed_path)),
        (false, None) => {}
        (true, None) => issues.push(BinhostIssue::MissingCompressedIndex(compressed_path)),
        (true, Some(bytes)) => {
            if index_bytes.is_some() && !same_modified_time(&index_path, &compressed_path)? {
                issues.push(BinhostIssue::StaleCompressedIndex);
            }
            match gunzip(&bytes, MAX_INDEX_BYTES) {
                Ok(uncompressed) if index_bytes.as_deref() == Some(uncompressed.as_slice()) => {}
                Ok(_) => issues.push(BinhostIssue::InvalidCompressedIndex(
                    "compressed index contents differ from Packages".to_string(),
                )),
                Err(err) => {
                    issues.push(BinhostIssue::InvalidCompressedIndex(err.to_string()));
                }
            }
        }
    }

    Ok(BinhostMaintenanceReport { issues })
}

/// bintree.inject's index update (bintree.py:2000-2011): the existing
/// `Packages` header, its defaults where it has none, the emit's header
/// update, then every package's entry.
///
/// Only the injected package's entry keeps REPO_REVISIONS: inject reads
/// the other entries back from `Packages` through `_readpkgindex`, which
/// keeps only `_pkgindex_allowed_pkg_keys` (getbinpkg.py:114-115,
/// bintree.py:628-637), and REPO_REVISIONS is not one of them.
fn update_packages_index(
    root: &Path,
    injected: &Path,
    options: &BinpkgEmitOptions,
) -> Result<PackagesIndex, BinRepoError> {
    let mut header = read_optional_regular_file_bounded(&root.join("Packages"), MAX_INDEX_BYTES)?
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| PackagesIndex::parse(&text).ok())
        .map(|index| index.header)
        .unwrap_or_default();
    for generated in ["TIMESTAMP", "PACKAGES"] {
        header.remove(generated);
    }
    for (key, value) in &options.index_defaults {
        header.entry(key.clone()).or_insert_with(|| value.clone());
    }
    for (key, value) in &options.index_header {
        if value.is_empty() {
            header.remove(key);
        } else {
            header.insert(key.clone(), value.clone());
        }
    }
    let injected = injected
        .strip_prefix(root)
        .ok()
        .and_then(Path::to_str)
        .map(str::to_string);
    write_packages_index(root, header, options.compress_index, |entry| {
        if entry.get("PATH") != injected.as_deref() {
            entry.fields.remove("REPO_REVISIONS");
        }
    })
}

/// Rebuilds `Packages` and applies the requested compressed-index policy.
/// Existing non-generated header fields are retained when they are readable.
pub fn repair_packages_index(pkgdir: &Path, compress: bool) -> Result<PackagesIndex, BinRepoError> {
    let root = ensure_directory_no_symlinks(pkgdir)?;
    let path = root.join("Packages");
    let mut header = read_optional_regular_file_bounded(&path, MAX_INDEX_BYTES)?
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| PackagesIndex::parse(&text).ok())
        .map(|index| index.header)
        .unwrap_or_default();
    for generated in ["VERSION", "TIMESTAMP", "PACKAGES", "DOWNLOAD_TIMESTAMP"] {
        header.remove(generated);
    }
    generate_packages_index(&root, header, compress)
}

/// Scans binary packages below `pkgdir`, writes `Packages`, and optionally writes
/// `Packages.gz` using Portage's v0 index format.
pub fn generate_packages_index(
    pkgdir: &Path,
    header: BTreeMap<String, String>,
    compress: bool,
) -> Result<PackagesIndex, BinRepoError> {
    // _populate_local's entries never hold REPO_REVISIONS: neither those
    // read back from Packages nor the new ones, read with
    // dbapi._aux_cache_keys (bintree.py:1155-1160).
    write_packages_index(pkgdir, header, compress, |entry| {
        entry.fields.remove("REPO_REVISIONS");
    })
}

fn write_packages_index(
    pkgdir: &Path,
    mut header: BTreeMap<String, String>,
    compress: bool,
    adjust: impl Fn(&mut PackageEntry),
) -> Result<PackagesIndex, BinRepoError> {
    let root = ensure_directory_no_symlinks(pkgdir)?;
    let mut packages = scan_package_entries(&root)?;
    packages.iter_mut().for_each(adjust);
    header.insert("VERSION".to_string(), "0".to_string());
    header.insert("TIMESTAMP".to_string(), unix_time().to_string());
    header.insert("PACKAGES".to_string(), packages.len().to_string());
    let index = PackagesIndex { header, packages };
    let rendered = render_index(&index)?;
    if rendered.len() as u64 > MAX_INDEX_BYTES {
        return Err(BinRepoError::DownloadTooLarge {
            limit: MAX_INDEX_BYTES,
        });
    }
    write_atomic_below(&root, &root.join("Packages"), rendered.as_bytes())?;
    let compressed = root.join("Packages.gz");
    if compress {
        write_atomic_below(&root, &compressed, &gzip_bytes(rendered.as_bytes())?)?;
        synchronize_modified_time(&root.join("Packages"), &compressed)?;
    } else {
        remove_file_below(&root, &compressed)?;
    }
    Ok(index)
}

fn allocate_package_path(
    pkgdir: &Path,
    cpv: &str,
    multi_instance: bool,
    single_suffix: &str,
    multi_suffix: &str,
) -> Result<(PathBuf, Option<u64>, Option<std::fs::File>), BinRepoError> {
    let (cp, version) = crate::version::split_cpv(cpv);
    if version.is_none() {
        return Err(BinRepoError::InvalidField {
            field: "CPV",
            value: cpv.to_string(),
        });
    }
    let (category, package) = cp
        .split_once('/')
        .ok_or_else(|| BinRepoError::InvalidField {
            field: "CPV",
            value: cpv.to_string(),
        })?;
    let pf = cpv.rsplit_once('/').map(|(_, pf)| pf).unwrap_or(cpv);
    for value in [category, package, pf] {
        safe_relative_path(value)?;
    }
    let category_dir = ensure_directory_below(pkgdir, &pkgdir.join(category))?;
    if !multi_instance {
        return Ok((
            category_dir.join(format!("{pf}.{single_suffix}")),
            None,
            None,
        ));
    }

    let parent = ensure_directory_below(pkgdir, &category_dir.join(package))?;
    let first_build_id =
        max_build_id(&parent, pf)?
            .checked_add(1)
            .ok_or_else(|| BinRepoError::InvalidField {
                field: "BUILD_ID",
                value: u64::MAX.to_string(),
            })?;
    for build_id in first_build_id..=u64::MAX {
        let path = parent.join(format!("{pf}-{build_id}.{multi_suffix}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, Some(build_id), Some(file))),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(BinRepoError::Io(format!("{}: {err}", path.display()))),
        }
    }
    unreachable!()
}

fn scan_package_entries(root: &Path) -> Result<Vec<PackageEntry>, BinRepoError> {
    let mut paths = Vec::new();
    collect_binpkg_paths(root, root, &mut paths)?;
    paths.sort();
    let mut packages = Vec::with_capacity(paths.len());
    for path in paths {
        packages.push(index_entry(root, &path)?);
    }
    packages.sort_by(|left, right| {
        left.get("CPV")
            .cmp(&right.get("CPV"))
            .then_with(|| numeric_field(left, "BUILD_ID").cmp(&numeric_field(right, "BUILD_ID")))
            .then_with(|| left.get("PATH").cmp(&right.get("PATH")))
    });
    Ok(packages)
}

fn compare_package_entries(
    current: &PackagesIndex,
    expected: &[PackageEntry],
    issues: &mut Vec<BinhostIssue>,
) {
    let current_by_path: BTreeMap<&str, &PackageEntry> = current
        .packages
        .iter()
        .filter_map(|entry| entry.get("PATH").map(|path| (path, entry)))
        .collect();
    let expected_by_path: BTreeMap<&str, &PackageEntry> = expected
        .iter()
        .filter_map(|entry| entry.get("PATH").map(|path| (path, entry)))
        .collect();

    for (path, entry) in &expected_by_path {
        let cpv = entry.get("CPV").unwrap_or(path).to_string();
        match current_by_path.get(path) {
            None => issues.push(BinhostIssue::MissingPackage(cpv)),
            Some(current)
                if ["CPV", "BUILD_ID", "MD5", "SIZE", "_mtime_"]
                    .iter()
                    .any(|field| current.get(field) != entry.get(field)) =>
            {
                issues.push(BinhostIssue::ChangedPackage(cpv));
            }
            Some(_) => {}
        }
    }
    for (path, entry) in current_by_path {
        if !expected_by_path.contains_key(path) {
            issues.push(BinhostIssue::StalePackage(
                entry.get("CPV").unwrap_or(path).to_string(),
            ));
        }
    }
}

fn collect_binpkg_paths(
    root: &Path,
    directory: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<(), BinRepoError> {
    let entries = std::fs::read_dir(directory)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", directory.display())))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| BinRepoError::Io(format!("{}: {err}", directory.display())))?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
        if metadata.file_type().is_symlink() {
            return Err(BinRepoError::UnsafePath(path.display().to_string()));
        }
        if metadata.is_dir() {
            let canonical = std::fs::canonicalize(&path)
                .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
            if !canonical.starts_with(root) {
                return Err(BinRepoError::UnsafePath(path.display().to_string()));
            }
            collect_binpkg_paths(root, &canonical, paths)?;
        } else if metadata.is_file() && is_binpkg_path(&path) {
            paths.push(path);
        }
    }
    Ok(())
}

/// The Packages entry bintree.inject writes for a package (`_pkgindex_entry`,
/// bintree.py:2274-2298): its metadata read as `_read_metadata` reads it
/// (dbapi._aux_cache_keys plus REPO_REVISIONS, whitespace collapsed, EAPI
/// "0" when missing, :2077-2135), the USE-conditional keys reduced with its
/// USE (`_eval_use_flags`, :2424-2443), its MD5 and SHA1 (`_pkgindex_hashes`,
/// :532), CPV, mtime, SIZE and PATH.
fn index_entry(root: &Path, path: &Path) -> Result<PackageEntry, BinRepoError> {
    let size = std::fs::metadata(path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?
        .len();
    if size > crate::tbz2::MAX_PACKAGE_BYTES {
        return Err(BinRepoError::DownloadTooLarge {
            limit: crate::tbz2::MAX_PACKAGE_BYTES,
        });
    }
    let metadata = if path
        .extension()
        .is_some_and(|extension| extension == "tbz2" || extension == "xpak")
    {
        tbz2_metadata_from_file(path, size)?
    } else {
        gpkg_metadata_from_file(path, size)?
    };
    let mut fields = BTreeMap::new();
    for key in [
        "BDEPEND",
        "BUILD_ID",
        "BUILD_TIME",
        "CHOST",
        "DEFINED_PHASES",
        "DEPEND",
        "EAPI",
        "IDEPEND",
        "IUSE",
        "KEYWORDS",
        "LICENSE",
        "PDEPEND",
        "PROPERTIES",
        "PROVIDES",
        "RDEPEND",
        "REPO_REVISIONS",
        "repository",
        "REQUIRES",
        "RESTRICT",
        "SLOT",
        "USE",
        "USER_PATCHES",
    ] {
        let value = match metadata_field(&metadata, key)? {
            Some(value) => value.split_whitespace().collect::<Vec<_>>().join(" "),
            None if key == "EAPI" => "0".to_string(),
            None => String::new(),
        };
        validate_index_value("metadata", &value)?;
        fields.insert(key.to_string(), value);
    }
    let use_flags: Vec<String> = fields["USE"]
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let use_flags: Vec<&str> = use_flags.iter().map(String::as_str).collect();
    for key in [
        "BDEPEND",
        "DEPEND",
        "IDEPEND",
        "LICENSE",
        "RDEPEND",
        "PDEPEND",
        "PROPERTIES",
        "RESTRICT",
    ] {
        let reduced = crate::dep::use_reduce(
            &fields[key],
            &crate::dep::UseReduceOptions {
                uselist: &use_flags,
                ..crate::dep::UseReduceOptions::default()
            },
        )
        .map_err(|err| BinRepoError::InvalidField {
            field: "metadata",
            value: format!("{key}: {err}"),
        })?;
        fields.insert(key.to_string(), crate::dep::paren_enclose(&reduced));
    }
    // An empty value is never written (PackageIndex.write's `if
    // metadata[k]`), so the entry leaves it out.
    fields.retain(|_, value| !value.is_empty());
    let cpv = metadata_cpv(&metadata)?;
    validate_index_value("CPV", &cpv)?;
    let relative = path
        .strip_prefix(root)
        .map_err(|_| BinRepoError::UnsafePath(path.display().to_string()))?
        .to_str()
        .ok_or_else(|| BinRepoError::UnsafePath(path.display().to_string()))?;
    safe_relative_path(relative)?;
    fields.insert("CPV".to_string(), cpv.clone());
    fields.insert("PATH".to_string(), relative.to_string());
    fields.insert("SIZE".to_string(), size.to_string());
    let modified = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs());
    fields.insert("_mtime_".to_string(), modified.to_string());
    for algorithm in ["MD5", "SHA1"] {
        let checksum = crate::manifest::checksum_file(path, algorithm)
            .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?
            .ok_or(BinRepoError::NoUsableChecksum)?;
        fields.insert(algorithm.to_string(), checksum);
    }
    // _populate_local: a multi-instance file name carries the build id
    // when the metadata has none (bintree.py:1206-1236).
    if !fields.contains_key("BUILD_ID")
        && let Some(build_id) = build_id_from_path(&cpv, relative)
    {
        fields.insert("BUILD_ID".to_string(), build_id.to_string());
    }
    Ok(PackageEntry { fields })
}

fn metadata_cpv(metadata: &BTreeMap<String, Vec<u8>>) -> Result<String, BinRepoError> {
    if let Some(cpv) = metadata_field(metadata, "CPV")? {
        return Ok(cpv.trim().to_string());
    }
    Ok(format!(
        "{}/{}",
        metadata_field(metadata, "CATEGORY")?
            .ok_or(BinRepoError::MissingField("CATEGORY"))?
            .trim(),
        metadata_field(metadata, "PF")?
            .ok_or(BinRepoError::MissingField("PF"))?
            .trim()
    ))
}

fn gpkg_metadata_from_file(
    path: &Path,
    size: u64,
) -> Result<BTreeMap<String, Vec<u8>>, BinRepoError> {
    let mut file = std::fs::File::open(path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    Gpkg::metadata_from_range_fetch(
        |range| {
            let start = *range.start();
            if start >= size {
                return Ok(Vec::new());
            }
            let end = (*range.end()).min(size - 1);
            let length = end - start + 1;
            file.seek(SeekFrom::Start(start))
                .map_err(|err| crate::gpkg::GpkgError::Io(err.to_string()))?;
            let mut bytes = Vec::with_capacity(length as usize);
            (&mut file)
                .take(length)
                .read_to_end(&mut bytes)
                .map_err(|err| crate::gpkg::GpkgError::Io(err.to_string()))?;
            if bytes.len() as u64 != length {
                return Err(crate::gpkg::GpkgError::Malformed(
                    "truncated local package metadata".to_string(),
                ));
            }
            Ok(bytes)
        },
        "",
        Path::new("."),
        GpkgSignaturePolicy::Ignore,
    )
    .map_err(|err| BinRepoError::Package(err.to_string()))
}

fn tbz2_metadata_from_file(
    path: &Path,
    size: u64,
) -> Result<BTreeMap<String, Vec<u8>>, BinRepoError> {
    if size < 8 {
        return Err(BinRepoError::Package(
            "malformed tbz2: missing XPAK trailer".to_string(),
        ));
    }
    let mut file = std::fs::File::open(path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    file.seek(SeekFrom::End(-8))
        .and_then(|_| {
            let mut trailer = [0; 8];
            file.read_exact(&mut trailer).map(|()| trailer)
        })
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))
        .and_then(|trailer| {
            if &trailer[4..] != b"STOP" {
                return Err(BinRepoError::Package(
                    "malformed tbz2: missing XPAK trailer".to_string(),
                ));
            }
            let metadata_len = crate::xpak::decodeint(&trailer[..4]).ok_or_else(|| {
                BinRepoError::Package("malformed tbz2: truncated XPAK length".to_string())
            })? as u64;
            if metadata_len > MAX_XPAK_METADATA_BYTES {
                return Err(BinRepoError::DownloadTooLarge {
                    limit: MAX_XPAK_METADATA_BYTES,
                });
            }
            let tail_len = metadata_len
                .checked_add(8)
                .filter(|length| *length <= size)
                .ok_or_else(|| {
                    BinRepoError::Package("malformed tbz2: invalid XPAK length".to_string())
                })?;
            file.seek(SeekFrom::Start(size - tail_len))
                .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
            let mut tail = vec![0; tail_len as usize];
            file.read_exact(&mut tail)
                .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
            Tbz2::metadata_from_bytes(&tail).map_err(|err| BinRepoError::Package(err.to_string()))
        })
}

fn build_id_from_path(cpv: &str, relative: &str) -> Option<u64> {
    let pf = cpv.rsplit_once('/').map(|(_, pf)| pf)?;
    let filename = Path::new(relative).file_name()?.to_str()?;
    build_id_from_filename(pf, filename)
}

fn max_build_id(parent: &Path, pf: &str) -> Result<u64, BinRepoError> {
    let mut max = 0;
    for entry in std::fs::read_dir(parent)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", parent.display())))?
    {
        let entry =
            entry.map_err(|err| BinRepoError::Io(format!("{}: {err}", parent.display())))?;
        let Some(filename) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if let Some(build_id) = build_id_from_filename(pf, &filename) {
            max = max.max(build_id);
        }
    }
    Ok(max)
}

fn build_id_from_filename(pf: &str, filename: &str) -> Option<u64> {
    let build = filename.strip_prefix(&format!("{pf}-"))?;
    [".xpak", ".gpkg.tar"]
        .into_iter()
        .find_map(|suffix| build.strip_suffix(suffix))?
        .parse()
        .ok()
}

fn is_binpkg_path(path: &Path) -> bool {
    let path = path.to_string_lossy();
    path.ends_with(".gpkg.tar") || path.ends_with(".tbz2") || path.ends_with(".xpak")
}

fn metadata_field<'a>(
    metadata: &'a BTreeMap<String, Vec<u8>>,
    key: &str,
) -> Result<Option<&'a str>, BinRepoError> {
    metadata
        .get(key)
        .map(|value| {
            std::str::from_utf8(value)
                .map(|value| value.trim_end_matches(['\r', '\n']))
                .map_err(|_| BinRepoError::InvalidField {
                    field: "metadata",
                    value: key.to_string(),
                })
        })
        .transpose()
}

fn write_allocated(
    root: &Path,
    path: &Path,
    reserved: Option<std::fs::File>,
    bytes: &[u8],
) -> Result<(), BinRepoError> {
    let path = checked_file_below(root, path, true)?;
    if let Some(mut file) = reserved {
        let path_metadata = std::fs::symlink_metadata(&path)
            .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
        let file_metadata = file
            .metadata()
            .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
        if !same_file(&path_metadata, &file_metadata) {
            return Err(BinRepoError::UnsafePath(path.display().to_string()));
        }
        if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = remove_file_below(root, &path);
            return Err(BinRepoError::Io(format!("{}: {err}", path.display())));
        }
    } else {
        write_atomic_below(root, &path, bytes)?;
    }
    Ok(())
}

fn numeric_field(entry: &PackageEntry, key: &str) -> u64 {
    entry
        .get(key)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn package_build_id(entry: &PackageEntry) -> Option<NonZeroU64> {
    entry
        .get("BUILD_ID")
        .and_then(|value| value.parse().ok())
        .and_then(NonZeroU64::new)
}

fn package_is_xpak(entry: &PackageEntry) -> bool {
    entry
        .get("PATH")
        .is_some_and(|path| path.ends_with(".tbz2") || path.ends_with(".xpak"))
}

fn compare_package_instances(left: &&PackageEntry, right: &&PackageEntry) -> std::cmp::Ordering {
    numeric_field(left, "BUILD_TIME")
        .cmp(&numeric_field(right, "BUILD_TIME"))
        .then_with(|| numeric_field(left, "BUILD_ID").cmp(&numeric_field(right, "BUILD_ID")))
        .then_with(|| left.get("PATH").cmp(&right.get("PATH")))
}

fn optional_header_number(header: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    header.get(key).and_then(|value| value.parse().ok())
}

fn validate_index_value(field: &'static str, value: &str) -> Result<(), BinRepoError> {
    if value.contains(['\n', '\r']) {
        return Err(BinRepoError::InvalidField {
            field,
            value: value.to_string(),
        });
    }
    Ok(())
}

fn render_index(index: &PackagesIndex) -> Result<String, BinRepoError> {
    let mut output = String::new();
    for (key, value) in &index.header {
        validate_index_value("index", value)?;
        if !value.is_empty() {
            output.push_str(write_key(key));
            output.push_str(": ");
            output.push_str(value);
            output.push('\n');
        }
    }
    output.push('\n');
    // PackageIndex.write (getbinpkg.py:153-177): an inherited key equal to
    // the header's non-empty value, and a key at its _pkgindex_default_pkg_data
    // value (bintree.py:593-613: EAPI "0", SLOT "0", every other one empty),
    // are left out.
    for package in &index.packages {
        for (key, value) in &package.fields {
            if ["CHOST", "repository"].iter().any(|inherited| {
                *inherited == key
                    && index
                        .header
                        .get(key)
                        .is_some_and(|header| !header.is_empty() && header == value)
            }) || value.is_empty()
                || (matches!(key.as_str(), "EAPI" | "SLOT") && value == "0")
            {
                continue;
            }
            validate_index_value("index", value)?;
            output.push_str(write_key(key));
            output.push_str(": ");
            output.push_str(value);
            output.push('\n');
        }
        output.push('\n');
    }
    Ok(output)
}

fn write_key(key: &str) -> &str {
    match key {
        "DESCRIPTION" => "DESC",
        "_mtime_" => "MTIME",
        "repository" => "REPO",
        other => other,
    }
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn parse_stanzas(input: &str) -> Vec<BTreeMap<String, String>> {
    let mut stanzas = Vec::new();
    let mut stanza = String::new();
    for line in input.lines() {
        if line.trim_end_matches('\r').is_empty() {
            if !stanza.is_empty() {
                stanzas.push(parse_stanza(&stanza));
                stanza.clear();
            }
        } else {
            stanza.push_str(line.trim_end_matches('\r'));
            stanza.push('\n');
        }
    }
    if !stanza.is_empty() {
        stanzas.push(parse_stanza(&stanza));
    }
    stanzas
}

fn parse_stanza(input: &str) -> BTreeMap<String, String> {
    input
        .lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| {
            (
                translate_key(key).to_string(),
                value.trim_start().to_string(),
            )
        })
        .collect()
}

fn translate_key(key: &str) -> &str {
    match key {
        "DESC" => "DESCRIPTION",
        "MTIME" => "_mtime_",
        "REPO" => "repository",
        other => other,
    }
}

fn config_files(path: &Path) -> Result<Vec<PathBuf>, BinRepoError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    let entries = std::fs::read_dir(path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    for entry in entries {
        let entry = entry.map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
        let child = entry.path();
        if child.is_dir() {
            files.extend(config_files(&child)?);
        } else if child.is_file() {
            files.push(child);
        }
    }
    files.sort();
    Ok(files)
}

fn parse_ini(
    content: &str,
    path: &Path,
    defaults: &mut BTreeMap<String, String>,
    sections: &mut BTreeMap<String, BTreeMap<String, String>>,
) -> Result<(), BinRepoError> {
    let mut current: Option<String> = None;
    for (line_number, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            let name = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    BinRepoError::Config(format!(
                        "{}:{}: malformed section",
                        path.display(),
                        line_number + 1
                    ))
                })?;
            current = Some(name.to_string());
            if name != "DEFAULT" {
                sections.entry(name.to_string()).or_default();
            }
            continue;
        }
        let (key, value) = line.split_once('=').ok_or_else(|| {
            BinRepoError::Config(format!(
                "{}:{}: expected key = value",
                path.display(),
                line_number + 1
            ))
        })?;
        let Some(section) = current.as_deref() else {
            return Err(BinRepoError::Config(format!(
                "{}:{}: value outside a section",
                path.display(),
                line_number + 1
            )));
        };
        let target = if section == "DEFAULT" {
            &mut *defaults
        } else {
            sections.get_mut(section).unwrap()
        };
        target.insert(key.trim().to_string(), value.trim().to_string());
    }
    Ok(())
}

fn interpolate(
    value: &str,
    defaults: &BTreeMap<String, String>,
    variables: &HashMap<String, String>,
) -> String {
    let mut value = value.to_string();
    for (key, replacement) in defaults.iter().chain(variables) {
        value = value.replace(&format!("%({key})s"), replacement);
    }
    value
}

fn normalize_uri(uri: &str) -> String {
    let uri = uri.trim();
    if uri == "/" {
        uri.to_string()
    } else {
        uri.trim_end_matches('/').to_string()
    }
}

fn resolve_base_uri(sync_uri: &str, index_uri: Option<&str>) -> Result<String, BinRepoError> {
    let Some(index_uri) = index_uri.filter(|uri| !uri.is_empty()) else {
        return Ok(sync_uri.to_string());
    };
    if uri_scheme(index_uri).is_some() || Path::new(index_uri).is_absolute() {
        return Ok(normalize_uri(index_uri));
    }
    safe_relative_path(index_uri)?;
    Ok(joined_uri(sync_uri, index_uri))
}

fn uri_scheme(uri: &str) -> Option<&str> {
    let (scheme, _) = uri.split_once(':')?;
    (!scheme.is_empty()
        && scheme.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphabetic()
                || (index > 0 && (byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.')))
        }))
    .then_some(scheme)
}

fn parse_bool(value: &str) -> bool {
    value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
}

/// `_populate_remote_repo`'s pkgindex_file (bintree.py:1470-1484):
/// `${EROOT}/var/cache/edb/binhost/<hostname>/<url path>/Packages`, with
/// `urlparse`'s hostname (userinfo and port dropped, lowercased). Empty,
/// `.` and `..` path components are left out so the cache stays below its
/// directory.
/// `urlparse(uri).hostname` and `.path`: the host lowercased, without
/// credentials, port or IPv6 brackets.
fn uri_host_and_path(uri: &str) -> (String, &str) {
    let (host, path) = match uri.split_once("://") {
        Some((_, rest)) => rest.split_at(rest.find('/').unwrap_or(rest.len())),
        None => ("", uri),
    };
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = match host.strip_prefix('[') {
        Some(bracketed) => bracketed
            .split_once(']')
            .map_or(bracketed, |(host, _)| host),
        None => host.split_once(':').map_or(host, |(host, _)| host),
    };
    (host.to_ascii_lowercase(), path)
}

fn index_cache_path(eroot: &Path, uri: &str) -> PathBuf {
    let (host, path) = uri_host_and_path(uri);
    let mut cache = eroot.join("var/cache/edb/binhost");
    for component in std::iter::once(host)
        .chain(path.split('/').map(str::to_string))
        .filter(|component| !matches!(component.as_str(), "" | "." | ".."))
    {
        cache.push(component);
    }
    cache.join("Packages")
}

fn configured_fetch_command(uri: &str, variables: &HashMap<String, String>) -> Option<String> {
    configured_transfer_command(uri, variables, "FETCHCOMMAND")
}

fn configured_resume_command(uri: &str, variables: &HashMap<String, String>) -> Option<String> {
    configured_transfer_command(uri, variables, "RESUMECOMMAND")
}

fn configured_transfer_command(
    uri: &str,
    variables: &HashMap<String, String>,
    name: &str,
) -> Option<String> {
    let protocol = uri
        .split_once(':')
        .map(|(protocol, _)| protocol.to_ascii_uppercase());
    protocol
        .as_ref()
        .and_then(|protocol| variables.get(&format!("{name}_{protocol}")))
        .or_else(|| variables.get(name))
        .cloned()
}

fn parse_fetch_command(command: &str) -> Result<Vec<String>, BinRepoError> {
    parse_transfer_command(command, "fetchcommand", false)
}

fn parse_resume_command(command: &str) -> Result<Vec<String>, BinRepoError> {
    parse_transfer_command(command, "resumecommand", true)
}

fn parse_transfer_command(
    command: &str,
    name: &str,
    require_file: bool,
) -> Result<Vec<String>, BinRepoError> {
    let arguments = shell_words::split(command)
        .map_err(|err| BinRepoError::Config(format!("invalid {name}: {err}")))?;
    let Some(program) = arguments.first() else {
        return Err(BinRepoError::Config(format!("empty {name}")));
    };
    let program_name = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    if ["sh", "bash", "dash", "zsh", "ksh", "fish"].contains(&program_name) {
        return Err(BinRepoError::Config(format!(
            "{name} shell interpreters are not allowed"
        )));
    }
    if !arguments.iter().any(|argument| argument.contains("${URI}")) {
        return Err(BinRepoError::Config(format!("{name} is missing ${{URI}}")));
    }
    if require_file
        && !arguments
            .iter()
            .any(|argument| argument.contains("${FILE}"))
    {
        return Err(BinRepoError::Config(format!("{name} is missing ${{FILE}}")));
    }
    for argument in &arguments {
        let unknown = argument
            .replace("${URI}", "")
            .replace("${DISTDIR}", "")
            .replace("${FILE}", "");
        if unknown.contains("${") {
            return Err(BinRepoError::Config(format!(
                "{name} contains an unsupported variable"
            )));
        }
    }
    Ok(arguments)
}

fn load_index(repo: &BinRepo, refresh: IndexRefresh) -> Result<PackagesIndex, BinRepoError> {
    load_index_with_source(repo, refresh).map(|(index, _)| index)
}

/// Where [`load_index_with_source`] took an index from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexSource {
    /// `UseCachedCopyOfRemoteIndex(desc)` (bintree.py:1510-1525, 1603): the
    /// cached copy, for the reason `desc` names ("frozen", "" without a
    /// refresh, "within TTL", "up-to-date").
    Cached(&'static str),
    /// The binhost was asked; the index is its answer or, when the cached
    /// copy is not older, the cached copy (bintree.py:1728-1732).
    Fetched,
    /// As `Fetched`, but the binhost sent an index older than the cached
    /// copy instead of answering the If-Modified-Since request with 304
    /// (bintree.py:1567-1588).
    FetchedOlder,
}

/// What bintree.populate read from one binhost (`_populate_remote_repo`):
/// its index, unless it could not be read, and what it wrote while
/// reading it.
#[derive(Debug, Clone, Default)]
pub struct PopulatedRemoteIndex {
    pub index: Option<PackagesIndex>,
    pub messages: String,
}

/// `_populate_remote_repo` with `getbinpkg_refresh=True`, as run_action
/// populates the bintree (actions.py:4024-4028): the index from the cache
/// or the binhost, and the messages it writes. A failed read
/// (bintree.py:1775-1794) reports the error and, under --pretend, keeps the
/// cached copy. `extra_info` of an up-to-date cache under --verbose (the
/// local and remote times, :1593-1601) is not written.
pub fn populate_remote_index(repo: &BinRepo, pretend: bool) -> PopulatedRemoteIndex {
    match load_index_with_source(repo, IndexRefresh::IfExpired) {
        Ok((index, source)) => PopulatedRemoteIndex {
            index: Some(index),
            messages: match source {
                IndexSource::Cached(desc) => format!(
                    "[{}] Local copy of remote index is {desc} and will be used.\n",
                    repo.name
                ),
                IndexSource::Fetched => String::new(),
                IndexSource::FetchedOlder => format!(
                    "[{}] WARNING: Service {} did not respect If-Modified-Since. \
                     Consider asking the service operator to enable support for \
                     If-Modified-Since or using another service.\n",
                    repo.name,
                    uri_host_and_path(&repo.sync_uri).0,
                ),
            },
        },
        Err(err) => {
            let mut messages = format!(
                "\n\n!!! [{name}] Error fetching binhost package info from '{uri}'\n\
                 !!! [{name}] {err}\n\n",
                name = repo.name,
                uri = redact_url(&repo.sync_uri),
            );
            let index = if pretend {
                messages.push_str(&format!(
                    "[{}] Local copy of unavailable remote index will be used due to --pretend\n",
                    repo.name
                ));
                load_cached_index(&repo.index_cache).ok().flatten()
            } else {
                None
            };
            PopulatedRemoteIndex { index, messages }
        }
    }
}

fn load_index_with_source(
    repo: &BinRepo,
    refresh: IndexRefresh,
) -> Result<(PackagesIndex, IndexSource), BinRepoError> {
    let cached = load_cached_index(&repo.index_cache)?;
    // _populate_remote_repo: a frozen repository, or no refresh, uses the
    // cached copy only when it has a TIMESTAMP (`if local_timestamp and
    // (repo.frozen or not getbinpkg_refresh)`, bintree.py:1500, 1510-1513);
    // without one the index is read from the binhost.
    if (repo.frozen || refresh == IndexRefresh::Never)
        && let Some(cached) = cached
            .as_ref()
            .filter(|index| index.header.contains_key("TIMESTAMP"))
    {
        let desc = if repo.frozen { "frozen" } else { "" };
        return Ok((cached.clone(), IndexSource::Cached(desc)));
    }
    if refresh == IndexRefresh::IfExpired
        && let Some(cached) = cached.as_ref().filter(|index| index_cache_fresh(index))
    {
        return Ok((cached.clone(), IndexSource::Cached("within TTL")));
    }
    fetch_index(repo, cached)
}

/// The binhost part of [`load_index_with_source`]: Packages.gz, else
/// Packages, conditional on the cached copy.
fn fetch_index(
    repo: &BinRepo,
    cached: Option<PackagesIndex>,
) -> Result<(PackagesIndex, IndexSource), BinRepoError> {
    let up_to_date = |index| (index, IndexSource::Cached("up-to-date"));
    let fetched = |index| (index, IndexSource::Fetched);

    // `local_timestamp`, the cached index's TIMESTAMP, is the
    // If-Modified-Since of the request (bintree.py:1500, 1556-1560).
    let local_timestamp = cached
        .as_ref()
        .and_then(|index| index.cache_metadata().ok())
        .map(|metadata| metadata.timestamp);
    let conditional = cached.as_ref().map(|_| Conditional {
        if_modified_since: local_timestamp,
    });
    let cached_validators = cached
        .as_ref()
        .map(|index| load_http_validators(repo, index))
        .transpose()?
        .flatten();
    let (bytes, body_read, validator_update) = match read_index_uri(
        repo,
        &repo.sync_uri,
        "Packages.gz",
        MAX_COMPRESSED_INDEX_BYTES,
        conditional,
        cached_validators.as_ref(),
    ) {
        Ok(IndexRead::NotModified {
            resource,
            validators,
        }) => {
            return refresh_not_modified_cache(
                repo,
                cached.unwrap(),
                &resource,
                validators,
                cached_validators.as_ref(),
            )
            .map(up_to_date);
        }
        Ok(IndexRead::Modified {
            bytes,
            resource,
            validators,
        }) => (
            gunzip(&bytes, MAX_INDEX_BYTES)?,
            true,
            Some((resource, validators)),
        ),
        Ok(IndexRead::HeaderOnly {
            header,
            resource,
            validators,
        }) => (header.into_bytes(), false, Some((resource, validators))),
        Err(BinRepoError::NotFound(_)) => {
            match read_index_uri(
                repo,
                &repo.sync_uri,
                "Packages",
                MAX_INDEX_BYTES,
                conditional,
                cached_validators.as_ref(),
            )? {
                IndexRead::NotModified {
                    resource,
                    validators,
                } => {
                    return refresh_not_modified_cache(
                        repo,
                        cached.unwrap(),
                        &resource,
                        validators,
                        cached_validators.as_ref(),
                    )
                    .map(up_to_date);
                }
                IndexRead::Modified {
                    bytes,
                    resource,
                    validators,
                } => (bytes, true, Some((resource, validators))),
                IndexRead::HeaderOnly {
                    header,
                    resource,
                    validators,
                } => (header.into_bytes(), false, Some((resource, validators))),
            }
        }
        Err(err) => return Err(err),
    };
    let text = String::from_utf8_lossy(&bytes);
    // rmt_idx.readHeader (bintree.py:1700-1733): the header alone decides
    // whether the body is read. The remote time is the response's
    // Last-Modified, else the header's TIMESTAMP (:1561-1566, 1702-1705); a
    // cached index at least as new is kept.
    let header = PackagesIndex::parse(index_header(&text))?;
    validate_index(&header)?;
    if let Some(cached) = cached
        && let Some(local_timestamp) = local_timestamp
    {
        let last_modified = validator_update
            .as_ref()
            .and_then(|(_, validators)| validators.last_modified.as_deref())
            .and_then(http_date_to_timestamp);
        let remote_timestamp = remote_index_time(last_modified, &header)?;
        // The binhost did not answer If-Modified-Since with 304
        // (bintree.py:1567-1588).
        let source = if last_modified.is_some_and(|remote| remote < local_timestamp) {
            IndexSource::FetchedOlder
        } else {
            IndexSource::Fetched
        };
        if local_timestamp > remote_timestamp {
            return Ok((cached, source));
        }
        if local_timestamp == remote_timestamp {
            let cached = match validator_update {
                Some((resource, validators)) => {
                    refresh_revalidated_cache(repo, cached, &resource, &validators)?
                }
                None => cached,
            };
            return Ok((cached, source));
        }
    }
    if !body_read {
        return Err(BinRepoError::DownloadFailed(format!(
            "{}: the index body was not read",
            redact_url(&repo.sync_uri)
        )));
    }
    let mut index = PackagesIndex::parse(&text)?;
    validate_index(&index)?;
    index
        .header
        .insert("DOWNLOAD_TIMESTAMP".to_string(), unix_time().to_string());
    let timestamp = index.cache_metadata()?.timestamp;
    let rendered = render_index(&index)?;
    tolerate_unwritable_cache(repo, || {
        write_atomic(&repo.index_cache, rendered.as_bytes())?;
        set_modified_time(&repo.index_cache, timestamp)?;
        if let Some((resource, validators)) = validator_update {
            persist_http_validators(repo, &resource, timestamp, &validators)?;
        }
        Ok(())
    })?;
    Ok(fetched(index))
}

/// The cache write of `_populate_remote_repo` (bintree.py:1799-1808): a
/// failure is an error only when the user may write the cache directory;
/// otherwise the user just cannot cache the index ("but that's alright").
fn tolerate_unwritable_cache(
    repo: &BinRepo,
    write: impl FnOnce() -> Result<(), BinRepoError>,
) -> Result<(), BinRepoError> {
    match write() {
        Err(err)
            if repo
                .index_cache
                .parent()
                .is_none_or(crate::util::writable_by_this_process) =>
        {
            Err(err)
        }
        _ => Ok(()),
    }
}

enum IndexRead {
    Modified {
        bytes: Vec<u8>,
        resource: String,
        validators: HttpValidators,
    },
    NotModified {
        resource: String,
        validators: HttpValidators,
    },
    /// A 200 answer whose header showed the cached index is at least as
    /// new: the body was not read (`rmt_idx.readHeader` without
    /// `readBody`, bintree.py:1700-1733).
    HeaderOnly {
        header: String,
        resource: String,
        validators: HttpValidators,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct HttpValidators {
    etag: Option<String>,
    last_modified: Option<String>,
}

impl HttpValidators {
    fn merge(&mut self, newer: Self) {
        if newer.etag.is_some() {
            self.etag = newer.etag;
        }
        if newer.last_modified.is_some() {
            self.last_modified = newer.last_modified;
        }
    }

    fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedHttpValidators {
    resource: String,
    index_timestamp: u64,
    validators: HttpValidators,
}

fn validator_cache_path(repo: &BinRepo) -> PathBuf {
    let filename = repo
        .index_cache
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    repo.index_cache
        .with_file_name(format!("{filename}.validators"))
}

fn load_http_validators(
    repo: &BinRepo,
    index: &PackagesIndex,
) -> Result<Option<CachedHttpValidators>, BinRepoError> {
    let path = validator_cache_path(repo);
    let bytes = match read_optional_regular_file_bounded(&path, MAX_HTTP_VALIDATOR_CACHE_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) | Err(BinRepoError::DownloadTooLarge { .. }) => return Ok(None),
        Err(err) => return Err(err),
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(None);
    };
    let Some(resource) = value.get("resource").and_then(serde_json::Value::as_str) else {
        return Ok(None);
    };
    if !matches!(resource, "Packages" | "Packages.gz") {
        return Ok(None);
    }
    let Some(index_timestamp) = value
        .get("index_timestamp")
        .and_then(serde_json::Value::as_u64)
    else {
        return Ok(None);
    };
    if index_timestamp != index.cache_metadata()?.timestamp {
        return Ok(None);
    }
    let validators = HttpValidators {
        etag: value
            .get("etag")
            .and_then(serde_json::Value::as_str)
            .and_then(valid_http_validator),
        last_modified: value
            .get("last_modified")
            .and_then(serde_json::Value::as_str)
            .and_then(valid_http_validator),
    };
    if validators.is_empty() {
        return Ok(None);
    }
    Ok(Some(CachedHttpValidators {
        resource: resource.to_string(),
        index_timestamp,
        validators,
    }))
}

fn persist_http_validators(
    repo: &BinRepo,
    resource: &str,
    index_timestamp: u64,
    validators: &HttpValidators,
) -> Result<(), BinRepoError> {
    let path = validator_cache_path(repo);
    if validators.is_empty() {
        remove_file_checked(&path)?;
        return Ok(());
    }
    let encoded = serde_json::to_vec(&serde_json::json!({
        "resource": resource,
        "index_timestamp": index_timestamp,
        "etag": validators.etag.as_deref(),
        "last_modified": validators.last_modified.as_deref(),
    }))
    .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    write_atomic(&path, &encoded)
}

fn refresh_not_modified_cache(
    repo: &BinRepo,
    mut cached: PackagesIndex,
    resource: &str,
    response_validators: HttpValidators,
    cached_validators: Option<&CachedHttpValidators>,
) -> Result<PackagesIndex, BinRepoError> {
    let timestamp = cached.cache_metadata()?.timestamp;
    let mut validators = cached_validators
        .filter(|cached| cached.resource == resource && cached.index_timestamp == timestamp)
        .map(|cached| cached.validators.clone())
        .unwrap_or_default();
    validators.merge(response_validators);
    cached
        .header
        .insert("DOWNLOAD_TIMESTAMP".to_string(), unix_time().to_string());
    let rendered = render_index(&cached)?;
    tolerate_unwritable_cache(repo, || {
        write_atomic(&repo.index_cache, rendered.as_bytes())?;
        set_modified_time(&repo.index_cache, timestamp)?;
        persist_http_validators(repo, resource, timestamp, &validators)
    })?;
    Ok(cached)
}

fn refresh_revalidated_cache(
    repo: &BinRepo,
    mut cached: PackagesIndex,
    resource: &str,
    validators: &HttpValidators,
) -> Result<PackagesIndex, BinRepoError> {
    let timestamp = cached.cache_metadata()?.timestamp;
    cached
        .header
        .insert("DOWNLOAD_TIMESTAMP".to_string(), unix_time().to_string());
    let rendered = render_index(&cached)?;
    tolerate_unwritable_cache(repo, || {
        write_atomic(&repo.index_cache, rendered.as_bytes())?;
        set_modified_time(&repo.index_cache, timestamp)?;
        persist_http_validators(repo, resource, timestamp, validators)
    })?;
    Ok(cached)
}

fn valid_http_validator(value: &str) -> Option<String> {
    (!value.is_empty()
        && value.len() <= MAX_HTTP_VALIDATOR_BYTES
        && value.is_ascii()
        && !value.contains(['\r', '\n']))
    .then(|| value.to_string())
}

/// `remote_timestamp` of `_populate_remote_repo`: the response's
/// Last-Modified, else the index header's TIMESTAMP (bintree.py:1561-1566,
/// 1702-1705).
fn remote_index_time(
    last_modified: Option<u64>,
    header: &PackagesIndex,
) -> Result<u64, BinRepoError> {
    match last_modified {
        Some(remote) => Ok(remote),
        None => Ok(header.cache_metadata()?.timestamp),
    }
}

/// Reads the header of an index while its body downloads, as
/// `rmt_idx.readHeader` does before `readBody` (bintree.py:1700-1733), so a
/// binhost answer that is not newer than the cached index stops after the
/// header instead of transferring the whole index.
struct IndexHeaderProbe {
    /// Whether the index is gzip-compressed (Packages.gz).
    compressed: bool,
    /// The cached index's TIMESTAMP.
    local_timestamp: u64,
}

/// The body size at which a probe first looks for the index header; it
/// looks again each time the body has grown fourfold.
const INDEX_HEADER_PROBE_START: usize = 16 * 1024;

impl IndexHeaderProbe {
    /// The index header, when the final response (`headers`, curl's header
    /// log) is a 200 and `body`'s header shows the cached
    /// index is at least as new (`not local_timestamp < remote_timestamp`,
    /// bintree.py:1728-1732).
    async fn cached_index_kept(&self, headers: &str, body: &[u8]) -> Option<String> {
        if final_http_status(headers) != Some(200) {
            return None;
        }
        let text = if self.compressed {
            let mut command = std::process::Command::new("gzip");
            command
                .args(["-d", "-c"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            // A prefix of a gzip stream decompresses to a prefix of the
            // index; gzip then fails on the truncated input.
            crate::executor::spawn::pipe_through(command, body, MAX_INDEX_BYTES)
                .await
                .ok()?
                .stdout
        } else {
            body.to_vec()
        };
        let text = String::from_utf8_lossy(&text);
        let header = &text[..text.find("\n\n")?];
        let index = PackagesIndex::parse(header).ok()?;
        validate_index(&index).ok()?;
        let last_modified = http_header(headers, "Last-Modified")
            .as_deref()
            .and_then(valid_http_validator)
            .as_deref()
            .and_then(http_date_to_timestamp);
        let remote = remote_index_time(last_modified, &index).ok()?;
        (self.local_timestamp >= remote).then(|| header.to_string())
    }
}

/// A request for an index the cache already holds.
#[derive(Clone, Copy)]
struct Conditional {
    /// The cached index's TIMESTAMP, when it has one.
    if_modified_since: Option<u64>,
}

/// The header stanza of a `Packages` index: the text up to its first
/// blank line.
fn index_header(text: &str) -> &str {
    text.find("\n\n").map_or(text, |end| &text[..end])
}

const HTTP_DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const HTTP_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `email.utils.formatdate(timestamp, usegmt=True)`: an RFC 1123 date.
fn timestamp_to_http_date(timestamp: u64) -> String {
    let days = (timestamp / 86_400) as i64;
    let rest = timestamp % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{}, {day:02} {} {year:04} {:02}:{:02}:{:02} GMT",
        HTTP_DAYS[(days % 7) as usize],
        HTTP_MONTHS[(month - 1) as usize],
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// `http_to_timestamp` (util/_urlopen.py:72-74) of an RFC 1123
/// Last-Modified (`Wed, 09 Dec 2026 17:35:36 GMT`); `None` for another
/// form.
fn http_date_to_timestamp(date: &str) -> Option<u64> {
    let mut fields = date.split_whitespace();
    let _weekday = fields.next()?;
    let day: i64 = fields.next()?.parse().ok()?;
    let month = fields.next()?;
    let month = HTTP_MONTHS.iter().position(|name| *name == month)? as i64 + 1;
    let year: i64 = fields.next()?.parse().ok()?;
    let mut clock = fields.next()?.split(':').map(str::parse::<i64>);
    let (hour, minute, second) = (
        clock.next()?.ok()?,
        clock.next()?.ok()?,
        clock.next()?.ok()?,
    );
    if !matches!(fields.next(), Some("GMT" | "UTC" | "+0000")) || fields.next().is_some() {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hour * 3600 + minute * 60 + second).ok()
}

fn read_index_uri(
    repo: &BinRepo,
    base_uri: &str,
    relative: &str,
    limit: u64,
    conditional: Option<Conditional>,
    cached_validators: Option<&CachedHttpValidators>,
) -> Result<IndexRead, BinRepoError> {
    if !repo.index_fetch_command
        && (base_uri.starts_with("http://") || base_uri.starts_with("https://"))
    {
        let uri = joined_uri(base_uri, relative);
        let validators = cached_validators
            .filter(|cached| cached.resource == relative)
            .map(|cached| &cached.validators);
        let if_modified_since = conditional.and_then(|conditional| conditional.if_modified_since);
        let probe = if_modified_since.map(|local_timestamp| IndexHeaderProbe {
            compressed: relative.ends_with(".gz"),
            local_timestamp,
        });
        let response = curl_http(
            &uri,
            limit,
            None,
            validators,
            if_modified_since,
            probe.as_ref(),
        )?;
        if response.status == Some(304) && response.process_status.success() {
            if conditional.is_none() {
                return Err(BinRepoError::DownloadFailed(format!(
                    "{} returned 304 without a cached index",
                    redact_url(&uri)
                )));
            }
            return Ok(IndexRead::NotModified {
                resource: relative.to_string(),
                validators: response.validators,
            });
        }
        if let Some(header) = response.index_header {
            return Ok(IndexRead::HeaderOnly {
                header,
                resource: relative.to_string(),
                validators: response.validators,
            });
        }
        validate_http_response(&uri, &response)?;
        return Ok(IndexRead::Modified {
            bytes: response.bytes,
            resource: relative.to_string(),
            validators: response.validators,
        });
    }
    read_uri(repo, base_uri, relative, limit).map(|bytes| IndexRead::Modified {
        bytes,
        resource: relative.to_string(),
        validators: HttpValidators::default(),
    })
}

fn load_cached_index(path: &Path) -> Result<Option<PackagesIndex>, BinRepoError> {
    let bytes = match read_optional_regular_file_bounded(path, MAX_INDEX_BYTES)? {
        Some(bytes) => bytes,
        None => return Ok(None),
    };
    let text = String::from_utf8(bytes)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    let index = PackagesIndex::parse(&text)?;
    validate_index(&index)?;
    Ok(Some(index))
}

fn validate_index(index: &PackagesIndex) -> Result<(), BinRepoError> {
    let version = index
        .header
        .get("VERSION")
        .ok_or(BinRepoError::MissingField("VERSION"))?;
    if version != "0" {
        return Err(BinRepoError::InvalidField {
            field: "VERSION",
            value: version.clone(),
        });
    }
    index.cache_metadata()?;
    Ok(())
}

fn validate_maintenance_index(index: &PackagesIndex) -> Result<(), BinRepoError> {
    validate_index(index)?;
    let package_count = index
        .header
        .get("PACKAGES")
        .ok_or(BinRepoError::MissingField("PACKAGES"))?;
    if package_count.parse::<usize>().ok() != Some(index.packages.len()) {
        return Err(BinRepoError::InvalidField {
            field: "PACKAGES",
            value: package_count.clone(),
        });
    }
    for package in &index.packages {
        package
            .get("CPV")
            .ok_or(BinRepoError::MissingField("CPV"))?;
        package
            .get("PATH")
            .ok_or(BinRepoError::MissingField("PATH"))?;
    }
    Ok(())
}

fn index_cache_fresh(index: &PackagesIndex) -> bool {
    index
        .cache_metadata()
        .ok()
        .and_then(|metadata| metadata.downloaded_at.zip(metadata.ttl))
        .is_some_and(|(downloaded, ttl)| ttl > 0 && downloaded.saturating_add(ttl) > unix_time())
}

fn acquire_entry(
    repo: &BinRepo,
    base_uri: &str,
    package: &PackageEntry,
    pkgdir: &Path,
) -> Result<PathBuf, BinRepoError> {
    let relative = safe_relative_path(package.path()?)?;
    let destination = destination_path(pkgdir, &relative, package.path()?)?;
    match read_optional_regular_file_bounded(&destination, package.size()?) {
        Ok(Some(existing)) if package.verify(&existing).is_ok() => {
            return Ok(destination);
        }
        Err(error @ BinRepoError::UnsafePath(_)) => return Err(error),
        _ => {}
    }
    let http_resumable = repo.fetch_command.is_none()
        && (base_uri.starts_with("http://") || base_uri.starts_with("https://"));
    let custom_resumable = repo.fetch_command.is_some()
        && repo.resume_command.is_some()
        && local_uri_root(base_uri)?.is_none();
    let (bytes, partial) = if http_resumable {
        let url = joined_uri(base_uri, package.path()?);
        let partial = partial_path(&destination, package);
        (
            download_http_resumable(&url, package.size()?, &partial)?,
            Some(partial),
        )
    } else if custom_resumable {
        let uri = joined_uri(base_uri, package.path()?);
        let partial = partial_path(&destination, package);
        (
            download_custom_resumable(
                repo,
                &uri,
                package.size()?,
                &partial,
                destination.file_name().unwrap(),
            )?,
            Some(partial),
        )
    } else {
        (
            read_uri(repo, base_uri, package.path()?, package.size()?)?,
            None,
        )
    };
    // BinpkgFetcher then BinpkgVerifier check the file against the index
    // (size and digests); its signature is Binpkg._unpack_metadata's to
    // check (gpkg._verify_binpkg), after the fetched file is in place.
    if let Err(err) = package.verify(&bytes) {
        if let Some(partial) = &partial {
            let keep_partial = matches!(
                &err,
                BinRepoError::SizeMismatch { expected, actual } if actual < expected
            );
            if !keep_partial {
                let _ = remove_file_checked(partial);
            }
        }
        return Err(err);
    }
    if let Some(partial) = partial {
        let partial = checked_file_path(&partial, false)?;
        let destination = checked_file_path(&destination, false)?;
        std::fs::rename(&partial, &destination)
            .map_err(|err| BinRepoError::Io(format!("{}: {err}", destination.display())))?;
    } else {
        write_atomic(&destination, &bytes)?;
    }
    Ok(destination)
}

fn destination_path(
    pkgdir: &Path,
    relative: &Path,
    display_path: &str,
) -> Result<PathBuf, BinRepoError> {
    let pkgdir = ensure_directory_no_symlinks(pkgdir)?;
    let destination = pkgdir.join(relative);
    let parent = destination.parent().unwrap_or(&pkgdir);
    let canonical_parent = ensure_directory_below(&pkgdir, parent)?;
    if !canonical_parent.starts_with(&pkgdir) {
        return Err(BinRepoError::UnsafePath(display_path.to_string()));
    }
    checked_file_below(
        &pkgdir,
        &canonical_parent.join(destination.file_name().unwrap()),
        false,
    )
}

fn read_uri(
    repo: &BinRepo,
    base_uri: &str,
    relative: &str,
    limit: u64,
) -> Result<Vec<u8>, BinRepoError> {
    let relative_path = safe_relative_path(relative)?;
    // A local binhost (scheme "" or "file") is read directly whatever the
    // fetch command: bintree._populate_remote_repo opens its Packages file
    // (bintree.py:1544-1554) and BinpkgFetcher copies its packages with a
    // FileCopier (BinpkgFetcher.py:101-121); FETCHCOMMAND only runs for
    // other schemes.
    if let Some(local_root) = local_uri_root(base_uri)? {
        let root = std::fs::canonicalize(&local_root)
            .map_err(|err| BinRepoError::Io(format!("{base_uri}: {err}")))?;
        let source = std::fs::canonicalize(root.join(&relative_path)).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                BinRepoError::NotFound(relative.to_string())
            } else {
                BinRepoError::Io(format!("{relative}: {err}"))
            }
        })?;
        if !source.starts_with(&root) || !source.is_file() {
            return Err(BinRepoError::UnsafePath(relative.to_string()));
        }
        return read_file_bounded(&source, limit);
    }
    if let Some(command) = &repo.fetch_command {
        return run_custom_fetch(command, &joined_uri(base_uri, relative), limit);
    }
    if base_uri.starts_with("http://") || base_uri.starts_with("https://") {
        return download_http(&joined_uri(base_uri, relative), limit);
    }
    Err(BinRepoError::UnsupportedUri(base_uri.to_string()))
}

/// The directory of a binhost URI whose scheme is "" or "file"
/// (`urlparse(uri).scheme in ("", "file")`), else None.
fn local_uri_root(base_uri: &str) -> Result<Option<PathBuf>, BinRepoError> {
    if base_uri.starts_with("file://") {
        Ok(Some(file_uri_path(base_uri)?))
    } else if uri_scheme(base_uri).is_none() {
        Ok(Some(PathBuf::from(base_uri)))
    } else {
        Ok(None)
    }
}

fn joined_uri(base_uri: &str, relative: &str) -> String {
    if uri_scheme(base_uri).is_none() {
        return Path::new(base_uri)
            .join(relative)
            .to_string_lossy()
            .into_owned();
    }
    format!(
        "{}/{}",
        base_uri.trim_end_matches('/'),
        percent_encode_path(relative)
    )
}

fn partial_path(destination: &Path, package: &PackageEntry) -> PathBuf {
    let filename = destination.file_name().unwrap().to_string_lossy();
    let identity = ["BLAKE2B", "SHA512", "SHA256", "SHA1", "MD5"]
        .into_iter()
        .find_map(|algorithm| package.get(algorithm))
        .unwrap_or_else(|| package.get("SIZE").unwrap_or("unknown"));
    let tag = crate::manifest::checksum_str(identity.as_bytes(), "MD5").unwrap();
    destination.with_file_name(format!(".{filename}.diverge-part-{tag}"))
}

fn run_custom_fetch(template: &[String], uri: &str, limit: u64) -> Result<Vec<u8>, BinRepoError> {
    let output_dir = "/proc/self/fd";
    let output_file = "1";
    if !Path::new(output_dir).is_dir() {
        return Err(BinRepoError::UnsupportedUri(
            "fixed-argv fetchcommand output requires /proc/self/fd".to_string(),
        ));
    }
    let arguments = transfer_arguments(template, uri, output_dir, output_file);
    let mut command = Command::new(&template[0]);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let piped = crate::runtime::block_on(crate::executor::spawn::pipe_through(command, &[], limit))
        .map_err(|err| BinRepoError::DownloadFailed(format!("{}: {err}", template[0])))?;
    piped
        .read
        .map_err(|err| BinRepoError::DownloadFailed(err.to_string()))?;
    let status = piped
        .status
        .map_err(|err| BinRepoError::DownloadFailed(err.to_string()))?;
    if piped.over_limit {
        return Err(BinRepoError::DownloadTooLarge { limit });
    }
    let bytes = piped.stdout;
    if !status.success() {
        return Err(BinRepoError::DownloadFailed(format!(
            "{} exited with {status}",
            template[0]
        )));
    }
    Ok(bytes)
}

fn download_custom_resumable(
    repo: &BinRepo,
    uri: &str,
    limit: u64,
    partial: &Path,
    output_filename: &std::ffi::OsStr,
) -> Result<Vec<u8>, BinRepoError> {
    let existing = match read_optional_regular_file_bounded(partial, limit) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => Vec::new(),
        Err(BinRepoError::DownloadTooLarge { .. }) => {
            let _ = remove_file_checked(partial);
            Vec::new()
        }
        Err(err) => return Err(err),
    };
    if existing.len() as u64 == limit {
        return Ok(existing);
    }
    let template = if existing.is_empty() {
        repo.fetch_command.as_deref()
    } else {
        repo.resume_command.as_deref()
    }
    .ok_or_else(|| BinRepoError::UnsupportedUri(repo.sync_uri.clone()))?;
    let parent = partial.parent().unwrap();
    let staging = StagingDirectory::create(parent)?;
    let output = staging.path.join(output_filename);
    if !existing.is_empty() {
        std::fs::write(&output, &existing)
            .map_err(|err| BinRepoError::Io(format!("{}: {err}", output.display())))?;
    }
    let arguments = transfer_arguments(
        template,
        uri,
        &staging.path.to_string_lossy(),
        &output_filename.to_string_lossy(),
    );
    let mut command = Command::new(&template[0]);
    command
        .args(arguments)
        .current_dir(&staging.path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = crate::runtime::block_on(crate::executor::spawn::status(command))
        .map_err(|err| BinRepoError::DownloadFailed(format!("{}: {err}", template[0])))?;
    let bytes = read_optional_regular_file_bounded(&output, limit)?;
    if let Some(bytes) = bytes.as_ref().filter(|bytes| !bytes.is_empty()) {
        write_atomic(partial, bytes)?;
    }
    if !status.success() {
        return Err(BinRepoError::DownloadFailed(format!(
            "{} exited with {status}",
            template[0]
        )));
    }
    bytes.ok_or_else(|| {
        BinRepoError::DownloadFailed(format!(
            "{} did not create {}",
            template[0],
            output.display()
        ))
    })
}

fn transfer_arguments(
    template: &[String],
    uri: &str,
    output_dir: &str,
    output_file: &str,
) -> Vec<String> {
    template
        .iter()
        .skip(1)
        .map(|argument| {
            argument
                .replace("${URI}", uri)
                .replace("${DISTDIR}", output_dir)
                .replace("${FILE}", output_file)
        })
        .collect()
}

struct StagingDirectory {
    path: PathBuf,
}

impl StagingDirectory {
    fn create(parent: &Path) -> Result<Self, BinRepoError> {
        let parent = existing_directory_no_symlinks(parent)?;
        for counter in 0..1000 {
            let path = parent.join(format!(".diverge-fetch-{}-{counter}", std::process::id()));
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(BinRepoError::Io(format!("{}: {err}", path.display()))),
            }
        }
        Err(BinRepoError::Io(format!(
            "could not allocate fetch staging directory below {}",
            parent.display()
        )))
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn read_file_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, BinRepoError> {
    let file = std::fs::File::open(path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    read_open_file_bounded(file, path, limit)
}

fn read_open_file_bounded(
    mut file: std::fs::File,
    path: &Path,
    limit: u64,
) -> Result<Vec<u8>, BinRepoError> {
    let metadata = file
        .metadata()
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    if !metadata.file_type().is_file() {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    if metadata.len() > limit {
        return Err(BinRepoError::DownloadTooLarge { limit });
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    if bytes.len() as u64 > limit {
        return Err(BinRepoError::DownloadTooLarge { limit });
    }
    Ok(bytes)
}

fn read_optional_regular_file_bounded(
    path: &Path,
    limit: u64,
) -> Result<Option<Vec<u8>>, BinRepoError> {
    let initial = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(BinRepoError::Io(format!("{}: {err}", path.display()))),
    };
    if !initial.file_type().is_file() {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    let path = checked_file_path(path, false)?;
    let path_metadata = std::fs::symlink_metadata(&path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    let file = std::fs::File::open(&path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    let file_metadata = file
        .metadata()
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))?;
    if !same_file(&path_metadata, &file_metadata) {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    read_open_file_bounded(file, &path, limit).map(Some)
}

fn same_modified_time(left: &Path, right: &Path) -> Result<bool, BinRepoError> {
    let modified = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))
    };
    Ok(modified(left)? == modified(right)?)
}

fn synchronize_modified_time(source: &Path, destination: &Path) -> Result<(), BinRepoError> {
    let source = checked_file_path(source, false)?;
    let destination = checked_file_path(destination, false)?;
    let modified = std::fs::metadata(&source)
        .and_then(|metadata| metadata.modified())
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", source.display())))?;
    std::fs::File::options()
        .write(true)
        .open(&destination)
        .and_then(|file| file.set_modified(modified))
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", destination.display())))
}

fn set_modified_time(path: &Path, timestamp: u64) -> Result<(), BinRepoError> {
    let path = checked_file_path(path, false)?;
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_modified(UNIX_EPOCH + Duration::from_secs(timestamp)))
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))
}

fn download_http(url: &str, limit: u64) -> Result<Vec<u8>, BinRepoError> {
    let response = curl_http(url, limit, None, None, None, None)?;
    validate_http_response(url, &response)?;
    Ok(response.bytes)
}

struct HttpResponse {
    bytes: Vec<u8>,
    status: Option<u16>,
    content_range: Option<String>,
    validators: HttpValidators,
    process_status: std::process::ExitStatus,
    /// The index header a [`IndexHeaderProbe`] stopped the transfer at,
    /// keeping the cached index; `bytes` is then incomplete.
    index_header: Option<String>,
}

fn curl_http(
    url: &str,
    limit: u64,
    offset: Option<u64>,
    validators: Option<&HttpValidators>,
    if_modified_since: Option<u64>,
    header_probe: Option<&IndexHeaderProbe>,
) -> Result<HttpResponse, BinRepoError> {
    const MAX_RESPONSE_METADATA: u64 = 256 * 1024;
    let limit_arg = limit.to_string();
    let mut command = Command::new("curl");
    command.args([
        "--silent",
        "--fail",
        "--location",
        "--max-redirs",
        "5",
        "--proto",
        "=http,https",
        "--proto-redir",
        "=http,https",
        "--connect-timeout",
        "15",
        "--max-time",
        "300",
        "--max-filesize",
        &limit_arg,
        "--dump-header",
        "/proc/self/fd/2",
        "--write-out",
        "%{stderr}\nDIVERGE_HTTP_STATUS:%{http_code}\n",
    ]);
    let range;
    if let Some(offset) = offset {
        range = format!("{offset}-");
        command.args(["--range", &range]);
    }
    let etag_header;
    if let Some(etag) = validators.and_then(|validators| validators.etag.as_deref()) {
        etag_header = format!("If-None-Match: {etag}");
        command.args(["--header", &etag_header]);
    }
    let last_modified_header;
    let has_last_modified = if let Some(last_modified) =
        validators.and_then(|validators| validators.last_modified.as_deref())
    {
        last_modified_header = format!("If-Modified-Since: {last_modified}");
        command.args(["--header", &last_modified_header]);
        true
    } else {
        false
    };
    // _urlopen.urlopen's If-Modified-Since: timestamp_to_http, the time
    // TIMESTAMP_TOLERANCE (5) seconds after the cached TIMESTAMP
    // (util/_urlopen.py:11-13, 48-49, 66-69).
    let if_modified_since_header;
    if let Some(timestamp) = if_modified_since.filter(|_| !has_last_modified) {
        if_modified_since_header = format!(
            "If-Modified-Since: {}",
            timestamp_to_http_date(timestamp.saturating_add(5))
        );
        command.args(["--header", &if_modified_since_header]);
    }
    command
        .arg(url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (bytes, response_metadata, stdout_result, stderr_result, status) =
        crate::runtime::block_on(async {
            let mut child = {
                let _runtime = crate::runtime::handle().enter();
                tokio::process::Command::from(command).spawn()
            }
            .map_err(|err| BinRepoError::DownloadFailed(format!("curl: {err}")))?;
            let stdout = child.stdout.take().unwrap();
            let stderr = child.stderr.take().unwrap();
            // The response headers, which curl writes (and flushes) before
            // the body; a header probe reads them while the body arrives.
            let metadata = std::cell::RefCell::new(Vec::new());
            let read_stdout = async {
                let mut bytes = Vec::new();
                let mut stdout = stdout.take(limit + 1);
                let mut probe_at = INDEX_HEADER_PROBE_START;
                let result = loop {
                    match stdout.read_buf(&mut bytes).await {
                        Ok(0) => break Ok(None),
                        Ok(_) => {}
                        Err(err) => break Err(err),
                    }
                    let Some(probe) = header_probe.filter(|_| bytes.len() >= probe_at) else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&metadata.borrow()).into_owned();
                    // The header log is read beside the body: probe once
                    // the final response's headers are all in.
                    if !final_response_headers_read(&headers) {
                        continue;
                    }
                    probe_at = bytes.len().saturating_mul(4);
                    if let Some(header) = probe.cached_index_kept(&headers, &bytes).await {
                        let _ = child.start_kill();
                        break Ok(Some(header));
                    }
                };
                (bytes, result)
            };
            let read_stderr = async {
                let mut stderr = stderr.take(MAX_RESPONSE_METADATA + 1);
                let mut chunk = [0; 8192];
                loop {
                    match stderr.read(&mut chunk).await {
                        Ok(0) => break Ok(()),
                        Ok(read) => metadata.borrow_mut().extend_from_slice(&chunk[..read]),
                        Err(err) => break Err(err),
                    }
                }
            };
            let ((bytes, stdout_result), stderr_result) =
                crate::runtime::join(read_stdout, read_stderr).await;
            let status = child.wait().await;
            Ok((
                bytes,
                metadata.into_inner(),
                stdout_result,
                stderr_result,
                status,
            ))
        })?;
    let index_header =
        stdout_result.map_err(|err| BinRepoError::DownloadFailed(err.to_string()))?;
    stderr_result.map_err(|err| BinRepoError::DownloadFailed(err.to_string()))?;
    let status = status.map_err(|err| BinRepoError::DownloadFailed(err.to_string()))?;
    if index_header.is_none() && (bytes.len() as u64 > limit || status.code() == Some(63)) {
        return Err(BinRepoError::DownloadTooLarge { limit });
    }
    if response_metadata.len() as u64 > MAX_RESPONSE_METADATA {
        return Err(BinRepoError::DownloadFailed(
            "HTTP response metadata is too large".to_string(),
        ));
    }
    let response_metadata = String::from_utf8_lossy(&response_metadata);
    // A probed transfer was stopped before curl wrote its status line.
    let http_status = if index_header.is_some() {
        final_http_status(&response_metadata)
    } else {
        response_metadata.lines().rev().find_map(|line| {
            line.trim()
                .strip_prefix("DIVERGE_HTTP_STATUS:")?
                .parse::<u16>()
                .ok()
        })
    };
    let content_range = http_header(&response_metadata, "Content-Range");
    let validators = HttpValidators {
        etag: http_header(&response_metadata, "ETag")
            .as_deref()
            .and_then(valid_http_validator),
        last_modified: http_header(&response_metadata, "Last-Modified")
            .as_deref()
            .and_then(valid_http_validator),
    };
    Ok(HttpResponse {
        bytes,
        status: http_status,
        content_range,
        validators,
        process_status: status,
        index_header,
    })
}

/// Whether a `--dump-header` log holds the whole header block of a final
/// (not redirected) response.
fn final_response_headers_read(headers: &str) -> bool {
    (headers.ends_with("\r\n\r\n") || headers.ends_with("\n\n"))
        && final_http_status(headers).is_some_and(|status| !(300..400).contains(&status))
}

/// The status of the last response in a `--dump-header` log (redirects
/// come first).
fn final_http_status(headers: &str) -> Option<u16> {
    headers.lines().rev().find_map(|line| {
        line.trim_start()
            .strip_prefix("HTTP/")?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    })
}

fn http_header(headers: &str, wanted: &str) -> Option<String> {
    let lines = headers.lines().collect::<Vec<_>>();
    let response_start = lines
        .iter()
        .rposition(|line| line.trim_start().starts_with("HTTP/"))?;
    lines[response_start + 1..]
        .iter()
        .take_while(|line| !line.trim().is_empty())
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case(wanted)
                .then(|| value.trim().to_string())
        })
}

fn validate_http_response(url: &str, response: &HttpResponse) -> Result<(), BinRepoError> {
    if response.status == Some(404) {
        return Err(BinRepoError::NotFound(redact_url(url)));
    }
    if !response.process_status.success()
        || !response
            .status
            .is_some_and(|status| (200..300).contains(&status))
    {
        return Err(BinRepoError::DownloadFailed(format!(
            "{}: HTTP {} ({status})",
            redact_url(url),
            response
                .status
                .map(|status| status.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            status = response.process_status,
        )));
    }
    Ok(())
}

fn download_http_resumable(url: &str, limit: u64, partial: &Path) -> Result<Vec<u8>, BinRepoError> {
    let existing = match read_optional_regular_file_bounded(partial, limit) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => Vec::new(),
        Err(BinRepoError::DownloadTooLarge { .. }) => {
            let _ = remove_file_checked(partial);
            Vec::new()
        }
        Err(err) => return Err(err),
    };
    if existing.len() as u64 == limit {
        return Ok(existing);
    }
    let offset = (!existing.is_empty()).then_some(existing.len() as u64);
    let response = curl_http(url, limit, offset, None, None, None)?;
    if response.status == Some(404) {
        return Err(BinRepoError::NotFound(redact_url(url)));
    }
    if let (Some(offset), Some(206)) = (offset, response.status)
        && !valid_content_range(&response, offset, limit)
    {
        let _ = remove_file_checked(partial);
        return Err(BinRepoError::DownloadFailed(format!(
            "{} returned an invalid Content-Range",
            redact_url(url)
        )));
    }
    let combined = match (offset, response.status) {
        (Some(_), Some(206)) => {
            if existing.len().saturating_add(response.bytes.len()) as u64 > limit {
                let _ = remove_file_checked(partial);
                return Err(BinRepoError::DownloadTooLarge { limit });
            }
            let mut combined = existing;
            combined.extend_from_slice(&response.bytes);
            combined
        }
        (_, Some(status)) if (200..300).contains(&status) => response.bytes.clone(),
        _ => Vec::new(),
    };
    if !combined.is_empty() {
        write_atomic(partial, &combined)?;
    }
    validate_http_response(url, &response)?;
    read_file_bounded(partial, limit)
}

fn valid_content_range(response: &HttpResponse, offset: u64, total: u64) -> bool {
    let Some(value) = response
        .content_range
        .as_deref()
        .and_then(|value| value.strip_prefix("bytes "))
    else {
        return false;
    };
    let Some((range, declared_total)) = value.split_once('/') else {
        return false;
    };
    let Some((start, end)) = range.split_once('-') else {
        return false;
    };
    let (Ok(start), Ok(end), Ok(declared_total)) = (
        start.parse::<u64>(),
        end.parse::<u64>(),
        declared_total.parse::<u64>(),
    ) else {
        return false;
    };
    let Some(span) = end.checked_sub(start).and_then(|span| span.checked_add(1)) else {
        return false;
    };
    start == offset
        && end < total
        && declared_total == total
        && response.bytes.len() as u64 <= span
        && (!response.process_status.success() || response.bytes.len() as u64 == span)
}

fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let Some((_, host)) = authority.rsplit_once('@') else {
        return url.to_string();
    };
    format!("{scheme}://***@{host}{path}")
}

fn gunzip(bytes: &[u8], limit: u64) -> Result<Vec<u8>, BinRepoError> {
    let mut command = Command::new("gzip");
    command
        .args(["-d", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let piped =
        crate::runtime::block_on(crate::executor::spawn::pipe_through(command, bytes, limit))
            .map_err(|err| BinRepoError::Io(format!("gzip: {err}")))?;
    if piped.over_limit {
        return Err(BinRepoError::DownloadTooLarge { limit });
    }
    piped
        .read
        .map_err(|err| BinRepoError::Io(format!("gzip: {err}")))?;
    piped
        .write
        .map_err(|err| BinRepoError::Io(format!("gzip: {err}")))?;
    let status = piped
        .status
        .map_err(|err| BinRepoError::Io(format!("gzip: {err}")))?;
    if !status.success() {
        return Err(BinRepoError::Io(format!("gzip exited with {status}")));
    }
    Ok(piped.stdout)
}

fn gzip_bytes(bytes: &[u8]) -> Result<Vec<u8>, BinRepoError> {
    let mut command = Command::new("gzip");
    command
        .args(["-n", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let piped = crate::runtime::block_on(crate::executor::spawn::pipe_through(
        command,
        bytes,
        u64::MAX,
    ))
    .map_err(|err| BinRepoError::Io(format!("gzip: {err}")))?;
    piped
        .write
        .map_err(|err| BinRepoError::Io(format!("gzip: {err}")))?;
    let status = piped
        .read
        .and(piped.status)
        .map_err(|err| BinRepoError::Io(format!("gzip: {err}")))?;
    if !status.success() {
        return Err(BinRepoError::Io(format!("gzip exited with {status}")));
    }
    Ok(piped.stdout)
}

fn percent_encode_path(path: &str) -> String {
    let mut encoded = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn ensure_directory_no_symlinks(path: &Path) -> Result<PathBuf, BinRepoError> {
    directory_no_symlinks(path, true)
}

fn existing_directory_no_symlinks(path: &Path) -> Result<PathBuf, BinRepoError> {
    directory_no_symlinks(path, false)
}

fn directory_no_symlinks(path: &Path, create: bool) -> Result<PathBuf, BinRepoError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| BinRepoError::Io(err.to_string()))?
            .join(path)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::RootDir | std::path::Component::Normal(_) => {
                current.push(component.as_os_str());
            }
            std::path::Component::CurDir => continue,
            std::path::Component::ParentDir | std::path::Component::Prefix(_) => {
                return Err(BinRepoError::UnsafePath(path.display().to_string()));
            }
        }
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(err) if create && err.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => {
                        return Err(BinRepoError::Io(format!("{}: {err}", current.display())));
                    }
                }
                std::fs::symlink_metadata(&current)
                    .map_err(|err| BinRepoError::Io(format!("{}: {err}", current.display())))?
            }
            Err(err) => {
                return Err(BinRepoError::Io(format!("{}: {err}", current.display())));
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(BinRepoError::UnsafePath(current.display().to_string()));
        }
    }
    let canonical = std::fs::canonicalize(&current)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", current.display())))?;
    if canonical != current {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    Ok(canonical)
}

fn ensure_directory_below(root: &Path, path: &Path) -> Result<PathBuf, BinRepoError> {
    if !path.starts_with(root) {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    let path = ensure_directory_no_symlinks(path)?;
    if !path.starts_with(root) {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    Ok(path)
}

fn checked_file_path(path: &Path, create_parent: bool) -> Result<PathBuf, BinRepoError> {
    let filename = path
        .file_name()
        .ok_or_else(|| BinRepoError::UnsafePath(path.display().to_string()))?;
    let parent = path
        .parent()
        .ok_or_else(|| BinRepoError::UnsafePath(path.display().to_string()))?;
    let parent = if create_parent {
        ensure_directory_no_symlinks(parent)?
    } else {
        existing_directory_no_symlinks(parent)?
    };
    let path = parent.join(filename);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            Err(BinRepoError::UnsafePath(path.display().to_string()))
        }
        Ok(_) => Ok(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(path),
        Err(err) => Err(BinRepoError::Io(format!("{}: {err}", path.display()))),
    }
}

fn checked_file_below(
    root: &Path,
    path: &Path,
    create_parent: bool,
) -> Result<PathBuf, BinRepoError> {
    if !path.starts_with(root) {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    let path = checked_file_path(path, create_parent)?;
    if !path.starts_with(root) {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    Ok(path)
}

fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    left.file_type().is_file()
        && right.file_type().is_file()
        && left.dev() == right.dev()
        && left.ino() == right.ino()
}

fn remove_file_checked(path: &Path) -> Result<(), BinRepoError> {
    let path = match std::fs::symlink_metadata(path) {
        Ok(_) => checked_file_path(path, false)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(BinRepoError::Io(format!("{}: {err}", path.display()))),
    };
    std::fs::remove_file(&path)
        .map_err(|err| BinRepoError::Io(format!("{}: {err}", path.display())))
}

fn remove_file_below(root: &Path, path: &Path) -> Result<(), BinRepoError> {
    if !path.starts_with(root) {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    remove_file_checked(path)
}

fn write_atomic_below(root: &Path, path: &Path, bytes: &[u8]) -> Result<(), BinRepoError> {
    if !path.starts_with(root) {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    write_atomic(path, bytes)
}

fn safe_relative_path(path: &str) -> Result<PathBuf, BinRepoError> {
    let path = Path::new(path);
    if path.is_absolute()
        || path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(BinRepoError::UnsafePath(path.display().to_string()));
    }
    Ok(path.to_path_buf())
}

fn file_uri_path(uri: &str) -> Result<PathBuf, BinRepoError> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| BinRepoError::UnsupportedUri(uri.to_string()))?;
    let path = if let Some(path) = rest.strip_prefix("localhost/") {
        format!("/{path}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        return Err(BinRepoError::UnsupportedUri(uri.to_string()));
    };
    percent_decode(&path).map(PathBuf::from)
}

fn percent_decode(value: &str) -> Result<String, BinRepoError> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let digits = bytes
                .get(index + 1..index + 3)
                .ok_or_else(|| BinRepoError::UnsupportedUri(value.to_string()))?;
            let text = std::str::from_utf8(digits)
                .map_err(|_| BinRepoError::UnsupportedUri(value.to_string()))?;
            decoded.push(
                u8::from_str_radix(text, 16)
                    .map_err(|_| BinRepoError::UnsupportedUri(value.to_string()))?,
            );
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| BinRepoError::UnsupportedUri(value.to_string()))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), BinRepoError> {
    let path = checked_file_path(path, true)?;
    let parent = path.parent().unwrap();
    let filename = path.file_name().unwrap().to_string_lossy();
    for counter in 0..1000 {
        let temporary = parent.join(format!(
            ".{filename}.diverge-part-{}-{counter}",
            std::process::id()
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(BinRepoError::Io(format!("{}: {err}", temporary.display())));
            }
        };
        let result = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| std::fs::rename(&temporary, &path));
        if let Err(err) = result {
            let _ = std::fs::remove_file(&temporary);
            return Err(BinRepoError::Io(format!("{}: {err}", path.display())));
        }
        return Ok(());
    }
    Err(BinRepoError::Io(format!(
        "could not allocate temporary file beside {}",
        path.display()
    )))
}
