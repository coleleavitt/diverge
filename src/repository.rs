//! Filesystem repository loading into the [`crate::dbapi`] views.
//!
//! A Portage ebuild repository is a directory whose `profiles/repo_name` file
//! names the repo and whose packages live at `<cat>/<pkg>/<pkg>-<ver>.ebuild`.
//! Each ebuild assigns metadata as shell `KEY="value"` lines (`EAPI`, `SLOT`,
//! `KEYWORDS`, `IUSE`, `DEPEND`, `RDEPEND`, ...). This loader validates a
//! pregenerated cache when present and otherwise statically evaluates global
//! ebuild/eclass metadata into the uniform [`PackageDb`] model.
//!
//! Filesystem ownership is explicit: [`Repository::load`] takes the repo root.
//!
//! Reference:
//! - `research/portage/lib/portage/dbapi/porttree.py`
//! - `research/portage/lib/portage/tests/resolver/ResolverPlayground.py`
//!   (`_create_ebuilds` ebuild layout)

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::config::{ConfigLoadError, ParseError, RootedReader, validate_mirror_map};
use crate::dbapi::{
    CorruptMetadata,
    DbKind,
    LazyCandidate,
    PackageCandidate,
    PackageDb,
    PackageIdentity,
    PackageMetadata,
    RootRole,
};

#[path = "repository_metadata.rs"]
mod metadata_eval;

/// Error raised while loading a repository tree.
#[derive(Debug)]
pub enum RepositoryError {
    /// The repository root does not exist or is not a directory.
    MissingRoot(PathBuf),
    /// `profiles/repo_name` was missing or empty.
    MissingRepoName(PathBuf),
    /// An ebuild's metadata failed to parse.
    Parse { path: PathBuf, error: ParseError },
    /// Static ebuild/eclass metadata could not be interpreted safely.
    Metadata {
        path: PathBuf,
        line: usize,
        message: String,
    },
    /// An inherited eclass does not exist in this repository.
    MissingEclass { name: String, path: PathBuf },
    /// The sandboxed depend phase exited with an error; `output` is its
    /// stderr, the report Portage's depend phase prints (bash's own
    /// messages, the `die` banner and eerror lines).
    DependPhase { path: PathBuf, output: String },
    /// A repository input resolved outside the explicit repository root.
    UnsafePath(PathBuf),
    /// An I/O error reading the tree.
    Io(String),
}

impl fmt::Display for RepositoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingRoot(path) => write!(f, "repository root not found: '{}'", path.display()),
            Self::MissingRepoName(path) => {
                write!(
                    f,
                    "missing or empty profiles/repo_name: '{}'",
                    path.display()
                )
            }
            Self::Parse { path, error } => write!(f, "{}: {error}", path.display()),
            Self::Metadata {
                path,
                line,
                message,
            } => {
                if *line == 0 {
                    write!(f, "{}: {message}", path.display())
                } else {
                    write!(f, "{}:{line}: {message}", path.display())
                }
            }
            Self::MissingEclass { name, path } => {
                write!(f, "eclass '{name}' not found: '{}'", path.display())
            }
            Self::DependPhase { path, output } => {
                write!(
                    f,
                    "{}: depend phase failed: {}",
                    path.display(),
                    output.trim()
                )
            }
            Self::UnsafePath(path) => {
                write!(f, "repository path escapes its root: '{}'", path.display())
            }
            Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RepositoryError {}

/// `PORTAGE_TMPDIR` when the configuration sets none (Portage's
/// `cnf/make.globals`).
pub const DEFAULT_PORTAGE_TMPDIR: &str = "/var/tmp";

/// The directories of the installation a depend phase runs with:
/// `PORTAGE_TMPDIR`, under which its build directories are named, and the
/// installed Portage's `PORTAGE_PYM_PATH`, where bin/ebuild.sh runs it
/// (ebuild.sh:204-213), when there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependPhaseDirs {
    pub portage_tmpdir: PathBuf,
    pub portage_pym_path: Option<PathBuf>,
}

impl From<&Path> for DependPhaseDirs {
    /// `portage_tmpdir` without an installed Portage.
    fn from(portage_tmpdir: &Path) -> Self {
        Self {
            portage_tmpdir: portage_tmpdir.to_path_buf(),
            portage_pym_path: None,
        }
    }
}

impl From<&PathBuf> for DependPhaseDirs {
    fn from(portage_tmpdir: &PathBuf) -> Self {
        Self::from(portage_tmpdir.as_path())
    }
}

/// Selects how uncached ebuild and eclass metadata is evaluated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MetadataBackend {
    /// Deterministic, bounded Rust evaluator for the supported shell subset.
    #[default]
    Bounded,
    /// Full Bash semantics inside a fail-closed bubblewrap sandbox.
    SandboxedBash,
}

/// A loaded repository: its name and the packages it provides.
#[derive(Debug, Clone)]
pub struct Repository {
    pub name: String,
    pub root_role: RootRole,
    pub priority: i32,
    pub db: PackageDb,
}

#[derive(Clone, Copy)]
struct CandidateContext<'a> {
    repository: &'a str,
    root_role: RootRole,
    priority: i32,
}

impl Repository {
    /// Loads the repository rooted at `root` into a [`PackageDb`].
    pub fn load(root: impl AsRef<Path>) -> Result<Self, RepositoryError> {
        Self::load_with_backend(root, MetadataBackend::Bounded)
    }

    /// Loads a repository using the selected metadata evaluator.
    pub fn load_with_backend(
        root: impl AsRef<Path>,
        backend: MetadataBackend,
    ) -> Result<Self, RepositoryError> {
        Self::load_for_with_backend(root, RootRole::Running, 0, backend)
    }

