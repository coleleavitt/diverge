use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::Read;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use super::{MetadataBackend, RepositoryError};

#[path = "repository_depcache.rs"]
mod depcache;

const ALWAYS_INCREMENTAL: &[&str] = &[
    "IUSE",
    "REQUIRED_USE",
    "DEPEND",
    "RDEPEND",
    "PDEPEND",
    "BDEPEND",
    "IDEPEND",
];

const MAX_SOURCE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TOTAL_ECLASS_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ECLASS_DEPTH: usize = 64;
const MAX_ECLASS_SOURCES: usize = 1024;
const MAX_MASTER_REPOSITORIES: usize = 64;
const MAX_STATEMENTS: usize = 131_072;
const MAX_TOTAL_STATEMENTS: usize = 1_048_576;
const MAX_EXECUTED_STATEMENTS: usize = 1_048_576;
const MAX_LOOP_ITERATIONS: usize = 4096;
const MAX_CONTROL_DEPTH: usize = 64;
const MAX_CASE_PATTERNS: usize = 1024;
const MAX_EXPANSION_DEPTH: usize = 32;
const MAX_ARITHMETIC_DEPTH: usize = 64;
const MAX_ARITHMETIC_OPERATIONS: usize = 4096;
const MAX_ARRAY_ELEMENTS: usize = 4096;
const MAX_ARRAY_INDEX: usize = 65_535;
const MAX_VALUE_BYTES: usize = 1024 * 1024;
const MAX_PATTERN_BYTES: usize = 4096;
const MAX_GLOB_CANDIDATES: usize = 65_536;
const MAX_SHELL_WORDS: usize = 4096;
const LITERAL_DOLLAR: char = '\u{e000}';
const QUOTED_DOLLAR: char = '\u{e001}';
const QUOTED_WORD: char = '\u{e002}';
const INTERNAL_PARAMETER_PREFIX: &str = "\0diverge-parameter:";
const INTERNAL_STATUS: &str = "\0diverge-status";
const INTERNAL_ZERO: &str = "\0diverge-zero";

type IndexedArrays = BTreeMap<String, BTreeMap<usize, String>>;
type AssociativeArrays = BTreeMap<String, BTreeMap<String, String>>;

#[derive(Default)]
struct ShellArrays {
    indexed: IndexedArrays,
    associative: AssociativeArrays,
}

impl Deref for ShellArrays {
    type Target = IndexedArrays;

    fn deref(&self) -> &Self::Target {
        &self.indexed
    }
}

impl DerefMut for ShellArrays {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.indexed
    }
}

const CACHE_KEYS: &[&str] = &[
    "DEPEND",
    "RDEPEND",
    "SLOT",
    "SRC_URI",
    "RESTRICT",
    "HOMEPAGE",
    "LICENSE",
    "DESCRIPTION",
    "KEYWORDS",
    "IUSE",
    "REQUIRED_USE",
    "PDEPEND",
    "BDEPEND",
    "EAPI",
    "PROPERTIES",
    "DEFINED_PHASES",
    "IDEPEND",
    "INHERIT",
];

const PHASES: &[&str] = &[
    "src_compile",
    "pkg_config",
    "src_configure",
    "pkg_info",
    "src_install",
    "pkg_nofetch",
    "pkg_postinst",
    "pkg_postrm",
    "pkg_preinst",
    "src_prepare",
    "pkg_prerm",
    "pkg_pretend",
    "pkg_setup",
    "src_test",
    "src_unpack",
];

#[derive(Debug)]
pub(super) struct EvaluatedMetadata {
    vars: BTreeMap<String, String>,
    ebuild_md5: String,
    eclasses: Vec<EclassProvenance>,
    sources: Vec<SourceProvenance>,
}

#[derive(Debug, Clone)]
struct EclassProvenance {
    name: String,
    md5: String,
    mtime_ns: u128,
    /// The `eclass` directory the eclass was found in (Portage's
    /// `hashed_path.eclass_dir`).
    dir: PathBuf,
}

#[derive(Debug, Clone)]
struct SourceProvenance {
    id: String,
    md5: String,
    mtime_ns: u128,
}

impl EvaluatedMetadata {
    /// The variables this metadata reads as. A dependency cache entry drops
    /// empty values, so they are dropped here too, and a cache hit and a
    /// fresh evaluation describe the package the same way. (Variables the
    /// entry does not store at all, such as an ebuild's own CHOST, are kept
    /// as before.)
    pub(super) fn entry_vars(&self) -> HashMap<String, String> {
        self.vars
            .iter()
            .filter(|(key, value)| !(value.is_empty() && CACHE_KEYS.contains(&key.as_str())))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    pub(super) fn cache_body(&self) -> String {
        let mut fields = BTreeMap::new();
        for key in CACHE_KEYS {
            if let Some(value) = self.vars.get(*key) {
                let value = normalize(value);
                if !value.is_empty() {
                    fields.insert((*key).to_string(), value);
                }
            }
        }
        if !self.eclasses.is_empty() {
            let ordered = self
                .eclasses
                .iter()
                .map(|eclass| (eclass.name.as_str(), eclass))
                .collect::<BTreeMap<_, _>>();
            fields.insert(
                "_eclasses_".to_string(),
                ordered
                    .values()
                    .flat_map(|eclass| [eclass.name.as_str(), eclass.md5.as_str()])
                    .collect::<Vec<_>>()
                    .join("\t"),
            );
            fields.insert(
                "_eclass_mtimes_".to_string(),
                ordered
                    .values()
                    .flat_map(|eclass| [eclass.name.clone(), eclass.mtime_ns.to_string()])
                    .collect::<Vec<_>>()
                    .join("\t"),
            );
        }
        if !self.sources.is_empty() {
            let ordered = self
                .sources
                .iter()
                .map(|source| (source.id.as_str(), source))
                .collect::<BTreeMap<_, _>>();
            fields.insert(
                "_sources_".to_string(),
                ordered
                    .values()
                    .flat_map(|source| [source.id.as_str(), source.md5.as_str()])
                    .collect::<Vec<_>>()
                    .join("\t"),
            );
            fields.insert(
                "_source_mtimes_".to_string(),
                ordered
                    .values()
                    .flat_map(|source| [source.id.clone(), source.mtime_ns.to_string()])
                    .collect::<Vec<_>>()
                    .join("\t"),
            );
        }
        fields.insert("_md5_".to_string(), self.ebuild_md5.clone());

        let mut body = String::new();
        for (key, value) in fields {
            body.push_str(&key);
            body.push('=');
            body.push_str(&value);
            body.push('\n');
        }
        body
    }
}

/// Per-repository state shared by every ebuild of one load: the canonical
/// root, the discovered eclass lookup and the memoized eclass sources. Portage
/// likewise discovers a repository's eclass_cache once and hashes each eclass
/// once (`portage.eclass_cache.cache`), instead of once per cache entry.
#[derive(Debug)]
pub(super) struct MetadataCache {
    repo_root: PathBuf,
    /// `PORTAGE_REPO_NAME` in the depend phase.
    repo_name: String,
    /// The directories the depend phase runs with.
    depend_phase: crate::repository::DependPhaseDirs,
    canonical_root: Mutex<Option<PathBuf>>,
    lookup: Mutex<Option<EclassLookup>>,
    depcache: Option<depcache::DepCache>,
    /// The configured repositories by name, when the repository is loaded
    /// as one of them: its masters and eclass-overrides resolve through
    /// these instead of its sibling directories.
    configured: Option<BTreeMap<String, PathBuf>>,
}

impl MetadataCache {
    pub(super) fn new(
        repo_root: &Path,
        repo_name: &str,
        depend_phase: crate::repository::DependPhaseDirs,
    ) -> Self {
        Self {
            repo_root: repo_root.to_path_buf(),
            repo_name: repo_name.to_string(),
            depend_phase,
            canonical_root: Mutex::new(None),
            lookup: Mutex::new(None),
            depcache: None,
            configured: None,
        }
    }

    /// Resolve masters and eclass-overrides through the configured
    /// repositories (`RepoConfigLoader`'s prepos/treemap).
    pub(super) fn with_configured_repositories(
        mut self,
        configured: BTreeMap<String, PathBuf>,
    ) -> Self {
        self.configured = Some(configured);
        self
    }

    /// A cache that also reads and writes Portage's dependency cache under
    /// `depcachedir` (`PORTAGE_DEPCACHEDIR`), so emerge and diverge reuse
    /// each other's entries.
    pub(super) fn with_depcache(mut self, depcachedir: &Path) -> Self {
        self.depcache = self
            .canonical_root()
            .ok()
            .and_then(|root| depcache::DepCache::new(depcachedir, &root));
        self
    }

    /// `portdbapi._pull_valid_cache` after the pregenerated cache: the
    /// dependency cache entry of `<category>/<pf>`, when its EAPI is
    /// supported and `validate_entry` accepts it (the ebuild's md5 and the
    /// md5 of every eclass it inherited still match), as metadata variables.
    pub(super) fn depcache_vars(
        &self,
        ebuild_path: &Path,
        category: &str,
        pf: &str,
    ) -> Option<HashMap<String, String>> {
        self.valid_entry(self.depcache.as_ref()?, ebuild_path, category, pf)
    }

    fn valid_entry(
        &self,
        cache: &depcache::DepCache,
        ebuild_path: &Path,
        category: &str,
        pf: &str,
    ) -> Option<HashMap<String, String>> {
        let entry = cache.read(category, pf)?;
        let mut values = entry.values;
        let eapi = values.get("EAPI").map_or("", |eapi| eapi.trim());
        let eapi = if eapi.is_empty() { "0" } else { eapi }.to_string();
        supported_eapi_number(&eapi)?;
        values.insert("EAPI".to_string(), eapi);
        let canonical_root = self.canonical_root().ok()?;
        let ebuild = read_contained(&canonical_root, ebuild_path).ok()?;
        if md5(&ebuild.content) != entry.ebuild_md5 {
            return None;
        }
        let lookup = self.lookup(canonical_root).ok()?;
        for (name, expected) in &entry.eclasses {
            let (root, path) = lookup.find(name).ok()??;
            if lookup.memo.read(&root.path, &path).ok()?.md5 != *expected {
                return None;
            }
        }
        // porttree._aux_get_return: INHERITED is the cached eclasses' names.
        values.insert(
            "INHERITED".to_string(),
            entry
                .eclasses
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        );
        Some(values)
    }

    /// `portdbapi._write_cache` after `EbuildMetadataPhase`: stores freshly
    /// evaluated metadata in the dependency cache (a no-op without one).
    pub(super) fn store_depcache(&self, category: &str, pf: &str, metadata: &EvaluatedMetadata) {
        let Some(depcache) = &self.depcache else {
            return;
        };
        let supported = metadata
            .vars
            .get("EAPI")
            .is_some_and(|eapi| supported_eapi_number(eapi).is_some());
        if supported {
            depcache.write(
                category,
                pf,
                &depcache::entry_body(&metadata.vars, &metadata.eclasses, &metadata.ebuild_md5),
            );
        }
    }

    fn canonical_root(&self) -> Result<PathBuf, RepositoryError> {
        let mut cached = self
            .canonical_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(root) = cached.as_ref() {
            return Ok(root.clone());
        }
        let root = self.repo_root.canonicalize().map_err(|error| {
            RepositoryError::Io(format!("{}: {error}", self.repo_root.display()))
        })?;
        *cached = Some(root.clone());
        Ok(root)
    }

    /// The eclass lookup for this repository; a failed discovery is not
    /// cached, so every caller sees the same error it would have alone.
    fn lookup(&self, canonical_root: PathBuf) -> Result<EclassLookup, RepositoryError> {
        let mut cached = self
            .lookup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(lookup) = cached.as_ref() {
            return Ok(lookup.clone());
        }
        let lookup = EclassLookup::discover(canonical_root, self.configured.as_ref())?;
        *cached = Some(lookup.clone());
        Ok(lookup)
    }

    pub(super) fn evaluate(
        &self,
        ebuild_path: &Path,
        category: &str,
        package: &str,
        version: &str,
        backend: MetadataBackend,
    ) -> Result<EvaluatedMetadata, RepositoryError> {
        match backend {
            MetadataBackend::Bounded => {
                evaluate_bounded(self, ebuild_path, category, package, version)
            }
            MetadataBackend::SandboxedBash => {
                evaluate_bash(self, ebuild_path, category, package, version)
            }
        }
    }
}

/// Eclass sources read during one repository load, keyed by canonical path
/// and revalidated against the file's size and mtime on every reuse.
#[derive(Debug, Default)]
struct SourceMemo {
    files: Mutex<HashMap<PathBuf, Arc<MemoizedSource>>>,
}

#[derive(Debug)]
struct MemoizedSource {
    content: Vec<u8>,
    mtime_ns: u128,
    md5: String,
}

impl SourceMemo {
    fn read(&self, root: &Path, path: &Path) -> Result<Arc<MemoizedSource>, RepositoryError> {
        if let Ok(canonical) = path.canonicalize()
            && canonical.starts_with(root)
            && let Ok(metadata) = std::fs::metadata(&canonical)
            && metadata.is_file()
        {
            let mtime_ns = metadata
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_nanos());
            let files = self
                .files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(source) = files.get(&canonical)
                && source.content.len() as u64 == metadata.len()
                && source.mtime_ns == mtime_ns
            {
                return Ok(Arc::clone(source));
            }
        }
        let source = read_contained(root, path)?;
        let memoized = Arc::new(MemoizedSource {
            md5: md5(&source.content),
            content: source.content,
            mtime_ns: source.mtime_ns,
        });
        if let Ok(canonical) = path.canonicalize() {
            self.files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(canonical, Arc::clone(&memoized));
        }
        Ok(memoized)
    }
}

fn evaluate_bounded(
    cache: &MetadataCache,
    ebuild_path: &Path,
    category: &str,
    package: &str,
    version: &str,
) -> Result<EvaluatedMetadata, RepositoryError> {
    let canonical_root = cache.canonical_root()?;
    let ebuild = read_contained(&canonical_root, ebuild_path)?;
    let ebuild_md5 = md5(&ebuild.content);
    let ebuild_text = String::from_utf8_lossy(&ebuild.content);
    let eapi = parse_eapi_head(&ebuild_text, ebuild_path)?;
    let lookup = cache.lookup(canonical_root)?;

    let mut evaluator = Evaluator::new(lookup, category, package, version, ebuild_path, eapi);
    evaluator.evaluate_source(&ebuild_text, ebuild_path, Source::Ebuild)?;
    evaluator.finish(ebuild_md5)
}

fn evaluate_bash(
    cache: &MetadataCache,
    ebuild_path: &Path,
    category: &str,
    package: &str,
    version: &str,
) -> Result<EvaluatedMetadata, RepositoryError> {
    let canonical_root = cache.canonical_root()?;
    let canonical_ebuild = ebuild_path
        .canonicalize()
        .map_err(|error| RepositoryError::Io(format!("{}: {error}", ebuild_path.display())))?;
    if !canonical_ebuild.starts_with(&canonical_root) {
        return Err(RepositoryError::UnsafePath(canonical_ebuild));
    }
    let ebuild = read_contained(&canonical_root, &canonical_ebuild)?;
    let ebuild_md5 = md5(&ebuild.content);
    let ebuild_text = String::from_utf8_lossy(&ebuild.content);
    let eapi = parse_eapi_head(&ebuild_text, &canonical_ebuild)?;
    let lookup = cache.lookup(canonical_root.clone())?;
    let roots = lookup
        .roots
        .iter()
        .map(|root| root.path.clone())
        .collect::<Vec<_>>();
    if !roots.contains(&canonical_root) {
        return Err(metadata_error(
            &canonical_ebuild,
            0,
            "repository root is not mounted",
        ));
    }
    let portdir_root = roots
        .iter()
        .position(|root| root == &lookup.portdir)
        .ok_or_else(|| metadata_error(&canonical_ebuild, 0, "PORTDIR root is not mounted"))?;
    // doebuild_environment: PORTAGE_BUILDDIR is
    // realpath(PORTAGE_TMPDIR)/portage/CATEGORY/PF.
    let portage_tmpdir = &cache.depend_phase.portage_tmpdir;
    let builddir = portage_tmpdir
        .canonicalize()
        .unwrap_or_else(|_| portage_tmpdir.clone())
        .join("portage")
        .join(category)
        .join(format!("{package}-{version}"));
    let mut vars = crate::runtime::block_on(crate::repository_bash::evaluate(
        crate::repository_bash::BashRequest {
            roots: &roots,
            portdir_root,
            ebuild_path: &canonical_ebuild,
            category,
            package,
            version,
            eapi: &eapi,
            repo_name: &cache.repo_name,
            builddir: &builddir,
            portage_pym_path: cache.depend_phase.portage_pym_path.as_deref(),
        },
    ))?
    .vars;

    if vars.get("EAPI") != Some(&eapi) || supported_eapi_number(&eapi).is_none() {
        return Err(metadata_error(
            &canonical_ebuild,
            0,
            "sandboxed Bash metadata returned an invalid EAPI",
        ));
    }

    let inherited_names = vars
        .get("INHERITED")
        .map_or("", String::as_str)
        .split_whitespace()
        .collect::<Vec<_>>();
    if inherited_names.len() > MAX_ECLASS_SOURCES {
        return Err(metadata_error(
            &canonical_ebuild,
            0,
            format!("inherited eclasses exceed {MAX_ECLASS_SOURCES}-entry limit"),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut total_bytes = 0_u64;
    let mut eclasses = Vec::with_capacity(inherited_names.len());
    for name in inherited_names {
        if !valid_eclass_name(name) || !seen.insert(name.to_string()) {
            return Err(metadata_error(
                &canonical_ebuild,
                0,
                format!("invalid inherited eclass '{name}'"),
            ));
        }
        let Some((root, path)) = lookup.find(name)? else {
            return Err(RepositoryError::MissingEclass {
                name: name.to_string(),
                path: canonical_root.join("eclass").join(format!("{name}.eclass")),
            });
        };
        let source = lookup.memo.read(&root.path, &path)?;
        total_bytes = total_bytes
            .checked_add(source.content.len() as u64)
            .ok_or_else(|| metadata_error(&path, 0, "inherited eclass byte count overflow"))?;
        if total_bytes > MAX_TOTAL_ECLASS_BYTES {
            return Err(metadata_error(
                &path,
                0,
                format!(
                    "inherited eclass content exceeds {MAX_TOTAL_ECLASS_BYTES}-byte total limit"
                ),
            ));
        }
        eclasses.push(EclassProvenance {
            name: name.to_string(),
            md5: source.md5.clone(),
            mtime_ns: source.mtime_ns,
            dir: root.path.join("eclass"),
        });
    }
    for name in vars
        .get("INHERIT")
        .map_or("", String::as_str)
        .split_whitespace()
    {
        if !valid_eclass_name(name) || !seen.contains(name) {
            return Err(metadata_error(
                &canonical_ebuild,
                0,
                format!("invalid explicit inheritance '{name}'"),
            ));
        }
    }
    for key in CACHE_KEYS {
        if let Some(value) = vars.get_mut(*key) {
            *value = normalize(value);
        }
    }
    Ok(EvaluatedMetadata {
        vars,
        ebuild_md5,
        eclasses,
        sources: Vec::new(),
    })
}

/// Legacy fixture caches without hashes remain readable. Once provenance is
/// present, both the ebuild and every inherited eclass must still match.
impl MetadataCache {
    pub(super) fn cache_is_current(
        &self,
        ebuild_path: &Path,
        cache_text: &str,
    ) -> Result<bool, RepositoryError> {
        cache_is_current_with(self, ebuild_path, cache_text)
    }
}

fn cache_is_current_with(
    cache: &MetadataCache,
    ebuild_path: &Path,
    cache_text: &str,
) -> Result<bool, RepositoryError> {
    if cache_text.len() as u64 > MAX_SOURCE_BYTES {
        return Ok(false);
    }
    let mut fields = BTreeMap::new();
    for line in cache_text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            return Ok(false);
        };
        if key.is_empty() || fields.insert(key, value).is_some() {
            return Ok(false);
        }
    }
    let Some(expected_ebuild) = fields.get("_md5_") else {
        return Ok(true);
    };
    let canonical_root = cache.canonical_root()?;
    if md5(&read_contained(&canonical_root, ebuild_path)?.content) != *expected_ebuild {
        return Ok(false);
    }

    let Some(serialized) = fields.get("_eclasses_") else {
        return Ok(!fields.contains_key("_eclass_mtimes_")
            && !fields.contains_key("_sources_")
            && !fields.contains_key("_source_mtimes_"));
    };
    let Some(expected_eclasses) = parse_pairs(serialized) else {
        return Ok(false);
    };
    let expected_mtimes = fields
        .get("_eclass_mtimes_")
        .and_then(|serialized| parse_pairs(serialized));
    if fields.contains_key("_eclass_mtimes_") && expected_mtimes.is_none() {
        return Ok(false);
    }
    let expected_mtimes = expected_mtimes.unwrap_or_default();
    if !expected_mtimes.is_empty() && expected_mtimes.keys().ne(expected_eclasses.keys()) {
        return Ok(false);
    }
    let lookup = cache.lookup(canonical_root)?;
    for (name, expected) in expected_eclasses {
        if !valid_eclass_name(name) {
            return Ok(false);
        }
        let Ok(Some((root, path))) = lookup.find(name) else {
            return Ok(false);
        };
        let Ok(source) = lookup.memo.read(&root.path, &path) else {
            return Ok(false);
        };
        if source.md5 != expected {
            return Ok(false);
        }
        if let Some(expected_mtime) = expected_mtimes.get(name)
            && expected_mtime.parse::<u128>().ok() != Some(source.mtime_ns)
        {
            return Ok(false);
        }
    }
    let Some(serialized) = fields.get("_sources_") else {
        return Ok(!fields.contains_key("_source_mtimes_"));
    };
    let Some(expected_sources) = parse_pairs(serialized) else {
        return Ok(false);
    };
    let expected_mtimes = fields
        .get("_source_mtimes_")
        .and_then(|serialized| parse_pairs(serialized));
    if fields.contains_key("_source_mtimes_") && expected_mtimes.is_none() {
        return Ok(false);
    }
    let expected_mtimes = expected_mtimes.unwrap_or_default();
    if !expected_mtimes.is_empty() && expected_mtimes.keys().ne(expected_sources.keys()) {
        return Ok(false);
    }
    for (id, expected) in expected_sources {
        let Ok(Some((root, path))) = lookup.find_source(id) else {
            return Ok(false);
        };
        let Ok(source) = read_contained(&root.path, &path) else {
            return Ok(false);
        };
        if md5(&source.content) != expected {
            return Ok(false);
        }
        if let Some(expected_mtime) = expected_mtimes.get(id)
            && expected_mtime.parse::<u128>().ok() != Some(source.mtime_ns)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn inherited_from_cache(serialized: &str) -> Option<String> {
    let pairs = parse_pairs(serialized)?;
    pairs
        .keys()
        .all(|name| valid_eclass_name(name))
        .then(|| pairs.keys().copied().collect::<Vec<_>>().join(" "))
}

fn parse_pairs(serialized: &str) -> Option<BTreeMap<&str, &str>> {
    let mut parsed = BTreeMap::new();
    let mut parts = serialized.split('\t');
    while let Some(key) = parts.next() {
        let value = parts.next()?;
        if parsed.len() >= MAX_ECLASS_SOURCES
            || key.is_empty()
            || value.is_empty()
            || parsed.insert(key, value).is_some()
        {
            return None;
        }
    }
    Some(parsed)
}

#[derive(Debug, Clone)]
struct EclassLookup {
    repo_root: PathBuf,
    roots: Vec<RepositoryRoot>,
    portdir: PathBuf,
    memo: Arc<SourceMemo>,
}

#[derive(Debug, Clone)]
struct RepositoryRoot {
    name: String,
    path: PathBuf,
}

#[derive(Default)]
struct LayoutEclassContext {
    masters: Vec<String>,
    overrides: Vec<String>,
}

impl EclassLookup {
    fn discover(
        repo_root: PathBuf,
        configured: Option<&BTreeMap<String, PathBuf>>,
    ) -> Result<Self, RepositoryError> {
        let mut context = layout_eclass_context(&repo_root)?;
        let current_name = repository_name_if_present(&repo_root)?.ok_or_else(|| {
            RepositoryError::MissingRepoName(repo_root.join("profiles/repo_name"))
        })?;
        if !valid_repo_name(&current_name) {
            return Err(metadata_error(
                &repo_root.join("profiles/repo_name"),
                0,
                format!("invalid repository name '{current_name}'"),
            ));
        }
        let wanted = context
            .masters
            .iter()
            .chain(&context.overrides)
            .collect::<BTreeSet<_>>();
        let mut found = BTreeMap::from([(current_name.clone(), repo_root.clone())]);
        if let Some(configured) = configured {
            // RepoConfigLoader (portage/repository/config.py:1244-1261,
            // 1279-1295): a masters or eclass-overrides name that is not a
            // configured repository is dropped (with an "Unavailable
            // repository" error), the rest resolve to their locations.
            for name in wanted {
                if let Some(location) = configured.get(name)
                    && let Ok(location) = location.canonicalize()
                {
                    found.entry(name.clone()).or_insert(location);
                }
            }
            context.masters.retain(|name| found.contains_key(name));
            context.overrides.retain(|name| found.contains_key(name));
        } else if !wanted.is_empty() {
            let parent = repo_root.parent().unwrap_or(&repo_root);
            let entries = std::fs::read_dir(parent)
                .map_err(|error| RepositoryError::Io(format!("{}: {error}", parent.display())))?;
            let mut candidates = Vec::new();
            for entry in entries {
                if candidates.len() >= MAX_ECLASS_SOURCES {
                    return Err(metadata_error(
                        &repo_root.join("metadata/layout.conf"),
                        0,
                        format!("repository discovery exceeds {MAX_ECLASS_SOURCES}-entry limit"),
                    ));
                }
                candidates.push(entry.map_err(|error| {
                    RepositoryError::Io(format!("{}: {error}", parent.display()))
                })?);
            }
            candidates.sort_by_key(std::fs::DirEntry::file_name);
            for candidate in candidates {
                let Ok(kind) = candidate.file_type() else {
                    continue;
                };
                if !kind.is_dir() && !kind.is_symlink() {
                    continue;
                }
                let Ok(root) = candidate.path().canonicalize() else {
                    continue;
                };
                let Some(name) = repository_name_if_present(&root)? else {
                    continue;
                };
                if root == repo_root || !wanted.contains(&name) {
                    continue;
                }
                if let Some(previous) = found.insert(name.clone(), root.clone())
                    && previous != root
                {
                    return Err(metadata_error(
                        &repo_root.join("metadata/layout.conf"),
                        0,
                        format!("multiple sibling repositories are named '{name}'"),
                    ));
                }
            }
        }
        for name in context.masters.iter().chain(&context.overrides) {
            if !found.contains_key(name) {
                return Err(metadata_error(
                    &repo_root.join("metadata/layout.conf"),
                    0,
                    format!("referenced repository '{name}' was not found"),
                ));
            }
        }

        let mut roots = context
            .masters
            .iter()
            .map(|name| RepositoryRoot {
                name: name.clone(),
                path: found[name].clone(),
            })
            .collect::<Vec<_>>();
        let portdir = roots
            .first()
            .map_or_else(|| repo_root.clone(), |root| root.path.clone());
        if !roots.iter().any(|root| root.path == repo_root) {
            roots.push(RepositoryRoot {
                name: current_name,
                path: repo_root.clone(),
            });
        }
        roots.extend(context.overrides.iter().map(|name| RepositoryRoot {
            name: name.clone(),
            path: found[name].clone(),
        }));
        Ok(Self {
            repo_root,
            roots,
            portdir,
            memo: Arc::default(),
        })
    }

    fn find<'a>(
        &'a self,
        name: &str,
    ) -> Result<Option<(&'a RepositoryRoot, PathBuf)>, RepositoryError> {
        for root in self.roots.iter().rev() {
            let path = root.path.join("eclass").join(format!("{name}.eclass"));
            match std::fs::symlink_metadata(&path) {
                Ok(_) => {
                    let canonical = path.canonicalize().map_err(|error| {
                        RepositoryError::Io(format!("{}: {error}", path.display()))
                    })?;
                    if !canonical.starts_with(root.path.join("eclass")) {
                        return Err(RepositoryError::UnsafePath(canonical));
                    }
                    return Ok(Some((root, canonical)));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(RepositoryError::Io(format!("{}: {error}", path.display())));
                }
            }
        }
        Ok(None)
    }

    fn source_id(&self, root: &RepositoryRoot, path: &Path) -> Result<String, RepositoryError> {
        let eclass_dir = root.path.join("eclass");
        let relative = path
            .strip_prefix(&eclass_dir)
            .map_err(|_| metadata_error(path, 0, "helper source is outside an eclass directory"))?;
        validate_source_relative(relative, path)?;
        Ok(format!("{}:{}", root.name, relative.display()))
    }

    fn find_source<'a>(
        &'a self,
        id: &str,
    ) -> Result<Option<(&'a RepositoryRoot, PathBuf)>, RepositoryError> {
        let Some((repository, relative)) = id.split_once(':') else {
            return Ok(None);
        };
        let relative = Path::new(relative);
        validate_source_relative(relative, Path::new(id))?;
        let Some(root) = self.roots.iter().rev().find(|root| root.name == repository) else {
            return Ok(None);
        };
        let path = root.path.join("eclass").join(relative);
        let canonical = path
            .canonicalize()
            .map_err(|error| RepositoryError::Io(format!("{}: {error}", path.display())))?;
        if !canonical.starts_with(root.path.join("eclass")) {
            return Err(metadata_error(
                &canonical,
                0,
                "helper source is outside an eclass directory",
            ));
        }
        Ok(Some((root, canonical)))
    }

    fn source_root(&self, path: &Path) -> Option<&RepositoryRoot> {
        self.roots
            .iter()
            .rev()
            .find(|root| path.starts_with(root.path.join("eclass")))
    }
}

fn layout_eclass_context(repo_root: &Path) -> Result<LayoutEclassContext, RepositoryError> {
    let path = repo_root.join("metadata/layout.conf");
    if !path.exists() {
        return Ok(LayoutEclassContext::default());
    }
    let source = read_contained(repo_root, &path)?;
    let text = String::from_utf8_lossy(&source.content);
    let mut context = LayoutEclassContext::default();
    for raw in text.lines() {
        let line = raw.split_once('#').map_or(raw, |(line, _)| line).trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let target = match key.trim() {
            "masters" => &mut context.masters,
            // The standalone repository API has no repos.conf object, so this
            // local key supplies Portage's configured eclass override order.
            "eclass-overrides" => &mut context.overrides,
            _ => continue,
        };
        if !target.is_empty() {
            continue;
        }
        for name in value.split_whitespace() {
            if target.len() >= MAX_MASTER_REPOSITORIES {
                return Err(metadata_error(
                    &path,
                    0,
                    format!(
                        "{} exceeds {MAX_MASTER_REPOSITORIES}-repository limit",
                        key.trim()
                    ),
                ));
            }
            if !valid_repo_name(name) {
                return Err(metadata_error(
                    &path,
                    0,
                    format!("invalid master repository name '{name}'"),
                ));
            }
            if !target.iter().any(|existing| existing == name) {
                target.push(name.to_string());
            }
        }
    }
    if context
        .masters
        .len()
        .saturating_add(context.overrides.len())
        > MAX_MASTER_REPOSITORIES
    {
        return Err(metadata_error(
            &path,
            0,
            format!(
                "combined eclass repository context exceeds {MAX_MASTER_REPOSITORIES}-repository limit"
            ),
        ));
    }
    Ok(context)
}

fn validate_source_relative(relative: &Path, display_path: &Path) -> Result<(), RepositoryError> {
    use std::path::Component;

    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative.components().any(|component| {
            !matches!(component, Component::Normal(_))
                || component
                    .as_os_str()
                    .to_str()
                    .is_none_or(|part| part.contains(['\t', '\r', '\n']))
        })
    {
        return Err(metadata_error(
            display_path,
            0,
            "invalid repository-local helper path",
        ));
    }
    Ok(())
}

fn repository_name_if_present(root: &Path) -> Result<Option<String>, RepositoryError> {
    let path = root.join("profiles/repo_name");
    if !path.exists() {
        return Ok(None);
    }
    let source = read_contained(root, &path)?;
    let name = String::from_utf8_lossy(&source.content)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    Ok((!name.is_empty()).then_some(name))
}

fn valid_repo_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '.' | '-'))
}

