//! Root-scoped GLEP 42 news discovery and unread-state management.
//!
//! Repository inputs are read from `metadata/news`, while mutable state uses
//! Portage's `var/lib/gentoo/news/news-<repo>.{unread,skip}` files. Mutating
//! methods require an explicit host-root decision from their caller.
//!
//! Reference:
//! - `research/portage/lib/portage/news.py`
//! - `research/portage/lib/portage/tests/news/test_NewsItem.py`

use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::atom::{Atom, AtomParseOptions};
use crate::executor::locks::AdvisoryLock;
use crate::matching::{Candidate, match_from_list};

pub const NEWS_STATE_PATH: &str = "var/lib/gentoo/news";
pub const MAX_NEWS_ITEM_BYTES: u64 = 1024 * 1024;

const MAX_NEWS_HEADER_BYTES: usize = 64 * 1024;
const MAX_NEWS_HEADER_LINES: usize = 256;
const MAX_NEWS_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_NEWS_STATE_BYTES: u64 = 1024 * 1024;
const MAX_NEWS_STATE_ENTRIES: usize = 100_000;
const NEWS_ATOM_OPTIONS: AtomParseOptions = AtomParseOptions {
    allow_wildcard: false,
    allow_repo: false,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewsParseError {
    line: Option<usize>,
    message: String,
}

impl NewsParseError {
    fn new(line: Option<usize>, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }

    pub fn line(&self) -> Option<usize> {
        self.line
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for NewsParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "line {line}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl Error for NewsParseError {}

#[derive(Debug)]
pub enum NewsError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    UnsafePath {
        path: PathBuf,
        reason: String,
    },
    InvalidIdentity {
        value: String,
        reason: String,
    },
    InvalidState {
        path: PathBuf,
        reason: String,
    },
    Parse {
        path: PathBuf,
        source: NewsParseError,
    },
    HostRootMutationDenied,
}

impl fmt::Display for NewsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::UnsafePath { path, reason } => {
                write!(f, "unsafe news path '{}': {reason}", path.display())
            }
            Self::InvalidIdentity { value, reason } => {
                write!(f, "invalid news identity {value:?}: {reason}")
            }
            Self::InvalidState { path, reason } => {
                write!(f, "invalid news state '{}': {reason}", path.display())
            }
            Self::Parse { path, source } => write!(f, "{}: {source}", path.display()),
            Self::HostRootMutationDenied => {
                f.write_str("refusing to modify news state under ROOT=/")
            }
        }
    }
}

impl Error for NewsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            Self::UnsafePath { .. }
            | Self::InvalidIdentity { .. }
            | Self::InvalidState { .. }
            | Self::HostRootMutationDenied => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewsItem {
    pub title: String,
    pub author: String,
    pub content_type: String,
    pub posted: String,
    pub revision: u32,
    pub format: String,
    pub body: String,
    pub display_if_installed: Vec<String>,
    pub display_if_keyword: Vec<String>,
    pub display_if_profile: Vec<String>,
    valid: bool,
}

#[derive(Debug, Clone, Default)]
pub struct NewsEnvironment {
    /// Installed CPVs. Fully qualified `=cat/pkg-ver:slot::repo` values are
    /// accepted when the caller has slot or repository metadata available.
    pub installed: Vec<String>,
    /// Portage compares this with `ARCH`, not `ACCEPT_KEYWORDS`.
    pub keyword: String,
    /// The active profile path, normally relative to the main repo's
    /// `profiles` directory.
    pub profile: Option<String>,
}

impl NewsItem {
    /// Compatibility parser for existing in-memory callers. Filesystem
    /// discovery uses [`Self::parse_strict`], which requires a header/body
    /// separator and rejects malformed header lines.
    pub fn parse(text: &str) -> Self {
        parse_item(text.as_bytes(), ParseMode::Compatible).unwrap_or_default()
    }

    pub fn parse_strict(text: &str) -> Result<Self, NewsParseError> {
        Self::parse_bytes(text.as_bytes())
    }