    /// Loads repository candidates for a root role and configured priority.
    pub fn load_for(
        root: impl AsRef<Path>,
        root_role: RootRole,
        priority: i32,
    ) -> Result<Self, RepositoryError> {
        Self::load_for_with_backend(root, root_role, priority, MetadataBackend::Bounded)
    }

    /// Loads repository candidates with an explicit metadata evaluator.
    pub fn load_for_with_backend(
        root: impl AsRef<Path>,
        root_role: RootRole,
        priority: i32,
        backend: MetadataBackend,
    ) -> Result<Self, RepositoryError> {
        Self::load_for_with_mode(
            root,
            root_role,
            priority,
            backend,
            false,
            Path::new(DEFAULT_PORTAGE_TMPDIR).into(),
            None,
            None,
        )
    }

    /// Loads all usable candidates, retrying unsupported bounded metadata in
    /// the sandboxed Bash evaluator and isolating failures to their ebuild
    /// (kept as [`CorruptMetadata`]). `depend_phase` holds the directories
    /// the depend phase runs with (`PORTAGE_TMPDIR` alone converts into
    /// them). With `depcachedir`
    /// (`PORTAGE_DEPCACHEDIR`), metadata no current md5-cache entry describes
    /// is read from the dependency cache there and regenerated metadata is
    /// kept in it. `configured` maps the configured repositories' names to
    /// their locations; with it the repository's masters and
    /// eclass-overrides resolve through them, otherwise through its sibling
    /// directories.
    pub fn load_best_effort(
        root: impl AsRef<Path>,
        root_role: RootRole,
        priority: i32,
        depend_phase: impl Into<DependPhaseDirs>,
        depcachedir: Option<&Path>,
        configured: Option<BTreeMap<String, PathBuf>>,
    ) -> Result<Self, RepositoryError> {
        Self::load_for_with_mode(
            root,
            root_role,
            priority,
            MetadataBackend::Bounded,
            true,
            depend_phase.into(),
            depcachedir,
            configured,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn load_for_with_mode(
        root: impl AsRef<Path>,
        root_role: RootRole,
        priority: i32,
        backend: MetadataBackend,
        tolerate_metadata_errors: bool,
        depend_phase: DependPhaseDirs,
        depcachedir: Option<&Path>,
        configured: Option<BTreeMap<String, PathBuf>>,
    ) -> Result<Self, RepositoryError> {
        let root = root.as_ref();
        if !root.is_dir() {
            return Err(RepositoryError::MissingRoot(root.to_path_buf()));
        }
        let name = repository_name(root)?;
        let candidate_context = CandidateContext {
            repository: &name,
            root_role,
            priority,
        };
        let mut db = PackageDb::new();
        // The eclass-resolved metadata cache, if the repo ships one.
        let cache_root = root.join("metadata").join("md5-cache");
        let mut metadata_cache = metadata_eval::MetadataCache::new(root, &name, depend_phase);
        if let Some(configured) = configured {
            metadata_cache = metadata_cache.with_configured_repositories(configured);
        }
        let metadata_cache = std::sync::Arc::new(match depcachedir {
            Some(depcachedir) => metadata_cache.with_depcache(depcachedir),
            None => metadata_cache,
        });

        // List the package directories in order first (a listing error ends
        // the walk where the sequential loader stopped), evaluate the
        // packages in parallel, then insert them in listing order so the
        // result and the first reported error do not depend on scheduling.
        let mut listed: Vec<Result<(String, String), RepositoryError>> = Vec::new();
        for category in read_dir_sorted(root)? {
            let cat_path = root.join(&category);
            if !cat_path.is_dir() || is_reserved_top_dir(&category) {
                continue;
            }
            match read_dir_sorted(&cat_path) {
                Ok(packages) => {
                    listed.extend(
                        packages
                            .into_iter()
                            .map(|package| Ok((category.clone(), package))),
                    );
                }
                Err(error) => {
                    listed.push(Err(error));
                    break;
                }
            }
        }
        // Only directories are packages; the checks run in parallel and keep
        // the listing order.
        let is_package = crate::parallel::parallel_map(&listed, |item| match item {
            Ok((category, package)) => root.join(category).join(package).is_dir(),
            Err(_) => true,
        });
        let work: Vec<Result<(String, String), RepositoryError>> = listed
            .into_iter()
            .zip(is_package)
            .filter_map(|(item, keep)| keep.then_some(item))
            .collect();
        if tolerate_metadata_errors && backend == MetadataBackend::Bounded {
            // Best-effort loads list every ebuild now and evaluate its
            // metadata on first use, like portdbapi's cp_list/aux_get: a run
            // reads the metadata of the packages it visits, not of the whole
            // tree (an overlay without metadata/md5-cache would otherwise
            // evaluate every ebuild before anything else happens).
            let repository = std::sync::Arc::new(LazyRepository {
                root: root.to_path_buf(),
                cache_root: cache_root.clone(),
                name: name.clone(),
                metadata_cache: std::sync::Arc::clone(&metadata_cache),
            });
            let listed = crate::parallel::parallel_map(&work, |item| {
                let Ok((category, package)) = item else {
                    return Ok(Vec::new());
                };
                lazy_package(&repository, category, package, candidate_context)
            });
            for (item, candidates) in work.into_iter().zip(listed) {
                item?;
                for candidate in candidates? {
                    db.insert_lazy(candidate);
                }
            }
            return Ok(Self {
                name,
                root_role,
                priority,
                db,
            });
        }
        let loaded = crate::parallel::parallel_map(&work, |item| {
            let Ok((category, package)) = item else {
                return Ok(Vec::new());
            };
            load_package(
                &root.join(category).join(package),
                &cache_root,
                category,
                package,
                candidate_context,
                backend,
                tolerate_metadata_errors,
                &metadata_cache,
            )
        });
        for (item, candidates) in work.into_iter().zip(loaded) {
            item?;
            for candidate in candidates? {
                db.insert_candidate(candidate);
            }
        }

        Ok(Self {
            name,
            root_role,
            priority,
            db,
        })
    }
}

/// Regenerates the `metadata/md5-cache/<cat>/<pf>` cache for the repository at
/// `root`, writing one `KEY=value`-per-line entry per package (the keys emerge
/// reads: EAPI, SLOT, KEYWORDS, IUSE, and the dependency variables). Returns the
/// number of cache entries written.
///
/// Ebuild and eclass global metadata is evaluated statically. No repository
/// shell code is executed. Reference: `portage.cache.flat_hash`/`md5-cache`.
pub fn regen_md5_cache(root: impl AsRef<Path>) -> Result<usize, RepositoryError> {
    regen_md5_cache_with_backend(root, MetadataBackend::Bounded)
}

/// Regenerates md5-cache entries with an explicit metadata evaluator.
pub fn regen_md5_cache_with_backend(
    root: impl AsRef<Path>,
    backend: MetadataBackend,
) -> Result<usize, RepositoryError> {
    let root = root.as_ref();
    if !root.is_dir() {
        return Err(RepositoryError::MissingRoot(root.to_path_buf()));
    }
    let name = repository_name(root)?;
    let cache_root = root.join("metadata").join("md5-cache");
    let metadata_cache =
        metadata_eval::MetadataCache::new(root, &name, Path::new(DEFAULT_PORTAGE_TMPDIR).into());
    let mut count = 0usize;

    for category in read_dir_sorted(root)? {
        let category_path = root.join(&category);
        if !category_path.is_dir() || is_reserved_top_dir(&category) {
            continue;
        }
        for package in read_dir_sorted(&category_path)? {
            let package_path = category_path.join(&package);
            if !package_path.is_dir() {
                continue;
            }
            for file in read_dir_sorted(&package_path)? {
                let Some(stem) = file.strip_suffix(".ebuild") else {
                    continue;
                };
                let Some(version) = stem.strip_prefix(&format!("{package}-")) else {
                    continue;
                };
                let ebuild_path = package_path.join(&file);
                let metadata =
                    metadata_cache.evaluate(&ebuild_path, &category, &package, version, backend)?;
                let entry_dir = cache_root.join(&category);
                std::fs::create_dir_all(&entry_dir).map_err(|error| {
                    RepositoryError::Io(format!("{}: {error}", entry_dir.display()))
                })?;
                let entry_path = entry_dir.join(stem);
                std::fs::write(&entry_path, metadata.cache_body()).map_err(|error| {
                    RepositoryError::Io(format!("{}: {error}", entry_path.display()))
                })?;
                count += 1;
            }
        }
    }
    Ok(count)
}

/// Top-level repository directories that are not package categories.
fn is_reserved_top_dir(name: &str) -> bool {
    matches!(
        name,
        "profiles" | "metadata" | "eclass" | "licenses" | "scripts"
    ) || name.starts_with('.')
}

/// Reads the repository identifier from `profiles/repo_name` without loading
/// package metadata.
pub fn repository_name(root: impl AsRef<Path>) -> Result<String, RepositoryError> {
    let root = root.as_ref();
    let path = root.join("profiles").join("repo_name");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let name = text.lines().next().unwrap_or("").trim().to_string();
            if name.is_empty() {
                Err(RepositoryError::MissingRepoName(path))
            } else {
                Ok(name)
            }
        }
        Err(_) => Err(RepositoryError::MissingRepoName(path)),
    }
}