struct Evaluator {
    lookup: EclassLookup,
    eapi: String,
    eapi_number: u8,
    vars: BTreeMap<String, String>,
    arrays: ShellArrays,
    accumulated: BTreeMap<String, String>,
    inherited: Vec<EclassProvenance>,
    sources: Vec<SourceProvenance>,
    loaded_eclasses: BTreeSet<String>,
    loaded_sources: BTreeSet<String>,
    active_eclasses: Vec<String>,
    active_sources: Vec<PathBuf>,
    explicit_inherits: Vec<String>,
    functions: BTreeSet<String>,
    function_bodies: BTreeMap<String, ShellFunction>,
    active_functions: Vec<String>,
    local_frames: Vec<BTreeMap<String, SavedVariable>>,
    /// Variables marked `readonly`. Bash refuses to assign or unset them
    /// (bash prints "NAME: readonly variable" and discards the current
    /// command), so this evaluator leaves such code to the Bash backend.
    readonly: BTreeSet<String>,
    sourced_eclasses: usize,
    sourced_eclass_bytes: u64,
    total_statements: usize,
    executed_statements: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Ebuild,
    Eclass,
}

#[derive(Clone)]
struct ShellFunction {
    body: Vec<Statement>,
    path: PathBuf,
    source: Source,
}

struct SavedVariable {
    scalar: Option<String>,
    indexed: Option<BTreeMap<usize, String>>,
    associative: Option<BTreeMap<String, String>>,
}

enum ControlFrame {
    If {
        parent_active: bool,
        active: bool,
        branch_taken: bool,
        else_seen: bool,
        expect_then: bool,
    },
    Case {
        parent_active: bool,
        active: bool,
        value: String,
        expect_pattern: bool,
        mode: CaseMode,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseMode {
    Search,
    Force,
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    None,
    Break,
    Continue,
    Return(bool),
}

#[derive(Clone, Copy)]
enum CommandListOperator {
    And,
    Or,
}

struct Redirect {
    target: Option<String>,
}

impl ControlFrame {
    fn active(&self) -> bool {
        match self {
            Self::If { active, .. } | Self::Case { active, .. } => *active,
        }
    }
}

impl Evaluator {
    fn new(
        lookup: EclassLookup,
        category: &str,
        package: &str,
        version: &str,
        ebuild_path: &Path,
        eapi: String,
    ) -> Self {
        let eapi_number = supported_eapi_number(&eapi).expect("EAPI validated from ebuild head");
        let (pv, pr) = split_revision(version);
        let p = format!("{package}-{pv}");
        let pf = format!("{package}-{version}");
        let root_value = if eapi_number <= 6 { "/" } else { "" };
        let mut vars = BTreeMap::from([
            ("CATEGORY".to_string(), category.to_string()),
            ("PN".to_string(), package.to_string()),
            ("PV".to_string(), pv.to_string()),
            ("PVR".to_string(), version.to_string()),
            ("PR".to_string(), pr.to_string()),
            ("P".to_string(), p),
            ("PF".to_string(), pf),
            ("ROOT".to_string(), root_value.to_string()),
            ("EAPI".to_string(), eapi.clone()),
            (
                "FILESDIR".to_string(),
                ebuild_path
                    .parent()
                    .unwrap_or(ebuild_path)
                    .join("files")
                    .display()
                    .to_string(),
            ),
        ]);
        if eapi_number >= 3 {
            vars.insert("EPREFIX".to_string(), String::new());
            vars.insert("EROOT".to_string(), root_value.to_string());
        }
        if eapi_number <= 6 {
            vars.insert("PORTDIR".to_string(), lookup.portdir.display().to_string());
            vars.insert(
                "ECLASSDIR".to_string(),
                lookup.portdir.join("eclass").display().to_string(),
            );
        } else {
            vars.insert("BROOT".to_string(), String::new());
            vars.insert("SYSROOT".to_string(), String::new());
        }
        vars.insert(INTERNAL_STATUS.to_string(), "0".to_string());
        vars.insert(INTERNAL_ZERO.to_string(), ebuild_path.display().to_string());
        vars.insert("BASH_VERSION".to_string(), "5.0.0".to_string());
        let mut arrays = ShellArrays::default();
        arrays.indexed.insert(
            "BASH_VERSINFO".to_string(),
            [(0, "5".to_string()), (1, "0".to_string())]
                .into_iter()
                .collect(),
        );
        Self {
            lookup,
            eapi,
            eapi_number,
            vars,
            arrays,
            accumulated: BTreeMap::new(),
            inherited: Vec::new(),
            sources: Vec::new(),
            loaded_eclasses: BTreeSet::new(),
            loaded_sources: BTreeSet::new(),
            active_eclasses: Vec::new(),
            active_sources: Vec::new(),
            explicit_inherits: Vec::new(),
            functions: BTreeSet::new(),
            function_bodies: BTreeMap::new(),
            active_functions: Vec::new(),
            local_frames: Vec::new(),
            readonly: BTreeSet::new(),
            sourced_eclasses: 0,
            sourced_eclass_bytes: 0,
            total_statements: 0,
            executed_statements: 0,
        }
    }

    fn evaluate_source(
        &mut self,
        content: &str,
        path: &Path,
        source: Source,
    ) -> Result<(), RepositoryError> {
        let statements = statements(content);
        if statements.len() > MAX_STATEMENTS {
            return Err(metadata_error(
                path,
                0,
                format!("source exceeds {MAX_STATEMENTS}-statement limit"),
            ));
        }
        self.total_statements = self
            .total_statements
            .checked_add(statements.len())
            .ok_or_else(|| metadata_error(path, 0, "total statement count overflow"))?;
        if self.total_statements > MAX_TOTAL_STATEMENTS {
            return Err(metadata_error(
                path,
                0,
                format!("evaluation exceeds {MAX_TOTAL_STATEMENTS}-statement total limit"),
            ));
        }
        let mut exports = Vec::<(String, usize)>::new();
        if self.evaluate_statements(&statements, path, source, &mut exports, 0)? != Flow::None {
            return Err(metadata_error(path, 0, "loop control escaped source"));
        }
        if source == Source::Eclass {
            let eclass = self.vars.get("ECLASS").cloned().unwrap_or_default();
            for (phase, line) in exports {
                let implementation = format!("{eclass}_{phase}");
                if !self.functions.contains(&implementation) {
                    return Err(metadata_error(
                        path,
                        line,
                        format!("EXPORT_FUNCTIONS: {implementation} is not defined"),
                    ));
                }
                self.functions.insert(phase);
            }
        }
        Ok(())
    }

    fn evaluate_statements(
        &mut self,
        statements: &[Statement],
        path: &Path,
        source: Source,
        exports: &mut Vec<(String, usize)>,
        loop_depth: usize,
    ) -> Result<Flow, RepositoryError> {
        let mut controls = Vec::<ControlFrame>::new();
        let mut flow = Flow::None;
        let mut index = 0usize;
        while let Some(statement) = statements.get(index) {
            self.executed_statements = self
                .executed_statements
                .checked_add(1)
                .ok_or_else(|| metadata_error(path, statement.line, "statement count overflow"))?;
            if self.executed_statements > MAX_EXECUTED_STATEMENTS {
                return Err(metadata_error(
                    path,
                    statement.line,
                    format!(
                        "evaluation exceeds {MAX_EXECUTED_STATEMENTS}-executed-statement limit"
                    ),
                ));
            }
            let mut text = statement.text.trim();
            index += 1;
            if text.is_empty() {
                continue;
            }
            if text == "then" {
                match controls.last_mut() {
                    Some(ControlFrame::If { expect_then, .. }) if *expect_then => {
                        *expect_then = false;
                    }
                    _ => return Err(metadata_error(path, statement.line, "unexpected 'then'")),
                }
                continue;
            }
            if let Some(condition) = command_arguments(text, "elif") {
                let should_evaluate = match controls.last() {
                    Some(ControlFrame::If {
                        parent_active,
                        branch_taken,
                        else_seen,
                        expect_then,
                        ..
                    }) if !else_seen && !expect_then => {
                        flow == Flow::None && *parent_active && !branch_taken
                    }
                    _ => return Err(metadata_error(path, statement.line, "unexpected 'elif'")),
                };
                let selected = if should_evaluate {
                    self.evaluate_condition_status(condition, path, statement.line)?
                } else {
                    false
                };
                let Some(ControlFrame::If {
                    active,
                    branch_taken,
                    expect_then,
                    ..
                }) = controls.last_mut()
                else {
                    unreachable!()
                };
                *active = selected;
                *branch_taken |= selected;
                *expect_then = true;
                continue;
            }
            if text == "else" {
                let Some(ControlFrame::If {
                    parent_active,
                    active,
                    branch_taken,
                    else_seen,
                    expect_then,
                }) = controls.last_mut()
                else {
                    return Err(metadata_error(path, statement.line, "unexpected 'else'"));
                };
                if *else_seen || *expect_then {
                    return Err(metadata_error(path, statement.line, "unexpected 'else'"));
                }
                *active = flow == Flow::None && *parent_active && !*branch_taken;
                *branch_taken = true;
                *else_seen = true;
                continue;
            }
            if text == "fi" {
                match controls.pop() {
                    Some(ControlFrame::If {
                        expect_then: false, ..
                    }) => {}
                    _ => return Err(metadata_error(path, statement.line, "unexpected 'fi'")),
                }
                continue;
            }
            if text == "esac" {
                match controls.pop() {
                    Some(ControlFrame::Case { .. }) => {}
                    _ => return Err(metadata_error(path, statement.line, "unexpected 'esac'")),
                }
                continue;
            }

            if matches!(text, ";;" | ";&" | ";;&") {
                let Some(ControlFrame::Case {
                    active,
                    expect_pattern,
                    mode,
                    ..
                }) = controls.last_mut()
                else {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        format!("unexpected case terminator '{text}'"),
                    ));
                };
                if *expect_pattern {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        format!("unexpected case terminator '{text}'"),
                    ));
                }
                if *active {
                    *mode = match text {
                        ";;" => CaseMode::Done,
                        ";&" => CaseMode::Force,
                        ";;&" => CaseMode::Search,
                        _ => unreachable!(),
                    };
                }
                *active = false;
                *expect_pattern = true;
                continue;
            }

            if let Some(ControlFrame::Case {
                parent_active,
                active,
                value,
                expect_pattern,
                mode,
            }) = controls.last_mut()
                && *expect_pattern
                && function_name(text).is_none()
                && let Some((patterns, remainder)) = case_branch(text)
            {
                let selected = flow == Flow::None
                    && *parent_active
                    && match *mode {
                        CaseMode::Search => case_patterns_match(
                            patterns,
                            value,
                            &mut self.vars,
                            &self.arrays,
                            path,
                            statement.line,
                        )?,
                        CaseMode::Force => true,
                        CaseMode::Done => false,
                    };
                *active = selected;
                *expect_pattern = false;
                text = remainder.trim();
                if text.is_empty() {
                    continue;
                }
            }

            if controls.last().is_some_and(|frame| {
                matches!(
                    frame,
                    ControlFrame::If {
                        expect_then: true,
                        ..
                    } | ControlFrame::Case {
                        expect_pattern: true,
                        ..
                    }
                )
            }) {
                return Err(metadata_error(
                    path,
                    statement.line,
                    "expected 'then' or a case pattern",
                ));
            }

