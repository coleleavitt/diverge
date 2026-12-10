//! In-memory package database views, ported from Portage's `dbapi`.
//!
//! [`PackageDb`] is the shared package-store abstraction the resolver queries:
//! an ordered set of packages, each a `category/package-version` plus metadata
//! (`SLOT`, `IUSE`, `USE`, `repository`, `KEYWORDS`, `EAPI`, dependency
//! strings). It reproduces the observable behavior of `fakedbapi`: `cpv_all`
//! lists known packages, `match` filters by atom via [`crate::matching`], and
//! `aux_get` reads metadata keys.
//!
//! The same type backs the ebuild tree (available packages), the binary tree,
//! and the installed `vartree` view; callers tag each store with its
//! [`DbKind`]. Filesystem-backed loaders live in [`crate::repository`].
//!
//! Reference:
//! - `research/portage/lib/portage/dbapi/__init__.py`
//! - `research/portage/lib/portage/dbapi/virtual.py` (`fakedbapi`)
//! - `research/portage/lib/portage/tests/dbapi/test_fakedbapi.py`

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::num::NonZeroU64;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::atom::Atom;
use crate::dep::{DepError, SonameAtom, parse_soname_deps};
use crate::matching::{Candidate as MatchCandidate, candidate_matches, match_from_list};
use crate::version::{cpv_cmp, split_cpv};

/// Maximum accepted size of one repository metadata-cache entry.
pub const MAX_PORTDB_CACHE_ENTRY_BYTES: u64 = 1024 * 1024;

const MAX_LAYOUT_CONF_BYTES: u64 = 64 * 1024;
const MAX_CACHE_FIELDS: usize = 256;
const PMS_AUX_KEYS: &[&str] = &[
    "DEPEND",
    "RDEPEND",
    "SLOT",
    "SRC_URI",
    "RESTRICT",
    "HOMEPAGE",
    "LICENSE",
    "DESCRIPTION",
    "KEYWORDS",
    "IDEPEND",
    "INHERITED",
    "IUSE",
    "REQUIRED_USE",
    "PDEPEND",
    "BDEPEND",
    "EAPI",
    "PROPERTIES",
    "DEFINED_PHASES",
];

/// Which package store a [`PackageDb`] represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DbKind {
    /// Ebuilds available in a repository (the "porttree").
    Ebuild,
    /// Binary packages (the "bintree").
    Binary,
    /// Installed packages (the "vartree", `/var/db/pkg`).
    Installed,
    /// A CPV-only compatibility entry whose source has not been classified.
    Legacy,
}

/// Which root a resolver candidate belongs to when target and running roots differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RootRole {
    Running,
    Target,
}

/// Stable identity for one package candidate.
///
/// Repository and root are part of identity even when the CPV is equal. A
/// `BUILD_ID` distinguishes binary package instances without changing the CPV.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageIdentity {
    pub cpv: String,
    pub repository: Option<String>,
    pub root: RootRole,
    pub source: DbKind,
    pub build_id: Option<NonZeroU64>,
}

impl PackageIdentity {
    pub fn new(
        cpv: impl Into<String>,
        repository: impl Into<String>,
        root: RootRole,
        source: DbKind,
    ) -> Self {
        Self {
            cpv: cpv.into(),
            repository: Some(repository.into()),
            root,
            source,
            build_id: None,
        }
    }

    /// Adds the binary package instance identifier to this identity.
    pub fn with_build_id(mut self, build_id: NonZeroU64) -> Self {
        self.build_id = Some(build_id);
        self
    }

    fn legacy(cpv: String, repository: Option<String>) -> Self {
        Self {
            cpv,
            repository,
            root: RootRole::Running,
            source: DbKind::Legacy,
            build_id: None,
        }
    }
}

/// Options that affect binary-package tree population.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinaryTreePopulateOptions {
    pub getbinpkgs: bool,
    pub getbinpkg_refresh: bool,
    pub pretend: bool,
    pub verbose: bool,
    pub getbinpkg_exclude: Option<Vec<String>>,
    pub getbinpkg_include: Option<Vec<String>>,
}

/// Remote-population parameters forwarded by [`BinaryPackageTree::populate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePopulateRequest {
    pub refresh: bool,
    pub pretend: bool,
    pub verbose: bool,
    pub exclude: Option<Vec<String>>,
    pub include: Option<Vec<String>>,
}

/// A non-fatal binary-tree population diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryTreeWarning {
    MissingBinrepo,
}

impl std::fmt::Display for BinaryTreeWarning {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingBinrepo => formatter.write_str(
                "!!! binrepos.conf is missing (or PORTAGE_BINHOST is unset), but use is requested.\n",
            ),
        }
    }
}

/// Observable result of one binary-tree population pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinaryTreePopulateReport {
    pub local_passes: usize,
    pub additional_repositories: usize,
    pub remote: Option<RemotePopulateRequest>,
    pub trust_helper_required: bool,
    pub warnings: Vec<BinaryTreeWarning>,
}

/// Binary-package database population state.
///
/// The filesystem and network adapters stay outside this type. Callers supply
/// the stores obtained by each adapter, including an optional second local
/// read performed after index locking. This keeps the Portage-observable
/// ordering without reproducing its Python object graph.
#[derive(Debug, Clone)]
pub struct BinaryPackageTree {
    pkgdir: PathBuf,
    db: PackageDb,
    multi_instance: bool,
    request_signature: bool,
    populated: bool,
}

impl BinaryPackageTree {
    /// Creates a binary tree. The required path and feature set are explicit
    /// Rust arguments rather than Portage's optional legacy constructor slots.
    pub fn new<I, S>(pkgdir: impl AsRef<Path>, features: I) -> io::Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let pkgdir = pkgdir.as_ref();
        if pkgdir.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pkgdir parameter is required",
            ));
        }
        let pkgdir = if pkgdir.is_absolute() {
            pkgdir.to_path_buf()
        } else {
            std::env::current_dir()?.join(pkgdir)
        };
        let mut multi_instance = false;
        let mut request_signature = false;
        for feature in features {
            match feature.as_ref() {
                "binpkg-multi-instance" => multi_instance = true,
                "binpkg-request-signature" => request_signature = true,
                _ => {}
            }
        }
        Ok(Self {
            pkgdir,
            db: PackageDb::new(),
            multi_instance,
            request_signature,
            populated: false,
        })
    }

    pub fn pkgdir(&self) -> &Path {
        &self.pkgdir
    }

    pub fn db(&self) -> &PackageDb {
        &self.db
    }

    pub fn multi_instance(&self) -> bool {
        self.multi_instance
    }

    pub fn is_populated(&self) -> bool {
        self.populated
    }

    /// Rebuilds the binary database in Portage population order.
    ///
    /// `local_after_lock` is the second local index read used when the first
    /// pass detects an index update. It replaces the first snapshot so removed
    /// packages cannot survive a concurrent reindex.
    pub fn populate(
        &mut self,
        local: &PackageDb,
        local_after_lock: Option<&PackageDb>,
        additional: &[&PackageDb],
        remote: Option<&PackageDb>,
        options: &BinaryTreePopulateOptions,
    ) -> BinaryTreePopulateReport {
        let local = local_after_lock.unwrap_or(local);
        self.db = local.clone();
        for repository in additional {
            self.db.merge_from(repository);
        }

        let mut report = BinaryTreePopulateReport {
            local_passes: usize::from(local_after_lock.is_some()) + 1,
            additional_repositories: additional.len(),
            ..BinaryTreePopulateReport::default()
        };
        if options.getbinpkgs {
            if let Some(remote) = remote {
                self.db.merge_from(remote);
                report.remote = Some(RemotePopulateRequest {
                    refresh: options.getbinpkg_refresh,
                    pretend: options.pretend,
                    verbose: options.verbose,
                    exclude: options.getbinpkg_exclude.clone(),
                    include: options.getbinpkg_include.clone(),
                });
                report.trust_helper_required = self.request_signature && !options.pretend;
            } else {
                report.warnings.push(BinaryTreeWarning::MissingBinrepo);
            }
        }

        self.populated = true;
        report
    }
}

/// On-disk format selected for a repository's pre-generated metadata cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortDbCacheFormat {
    Md5Dict,
    Pms,
}