/// Reads the direct repository masters declared by `metadata/layout.conf`.
/// A missing file or missing `masters` key means that the repository has no
/// explicit masters.
pub fn repository_masters(root: impl AsRef<Path>) -> Result<Vec<String>, RepositoryError> {
    let path = root.as_ref().join("metadata/layout.conf");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(RepositoryError::Io(format!("{}: {error}", path.display()))),
    };
    for raw in text.lines() {
        let line = raw.split_once('#').map_or(raw, |(line, _)| line).trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "masters" {
            return Ok(value.split_whitespace().map(str::to_string).collect());
        }
    }
    Ok(Vec::new())
}

fn read_dir_sorted(path: &Path) -> Result<Vec<String>, RepositoryError> {
    let mut names = Vec::new();
    let entries = std::fs::read_dir(path)
        .map_err(|err| RepositoryError::Io(format!("{}: {err}", path.display())))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| RepositoryError::Io(format!("{}: {err}", path.display())))?;
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// One `<package>-<version>.ebuild` file of a package directory, with the
/// md5-cache entry that would describe it.
struct EbuildFile {
    identity: PackageIdentity,
    ebuild_path: PathBuf,
    cache_entry: PathBuf,
    version: String,
}

/// Lists the ebuilds of one package directory in filename order. The version
/// is the filename stem minus the package-name prefix; files that are not
/// `<package>-*.ebuild` are skipped (portdbapi.cp_list's layout).
fn list_ebuilds(
    pkg_path: &Path,
    cache_root: &Path,
    category: &str,
    package: &str,
    candidate_context: CandidateContext<'_>,
) -> Result<Vec<EbuildFile>, RepositoryError> {
    let mut ebuilds = Vec::new();
    for file in read_dir_sorted(pkg_path)? {
        let Some(stem) = file.strip_suffix(".ebuild") else {
            continue;
        };
        let Some(version) = stem.strip_prefix(&format!("{package}-")) else {
            continue;
        };
        let pf = format!("{package}-{version}");
        ebuilds.push(EbuildFile {
            identity: PackageIdentity::new(
                format!("{category}/{pf}"),
                candidate_context.repository,
                candidate_context.root_role,
                DbKind::Ebuild,
            ),
            cache_entry: cache_root.join(category).join(&pf),
            ebuild_path: pkg_path.join(&file),
            version: version.to_string(),
        });
    }
    Ok(ebuilds)
}