            if let Some(condition) = command_arguments(text, "if") {
                if controls.len() >= MAX_CONTROL_DEPTH {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        format!("conditional nesting exceeds {MAX_CONTROL_DEPTH}"),
                    ));
                }
                let parent_active =
                    flow == Flow::None && controls.last().is_none_or(ControlFrame::active);
                let selected = if parent_active {
                    self.evaluate_condition_status(condition, path, statement.line)?
                } else {
                    false
                };
                controls.push(ControlFrame::If {
                    parent_active,
                    active: selected,
                    branch_taken: selected,
                    else_seen: false,
                    expect_then: true,
                });
                continue;
            }
            if let Some(subject) = case_subject(text) {
                if controls.len() >= MAX_CONTROL_DEPTH {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        format!("conditional nesting exceeds {MAX_CONTROL_DEPTH}"),
                    ));
                }
                let parent_active =
                    flow == Flow::None && controls.last().is_none_or(ControlFrame::active);
                let value = if parent_active {
                    assignment_value(subject, &mut self.vars, &self.arrays, path, statement.line)?
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                controls.push(ControlFrame::Case {
                    parent_active,
                    active: false,
                    value,
                    expect_pattern: true,
                    mode: CaseMode::Search,
                });
                continue;
            }

            let active = flow == Flow::None && controls.last().is_none_or(ControlFrame::active);
            if let Some(arguments) = command_arguments(text, "for") {
                if loop_depth >= MAX_CONTROL_DEPTH {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        format!("loop nesting exceeds {MAX_CONTROL_DEPTH}"),
                    ));
                }
                let (name, words) = for_clause(arguments, path, statement.line)?;
                let body_start = index.checked_add(1).ok_or_else(|| {
                    metadata_error(path, statement.line, "loop statement index overflow")
                })?;
                if statements.get(index).map(|statement| statement.text.trim()) != Some("do") {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        "for loop must be followed by 'do'",
                    ));
                }
                let end = find_loop_end(statements, body_start, path, statement.line)?;
                if active {
                    let values = expanded_command_words(
                        words,
                        &mut self.vars,
                        &self.arrays,
                        path,
                        statement.line,
                    )?;
                    if values.len() > MAX_LOOP_ITERATIONS {
                        return Err(metadata_error(
                            path,
                            statement.line,
                            format!("loop exceeds {MAX_LOOP_ITERATIONS}-iteration limit"),
                        ));
                    }
                    for (value, _) in values {
                        self.set_scalar(name, value);
                        match self.evaluate_statements(
                            &statements[body_start..end],
                            path,
                            source,
                            exports,
                            loop_depth + 1,
                        )? {
                            Flow::None | Flow::Continue => {}
                            Flow::Break => break,
                            flow @ Flow::Return(_) => return Ok(flow),
                        }
                    }
                }
                index = end + 1;
                continue;
            }
            if let Some(condition) = command_arguments(text, "while") {
                if loop_depth >= MAX_CONTROL_DEPTH {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        format!("loop nesting exceeds {MAX_CONTROL_DEPTH}"),
                    ));
                }
                let body_start = index.checked_add(1).ok_or_else(|| {
                    metadata_error(path, statement.line, "loop statement index overflow")
                })?;
                if statements.get(index).map(|statement| statement.text.trim()) != Some("do") {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        "while loop must be followed by 'do'",
                    ));
                }
                let end = find_loop_end(statements, body_start, path, statement.line)?;
                if active {
                    let mut iterations = 0usize;
                    while self.evaluate_condition_status(condition, path, statement.line)? {
                        if iterations >= MAX_LOOP_ITERATIONS {
                            return Err(metadata_error(
                                path,
                                statement.line,
                                format!("loop exceeds {MAX_LOOP_ITERATIONS}-iteration limit"),
                            ));
                        }
                        iterations += 1;
                        match self.evaluate_statements(
                            &statements[body_start..end],
                            path,
                            source,
                            exports,
                            loop_depth + 1,
                        )? {
                            Flow::None | Flow::Continue => {}
                            Flow::Break => break,
                            flow @ Flow::Return(_) => return Ok(flow),
                        }
                    }
                }
                index = end + 1;
                continue;
            }
            if matches!(text, "do" | "done") {
                return Err(metadata_error(
                    path,
                    statement.line,
                    format!("unexpected '{text}'"),
                ));
            }
            let function = function_name(text).map(|name| (name, index)).or_else(|| {
                function_declaration_name(text).and_then(|name| {
                    (statements.get(index).map(|statement| statement.text.trim()) == Some("{"))
                        .then_some((name, index + 1))
                })
            });
            if let Some((function, body_start)) = function {
                let depth = if body_start == index {
                    brace_delta(text)
                } else {
                    1
                };
                if depth != 1 {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        "only multiline shell function definitions are supported",
                    ));
                }
                let end = find_function_end(statements, body_start, path, statement.line)?;
                if active {
                    self.functions.insert(function.to_string());
                    self.function_bodies.insert(
                        function.to_string(),
                        ShellFunction {
                            body: statements[body_start..end].to_vec(),
                            path: path.to_path_buf(),
                            source,
                        },
                    );
                    self.set_last_status(true);
                }
                index = end + 1;
                continue;
            }
            if !active {
                continue;
            }
            if let Some(arguments) = command_arguments(text, "return") {
                if self.active_functions.is_empty() {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        "'return' used outside a shell function",
                    ));
                }
                let words = expanded_command_words(
                    arguments,
                    &mut self.vars,
                    &self.arrays,
                    path,
                    statement.line,
                )?;
                if words.len() > 1 {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        "return accepts at most one status",
                    ));
                }
                let status = if let Some((status, _)) = words.first() {
                    status.parse::<u8>().map_err(|_| {
                        metadata_error(path, statement.line, "return status must be 0 through 255")
                    })?
                } else if self
                    .vars
                    .get(INTERNAL_STATUS)
                    .is_none_or(|status| status == "0")
                {
                    0
                } else {
                    1
                };
                let success = status == 0;
                self.vars
                    .insert(INTERNAL_STATUS.to_string(), status.to_string());
                flow = Flow::Return(success);
                continue;
            }
            if matches!(text, "break" | "continue") {
                if loop_depth == 0 {
                    return Err(metadata_error(
                        path,
                        statement.line,
                        format!("'{text}' used outside a loop"),
                    ));
                }
                flow = if text == "break" {
                    Flow::Break
                } else {
                    Flow::Continue
                };
                continue;
            }
            self.evaluate_command_statement(text, path, statement.line, source, exports)?;
        }
        if let Some(control) = controls.last() {
            let name = match control {
                ControlFrame::If { .. } => "if",
                ControlFrame::Case { .. } => "case",
            };
            return Err(metadata_error(
                path,
                0,
                format!("unterminated {name} conditional"),
            ));
        }
        Ok(flow)
    }

    fn evaluate_command_statement(
        &mut self,
        text: &str,
        path: &Path,
        line: usize,
        source: Source,
        exports: &mut Vec<(String, usize)>,
    ) -> Result<bool, RepositoryError> {
        let clauses = command_list(text, path, line)?;
        for (clause, _) in &clauses {
            let (command, _) = trailing_redirects(clause, path, line)?;
            validate_simple_clause(command, &self.functions, path, line)?;
        }
        let mut status =
            self.evaluate_simple_statement(&clauses[0].0, path, line, source, exports)?;
        self.set_last_status(status);
        for index in 1..clauses.len() {
            let operator = clauses[index - 1]
                .1
                .expect("every non-final command-list clause has an operator");
            let execute = match operator {
                CommandListOperator::And => status,
                CommandListOperator::Or => !status,
            };
            if execute {
                self.executed_statements = self
                    .executed_statements
                    .checked_add(1)
                    .ok_or_else(|| metadata_error(path, line, "statement count overflow"))?;
                if self.executed_statements > MAX_EXECUTED_STATEMENTS {
                    return Err(metadata_error(
                        path,
                        line,
                        format!(
                            "evaluation exceeds {MAX_EXECUTED_STATEMENTS}-executed-statement limit"
                        ),
                    ));
                }
                status =
                    self.evaluate_simple_statement(&clauses[index].0, path, line, source, exports)?;
                self.set_last_status(status);
            }
        }
        self.set_last_status(status);
        Ok(status)
    }

    fn set_last_status(&mut self, success: bool) {
        self.vars.insert(
            INTERNAL_STATUS.to_string(),
            if success { "0" } else { "1" }.to_string(),
        );
    }

    fn evaluate_condition_status(
        &mut self,
        condition: &str,
        path: &Path,
        line: usize,
    ) -> Result<bool, RepositoryError> {
        let clauses = command_list(condition, path, line)?;
        let mut status =
            evaluate_condition(&clauses[0].0, &mut self.vars, &self.arrays, path, line)?;
        for index in 1..clauses.len() {
            let operator = clauses[index - 1]
                .1
                .expect("every non-final condition clause has an operator");
            let execute = match operator {
                CommandListOperator::And => status,
                CommandListOperator::Or => !status,
            };
            if execute {
                status = evaluate_condition(
                    &clauses[index].0,
                    &mut self.vars,
                    &self.arrays,
                    path,
                    line,
                )?;
            }
        }
        self.set_last_status(status);
        Ok(status)
    }

    fn evaluate_simple_statement(
        &mut self,
        text: &str,
        path: &Path,
        line: usize,
        source: Source,
        exports: &mut Vec<(String, usize)>,
    ) -> Result<bool, RepositoryError> {
        let (text, redirects) = trailing_redirects(text, path, line)?;
        self.validate_redirects(&redirects, path, line)?;
        if condition_command(text) {
            return self.evaluate_condition_status(text, path, line);
        }
        if let Some(arguments) = command_arguments(text, "inherit") {
            for (expanded, quoted) in
                expanded_command_words(arguments, &mut self.vars, &self.arrays, path, line)?
            {
                let names = if quoted {
                    vec![expanded.as_str()]
                } else {
                    expanded.split_whitespace().collect()
                };
                for name in names {
                    if !valid_eclass_name(name) {
                        return Err(metadata_error(
                            path,
                            line,
                            format!("invalid eclass name '{name}'"),
                        ));
                    }
                    if source == Source::Ebuild {
                        self.explicit_inherits.push(name.to_string());
                    }
                    self.source_eclass(name)?;
                }
            }
            return Ok(true);
        }
        if let Some(arguments) =
            command_arguments(text, "source").or_else(|| command_arguments(text, "."))
        {
            if source != Source::Eclass {
                return Err(metadata_error(
                    path,
                    line,
                    "helper sourcing is only supported from eclasses",
                ));
            }
            let words =
                expanded_command_words(arguments, &mut self.vars, &self.arrays, path, line)?;
            if words.is_empty() {
                return Err(metadata_error(
                    path,
                    line,
                    "source requires a repository-local helper path",
                ));
            }
            let arguments = words[1..]
                .iter()
                .map(|(word, _)| word.clone())
                .collect::<Vec<_>>();
            return self.source_helper(&words[0].0, &arguments, path, line);
        }
        if let Some(arguments) = command_arguments(text, "EXPORT_FUNCTIONS") {
            if source != Source::Eclass {
                return Err(metadata_error(
                    path,
                    line,
                    "EXPORT_FUNCTIONS called outside an eclass",
                ));
            }
            for (phase, _) in
                expanded_command_words(arguments, &mut self.vars, &self.arrays, path, line)?
            {
                if !valid_function_name(&phase) {
                    return Err(metadata_error(
                        path,
                        line,
                        format!("invalid exported function '{phase}'"),
                    ));
                }
                exports.push((phase, line));
            }
            return Ok(true);
        }
        if let Some(arguments) = command_arguments(text, "local") {
            return self.handle_local(arguments, path, line);
        }
        if let Some(command) = text.split_whitespace().next()
            && self.function_bodies.contains_key(command)
        {
            let words = expanded_command_words(text, &mut self.vars, &self.arrays, path, line)?;
            let Some((actual, arguments)) = words.split_first() else {
                return Err(metadata_error(
                    path,
                    line,
                    "empty shell function invocation",
                ));
            };
            if actual.0 != command {
                return Err(metadata_error(
                    path,
                    line,
                    "dynamic shell function names are unsupported",
                ));
            }
            let arguments = arguments
                .iter()
                .map(|(argument, _)| argument.clone())
                .collect::<Vec<_>>();
            return self.call_function(command, &arguments, path, line, exports);
        }
        if self.handle_assignment(text, path, line, source)? {
            return Ok(true);
        }
        self.handle_global_command(text, path, line)
    }

    fn call_function(
        &mut self,
        name: &str,
        arguments: &[String],
        call_path: &Path,
        line: usize,
        exports: &mut Vec<(String, usize)>,
    ) -> Result<bool, RepositoryError> {
        if self.active_functions.iter().any(|active| active == name) {
            let mut cycle = self.active_functions.clone();
            cycle.push(name.to_string());
            return Err(metadata_error(
                call_path,
                line,
                format!("cyclic shell function call: {}", cycle.join(" -> ")),
            ));
        }
        if self.active_functions.len() >= MAX_CONTROL_DEPTH {
            return Err(metadata_error(
                call_path,
                line,
                format!("shell function call depth exceeds {MAX_CONTROL_DEPTH}"),
            ));
        }
        let function = self
            .function_bodies
            .get(name)
            .cloned()
            .ok_or_else(|| metadata_error(call_path, line, "undefined shell function"))?;
        let saved_parameters = take_positional(&mut self.vars);
        set_positional(&mut self.vars, arguments);
        self.active_functions.push(name.to_string());
        self.local_frames.push(BTreeMap::new());
        self.set_last_status(true);
        let result =
            self.evaluate_statements(&function.body, &function.path, function.source, exports, 0);
        let locals = self
            .local_frames
            .pop()
            .expect("function local frame exists");
        self.restore_locals(locals);
        self.active_functions.pop();
        take_positional(&mut self.vars);
        self.vars.extend(saved_parameters);
        match result? {
            Flow::None => Ok(self
                .vars
                .get(INTERNAL_STATUS)
                .is_none_or(|status| status == "0")),
            Flow::Return(success) => Ok(success),
            Flow::Break | Flow::Continue => Err(metadata_error(
                call_path,
                line,
                "loop control escaped shell function",
            )),
        }
    }

    fn handle_local(
        &mut self,
        arguments: &str,
        path: &Path,
        line: usize,
    ) -> Result<bool, RepositoryError> {
        if self.local_frames.is_empty() {
            return Err(metadata_error(
                path,
                line,
                "'local' used outside a shell function",
            ));
        }
        if arguments.trim_start().starts_with('-') {
            let name = declaration_target_name(arguments).ok_or_else(|| {
                metadata_error(path, line, "local declaration requires one variable")
            })?;
            self.save_local(&name);
            return self.handle_declaration(arguments, path, line);
        }
        let raw_words = top_level_words(arguments)
            .ok_or_else(|| metadata_error(path, line, "unbalanced local arguments"))?;
        let is_array = |raw: &str| assignment(raw).is_some_and(|(_, _, rhs)| rhs.starts_with('('));
        if raw_words.iter().any(|raw| is_array(raw)) {
            // `local stable=() unstable=()` (llvm-r1.eclass): one assignment
            // per word, each array literal kept whole.
            for raw in raw_words {
                if let Some((name, append, rhs)) = assignment(raw)
                    && rhs.starts_with('(')
                {
                    self.save_local(name);
                    let values =
                        array_assignment_value(rhs, &mut self.vars, &self.arrays, path, line)?;
                    self.assign_array(name, append, values, path, line)?;
                } else {
                    self.handle_local(raw, path, line)?;
                }
            }
            return Ok(true);
        }
        let words = shell_words(arguments, path, line)?;
        if words.is_empty() {
            return Err(metadata_error(path, line, "local requires a variable name"));
        }
        for word in words {
            let word = word.replace(QUOTED_WORD, "");
            if let Some((name, append, rhs)) = assignment(&word) {
                self.save_local(name);
                let value = expand_parameters(rhs, &mut self.vars, &self.arrays, 0, path, line)?;
                if append {
                    let current = self.vars.entry(name.to_string()).or_default();
                    checked_append(current, &value, path, line)?;
                } else {
                    self.set_scalar(name, value);
                }
            } else if valid_variable_name(&word) {
                self.save_local(&word);
                self.set_scalar(&word, String::new());
            } else {
                return Err(metadata_error(
                    path,
                    line,
                    format!("unsupported local target '{word}'"),
                ));
            }
        }
        Ok(true)
    }

    fn save_local(&mut self, name: &str) {
        let saved = SavedVariable {
            scalar: self.vars.get(name).cloned(),
            indexed: self.arrays.get(name).cloned(),
            associative: self.arrays.associative.get(name).cloned(),
        };
        let frame = self.local_frames.last_mut().expect("local frame exists");
        frame.entry(name.to_string()).or_insert(saved);
    }

    fn restore_locals(&mut self, locals: BTreeMap<String, SavedVariable>) {
        for (name, saved) in locals {
            self.vars.remove(&name);
            self.arrays.remove(&name);
            self.arrays.associative.remove(&name);
            if let Some(value) = saved.scalar {
                self.vars.insert(name.clone(), value);
            }
            if let Some(value) = saved.indexed {
                self.arrays.insert(name.clone(), value);
            }
            if let Some(value) = saved.associative {
                self.arrays.associative.insert(name, value);
            }
        }
    }

    fn validate_redirects(
        &mut self,
        redirects: &[Redirect],
        current_path: &Path,
        line: usize,
    ) -> Result<(), RepositoryError> {
        for redirect in redirects {
            let Some(target) = &redirect.target else {
                continue;
            };
            let words =
                expanded_command_words(target, &mut self.vars, &self.arrays, current_path, line)?;
            if words.len() != 1 {
                return Err(metadata_error(
                    current_path,
                    line,
                    "redirect target must expand to exactly one path",
                ));
            }
            let target = Path::new(&words[0].0);
            if words[0].0.starts_with('&') {
                return Err(metadata_error(
                    current_path,
                    line,
                    "unsupported file-descriptor redirect",
                ));
            }
            if target == Path::new("/dev/null") {
                continue;
            }
            let base = current_path.parent().unwrap_or(current_path);
            let candidate = if target.is_absolute() {
                target.to_path_buf()
            } else {
                base.join(target)
            };
            let parent = candidate.parent().ok_or_else(|| {
                metadata_error(
                    current_path,
                    line,
                    "invalid repository-local redirect target",
                )
            })?;
            let canonical_parent = parent
                .canonicalize()
                .map_err(|error| RepositoryError::Io(format!("{}: {error}", parent.display())))?;
            let allowed_root = self
                .lookup
                .source_root(current_path)
                .map_or(self.lookup.repo_root.as_path(), |root| root.path.as_path());
            if !canonical_parent.starts_with(allowed_root)
                || candidate.file_name().is_none_or(|name| {
                    name.to_str()
                        .is_none_or(|name| name.contains(['\n', '\r', '\t']))
                })
            {
                return Err(metadata_error(
                    &candidate,
                    line,
                    "redirect target is outside the repository root",
                ));
            }
            if candidate.exists() {
                let canonical = candidate.canonicalize().map_err(|error| {
                    RepositoryError::Io(format!("{}: {error}", candidate.display()))
                })?;
                if !canonical.starts_with(allowed_root) {
                    return Err(metadata_error(
                        &canonical,
                        line,
                        "redirect target is outside the repository root",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Bash's assignment to (or unset of) a readonly variable fails, which
    /// this evaluator does not model: it hands the ebuild to the Bash backend.
    fn check_writable(&self, name: &str, path: &Path, line: usize) -> Result<(), RepositoryError> {
        if self.readonly.contains(name) {
            return Err(metadata_error(
                path,
                line,
                format!("unsupported write to readonly variable '{name}'"),
            ));
        }
        Ok(())
    }

    fn handle_assignment(
        &mut self,
        text: &str,
        path: &Path,
        line: usize,
        source: Source,
    ) -> Result<bool, RepositoryError> {
        let Some((key, append, rhs)) = assignment(text) else {
            if let Some((name, index, rhs)) = array_element_assignment(text) {
                self.check_writable(name, path, line)?;
                let value = assignment_value(rhs, &mut self.vars, &self.arrays, path, line)?
                    .unwrap_or_default();
                if self.arrays.associative.contains_key(name) {
                    let key = associative_key(index, &mut self.vars, &self.arrays, path, line)?;
                    self.set_associative_element(name, key, value, path, line)?;
                } else {
                    let maximum = self
                        .arrays
                        .get(name)
                        .and_then(|array| array.keys().next_back().copied());
                    let index =
                        array_index(index, maximum, &mut self.vars, &self.arrays, path, line)?;
                    self.set_array_element(name, index, value, path, line)?;
                }
                return Ok(true);
            }
            return Ok(false);
        };
        self.check_writable(key, path, line)?;
        if declares_readonly(text) {
            self.readonly.insert(key.to_string());
        }
        if rhs.trim_start().starts_with('(') {
            let values = array_assignment_value(rhs, &mut self.vars, &self.arrays, path, line)?;
            self.assign_array(key, append, values, path, line)?;
            return Ok(true);
        }
        let Some(value) = assignment_value(rhs, &mut self.vars, &self.arrays, path, line)? else {
            return Ok(true);
        };
        if value.len() > MAX_VALUE_BYTES {
            return Err(metadata_error(
                path,
                line,
                format!("assignment exceeds {MAX_VALUE_BYTES}-byte value limit"),
            ));
        }
        if key == "EAPI" {
            if source == Source::Eclass {
                return Err(metadata_error(path, line, "eclasses must not assign EAPI"));
            }
            if append || value != self.eapi {
                return Err(metadata_error(
                    path,
                    line,
                    "EAPI must be the first non-comment assignment",
                ));
            }
            return Ok(true);
        }
        if append {
            if let Some(array) = self.arrays.associative.get_mut(key) {
                let current = array.entry("0".to_string()).or_default();
                checked_append(current, &value, path, line)?;
            } else if let Some(array) = self.arrays.get_mut(key) {
                let current = array.entry(0).or_default();
                checked_append(current, &value, path, line)?;
            } else {
                let current = self.vars.entry(key.to_string()).or_default();
                checked_append(current, &value, path, line)?;
            }
        } else {
            self.set_scalar(key, value);
        }
        Ok(true)
    }

    fn set_scalar(&mut self, name: &str, value: String) {
        if let Some(array) = self.arrays.associative.get_mut(name) {
            array.insert("0".to_string(), value);
        } else if let Some(array) = self.arrays.get_mut(name) {
            array.insert(0, value);
        } else {
            self.vars.insert(name.to_string(), value);
        }
    }

    fn assign_array(
        &mut self,
        name: &str,
        append: bool,
        values: Vec<String>,
        path: &Path,
        line: usize,
    ) -> Result<(), RepositoryError> {
        let mut array = if append {
            self.arrays.remove(name).unwrap_or_else(|| {
                self.vars
                    .remove(name)
                    .map(|value| BTreeMap::from([(0, value)]))
                    .unwrap_or_default()
            })
        } else {
            self.vars.remove(name);
            BTreeMap::new()
        };
        let start = array
            .last_key_value()
            .map_or(0, |(index, _)| index.saturating_add(1));
        if array.len().saturating_add(values.len()) > MAX_ARRAY_ELEMENTS
            || start.saturating_add(values.len()).saturating_sub(1) > MAX_ARRAY_INDEX
        {
            return Err(metadata_error(
                path,
                line,
                format!("array exceeds {MAX_ARRAY_ELEMENTS}-element limit"),
            ));
        }
        let bytes = array_value_bytes(&array)
            .and_then(|bytes| {
                values
                    .iter()
                    .try_fold(bytes, |bytes, value| bytes.checked_add(value.len()))
            })
            .ok_or_else(|| metadata_error(path, line, "array size overflow"))?;
        if bytes > MAX_VALUE_BYTES {
            return Err(metadata_error(
                path,
                line,
                format!("array exceeds {MAX_VALUE_BYTES}-byte limit"),
            ));
        }
        array.extend(
            values
                .into_iter()
                .enumerate()
                .map(|(index, value)| (start + index, value)),
        );
        self.arrays.insert(name.to_string(), array);
        Ok(())
    }

    fn set_array_element(
        &mut self,
        name: &str,
        index: usize,
        value: String,
        path: &Path,
        line: usize,
    ) -> Result<(), RepositoryError> {
        let array = self.arrays.entry(name.to_string()).or_insert_with(|| {
            self.vars
                .remove(name)
                .map(|value| BTreeMap::from([(0, value)]))
                .unwrap_or_default()
        });
        if !array.contains_key(&index) && array.len() >= MAX_ARRAY_ELEMENTS {
            return Err(metadata_error(
                path,
                line,
                format!("array exceeds {MAX_ARRAY_ELEMENTS}-element limit"),
            ));
        }
        let bytes = array_value_bytes(array)
            .and_then(|bytes| bytes.checked_sub(array.get(&index).map_or(0, String::len)))
            .and_then(|bytes| bytes.checked_add(value.len()))
            .ok_or_else(|| metadata_error(path, line, "array size overflow"))?;
        if bytes > MAX_VALUE_BYTES {
            return Err(metadata_error(
                path,
                line,
                format!("array exceeds {MAX_VALUE_BYTES}-byte limit"),
            ));
        }
        array.insert(index, value);
        Ok(())
    }

    fn assign_associative_array(
        &mut self,
        name: &str,
        append: bool,
        values: BTreeMap<String, String>,
        path: &Path,
        line: usize,
    ) -> Result<(), RepositoryError> {
        let mut array = if append {
            self.arrays.associative.remove(name).unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        self.vars.remove(name);
        self.arrays.remove(name);
        for (key, value) in values {
            if !array.contains_key(&key) && array.len() >= MAX_ARRAY_ELEMENTS {
                return Err(metadata_error(
                    path,
                    line,
                    format!("associative array exceeds {MAX_ARRAY_ELEMENTS}-element limit"),
                ));
            }
            array.insert(key, value);
        }
        ensure_associative_array_bound(&array, path, line)?;
        self.arrays.associative.insert(name.to_string(), array);
        Ok(())
    }

    fn set_associative_element(
        &mut self,
        name: &str,
        key: String,
        value: String,
        path: &Path,
        line: usize,
    ) -> Result<(), RepositoryError> {
        validate_associative_key(&key, path, line)?;
        let array = self.arrays.associative.entry(name.to_string()).or_default();
        if !array.contains_key(&key) && array.len() >= MAX_ARRAY_ELEMENTS {
            return Err(metadata_error(
                path,
                line,
                format!("associative array exceeds {MAX_ARRAY_ELEMENTS}-element limit"),
            ));
        }
        array.insert(key, value);
        ensure_associative_array_bound(array, path, line)
    }

    fn handle_declaration(
        &mut self,
        arguments: &str,
        path: &Path,
        line: usize,
    ) -> Result<bool, RepositoryError> {
        let mut rest = arguments.trim_start();
        let mut indexed = false;
        let mut associative = false;
        let mut print = false;
        while rest.starts_with('-') {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let option = &rest[..end];
            if option.len() == 1
                || !option[1..]
                    .chars()
                    .all(|flag| matches!(flag, 'a' | 'A' | 'g' | 'r' | 'x' | 'p'))
            {
                return Err(metadata_error(
                    path,
                    line,
                    format!("unsupported declare option '{option}'"),
                ));
            }
            indexed |= option[1..].contains('a');
            associative |= option[1..].contains('A');
            print |= option[1..].contains('p');
            rest = rest[end..].trim_start();
        }
        if indexed && associative {
            return Err(metadata_error(
                path,
                line,
                "declare cannot combine indexed and associative array attributes",
            ));
        }
        if print {
            let words = expanded_command_words(rest, &mut self.vars, &self.arrays, path, line)?;
            if words.is_empty() {
                return Err(metadata_error(
                    path,
                    line,
                    "declare -p requires a variable name",
                ));
            }
            return Ok(words.into_iter().all(|(name, quoted)| {
                !quoted
                    && valid_variable_name(&name)
                    && (self.vars.contains_key(&name)
                        || self.arrays.contains_key(&name)
                        || self.arrays.associative.contains_key(&name))
            }));
        }
        if rest.is_empty() {
            return Err(metadata_error(
                path,
                line,
                "declare requires a variable name",
            ));
        }
        if associative {
            let (name, append, rhs) = assignment(rest).unwrap_or((rest, false, ""));
            if !valid_variable_name(name) || (!rhs.is_empty() && !rhs.trim_start().starts_with('('))
            {
                return Err(metadata_error(
                    path,
                    line,
                    "invalid associative array declaration",
                ));
            }
            let values = if rhs.is_empty() {
                BTreeMap::new()
            } else {
                associative_array_assignment_value(rhs, &mut self.vars, &self.arrays, path, line)?
            };
            self.assign_associative_array(name, append, values, path, line)?;
            return Ok(true);
        }
        if indexed {
            let (name, append, rhs) = assignment(rest).unwrap_or((rest, false, ""));
            if !valid_variable_name(name) || (!rhs.is_empty() && !rhs.trim_start().starts_with('('))
            {
                return Err(metadata_error(
                    path,
                    line,
                    "invalid indexed array declaration",
                ));
            }
            let values = if rhs.is_empty() {
                Vec::new()
            } else {
                array_assignment_value(rhs, &mut self.vars, &self.arrays, path, line)?
            };
            self.assign_array(name, append, values, path, line)?;
            return Ok(true);
        }
        let assigned = self.handle_assignment(rest, path, line, Source::Eclass)?;
        if assigned || valid_variable_name(rest) {
            return Ok(true);
        }
        Err(metadata_error(path, line, "unsupported declare target"))
    }

    fn handle_global_command(
        &mut self,
        text: &str,
        path: &Path,
        line: usize,
    ) -> Result<bool, RepositoryError> {
        if let Some(arguments) =
            command_arguments(text, "declare").or_else(|| command_arguments(text, "typeset"))
        {
            return self.handle_declaration(arguments, path, line);
        }
        if let Some(expression) = arithmetic_body(text) {
            return Ok(expanded_arithmetic_value(
                expression,
                &mut self.vars,
                &self.arrays,
                path,
                line,
            )? != 0);
        }
        if let Some(arguments) = command_arguments(text, "shift") {
            if self.active_functions.is_empty() {
                return Err(metadata_error(
                    path,
                    line,
                    "'shift' used outside a shell function",
                ));
            }
            let words =
                expanded_command_words(arguments, &mut self.vars, &self.arrays, path, line)?;
            if words.len() > 1 {
                return Err(metadata_error(
                    path,
                    line,
                    "shift accepts at most one count",
                ));
            }
            let count = words.first().map_or(Ok(1usize), |(count, _)| {
                count
                    .parse::<usize>()
                    .map_err(|_| metadata_error(path, line, "shift count must be non-negative"))
            })?;
            let values = positional_values(&self.vars);
            if count > values.len() {
                return Ok(false);
            }
            take_positional(&mut self.vars);
            set_positional(&mut self.vars, &values[count..]);
            return Ok(true);
        }
        if let Some(arguments) = command_arguments(text, "unset") {
            let mut words =
                expanded_command_words(arguments, &mut self.vars, &self.arrays, path, line)?;
            let mode = if words.first().is_some_and(|(word, _)| word == "-f") {
                words.remove(0);
                Some('f')
            } else if words.first().is_some_and(|(word, _)| word == "-v") {
                words.remove(0);
                Some('v')
            } else {
                None
            };
            for (name, _) in words {
                if mode != Some('f')
                    && let Some((array_name, selector)) = array_element_reference(&name)
                {
                    if self.arrays.associative.contains_key(array_name) {
                        let key =
                            associative_key(selector, &mut self.vars, &self.arrays, path, line)?;
                        if let Some(array) = self.arrays.associative.get_mut(array_name) {
                            array.remove(&key);
                        }
                    } else {
                        let maximum = self
                            .arrays
                            .get(array_name)
                            .and_then(|array| array.keys().next_back().copied());
                        let index = array_index(
                            selector,
                            maximum,
                            &mut self.vars,
                            &self.arrays,
                            path,
                            line,
                        )?;
                        if let Some(array) = self.arrays.get_mut(array_name) {
                            array.remove(&index);
                        }
                    }
                    continue;
                }
                let valid = if mode == Some('f') {
                    valid_function_name(&name)
                } else {
                    valid_variable_name(&name)
                };
                if !valid || name == "EAPI" {
                    return Err(metadata_error(
                        path,
                        line,
                        format!("unsupported unset target '{name}'"),
                    ));
                }
                if mode == Some('f') {
                    self.functions.remove(&name);
                    self.function_bodies.remove(&name);
                    continue;
                }
                self.check_writable(&name, path, line)?;
                self.vars.remove(&name);
                self.arrays.remove(&name);
                self.arrays.associative.remove(&name);
            }
            return Ok(true);
        }
        for command in ["export", "readonly"] {
            if let Some(arguments) = command_arguments(text, command) {
                for (name, quoted) in
                    expanded_command_words(arguments, &mut self.vars, &self.arrays, path, line)?
                {
                    if quoted || !valid_variable_name(&name) {
                        return Err(metadata_error(
                            path,
                            line,
                            format!("unsupported {command} target '{name}'"),
                        ));
                    }
                    if command == "readonly" {
                        self.readonly.insert(name);
                    }
                }
                return Ok(true);
            }
        }
        if let Some(arguments) = command_arguments(text, ":") {
            expanded_command_words(arguments, &mut self.vars, &self.arrays, path, line)?;
            return Ok(true);
        }
        for command in [
            "debug-print",
            "debug-print-function",
            "einfo",
            "elog",
            "ewarn",
            "eerror",
            "eqawarn",
        ] {
            if let Some(arguments) = command_arguments(text, command) {
                expanded_command_words(arguments, &mut self.vars, &self.arrays, path, line)?;
                return Ok(true);
            }
        }
        if let Some(arguments) = command_arguments(text, "die") {
            let message =
                expanded_command_words(arguments, &mut self.vars, &self.arrays, path, line)?
                    .into_iter()
                    .map(|(word, _)| word)
                    .collect::<Vec<_>>()
                    .join(" ");
            return Err(metadata_error(
                path,
                line,
                if message.is_empty() {
                    "eclass requested metadata evaluation failure".to_string()
                } else {
                    message
                },
            ));
        }
        if text == "true" {
            return Ok(true);
        }
        if text == "false" {
            return Ok(false);
        }
        let summary = text.chars().take(120).collect::<String>();
        Err(metadata_error(
            path,
            line,
            format!("unsupported global shell statement '{summary}'"),
        ))
    }

    fn source_eclass(&mut self, name: &str) -> Result<(), RepositoryError> {
        if let Some(start) = self
            .active_eclasses
            .iter()
            .position(|active| active == name)
        {
            let mut cycle = self.active_eclasses[start..].to_vec();
            cycle.push(name.to_string());
            return Err(metadata_error(
                &self
                    .lookup
                    .repo_root
                    .join("eclass")
                    .join(format!("{name}.eclass")),
                0,
                format!("cyclic eclass inheritance: {}", cycle.join(" -> ")),
            ));
        }
        if self.active_eclasses.len() >= MAX_ECLASS_DEPTH {
            return Err(metadata_error(
                &self.lookup.repo_root.join("eclass"),
                0,
                format!("eclass inheritance depth exceeds {MAX_ECLASS_DEPTH}"),
            ));
        }
        let Some((root, path)) = self.lookup.find(name)? else {
            return Err(RepositoryError::MissingEclass {
                name: name.to_string(),
                path: self
                    .lookup
                    .repo_root
                    .join("eclass")
                    .join(format!("{name}.eclass")),
            });
        };
        let source = self.lookup.memo.read(&root.path, &path)?;
        let eclass_dir = root.path.join("eclass");
        self.account_sourced_file(&path, source.content.len())?;
        let digest = source.md5.clone();
        let content = String::from_utf8_lossy(&source.content).into_owned();

        let keys = self.incremental_keys();
        let saved = keys
            .iter()
            .map(|key| ((*key).to_string(), self.vars.remove(*key)))
            .collect::<Vec<_>>();
        let old_eclass = self.vars.insert("ECLASS".to_string(), name.to_string());
        self.active_eclasses.push(name.to_string());
        self.active_sources.push(path.clone());
        let result = self.evaluate_source(&content, &path, Source::Eclass);
        self.active_sources.pop();
        self.active_eclasses.pop();

        if result.is_ok() {
            for key in &keys {
                if let Some(value) = self.vars.remove(*key) {
                    append_word(
                        self.accumulated.entry((*key).to_string()).or_default(),
                        &value,
                    );
                }
            }
        }
        for (key, value) in saved {
            match value {
                Some(value) => {
                    self.vars.insert(key, value);
                }
                None => {
                    self.vars.remove(&key);
                }
            }
        }
        match old_eclass {
            Some(value) => {
                self.vars.insert("ECLASS".to_string(), value);
            }
            None => {
                self.vars.remove("ECLASS");
            }
        }
        result?;

        if self.loaded_eclasses.insert(name.to_string()) {
            // ebuild.sh inherit: INHERITED lists each eclass as soon as it
            // is sourced, so a later eclass of the chain can test for it.
            append_word(self.vars.entry("INHERITED".to_string()).or_default(), name);
            self.inherited.push(EclassProvenance {
                name: name.to_string(),
                md5: digest,
                mtime_ns: source.mtime_ns,
                dir: eclass_dir,
            });
        }
        Ok(())
    }

    fn source_helper(
        &mut self,
        value: &str,
        arguments: &[String],
        current_path: &Path,
        line: usize,
    ) -> Result<bool, RepositoryError> {
        if value.is_empty() {
            return Err(metadata_error(
                current_path,
                line,
                "empty helper source path",
            ));
        }
        let requested = Path::new(value);
        let path = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            current_path
                .parent()
                .unwrap_or(current_path)
                .join(requested)
        };
        let canonical = path
            .canonicalize()
            .map_err(|error| RepositoryError::Io(format!("{}: {error}", path.display())))?;
        let root = self
            .lookup
            .source_root(&canonical)
            .cloned()
            .ok_or_else(|| {
                metadata_error(
                    &canonical,
                    line,
                    "helper source is outside an eclass directory",
                )
            })?;
        if let Some(start) = self
            .active_sources
            .iter()
            .position(|active| active == &canonical)
        {
            let cycle = self.active_sources[start..]
                .iter()
                .chain([&canonical])
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(" -> ");
            return Err(metadata_error(
                &canonical,
                line,
                format!("cyclic helper source: {cycle}"),
            ));
        }
        if self.active_sources.len() >= MAX_ECLASS_DEPTH {
            return Err(metadata_error(
                &canonical,
                line,
                format!("source depth exceeds {MAX_ECLASS_DEPTH}"),
            ));
        }

        let source = read_contained(&root.path, &canonical)?;
        self.account_sourced_file(&canonical, source.content.len())?;
        let id = self.lookup.source_id(&root, &canonical)?;
        let digest = md5(&source.content);
        let content = String::from_utf8_lossy(&source.content).into_owned();
        let saved_parameters = (!arguments.is_empty()).then(|| take_positional(&mut self.vars));
        if !arguments.is_empty() {
            set_positional(&mut self.vars, arguments);
        }
        self.set_last_status(true);
        self.active_sources.push(canonical.clone());
        let result = self.evaluate_source(&content, &canonical, Source::Eclass);
        self.active_sources.pop();
        if let Some(saved) = saved_parameters {
            take_positional(&mut self.vars);
            self.vars.extend(saved);
        }
        result?;

        if self.loaded_sources.insert(id.clone()) {
            self.sources.push(SourceProvenance {
                id,
                md5: digest,
                mtime_ns: source.mtime_ns,
            });
        }
        Ok(self
            .vars
            .get(INTERNAL_STATUS)
            .is_none_or(|status| status == "0"))
    }

    fn account_sourced_file(&mut self, path: &Path, bytes: usize) -> Result<(), RepositoryError> {
        if self.sourced_eclasses >= MAX_ECLASS_SOURCES {
            return Err(metadata_error(
                path,
                0,
                format!("eclass sourcing exceeds {MAX_ECLASS_SOURCES}-source limit"),
            ));
        }
        self.sourced_eclasses += 1;
        self.sourced_eclass_bytes = self
            .sourced_eclass_bytes
            .checked_add(bytes as u64)
            .ok_or_else(|| metadata_error(path, 0, "sourced eclass byte count overflow"))?;
        if self.sourced_eclass_bytes > MAX_TOTAL_ECLASS_BYTES {
            return Err(metadata_error(
                path,
                0,
                format!("sourced eclass content exceeds {MAX_TOTAL_ECLASS_BYTES}-byte total limit"),
            ));
        }
        Ok(())
    }

    fn incremental_keys(&self) -> Vec<&'static str> {
        let mut keys = ALWAYS_INCREMENTAL.to_vec();
        if self.eapi_number >= 8 {
            keys.extend(["PROPERTIES", "RESTRICT"]);
        }
        keys
    }

    fn finish(mut self, ebuild_md5: String) -> Result<EvaluatedMetadata, RepositoryError> {
        self.vars.retain(|key, _| !key.starts_with('\0'));

        if self.eapi_number <= 3 && !self.vars.contains_key("RDEPEND") {
            let depend = self.vars.get("DEPEND").cloned().unwrap_or_default();
            self.vars.insert("RDEPEND".to_string(), depend);
        }
        for (key, value) in &self.accumulated {
            append_word(self.vars.entry(key.clone()).or_default(), value);
        }
        if self.eapi_number <= 6 {
            self.vars.remove("BDEPEND");
        }
        if self.eapi_number <= 7 {
            self.vars.remove("IDEPEND");
        }
        if self.eapi_number <= 3 {
            self.vars.remove("REQUIRED_USE");
        }

        let phases = PHASES
            .iter()
            .filter(|phase| self.functions.contains(**phase))
            .filter(|phase| phase_available(self.eapi_number, phase))
            .filter_map(|phase| phase.split_once('_').map(|(_, name)| name))
            .collect::<Vec<_>>();
        self.vars.insert(
            "DEFINED_PHASES".to_string(),
            if phases.is_empty() {
                "-".to_string()
            } else {
                phases.join(" ")
            },
        );
        self.vars
            .insert("INHERIT".to_string(), self.explicit_inherits.join(" "));
        self.vars.insert(
            "INHERITED".to_string(),
            self.inherited
                .iter()
                .map(|eclass| eclass.name.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        );

        for key in CACHE_KEYS {
            if let Some(value) = self.vars.get_mut(*key) {
                *value = normalize(value);
            }
        }
        Ok(EvaluatedMetadata {
            vars: self.vars,
            ebuild_md5,
            eclasses: self.inherited,
            sources: self.sources,
        })
    }
}

struct SourceFile {
    content: Vec<u8>,
    mtime_ns: u128,
}

fn read_contained(root: &Path, path: &Path) -> Result<SourceFile, RepositoryError> {
    let canonical = path
        .canonicalize()
        .map_err(|error| RepositoryError::Io(format!("{}: {error}", path.display())))?;
    if !canonical.starts_with(root) {
        return Err(RepositoryError::UnsafePath(canonical));
    }
    if !canonical.is_file() {
        return Err(RepositoryError::Io(format!(
            "{}: not a regular file",
            canonical.display()
        )));
    }
    let mut file = File::open(&canonical)
        .map_err(|error| RepositoryError::Io(format!("{}: {error}", canonical.display())))?;
    let metadata = file
        .metadata()
        .map_err(|error| RepositoryError::Io(format!("{}: {error}", canonical.display())))?;
    if metadata.len() > MAX_SOURCE_BYTES {
        return Err(metadata_error(
            &canonical,
            0,
            format!("source exceeds {MAX_SOURCE_BYTES}-byte limit"),
        ));
    }
    let mut content = Vec::with_capacity(metadata.len() as usize);
    file.by_ref()
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut content)
        .map_err(|error| RepositoryError::Io(format!("{}: {error}", canonical.display())))?;
    if content.len() as u64 > MAX_SOURCE_BYTES {
        return Err(metadata_error(
            &canonical,
            0,
            format!("source exceeds {MAX_SOURCE_BYTES}-byte limit"),
        ));
    }
    let final_metadata = file
        .metadata()
        .map_err(|error| RepositoryError::Io(format!("{}: {error}", canonical.display())))?;
    if final_metadata.len() != metadata.len()
        || final_metadata.modified().ok() != metadata.modified().ok()
    {
        return Err(metadata_error(
            &canonical,
            0,
            "source changed while reading",
        ));
    }
    let mtime_ns = final_metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    Ok(SourceFile { content, mtime_ns })
}

/// Portage `EbuildMetadataPhase._start`: an ebuild whose head `EAPI=`
/// assignment (`_parse_eapi_ebuild_head`) names an EAPI `eapi_is_supported`
/// rejects is never sourced. Its metadata is `{"EAPI": eapi}` alone, so the
/// package stays in the tree and `get_mask_info` masks it as `EAPI <eapi>`.
/// Returns that EAPI, or `None` when the head EAPI is supported or unreadable.
pub(super) fn unsupported_head_eapi(cache: &MetadataCache, ebuild_path: &Path) -> Option<String> {
    let canonical_root = cache.canonical_root().ok()?;
    let ebuild = read_contained(&canonical_root, ebuild_path).ok()?;
    let eapi = declared_head_eapi(&String::from_utf8_lossy(&ebuild.content), ebuild_path).ok()?;
    // Portage _pms_eapi_re: the value is `[A-Za-z0-9+_.-]*`.
    let well_formed = !eapi.is_empty()
        && eapi
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '_' | '.' | '-'));
    (well_formed && supported_eapi_number(&eapi).is_none()).then_some(eapi)
}

fn parse_eapi_head(content: &str, path: &Path) -> Result<String, RepositoryError> {
    let eapi = declared_head_eapi(content, path)?;
    if supported_eapi_number(&eapi).is_none() {
        let line = content
            .lines()
            .position(|raw| raw.trim().starts_with("EAPI="))
            .map_or(0, |index| index + 1);
        return Err(metadata_error(
            path,
            line,
            format!("unsupported EAPI '{eapi}'"),
        ));
    }
    Ok(eapi)
}

/// The EAPI the ebuild's first non-blank, non-comment line assigns ("0" when
/// that line is not an `EAPI=` assignment), whether or not it is supported.
fn declared_head_eapi(content: &str, path: &Path) -> Result<String, RepositoryError> {
    for (index, raw) in content.lines().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line = strip_inline_comment(raw).trim();
        let Some(rhs) = line.strip_prefix("EAPI=") else {
            return Ok("0".to_string());
        };
        let words = shell_words(rhs, path, index + 1)?;
        if words.len() != 1 {
            return Err(metadata_error(path, index + 1, "invalid EAPI assignment"));
        }
        return Ok(restore_literal_dollars(&words[0]));
    }
    Ok("0".to_string())
}

fn strip_inline_comment(line: &str) -> &str {
    let chars = line.char_indices().collect::<Vec<_>>();
    let mut quote = None;
    let mut escaped = false;
    for (position, (byte, current)) in chars.iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if current == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if matches!(current, '\'' | '"') {
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
            }
            continue;
        }
        if current == '#'
            && quote.is_none()
            && position
                .checked_sub(1)
                .and_then(|previous| chars.get(previous))
                .is_none_or(|(_, previous)| previous.is_whitespace())
        {
            return &line[..byte];
        }
    }
    line
}