/// Read-only view of a repository's selected pre-generated metadata cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortDbCache {
    repo_root: PathBuf,
    cache_root: PathBuf,
    format: PortDbCacheFormat,
}

impl PortDbCache {
    /// Selects the first supported `cache-formats` entry from `layout.conf`.
    /// Without an explicit setting, an existing md5-dict cache wins over PMS.
    pub fn open(repo_root: impl AsRef<Path>) -> io::Result<Option<Self>> {
        let repo_root = fs::canonicalize(repo_root)?;
        if !fs::metadata(&repo_root)?.is_dir() {
            return Err(invalid_input("repository root is not a directory"));
        }

        let layout = read_bounded_rooted(
            &repo_root,
            &repo_root.join("metadata/layout.conf"),
            MAX_LAYOUT_CONF_BYTES,
        )?;
        let configured = layout
            .as_deref()
            .and_then(configured_cache_formats)
            .filter(|formats| !formats.is_empty());

        let format = if let Some(formats) = configured {
            formats.iter().find_map(|format| match format.as_str() {
                "md5-dict" => Some(PortDbCacheFormat::Md5Dict),
                "pms" => Some(PortDbCacheFormat::Pms),
                _ => None,
            })
        } else if rooted_directory_exists(
            &repo_root,
            &cache_path(&repo_root, PortDbCacheFormat::Md5Dict),
        )? {
            Some(PortDbCacheFormat::Md5Dict)
        } else if rooted_directory_exists(
            &repo_root,
            &cache_path(&repo_root, PortDbCacheFormat::Pms),
        )? {
            Some(PortDbCacheFormat::Pms)
        } else {
            None
        };

        let Some(format) = format else {
            return Ok(None);
        };
        let cache_root = cache_path(&repo_root, format);
        canonical_rooted_directory(&repo_root, &cache_root)?;
        Ok(Some(Self {
            repo_root,
            cache_root,
            format,
        }))
    }

    pub fn format(&self) -> PortDbCacheFormat {
        self.format
    }

    /// Reads one `category/package-version` cache entry.
    pub fn get(&self, cpv: &str) -> io::Result<Option<BTreeMap<String, String>>> {
        let relative = safe_cache_key(cpv)?;
        let Some(cache_root) = canonical_rooted_directory(&self.repo_root, &self.cache_root)?
        else {
            return Ok(None);
        };
        let Some(bytes) = read_bounded_rooted(
            &cache_root,
            &cache_root.join(relative),
            MAX_PORTDB_CACHE_ENTRY_BYTES,
        )?
        else {
            return Ok(None);
        };
        parse_cache_entry(self.format, &bytes).map(Some)
    }
}

/// One package's metadata, mirroring the `aux_get` keys emerge relies on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageMetadata {
    pub slot: Option<String>,
    pub sub_slot: Option<String>,
    pub repo: Option<String>,
    pub eapi: Option<String>,
    /// Flags declared in `IUSE` (with any `+`/`-` default prefix stripped).
    pub iuse: Vec<String>,
    /// Flags currently enabled (`USE`).
    pub use_enabled: Vec<String>,
    /// `KEYWORDS` tokens (e.g. `amd64`, `~x86`).
    pub keywords: Vec<String>,
    /// Raw string metadata used by resolution (`DEPEND`, `LICENSE`, `CHOST`, ...).
    pub deps: BTreeMap<String, String>,
}

/// The metadata key that marks a binary package's metadata (set by
/// [`PackageMetadata::mark_binary`] when a binary candidate is built).
const BINARY_MARKER: &str = "__DIVERGE_BINARY";

impl PackageMetadata {
    /// Whether this is a binary package's metadata.
    pub(crate) fn is_binary(&self) -> bool {
        self.raw(BINARY_MARKER) == Some("1")
    }

    /// Marks this metadata as a binary package's.
    pub(crate) fn mark_binary(&mut self) {
        self.deps.insert(BINARY_MARKER.to_string(), "1".to_string());
    }

    /// Borrows one raw string metadata value.
    pub fn raw(&self, key: &str) -> Option<&str> {
        self.deps.get(key).map(String::as_str)
    }

    /// Reads one `aux_get`-style metadata key into its raw string form.
    pub fn aux(&self, key: &str) -> Option<String> {
        match key {
            "SLOT" => Some(match (&self.slot, &self.sub_slot) {
                (Some(slot), Some(sub)) => format!("{slot}/{sub}"),
                (Some(slot), None) => slot.clone(),
                _ => "0".to_string(),
            }),
            "repository" => self.repo.clone(),
            "EAPI" => Some(self.eapi.clone().unwrap_or_else(|| "0".to_string())),
            "IUSE" => Some(self.iuse.join(" ")),
            "USE" => Some(self.use_enabled.join(" ")),
            "KEYWORDS" => Some(self.keywords.join(" ")),
            other => self.raw(other).map(str::to_string),
        }
    }

    /// The flags `Package.iuse.is_valid_flag` accepts for this package
    /// (implicit ARCH/profile flags aside). For a built package (installed
    /// or binary) Portage's `config._iuse_implicit_cnstr` also counts every
    /// flag recorded in its USE as implicit IUSE, so a USE dependency on
    /// such a flag is judged by USE alone (match_from_list, and the
    /// `atom.unevaluated_atom.use.required` check in depgraph's
    /// `_iter_match_pkgs`/`_select_pkg_highest_available_imp`).
    pub fn valid_iuse(&self, built: bool) -> std::collections::BTreeSet<&str> {
        let mut flags: std::collections::BTreeSet<&str> =
            self.iuse.iter().map(String::as_str).collect();
        if built {
            flags.extend(self.use_enabled.iter().map(String::as_str));
        }
        flags
    }

    /// Tests this package metadata and cpv against an already-parsed atom.
    pub fn matches_atom(&self, cpv: &str, atom: &Atom) -> bool {
        let candidate = MatchCandidate {
            cpv: cpv.to_string(),
            slot: self.slot.clone(),
            sub_slot: self.sub_slot.clone(),
            repo: self.repo.clone(),
            use_enabled: self.use_enabled.iter().cloned().collect(),
            iuse: self.iuse.iter().cloned().collect(),
        };
        !match_from_list(atom, &[candidate]).is_empty()
    }

    /// Parses this built package's `PROVIDES` metadata.
    pub fn provides(&self) -> Result<Vec<SonameAtom>, DepError> {
        self.raw("PROVIDES")
            .map(parse_soname_deps)
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    /// Returns whether this built package provides a SONAME atom.
    pub fn provides_soname(&self, atom: &SonameAtom) -> Result<bool, DepError> {
        Ok(self.provides()?.contains(atom))
    }
}

/// One stored package candidate and its configured repository priority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageCandidate {
    pub identity: PackageIdentity,
    pub metadata: PackageMetadata,
    pub repository_priority: i32,
    matcher: MatchCandidate,
}

impl PackageCandidate {
    pub fn new(
        identity: PackageIdentity,
        mut metadata: PackageMetadata,
        repository_priority: i32,
    ) -> Self {
        metadata.repo.clone_from(&identity.repository);
        let mut candidate = Self {
            identity,
            metadata,
            repository_priority,
            matcher: MatchCandidate::new(String::new()),
        };
        candidate.refresh_matcher();
        candidate
    }

    /// Projects this entry into the [`crate::matching::Candidate`] matcher view.
    fn as_candidate(&self) -> &MatchCandidate {
        &self.matcher
    }

    /// Makes a candidate stored under `identity` consistent with it: the
    /// metadata repo is the identity's repository and the matcher view is
    /// rebuilt. Every stored candidate, ready or loaded lazily, goes
    /// through this.
    fn normalize(&mut self, identity: PackageIdentity) {
        self.identity = identity;
        self.metadata.repo.clone_from(&self.identity.repository);
        self.refresh_matcher();
    }

    fn refresh_matcher(&mut self) {
        let built = matches!(self.identity.source, DbKind::Installed | DbKind::Binary)
            || self.metadata.is_binary();
        let iuse = self
            .metadata
            .valid_iuse(built)
            .into_iter()
            .map(str::to_string)
            .collect();
        self.matcher = MatchCandidate {
            cpv: self.identity.cpv.clone(),
            slot: self.metadata.slot.clone(),
            sub_slot: self.metadata.sub_slot.clone(),
            repo: self.metadata.repo.clone(),
            use_enabled: self.metadata.use_enabled.iter().cloned().collect(),
            iuse,
        };
    }
}