/// Reads one ebuild's metadata: the eclass-resolved md5-cache entry when it is
/// current, else the `backend` evaluator. With `tolerate_metadata_errors` a
/// failure of the bounded evaluator falls back to the sandboxed Bash
/// evaluator, and an ebuild nothing can read yields its [`CorruptMetadata`]
/// (Portage's failed `aux_get`); otherwise the error is returned.
#[allow(clippy::too_many_arguments)]
fn read_ebuild_metadata(
    metadata_cache: &metadata_eval::MetadataCache,
    ebuild_path: &Path,
    cache_entry: &Path,
    category: &str,
    package: &str,
    version: &str,
    repo_name: &str,
    backend: MetadataBackend,
    tolerate_metadata_errors: bool,
) -> Result<Result<PackageMetadata, CorruptMetadata>, RepositoryError> {
    match load_metadata(
        metadata_cache,
        ebuild_path,
        cache_entry,
        category,
        package,
        version,
        repo_name,
        backend,
    ) {
        Ok(metadata) => Ok(Ok(metadata)),
        Err(error) if !tolerate_metadata_errors => Err(error),
        Err(_) if backend == MetadataBackend::Bounded => Ok(evaluate_and_store(
            metadata_cache,
            ebuild_path,
            category,
            package,
            version,
            MetadataBackend::SandboxedBash,
        )
        .map(|evaluated| metadata_from_vars(&evaluated.entry_vars(), repo_name))
        .map_err(corrupt_metadata)),
        Err(error) => Ok(Err(corrupt_metadata(error))),
    }
}

/// The [`CorruptMetadata`] of an ebuild whose metadata evaluation failed:
/// a failed depend phase keeps what it printed.
fn corrupt_metadata(error: RepositoryError) -> CorruptMetadata {
    match error {
        RepositoryError::DependPhase { output, .. } => CorruptMetadata {
            depend_phase_output: output,
        },
        _ => CorruptMetadata::default(),
    }
}

/// Eagerly loads the ebuilds of one package directory. Best-effort bounded
/// loads go through [`lazy_package`] instead, so here a tolerated error only
/// arises with the sandboxed Bash backend.
#[allow(clippy::too_many_arguments)]
fn load_package(
    pkg_path: &Path,
    cache_root: &Path,
    category: &str,
    package: &str,
    candidate_context: CandidateContext<'_>,
    backend: MetadataBackend,
    tolerate_metadata_errors: bool,
    metadata_cache: &metadata_eval::MetadataCache,
) -> Result<Vec<PackageCandidate>, RepositoryError> {
    let mut candidates = Vec::new();
    for ebuild in list_ebuilds(pkg_path, cache_root, category, package, candidate_context)? {
        let Ok(metadata) = read_ebuild_metadata(
            metadata_cache,
            &ebuild.ebuild_path,
            &ebuild.cache_entry,
            category,
            package,
            &ebuild.version,
            candidate_context.repository,
            backend,
            tolerate_metadata_errors,
        )?
        else {
            continue;
        };
        candidates.push(PackageCandidate::new(
            ebuild.identity,
            metadata,
            candidate_context.priority,
        ));
    }
    Ok(candidates)
}

/// Lists the ebuilds of one package directory as lazy candidates whose
/// metadata is read on first use by [`read_ebuild_metadata`] in best-effort
/// bounded mode (an ebuild nothing can read loads as its
/// [`CorruptMetadata`]).
fn lazy_package(
    repository: &std::sync::Arc<LazyRepository>,
    category: &str,
    package: &str,
    candidate_context: CandidateContext<'_>,
) -> Result<Vec<LazyCandidate>, RepositoryError> {
    let priority = candidate_context.priority;
    let ebuilds = list_ebuilds(
        &repository.root.join(category).join(package),
        &repository.cache_root,
        category,
        package,
        candidate_context,
    )?;
    // What the loads of the package's ebuilds share, held once: a tree has
    // tens of thousands of ebuilds, and each stays listed for the whole run.
    let shared = std::sync::Arc::new(LazyPackage {
        repository: std::sync::Arc::clone(repository),
        category: category.into(),
        package: package.into(),
    });
    Ok(ebuilds
        .into_iter()
        .map(|ebuild| {
            let shared = std::sync::Arc::clone(&shared);
            let version = ebuild.version.into_boxed_str();
            LazyCandidate::new(ebuild.identity, priority, move || {
                let LazyPackage {
                    repository,
                    category,
                    package,
                } = shared.as_ref();
                let pf = format!("{package}-{version}");
                let package_dir = repository.root.join(&**category).join(&**package);
                let metadata = read_ebuild_metadata(
                    &repository.metadata_cache,
                    &package_dir.join(format!("{pf}.ebuild")),
                    &repository.cache_root.join(&**category).join(&pf),
                    category,
                    package,
                    &version,
                    &repository.name,
                    MetadataBackend::Bounded,
                    true,
                )
                .unwrap_or_else(|error| Err(corrupt_metadata(error)))
                .map_err(std::sync::Arc::new)?;
                // LazyCandidate::loaded sets the identity it was listed with.
                let identity = PackageIdentity::new(
                    format!("{category}/{pf}"),
                    repository.name.as_str(),
                    RootRole::Running,
                    DbKind::Ebuild,
                );
                Ok(PackageCandidate::new(identity, metadata, priority))
            })
        })
        .collect())
}