    pub fn parse_bytes(bytes: &[u8]) -> Result<Self, NewsParseError> {
        parse_item(bytes, ParseMode::Strict)
    }

    /// Loads one bounded regular file without following a leaf symlink.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, NewsError> {
        let path = path.as_ref();
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let scope = canonical_directory(parent)?;
        let bytes = read_regular_bounded(path, &scope, MAX_NEWS_ITEM_BYTES)?;
        Self::parse_bytes(&bytes).map_err(|source| NewsError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// Restrictions of one type are ORed, while distinct types are ANDed.
    pub fn is_relevant(&self, env: &NewsEnvironment) -> bool {
        self.is_relevant_with(env, &OnceCell::new())
    }

    /// [`Self::is_relevant`], with `installed` holding (or receiving) the
    /// installed packages' match candidates, which every item reads alike.
    fn is_relevant_with(
        &self,
        env: &NewsEnvironment,
        installed: &OnceCell<Vec<Candidate>>,
    ) -> bool {
        self.valid
            && (self.display_if_installed.is_empty() || self.installed_matches(env, installed))
            && (self.display_if_keyword.is_empty()
                || self.display_if_keyword.contains(&env.keyword))
            && (self.display_if_profile.is_empty()
                || self.display_if_profile.iter().any(|restriction| {
                    profile_matches(&self.format, restriction, env.profile.as_deref())
                }))
    }

    fn installed_matches(
        &self,
        env: &NewsEnvironment,
        installed: &OnceCell<Vec<Candidate>>,
    ) -> bool {
        self.display_if_installed.iter().any(|atom| {
            let Ok(atom) = Atom::parse_with_options(atom, NEWS_ATOM_OPTIONS) else {
                return false;
            };
            let candidates = installed.get_or_init(|| {
                env.installed
                    .iter()
                    .map(|cpv| {
                        Candidate::from_atom_str(cpv)
                            .or_else(|_| Candidate::from_atom_str(&format!("={cpv}")))
                            .unwrap_or_else(|_| Candidate::new(cpv))
                    })
                    .collect()
            });
            !match_from_list(&atom, candidates).is_empty()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NewsItemId {
    pub repository: String,
    pub name: String,
}

impl NewsItemId {
    pub fn new(repository: impl Into<String>, name: impl Into<String>) -> Result<Self, NewsError> {
        let repository = repository.into();
        let name = name.into();
        validate_component(&repository, "repository")?;
        validate_component(&name, "item")?;
        Ok(Self { repository, name })
    }
}

impl fmt::Display for NewsItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.repository, self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewsIssue {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredNewsItem {
    pub id: NewsItemId,
    pub path: PathBuf,
    pub item: NewsItem,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewsDiscovery {
    pub items: Vec<DiscoveredNewsItem>,
    pub issues: Vec<NewsIssue>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewsUpdate {
    pub unread: Vec<NewsItemId>,
    pub issues: Vec<NewsIssue>,
}

impl NewsUpdate {
    pub fn unread_count(&self) -> usize {
        self.unread.len()
    }
}

#[derive(Debug, Clone)]
pub struct NewsManager {
    root: PathBuf,
    repository: String,
    repository_root: PathBuf,
    language: String,
}

impl NewsManager {
    pub fn new(
        root: impl AsRef<Path>,
        repository: impl Into<String>,
        repository_root: impl AsRef<Path>,
    ) -> Result<Self, NewsError> {
        let repository = repository.into();
        validate_component(&repository, "repository")?;
        Ok(Self {
            root: canonical_directory(root.as_ref())?,
            repository,
            repository_root: canonical_directory(repository_root.as_ref())?,
            language: "en".to_string(),
        })
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Result<Self, NewsError> {
        let language = language.into();
        validate_component(&language, "language")?;
        self.language = language;
        Ok(self)
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }

    pub fn state_directory(&self) -> PathBuf {
        self.root.join(NEWS_STATE_PATH)
    }

    pub fn unread_path(&self) -> PathBuf {
        self.state_directory()
            .join(format!("news-{}.unread", self.repository))
    }

    pub fn skip_path(&self) -> PathBuf {
        self.state_directory()
            .join(format!("news-{}.skip", self.repository))
    }

    pub fn discover(&self) -> Result<NewsDiscovery, NewsError> {
        let discovery = self.discover_internal()?;
        Ok(NewsDiscovery {
            items: discovery.items,
            issues: discovery.issues,
        })
    }

    /// Discovers new relevant items and atomically refreshes Portage's unread
    /// and skip files. `allow_host_root` must come from the caller's normal
    /// mutation gate; temp and prefix roots do not require it.
    pub fn update(
        &self,
        env: &NewsEnvironment,
        allow_host_root: bool,
    ) -> Result<NewsUpdate, NewsError> {
        // updateItems (news.py:119-133) returns without scanning when
        // ensure_dirs cannot create the unread directory or it is not
        // writable; getUnreadItems then only counts the unread file
        // (:221-236). diverge never writes news state under ROOT=/ without
        // the opt-in, which takes the same early return.
        if self.guard_mutation(allow_host_root).is_err() {
            return self.unread_without_update();
        }
        let state_dir = match self.checked_state_directory(true) {
            Ok(state_dir) => state_dir.unwrap(),
            Err(NewsError::Io { source, .. })
                if source.kind() == io::ErrorKind::PermissionDenied =>
            {
                return self.unread_without_update();
            }
            Err(error) => return Err(error),
        };
        if !crate::util::writable_by_this_process(&state_dir) {
            return self.unread_without_update();
        }
        let _lock = self.lock_state(&state_dir)?;
        let discovery = self.discover_internal()?;
        let unread_path = self.unread_path();
        let skip_path = self.skip_path();
        let mut unread = read_state(&unread_path, &state_dir)?;
        let mut skip = read_state(&skip_path, &state_dir)?;

        unread.entries.retain(|name| discovery.live.contains(name));
        skip.entries.retain(|name| discovery.live.contains(name));
        let installed = OnceCell::new();
        for discovered in &discovery.items {
            if skip.entries.contains(&discovered.id.name) {
                continue;
            }
            if discovered.item.is_relevant_with(env, &installed) {
                unread.entries.insert(discovered.id.name.clone());
                skip.entries.insert(discovered.id.name.clone());
            }
        }

        write_state(&unread_path, &unread)?;
        write_state(&skip_path, &skip)?;
        Ok(NewsUpdate {
            unread: unread
                .entries
                .into_iter()
                .map(|name| NewsItemId {
                    repository: self.repository.clone(),
                    name,
                })
                .collect(),
            issues: discovery.issues,
        })
    }

    /// getUnreadItems after updateItems returned early: the unread file as
    /// it is, with a PermissionDenied read counting as empty
    /// (news.py:232-236).
    fn unread_without_update(&self) -> Result<NewsUpdate, NewsError> {
        let unread = match self.unread_items() {
            Err(NewsError::Io { source, .. })
                if source.kind() == io::ErrorKind::PermissionDenied =>
            {
                Vec::new()
            }
            other => other?,
        };
        Ok(NewsUpdate {
            unread,
            issues: Vec::new(),
        })
    }

    pub fn unread_items(&self) -> Result<Vec<NewsItemId>, NewsError> {
        let Some(state_dir) = self.checked_state_directory(false)? else {
            return Ok(Vec::new());
        };
        Ok(read_state(&self.unread_path(), &state_dir)?
            .entries
            .into_iter()
            .map(|name| NewsItemId {
                repository: self.repository.clone(),
                name,
            })
            .collect())
    }

    pub fn unread_count(&self) -> Result<usize, NewsError> {
        self.unread_items().map(|items| items.len())
    }

    /// Removes matching identities from the unread file. The skip file is
    /// retained, so a subsequent scan does not re-add items already read.
    pub fn mark_read(
        &self,
        items: &[NewsItemId],
        allow_host_root: bool,
    ) -> Result<usize, NewsError> {
        let mut names = BTreeSet::new();
        for item in items {
            if item.repository != self.repository {
                return Err(NewsError::InvalidIdentity {
                    value: item.to_string(),
                    reason: format!("expected repository {}", self.repository),
                });
            }
            validate_component(&item.name, "item")?;
            names.insert(item.name.clone());
        }
        if names.is_empty() {
            return Ok(0);
        }

        self.guard_mutation(allow_host_root)?;
        let state_dir = self.checked_state_directory(true)?.unwrap();
        let _lock = self.lock_state(&state_dir)?;
        let path = self.unread_path();
        let mut unread = read_state(&path, &state_dir)?;
        let skip_path = self.skip_path();
        let mut skip = read_state(&skip_path, &state_dir)?;
        let before = unread.entries.len();
        skip.entries
            .extend(unread.entries.intersection(&names).cloned());
        unread.entries.retain(|name| !names.contains(name));
        let removed = before - unread.entries.len();
        write_state(&skip_path, &skip)?;
        write_state(&path, &unread)?;
        Ok(removed)
    }

    pub fn mark_all_read(&self, allow_host_root: bool) -> Result<usize, NewsError> {
        let unread = self.unread_items()?;
        self.mark_read(&unread, allow_host_root)
    }

    fn guard_mutation(&self, allow_host_root: bool) -> Result<(), NewsError> {
        if self.root == Path::new("/") && !allow_host_root {
            Err(NewsError::HostRootMutationDenied)
        } else {
            Ok(())
        }
    }

    /// `NewsManager`: `lockfile(news-<repo>.unread, wantnewlockfile=1)`, the
    /// lock file `.news-<repo>.unread.portage_lockfile` beside it, removed on
    /// release.
    fn lock_state(&self, state_dir: &Path) -> Result<AdvisoryLock, NewsError> {
        let name = format!(".news-{}.unread.portage_lockfile", self.repository);
        let relative = Path::new(NEWS_STATE_PATH).join(&name);
        AdvisoryLock::acquire_removable(&self.root, &relative).map_err(|error| NewsError::Io {
            path: state_dir.join(&name),
            source: io::Error::new(error.kind(), error.to_string()),
        })
    }

    fn discover_internal(&self) -> Result<InternalDiscovery, NewsError> {
        let Some(news_dir) = checked_news_directory(&self.repository_root)? else {
            return Ok(InternalDiscovery::default());
        };
        let mut entries = fs::read_dir(&news_dir)
            .map_err(|source| io_error(&news_dir, source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| io_error(&news_dir, source))?;
        entries.sort_by_key(fs::DirEntry::file_name);

        let mut discovery = InternalDiscovery::default();
        for entry in entries {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                discovery.issue(path, "item name is not UTF-8");
                continue;
            };
            if let Err(error) = validate_component(&name, "item") {
                discovery.issue(path, error.to_string());
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(error) => {
                    discovery.issue(path, error.to_string());
                    continue;
                }
            };
            if file_type.is_symlink() {
                discovery.issue(path, "item directory is a symlink");
                continue;
            }
            if !file_type.is_dir() {
                continue;
            }
            let item_dir = match fs::canonicalize(&path) {
                Ok(item_dir) if item_dir.starts_with(&news_dir) => item_dir,
                Ok(_) => {
                    discovery.issue(path, "item directory escapes metadata/news");
                    continue;
                }
                Err(error) => {
                    discovery.issue(path, error.to_string());
                    continue;
                }
            };
            let item_path = item_dir.join(format!("{name}.{}.txt", self.language));
            let metadata = match fs::symlink_metadata(&item_path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    discovery.issue(item_path, error.to_string());
                    continue;
                }
            };
            if metadata.file_type().is_symlink() {
                discovery.issue(item_path, "news item is a symlink");
                continue;
            }
            if !metadata.is_file() {
                discovery.issue(item_path, "news item is not a regular file");
                continue;
            }
            discovery.live.insert(name.clone());

            let bytes = match read_regular_bounded(&item_path, &news_dir, MAX_NEWS_ITEM_BYTES) {
                Ok(bytes) => bytes,
                Err(error) => {
                    discovery.issue(item_path, error.to_string());
                    continue;
                }
            };
            let item = match NewsItem::parse_bytes(&bytes) {
                Ok(item) => item,
                Err(error) => {
                    discovery.issue(item_path, error.to_string());
                    continue;
                }
            };
            discovery.items.push(DiscoveredNewsItem {
                id: NewsItemId {
                    repository: self.repository.clone(),
                    name,
                },
                path: item_path,
                item,
            });
        }
        Ok(discovery)
    }

    fn checked_state_directory(&self, create: bool) -> Result<Option<PathBuf>, NewsError> {
        let mut current = self.root.clone();
        for component in ["var", "lib", "gentoo", "news"] {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(NewsError::UnsafePath {
                        path: current,
                        reason: "state directory component is a symlink".to_string(),
                    });
                }
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(NewsError::UnsafePath {
                        path: current,
                        reason: "state path component is not a directory".to_string(),
                    });
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
                    fs::create_dir(&current).map_err(|source| io_error(&current, source))?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(source) => return Err(io_error(&current, source)),
            }
            let canonical =
                fs::canonicalize(&current).map_err(|source| io_error(&current, source))?;
            if !canonical.starts_with(&self.root) {
                return Err(NewsError::UnsafePath {
                    path: current,
                    reason: "state directory escapes the supplied root".to_string(),
                });
            }
        }
        Ok(Some(current))
    }
}

#[derive(Default)]
struct InternalDiscovery {
    items: Vec<DiscoveredNewsItem>,
    issues: Vec<NewsIssue>,
    live: BTreeSet<String>,
}

impl InternalDiscovery {
    fn issue(&mut self, path: PathBuf, message: impl Into<String>) {
        self.issues.push(NewsIssue {
            path,
            message: message.into(),
        });
    }
}

struct StateFile {
    entries: BTreeSet<String>,
    original: Option<Vec<u8>>,
}

fn read_state(path: &Path, state_dir: &Path) -> Result<StateFile, NewsError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(StateFile {
                entries: BTreeSet::new(),
                original: None,
            });
        }
        Err(source) => return Err(io_error(path, source)),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(NewsError::UnsafePath {
                path: path.to_path_buf(),
                reason: "state file is a symlink".to_string(),
            });
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(NewsError::UnsafePath {
                path: path.to_path_buf(),
                reason: "state path is not a regular file".to_string(),
            });
        }
        Ok(_) => {}
    }

    let bytes = read_regular_bounded(path, state_dir, MAX_NEWS_STATE_BYTES)?;
    let text = std::str::from_utf8(&bytes).map_err(|error| NewsError::InvalidState {
        path: path.to_path_buf(),
        reason: error.to_string(),
    })?;
    let mut entries = BTreeSet::new();
    for (index, raw) in text.lines().enumerate() {
        let name = raw.trim();
        if name.is_empty() || name.starts_with('#') {
            continue;
        }
        validate_component(name, "item").map_err(|error| NewsError::InvalidState {
            path: path.to_path_buf(),
            reason: format!("line {}: {error}", index + 1),
        })?;
        entries.insert(name.to_string());
        if entries.len() > MAX_NEWS_STATE_ENTRIES {
            return Err(NewsError::InvalidState {
                path: path.to_path_buf(),
                reason: format!("more than {MAX_NEWS_STATE_ENTRIES} entries"),
            });
        }
    }
    Ok(StateFile {
        entries,
        original: Some(bytes),
    })
}

fn write_state(path: &Path, state: &StateFile) -> Result<(), NewsError> {
    let mut rendered = state.entries.iter().cloned().collect::<Vec<_>>().join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    if rendered.len() as u64 > MAX_NEWS_STATE_BYTES {
        return Err(NewsError::InvalidState {
            path: path.to_path_buf(),
            reason: format!("state exceeds {MAX_NEWS_STATE_BYTES} bytes"),
        });
    }
    if state.original.as_deref() == Some(rendered.as_bytes())
        || state.original.is_none() && rendered.is_empty()
    {
        return Ok(());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(NewsError::UnsafePath {
                path: path.to_path_buf(),
                reason: "refusing to replace a non-regular state path".to_string(),
            });
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => return Err(io_error(path, source)),
    }
    crate::util::atomic_write_with(path, false, |file| file.write_all(rendered.as_bytes()))
        .map_err(|source| io_error(path, source))
}

fn checked_news_directory(repository_root: &Path) -> Result<Option<PathBuf>, NewsError> {
    let mut current = repository_root.to_path_buf();
    for component in ["metadata", "news"] {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(NewsError::UnsafePath {
                    path: current,
                    reason: "repository news path contains a symlink".to_string(),
                });
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(NewsError::UnsafePath {
                    path: current,
                    reason: "repository news path is not a directory".to_string(),
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(io_error(&current, source)),
        }
        let canonical = fs::canonicalize(&current).map_err(|source| io_error(&current, source))?;
        if !canonical.starts_with(repository_root) {
            return Err(NewsError::UnsafePath {
                path: current,
                reason: "repository news path escapes its root".to_string(),
            });
        }
    }
    Ok(Some(current))
}

fn read_regular_bounded(path: &Path, scope: &Path, limit: u64) -> Result<Vec<u8>, NewsError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(NewsError::UnsafePath {
            path: path.to_path_buf(),
            reason: "expected a regular file".to_string(),
        });
    }
    if metadata.len() > limit {
        return Err(NewsError::InvalidState {
            path: path.to_path_buf(),
            reason: format!("file exceeds {limit} bytes"),
        });
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(0x2_0000); // O_NOFOLLOW
    }
    let mut file = options
        .open(path)
        .map_err(|source| io_error(path, source))?;
    if !file
        .metadata()
        .map_err(|source| io_error(path, source))?
        .is_file()
    {
        return Err(NewsError::UnsafePath {
            path: path.to_path_buf(),
            reason: "opened path is not a regular file".to_string(),
        });
    }
    let canonical = fs::canonicalize(path).map_err(|source| io_error(path, source))?;
    if !canonical.starts_with(scope) {
        return Err(NewsError::UnsafePath {
            path: path.to_path_buf(),
            reason: "file escapes its scoped directory".to_string(),
        });
    }

    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| io_error(path, source))?;
    if bytes.len() as u64 > limit {
        return Err(NewsError::InvalidState {
            path: path.to_path_buf(),
            reason: format!("file exceeds {limit} bytes"),
        });
    }
    Ok(bytes)
}