/// An ebuild whose metadata could not be generated. Portage's `aux_get`
/// raises `PortageKeyError` for it (porttree.py `async_aux_get`: the metadata
/// phase failed), so the depgraph never builds a `Package` for it and
/// `get_mask_info` masks it as "corruption".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CorruptMetadata {
    /// What the failed depend phase wrote to stderr: bash's own messages and
    /// the `die` report. Empty when no depend phase ran.
    pub depend_phase_output: String,
}

/// What the depend phases Portage runs during one emerge command print, with
/// its `portdbapi._broken_ebuilds`. Clones share one log, as one emerge
/// process shares one portdbapi and one stderr ([`PackageDb::depend_phase_log`]).
#[derive(Debug, Clone, Default)]
pub struct DependPhaseLog(Arc<Mutex<DependPhaseLogState>>);

#[derive(Debug, Default)]
struct DependPhaseLogState {
    output: String,
    broken_ebuilds: BTreeSet<PackageIdentity>,
}

impl DependPhaseLog {
    /// `portdbapi.async_aux_get` on a corrupt ebuild: the first call runs its
    /// metadata phase, which prints the failure, and adds the ebuild to
    /// `_broken_ebuilds`; every later call raises `PortageKeyError` at once,
    /// printing nothing.
    pub fn aux_get(&self, identity: &PackageIdentity, corrupt: &CorruptMetadata) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.broken_ebuilds.insert(identity.clone()) {
            state.output.push_str(&corrupt.depend_phase_output);
        }
    }

    /// An `EbuildMetadataPhase` run outside `portdbapi` (FakeVartree's
    /// dynamic-deps preload) on a corrupt ebuild: it prints the failure but
    /// leaves `_broken_ebuilds` alone, so a later `aux_get` runs it again.
    pub fn metadata_phase(&self, corrupt: &CorruptMetadata) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .output
            .push_str(&corrupt.depend_phase_output);
    }

    /// Takes what was printed since the last call.
    pub fn take_output(&self) -> String {
        std::mem::take(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner).output)
    }
}

/// A package candidate whose metadata is computed on first use.
///
/// Portage's `portdbapi` lists an ebuild repository's cpvs from the ebuild
/// file names (`cp_list`) and reads an ebuild's metadata only when
/// `aux_get` asks for it, so a run touches the metadata of the packages it
/// visits and nothing else. A lazy candidate keeps that shape: its identity is
/// known up front, and `load` evaluates the metadata once, on the first query
/// that needs it. A load that fails (metadata that cannot be generated) keeps
/// the [`CorruptMetadata`] but leaves the candidate out of every package
/// query, as Portage skips a cpv whose `aux_get` raises; only
/// [`PackageDb::corrupt_matches`] and [`PackageDb::corrupt_ebuild`] see it.
///
/// Lazy candidates made with [`Self::new`] are repository ebuilds; their
/// metadata never carries the built-package `PROVIDES` key, which lets
/// SONAME matching skip them without evaluating them. One made with
/// [`Self::optional`] may be any package, and may turn out not to exist.
pub struct LazyCandidate {
    source: LazySource,
    /// The loaded candidate, shared: a db [`PackageDb::map_metadata`] derives
    /// whose edit leaves it unchanged holds the same allocation.
    cell: OnceLock<Loaded>,
}

/// What a lazy candidate's load found.
enum Loaded {
    Candidate(Arc<PackageCandidate>),
    Corrupt(Arc<CorruptMetadata>),
    /// An optional candidate that does not exist.
    Absent,
}

/// Where a lazy candidate's metadata comes from.
enum LazySource {
    /// Read by its loader (an md5-cache entry or an evaluated ebuild). Boxed:
    /// a mapped candidate, which every resolution makes for each ebuild,
    /// stays small.
    Read(Box<LazyRead>),
    /// Decided by its loader, which may find no package.
    Optional(Box<LazyOptional>),
    /// Another db's lazy candidate with a [`MetadataEdit`] applied, for
    /// [`PackageDb::map_metadata`]: identity and priority are the source's.
    Mapped {
        source: Arc<LazyCandidate>,
        edit: MetadataEdit,
    },
}

struct LazyRead {
    identity: PackageIdentity,
    priority: i32,
    load: Box<dyn Fn() -> Result<PackageCandidate, Arc<CorruptMetadata>> + Send + Sync>,
}

struct LazyOptional {
    identity: PackageIdentity,
    priority: i32,
    load: Box<dyn Fn() -> Option<Arc<PackageCandidate>> + Send + Sync>,
}

/// An edit [`PackageDb::map_metadata`] applies to each candidate's
/// metadata: the edited metadata, or `None` to keep it unchanged (the
/// candidate is then shared, not copied).
pub type MetadataEdit = Arc<dyn Fn(&PackageMetadata) -> Option<PackageMetadata> + Send + Sync>;

impl LazyCandidate {
    /// A candidate for `identity`, from a repository of configured
    /// `priority`, whose metadata `load` computes on demand. The loaded
    /// candidate must carry the same identity.
    pub fn new(
        identity: PackageIdentity,
        priority: i32,
        load: impl Fn() -> Result<PackageCandidate, Arc<CorruptMetadata>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            source: LazySource::Read(Box::new(LazyRead {
                identity,
                priority,
                load: Box::new(load),
            })),
            cell: OnceLock::new(),
        }
    }

    /// A candidate for `identity` that exists only if `load`, run on first
    /// use, returns it (with that identity); `None` leaves it out of every
    /// query, as if it had never been stored.
    pub fn optional(
        identity: PackageIdentity,
        priority: i32,
        load: impl Fn() -> Option<Arc<PackageCandidate>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            source: LazySource::Optional(Box::new(LazyOptional {
                identity,
                priority,
                load: Box::new(load),
            })),
            cell: OnceLock::new(),
        }
    }

    /// `source` with `edit` applied when it is first loaded.
    fn mapped(source: Arc<LazyCandidate>, edit: MetadataEdit) -> Self {
        Self {
            source: LazySource::Mapped { source, edit },
            cell: OnceLock::new(),
        }
    }

    /// The candidate's identity, known without loading it.
    pub fn identity(&self) -> &PackageIdentity {
        match &self.source {
            LazySource::Read(read) => &read.identity,
            LazySource::Optional(optional) => &optional.identity,
            LazySource::Mapped { source, .. } => source.identity(),
        }
    }

    fn priority(&self) -> i32 {
        match &self.source {
            LazySource::Read(read) => read.priority,
            LazySource::Optional(optional) => optional.priority,
            LazySource::Mapped { source, .. } => source.priority(),
        }
    }

    /// Whether this is an [`Self::optional`] candidate (or one mapped from
    /// it), which is never corrupt and may be any package.
    fn is_optional(&self) -> bool {
        match &self.source {
            LazySource::Read(_) => false,
            LazySource::Optional(_) => true,
            LazySource::Mapped { source, .. } => source.is_optional(),
        }
    }

    fn state(&self) -> &Loaded {
        self.cell.get_or_init(|| match &self.source {
            LazySource::Read(read) => match (read.load)() {
                Ok(mut candidate) => {
                    candidate.normalize(read.identity.clone());
                    // Lazy candidates are repository ebuilds, which have no
                    // built-package PROVIDES; match_soname relies on that to
                    // skip them unloaded, so a loader cannot add one.
                    candidate.metadata.deps.remove("PROVIDES");
                    Loaded::Candidate(Arc::new(candidate))
                }
                Err(corrupt) => Loaded::Corrupt(corrupt),
            },
            LazySource::Optional(optional) => {
                (optional.load)().map_or(Loaded::Absent, Loaded::Candidate)
            }
            LazySource::Mapped { source, edit } => match source.state() {
                Loaded::Candidate(candidate) => Loaded::Candidate(edited(candidate, edit)),
                Loaded::Corrupt(corrupt) => Loaded::Corrupt(Arc::clone(corrupt)),
                Loaded::Absent => Loaded::Absent,
            },
        })
    }

    fn loaded_shared(&self) -> Option<&Arc<PackageCandidate>> {
        match self.state() {
            Loaded::Candidate(candidate) => Some(candidate),
            Loaded::Corrupt(_) | Loaded::Absent => None,
        }
    }

    /// Loads (once) and returns the candidate, or `None` when it is unusable
    /// or absent.
    pub fn get(&self) -> Option<&PackageCandidate> {
        self.loaded_shared().map(Arc::as_ref)
    }

    /// Loads (once) and returns why its metadata could not be generated, if
    /// it could not.
    pub fn corrupt(&self) -> Option<&Arc<CorruptMetadata>> {
        match self.state() {
            Loaded::Corrupt(corrupt) => Some(corrupt),
            Loaded::Candidate(_) | Loaded::Absent => None,
        }
    }

    fn is_loaded(&self) -> bool {
        self.cell.get().is_some()
    }
}