/// The repository a lazy candidate reads its metadata from.
struct LazyRepository {
    root: PathBuf,
    cache_root: PathBuf,
    name: String,
    metadata_cache: std::sync::Arc<metadata_eval::MetadataCache>,
}

/// One package directory of a repository, shared by its lazy candidates.
struct LazyPackage {
    repository: std::sync::Arc<LazyRepository>,
    category: Box<str>,
    package: Box<str>,
}

#[allow(clippy::too_many_arguments)]
fn load_metadata(
    metadata_cache: &metadata_eval::MetadataCache,
    ebuild_path: &Path,
    cache_entry: &Path,
    category: &str,
    package: &str,
    version: &str,
    repo_name: &str,
    backend: MetadataBackend,
) -> Result<PackageMetadata, RepositoryError> {
    if let Ok(cache_text) = std::fs::read_to_string(cache_entry)
        && metadata_cache.cache_is_current(ebuild_path, &cache_text)?
    {
        return Ok(parse_md5_cache_entry(&cache_text, repo_name));
    }
    let pf = format!("{package}-{version}");
    if let Some(vars) = metadata_cache.depcache_vars(ebuild_path, category, &pf) {
        return Ok(metadata_from_vars(&vars, repo_name));
    }
    if let Some(eapi) = metadata_eval::unsupported_head_eapi(metadata_cache, ebuild_path) {
        let vars = HashMap::from([("EAPI".to_string(), eapi)]);
        return Ok(metadata_from_vars(&vars, repo_name));
    }
    let evaluated = evaluate_and_store(
        metadata_cache,
        ebuild_path,
        category,
        package,
        version,
        backend,
    )?;
    Ok(metadata_from_vars(&evaluated.entry_vars(), repo_name))
}

/// Evaluates an ebuild's metadata and, like `EbuildMetadataPhase` handing
/// its result to `portdbapi._write_cache`, stores it in the dependency cache.
fn evaluate_and_store(
    metadata_cache: &metadata_eval::MetadataCache,
    ebuild_path: &Path,
    category: &str,
    package: &str,
    version: &str,
    backend: MetadataBackend,
) -> Result<metadata_eval::EvaluatedMetadata, RepositoryError> {
    let evaluated = metadata_cache.evaluate(ebuild_path, category, package, version, backend)?;
    metadata_cache.store_depcache(category, &format!("{package}-{version}"), &evaluated);
    Ok(evaluated)
}

/// Parses an md5-cache entry (`KEY=value` per line, eclass-resolved) into
/// [`PackageMetadata`]. Unlike the ebuild parser, values are already final —
/// no shell expansion is needed.
fn parse_md5_cache_entry(text: &str, repo_name: &str) -> PackageMetadata {
    let mut vars: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            vars.insert(key.to_string(), value.to_string());
        }
    }
    if let Some(inherited) = vars
        .get("_eclasses_")
        .and_then(|value| metadata_eval::inherited_from_cache(value))
    {
        vars.insert("INHERITED".to_string(), inherited);
    }
    metadata_from_vars(&vars, repo_name)
}

/// Builds [`PackageMetadata`] from a resolved `KEY -> value` map (shared by the
/// md5-cache and ebuild paths).
fn metadata_from_vars(vars: &HashMap<String, String>, repo_name: &str) -> PackageMetadata {
    let tokens = |key: &str| -> Vec<String> {
        vars.get(key)
            .map(|v| v.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default()
    };
    let raw_iuse = tokens("IUSE");
    let (slot, sub_slot) = split_slot(vars.get("SLOT").map(String::as_str).unwrap_or("0"));
    let mut deps = std::collections::BTreeMap::new();
    for key in METADATA_KEYS {
        if let Some(value) = vars.get(*key) {
            deps.insert((*key).to_string(), value.clone());
        }
    }
    PackageMetadata {
        slot: Some(slot),
        sub_slot,
        repo: Some(repo_name.to_string()),
        eapi: Some(vars.get("EAPI").cloned().unwrap_or_else(|| "0".to_string())),
        iuse: raw_iuse
            .iter()
            .map(|flag| strip_iuse_default(flag))
            .collect(),
        use_enabled: raw_iuse
            .iter()
            .filter_map(|flag| flag.strip_prefix('+').map(str::to_string))
            .collect(),
        keywords: tokens("KEYWORDS"),
        deps,
    }
}

/// Raw metadata retained for dependency and visibility evaluation.
const METADATA_KEYS: &[&str] = &[
    // Raw IUSE keeps the `+`/`-` defaults that visibility checks against EAPI.
    "IUSE",
    // Raw SLOT keeps the value Package.__init__ validates against the EAPI's
    // slot regex (versions._get_slot_re).
    "SLOT",
    "DEPEND",
    "RDEPEND",
    "PDEPEND",
    "BDEPEND",
    "IDEPEND",
    "REQUIRED_USE",
    "SRC_URI",
    "HOMEPAGE",
    "DESCRIPTION",
    "CHOST",
    "LICENSE",
    "PROPERTIES",
    "RESTRICT",
    "DEFINED_PHASES",
    "INHERIT",
    "INHERITED",
];

/// Strips a leading `+`/`-` default marker from an IUSE token (`+foo` -> `foo`).
fn strip_iuse_default(token: &str) -> String {
    token.trim_start_matches(['+', '-']).to_string()
}

fn split_slot(slot: &str) -> (String, Option<String>) {
    match slot.split_once('/') {
        Some((s, sub)) => (s.to_string(), Some(sub.to_string())),
        None => (slot.to_string(), None),
    }
}

// ---------------------------------------------------------------------------
// Repository-provided fetch mirror metadata
// ---------------------------------------------------------------------------

/// Incrementally stacked `profiles/thirdpartymirrors` groups. Repository roots
/// are consumed in the exact precedence order supplied by the caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepositoryMirrors {
    groups: BTreeMap<String, Vec<String>>,
}