fn supported_eapi_number(eapi: &str) -> Option<u8> {
    match eapi {
        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => eapi.parse().ok(),
        "9-pre1" => Some(9),
        "3_pre1" | "3_pre2" => Some(3),
        "4_pre1" => Some(4),
        "5_pre1" | "5_pre2" => Some(5),
        "6_pre1" => Some(6),
        "7_pre1" => Some(7),
        _ => None,
    }
}

fn phase_available(eapi: u8, phase: &str) -> bool {
    match phase {
        "src_configure" | "src_prepare" => eapi >= 2,
        "pkg_pretend" => eapi >= 4,
        _ => true,
    }
}

fn metadata_error(path: &Path, line: usize, message: impl Into<String>) -> RepositoryError {
    RepositoryError::Metadata {
        path: path.to_path_buf(),
        line,
        message: message.into(),
    }
}

fn md5(content: &[u8]) -> String {
    crate::manifest::checksum_str(content, "MD5").expect("MD5 is supported")
}

fn split_revision(version: &str) -> (&str, &str) {
    if let Some((pv, revision)) = version.rsplit_once("-r")
        && !pv.is_empty()
        && !revision.is_empty()
        && revision.chars().all(|c| c.is_ascii_digit())
    {
        return (pv, &version[pv.len() + 1..]);
    }
    (version, "r0")
}

fn append_word(current: &mut String, value: &str) {
    let value = normalize(value);
    if value.is_empty() {
        return;
    }
    if !current.trim().is_empty() {
        current.push(' ');
    }
    current.push_str(&value);
}

fn normalize(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn valid_eclass_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '.' | '-'))
}

#[derive(Clone)]
struct Statement {
    line: usize,
    text: String,
}

fn statements(content: &str) -> Vec<Statement> {
    let chars = content.chars().collect::<Vec<_>>();
    let mut result = Vec::new();
    let mut text = String::new();
    let mut quote = None;
    let mut line = 1usize;
    let mut start_line = 1usize;
    let mut index = 0usize;
    let mut array_depth = 0usize;

    while index < chars.len() {
        let current = chars[index];
        if current == '\\' && quote != Some('\'') && chars.get(index + 1) == Some(&'\n') {
            index += 2;
            line += 1;
            continue;
        }
        if quote.is_none() && current == '#' && text.chars().last().is_none_or(char::is_whitespace)
        {
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if matches!(current, '\'' | '"') {
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
            }
            text.push(current);
            index += 1;
            continue;
        }
        if current == '\\' && quote != Some('\'') {
            text.push(current);
            if let Some(next) = chars.get(index + 1) {
                text.push(*next);
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if quote.is_none() && current == '(' && (array_depth > 0 || text.trim_end().ends_with('='))
        {
            array_depth += 1;
            text.push(current);
            index += 1;
            continue;
        }
        if quote.is_none() && current == ')' && array_depth > 0 {
            array_depth -= 1;
            text.push(current);
            index += 1;
            continue;
        }
        if quote.is_none() && array_depth == 0 && current == ';' {
            let terminator =
                if chars.get(index + 1) == Some(&';') && chars.get(index + 2) == Some(&'&') {
                    Some((";;&", 3))
                } else if chars.get(index + 1) == Some(&';') {
                    Some((";;", 2))
                } else if chars.get(index + 1) == Some(&'&') {
                    Some((";&", 2))
                } else {
                    None
                };
            if !text.trim().is_empty() {
                result.push(Statement {
                    line: start_line,
                    text: std::mem::take(&mut text),
                });
                if result.len() > MAX_STATEMENTS {
                    return result;
                }
            }
            if let Some((terminator, length)) = terminator {
                result.push(Statement {
                    line,
                    text: terminator.to_string(),
                });
                if result.len() > MAX_STATEMENTS {
                    return result;
                }
                index += length;
            } else {
                index += 1;
            }
            start_line = line;
            continue;
        }
        if quote.is_none() && array_depth == 0 && current == '\n' {
            if text.trim_end().ends_with("&&") || text.trim_end().ends_with("||") {
                text.push(' ');
                line += 1;
                index += 1;
                continue;
            }
            if !text.trim().is_empty() {
                result.push(Statement {
                    line: start_line,
                    text: std::mem::take(&mut text),
                });
                if result.len() > MAX_STATEMENTS {
                    return result;
                }
            }
            line += 1;
            start_line = line;
            index += 1;
            continue;
        }
        if current == '\n' {
            line += 1;
        }
        text.push(current);
        index += 1;
    }
    if !text.trim().is_empty() {
        result.push(Statement {
            line: start_line,
            text,
        });
    }
    result
}

fn command_arguments<'a>(statement: &'a str, command: &str) -> Option<&'a str> {
    let rest = statement.strip_prefix(command)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn condition_command(statement: &str) -> bool {
    let statement = statement.trim();
    if let Some(rest) = command_arguments(statement, "!") {
        return condition_command(rest);
    }
    arithmetic_body(statement).is_some()
        || statement.starts_with("[[")
        || statement.starts_with('[')
        || command_arguments(statement, "test").is_some()
        || command_arguments(statement, "has").is_some()
        || matches!(statement, "true" | "false")
        || ["declare", "typeset"].into_iter().any(|command| {
            command_arguments(statement, command).is_some_and(|arguments| {
                arguments
                    .split_whitespace()
                    .take_while(|word| word.starts_with('-'))
                    .any(|word| word[1..].contains('p'))
            })
        })
}

fn trailing_redirects<'a>(
    statement: &'a str,
    path: &Path,
    line: usize,
) -> Result<(&'a str, Vec<Redirect>), RepositoryError> {
    let spans = shell_word_spans(statement, path, line)?;
    let mut redirects = Vec::new();
    let mut remaining = spans.len();
    while remaining > 0 {
        let (start, end) = spans[remaining - 1];
        let token = &statement[start..end];
        if matches!(token, "2>&1" | "1>&2" | ">&1" | ">&2") {
            redirects.push(Redirect { target: None });
            remaining -= 1;
            continue;
        }
        if let Some(target) = attached_redirect_target(token) {
            if target.is_empty() {
                return Err(metadata_error(path, line, "redirect requires a target"));
            }
            redirects.push(Redirect {
                target: Some(target.to_string()),
            });
            remaining -= 1;
            continue;
        }
        if remaining >= 2 {
            let (operator_start, operator_end) = spans[remaining - 2];
            let operator = &statement[operator_start..operator_end];
            if matches!(operator, ">" | ">>" | "1>" | "1>>" | "2>" | "2>>" | "&>") {
                redirects.push(Redirect {
                    target: Some(token.to_string()),
                });
                remaining -= 2;
                continue;
            }
        }
        break;
    }
    let command_end = spans
        .get(remaining)
        .map_or(statement.len(), |(start, _)| *start);
    let command = statement[..command_end].trim_end();
    if command.is_empty() {
        return Err(metadata_error(path, line, "redirect has no command"));
    }
    redirects.reverse();
    Ok((command, redirects))
}

fn attached_redirect_target(token: &str) -> Option<&str> {
    ["1>>", "2>>", "&>>", ">>", "1>", "2>", "&>", ">"]
        .into_iter()
        .find_map(|operator| token.strip_prefix(operator))
}

fn shell_word_spans(
    input: &str,
    path: &Path,
    line: usize,
) -> Result<Vec<(usize, usize)>, RepositoryError> {
    let mut result = Vec::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    for (index, current) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if current == '\\' && quote != Some('\'') {
            start.get_or_insert(index);
            escaped = true;
            continue;
        }
        if matches!(current, '\'' | '"') {
            start.get_or_insert(index);
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
            }
            continue;
        }
        if current.is_whitespace() && quote.is_none() {
            if let Some(start) = start.take() {
                result.push((start, index));
                if result.len() > MAX_SHELL_WORDS {
                    return Err(metadata_error(
                        path,
                        line,
                        format!("shell input exceeds {MAX_SHELL_WORDS}-word limit"),
                    ));
                }
            }
        } else {
            start.get_or_insert(index);
        }
    }
    if quote.is_some() || escaped {
        return Err(metadata_error(path, line, "unterminated shell word"));
    }
    if let Some(start) = start {
        result.push((start, input.len()));
    }
    Ok(result)
}