/// `candidate` with `edit` applied: the same allocation when the edit
/// changes nothing.
fn edited(candidate: &Arc<PackageCandidate>, edit: &MetadataEdit) -> Arc<PackageCandidate> {
    let Some(metadata) = edit(&candidate.metadata) else {
        return Arc::clone(candidate);
    };
    let mut edited = PackageCandidate {
        identity: candidate.identity.clone(),
        metadata,
        repository_priority: candidate.repository_priority,
        matcher: MatchCandidate::new(String::new()),
    };
    edited.normalize(candidate.identity.clone());
    Arc::new(edited)
}

impl std::fmt::Debug for LazyCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyCandidate")
            .field("identity", self.identity())
            .field("loaded", &self.is_loaded())
            .finish()
    }
}

/// One stored package: either already built or loaded on first use. Both
/// are shared, so cloning a db copies pointers, not metadata.
#[derive(Debug, Clone)]
enum Entry {
    Ready(Arc<PackageCandidate>),
    Lazy(Arc<LazyCandidate>),
}

impl Entry {
    fn identity(&self) -> &PackageIdentity {
        match self {
            Self::Ready(candidate) => &candidate.identity,
            Self::Lazy(lazy) => lazy.identity(),
        }
    }

    fn get(&self) -> Option<&PackageCandidate> {
        match self {
            Self::Ready(candidate) => Some(candidate),
            Self::Lazy(lazy) => lazy.get(),
        }
    }

    fn shared(&self) -> Option<&Arc<PackageCandidate>> {
        match self {
            Self::Ready(candidate) => Some(candidate),
            Self::Lazy(lazy) => lazy.loaded_shared(),
        }
    }

    fn is_pending(&self) -> bool {
        matches!(self, Self::Lazy(lazy) if !lazy.is_loaded())
    }

    fn pending(&self) -> Option<Arc<LazyCandidate>> {
        match self {
            Self::Lazy(lazy) if !lazy.is_loaded() => Some(Arc::clone(lazy)),
            _ => None,
        }
    }

    fn priority(&self) -> i32 {
        match self {
            Self::Ready(candidate) => candidate.repository_priority,
            Self::Lazy(lazy) => lazy.priority(),
        }
    }

    fn corrupt(&self) -> Option<&CorruptMetadata> {
        match self {
            Self::Ready(_) => None,
            Self::Lazy(lazy) => lazy.corrupt().map(Arc::as_ref),
        }
    }

    /// This entry with `edit` applied, for [`PackageDb::map_metadata`]: a
    /// pending lazy entry stays lazy, a corrupt one stays itself (it has no
    /// metadata to edit), and a loaded one becomes ready.
    fn mapped(&self, edit: &MetadataEdit) -> Entry {
        match self {
            Self::Lazy(lazy) if !lazy.is_loaded() => Self::Lazy(Arc::new(LazyCandidate::mapped(
                Arc::clone(lazy),
                Arc::clone(edit),
            ))),
            Self::Lazy(lazy) => match lazy.loaded_shared() {
                Some(candidate) => Self::Ready(edited(candidate, edit)),
                None => Self::Lazy(Arc::clone(lazy)),
            },
            Self::Ready(candidate) => Self::Ready(edited(candidate, edit)),
        }
    }
}

/// Loads lazy candidates as blocking tasks on the runtime, at most one per
/// CPU at a time: a cold load reads an md5-cache entry or evaluates the
/// ebuild (possibly in the Bash sandbox), so the loads of one package's
/// versions overlap instead of running one after another. A single entry
/// loads on the caller's thread.
fn load_concurrently(pending: Vec<Arc<LazyCandidate>>) {
    if pending.len() < 2 {
        for lazy in pending {
            lazy.get();
        }
        return;
    }
    let limit = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    crate::runtime::block_on(async move {
        let permits = Arc::new(tokio::sync::Semaphore::new(limit));
        let mut loads = tokio::task::JoinSet::new();
        for lazy in pending {
            let permit = Arc::clone(&permits)
                .acquire_owned()
                .await
                .expect("the load semaphore is never closed");
            loads.spawn_blocking(move || {
                let _permit = permit;
                lazy.get();
            });
        }
        while let Some(loaded) = loads.join_next().await {
            if let Err(error) = loaded {
                std::panic::resume_unwind(error.into_panic());
            }
        }
    });
}

/// An in-memory package database with a CPV-only compatibility projection.
///
/// Identity-aware methods retain candidates that share a CPV. Legacy methods
/// select the candidate with the highest repository priority, then BUILD_ID,
/// then insertion order. This keeps `metadata(cpv)` deterministic and keeps
/// `match_atom` deduplicated like `fakedbapi.match`.
///
/// Entries may be [`LazyCandidate`]s: queries scoped to a package (by cp or
/// cpv) load only that package's entries, while whole-db views (`cpv_all`,
/// `iter`, `candidates`, `len`) load every pending entry first.
#[derive(Debug, Clone, Default)]
pub struct PackageDb {
    entries: Vec<Entry>,
    /// Shared with the clones and the [`Self::map_metadata`] results that
    /// store the same packages; copied on the first change.
    index: Arc<PackageIndex>,
    /// cpv -> the identities `metadata(cpv)` and the cpv-keyed queries show
    /// instead of the default (highest repository priority) one: the first
    /// that exists.
    preferred: BTreeMap<String, Vec<PackageIdentity>>,
    depend_phase_log: DependPhaseLog,
}

/// Where a [`PackageDb`]'s entries are, by identity, cpv and cp.
#[derive(Debug, Clone, Default)]
struct PackageIndex {
    /// The positions of each cpv's entries, in insertion order.
    by_cpv: BTreeMap<Arc<str>, Vec<usize>>,
    by_cp: BTreeMap<String, Vec<Arc<str>>>,
    cpv_order: Vec<Arc<str>>,
}

impl PackageDb {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces a package by cpv (mirrors `fakedbapi.cpv_inject`).
    pub fn insert(&mut self, cpv: impl Into<String>, metadata: PackageMetadata) {
        let cpv = cpv.into();
        let old_position = if self.index.by_cpv.contains_key(cpv.as_str()) {
            self.entries.retain(|entry| entry.identity().cpv != cpv);
            let mut cpv_order = self.index.cpv_order.clone();
            let position = cpv_order
                .iter()
                .position(|existing| **existing == *cpv)
                .expect("indexed CPV is ordered");
            cpv_order.remove(position);
            self.rebuild_indexes(cpv_order);
            Some(position)
        } else {
            None
        };
        let identity = PackageIdentity::legacy(cpv.clone(), metadata.repo.clone());
        self.insert_candidate(PackageCandidate::new(identity, metadata, 0));
        if let Some(position) = old_position {
            let cpv_order = &mut Arc::make_mut(&mut self.index).cpv_order;
            let inserted = cpv_order.pop().expect("inserted CPV is ordered");
            debug_assert_eq!(*inserted, *cpv);
            cpv_order.insert(position, inserted);
        }
    }

    /// Inserts or replaces one exact package identity while retaining sibling
    /// repositories, roots, sources, and binary BUILD_ID instances.
    pub fn insert_candidate(&mut self, mut candidate: PackageCandidate) {
        let identity = candidate.identity.clone();
        candidate.normalize(identity);
        self.insert_entry(Entry::Ready(Arc::new(candidate)));
    }