impl RepositoryMirrors {
    pub fn load<I, P>(roots: I) -> Result<Self, ConfigLoadError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut layers = Vec::new();
        for root in roots {
            let mut reader = RootedReader::new(root.as_ref())?;
            let path = reader.root().join("profiles/thirdpartymirrors");
            let Some((path, content)) = reader.read_optional(path)? else {
                continue;
            };
            let values = crate::util::grabdict(&content, true, false);
            validate_mirror_map(&path, &values)?;
            layers.push(Some(values));
        }
        Ok(Self {
            groups: crate::util::stack_dictlist(&layers, true, &[]),
        })
    }

    pub fn groups(&self) -> &BTreeMap<String, Vec<String>> {
        &self.groups
    }

    pub fn get(&self, name: &str) -> Option<&[String]> {
        self.groups.get(name).map(Vec::as_slice)
    }

    pub fn into_groups(self) -> BTreeMap<String, Vec<String>> {
        self.groups
    }
}

/// One supported distfiles mirror layout from mirror `layout.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirrorLayout {
    Flat,
    FilenameHash {
        algorithm: String,
        cutoffs: Vec<usize>,
    },
    ContentHash {
        algorithm: String,
        cutoffs: Vec<usize>,
    },
}

/// Ordered mirror layouts. Fetch uses the first layout supported by the
/// available filename/digests and falls back to flat layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorLayoutConfig {
    layouts: Vec<MirrorLayout>,
}

impl Default for MirrorLayoutConfig {
    fn default() -> Self {
        Self {
            layouts: vec![MirrorLayout::Flat],
        }
    }
}

impl MirrorLayoutConfig {
    pub fn parse(content: &str) -> Result<Self, ConfigLoadError> {
        parse_mirror_layout(Path::new("layout.conf"), content)
    }

    pub fn load(root: impl AsRef<Path>, path: impl AsRef<Path>) -> Result<Self, ConfigLoadError> {
        let mut reader = RootedReader::new(root)?;
        let path = reader.scoped_path(path.as_ref())?;
        let Some((path, content)) = reader.read_optional(path)? else {
            return Ok(Self::default());
        };
        parse_mirror_layout(&path, &content)
    }

    pub fn layouts(&self) -> &[MirrorLayout] {
        &self.layouts
    }

    pub fn serialized(&self) -> Vec<Vec<String>> {
        self.layouts
            .iter()
            .map(|layout| match layout {
                MirrorLayout::Flat => vec!["flat".to_string()],
                MirrorLayout::FilenameHash { algorithm, cutoffs } => vec![
                    "filename-hash".to_string(),
                    algorithm.clone(),
                    cutoffs
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(":"),
                ],
                MirrorLayout::ContentHash { algorithm, cutoffs } => vec![
                    "content-hash".to_string(),
                    algorithm.clone(),
                    cutoffs
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(":"),
                ],
            })
            .collect()
    }

    /// Returns the relative mirror path for a distfile. Content-hash layouts
    /// are skipped when the requested digest is unavailable.
    pub fn path_for(
        &self,
        filename: &str,
        digests: &BTreeMap<String, String>,
    ) -> Result<PathBuf, ConfigLoadError> {
        validate_distfile_name(filename)?;
        for layout in &self.layouts {
            match layout {
                MirrorLayout::Flat => return Ok(PathBuf::from(filename)),
                MirrorLayout::FilenameHash { algorithm, cutoffs } => {
                    let digest = crate::manifest::checksum_str(filename.as_bytes(), algorithm)
                        .expect("layout algorithms are validated while parsing");
                    return hashed_mirror_path(&digest, filename, cutoffs);
                }
                MirrorLayout::ContentHash { algorithm, cutoffs } => {
                    let Some(digest) = digest_value(digests, algorithm) else {
                        continue;
                    };
                    validate_digest(algorithm, digest)?;
                    return hashed_mirror_path(digest, digest, cutoffs);
                }
            }
        }
        Ok(PathBuf::from(filename))
    }
}

/// Portage refreshes remote mirror layout metadata at least once per day.
pub const MIRROR_LAYOUT_CACHE_TTL_SECS: u64 = 86_400;
const MAX_MIRROR_LAYOUT_CACHE_ENTRIES: usize = 4096;
const MAX_MIRROR_LAYOUTS_PER_ENTRY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorLayoutCacheEntry {
    pub fetched_at: u64,
    pub layout: MirrorLayoutConfig,
}

/// Persistent metadata cache compatible with Portage's
/// `{mirror: [timestamp, serialized-layouts]}` representation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorLayoutCache {
    entries: BTreeMap<String, MirrorLayoutCacheEntry>,
}