fn command_list(
    statement: &str,
    path: &Path,
    line: usize,
) -> Result<Vec<(String, Option<CommandListOperator>)>, RepositoryError> {
    let chars = statement.char_indices().collect::<Vec<_>>();
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut test_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut cursor = 0usize;
    while cursor < chars.len() {
        let (byte, current) = chars[cursor];
        if escaped {
            escaped = false;
            cursor += 1;
            continue;
        }
        if current == '\\' && quote != Some('\'') {
            escaped = true;
            cursor += 1;
            continue;
        }
        if matches!(current, '\'' | '"') {
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
            }
            cursor += 1;
            continue;
        }
        if quote.is_some() {
            cursor += 1;
            continue;
        }
        let next = chars.get(cursor + 1).map(|(_, current)| *current);
        if current == '[' && next == Some('[') {
            test_depth = test_depth.saturating_add(1);
            cursor += 2;
            continue;
        }
        if current == ']' && next == Some(']') && test_depth > 0 {
            test_depth -= 1;
            cursor += 2;
            continue;
        }
        if test_depth == 0 {
            match current {
                '(' => paren_depth = paren_depth.saturating_add(1),
                ')' if paren_depth > 0 => paren_depth -= 1,
                _ => {}
            }
        }
        if test_depth == 0
            && paren_depth == 0
            && matches!((current, next), ('&', Some('&')) | ('|', Some('|')))
        {
            if result.len() >= MAX_SHELL_WORDS {
                return Err(metadata_error(
                    path,
                    line,
                    format!("command list exceeds {MAX_SHELL_WORDS}-clause limit"),
                ));
            }
            let clause = statement[start..byte].trim();
            if clause.is_empty() {
                return Err(metadata_error(path, line, "empty command-list clause"));
            }
            let operator = if current == '&' {
                CommandListOperator::And
            } else {
                CommandListOperator::Or
            };
            result.push((clause.to_string(), Some(operator)));
            let next_byte = chars
                .get(cursor + 2)
                .map_or(statement.len(), |(byte, _)| *byte);
            start = next_byte;
            cursor += 2;
            continue;
        }
        if test_depth == 0 && paren_depth == 0 && current == '|' {
            return Err(metadata_error(path, line, "pipelines are unsupported"));
        }
        if test_depth == 0
            && paren_depth == 0
            && current == '&'
            && !matches!(next, Some('>'))
            && cursor
                .checked_sub(1)
                .and_then(|index| chars.get(index))
                .is_none_or(|(_, previous)| *previous != '>')
        {
            return Err(metadata_error(
                path,
                line,
                "background commands are unsupported",
            ));
        }
        cursor += 1;
    }
    if quote.is_some() || escaped || test_depth != 0 || paren_depth != 0 {
        return Err(metadata_error(
            path,
            line,
            "unterminated command-list syntax",
        ));
    }
    let clause = statement[start..].trim();
    if clause.is_empty() {
        return Err(metadata_error(path, line, "empty command-list clause"));
    }
    if result.len() >= MAX_SHELL_WORDS {
        return Err(metadata_error(
            path,
            line,
            format!("command list exceeds {MAX_SHELL_WORDS}-clause limit"),
        ));
    }
    result.push((clause.to_string(), None));
    Ok(result)
}

fn validate_simple_clause(
    clause: &str,
    functions: &BTreeSet<String>,
    path: &Path,
    line: usize,
) -> Result<(), RepositoryError> {
    protect_shell_input(clause, path, line)?;
    let condition = condition_command(clause);
    let variable_assignment =
        assignment(clause).is_some() || array_element_assignment(clause).is_some();
    if !condition && !variable_assignment && has_unquoted_redirection(clause) {
        return Err(metadata_error(path, line, "unsupported redirection syntax"));
    }
    let supported = condition
        || variable_assignment
        || clause
            .split_whitespace()
            .next()
            .is_some_and(|command| functions.contains(command))
        || [
            "inherit",
            "source",
            ".",
            "EXPORT_FUNCTIONS",
            "declare",
            "typeset",
            "local",
            "shift",
            "unset",
            "export",
            "readonly",
            ":",
            "debug-print",
            "debug-print-function",
            "einfo",
            "elog",
            "ewarn",
            "eerror",
            "eqawarn",
            "die",
        ]
        .into_iter()
        .any(|command| command_arguments(clause, command).is_some());
    if supported {
        return Ok(());
    }
    let summary = clause.chars().take(120).collect::<String>();
    Err(metadata_error(
        path,
        line,
        format!("unsupported global shell statement '{summary}'"),
    ))
}

fn has_unquoted_redirection(input: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for current in input.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if current == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if matches!(current, '\'' | '"') {
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
            }
        } else if quote.is_none() && matches!(current, '<' | '>') {
            return true;
        }
    }
    false
}

fn for_clause<'a>(
    arguments: &'a str,
    path: &Path,
    line: usize,
) -> Result<(&'a str, &'a str), RepositoryError> {
    let name_end = arguments
        .find(char::is_whitespace)
        .unwrap_or(arguments.len());
    let name = &arguments[..name_end];
    let rest = arguments[name_end..].trim_start();
    let Some(words) = command_arguments(rest, "in") else {
        return Err(metadata_error(
            path,
            line,
            "only 'for name in words' loops are supported",
        ));
    };
    if !valid_variable_name(name) {
        return Err(metadata_error(path, line, "invalid for-loop variable"));
    }
    Ok((name, words))
}

fn find_loop_end(
    statements: &[Statement],
    start: usize,
    path: &Path,
    line: usize,
) -> Result<usize, RepositoryError> {
    let mut depth = 0usize;
    for (index, statement) in statements.iter().enumerate().skip(start) {
        let text = statement.text.trim();
        if command_arguments(text, "for").is_some() || command_arguments(text, "while").is_some() {
            if depth >= MAX_CONTROL_DEPTH {
                return Err(metadata_error(
                    path,
                    statement.line,
                    format!("loop nesting exceeds {MAX_CONTROL_DEPTH}"),
                ));
            }
            depth = depth
                .checked_add(1)
                .ok_or_else(|| metadata_error(path, statement.line, "loop nesting overflow"))?;
        } else if text == "done" {
            if depth == 0 {
                return Ok(index);
            }
            depth -= 1;
        }
    }
    Err(metadata_error(path, line, "unterminated loop"))
}

fn find_function_end(
    statements: &[Statement],
    start: usize,
    path: &Path,
    line: usize,
) -> Result<usize, RepositoryError> {
    let mut depth = 1i32;
    for (index, statement) in statements.iter().enumerate().skip(start) {
        depth = depth
            .checked_add(brace_delta(statement.text.trim()))
            .ok_or_else(|| metadata_error(path, statement.line, "function brace depth overflow"))?;
        if depth < 0 {
            return Err(metadata_error(
                path,
                statement.line,
                "unexpected function closing brace",
            ));
        }
        if depth == 0 {
            if statement.text.trim() != "}" {
                return Err(metadata_error(
                    path,
                    statement.line,
                    "function closing brace must be a standalone statement",
                ));
            }
            return Ok(index);
        }
    }
    Err(metadata_error(path, line, "unterminated function body"))
}

fn case_subject(statement: &str) -> Option<&str> {
    let rest = command_arguments(statement, "case")?;
    let subject = rest.strip_suffix("in")?;
    subject
        .ends_with(char::is_whitespace)
        .then(|| subject.trim_end())
        .filter(|subject| !subject.is_empty())
}

fn case_branch(statement: &str) -> Option<(&str, &str)> {
    let mut quote = None;
    let mut escaped = false;
    for (index, current) in statement.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if current == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if matches!(current, '\'' | '"') {
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
            }
            continue;
        }
        if current == ')' && quote.is_none() {
            return Some((&statement[..index], &statement[index + 1..]));
        }
    }
    None
}

fn case_patterns_match(
    patterns: &str,
    value: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<bool, RepositoryError> {
    for raw in split_case_patterns(patterns, path, line)? {
        let words = shell_words(raw.trim(), path, line)?;
        if words.len() != 1 {
            return Err(metadata_error(path, line, "invalid case pattern"));
        }
        let quoted = words[0].contains(QUOTED_WORD) || words[0].contains(QUOTED_DOLLAR);
        let word = words[0].replace(QUOTED_WORD, "");
        let mut pattern = expand_parameters(&word, vars, arrays, 0, path, line)?;
        if quoted {
            pattern = escape_glob_pattern(&pattern);
        }
        if shell_pattern_matches(value, &pattern, path, line)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn split_case_patterns<'a>(
    patterns: &'a str,
    path: &Path,
    line: usize,
) -> Result<Vec<&'a str>, RepositoryError> {
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (index, current) in patterns.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if current == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if matches!(current, '\'' | '"') {
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
            }
            continue;
        }
        if current == '|' && quote.is_none() {
            if result.len() >= MAX_CASE_PATTERNS {
                return Err(metadata_error(
                    path,
                    line,
                    format!("case exceeds {MAX_CASE_PATTERNS}-pattern limit"),
                ));
            }
            result.push(&patterns[start..index]);
            start = index + 1;
        }
    }
    if quote.is_some() || escaped {
        return Err(metadata_error(path, line, "unterminated case pattern"));
    }
    if result.len() >= MAX_CASE_PATTERNS {
        return Err(metadata_error(
            path,
            line,
            format!("case exceeds {MAX_CASE_PATTERNS}-pattern limit"),
        ));
    }
    result.push(&patterns[start..]);
    if result.iter().any(|pattern| pattern.trim().is_empty()) {
        return Err(metadata_error(path, line, "empty case pattern"));
    }
    Ok(result)
}

#[derive(Clone)]
struct ConditionWord {
    value: String,
    quoted: bool,
}

fn evaluate_condition(
    input: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<bool, RepositoryError> {
    let (input, redirects) = trailing_redirects(input, path, line)?;
    for redirect in redirects {
        let Some(target) = redirect.target else {
            continue;
        };
        let words = expanded_command_words(&target, vars, arrays, path, line)?;
        if words.len() != 1 || words[0].0 != "/dev/null" {
            return Err(metadata_error(
                path,
                line,
                "condition redirects are limited to /dev/null",
            ));
        }
    }
    if let Some(expression) = arithmetic_body(input) {
        return Ok(expanded_arithmetic_value(expression, vars, arrays, path, line)? != 0);
    }
    if input.trim_start().starts_with("[[") && partly_quoted_glob(input) {
        return Err(metadata_error(
            path,
            line,
            "partly quoted patterns are unsupported",
        ));
    }
    let mut words = shell_words(input, path, line)?
        .into_iter()
        .map(|word| {
            let quoted = word.contains(QUOTED_WORD) || word.contains(QUOTED_DOLLAR);
            let word = word.replace(QUOTED_WORD, "");
            expand_parameters(&word, vars, arrays, 0, path, line)
                .map(|value| ConditionWord { value, quoted })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut negate = false;
    while words.first().is_some_and(|word| word.value == "!") {
        words.remove(0);
        negate = !negate;
    }
    if words.is_empty() {
        return Err(metadata_error(path, line, "empty conditional command"));
    }
    let result = match words[0].value.as_str() {
        "[[" => {
            if words.last().is_none_or(|word| word.value != "]]") {
                return Err(metadata_error(
                    path,
                    line,
                    "unterminated '[[ ... ]]' condition",
                ));
            }
            evaluate_test_expression(&words[1..words.len() - 1], true, path, line)?
        }
        "[" => {
            if words.last().is_none_or(|word| word.value != "]") {
                return Err(metadata_error(
                    path,
                    line,
                    "unterminated '[ ... ]' condition",
                ));
            }
            evaluate_test_expression(&words[1..words.len() - 1], false, path, line)?
        }
        "test" => evaluate_test_expression(&words[1..], false, path, line)?,
        "true" if words.len() == 1 => true,
        "false" if words.len() == 1 => false,
        "has" => {
            let fields = words[1..]
                .iter()
                .flat_map(|word| {
                    if word.quoted {
                        vec![word.value.as_str()]
                    } else {
                        word.value.split_whitespace().collect()
                    }
                })
                .collect::<Vec<_>>();
            let Some((needle, haystack)) = fields.split_first() else {
                return Err(metadata_error(path, line, "has requires a search value"));
            };
            haystack.contains(needle)
        }
        "declare" | "typeset" => {
            if words.len() < 3
                || !words[1].value.starts_with('-')
                || !words[1].value[1..].contains('p')
                || words[2..]
                    .iter()
                    .any(|word| !valid_variable_name(&word.value))
            {
                return Err(metadata_error(path, line, "unsupported declare condition"));
            }
            words[2..].iter().all(|word| {
                vars.contains_key(&word.value)
                    || arrays.contains_key(&word.value)
                    || arrays.associative.contains_key(&word.value)
            })
        }
        command => {
            return Err(metadata_error(
                path,
                line,
                format!("unsupported condition command '{command}'"),
            ));
        }
    };
    Ok(result != negate)
}

/// Whether a word of `input` has both quoted parts and an unquoted glob
/// character, like `"${PV}"*`: bash matches the quoted parts literally and
/// the rest as a pattern, which [`evaluate_test_expression`] does not model
/// (it treats a word as all pattern or all literal).
fn partly_quoted_glob(input: &str) -> bool {
    let (mut quoted_part, mut glob) = (false, false);
    for (_, current, kind) in ShellScan::new(input) {
        match kind {
            ShellChar::Quoting => quoted_part = true,
            ShellChar::Quoted => {}
            ShellChar::Unquoted if matches!(current, '*' | '?' | '[') => glob = true,
            ShellChar::Unquoted if current.is_whitespace() => {
                if quoted_part && glob {
                    return true;
                }
                (quoted_part, glob) = (false, false);
            }
            ShellChar::Unquoted => {}
        }
    }
    quoted_part && glob
}

/// How [`ShellScan`] sees one character of shell text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellChar {
    /// Outside any quoting.
    Unquoted,
    /// A quote delimiter or an escaping backslash.
    Quoting,
    /// Inside quotes, or the character a backslash escapes.
    Quoted,
}

/// The one quote/escape scanner of the shell text helpers: bash's single
/// quotes (no escapes inside), double quotes (backslash escapes) and
/// backslash escapes outside quotes. Paren depth is the caller's.
struct ShellScan<'a> {
    chars: std::str::CharIndices<'a>,
    quote: Option<char>,
    escaped: bool,
}

impl<'a> ShellScan<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            chars: input.char_indices(),
            quote: None,
            escaped: false,
        }
    }

    /// Whether the text ended outside quotes and not after a lone backslash.
    fn closed(&self) -> bool {
        self.quote.is_none() && !self.escaped
    }
}

impl Iterator for ShellScan<'_> {
    type Item = (usize, char, ShellChar);

    fn next(&mut self) -> Option<Self::Item> {
        let (index, current) = self.chars.next()?;
        if self.escaped {
            self.escaped = false;
            return Some((index, current, ShellChar::Quoted));
        }
        let kind = match (self.quote, current) {
            (Some(open), _) if current == open => {
                self.quote = None;
                ShellChar::Quoting
            }
            (Some('"'), '\\') | (None, '\\') => {
                self.escaped = true;
                ShellChar::Quoting
            }
            (Some(_), _) => ShellChar::Quoted,
            (None, '\'' | '"') => {
                self.quote = Some(current);
                ShellChar::Quoting
            }
            (None, _) => ShellChar::Unquoted,
        };
        Some((index, current, kind))
    }
}

/// Tracks unquoted paren depth over [`ShellScan`]; `None` on a `)` that
/// closes nothing.
fn paren_depth(depth: usize, current: char, kind: ShellChar) -> Option<usize> {
    match (kind, current) {
        (ShellChar::Unquoted, '(') => Some(depth + 1),
        (ShellChar::Unquoted, ')') => depth.checked_sub(1),
        _ => Some(depth),
    }
}

fn evaluate_test_expression(
    words: &[ConditionWord],
    pattern_equality: bool,
    path: &Path,
    line: usize,
) -> Result<bool, RepositoryError> {
    let words = strip_condition_parentheses(words, path, line)?;
    if words.is_empty() {
        return Err(metadata_error(path, line, "empty test expression"));
    }
    if let Some(index) = condition_operator(words, "||", path, line)? {
        let left = evaluate_test_expression(&words[..index], pattern_equality, path, line)?;
        let right = evaluate_test_expression(&words[index + 1..], pattern_equality, path, line)?;
        return Ok(left || right);
    }
    if let Some(index) = condition_operator(words, "&&", path, line)? {
        let left = evaluate_test_expression(&words[..index], pattern_equality, path, line)?;
        let right = evaluate_test_expression(&words[index + 1..], pattern_equality, path, line)?;
        return Ok(left && right);
    }
    if words[0].value == "!" {
        return Ok(!evaluate_test_expression(
            &words[1..],
            pattern_equality,
            path,
            line,
        )?);
    }
    match words {
        [word] => Ok(!word.value.is_empty()),
        [operator, operand] if operator.value == "-n" => Ok(!operand.value.is_empty()),
        [operator, operand] if operator.value == "-z" => Ok(operand.value.is_empty()),
        [left, operator, right] => match operator.value.as_str() {
            "=" | "==" | "!=" => {
                let equal = if pattern_equality && !right.quoted {
                    shell_pattern_matches(&left.value, &right.value, path, line)?
                } else {
                    left.value == right.value
                };
                Ok(if operator.value == "!=" {
                    !equal
                } else {
                    equal
                })
            }
            "<" => Ok(left.value < right.value),
            ">" => Ok(left.value > right.value),
            "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
                let parse = |word: &str| {
                    if word.is_empty() {
                        Ok(0i128)
                    } else {
                        word.parse::<i128>().map_err(|_| {
                            metadata_error(path, line, "non-integer numeric test operand")
                        })
                    }
                };
                let left = parse(&left.value)?;
                let right = parse(&right.value)?;
                Ok(match operator.value.as_str() {
                    "-eq" => left == right,
                    "-ne" => left != right,
                    "-lt" => left < right,
                    "-le" => left <= right,
                    "-gt" => left > right,
                    "-ge" => left >= right,
                    _ => unreachable!(),
                })
            }
            operator => Err(metadata_error(
                path,
                line,
                format!("unsupported test operator '{operator}'"),
            )),
        },
        _ => Err(metadata_error(path, line, "unsupported test expression")),
    }
}

fn strip_condition_parentheses<'a>(
    mut words: &'a [ConditionWord],
    path: &Path,
    line: usize,
) -> Result<&'a [ConditionWord], RepositoryError> {
    while words.first().is_some_and(|word| word.value == "(")
        && words.last().is_some_and(|word| word.value == ")")
    {
        let mut depth = 0i32;
        let mut closes_at_end = false;
        for (index, word) in words.iter().enumerate() {
            match word.value.as_str() {
                "(" => depth += 1,
                ")" => {
                    depth -= 1;
                    if depth < 0 {
                        return Err(metadata_error(path, line, "unbalanced test parentheses"));
                    }
                    if depth == 0 {
                        closes_at_end = index + 1 == words.len();
                        break;
                    }
                }
                _ => {}
            }
        }
        if !closes_at_end {
            break;
        }
        words = &words[1..words.len() - 1];
    }
    Ok(words)
}

fn condition_operator(
    words: &[ConditionWord],
    operator: &str,
    path: &Path,
    line: usize,
) -> Result<Option<usize>, RepositoryError> {
    let mut depth = 0i32;
    for (index, word) in words.iter().enumerate() {
        match word.value.as_str() {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth < 0 {
                    return Err(metadata_error(path, line, "unbalanced test parentheses"));
                }
            }
            value if value == operator && depth == 0 => return Ok(Some(index)),
            _ => {}
        }
    }
    if depth != 0 {
        return Err(metadata_error(path, line, "unbalanced test parentheses"));
    }
    Ok(None)
}

fn escape_glob_pattern(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for current in value.chars() {
        if matches!(current, '\\' | '*' | '?' | '[') {
            escaped.push('\\');
        }
        escaped.push(current);
    }
    escaped
}

fn shell_pattern_matches(
    value: &str,
    pattern: &str,
    path: &Path,
    line: usize,
) -> Result<bool, RepositoryError> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(metadata_error(
            path,
            line,
            format!("shell pattern exceeds {MAX_PATTERN_BYTES}-byte limit"),
        ));
    }
    crate::xattr::matches_pattern(value, pattern)
        .map_err(|error| metadata_error(path, line, format!("invalid shell pattern: {error}")))
}

fn shell_words(input: &str, path: &Path, line: usize) -> Result<Vec<String>, RepositoryError> {
    if input.len() > MAX_VALUE_BYTES {
        return Err(metadata_error(
            path,
            line,
            format!("shell input exceeds {MAX_VALUE_BYTES}-byte limit"),
        ));
    }
    let protected = protect_shell_input(input, path, line)?;
    let words = shell_words::split(&protected)
        .map_err(|error| metadata_error(path, line, error.to_string()))?;
    if words.len() > MAX_SHELL_WORDS {
        Err(metadata_error(
            path,
            line,
            format!("shell input exceeds {MAX_SHELL_WORDS}-word limit"),
        ))
    } else {
        Ok(words)
    }
}