    /// [`Self::insert_candidate`] for a candidate another db stores (see
    /// [`Self::shared_candidates`]), without copying it.
    pub fn insert_shared(&mut self, candidate: Arc<PackageCandidate>) {
        self.insert_entry(Entry::Ready(candidate));
    }

    /// Inserts or replaces one exact package identity whose metadata is
    /// loaded on first use.
    pub fn insert_lazy(&mut self, candidate: LazyCandidate) {
        self.insert_entry(Entry::Lazy(Arc::new(candidate)));
    }

    fn insert_entry(&mut self, entry: Entry) {
        if let Some(index) = self.position(entry.identity()) {
            self.entries[index] = entry;
            return;
        }

        let index = self.entries.len();
        let indexes = Arc::make_mut(&mut self.index);
        let cpv = entry.identity().cpv.as_str();
        if let Some(positions) = indexes.by_cpv.get_mut(cpv) {
            positions.push(index);
        } else {
            let cpv: Arc<str> = Arc::from(cpv);
            indexes.by_cpv.insert(Arc::clone(&cpv), vec![index]);
            indexes
                .by_cp
                .entry(split_cpv(&cpv).0)
                .or_default()
                .push(Arc::clone(&cpv));
            indexes.cpv_order.push(cpv);
        }
        self.entries.push(entry);
    }

    /// The position of the entry stored for `identity`.
    fn position(&self, identity: &PackageIdentity) -> Option<usize> {
        self.index
            .by_cpv
            .get(identity.cpv.as_str())?
            .iter()
            .copied()
            .find(|position| self.entries[*position].identity() == identity)
    }

    /// Rebuilds this db with `edit` applied to every candidate's metadata,
    /// in insertion order, as inserting each edited candidate into a new db
    /// would. Lazy entries stay lazy: `edit` runs when one is first loaded.
    /// A candidate `edit` leaves unchanged is shared with this db.
    pub fn map_metadata(&self, edit: MetadataEdit) -> PackageDb {
        if let Some(mapped) = self.map_metadata_in_place(&edit) {
            return mapped;
        }
        let mut mapped = PackageDb {
            depend_phase_log: self.depend_phase_log.clone(),
            preferred: self.preferred.clone(),
            ..PackageDb::new()
        };
        for entry in &self.entries {
            mapped.insert_entry(entry.mapped(&edit));
        }
        mapped
    }

    /// [`Self::map_metadata`] without re-inserting every entry: when
    /// [`Self::cpv_order_follows_entries`], inserting the mapped entries one
    /// by one into a new db reproduces this db's indexes exactly, so they are
    /// copied instead. Returns `None` otherwise, and the caller re-inserts.
    fn map_metadata_in_place(&self, edit: &MetadataEdit) -> Option<PackageDb> {
        if !self.cpv_order_follows_entries() {
            return None;
        }
        Some(PackageDb {
            entries: self
                .entries
                .iter()
                .map(|entry| entry.mapped(edit))
                .collect(),
            index: Arc::clone(&self.index),
            preferred: self.preferred.clone(),
            depend_phase_log: self.depend_phase_log.clone(),
        })
    }

    /// The log of this tree's depend phases: shared by its clones and by
    /// the dbs [`Self::map_metadata`] derives from it, as they all stand for
    /// one portdbapi.
    pub fn depend_phase_log(&self) -> &DependPhaseLog {
        &self.depend_phase_log
    }

    /// Removes a package by cpv (mirrors `fakedbapi.cpv_remove`).
    pub fn remove(&mut self, cpv: &str) {
        self.remove_all([cpv]);
    }