impl MirrorLayoutCache {
    pub fn load(root: impl AsRef<Path>, path: impl AsRef<Path>) -> Result<Self, ConfigLoadError> {
        let mut reader = RootedReader::new(root)?;
        let path = reader.scoped_path(path.as_ref())?;
        let Some((path, content)) = reader.read_optional(path)? else {
            return Ok(Self::default());
        };
        let document = serde_json::from_str::<serde_json::Value>(&content).map_err(|error| {
            mirror_layout_error(&path, 0, format!("invalid mirror layout cache: {error}"))
        })?;
        let object = document.as_object().ok_or_else(|| {
            mirror_layout_error(&path, 0, "mirror layout cache root is not an object")
        })?;
        if object.len() > MAX_MIRROR_LAYOUT_CACHE_ENTRIES {
            return Err(mirror_layout_error(
                &path,
                0,
                format!("mirror layout cache exceeds {MAX_MIRROR_LAYOUT_CACHE_ENTRIES} entries"),
            ));
        }
        let mut entries = BTreeMap::new();
        for (mirror, raw_entry) in object {
            validate_mirror_cache_key(&path, mirror)?;
            let fields = raw_entry
                .as_array()
                .filter(|fields| fields.len() == 2)
                .ok_or_else(|| {
                    mirror_layout_error(&path, 0, format!("invalid cache entry for {mirror:?}"))
                })?;
            let fetched_at = json_timestamp(&path, mirror, &fields[0])?;
            let layout = mirror_layout_from_json(&path, mirror, &fields[1])?;
            entries.insert(
                mirror.clone(),
                MirrorLayoutCacheEntry { fetched_at, layout },
            );
        }
        Ok(Self { entries })
    }