fn protect_shell_input(input: &str, path: &Path, line: usize) -> Result<String, RepositoryError> {
    if input.contains([LITERAL_DOLLAR, QUOTED_DOLLAR, QUOTED_WORD]) {
        return Err(metadata_error(
            path,
            line,
            "reserved parser marker in source",
        ));
    }
    let chars = input.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(input.len());
    let mut quote = None;
    let mut index = 0usize;
    while index < chars.len() {
        let current = chars[index];
        if current == '\\' && quote != Some('\'') {
            if chars.get(index + 1) == Some(&'$') {
                output.push(QUOTED_WORD);
                output.push(LITERAL_DOLLAR);
                index += 2;
                continue;
            }
            output.push(QUOTED_WORD);
            output.push(current);
            if let Some(next) = chars.get(index + 1) {
                output.push(*next);
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if matches!(current, '\'' | '"') {
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
                output.push(current);
                output.push(QUOTED_WORD);
                index += 1;
                continue;
            }
            output.push(current);
            index += 1;
            continue;
        }
        if current == '`' && quote != Some('\'') {
            return Err(metadata_error(
                path,
                line,
                "backtick command substitution is unsupported",
            ));
        }
        if quote.is_none() && matches!(current, '<' | '>') && chars.get(index + 1) == Some(&'(') {
            return Err(metadata_error(
                path,
                line,
                "process substitution is unsupported",
            ));
        }
        if current == '$' {
            if quote.is_none() && matches!(chars.get(index + 1), Some('\'' | '"' | '[')) {
                return Err(metadata_error(
                    path,
                    line,
                    "ANSI-C, localized, and legacy arithmetic expansions are unsupported",
                ));
            }
            output.push(match quote {
                Some('\'') => LITERAL_DOLLAR,
                Some('"') => QUOTED_DOLLAR,
                _ => '$',
            });
        } else {
            output.push(current);
        }
        index += 1;
    }
    Ok(output)
}

fn expanded_command_words(
    input: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<Vec<(String, bool)>, RepositoryError> {
    let mut expanded_words = Vec::new();
    let mut expanded_bytes = 0usize;
    for parsed_word in shell_words(input, path, line)? {
        let quoted = parsed_word.contains(QUOTED_WORD) || parsed_word.contains(QUOTED_DOLLAR);
        let parsed_word = parsed_word.replace(QUOTED_WORD, "");
        let words = if quoted {
            vec![parsed_word]
        } else {
            brace_expand(&parsed_word, path, line)?
        };
        for word in words {
            if let Some(values) = array_at_word(&word, vars, arrays, path, line)? {
                for value in values {
                    let fields = if quoted {
                        vec![value]
                    } else {
                        value.split_whitespace().map(str::to_string).collect()
                    };
                    for field in fields {
                        if expanded_words.len() >= MAX_SHELL_WORDS {
                            return Err(metadata_error(
                                path,
                                line,
                                format!("expansion exceeds {MAX_SHELL_WORDS}-word limit"),
                            ));
                        }
                        expanded_bytes = expanded_bytes
                            .checked_add(field.len())
                            .ok_or_else(|| metadata_error(path, line, "expansion size overflow"))?;
                        if expanded_bytes > MAX_VALUE_BYTES {
                            return Err(metadata_error(
                                path,
                                line,
                                format!("expansion exceeds {MAX_VALUE_BYTES}-byte limit"),
                            ));
                        }
                        expanded_words.push((field, quoted));
                    }
                }
                continue;
            }
            let expanded = expand_parameters(&word, vars, arrays, 0, path, line)?;
            if quoted {
                if expanded_words.len() >= MAX_SHELL_WORDS {
                    return Err(metadata_error(
                        path,
                        line,
                        format!("expansion exceeds {MAX_SHELL_WORDS}-word limit"),
                    ));
                }
                expanded_bytes = expanded_bytes
                    .checked_add(expanded.len())
                    .ok_or_else(|| metadata_error(path, line, "expansion size overflow"))?;
                if expanded_bytes > MAX_VALUE_BYTES {
                    return Err(metadata_error(
                        path,
                        line,
                        format!("expansion exceeds {MAX_VALUE_BYTES}-byte limit"),
                    ));
                }
                expanded_words.push((expanded, true));
            } else {
                for field in expanded.split_whitespace() {
                    if expanded_words.len() >= MAX_SHELL_WORDS {
                        return Err(metadata_error(
                            path,
                            line,
                            format!("expansion exceeds {MAX_SHELL_WORDS}-word limit"),
                        ));
                    }
                    expanded_bytes = expanded_bytes
                        .checked_add(field.len())
                        .ok_or_else(|| metadata_error(path, line, "expansion size overflow"))?;
                    if expanded_bytes > MAX_VALUE_BYTES {
                        return Err(metadata_error(
                            path,
                            line,
                            format!("expansion exceeds {MAX_VALUE_BYTES}-byte limit"),
                        ));
                    }
                    expanded_words.push((field.to_string(), false));
                }
            }
        }
    }
    let mut pathname_words = Vec::new();
    let mut pathname_bytes = 0usize;
    for (word, quoted) in expanded_words {
        let words = if quoted {
            vec![word]
        } else {
            pathname_expand(&word, path, line)?
        };
        for word in words {
            if pathname_words.len() >= MAX_SHELL_WORDS {
                return Err(metadata_error(
                    path,
                    line,
                    format!("expansion exceeds {MAX_SHELL_WORDS}-word limit"),
                ));
            }
            pathname_bytes = pathname_bytes
                .checked_add(word.len())
                .ok_or_else(|| metadata_error(path, line, "expansion size overflow"))?;
            if pathname_bytes > MAX_VALUE_BYTES {
                return Err(metadata_error(
                    path,
                    line,
                    format!("expansion exceeds {MAX_VALUE_BYTES}-byte limit"),
                ));
            }
            pathname_words.push((word, quoted));
        }
    }
    Ok(pathname_words)
}

fn brace_expand(input: &str, path: &Path, line: usize) -> Result<Vec<String>, RepositoryError> {
    fn expand(
        input: &str,
        depth: usize,
        output: &mut Vec<String>,
        path: &Path,
        line: usize,
    ) -> Result<(), RepositoryError> {
        if depth > MAX_EXPANSION_DEPTH {
            return Err(metadata_error(
                path,
                line,
                format!("brace expansion exceeds depth {MAX_EXPANSION_DEPTH}"),
            ));
        }
        let Some((start, end)) = brace_pair(input) else {
            if output.len() >= MAX_SHELL_WORDS {
                return Err(metadata_error(
                    path,
                    line,
                    format!("brace expansion exceeds {MAX_SHELL_WORDS}-word limit"),
                ));
            }
            output.push(input.to_string());
            return Ok(());
        };
        let body = &input[start + 1..end];
        let Some(alternatives) = brace_alternatives(body, path, line)? else {
            if output.len() >= MAX_SHELL_WORDS {
                return Err(metadata_error(
                    path,
                    line,
                    format!("brace expansion exceeds {MAX_SHELL_WORDS}-word limit"),
                ));
            }
            output.push(input.to_string());
            return Ok(());
        };
        for alternative in alternatives {
            let mut expanded = String::with_capacity(input.len() + alternative.len());
            expanded.push_str(&input[..start]);
            expanded.push_str(&alternative);
            expanded.push_str(&input[end + 1..]);
            ensure_expansion_bound(&expanded, path, line)?;
            expand(&expanded, depth + 1, output, path, line)?;
        }
        Ok(())
    }

    let mut output = Vec::new();
    expand(input, 0, &mut output, path, line)?;
    Ok(output)
}

fn brace_pair(input: &str) -> Option<(usize, usize)> {
    let mut escaped = false;
    let mut depth = 0usize;
    let mut start = None;
    let chars = input.char_indices().collect::<Vec<_>>();
    for (position, (index, current)) in chars.iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if current == '\\' {
            escaped = true;
            continue;
        }
        if current == '{'
            && chars
                .get(position.wrapping_sub(1))
                .is_none_or(|(_, previous)| *previous != '$')
        {
            if depth == 0 {
                start = Some(index);
            }
            depth += 1;
        } else if current == '}' && depth > 0 {
            depth -= 1;
            if depth == 0 {
                return start.map(|start| (start, index));
            }
        }
    }
    None
}

fn brace_alternatives(
    body: &str,
    path: &Path,
    line: usize,
) -> Result<Option<Vec<String>>, RepositoryError> {
    let mut alternatives = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (index, current) in body.char_indices() {
        match current {
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            ',' if depth == 0 => {
                alternatives.push(body[start..index].to_string());
                start = index + 1;
            }
            _ => {}
        }
    }
    if !alternatives.is_empty() {
        alternatives.push(body[start..].to_string());
        return Ok(Some(alternatives));
    }
    let parts = body.split("..").collect::<Vec<_>>();
    if !(2..=3).contains(&parts.len()) {
        return Ok(None);
    }
    let step = if parts.len() == 3 {
        parts[2]
            .parse::<i64>()
            .ok()
            .filter(|step| *step != 0)
            .ok_or_else(|| metadata_error(path, line, "invalid brace range step"))?
            .unsigned_abs()
    } else {
        1
    };
    if let (Ok(first), Ok(last)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>()) {
        let ascending = first <= last;
        let mut current = first;
        loop {
            if alternatives.len() >= MAX_SHELL_WORDS {
                return Err(metadata_error(
                    path,
                    line,
                    format!("brace expansion exceeds {MAX_SHELL_WORDS}-word limit"),
                ));
            }
            alternatives.push(current.to_string());
            if current == last {
                break;
            }
            let next = if ascending {
                current.checked_add_unsigned(step)
            } else {
                current.checked_sub_unsigned(step)
            };
            let Some(next) = next else {
                return Err(metadata_error(path, line, "brace range overflow"));
            };
            if (ascending && next > last) || (!ascending && next < last) {
                break;
            }
            current = next;
        }
        return Ok(Some(alternatives));
    }
    let (Some(first), Some(last)) = (
        parts[0]
            .chars()
            .next()
            .filter(|_| parts[0].chars().count() == 1),
        parts[1]
            .chars()
            .next()
            .filter(|_| parts[1].chars().count() == 1),
    ) else {
        return Ok(None);
    };
    if !first.is_ascii() || !last.is_ascii() {
        return Err(metadata_error(
            path,
            line,
            "brace character ranges must be ASCII",
        ));
    }
    let ascending = first <= last;
    let mut current = first as u8;
    let last = last as u8;
    loop {
        if alternatives.len() >= MAX_SHELL_WORDS {
            return Err(metadata_error(
                path,
                line,
                format!("brace expansion exceeds {MAX_SHELL_WORDS}-word limit"),
            ));
        }
        alternatives.push(char::from(current).to_string());
        if current == last {
            break;
        }
        let step =
            u8::try_from(step).map_err(|_| metadata_error(path, line, "brace step overflow"))?;
        let next = if ascending {
            current.checked_add(step)
        } else {
            current.checked_sub(step)
        };
        let Some(next) = next else {
            return Err(metadata_error(path, line, "brace range overflow"));
        };
        if (ascending && next > last) || (!ascending && next < last) {
            break;
        }
        current = next;
    }
    Ok(Some(alternatives))
}

fn pathname_expand(
    word: &str,
    current_path: &Path,
    line: usize,
) -> Result<Vec<String>, RepositoryError> {
    if !word.contains(['*', '?', '[']) {
        return Ok(vec![word.to_string()]);
    }
    let root = repository_root_for(current_path).ok_or_else(|| {
        metadata_error(
            current_path,
            line,
            "unable to bound pathname expansion to a repository",
        )
    })?;
    let base = current_path
        .parent()
        .unwrap_or(current_path)
        .canonicalize()
        .map_err(|error| RepositoryError::Io(format!("{}: {error}", current_path.display())))?;
    if !base.starts_with(&root) {
        return Err(metadata_error(
            current_path,
            line,
            "pathname expansion base is outside the repository root",
        ));
    }
    let pattern = Path::new(word);
    let absolute = pattern.is_absolute();
    let relative = if absolute {
        pattern.strip_prefix(&root).map_err(|_| {
            metadata_error(
                pattern,
                line,
                "pathname pattern is outside the repository root",
            )
        })?
    } else {
        pattern
    };
    let mut candidates = vec![if absolute { root.clone() } else { base.clone() }];
    for component in relative.components() {
        use std::path::Component;
        let Component::Normal(component) = component else {
            return Err(metadata_error(
                pattern,
                line,
                "pathname expansion only accepts repository-local normal components",
            ));
        };
        let component = component.to_str().ok_or_else(|| {
            metadata_error(pattern, line, "pathname expansion requires UTF-8 paths")
        })?;
        let wildcard = component.contains(['*', '?', '[']);
        let mut next = Vec::new();
        for candidate in candidates {
            if wildcard {
                let directory = match candidate.canonicalize() {
                    Ok(directory) => directory,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(RepositoryError::Io(format!(
                            "{}: {error}",
                            candidate.display()
                        )));
                    }
                };
                if !directory.starts_with(&root) {
                    return Err(metadata_error(
                        &directory,
                        line,
                        "pathname expansion escaped the repository root",
                    ));
                }
                let entries = match std::fs::read_dir(&directory) {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(RepositoryError::Io(format!(
                            "{}: {error}",
                            directory.display()
                        )));
                    }
                };
                for entry in entries {
                    let entry = entry.map_err(|error| {
                        RepositoryError::Io(format!("{}: {error}", candidate.display()))
                    })?;
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else {
                        continue;
                    };
                    if name.starts_with('.') && !component.starts_with('.') {
                        continue;
                    }
                    if shell_pattern_matches(name, component, current_path, line)? {
                        next.push(entry.path());
                    }
                }
            } else {
                next.push(candidate.join(component));
            }
            if next.len() > MAX_GLOB_CANDIDATES {
                return Err(metadata_error(
                    current_path,
                    line,
                    format!("pathname expansion exceeds {MAX_GLOB_CANDIDATES}-candidate limit"),
                ));
            }
        }
        candidates = next;
    }
    let mut matches = Vec::new();
    for candidate in candidates {
        if !candidate.exists() {
            continue;
        }
        let canonical = candidate
            .canonicalize()
            .map_err(|error| RepositoryError::Io(format!("{}: {error}", candidate.display())))?;
        if !canonical.starts_with(&root) {
            return Err(metadata_error(
                &canonical,
                line,
                "pathname expansion escaped the repository root",
            ));
        }
        let display = if absolute {
            canonical.display().to_string()
        } else {
            canonical
                .strip_prefix(&base)
                .map_err(|_| {
                    metadata_error(
                        &canonical,
                        line,
                        "pathname expansion escaped its repository-local base",
                    )
                })?
                .display()
                .to_string()
        };
        matches.push(display);
    }
    matches.sort();
    if matches.is_empty() {
        Ok(vec![word.to_string()])
    } else {
        Ok(matches)
    }
}

fn repository_root_for(path: &Path) -> Option<PathBuf> {
    let mut current = path.parent()?;
    for _ in 0..MAX_ECLASS_DEPTH {
        if current.join("profiles/repo_name").is_file() {
            return current.canonicalize().ok();
        }
        current = current.parent()?;
    }
    None
}