    /// [`Self::remove`] for each of `cpvs`: the index loses the removed
    /// cpvs and the kept entries' positions shift down, the index
    /// [`Self::rebuild_indexes`] would build from the remaining entries.
    pub fn remove_all<'c>(&mut self, cpvs: impl IntoIterator<Item = &'c str>) {
        let cpvs: std::collections::HashSet<&str> = cpvs.into_iter().collect();
        if cpvs.is_empty() {
            return;
        }
        let mut kept = 0;
        let new_positions: Vec<Option<usize>> = self
            .entries
            .iter()
            .map(|entry| {
                (!cpvs.contains(entry.identity().cpv.as_str())).then(|| {
                    kept += 1;
                    kept - 1
                })
            })
            .collect();
        if kept == self.entries.len()
            && !self.index.cpv_order.iter().any(|cpv| cpvs.contains(&**cpv))
        {
            return;
        }
        self.entries
            .retain(|entry| !cpvs.contains(entry.identity().cpv.as_str()));
        let index = Arc::make_mut(&mut self.index);
        index.cpv_order.retain(|cpv| !cpvs.contains(&**cpv));
        for cpv in &cpvs {
            index.by_cpv.remove(*cpv);
            let cp = split_cpv(cpv).0;
            if let Some(listed) = index.by_cp.get_mut(&cp) {
                listed.retain(|listed| **listed != **cpv);
                if listed.is_empty() {
                    index.by_cp.remove(&cp);
                }
            }
        }
        for positions in index.by_cpv.values_mut() {
            for position in positions {
                *position = new_positions[*position].expect("a kept cpv's entries are kept");
            }
        }
    }

    /// The cpvs stored by more than one package identity (one per
    /// repository, root, source or BUILD_ID), without loading lazy metadata.
    pub fn shared_cpvs(&self) -> Vec<String> {
        self.index
            .by_cpv
            .iter()
            .filter(|(_, indexes)| indexes.len() > 1)
            .map(|(cpv, _)| cpv.to_string())
            .collect()
    }

    /// Makes `identity` the candidate the cpv-keyed queries (`metadata`,
    /// `match_atom`, `iter`) show for its cpv; the other candidates stay
    /// stored and listed by [`Self::candidates_for_cpv`].
    pub fn prefer_candidate(&mut self, identity: PackageIdentity) {
        if self.position(&identity).is_some() {
            self.preferred.insert(identity.cpv.clone(), vec![identity]);
        }
    }

    /// Makes the first of `identities` (all of one cpv) that exists when
    /// queried the candidate the cpv-keyed queries show, ahead of the one
    /// they showed before: for [`LazyCandidate::optional`] entries, only
    /// one of which may turn out to exist.
    pub fn prefer_first_present(&mut self, identities: Vec<PackageIdentity>) {
        let mut identities: Vec<PackageIdentity> = identities
            .into_iter()
            .filter(|identity| self.position(identity).is_some())
            .collect();
        let Some(first) = identities.first() else {
            return;
        };
        let preferred = self.preferred.entry(first.cpv.clone()).or_default();
        identities.append(preferred);
        *preferred = identities;
    }

    /// Returns true while some entry for `cpv` is a lazy candidate whose
    /// metadata has not been loaded yet.
    pub fn is_pending(&self, cpv: &str) -> bool {
        self.index.by_cpv.get(cpv).is_some_and(|indexes| {
            indexes
                .iter()
                .any(|index| self.entries[*index].is_pending())
        })
    }

    /// Returns true when no packages are stored.
    pub fn is_empty(&self) -> bool {
        !self.entries.iter().any(|entry| entry.get().is_some())
    }

    /// Number of stored packages.
    pub fn len(&self) -> usize {
        self.load_all();
        self.index
            .cpv_order
            .iter()
            .filter(|cpv| self.selected_candidate(cpv).is_some())
            .count()
    }

    /// Every category/package with at least one stored entry, without
    /// loading lazy metadata (`portdbapi.cp_all` lists the tree's
    /// directories the same way).
    pub fn cp_all(&self) -> Vec<String> {
        self.index
            .by_cp
            .iter()
            .filter(|(_, cpvs)| !cpvs.is_empty())
            .map(|(cp, _)| cp.clone())
            .collect()
    }

    /// All stored cpvs, sorted by category/package then version.
    pub fn cpv_all(&self) -> Vec<String> {
        self.load_all();
        let mut all = self
            .index
            .cpv_order
            .iter()
            .filter(|cpv| self.selected_candidate(cpv).is_some())
            .map(|cpv| cpv.to_string())
            .collect::<Vec<_>>();
        all.sort_by(|a, b| cpv_cmp(a, b));
        all
    }

    /// The stored cpvs of one category/package, sorted like [`Self::cpv_all`]
    /// but loading only that package's lazy entries (`portdbapi.cp_list`).
    pub fn cp_list(&self, cp: &str) -> Vec<String> {
        let Some(cpvs) = self.index.by_cp.get(cp) else {
            return Vec::new();
        };
        self.preload(cpvs.iter().map(|cpv| &**cpv));
        let mut list = cpvs
            .iter()
            .filter(|cpv| self.selected_candidate(cpv).is_some())
            .map(|cpv| cpv.to_string())
            .collect::<Vec<_>>();
        list.sort_by(|a, b| cpv_cmp(a, b));
        list
    }

    /// Reads a metadata key for a cpv (mirrors `dbapi.aux_get`).
    pub fn aux_get(&self, cpv: &str, key: &str) -> Option<String> {
        self.selected_candidate(cpv)
            .and_then(|candidate| candidate.metadata.aux(key))
    }

    /// Returns the metadata for a cpv, if present.
    pub fn metadata(&self, cpv: &str) -> Option<&PackageMetadata> {
        self.selected_candidate(cpv)
            .map(|candidate| &candidate.metadata)
    }

    /// Number of exact package identities, including duplicate CPVs.
    pub fn candidate_count(&self) -> usize {
        self.candidates().count()
    }

    /// Looks up one exact package identity.
    pub fn candidate(&self, identity: &PackageIdentity) -> Option<&PackageCandidate> {
        self.position(identity)
            .and_then(|index| self.entries[index].get())
    }

    /// Iterates all exact package candidates in insertion order.
    pub fn candidates(&self) -> impl Iterator<Item = &PackageCandidate> {
        self.load_all();
        self.entries.iter().filter_map(Entry::get)
    }

    /// [`Self::candidates`], taken out of this db: a candidate no other db
    /// shares is moved, not copied.
    pub fn into_candidates(self) -> Vec<PackageCandidate> {
        let shared: Vec<Arc<PackageCandidate>> = self.shared_candidates().cloned().collect();
        drop(self);
        shared.into_iter().map(Arc::unwrap_or_clone).collect()
    }

    /// [`Self::candidates`] as shared candidates, which
    /// [`Self::insert_shared`] stores in another db without copying.
    pub fn shared_candidates(&self) -> impl Iterator<Item = &Arc<PackageCandidate>> {
        self.load_all();
        self.entries.iter().filter_map(Entry::shared)
    }

    /// The candidates stored for `cpv`, shared for [`Self::insert_shared`],
    /// in insertion order.
    pub fn shared_candidates_for_cpv(&self, cpv: &str) -> Vec<Arc<PackageCandidate>> {
        self.index
            .by_cpv
            .get(cpv)
            .into_iter()
            .flatten()
            .filter_map(|index| self.entries[*index].shared().cloned())
            .collect()
    }

    /// The identities stored for `cpv` with their repository priorities, in
    /// insertion order, without loading lazy metadata.
    pub fn identities_for_cpv(&self, cpv: &str) -> Vec<(PackageIdentity, i32)> {
        self.index
            .by_cpv
            .get(cpv)
            .into_iter()
            .flatten()
            .map(|index| {
                let entry = &self.entries[*index];
                (entry.identity().clone(), entry.priority())
            })
            .collect()
    }

    /// Returns all identities for `cpv` in ascending configured preference.
    pub fn candidates_for_cpv(&self, cpv: &str) -> Vec<&PackageCandidate> {
        let mut candidates = self
            .index
            .by_cpv
            .get(cpv)
            .into_iter()
            .flatten()
            .filter_map(|index| self.entries[*index].get())
            .collect::<Vec<_>>();
        candidates.sort_by(|left, right| compare_candidates(left, right));
        candidates
    }

    /// [`Self::merge_from`] taking `other` by value: merged into an empty
    /// db, it is moved in whole when re-inserting its entries one by one
    /// would rebuild it unchanged (see [`Self::reinserts_unchanged`]).
    pub fn merge_owned(&mut self, other: PackageDb) {
        if self.entries.is_empty() && other.reinserts_unchanged() {
            *self = other;
            return;
        }
        self.merge_from(&other);
    }

    /// True when inserting this db's entries, in order, into an empty db
    /// with [`Self::merge_from`] rebuilds it unchanged: no entry takes the
    /// legacy `insert` path, and [`Self::cpv_order_follows_entries`].
    fn reinserts_unchanged(&self) -> bool {
        !self.entries.iter().any(|entry| {
            matches!(entry, Entry::Ready(candidate) if candidate.identity.source == DbKind::Legacy)
        }) && self.cpv_order_follows_entries()
    }

    /// True when `cpv_order` is the order in which the entries first name
    /// each cpv. Inserting the entries in order through `insert_entry` then
    /// rebuilds the same indexes (`by_cp` lists follow `cpv_order`, and
    /// `by_cpv` lists the indexes in ascending order). Only the legacy
    /// `insert`, which keeps a replaced cpv's old position while appending
    /// its entry, breaks this.
    fn cpv_order_follows_entries(&self) -> bool {
        let mut seen = std::collections::HashSet::with_capacity(self.index.cpv_order.len());
        let mut order = self.index.cpv_order.iter();
        for entry in &self.entries {
            let cpv = &entry.identity().cpv;
            if seen.insert(cpv.as_str()) && order.next().map(|next| &**next) != Some(cpv.as_str()) {
                return false;
            }
        }
        order.next().is_none()
    }

    /// Merges every entry from `other` into this db (later inserts win),
    /// used to overlay multiple configured repositories into one store.
    pub fn merge_from(&mut self, other: &PackageDb) {
        for entry in &other.entries {
            match entry {
                Entry::Ready(candidate) if candidate.identity.source == DbKind::Legacy => {
                    self.insert(candidate.identity.cpv.clone(), candidate.metadata.clone());
                }
                _ => self.insert_entry(entry.clone()),
            }
        }
    }

    /// Iterates the stored `(cpv, metadata)` entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &PackageMetadata)> {
        self.load_all();
        self.index.cpv_order.iter().filter_map(|cpv| {
            self.selected_candidate(cpv)
                .map(|candidate| (&**cpv, &candidate.metadata))
        })
    }

    /// Port of `fakedbapi.match`: returns the cpvs matching `atom`, sorted by
    /// version ascending.
    pub fn match_atom(&self, atom: &Atom) -> Vec<String> {
        let mut matched = if atom.category.contains('*') || atom.package.contains('*') {
            self.load_all();
            self.index
                .cpv_order
                .iter()
                .filter_map(|cpv| self.selected_candidate(cpv))
                .filter(|candidate| candidate_matches(atom, candidate.as_candidate()))
                .map(|candidate| candidate.identity.cpv.clone())
                .collect::<Vec<_>>()
        } else {
            let cpvs = self.index.by_cp.get(&atom.cp());
            self.preload(cpvs.into_iter().flatten().map(|cpv| &**cpv));
            cpvs.into_iter()
                .flatten()
                .filter_map(|cpv| self.selected_candidate(cpv))
                .filter(|candidate| candidate_matches(atom, candidate.as_candidate()))
                .map(|candidate| candidate.identity.cpv.clone())
                .collect::<Vec<_>>()
        };
        matched.sort_by(|a, b| cpv_cmp(a, b));
        matched
    }

    /// True when `cpv` is stored and its selected candidate matches `atom`:
    /// the same answer as `match_atom(atom).contains(cpv)` (every match
    /// operator also checks the candidate's cp), without loading the
    /// metadata of the other versions of the atom's package.
    pub fn cpv_matches_atom(&self, cpv: &str, atom: &Atom) -> bool {
        self.selected_candidate(cpv)
            .is_some_and(|candidate| candidate_matches(atom, candidate.as_candidate()))
    }

    /// The corrupt ebuilds (see [`CorruptMetadata`]) whose cpv matches `atom`:
    /// the cpvs `_show_unsatisfied_dep` lists as masked by "corruption"
    /// (`match_from_list` on the bare cpv from `cp_list`, see
    /// [`Self::corrupt_cp_list`]), highest version first and, for one cpv,
    /// highest repository priority first (it walks `repo_list` from the
    /// highest priority down). A cpv with a usable candidate in the atom's
    /// repository scope is not listed: queries select that one. Wildcard
    /// atoms list nothing.
    pub fn corrupt_matches(&self, atom: &Atom) -> Vec<(&PackageIdentity, &CorruptMetadata)> {
        let in_scope =
            |identity: &PackageIdentity| atom.repo.is_none() || identity.repository == atom.repo;
        let usable = |cpv: &str| {
            self.index.by_cpv[cpv]
                .iter()
                .map(|index| &self.entries[*index])
                .any(|entry| in_scope(entry.identity()) && entry.get().is_some())
        };
        self.corrupt_cp_list(atom)
            .into_iter()
            .rev()
            .filter(|(identity, _, _)| !usable(&identity.cpv))
            .map(|(identity, corrupt, _)| (identity, corrupt))
            .collect()
    }

    /// The corrupt ebuilds among `portdbapi.cp_list(atom.cp)` whose bare cpv
    /// matches `atom`, with their repository priority, in `cp_list`'s order:
    /// ascending by version, then by repository priority (`cp_list` reads
    /// the repositories in ascending priority and `_cpv_sort_ascending` is a
    /// stable sort by version). `match_from_list` on a cpv from `cp_list`
    /// tests only its version and the atom's repository, never the slot or
    /// USE deps. `cp_list` lists each repository's ebuild, so unlike
    /// [`Self::corrupt_matches`] a corrupt copy is listed even when another
    /// repository has a usable one. Wildcard atoms list nothing.
    fn corrupt_cp_list(&self, atom: &Atom) -> Vec<(&PackageIdentity, &CorruptMetadata, i32)> {
        if atom.category.contains('*') || atom.package.contains('*') {
            return Vec::new();
        }
        let mut cpv_only = atom.clone();
        cpv_only.slot = None;
        cpv_only.use_deps = None;
        let mut matched = Vec::new();
        for cpv in self.index.by_cp.get(&atom.cp()).into_iter().flatten() {
            for index in &self.index.by_cpv[cpv] {
                let Entry::Lazy(lazy) = &self.entries[*index] else {
                    continue;
                };
                if lazy.is_optional() {
                    continue;
                }
                let Some(corrupt) = lazy.corrupt() else {
                    continue;
                };
                let identity = lazy.identity();
                let candidate = MatchCandidate {
                    repo: identity.repository.clone(),
                    ..MatchCandidate::new(cpv.to_string())
                };
                if candidate_matches(&cpv_only, &candidate) {
                    matched.push((identity, corrupt.as_ref(), lazy.priority()));
                }
            }
        }
        matched.sort_by(|left, right| cp_list_cmp((left.0, left.2), (right.0, right.2)));
        matched
    }

    /// The `aux_get`s of a walk over the reversed `cp_list(atom.cp)` (highest
    /// version, then highest repository priority, first) that asks for the
    /// metadata of each cpv `atom` matches and stops at the ebuild `stop`
    /// (walks them all when `None`): each corrupt ebuild before `stop` runs
    /// its failing metadata phase, none after it does. Depgraph
    /// `_iter_match_pkgs_atom` and `_show_unsatisfied_dep` walk the porttree
    /// this way.
    pub fn record_reverse_cp_list_aux_gets(&self, atom: &Atom, stop: Option<&str>) {
        let stop = stop
            .and_then(|cpv| self.selected_candidate(cpv))
            .map(|candidate| (&candidate.identity, candidate.repository_priority));
        for (identity, corrupt, priority) in self.corrupt_cp_list(atom).into_iter().rev() {
            if stop.is_some_and(|stop| cp_list_cmp((identity, priority), stop).is_le()) {
                break;
            }
            self.depend_phase_log.aux_get(identity, corrupt);
        }
    }

    /// The `aux_get`s at the start of depgraph `_show_unsatisfied_dep(atom)`:
    /// before it decides what to report, it hands each porttree cpv of
    /// `xmatch("match-all-cpv-only", atom.without_use)`, highest first, in
    /// every repository that has it (`getRepositories(catpkg=atom.cp)`,
    /// highest priority first), to `get_mask_info`, whose `aux_get` runs the
    /// metadata phase. A bare cpv has no slot to test.
    pub fn record_show_unsatisfied_dep(&self, atom: &Atom) {
        if atom.blocker.is_some() {
            return;
        }
        let mut without_use = atom.clone();
        without_use.use_deps = None;
        self.record_reverse_cp_list_aux_gets(&without_use, None);
    }

    /// The `aux_get`s of `portdbapi.xmatch("match-visible", atom)`: it runs
    /// `async_aux_get` on every cpv of `cp_list` that matches `atom`, in
    /// `cp_list`'s ascending order, before it filters on visibility.
    pub fn record_match_visible_aux_gets(&self, atom: &Atom) {
        for (identity, corrupt, _) in self.corrupt_cp_list(atom) {
            self.depend_phase_log.aux_get(identity, corrupt);
        }
    }

    /// The ebuild `portdb.findname2(cpv, myrepo=repo)` names when its
    /// metadata phase fails: the one in `repo`, or with `None` the one in the
    /// highest-priority repository that has `cpv` (findname2 searches the
    /// porttrees from the highest priority down).
    pub fn corrupt_ebuild(
        &self,
        cpv: &str,
        repo: Option<&str>,
    ) -> Option<(&PackageIdentity, &CorruptMetadata)> {
        let ebuild = |entry: &&Entry| match entry {
            Entry::Lazy(lazy) => !lazy.is_optional(),
            Entry::Ready(candidate) => !candidate.metadata.is_binary(),
        };
        let entry = self
            .index
            .by_cpv
            .get(cpv)?
            .iter()
            .map(|index| &self.entries[*index])
            .filter(ebuild)
            .filter(|entry| repo.is_none() || entry.identity().repository.as_deref() == repo)
            .max_by(|left, right| {
                cp_list_cmp(
                    (left.identity(), left.priority()),
                    (right.identity(), right.priority()),
                )
            })?;
        entry.corrupt().map(|corrupt| (entry.identity(), corrupt))
    }

    /// Loads the pending lazy entries of `cpvs` concurrently (see
    /// [`load_concurrently`]). Queries answer exactly as without it; a caller
    /// about to read the metadata of many packages one by one uses it to load
    /// them in parallel, and a package's versions are loaded this way the
    /// first time a query needs them.
    pub fn preload<'a>(&self, cpvs: impl IntoIterator<Item = &'a str>) {
        load_concurrently(
            cpvs.into_iter()
                .filter_map(|cpv| self.index.by_cpv.get(cpv))
                .flatten()
                .filter_map(|index| self.entries[*index].pending())
                .collect(),
        );
    }

    /// Returns every exact package candidate matching `atom`, ordered by CPV,
    /// configured repository priority, repository, root, source, and BUILD_ID.
    pub fn match_candidates(&self, atom: &Atom) -> Vec<&PackageCandidate> {
        let matches = |candidate: &&PackageCandidate| candidate_matches(atom, &candidate.matcher);
        let mut matched = if atom.category.contains('*') || atom.package.contains('*') {
            self.candidates().filter(matches).collect::<Vec<_>>()
        } else {
            let cpvs = self.index.by_cp.get(&atom.cp());
            self.preload(cpvs.into_iter().flatten().map(|cpv| &**cpv));
            cpvs.into_iter()
                .flatten()
                .flat_map(|cpv| self.index.by_cpv.get(cpv).into_iter().flatten())
                .filter_map(|index| self.entries[*index].get())
                .filter(matches)
                .collect::<Vec<_>>()
        };
        matched.sort_by(|left, right| compare_candidates(left, right));
        matched
    }

    /// Returns built packages whose `PROVIDES` metadata matches `atom`.
    /// Malformed provider metadata is rejected instead of silently ignored.
    pub fn match_soname(&self, atom: &SonameAtom) -> Result<Vec<String>, DepError> {
        let mut matched = Vec::new();
        for cpv in &self.index.cpv_order {
            // A cpv stored only as lazy repository ebuilds selects an ebuild
            // (or nothing), and ebuild metadata has no PROVIDES.
            let only_lazy = self.index.by_cpv.get(cpv).is_some_and(|indexes| {
                indexes.iter().all(|index| {
                    matches!(&self.entries[*index], Entry::Lazy(lazy) if !lazy.is_optional())
                })
            });
            if only_lazy {
                continue;
            }
            let Some(entry) = self.selected_candidate(cpv) else {
                continue;
            };
            if entry
                .metadata
                .provides_soname(atom)
                .map_err(|error| DepError(format!("{cpv} PROVIDES: {error}")))?
            {
                matched.push(cpv.to_string());
            }
        }
        matched.sort_by(|a, b| cpv_cmp(a, b));
        Ok(matched)
    }

    /// Tests one stored package against an atom with a caller-supplied USE
    /// set, `valid_iuse` added to the flags the candidate's `is_valid_flag`
    /// accepts (Package._iuse.is_valid_flag counts implicit IUSE as valid,
    /// so a caller passes the package's whole effective IUSE).
    pub fn matches_atom_with_use_and_iuse<'a>(
        &self,
        cpv: &str,
        atom: &Atom,
        use_enabled: &std::collections::BTreeSet<String>,
        valid_iuse: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        let Some(entry) = self.selected_candidate(cpv) else {
            return false;
        };
        let mut candidate = entry.as_candidate().clone();
        candidate.use_enabled.clone_from(use_enabled);
        candidate
            .iuse
            .extend(valid_iuse.into_iter().map(str::to_string));
        !match_from_list(atom, &[candidate]).is_empty()
    }

    /// Convenience: parse `atom_str` and return the matching cpvs.
    pub fn match_str(&self, atom_str: &str) -> Result<Vec<String>, crate::atom::AtomError> {
        let atom = Atom::parse_with_options(
            atom_str,
            crate::atom::AtomParseOptions {
                allow_wildcard: true,
                allow_repo: true,
            },
        )?;
        Ok(self.match_atom(&atom))
    }

    fn selected_candidate(&self, cpv: &str) -> Option<&PackageCandidate> {
        if let Some(candidate) = self
            .preferred
            .get(cpv)
            .into_iter()
            .flatten()
            .find_map(|identity| self.candidate(identity))
        {
            return Some(candidate);
        }
        self.index
            .by_cpv
            .get(cpv)?
            .iter()
            .filter_map(|index| {
                self.entries[*index]
                    .get()
                    .map(|candidate| (*index, candidate))
            })
            .max_by(|(left, left_candidate), (right, right_candidate)| {
                left_candidate
                    .repository_priority
                    .cmp(&right_candidate.repository_priority)
                    .then_with(|| {
                        left_candidate
                            .identity
                            .build_id
                            .cmp(&right_candidate.identity.build_id)
                    })
                    .then_with(|| left.cmp(right))
            })
            .map(|(_, candidate)| candidate)
    }

    /// Loads every pending lazy entry concurrently.
    fn load_all(&self) {
        load_concurrently(self.entries.iter().filter_map(Entry::pending).collect());
    }

    /// Indexes the entries afresh, with `cpv_order` as the order of cpvs.
    fn rebuild_indexes(&mut self, cpv_order: Vec<Arc<str>>) {
        let mut index = PackageIndex {
            cpv_order,
            ..PackageIndex::default()
        };
        for cpv in &index.cpv_order {
            index.by_cpv.insert(Arc::clone(cpv), Vec::new());
            index
                .by_cp
                .entry(split_cpv(cpv).0)
                .or_default()
                .push(Arc::clone(cpv));
        }
        for (position, entry) in self.entries.iter().enumerate() {
            index
                .by_cpv
                .entry(Arc::from(entry.identity().cpv.as_str()))
                .or_default()
                .push(position);
        }
        index.by_cpv.retain(|_, positions| !positions.is_empty());
        self.index = Arc::new(index);
    }
}