fn canonical_directory(path: &Path) -> Result<PathBuf, NewsError> {
    let canonical = fs::canonicalize(path).map_err(|source| io_error(path, source))?;
    if !canonical.is_dir() {
        return Err(NewsError::UnsafePath {
            path: path.to_path_buf(),
            reason: "expected a directory".to_string(),
        });
    }
    Ok(canonical)
}

fn validate_component(value: &str, kind: &str) -> Result<(), NewsError> {
    if value.is_empty()
        || value.trim() != value
        || value.chars().any(char::is_control)
        || !matches!(
            Path::new(value).components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        )
    {
        return Err(NewsError::InvalidIdentity {
            value: value.to_string(),
            reason: format!("{kind} must be one non-empty path component"),
        });
    }
    Ok(())
}

fn io_error(path: &Path, source: io::Error) -> NewsError {
    NewsError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParseMode {
    Compatible,
    Strict,
}

fn parse_item(bytes: &[u8], mode: ParseMode) -> Result<NewsItem, NewsParseError> {
    if bytes.len() as u64 > MAX_NEWS_ITEM_BYTES {
        return Err(NewsParseError::new(
            None,
            format!("news item exceeds {MAX_NEWS_ITEM_BYTES} bytes"),
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|error| NewsParseError::new(None, format!("invalid UTF-8: {error}")))?;
    if text.contains('\0') {
        return Err(NewsParseError::new(None, "news item contains a NUL byte"));
    }
    let (header, body) = split_header_body(text, mode)?;
    if header.len() > MAX_NEWS_HEADER_BYTES {
        return Err(NewsParseError::new(
            None,
            format!("header exceeds {MAX_NEWS_HEADER_BYTES} bytes"),
        ));
    }

    let mut item = NewsItem {
        revision: 1,
        body: body.to_string(),
        ..NewsItem::default()
    };
    let mut seen = BTreeSet::new();
    let mut installed = Vec::new();
    let mut profiles = Vec::new();
    let mut keywords = Vec::new();

    for (index, raw) in header.split_terminator('\n').enumerate() {
        let line_number = index + 1;
        if line_number > MAX_NEWS_HEADER_LINES {
            return Err(NewsParseError::new(
                Some(line_number),
                format!("more than {MAX_NEWS_HEADER_LINES} header lines"),
            ));
        }
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.contains('\r') {
            return Err(NewsParseError::new(
                Some(line_number),
                "bare carriage return in header",
            ));
        }
        if line.len() > MAX_NEWS_HEADER_LINE_BYTES {
            return Err(NewsParseError::new(
                Some(line_number),
                format!("header line exceeds {MAX_NEWS_HEADER_LINE_BYTES} bytes"),
            ));
        }
        let Some((raw_key, value)) = line.split_once(':') else {
            if mode == ParseMode::Strict {
                return Err(NewsParseError::new(Some(line_number), "malformed header"));
            }
            continue;
        };
        let key = raw_key.trim();
        if mode == ParseMode::Strict
            && (key != raw_key
                || key.is_empty()
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
        {
            return Err(NewsParseError::new(
                Some(line_number),
                "invalid header name",
            ));
        }
        let value = value.trim();
        if mode == ParseMode::Strict
            && matches!(
                key,
                "Title" | "Author" | "Content-Type" | "Posted" | "Revision" | "News-Item-Format"
            )
            && !seen.insert(key)
        {
            return Err(NewsParseError::new(
                Some(line_number),
                format!("duplicate {key} header"),
            ));
        }
        match key {
            "Title" => item.title = value.to_string(),
            "Author" => item.author = value.to_string(),
            "Content-Type" => item.content_type = value.to_string(),
            "Posted" => item.posted = value.to_string(),
            "Revision" => {
                item.revision = value.parse().map_err(|_| {
                    NewsParseError::new(Some(line_number), "invalid Revision header")
                })?;
            }
            "News-Item-Format" => item.format = value.to_string(),
            "Display-If-Installed" => installed.push((line_number, value.to_string())),
            "Display-If-Keyword" => keywords.push((line_number, value.to_string())),
            "Display-If-Profile" => profiles.push((line_number, value.to_string())),
            _ => {}
        }
    }

    if !matches!(format_major(&item.format), Some(1 | 2)) {
        return Err(NewsParseError::new(
            None,
            "News-Item-Format must match 1.* or 2.*",
        ));
    }
    for (line, value) in installed {
        validate_installed_restriction(&value, &item.format).map_err(|message| {
            NewsParseError::new(
                Some(line),
                format!("invalid Display-If-Installed: {message}"),
            )
        })?;
        item.display_if_installed.push(value);
    }
    for (line, value) in profiles {
        if !valid_profile_restriction(&value, &item.format) {
            return Err(NewsParseError::new(
                Some(line),
                "invalid Display-If-Profile",
            ));
        }
        item.display_if_profile.push(value);
    }
    item.display_if_keyword = keywords.into_iter().map(|(_, value)| value).collect();
    item.valid = true;
    Ok(item)
}

fn split_header_body(text: &str, mode: ParseMode) -> Result<(&str, &str), NewsParseError> {
    let mut offset = 0;
    for segment in text.split_inclusive('\n') {
        let raw = segment.strip_suffix('\n').unwrap_or(segment);
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() {
            return Ok((&text[..offset], &text[offset + segment.len()..]));
        }
        offset += segment.len();
    }
    if mode == ParseMode::Compatible {
        Ok((text, ""))
    } else {
        Err(NewsParseError::new(
            None,
            "missing blank line between headers and body",
        ))
    }
}

fn format_major(format: &str) -> Option<u8> {
    if format.starts_with("1.") {
        Some(1)
    } else if format.starts_with("2.") {
        Some(2)
    } else {
        None
    }
}

fn validate_installed_restriction(value: &str, format: &str) -> Result<(), String> {
    let atom =
        Atom::parse_with_options(value, NEWS_ATOM_OPTIONS).map_err(|error| error.to_string())?;
    if atom.blocker.is_some() {
        return Err("blockers are not valid news atoms".to_string());
    }
    if format_major(format) == Some(1) && (atom.slot.is_some() || atom.use_deps.is_some()) {
        return Err("format 1.0 uses EAPI 0 atom syntax".to_string());
    }
    Ok(())
}

fn valid_profile_restriction(value: &str, format: &str) -> bool {
    if format_major(format) == Some(2) || !value.contains('*') {
        return true;
    }
    value
        .strip_suffix("/*")
        .is_some_and(|prefix| !prefix.is_empty() && !prefix.contains('*'))
}

fn profile_matches(format: &str, restriction: &str, profile: Option<&str>) -> bool {
    let Some(profile) = profile else {
        return false;
    };
    if format_major(format) == Some(2) && restriction.ends_with("/*") {
        let prefix = &restriction[..restriction.len() - 1];
        profile.starts_with(prefix)
    } else {
        profile == restriction
    }
}

/// Converts an active profile symlink/path to Portage's main-repository
/// relative form when it resolves below `<repo>/profiles`.
pub fn normalize_profile_path(
    main_repository_root: impl AsRef<Path>,
    active_profile: impl AsRef<Path>,
) -> Result<String, NewsError> {
    let repository = canonical_directory(main_repository_root.as_ref())?;
    let profiles = canonical_directory(&repository.join("profiles"))?;
    let active = fs::canonicalize(active_profile.as_ref())
        .map_err(|source| io_error(active_profile.as_ref(), source))?;
    let normalized = active.strip_prefix(&profiles).unwrap_or(&active);
    normalized
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| NewsError::InvalidIdentity {
            value: normalized.to_string_lossy().into_owned(),
            reason: "profile path is not UTF-8".to_string(),
        })
}

pub type NewsCounts = Vec<(String, usize)>;

/// Plain-text form of `portage.news.display_news_notifications`. Color is
/// intentionally left to the CLI renderer.
pub fn render_news_notifications(counts: &[(String, usize)]) -> String {
    let mut output = String::new();
    for (repository, count) in counts {
        if *count == 0 {
            continue;
        }
        if output.is_empty() {
            output.push('\n');
        }
        output.push_str(&format!(
            " * IMPORTANT: {count} news items need reading for repository '{repository}'.\n"
        ));
    }
    if !output.is_empty() {
        output.push_str(" * Use eselect news read to view new items.\n\n");
    }
    output
}

pub fn render_check_news(counts: &[(String, usize)], quiet: bool) -> String {
    let notifications = render_news_notifications(counts);
    if notifications.is_empty() && !quiet {
        " * No news items were found.\n".to_string()
    } else {
        notifications
    }
}

/// Compatibility helper retained for existing callers that model a simple
/// one-name-per-line read file.
#[derive(Debug, Clone, Default)]
pub struct ReadTracker {
    read: BTreeSet<String>,
}

impl ReadTracker {
    pub fn parse(content: &str) -> Self {
        Self {
            read: content
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect(),
        }
    }

    pub fn is_read(&self, name: &str) -> bool {
        self.read.contains(name)
    }

    pub fn mark_read(&mut self, name: impl Into<String>) -> bool {
        self.read.insert(name.into())
    }

    pub fn unread<'a>(&self, names: &'a [String]) -> Vec<&'a String> {
        names
            .iter()
            .filter(|name| !self.read.contains(*name))
            .collect()
    }

    pub fn render(&self) -> String {
        let mut output = self.read.iter().cloned().collect::<Vec<_>>().join("\n");
        if !output.is_empty() {
            output.push('\n');
        }
        output
    }
}