fn array_at_word(
    word: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<Option<Vec<String>>, RepositoryError> {
    let rest = word
        .strip_prefix('$')
        .or_else(|| word.strip_prefix(QUOTED_DOLLAR));
    let Some(rest) = rest else {
        return Ok(None);
    };
    let expression = if rest == "@" {
        "@"
    } else {
        let Some(expression) = rest
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
        else {
            return Ok(None);
        };
        expression
    };
    if expression == "@" {
        return Ok(Some(positional_values(vars)));
    }
    if let Some(specification) = expression
        .strip_prefix('@')
        .and_then(array_slice_specification)
    {
        return array_slice_values(
            positional_slice_input(vars),
            specification,
            vars,
            arrays,
            path,
            line,
        )
        .map(Some);
    }
    let (indices, expression) = if let Some(expression) = expression.strip_prefix('!') {
        (true, expression)
    } else {
        (false, expression)
    };
    let Some(selector) = expression.find("[@]").or_else(|| expression.find("[*]")) else {
        return Ok(None);
    };
    let name = &expression[..selector];
    let operator = &expression[selector + 3..];
    if !valid_variable_name(name) {
        return Ok(None);
    }
    refuse_associative_listing(name, arrays, path, line)?;
    if indices {
        if !operator.is_empty() {
            return Err(metadata_error(
                path,
                line,
                "array-key parameter operators are unsupported",
            ));
        }
        return Ok(Some(if let Some(array) = arrays.get(name) {
            array.keys().map(usize::to_string).collect()
        } else if let Some(array) = arrays.associative.get(name) {
            array.keys().cloned().collect()
        } else if vars.contains_key(name) {
            vec!["0".to_string()]
        } else {
            Vec::new()
        }));
    }
    let Some(mut values) = array_values(name, vars, arrays) else {
        return Ok(Some(Vec::new()));
    };
    let operator = if let Some(specification) = array_slice_specification(operator) {
        values = array_slice_values(values, specification, vars, arrays, path, line)?;
        ""
    } else {
        operator
    };
    if !operator.is_empty() {
        for value in &mut values {
            *value = expand_parameter_value(
                ParameterTarget::Scalar(String::new()),
                operator,
                Some(value.clone()),
                vars,
                arrays,
                0,
                path,
                line,
            )?;
        }
    }
    Ok(Some(values))
}

/// Bash lists an associative array's keys and values in its hash table's
/// order, which this evaluator does not model (it keeps them sorted). A
/// listing of more than one element is refused, so the Bash backend
/// evaluates the ebuild instead.
fn refuse_associative_listing(
    name: &str,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<(), RepositoryError> {
    if arrays
        .associative
        .get(name)
        .is_some_and(|array| array.len() > 1)
    {
        return Err(metadata_error(
            path,
            line,
            "listing an associative array is unsupported",
        ));
    }
    Ok(())
}

fn array_values(
    name: &str,
    vars: &BTreeMap<String, String>,
    arrays: &ShellArrays,
) -> Option<Vec<String>> {
    arrays
        .get(name)
        .map(|array| array.values().cloned().collect())
        .or_else(|| {
            arrays
                .associative
                .get(name)
                .map(|array| array.values().cloned().collect())
        })
        .or_else(|| vars.get(name).map(|value| vec![value.clone()]))
}

fn positional_slice_input(vars: &BTreeMap<String, String>) -> Vec<String> {
    let mut values = positional_values(vars);
    values.insert(0, vars.get(INTERNAL_ZERO).cloned().unwrap_or_default());
    values
}

fn array_slice_specification(operator: &str) -> Option<&str> {
    let specification = operator.strip_prefix(':')?;
    (!matches!(specification.chars().next(), Some('-' | '+' | '=' | '?'))).then_some(specification)
}

fn array_slice_values(
    values: Vec<String>,
    specification: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<Vec<String>, RepositoryError> {
    let mut parts = specification.split(':');
    let offset = parts.next().unwrap_or("").trim();
    let length = parts.next().map(str::trim);
    if offset.is_empty() || parts.next().is_some() {
        return Err(metadata_error(path, line, "invalid array slice"));
    }
    let offset = arithmetic_value(offset, vars, arrays, path, line)?;
    let start = if offset < 0 {
        values
            .len()
            .saturating_sub(offset.unsigned_abs().min(usize::MAX as u128) as usize)
    } else {
        usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(values.len())
    };
    let end = if let Some(length) = length {
        let length = arithmetic_value(length, vars, arrays, path, line)?;
        if length < 0 {
            return Err(metadata_error(
                path,
                line,
                "array slice length must be non-negative",
            ));
        }
        start
            .saturating_add(usize::try_from(length).unwrap_or(usize::MAX))
            .min(values.len())
    } else {
        values.len()
    };
    Ok(values[start..end].to_vec())
}

fn array_at_parameter(expression: &str) -> bool {
    expression
        .strip_prefix('!')
        .unwrap_or(expression)
        .strip_suffix("[@]")
        .is_some_and(valid_variable_name)
}

fn arithmetic_body(input: &str) -> Option<&str> {
    input
        .trim()
        .strip_prefix("((")?
        .strip_suffix("))")
        .map(str::trim)
}

fn arithmetic_expansion_body(input: &str) -> Option<&str> {
    arithmetic_body(input.trim().strip_prefix('$')?)
}

fn restore_literal_dollars(value: &str) -> String {
    value
        .replace(QUOTED_WORD, "")
        .replace([LITERAL_DOLLAR, QUOTED_DOLLAR], "$")
}

/// True when an assignment statement carries the `readonly` builtin among the
/// prefixes [`assignment`] skips.
fn declares_readonly(statement: &str) -> bool {
    let mut statement = statement.trim_start();
    loop {
        if statement.starts_with("readonly ") {
            return true;
        }
        match statement.strip_prefix("export ") {
            Some(rest) => statement = rest.trim_start(),
            None => return false,
        }
    }
}

fn assignment(statement: &str) -> Option<(&str, bool, &str)> {
    let mut statement = statement.trim_start();
    while let Some(rest) = statement
        .strip_prefix("export ")
        .or_else(|| statement.strip_prefix("readonly "))
    {
        statement = rest.trim_start();
    }
    let key_end = statement
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(statement.len());
    let key = &statement[..key_end];
    if key.is_empty()
        || key.starts_with(|c: char| c.is_ascii_digit())
        || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let rest = &statement[key_end..];
    if let Some(rhs) = rest.strip_prefix("+=") {
        Some((key, true, rhs))
    } else {
        rest.strip_prefix('=').map(|rhs| (key, false, rhs))
    }
}

fn declaration_target_name(arguments: &str) -> Option<String> {
    let mut rest = arguments.trim_start();
    while rest.starts_with('-') {
        let end = rest.find(char::is_whitespace)?;
        rest = rest[end..].trim_start();
    }
    let end = rest
        .find(|current: char| current.is_whitespace() || matches!(current, '=' | '+' | '[' | '('))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    valid_variable_name(name).then(|| name.to_string())
}

fn array_element_assignment(statement: &str) -> Option<(&str, &str, &str)> {
    let statement = statement.trim_start();
    let name_end = statement
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(statement.len());
    let name = &statement[..name_end];
    if !valid_variable_name(name) || !statement[name_end..].starts_with('[') {
        return None;
    }
    let close = statement[name_end + 1..].find(']')? + name_end + 1;
    let rhs = statement[close + 1..].strip_prefix('=')?;
    Some((name, &statement[name_end + 1..close], rhs))
}

fn array_element_reference(statement: &str) -> Option<(&str, &str)> {
    let open = statement.find('[')?;
    let name = &statement[..open];
    let selector = statement[open + 1..].strip_suffix(']')?;
    (valid_variable_name(name) && !selector.is_empty()).then_some((name, selector))
}

fn array_index(
    expression: &str,
    maximum: Option<usize>,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<usize, RepositoryError> {
    let expression = expand_parameters(expression, vars, arrays, 0, path, line)?;
    let index = arithmetic_value(&expression, vars, arrays, path, line)?;
    if index < 0 {
        let end = maximum
            .and_then(|maximum| maximum.checked_add(1))
            .unwrap_or(0);
        let magnitude = usize::try_from(index.unsigned_abs()).unwrap_or(usize::MAX);
        return end.checked_sub(magnitude).ok_or_else(|| {
            metadata_error(
                path,
                line,
                "negative array index is before the first element",
            )
        });
    }
    if index > MAX_ARRAY_INDEX as i128 {
        return Err(metadata_error(
            path,
            line,
            format!("array index exceeds {MAX_ARRAY_INDEX}"),
        ));
    }
    Ok(index as usize)
}

/// `input` split at unquoted whitespace outside parentheses, so an array
/// literal stays one word; `None` when quotes or parentheses do not balance.
fn top_level_words(input: &str) -> Option<Vec<&str>> {
    let mut words = Vec::new();
    let mut start = None;
    let mut depth = 0usize;
    let mut scan = ShellScan::new(input);
    for (index, current, kind) in scan.by_ref() {
        if kind == ShellChar::Unquoted && depth == 0 && current.is_whitespace() {
            if let Some(begin) = start.take() {
                words.push(&input[begin..index]);
            }
            continue;
        }
        start.get_or_insert(index);
        depth = paren_depth(depth, current, kind)?;
    }
    if let Some(begin) = start {
        words.push(&input[begin..]);
    }
    (scan.closed() && depth == 0).then_some(words)
}

/// The inside of an array literal `( ... )` that spans all of `rhs`. `None`
/// when the literal closes before the end, as in `local a=() b=()`, whose
/// rest is a second assignment, not more elements.
fn array_literal_inner(rhs: &str) -> Option<&str> {
    let inner = rhs.trim().strip_prefix('(')?.strip_suffix(')')?;
    let mut depth = 0usize;
    let mut scan = ShellScan::new(inner);
    for (_, current, kind) in scan.by_ref() {
        depth = paren_depth(depth, current, kind)?;
    }
    (scan.closed() && depth == 0).then_some(inner)
}

fn array_assignment_value(
    rhs: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<Vec<String>, RepositoryError> {
    let Some(inner) = array_literal_inner(rhs) else {
        return Err(metadata_error(
            path,
            line,
            "invalid indexed array assignment",
        ));
    };
    let words = expanded_command_words(inner, vars, arrays, path, line)?;
    if words
        .iter()
        .any(|(word, quoted)| !quoted && word.starts_with('[') && word.contains("]="))
    {
        return Err(metadata_error(
            path,
            line,
            "keyed array literals are unsupported",
        ));
    }
    Ok(words.into_iter().map(|(word, _)| word).collect())
}

fn associative_array_assignment_value(
    rhs: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<BTreeMap<String, String>, RepositoryError> {
    let Some(inner) = array_literal_inner(rhs) else {
        return Err(metadata_error(
            path,
            line,
            "invalid associative array assignment",
        ));
    };
    let mut result = BTreeMap::new();
    for raw in shell_words(inner, path, line)? {
        let word = raw.replace(QUOTED_WORD, "");
        let Some(entry) = word.strip_prefix('[') else {
            return Err(metadata_error(
                path,
                line,
                "associative array entries require '[key]=value'",
            ));
        };
        let Some((key, value)) = entry.split_once("]=") else {
            return Err(metadata_error(
                path,
                line,
                "invalid associative array entry",
            ));
        };
        let key = expand_parameters(key, vars, arrays, 0, path, line)?;
        let value = expand_parameters(value, vars, arrays, 0, path, line)?;
        validate_associative_key(&key, path, line)?;
        if result.len() >= MAX_ARRAY_ELEMENTS && !result.contains_key(&key) {
            return Err(metadata_error(
                path,
                line,
                format!("associative array exceeds {MAX_ARRAY_ELEMENTS}-element limit"),
            ));
        }
        result.insert(key, value);
    }
    ensure_associative_array_bound(&result, path, line)?;
    Ok(result)
}

fn validate_associative_key(key: &str, path: &Path, line: usize) -> Result<(), RepositoryError> {
    if key.is_empty() {
        return Err(metadata_error(
            path,
            line,
            "associative array key must not be empty",
        ));
    }
    if key.len() > MAX_PATTERN_BYTES {
        return Err(metadata_error(
            path,
            line,
            format!("associative array key exceeds {MAX_PATTERN_BYTES}-byte limit"),
        ));
    }
    Ok(())
}

fn associative_key(
    expression: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<String, RepositoryError> {
    let word = if expression.contains([LITERAL_DOLLAR, QUOTED_DOLLAR, QUOTED_WORD]) {
        expression.to_string()
    } else {
        let words = shell_words(expression, path, line)?;
        if words.len() != 1 {
            return Err(metadata_error(path, line, "invalid associative array key"));
        }
        words.into_iter().next().unwrap()
    };
    let key = expand_parameters(&word.replace(QUOTED_WORD, ""), vars, arrays, 0, path, line)?;
    validate_associative_key(&key, path, line)?;
    Ok(key)
}

fn ensure_associative_array_bound(
    array: &BTreeMap<String, String>,
    path: &Path,
    line: usize,
) -> Result<(), RepositoryError> {
    let bytes = array.iter().try_fold(0usize, |bytes, (key, value)| {
        bytes.checked_add(key.len())?.checked_add(value.len())
    });
    if bytes.is_none_or(|bytes| bytes > MAX_VALUE_BYTES) {
        return Err(metadata_error(
            path,
            line,
            format!("associative array exceeds {MAX_VALUE_BYTES}-byte limit"),
        ));
    }
    Ok(())
}

fn checked_append(
    current: &mut String,
    value: &str,
    path: &Path,
    line: usize,
) -> Result<(), RepositoryError> {
    if current.len().saturating_add(value.len()) > MAX_VALUE_BYTES {
        return Err(metadata_error(
            path,
            line,
            format!("assignment exceeds {MAX_VALUE_BYTES}-byte value limit"),
        ));
    }
    current.push_str(value);
    Ok(())
}

fn array_value_bytes(array: &BTreeMap<usize, String>) -> Option<usize> {
    array
        .values()
        .try_fold(0usize, |bytes, value| bytes.checked_add(value.len()))
}

struct Arithmetic<'a> {
    input: Vec<u8>,
    index: usize,
    vars: &'a mut BTreeMap<String, String>,
    arrays: &'a IndexedArrays,
    operations: usize,
    path: PathBuf,
    line: usize,
}

impl<'a> Arithmetic<'a> {
    fn new(
        input: &str,
        vars: &'a mut BTreeMap<String, String>,
        arrays: &'a IndexedArrays,
        path: &Path,
        line: usize,
    ) -> Result<Self, RepositoryError> {
        if input.len() > MAX_VALUE_BYTES || !input.is_ascii() {
            return Err(metadata_error(path, line, "invalid arithmetic expression"));
        }
        Ok(Self {
            input: input.as_bytes().to_vec(),
            index: 0,
            vars,
            arrays,
            operations: 0,
            path: path.to_path_buf(),
            line,
        })
    }

    fn parse(mut self) -> Result<i128, RepositoryError> {
        let value = self.parse_comma(0, true)?;
        self.skip_whitespace();
        if self.index != self.input.len() {
            let tail = String::from_utf8_lossy(&self.input[self.index..])
                .chars()
                .take(40)
                .collect::<String>();
            return Err(self.error(format!("unsupported arithmetic syntax near '{tail}'")));
        }
        Ok(value)
    }

    fn parse_comma(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        self.check_depth(depth)?;
        let mut value = self.parse_assignment(depth + 1, evaluate)?;
        while self.consume(",") {
            self.bump_operation()?;
            value = self.parse_assignment(depth + 1, evaluate)?;
        }
        Ok(value)
    }

    fn parse_assignment(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        self.check_depth(depth)?;
        let saved = self.index;
        if let Some(name) = self.identifier() {
            let operator = ["<<=", ">>=", "+=", "-=", "*=", "/=", "%=", "&=", "^=", "|="]
                .into_iter()
                .find(|operator| self.consume(operator))
                .map(str::to_string)
                .or_else(|| {
                    if self.starts_with("==") || !self.consume("=") {
                        None
                    } else {
                        Some("=".to_string())
                    }
                });
            if let Some(operator) = operator {
                self.bump_operation()?;
                let right = self.parse_assignment(depth + 1, evaluate)?;
                if !evaluate {
                    return Ok(0);
                }
                let value = match operator.as_str() {
                    "=" => right,
                    "+=" => self.checked_binary(&name, right, i128::checked_add)?,
                    "-=" => self.checked_binary(&name, right, i128::checked_sub)?,
                    "*=" => self.checked_binary(&name, right, i128::checked_mul)?,
                    "/=" => self.checked_division(&name, right, false)?,
                    "%=" => self.checked_division(&name, right, true)?,
                    "<<=" => self.checked_shift(&name, right, true)?,
                    ">>=" => self.checked_shift(&name, right, false)?,
                    "&=" => self.variable(&name)? & right,
                    "^=" => self.variable(&name)? ^ right,
                    "|=" => self.variable(&name)? | right,
                    _ => unreachable!(),
                };
                self.set_variable(&name, value)?;
                return Ok(value);
            }
        }
        self.index = saved;
        self.parse_conditional(depth + 1, evaluate)
    }

    fn parse_conditional(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        self.check_depth(depth)?;
        let condition = self.parse_logical_or(depth + 1, evaluate)?;
        if !self.consume("?") {
            return Ok(condition);
        }
        self.bump_operation()?;
        let when_true = self.parse_comma(depth + 1, evaluate && condition != 0)?;
        if !self.consume(":") {
            return Err(self.error("arithmetic conditional requires ':'"));
        }
        let when_false = self.parse_conditional(depth + 1, evaluate && condition == 0)?;
        Ok(if condition != 0 {
            when_true
        } else {
            when_false
        })
    }

    fn parse_logical_or(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let mut left = self.parse_logical_and(depth + 1, evaluate)?;
        while self.consume("||") {
            self.bump_operation()?;
            let right = self.parse_logical_and(depth + 1, evaluate && left == 0)?;
            if evaluate {
                left = i128::from(left != 0 || right != 0);
            }
        }
        Ok(left)
    }

    fn parse_logical_and(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let mut left = self.parse_bitwise_or(depth + 1, evaluate)?;
        while self.consume("&&") {
            self.bump_operation()?;
            let right = self.parse_bitwise_or(depth + 1, evaluate && left != 0)?;
            if evaluate {
                left = i128::from(left != 0 && right != 0);
            }
        }
        Ok(left)
    }

    fn parse_bitwise_or(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let mut left = self.parse_bitwise_xor(depth + 1, evaluate)?;
        while !self.starts_with("||") && self.consume("|") {
            self.bump_operation()?;
            let right = self.parse_bitwise_xor(depth + 1, evaluate)?;
            if evaluate {
                left |= right;
            }
        }
        Ok(left)
    }

    fn parse_bitwise_xor(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let mut left = self.parse_bitwise_and(depth + 1, evaluate)?;
        while self.consume("^") {
            self.bump_operation()?;
            let right = self.parse_bitwise_and(depth + 1, evaluate)?;
            if evaluate {
                left ^= right;
            }
        }
        Ok(left)
    }

    fn parse_bitwise_and(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let mut left = self.parse_equality(depth + 1, evaluate)?;
        while !self.starts_with("&&") && self.consume("&") {
            self.bump_operation()?;
            let right = self.parse_equality(depth + 1, evaluate)?;
            if evaluate {
                left &= right;
            }
        }
        Ok(left)
    }

    fn parse_equality(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let mut left = self.parse_relational(depth + 1, evaluate)?;
        loop {
            let operator = ["==", "!="]
                .into_iter()
                .find(|operator| self.consume(operator));
            let Some(operator) = operator else {
                break;
            };
            self.bump_operation()?;
            let right = self.parse_relational(depth + 1, evaluate)?;
            if evaluate {
                left = i128::from(if operator == "==" {
                    left == right
                } else {
                    left != right
                });
            }
        }
        Ok(left)
    }

    fn parse_relational(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let mut left = self.parse_shift(depth + 1, evaluate)?;
        loop {
            let operator = ["<=", ">=", "<", ">"]
                .into_iter()
                .find(|operator| self.consume(operator));
            let Some(operator) = operator else {
                break;
            };
            self.bump_operation()?;
            let right = self.parse_shift(depth + 1, evaluate)?;
            if evaluate {
                left = i128::from(match operator {
                    "<" => left < right,
                    "<=" => left <= right,
                    ">" => left > right,
                    ">=" => left >= right,
                    _ => unreachable!(),
                });
            }
        }
        Ok(left)
    }

    fn parse_shift(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let mut left = self.parse_additive(depth + 1, evaluate)?;
        loop {
            let operator = ["<<", ">>"]
                .into_iter()
                .find(|operator| self.consume(operator));
            let Some(operator) = operator else {
                break;
            };
            self.bump_operation()?;
            let right = self.parse_additive(depth + 1, evaluate)?;
            if evaluate {
                left = checked_shift_value(left, right, operator == "<<")
                    .ok_or_else(|| self.error("invalid arithmetic shift"))?;
            }
        }
        Ok(left)
    }

    fn parse_additive(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let mut left = self.parse_multiplicative(depth + 1, evaluate)?;
        loop {
            let operator = if self.consume("+") {
                Some('+')
            } else if self.consume("-") {
                Some('-')
            } else {
                None
            };
            let Some(operator) = operator else {
                break;
            };
            self.bump_operation()?;
            let right = self.parse_multiplicative(depth + 1, evaluate)?;
            if evaluate {
                left = match operator {
                    '+' => left.checked_add(right),
                    '-' => left.checked_sub(right),
                    _ => unreachable!(),
                }
                .ok_or_else(|| self.error("arithmetic overflow"))?;
            }
        }
        Ok(left)
    }

    fn parse_multiplicative(
        &mut self,
        depth: usize,
        evaluate: bool,
    ) -> Result<i128, RepositoryError> {
        let mut left = self.parse_power(depth + 1, evaluate)?;
        loop {
            let operator = if !self.starts_with("**") && self.consume("*") {
                Some('*')
            } else if self.consume("/") {
                Some('/')
            } else if self.consume("%") {
                Some('%')
            } else {
                None
            };
            let Some(operator) = operator else {
                break;
            };
            self.bump_operation()?;
            let right = self.parse_power(depth + 1, evaluate)?;
            if evaluate {
                left = match operator {
                    '*' => left
                        .checked_mul(right)
                        .ok_or_else(|| self.error("arithmetic overflow"))?,
                    '/' => left.checked_div(right).ok_or_else(|| {
                        self.error(if right == 0 {
                            "division by zero"
                        } else {
                            "arithmetic overflow"
                        })
                    })?,
                    '%' => left.checked_rem(right).ok_or_else(|| {
                        self.error(if right == 0 {
                            "division by zero"
                        } else {
                            "arithmetic overflow"
                        })
                    })?,
                    _ => unreachable!(),
                };
            }
        }
        Ok(left)
    }

    fn parse_power(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        let left = self.parse_unary(depth + 1, evaluate)?;
        if !self.consume("**") {
            return Ok(left);
        }
        self.bump_operation()?;
        let right = self.parse_power(depth + 1, evaluate)?;
        if !evaluate {
            return Ok(0);
        }
        let exponent = u32::try_from(right)
            .map_err(|_| self.error("arithmetic exponent must be non-negative"))?;
        left.checked_pow(exponent)
            .ok_or_else(|| self.error("arithmetic overflow"))
    }

    fn parse_unary(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        self.check_depth(depth)?;
        if self.consume("++") || self.consume("--") {
            let decrement = self.input[self.index.saturating_sub(2)] == b'-';
            let name = self
                .identifier()
                .ok_or_else(|| self.error("increment requires a variable"))?;
            self.bump_operation()?;
            if !evaluate {
                return Ok(0);
            }
            let current = self.variable(&name)?;
            let value = if decrement {
                current.checked_sub(1)
            } else {
                current.checked_add(1)
            }
            .ok_or_else(|| self.error("arithmetic overflow"))?;
            self.set_variable(&name, value)?;
            return Ok(value);
        }
        if self.consume("+") {
            self.bump_operation()?;
            return self.parse_unary(depth + 1, evaluate);
        }
        if self.consume("-") {
            self.bump_operation()?;
            let value = self.parse_unary(depth + 1, evaluate)?;
            return if evaluate {
                value
                    .checked_neg()
                    .ok_or_else(|| self.error("arithmetic overflow"))
            } else {
                Ok(0)
            };
        }
        if self.consume("!") {
            self.bump_operation()?;
            let value = self.parse_unary(depth + 1, evaluate)?;
            return Ok(if evaluate { i128::from(value == 0) } else { 0 });
        }
        if self.consume("~") {
            self.bump_operation()?;
            let value = self.parse_unary(depth + 1, evaluate)?;
            return Ok(if evaluate { !value } else { 0 });
        }
        self.parse_primary(depth + 1, evaluate)
    }

    fn parse_primary(&mut self, depth: usize, evaluate: bool) -> Result<i128, RepositoryError> {
        self.check_depth(depth)?;
        if self.consume("(") {
            let value = self.parse_comma(depth + 1, evaluate)?;
            if !self.consume(")") {
                return Err(self.error("unterminated arithmetic parentheses"));
            }
            return Ok(value);
        }
        self.skip_whitespace();
        if self.input.get(self.index).is_some_and(u8::is_ascii_digit) {
            return self.number();
        }
        let Some(name) = self.identifier() else {
            return Err(self.error("expected an integer or variable"));
        };
        let value = if evaluate { self.variable(&name)? } else { 0 };
        if self.consume("++") || self.consume("--") {
            let decrement = self.input[self.index.saturating_sub(2)] == b'-';
            self.bump_operation()?;
            if evaluate {
                let next = if decrement {
                    value.checked_sub(1)
                } else {
                    value.checked_add(1)
                }
                .ok_or_else(|| self.error("arithmetic overflow"))?;
                self.set_variable(&name, next)?;
            }
        }
        Ok(value)
    }

    fn number(&mut self) -> Result<i128, RepositoryError> {
        self.skip_whitespace();
        let start = self.index;
        while self.input.get(self.index).is_some_and(u8::is_ascii_digit) {
            self.index += 1;
        }
        let decimal = std::str::from_utf8(&self.input[start..self.index]).unwrap();
        if self.input.get(self.index) != Some(&b'#') {
            return decimal
                .parse::<i128>()
                .map_err(|_| self.error("integer literal overflow"));
        }
        let base = decimal
            .parse::<u32>()
            .ok()
            .filter(|base| (2..=36).contains(base))
            .ok_or_else(|| self.error("invalid arithmetic base"))?;
        self.index += 1;
        let digit_start = self.index;
        let mut value = 0i128;
        while let Some(current) = self.input.get(self.index).copied() {
            let Some(digit) = (current as char).to_digit(base) else {
                break;
            };
            value = value
                .checked_mul(i128::from(base))
                .and_then(|value| value.checked_add(i128::from(digit)))
                .ok_or_else(|| self.error("integer literal overflow"))?;
            self.index += 1;
        }
        if self.index == digit_start {
            return Err(self.error("invalid arithmetic digit"));
        }
        Ok(value)
    }

    fn checked_binary(
        &self,
        name: &str,
        right: i128,
        operation: fn(i128, i128) -> Option<i128>,
    ) -> Result<i128, RepositoryError> {
        operation(self.variable(name)?, right).ok_or_else(|| self.error("arithmetic overflow"))
    }

    fn checked_division(
        &self,
        name: &str,
        right: i128,
        remainder: bool,
    ) -> Result<i128, RepositoryError> {
        let left = self.variable(name)?;
        let value = if remainder {
            left.checked_rem(right)
        } else {
            left.checked_div(right)
        };
        value.ok_or_else(|| {
            self.error(if right == 0 {
                "division by zero"
            } else {
                "arithmetic overflow"
            })
        })
    }

    fn checked_shift(&self, name: &str, right: i128, left: bool) -> Result<i128, RepositoryError> {
        checked_shift_value(self.variable(name)?, right, left)
            .ok_or_else(|| self.error("invalid arithmetic shift"))
    }

    fn variable(&self, name: &str) -> Result<i128, RepositoryError> {
        let value = self
            .arrays
            .get(name)
            .and_then(|array| array.get(&0))
            .or_else(|| self.vars.get(name))
            .map(String::as_str)
            .unwrap_or("0");
        if value.is_empty() {
            Ok(0)
        } else {
            value
                .parse::<i128>()
                .map_err(|_| self.error(format!("non-integer arithmetic variable '{name}'")))
        }
    }

    fn set_variable(&mut self, name: &str, value: i128) -> Result<(), RepositoryError> {
        if self.arrays.contains_key(name) {
            return Err(self.error("arithmetic assignment to an array is unsupported"));
        }
        self.vars.insert(name.to_string(), value.to_string());
        Ok(())
    }

    fn identifier(&mut self) -> Option<String> {
        self.skip_whitespace();
        let start = self.index;
        let first = *self.input.get(self.index)?;
        if !first.is_ascii_alphabetic() && first != b'_' {
            return None;
        }
        self.index += 1;
        while self
            .input
            .get(self.index)
            .is_some_and(|current| current.is_ascii_alphanumeric() || *current == b'_')
        {
            self.index += 1;
        }
        Some(String::from_utf8(self.input[start..self.index].to_vec()).unwrap())
    }

    fn starts_with(&mut self, token: &str) -> bool {
        self.skip_whitespace();
        self.input[self.index..].starts_with(token.as_bytes())
    }

    fn consume(&mut self, token: &str) -> bool {
        if !self.starts_with(token) {
            return false;
        }
        self.index += token.len();
        true
    }

    fn skip_whitespace(&mut self) {
        while self
            .input
            .get(self.index)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.index += 1;
        }
    }

    fn bump_operation(&mut self) -> Result<(), RepositoryError> {
        self.operations += 1;
        if self.operations > MAX_ARITHMETIC_OPERATIONS {
            Err(self.error(format!(
                "arithmetic exceeds {MAX_ARITHMETIC_OPERATIONS}-operation limit"
            )))
        } else {
            Ok(())
        }
    }

    fn check_depth(&self, depth: usize) -> Result<(), RepositoryError> {
        if depth > MAX_ARITHMETIC_DEPTH {
            Err(self.error(format!("arithmetic exceeds depth {MAX_ARITHMETIC_DEPTH}")))
        } else {
            Ok(())
        }
    }

    fn error(&self, message: impl Into<String>) -> RepositoryError {
        metadata_error(&self.path, self.line, message)
    }
}

fn checked_shift_value(value: i128, amount: i128, left: bool) -> Option<i128> {
    let amount = u32::try_from(amount).ok().filter(|amount| *amount < 128)?;
    if left {
        if amount == 127 {
            (value == 0).then_some(0)
        } else {
            value.checked_mul(1i128 << amount)
        }
    } else {
        value.checked_shr(amount)
    }
}

fn arithmetic_value(
    input: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &IndexedArrays,
    path: &Path,
    line: usize,
) -> Result<i128, RepositoryError> {
    Arithmetic::new(input, vars, arrays, path, line)?.parse()
}

fn expanded_arithmetic_value(
    input: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<i128, RepositoryError> {
    let input = expand_parameters(input, vars, arrays, 0, path, line)?;
    arithmetic_value(&input, vars, arrays, path, line)
}

fn assignment_value(
    rhs: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<Option<String>, RepositoryError> {
    if rhs.is_empty() {
        return Ok(Some(String::new()));
    }
    if rhs.trim_start().starts_with('(') {
        return Err(metadata_error(
            path,
            line,
            "array assignments are unsupported",
        ));
    }
    if has_unquoted_tilde_expansion(rhs) {
        return Err(metadata_error(path, line, "tilde expansion is unsupported"));
    }
    if let Some(expression) = arithmetic_expansion_body(rhs) {
        return expanded_arithmetic_value(expression, vars, arrays, path, line)
            .map(|value| Some(value.to_string()));
    }
    if single_parameter_expansion(rhs) {
        return expand_parameters(rhs, vars, arrays, 0, path, line).map(Some);
    }
    let words = shell_words(rhs, path, line)?;
    if words.len() == 1 {
        let word = words.into_iter().next().unwrap().replace(QUOTED_WORD, "");
        expand_parameters(&word, vars, arrays, 0, path, line).map(Some)
    } else {
        Err(metadata_error(
            path,
            line,
            "command-scoped assignments are unsupported",
        ))
    }
}

fn single_parameter_expansion(input: &str) -> bool {
    let chars = input.chars().collect::<Vec<_>>();
    chars.first() == Some(&'$')
        && chars.get(1) == Some(&'{')
        && matching_parameter_end(&chars, 2) == chars.len().checked_sub(1)
}

fn has_unquoted_tilde_expansion(input: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    let mut previous = None;
    for current in input.chars() {
        if escaped {
            escaped = false;
            previous = Some(current);
            continue;
        }
        if current == '\\' && quote != Some('\'') {
            escaped = true;
            previous = Some(current);
            continue;
        }
        if matches!(current, '\'' | '"') {
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
            }
        } else if current == '~' && quote.is_none() && previous.is_none_or(|c| c == ':') {
            return true;
        }
        previous = Some(current);
    }
    false
}

fn function_name(statement: &str) -> Option<&str> {
    let (name, rest) = statement.split_once("()")?;
    let name = name.trim();
    if name.is_empty() || !valid_function_name(name) || !rest.trim_start().starts_with('{') {
        return None;
    }
    Some(name)
}

fn function_declaration_name(statement: &str) -> Option<&str> {
    let name = statement.trim().strip_suffix("()")?.trim();
    valid_function_name(name).then_some(name)
}

fn valid_function_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '.' | '-'))
}

fn valid_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn brace_delta(statement: &str) -> i32 {
    let chars = statement.chars().collect::<Vec<_>>();
    let mut quote = None;
    let mut escaped = false;
    let mut parameter_depth = 0usize;
    let mut delta = 0;
    for (index, current) in chars.iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if current == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if current == '{'
            && index.checked_sub(1).and_then(|i| chars.get(i)).copied() == Some('$')
            && quote != Some('\'')
        {
            parameter_depth = parameter_depth.saturating_add(1);
            continue;
        }
        if parameter_depth > 0 {
            if current == '}' {
                parameter_depth -= 1;
            }
            continue;
        }
        if matches!(current, '\'' | '"') {
            if quote == Some(current) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(current);
            }
            continue;
        }
        if quote.is_some() || !matches!(current, '{' | '}') {
            continue;
        }
        let previous = index.checked_sub(1).and_then(|i| chars.get(i)).copied();
        let next = chars.get(index + 1).copied();
        let standalone = previous.is_none_or(|c| c.is_whitespace() || matches!(c, ';' | '('))
            && next.is_none_or(|c| c.is_whitespace() || matches!(c, ';' | ')'));
        if standalone {
            delta += if current == '{' { 1 } else { -1 };
        }
    }
    delta
}

fn take_positional(vars: &mut BTreeMap<String, String>) -> BTreeMap<String, String> {
    let keys = vars
        .keys()
        .filter(|key| key.starts_with(INTERNAL_PARAMETER_PREFIX))
        .cloned()
        .collect::<Vec<_>>();
    keys.into_iter()
        .filter_map(|key| vars.remove(&key).map(|value| (key, value)))
        .collect()
}

fn set_positional(vars: &mut BTreeMap<String, String>, arguments: &[String]) {
    for (index, value) in arguments.iter().enumerate() {
        vars.insert(
            format!("{INTERNAL_PARAMETER_PREFIX}{}", index + 1),
            value.clone(),
        );
    }
}

fn positional_values(vars: &BTreeMap<String, String>) -> Vec<String> {
    (1..=MAX_SHELL_WORDS)
        .map_while(|index| {
            vars.get(&format!("{INTERNAL_PARAMETER_PREFIX}{index}"))
                .cloned()
        })
        .collect()
}

fn special_parameter_value(
    parameter: &str,
    vars: &BTreeMap<String, String>,
) -> Result<Option<String>, &'static str> {
    match parameter {
        "#" => Ok(Some(positional_values(vars).len().to_string())),
        "@" | "*" => Ok(Some(positional_values(vars).join(" "))),
        "?" => Ok(Some(
            vars.get(INTERNAL_STATUS)
                .cloned()
                .unwrap_or_else(|| "0".to_string()),
        )),
        "0" => Ok(Some(vars.get(INTERNAL_ZERO).cloned().unwrap_or_default())),
        "-" => Ok(Some(String::new())),
        "!" | "$" => Err("unsupported nondeterministic special shell parameter"),
        digits if digits.chars().all(|current| current.is_ascii_digit()) => {
            let index = digits.parse::<usize>().ok();
            Ok(index.and_then(|index| {
                vars.get(&format!("{INTERNAL_PARAMETER_PREFIX}{index}"))
                    .cloned()
            }))
        }
        _ => Err("unsupported special shell parameter"),
    }
}

fn expand_parameters(
    input: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    depth: usize,
    path: &Path,
    line: usize,
) -> Result<String, RepositoryError> {
    if depth > MAX_EXPANSION_DEPTH {
        return Err(metadata_error(
            path,
            line,
            format!("parameter expansion exceeds depth {MAX_EXPANSION_DEPTH}"),
        ));
    }
    let chars = input.chars().collect::<Vec<_>>();
    let mut output = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == LITERAL_DOLLAR {
            output.push('$');
            index += 1;
            ensure_expansion_bound(&output, path, line)?;
            continue;
        }
        if !matches!(chars[index], '$' | QUOTED_DOLLAR) {
            output.push(chars[index]);
            index += 1;
            ensure_expansion_bound(&output, path, line)?;
            continue;
        }
        if chars.get(index + 1) == Some(&'(') {
            if chars.get(index + 2) != Some(&'(') {
                return Err(metadata_error(
                    path,
                    line,
                    "command substitution is unsupported",
                ));
            }
            let Some(end) = matching_arithmetic_end(&chars, index + 3) else {
                return Err(metadata_error(
                    path,
                    line,
                    "unterminated arithmetic expansion",
                ));
            };
            let expression = chars[index + 3..end].iter().collect::<String>();
            let expression = expand_parameters(&expression, vars, arrays, depth + 1, path, line)?;
            output.push_str(&arithmetic_value(&expression, vars, arrays, path, line)?.to_string());
            index = end + 2;
            ensure_expansion_bound(&output, path, line)?;
            continue;
        }
        if chars.get(index + 1) == Some(&'{') {
            let Some(end) = matching_parameter_end(&chars, index + 2) else {
                return Err(metadata_error(
                    path,
                    line,
                    "unterminated parameter expansion",
                ));
            };
            let expression = chars[index + 2..end].iter().collect::<String>();
            if let Some((parameter, rest)) = special_parameter_expression(&expression) {
                if matches!(parameter, "@" | "*")
                    && let Some(specification) = array_slice_specification(rest)
                {
                    let values = array_slice_values(
                        positional_slice_input(vars),
                        specification,
                        vars,
                        arrays,
                        path,
                        line,
                    )?;
                    output.push_str(&values.join(" "));
                    index = end + 1;
                    ensure_expansion_bound(&output, path, line)?;
                    continue;
                }
                let current = special_parameter_value(parameter, vars)
                    .map_err(|message| metadata_error(path, line, message))?;
                output.push_str(&expand_parameter_value(
                    ParameterTarget::Scalar(String::new()),
                    rest,
                    current,
                    vars,
                    arrays,
                    depth + 1,
                    path,
                    line,
                )?);
                index = end + 1;
                ensure_expansion_bound(&output, path, line)?;
                continue;
            }
            if array_at_parameter(&expression) && (!output.is_empty() || end + 1 != chars.len()) {
                return Err(metadata_error(
                    path,
                    line,
                    "embedded array expansion is unsupported",
                ));
            }
            output.push_str(&expand_parameter(
                &expression,
                vars,
                arrays,
                depth + 1,
                path,
                line,
            )?);
            index = end + 1;
            ensure_expansion_bound(&output, path, line)?;
            continue;
        } else if chars
            .get(index + 1)
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
        {
            let start = index + 1;
            let mut end = start;
            while chars
                .get(end)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
            {
                end += 1;
            }
            let key = chars[start..end].iter().collect::<String>();
            output.push_str(
                arrays
                    .get(&key)
                    .and_then(|array| array.get(&0))
                    .or_else(|| vars.get(&key))
                    .map(String::as_str)
                    .unwrap_or(""),
            );
            index = end;
            ensure_expansion_bound(&output, path, line)?;
            continue;
        } else if let Some(parameter) = chars
            .get(index + 1)
            .filter(|c| c.is_ascii_digit() || matches!(c, '?' | '#' | '!' | '-' | '*' | '@' | '$'))
        {
            output.push_str(
                special_parameter_value(&parameter.to_string(), vars)
                    .map_err(|message| metadata_error(path, line, message))?
                    .as_deref()
                    .unwrap_or(""),
            );
            index += 2;
            ensure_expansion_bound(&output, path, line)?;
            continue;
        }
        output.push('$');
        index += 1;
        ensure_expansion_bound(&output, path, line)?;
    }
    Ok(output)
}