/// `portdbapi.cp_list`'s order of two repository ebuilds: by version, then by
/// repository priority, then by repository name for equal priorities.
fn cp_list_cmp(left: (&PackageIdentity, i32), right: (&PackageIdentity, i32)) -> Ordering {
    cpv_cmp(&left.0.cpv, &right.0.cpv)
        .then_with(|| left.1.cmp(&right.1))
        .then_with(|| left.0.repository.cmp(&right.0.repository))
}

fn compare_candidates(left: &PackageCandidate, right: &PackageCandidate) -> Ordering {
    cpv_cmp(&left.identity.cpv, &right.identity.cpv)
        .then_with(|| left.repository_priority.cmp(&right.repository_priority))
        .then_with(|| left.identity.repository.cmp(&right.identity.repository))
        .then_with(|| left.identity.root.cmp(&right.identity.root))
        .then_with(|| left.identity.source.cmp(&right.identity.source))
        .then_with(|| left.identity.build_id.cmp(&right.identity.build_id))
}

fn configured_cache_formats(layout: &[u8]) -> Option<Vec<String>> {
    let layout = String::from_utf8_lossy(layout);
    let mut formats = None;
    for raw_line in layout.lines() {
        let line = raw_line.split_once('#').map_or(raw_line, |(line, _)| line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "cache-formats" {
            formats = Some(
                value
                    .split_whitespace()
                    .map(|format| format.to_ascii_lowercase())
                    .collect(),
            );
        }
    }
    formats
}

fn cache_path(repo_root: &Path, format: PortDbCacheFormat) -> PathBuf {
    repo_root.join(match format {
        PortDbCacheFormat::Md5Dict => "metadata/md5-cache",
        PortDbCacheFormat::Pms => "metadata/cache",
    })
}

fn rooted_directory_exists(repo_root: &Path, path: &Path) -> io::Result<bool> {
    canonical_rooted_directory(repo_root, path).map(|path| path.is_some())
}

fn canonical_rooted_directory(repo_root: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let canonical = fs::canonicalize(path)?;
    if !canonical.starts_with(repo_root) {
        return Err(invalid_data(format!(
            "cache path escapes repository root: {}",
            path.display()
        )));
    }
    if !fs::metadata(&canonical)?.is_dir() {
        return Err(invalid_data(format!(
            "cache path is not a directory: {}",
            path.display()
        )));
    }
    Ok(Some(canonical))
}

fn read_bounded_rooted(root: &Path, path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let canonical = fs::canonicalize(path)?;
    if !canonical.starts_with(root) {
        return Err(invalid_data(format!(
            "cache file escapes its root: {}",
            path.display()
        )));
    }
    let mut file = fs::File::open(&canonical)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(invalid_data(format!(
            "cache entry is not a regular file: {}",
            path.display()
        )));
    }
    if metadata.len() > limit {
        return Err(invalid_data(format!(
            "cache file exceeds {limit} bytes: {}",
            path.display()
        )));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.by_ref().take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid_data(format!(
            "cache file exceeds {limit} bytes: {}",
            path.display()
        )));
    }
    Ok(Some(bytes))
}