    pub fn save(
        &self,
        root: impl AsRef<Path>,
        path: impl AsRef<Path>,
    ) -> Result<PathBuf, ConfigLoadError> {
        let reader = RootedReader::new(root)?;
        let document = self
            .entries
            .iter()
            .map(|(mirror, entry)| {
                (
                    mirror.clone(),
                    serde_json::json!([entry.fetched_at, entry.layout.serialized()]),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        let encoded =
            serde_json::to_vec(&serde_json::Value::Object(document)).map_err(|error| {
                mirror_layout_error(
                    path.as_ref(),
                    0,
                    format!("cannot encode mirror layout cache: {error}"),
                )
            })?;
        reader.write_atomic(path, &encoded)
    }

    pub fn entries(&self) -> &BTreeMap<String, MirrorLayoutCacheEntry> {
        &self.entries
    }

    pub fn get(&self, mirror: &str) -> Option<&MirrorLayoutCacheEntry> {
        self.entries.get(mirror)
    }

    pub fn fresh_layout(&self, mirror: &str, now: u64) -> Option<&MirrorLayoutConfig> {
        self.entries
            .get(mirror)
            .filter(|entry| entry.fetched_at >= now.saturating_sub(MIRROR_LAYOUT_CACHE_TTL_SECS))
            .map(|entry| &entry.layout)
    }

    pub fn insert(
        &mut self,
        mirror: impl Into<String>,
        fetched_at: u64,
        layout: MirrorLayoutConfig,
    ) -> Result<Option<MirrorLayoutCacheEntry>, ConfigLoadError> {
        let mirror = mirror.into();
        validate_mirror_cache_key(Path::new("mirror-layout-cache"), &mirror)?;
        if !self.entries.contains_key(&mirror)
            && self.entries.len() >= MAX_MIRROR_LAYOUT_CACHE_ENTRIES
        {
            return Err(mirror_layout_error(
                Path::new("mirror-layout-cache"),
                0,
                format!("mirror layout cache exceeds {MAX_MIRROR_LAYOUT_CACHE_ENTRIES} entries"),
            ));
        }
        Ok(self
            .entries
            .insert(mirror, MirrorLayoutCacheEntry { fetched_at, layout }))
    }
}

fn json_timestamp(
    path: &Path,
    mirror: &str,
    value: &serde_json::Value,
) -> Result<u64, ConfigLoadError> {
    value
        .as_u64()
        .or_else(|| {
            value.as_f64().and_then(|value| {
                (value.is_finite() && value >= 0.0 && value <= u64::MAX as f64)
                    .then(|| value.floor() as u64)
            })
        })
        .ok_or_else(|| {
            mirror_layout_error(path, 0, format!("invalid cache timestamp for {mirror:?}"))
        })
}

fn mirror_layout_from_json(
    path: &Path,
    mirror: &str,
    value: &serde_json::Value,
) -> Result<MirrorLayoutConfig, ConfigLoadError> {
    let layouts = value.as_array().ok_or_else(|| {
        mirror_layout_error(path, 0, format!("invalid cached layouts for {mirror:?}"))
    })?;
    if layouts.len() > MAX_MIRROR_LAYOUTS_PER_ENTRY {
        return Err(mirror_layout_error(
            path,
            0,
            format!("too many cached layouts for {mirror:?}"),
        ));
    }
    if layouts.is_empty() {
        return Ok(MirrorLayoutConfig::default());
    }
    let mut parsed = Vec::with_capacity(layouts.len());
    for raw_layout in layouts {
        let fields = raw_layout.as_array().ok_or_else(|| {
            mirror_layout_error(path, 0, format!("invalid cached layout for {mirror:?}"))
        })?;
        if fields.is_empty() || fields.len() > 3 {
            return Err(mirror_layout_error(
                path,
                0,
                format!("invalid cached layout for {mirror:?}"),
            ));
        }
        let fields = fields
            .iter()
            .map(|field| {
                field
                    .as_str()
                    .filter(|field| field.len() <= 128 && !field.chars().any(char::is_control))
                    .ok_or_else(|| {
                        mirror_layout_error(
                            path,
                            0,
                            format!("invalid cached layout field for {mirror:?}"),
                        )
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        parsed.push(parse_layout_entry(path, 0, &fields.join(" "))?);
    }
    Ok(MirrorLayoutConfig { layouts: parsed })
}

fn validate_mirror_cache_key(path: &Path, mirror: &str) -> Result<(), ConfigLoadError> {
    if mirror.is_empty() || mirror.len() > 8192 || mirror.chars().any(char::is_control) {
        return Err(mirror_layout_error(
            path,
            0,
            format!("invalid mirror cache key {mirror:?}"),
        ));
    }
    Ok(())
}

fn parse_mirror_layout(path: &Path, content: &str) -> Result<MirrorLayoutConfig, ConfigLoadError> {
    let mut in_structure = false;
    let mut values = BTreeMap::<usize, (usize, String)>::new();
    for (index, raw) in content.lines().enumerate() {
        let line_number = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with('[') {
            let section = line
                .strip_prefix('[')
                .and_then(|value| value.strip_suffix(']'))
                .map(str::trim)
                .ok_or_else(|| mirror_layout_error(path, line_number, "invalid section"))?;
            in_structure = section.eq_ignore_ascii_case("structure");
            continue;
        }
        if !in_structure {
            return Err(mirror_layout_error(
                path,
                line_number,
                "mirror layout option outside [structure]",
            ));
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| mirror_layout_error(path, line_number, "expected index = layout"))?;
        let key = key
            .trim()
            .parse::<usize>()
            .map_err(|_| mirror_layout_error(path, line_number, "invalid layout index"))?;
        if values
            .insert(key, (line_number, value.trim().to_string()))
            .is_some()
        {
            return Err(mirror_layout_error(
                path,
                line_number,
                "duplicate layout index",
            ));
        }
    }
    if values.is_empty() {
        return Ok(MirrorLayoutConfig::default());
    }
    let mut layouts = Vec::new();
    for expected in 0..values.len() {
        let (line, value) = values.get(&expected).ok_or_else(|| {
            mirror_layout_error(path, 0, format!("missing layout index {expected}"))
        })?;
        layouts.push(parse_layout_entry(path, *line, value)?);
    }
    Ok(MirrorLayoutConfig { layouts })
}

fn parse_layout_entry(
    path: &Path,
    line: usize,
    value: &str,
) -> Result<MirrorLayout, ConfigLoadError> {
    let fields: Vec<&str> = value.split_whitespace().collect();
    match fields.as_slice() {
        ["flat"] => Ok(MirrorLayout::Flat),
        [
            kind @ ("filename-hash" | "content-hash"),
            algorithm,
            raw_cutoffs,
        ] => {
            let algorithm = algorithm.to_ascii_uppercase();
            if crate::manifest::checksum_str(b"", &algorithm).is_none() {
                return Err(mirror_layout_error(
                    path,
                    line,
                    format!("unsupported hash algorithm {algorithm:?}"),
                ));
            }
            let cutoffs = raw_cutoffs
                .split(':')
                .map(|value| {
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|value| value % 4 == 0)
                        .ok_or_else(|| {
                            mirror_layout_error(
                                path,
                                line,
                                format!("invalid hash cutoff {value:?}"),
                            )
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let digest_bits = crate::manifest::checksum_str(b"", &algorithm)
                .expect("validated")
                .len()
                * 4;
            if cutoffs.is_empty() || cutoffs.iter().sum::<usize>() > digest_bits {
                return Err(mirror_layout_error(
                    path,
                    line,
                    "hash cutoffs exceed the digest size",
                ));
            }
            if *kind == "filename-hash" {
                Ok(MirrorLayout::FilenameHash { algorithm, cutoffs })
            } else {
                Ok(MirrorLayout::ContentHash { algorithm, cutoffs })
            }
        }
        _ => Err(mirror_layout_error(
            path,
            line,
            format!("unsupported mirror layout {value:?}"),
        )),
    }
}

fn hashed_mirror_path(
    digest: &str,
    final_name: &str,
    cutoffs: &[usize],
) -> Result<PathBuf, ConfigLoadError> {
    let mut remaining = digest;
    let mut path = PathBuf::new();
    for cutoff in cutoffs {
        let characters = cutoff / 4;
        let prefix = remaining.get(..characters).ok_or_else(|| {
            mirror_layout_error(Path::new("layout.conf"), 0, "digest is shorter than layout")
        })?;
        path.push(prefix);
        remaining = &remaining[characters..];
    }
    path.push(final_name);
    Ok(path)
}

fn validate_distfile_name(filename: &str) -> Result<(), ConfigLoadError> {
    let path = Path::new(filename);
    if filename.is_empty()
        || filename.len() > 4096
        || filename.chars().any(char::is_control)
        || path.components().count() != 1
        || !matches!(
            path.components().next(),
            Some(std::path::Component::Normal(_))
        )
    {
        return Err(mirror_layout_error(
            Path::new("layout.conf"),
            0,
            format!("unsafe distfile name {filename:?}"),
        ));
    }
    Ok(())
}

fn digest_value<'a>(digests: &'a BTreeMap<String, String>, algorithm: &str) -> Option<&'a str> {
    digests
        .get(algorithm)
        .or_else(|| {
            digests
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(algorithm))
                .map(|(_, value)| value)
        })
        .map(String::as_str)
}

fn validate_digest(algorithm: &str, digest: &str) -> Result<(), ConfigLoadError> {
    let expected = crate::manifest::checksum_str(b"", algorithm)
        .expect("validated algorithm")
        .len();
    if digest.len() != expected || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(mirror_layout_error(
            Path::new("layout.conf"),
            0,
            format!("invalid {algorithm} digest"),
        ));
    }
    Ok(())
}

fn mirror_layout_error(path: &Path, line: usize, message: impl Into<String>) -> ConfigLoadError {
    ConfigLoadError::InvalidValue {
        path: path.to_path_buf(),
        line,
        message: message.into(),
    }
}