fn special_parameter_expression(expression: &str) -> Option<(&str, &str)> {
    let first = expression.as_bytes().first().copied()?;
    if first.is_ascii_digit() {
        let end = expression
            .find(|current: char| !current.is_ascii_digit())
            .unwrap_or(expression.len());
        return Some((&expression[..end], &expression[end..]));
    }
    let parameter = &expression[..1];
    if !matches!(parameter, "?" | "@" | "*" | "-" | "!" | "$" | "#") {
        return None;
    }
    let rest = &expression[1..];
    if matches!(parameter, "#" | "!")
        && !rest.is_empty()
        && ![":-", ":+", ":?", "-", "+", "?"]
            .iter()
            .any(|op| rest.starts_with(op))
    {
        return None;
    }
    Some((parameter, rest))
}

fn ensure_expansion_bound(value: &str, path: &Path, line: usize) -> Result<(), RepositoryError> {
    if value.len() > MAX_VALUE_BYTES {
        Err(metadata_error(
            path,
            line,
            format!("parameter expansion exceeds {MAX_VALUE_BYTES}-byte limit"),
        ))
    } else {
        Ok(())
    }
}

fn matching_parameter_end(chars: &[char], start: usize) -> Option<usize> {
    let mut nested = 0usize;
    let mut index = start;
    while index < chars.len() {
        if matches!(chars[index], '$' | QUOTED_DOLLAR) && chars.get(index + 1) == Some(&'{') {
            nested += 1;
            index += 2;
            continue;
        }
        if chars[index] == '}' {
            if nested == 0 {
                return Some(index);
            }
            nested -= 1;
        }
        index += 1;
    }
    None
}

fn matching_arithmetic_end(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = start;
    while index < chars.len() {
        match chars[index] {
            '(' => depth = depth.checked_add(1)?,
            ')' if depth > 0 => depth -= 1,
            ')' if chars.get(index + 1) == Some(&')') => return Some(index),
            _ => {}
        }
        index += 1;
    }
    None
}

enum ParameterTarget {
    Scalar(String),
    IndexedElement(String, usize),
    AssociativeElement(String, String),
    All(String),
}

fn parse_parameter_target<'a>(
    expression: &'a str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    path: &Path,
    line: usize,
) -> Result<(ParameterTarget, &'a str), RepositoryError> {
    let key_end = expression
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(expression.len());
    let key = &expression[..key_end];
    if !valid_variable_name(key) {
        return Err(metadata_error(
            path,
            line,
            format!("unsupported parameter expansion '${{{expression}}}'"),
        ));
    }
    let rest = &expression[key_end..];
    let Some(index_expression) = rest.strip_prefix('[') else {
        return Ok((ParameterTarget::Scalar(key.to_string()), rest));
    };
    let Some(close) = index_expression.find(']') else {
        return Err(metadata_error(path, line, "unterminated array subscript"));
    };
    let selector = &index_expression[..close];
    let rest = &index_expression[close + 1..];
    if matches!(selector, "@" | "*") {
        Ok((ParameterTarget::All(key.to_string()), rest))
    } else if arrays.associative.contains_key(key) {
        let selector = associative_key(selector, vars, arrays, path, line)?;
        Ok((
            ParameterTarget::AssociativeElement(key.to_string(), selector),
            rest,
        ))
    } else {
        let maximum = arrays
            .get(key)
            .and_then(|array| array.keys().next_back().copied());
        Ok((
            ParameterTarget::IndexedElement(
                key.to_string(),
                array_index(selector, maximum, vars, arrays, path, line)?,
            ),
            rest,
        ))
    }
}

fn parameter_value(
    target: &ParameterTarget,
    vars: &BTreeMap<String, String>,
    arrays: &ShellArrays,
) -> Option<String> {
    match target {
        ParameterTarget::Scalar(name) => arrays
            .get(name)
            .and_then(|array| array.get(&0).cloned())
            .or_else(|| {
                arrays
                    .associative
                    .get(name)
                    .and_then(|array| array.get("0").cloned())
            })
            .or_else(|| vars.get(name).cloned()),
        ParameterTarget::IndexedElement(name, index) => arrays
            .get(name)
            .and_then(|array| array.get(index).cloned())
            .or_else(|| (*index == 0).then(|| vars.get(name).cloned()).flatten()),
        ParameterTarget::AssociativeElement(name, key) => arrays
            .associative
            .get(name)
            .and_then(|array| array.get(key).cloned()),
        ParameterTarget::All(name) => {
            array_values(name, vars, arrays).map(|values| values.join(" "))
        }
    }
}

fn parameter_name(target: &ParameterTarget) -> &str {
    match target {
        ParameterTarget::Scalar(name)
        | ParameterTarget::IndexedElement(name, _)
        | ParameterTarget::AssociativeElement(name, _)
        | ParameterTarget::All(name) => name,
    }
}

fn expand_parameter(
    expression: &str,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    depth: usize,
    path: &Path,
    line: usize,
) -> Result<String, RepositoryError> {
    if let Some(target_expression) = expression.strip_prefix('#') {
        let (target, rest) = parse_parameter_target(target_expression, vars, arrays, path, line)?;
        if !rest.is_empty() {
            return Err(metadata_error(
                path,
                line,
                format!("unsupported parameter expansion '${{{expression}}}'"),
            ));
        }
        return Ok(match &target {
            ParameterTarget::All(name) => arrays
                .get(name)
                .map(BTreeMap::len)
                .or_else(|| arrays.associative.get(name).map(BTreeMap::len))
                .unwrap_or_else(|| usize::from(vars.contains_key(name))),
            _ => parameter_value(&target, vars, arrays).map_or(0, |value| value.chars().count()),
        }
        .to_string());
    }

    let (target, rest) = if let Some(indirect) = expression.strip_prefix('!') {
        if let Some(name) = indirect
            .strip_suffix("[@]")
            .or_else(|| indirect.strip_suffix("[*]"))
            && valid_variable_name(name)
        {
            refuse_associative_listing(name, arrays, path, line)?;
            let indices = if let Some(array) = arrays.get(name) {
                array.keys().map(usize::to_string).collect::<Vec<_>>()
            } else if let Some(array) = arrays.associative.get(name) {
                array.keys().cloned().collect::<Vec<_>>()
            } else if vars.contains_key(name) {
                vec!["0".to_string()]
            } else {
                Vec::new()
            };
            return bounded_expansion(indices.join(" "), path, line);
        }
        if let Some(prefix) = indirect
            .strip_suffix('*')
            .or_else(|| indirect.strip_suffix('@'))
            && valid_variable_name(prefix)
        {
            let names = vars
                .keys()
                .chain(arrays.keys())
                .chain(arrays.associative.keys())
                .filter(|name| valid_variable_name(name))
                .filter(|name| name.starts_with(prefix))
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(" ");
            return bounded_expansion(names, path, line);
        }
        let pointer_end = indirect
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(indirect.len());
        let pointer = &indirect[..pointer_end];
        if !valid_variable_name(pointer) {
            return Err(metadata_error(
                path,
                line,
                format!("unsupported parameter expansion '${{{expression}}}'"),
            ));
        }
        let rest = &indirect[pointer_end..];
        let Some(target_expression) = vars.get(pointer).cloned() else {
            let target = ParameterTarget::Scalar(String::new());
            return expand_parameter_value(target, rest, None, vars, arrays, depth, path, line);
        };
        let (target, target_rest) =
            parse_parameter_target(&target_expression, vars, arrays, path, line)?;
        if !target_rest.is_empty() {
            return Err(metadata_error(
                path,
                line,
                "invalid indirect parameter name",
            ));
        }
        (target, rest)
    } else {
        parse_parameter_target(expression, vars, arrays, path, line)?
    };
    if let ParameterTarget::All(name) = &target {
        refuse_associative_listing(name, arrays, path, line)?;
    }
    if let ParameterTarget::All(name) = &target
        && !rest.is_empty()
    {
        let mut values = array_values(name, vars, arrays).unwrap_or_default();
        if let Some(specification) = array_slice_specification(rest) {
            values = array_slice_values(values, specification, vars, arrays, path, line)?;
            return bounded_expansion(values.join(" "), path, line);
        }
        for value in &mut values {
            *value = expand_parameter_value(
                ParameterTarget::Scalar(String::new()),
                rest,
                Some(value.clone()),
                vars,
                arrays,
                depth,
                path,
                line,
            )?;
        }
        return bounded_expansion(values.join(" "), path, line);
    }
    let current = parameter_value(&target, vars, arrays);
    expand_parameter_value(target, rest, current, vars, arrays, depth, path, line)
}

fn expand_parameter_value(
    target: ParameterTarget,
    rest: &str,
    current: Option<String>,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    depth: usize,
    path: &Path,
    line: usize,
) -> Result<String, RepositoryError> {
    let key = parameter_name(&target);
    if rest.is_empty() {
        return Ok(current.unwrap_or_default());
    }
    if let Some(attribute) = rest.strip_prefix('@') {
        if attribute.len() != 1 {
            return Err(metadata_error(
                path,
                line,
                "unsupported parameter attribute transform",
            ));
        }
        let value = current.as_deref().unwrap_or("");
        return match attribute {
            "a" => Ok(if arrays.associative.contains_key(key) {
                "A".to_string()
            } else if arrays.contains_key(key) {
                "a".to_string()
            } else {
                String::new()
            }),
            "Q" => shell_quote(value, path, line),
            "U" => parameter_case(value, true, true, "?", path, line),
            "u" => parameter_case(value, true, false, "?", path, line),
            "L" => parameter_case(value, false, true, "?", path, line),
            _ => Err(metadata_error(
                path,
                line,
                format!("unsupported parameter attribute transform '@{attribute}'"),
            )),
        };
    }
    for (operator, uppercase, all) in [
        ("^^", true, true),
        (",,", false, true),
        ("^", true, false),
        (",", false, false),
    ] {
        if let Some(pattern) = rest.strip_prefix(operator) {
            let pattern = if pattern.is_empty() {
                "?".to_string()
            } else {
                expand_parameters(pattern, vars, arrays, depth, path, line)?
            };
            return parameter_case(
                current.as_deref().unwrap_or(""),
                uppercase,
                all,
                &pattern,
                path,
                line,
            );
        }
    }
    for operator in [":-", ":+", ":=", ":?", "-", "+", "=", "?"] {
        let Some(word) = rest.strip_prefix(operator) else {
            continue;
        };
        let set = current.is_some();
        let nonempty = current.as_ref().is_some_and(|value| !value.is_empty());
        let colon = operator.starts_with(':');
        let present = if colon { nonempty } else { set };
        return match operator.trim_start_matches(':') {
            "-" => {
                if present {
                    Ok(current.unwrap_or_default())
                } else {
                    expand_parameters(word, vars, arrays, depth, path, line)
                }
            }
            "+" => {
                if present {
                    expand_parameters(word, vars, arrays, depth, path, line)
                } else {
                    Ok(String::new())
                }
            }
            "=" => {
                if present {
                    Ok(current.unwrap_or_default())
                } else {
                    let value = expand_parameters(word, vars, arrays, depth, path, line)?;
                    let ParameterTarget::Scalar(key) = &target else {
                        return Err(metadata_error(
                            path,
                            line,
                            "default assignment to an array element is unsupported",
                        ));
                    };
                    if key.is_empty()
                        || arrays.contains_key(key)
                        || arrays.associative.contains_key(key)
                    {
                        return Err(metadata_error(
                            path,
                            line,
                            "default assignment through an unset or array indirection is unsupported",
                        ));
                    }
                    vars.insert(key.clone(), value.clone());
                    Ok(value)
                }
            }
            "?" => {
                if present {
                    Ok(current.unwrap_or_default())
                } else {
                    let message = expand_parameters(word, vars, arrays, depth, path, line)?;
                    Err(metadata_error(
                        path,
                        line,
                        if message.is_empty() {
                            format!("{key}: parameter is unset")
                        } else {
                            message
                        },
                    ))
                }
            }
            _ => unreachable!(),
        };
    }
    for (operator, prefix, longest) in [
        ("##", true, true),
        ("#", true, false),
        ("%%", false, true),
        ("%", false, false),
    ] {
        if let Some(pattern) = rest.strip_prefix(operator) {
            let pattern = expand_parameters(pattern, vars, arrays, depth, path, line)?;
            return parameter_trim(
                current.as_deref().unwrap_or(""),
                &pattern,
                prefix,
                longest,
                path,
                line,
            );
        }
    }
    if let Some(specification) = rest.strip_prefix("//") {
        return parameter_replace(
            current.as_deref().unwrap_or(""),
            specification,
            true,
            vars,
            arrays,
            depth,
            path,
            line,
        );
    }
    if let Some(specification) = rest.strip_prefix('/') {
        return parameter_replace(
            current.as_deref().unwrap_or(""),
            specification,
            false,
            vars,
            arrays,
            depth,
            path,
            line,
        );
    }
    if let Some(specification) = rest.strip_prefix(':') {
        return parameter_slice(current.as_deref().unwrap_or(""), specification, path, line);
    }
    Err(metadata_error(
        path,
        line,
        format!("unsupported parameter expansion '${{{key}{rest}}}'"),
    ))
}

fn shell_quote(value: &str, path: &Path, line: usize) -> Result<String, RepositoryError> {
    if value.is_empty() {
        return Ok("''".to_string());
    }
    if value.chars().all(|current| {
        current.is_ascii_alphanumeric()
            || matches!(current, '_' | '+' | ',' | '.' | '/' | ':' | '@' | '%')
    }) {
        return Ok(value.to_string());
    }
    bounded_expansion(format!("'{}'", value.replace('\'', "'\\''")), path, line)
}

fn parameter_case(
    value: &str,
    uppercase: bool,
    all: bool,
    pattern: &str,
    path: &Path,
    line: usize,
) -> Result<String, RepositoryError> {
    let mut output = String::with_capacity(value.len());
    for (index, current) in value.chars().enumerate() {
        let matches = (all || index == 0)
            && shell_pattern_matches(&current.to_string(), pattern, path, line)?;
        if matches {
            if uppercase {
                output.extend(current.to_uppercase());
            } else {
                output.extend(current.to_lowercase());
            }
        } else {
            output.push(current);
        }
        ensure_expansion_bound(&output, path, line)?;
    }
    Ok(output)
}

fn parameter_trim(
    value: &str,
    pattern: &str,
    prefix: bool,
    longest: bool,
    path: &Path,
    line: usize,
) -> Result<String, RepositoryError> {
    if pattern.is_empty() {
        return Ok(value.to_string());
    }
    if let Some(literal) = literal_shell_pattern(pattern) {
        return Ok(if prefix {
            value.strip_prefix(&literal).unwrap_or(value)
        } else {
            value.strip_suffix(&literal).unwrap_or(value)
        }
        .to_string());
    }
    let boundaries = char_boundaries(value);
    if boundaries.len() > MAX_GLOB_CANDIDATES {
        return Err(metadata_error(
            path,
            line,
            format!("parameter glob exceeds {MAX_GLOB_CANDIDATES}-candidate limit"),
        ));
    }
    if prefix {
        let positions: Box<dyn Iterator<Item = usize>> = if longest {
            Box::new(boundaries.iter().copied().rev())
        } else {
            Box::new(boundaries.iter().copied())
        };
        for end in positions {
            if shell_pattern_matches(&value[..end], pattern, path, line)? {
                return Ok(value[end..].to_string());
            }
        }
    } else {
        let positions: Box<dyn Iterator<Item = usize>> = if longest {
            Box::new(boundaries.iter().copied())
        } else {
            Box::new(boundaries.iter().copied().rev())
        };
        for start in positions {
            if shell_pattern_matches(&value[start..], pattern, path, line)? {
                return Ok(value[..start].to_string());
            }
        }
    }
    Ok(value.to_string())
}

fn parameter_replace(
    value: &str,
    specification: &str,
    replace_all: bool,
    vars: &mut BTreeMap<String, String>,
    arrays: &ShellArrays,
    depth: usize,
    path: &Path,
    line: usize,
) -> Result<String, RepositoryError> {
    let (pattern, replacement) = split_parameter_replacement(specification);
    let mut pattern = expand_parameters(pattern, vars, arrays, depth, path, line)?;
    let replacement = expand_parameters(replacement, vars, arrays, depth, path, line)?;
    if pattern.is_empty() {
        return Err(metadata_error(path, line, "empty replacement pattern"));
    }
    if replacement.contains('&') {
        return Err(metadata_error(
            path,
            line,
            "'&' replacement expansion is unsupported",
        ));
    }
    if pattern == "#" {
        return bounded_expansion(format!("{replacement}{value}"), path, line);
    }
    if pattern == "%" {
        return bounded_expansion(format!("{value}{replacement}"), path, line);
    }
    let anchor = if let Some(pattern) = pattern.strip_prefix('#') {
        pattern.to_string()
    } else if let Some(pattern) = pattern.strip_prefix('%') {
        let pattern = pattern.to_string();
        if pattern.is_empty() {
            return Err(metadata_error(path, line, "empty replacement pattern"));
        }
        return replace_parameter_pattern(
            value,
            &pattern,
            &replacement,
            replace_all,
            Some(false),
            path,
            line,
        );
    } else {
        return replace_parameter_pattern(
            value,
            &pattern,
            &replacement,
            replace_all,
            None,
            path,
            line,
        );
    };
    pattern = anchor;
    if pattern.is_empty() {
        return Err(metadata_error(path, line, "empty replacement pattern"));
    }
    replace_parameter_pattern(
        value,
        &pattern,
        &replacement,
        replace_all,
        Some(true),
        path,
        line,
    )
}

fn split_parameter_replacement(specification: &str) -> (&str, &str) {
    let mut escaped = false;
    for (index, current) in specification.char_indices() {
        if escaped {
            escaped = false;
        } else if current == '\\' {
            escaped = true;
        } else if current == '/' {
            return (&specification[..index], &specification[index + 1..]);
        }
    }
    (specification, "")
}

fn replace_parameter_pattern(
    value: &str,
    pattern: &str,
    replacement: &str,
    replace_all: bool,
    anchor: Option<bool>,
    path: &Path,
    line: usize,
) -> Result<String, RepositoryError> {
    if let Some(literal) = literal_shell_pattern(pattern) {
        let replaced = match anchor {
            Some(true) => value
                .strip_prefix(&literal)
                .map_or_else(|| value.to_string(), |rest| format!("{replacement}{rest}")),
            Some(false) => value
                .strip_suffix(&literal)
                .map_or_else(|| value.to_string(), |rest| format!("{rest}{replacement}")),
            None if replace_all => {
                if literal.is_empty() {
                    return Err(metadata_error(path, line, "empty replacement pattern"));
                }
                let matches = value.match_indices(&literal).count();
                let removed = matches
                    .checked_mul(literal.len())
                    .ok_or_else(|| metadata_error(path, line, "replacement size overflow"))?;
                let added = matches
                    .checked_mul(replacement.len())
                    .ok_or_else(|| metadata_error(path, line, "replacement size overflow"))?;
                let size = value
                    .len()
                    .checked_sub(removed)
                    .and_then(|size| size.checked_add(added))
                    .ok_or_else(|| metadata_error(path, line, "replacement size overflow"))?;
                if size > MAX_VALUE_BYTES {
                    return Err(metadata_error(
                        path,
                        line,
                        format!("parameter expansion exceeds {MAX_VALUE_BYTES}-byte limit"),
                    ));
                }
                value.replace(&literal, replacement)
            }
            None => value.replacen(&literal, replacement, 1),
        };
        return bounded_expansion(replaced, path, line);
    }
    if replace_all {
        return Err(metadata_error(
            path,
            line,
            "global replacement with a glob pattern is unsupported",
        ));
    }
    let Some((start, end)) = find_parameter_match(value, pattern, anchor, path, line)? else {
        return Ok(value.to_string());
    };
    bounded_expansion(
        format!("{}{replacement}{}", &value[..start], &value[end..]),
        path,
        line,
    )
}

fn find_parameter_match(
    value: &str,
    pattern: &str,
    anchor: Option<bool>,
    path: &Path,
    line: usize,
) -> Result<Option<(usize, usize)>, RepositoryError> {
    let boundaries = char_boundaries(value);
    let candidates = match anchor {
        Some(true) | Some(false) => boundaries.len(),
        None => boundaries.len().saturating_mul(boundaries.len()),
    };
    if candidates > MAX_GLOB_CANDIDATES {
        return Err(metadata_error(
            path,
            line,
            format!("parameter glob exceeds {MAX_GLOB_CANDIDATES}-candidate limit"),
        ));
    }
    match anchor {
        Some(true) => {
            for end in boundaries.iter().copied().rev() {
                if shell_pattern_matches(&value[..end], pattern, path, line)? {
                    return Ok(Some((0, end)));
                }
            }
        }
        Some(false) => {
            for start in boundaries.iter().copied() {
                if shell_pattern_matches(&value[start..], pattern, path, line)? {
                    return Ok(Some((start, value.len())));
                }
            }
        }
        None => {
            for start in boundaries.iter().copied() {
                for end in boundaries
                    .iter()
                    .copied()
                    .rev()
                    .take_while(|end| *end >= start)
                {
                    if shell_pattern_matches(&value[start..end], pattern, path, line)? {
                        return Ok(Some((start, end)));
                    }
                }
            }
        }
    }
    Ok(None)
}

fn literal_shell_pattern(pattern: &str) -> Option<String> {
    let mut literal = String::with_capacity(pattern.len());
    let mut escaped = false;
    for current in pattern.chars() {
        if escaped {
            literal.push(current);
            escaped = false;
        } else if current == '\\' {
            escaped = true;
        } else if matches!(current, '*' | '?' | '[') {
            return None;
        } else {
            literal.push(current);
        }
    }
    if escaped {
        literal.push('\\');
    }
    Some(literal)
}

fn parameter_slice(
    value: &str,
    specification: &str,
    path: &Path,
    line: usize,
) -> Result<String, RepositoryError> {
    let mut parts = specification.split(':');
    let offset = parts.next().unwrap_or("").trim();
    let length = parts.next().map(str::trim);
    if offset.is_empty() || parts.next().is_some() {
        return Err(metadata_error(path, line, "invalid substring expansion"));
    }
    let offset = offset
        .parse::<isize>()
        .map_err(|_| metadata_error(path, line, "substring offset must be an integer literal"))?;
    let length = length
        .map(|length| {
            length.parse::<usize>().map_err(|_| {
                metadata_error(
                    path,
                    line,
                    "substring length must be a non-negative integer",
                )
            })
        })
        .transpose()?;
    let chars = value.chars().collect::<Vec<_>>();
    let start = if offset < 0 {
        chars.len().saturating_sub(offset.unsigned_abs())
    } else {
        usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(chars.len())
    };
    let end = length.map_or(chars.len(), |length| {
        start.saturating_add(length).min(chars.len())
    });
    Ok(chars[start..end].iter().collect())
}

fn char_boundaries(value: &str) -> Vec<usize> {
    value
        .char_indices()
        .map(|(index, _)| index)
        .chain([value.len()])
        .collect()
}

fn bounded_expansion(value: String, path: &Path, line: usize) -> Result<String, RepositoryError> {
    if value.len() > MAX_VALUE_BYTES {
        Err(metadata_error(
            path,
            line,
            format!("parameter expansion exceeds {MAX_VALUE_BYTES}-byte limit"),
        ))
    } else {
        Ok(value)
    }
}

#[cfg(test)]
mod shell_scan_tests {
    use super::*;

    // One scanner for the three helpers: a trailing lone backslash leaves
    // an array literal open (bash reads `\)` as a literal paren), as it
    // already did for top_level_words.
    #[test]
    fn shell_text_helpers_share_quoting_rules() {
        assert_eq!(
            top_level_words("a 'b c' (d e)"),
            Some(vec!["a", "'b c'", "(d e)"])
        );
        assert_eq!(top_level_words("a \\"), None);
        assert_eq!(array_literal_inner("( a \"b)\" c )"), Some(" a \"b)\" c "));
        assert_eq!(array_literal_inner("(a \\)"), None);
        assert!(partly_quoted_glob("[[ ${PV} == \"9999\"* ]]"));
        assert!(!partly_quoted_glob("[[ ${PV} == 9999* ]]"));
        assert!(!partly_quoted_glob("[[ ${PV} == \"9999*\" ]]"));
    }
}