fn safe_cache_key(cpv: &str) -> io::Result<PathBuf> {
    let mut components = Path::new(cpv).components();
    let (Some(Component::Normal(category)), Some(Component::Normal(package)), None) =
        (components.next(), components.next(), components.next())
    else {
        return Err(invalid_input(format!("unsafe cache key: {cpv}")));
    };
    Ok(PathBuf::from(category).join(package))
}

fn parse_cache_entry(
    format: PortDbCacheFormat,
    bytes: &[u8],
) -> io::Result<BTreeMap<String, String>> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = Vec::new();
    for line in text.split_terminator('\n') {
        if lines.len() == MAX_CACHE_FIELDS {
            return Err(invalid_data(format!(
                "cache entry exceeds {MAX_CACHE_FIELDS} fields"
            )));
        }
        lines.push(line.strip_suffix('\r').unwrap_or(line));
    }

    match format {
        PortDbCacheFormat::Md5Dict => parse_hashed_cache(&lines),
        PortDbCacheFormat::Pms if lines.iter().all(|line| hashed_field(line).is_some()) => {
            parse_hashed_cache(&lines)
        }
        PortDbCacheFormat::Pms => Ok(PMS_AUX_KEYS
            .iter()
            .zip(lines)
            .map(|(key, value)| ((*key).to_string(), value.to_string()))
            .collect()),
    }
}

fn parse_hashed_cache(lines: &[&str]) -> io::Result<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    for line in lines {
        let Some((key, value)) = hashed_field(line) else {
            return Err(invalid_data("malformed hashed cache entry"));
        };
        fields.insert(key.to_string(), value.to_string());
    }
    Ok(fields)
}

fn hashed_field(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    (!key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some((key, value))
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
