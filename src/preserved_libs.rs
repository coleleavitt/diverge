//! Root-scoped persistence and planning for `FEATURES=preserve-libs`.
//!
//! The registry reads Portage's `{ "cp:slot": [cpv, counter, paths] }` JSON
//! representation and legacy primitive pickle values, and always writes
//! deterministic JSON. Planning is deliberately separate from VDB and
//! unmerge mutation: callers use the returned paths to update `CONTENTS` and
//! exclude files from unmerge before applying the registry plan.
//!
//! Atomicity covers replacement of the registry file only. As in Portage, the
//! caller must hold its package database/filesystem transaction lock across
//! index construction, planning, VDB mutation, file mutation, and apply.
//!
//! Compatibility limits: pickle is read but never written; registry paths must
//! be UTF-8; and outgoing hardlink aliases are retained only when represented
//! in the dynamic-library index or discoverable as the sibling SONAME path.
//! This module does not mutate VDB `CONTENTS` or invoke unmerge.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{fmt, fs};

use serde_json::{Map, Number, Value};
use serde_pickle::value::{HashableValue as PickleKey, Value as PickleValue};

use crate::atom::Atom;
use crate::dynlibs::{DynlibError, InstalledDynlibIndex};

pub const PRESERVED_LIBS_REGISTRY_PATH: &str = "var/lib/portage/preserved_libs_registry";

const MAX_REGISTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_REGISTRY_ENTRIES: usize = 100_000;
const MAX_PATHS_PER_ENTRY: usize = 100_000;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreservedLibsLoadStatus {
    Missing,
    Empty,
    CurrentJson,
    LegacyPickle,
    RecoveredCorrupt { message: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreservedLibsCommitStatus {
    Unchanged,
    Written,
}

#[derive(Debug)]
pub enum PreservedLibsError {
    Io { path: PathBuf, source: io::Error },
    InvalidOwner { value: String, reason: String },
    InvalidPath { path: PathBuf, reason: String },
    UnsafePath { path: PathBuf, reason: String },
    InvalidRegistry { path: PathBuf, message: String },
    Dynlib(DynlibError),
}

impl fmt::Display for PreservedLibsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::InvalidOwner { value, reason } => {
                write!(f, "invalid preserved-libs owner {value:?}: {reason}")
            }
            Self::InvalidPath { path, reason } => {
                write!(
                    f,
                    "invalid preserved-libs path {}: {reason}",
                    path.display()
                )
            }
            Self::UnsafePath { path, reason } => {
                write!(f, "unsafe preserved-libs path {}: {reason}", path.display())
            }
            Self::InvalidRegistry { path, message } => {
                write!(
                    f,
                    "invalid preserved-libs registry {}: {message}",
                    path.display()
                )
            }
            Self::Dynlib(error) => error.fmt(f),
        }
    }
}

impl Error for PreservedLibsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Dynlib(error) => Some(error),
            Self::InvalidOwner { .. }
            | Self::InvalidPath { .. }
            | Self::UnsafePath { .. }
            | Self::InvalidRegistry { .. } => None,
        }
    }
}

impl From<DynlibError> for PreservedLibsError {
    fn from(value: DynlibError) -> Self {
        Self::Dynlib(value)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PreservedLibOwner {
    cpv: String,
    cp: String,
    slot: String,
    counter: String,
}

impl PreservedLibOwner {
    pub fn new(
        cpv: impl Into<String>,
        slot: impl Into<String>,
        counter: impl ToString,
    ) -> Result<Self, PreservedLibsError> {
        let cpv = cpv.into();
        let atom =
            Atom::parse(&format!("={cpv}")).map_err(|error| PreservedLibsError::InvalidOwner {
                value: cpv.clone(),
                reason: error.to_string(),
            })?;
        if atom.version.is_none() || atom.cpv() != cpv {
            return Err(PreservedLibsError::InvalidOwner {
                value: cpv,
                reason: "expected category/package-version".into(),
            });
        }

        let slot = slot.into();
        let slot_atom = Atom::parse(&format!("{}:{slot}", atom.cp())).map_err(|error| {
            PreservedLibsError::InvalidOwner {
                value: slot.clone(),
                reason: format!("invalid slot: {error}"),
            }
        })?;
        if slot_atom.slot() != Some(slot.as_str()) || slot_atom.sub_slot().is_some() {
            return Err(PreservedLibsError::InvalidOwner {
                value: slot,
                reason: "expected a primary SLOT value".into(),
            });
        }

        let counter = counter.to_string().trim().to_string();
        if counter.chars().any(char::is_control) {
            return Err(PreservedLibsError::InvalidOwner {
                value: counter,
                reason: "counter contains a control character".into(),
            });
        }

        Ok(Self {
            cpv,
            cp: atom.cp(),
            slot,
            counter,
        })
    }

    pub fn cpv(&self) -> &str {
        &self.cpv
    }

    pub fn cp(&self) -> &str {
        &self.cp
    }

    pub fn slot(&self) -> &str {
        &self.slot
    }

    pub fn counter(&self) -> &str {
        &self.counter
    }

    fn registry_key(&self) -> String {
        format!("{}:{}", self.cp, self.slot)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PreservedLibPath(String);

impl PreservedLibPath {
    pub fn new(path: impl AsRef<Path>) -> Result<Self, PreservedLibsError> {
        let path = path.as_ref();
        let Some(value) = path.to_str() else {
            return Err(PreservedLibsError::InvalidPath {
                path: path.to_path_buf(),
                reason: "path is not valid UTF-8".into(),
            });
        };
        if !path.is_absolute() || value == "/" {
            return Err(PreservedLibsError::InvalidPath {
                path: path.to_path_buf(),
                reason: "expected an absolute file path".into(),
            });
        }
        if value.chars().any(char::is_control)
            || value
                .split('/')
                .skip(1)
                .any(|component| component.is_empty() || matches!(component, "." | ".."))
            || path
                .components()
                .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
        {
            return Err(PreservedLibsError::InvalidPath {
                path: path.to_path_buf(),
                reason: "path is not canonical or contains traversal".into(),
            });
        }
        Ok(Self(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl Borrow<str> for PreservedLibPath {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<Path> for PreservedLibPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

impl fmt::Display for PreservedLibPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreservedLibRecord {
    owner: PreservedLibOwner,
    paths: BTreeSet<PreservedLibPath>,
}

impl PreservedLibRecord {
    pub fn owner(&self) -> &PreservedLibOwner {
        &self.owner
    }

    pub fn paths(&self) -> &BTreeSet<PreservedLibPath> {
        &self.paths
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PreservedLibsPlan {
    registration: Option<PreservedLibRecord>,
    removals: BTreeMap<PreservedLibOwner, BTreeSet<PreservedLibPath>>,
    unlink: BTreeSet<PreservedLibPath>,
}

impl PreservedLibsPlan {
    pub fn registration(&self) -> Option<&PreservedLibRecord> {
        self.registration.as_ref()
    }

    pub fn retained_paths(&self) -> &BTreeSet<PreservedLibPath> {
        self.registration
            .as_ref()
            .map_or(empty_paths(), PreservedLibRecord::paths)
    }

    pub fn removals(&self) -> &BTreeMap<PreservedLibOwner, BTreeSet<PreservedLibPath>> {
        &self.removals
    }

    pub fn paths_to_unlink(&self) -> &BTreeSet<PreservedLibPath> {
        &self.unlink
    }
}

fn empty_paths() -> &'static BTreeSet<PreservedLibPath> {
    static EMPTY: std::sync::OnceLock<BTreeSet<PreservedLibPath>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(BTreeSet::new)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreservedLibsApply {
    commit_status: PreservedLibsCommitStatus,
    registered: BTreeSet<PreservedLibPath>,
    removed: BTreeMap<PreservedLibOwner, BTreeSet<PreservedLibPath>>,
    unlinked: BTreeSet<PreservedLibPath>,
}

impl PreservedLibsApply {
    pub fn commit_status(&self) -> PreservedLibsCommitStatus {
        self.commit_status
    }

    pub fn registered_paths(&self) -> &BTreeSet<PreservedLibPath> {
        &self.registered
    }

    pub fn removed_paths(&self) -> &BTreeMap<PreservedLibOwner, BTreeSet<PreservedLibPath>> {
        &self.removed
    }

    pub fn unlinked_paths(&self) -> &BTreeSet<PreservedLibPath> {
        &self.unlinked
    }
}

#[derive(Debug)]
pub struct PreservedLibsRegistry {
    root: PathBuf,
    path: PathBuf,
    status: PreservedLibsLoadStatus,
    entries: BTreeMap<String, PreservedLibRecord>,
    clean: BTreeMap<String, PreservedLibRecord>,
    force_write: bool,
}

impl PreservedLibsRegistry {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, PreservedLibsError> {
        let supplied_root = root.as_ref();
        let root = fs::canonicalize(supplied_root).map_err(|source| PreservedLibsError::Io {
            path: supplied_root.to_path_buf(),
            source,
        })?;
        if !root.is_dir() {
            return Err(PreservedLibsError::UnsafePath {
                path: root,
                reason: "root is not a directory".into(),
            });
        }
        let path = checked_registry_path(&root, false)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::empty(root, path, PreservedLibsLoadStatus::Missing));
            }
            Err(source) => return Err(PreservedLibsError::Io { path, source }),
        };
        if metadata.len() > MAX_REGISTRY_BYTES {
            return Ok(Self::empty(
                root,
                path,
                PreservedLibsLoadStatus::RecoveredCorrupt {
                    message: format!(
                        "registry is {} bytes; maximum is {MAX_REGISTRY_BYTES}",
                        metadata.len()
                    ),
                },
            ));
        }
        let bytes = fs::read(&path).map_err(|source| PreservedLibsError::Io {
            path: path.clone(),
            source,
        })?;
        if bytes.is_empty() {
            return Ok(Self::empty(root, path, PreservedLibsLoadStatus::Empty));
        }

        let decoded = decode_registry(&bytes);
        let clean = decoded.entries.clone();
        let mut registry = Self {
            root,
            path,
            status: decoded.status,
            entries: decoded.entries,
            clean,
            force_write: decoded.force_write,
        };
        registry.prune_non_existing()?;
        Ok(registry)
    }

    fn empty(root: PathBuf, path: PathBuf, status: PreservedLibsLoadStatus) -> Self {
        Self {
            root,
            path,
            status,
            entries: BTreeMap::new(),
            clean: BTreeMap::new(),
            force_write: false,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load_status(&self) -> &PreservedLibsLoadStatus {
        &self.status
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn records(&self) -> impl Iterator<Item = &PreservedLibRecord> {
        self.entries.values()
    }

    pub fn record(&self, cp: &str, slot: &str) -> Option<&PreservedLibRecord> {
        self.entries.get(&format!("{cp}:{slot}"))
    }

    pub fn preserved_paths(&self) -> BTreeSet<PreservedLibPath> {
        self.entries
            .values()
            .flat_map(|record| record.paths.iter().cloned())
            .collect()
    }

    pub fn register<I, P>(
        &mut self,
        owner: PreservedLibOwner,
        paths: I,
    ) -> Result<(), PreservedLibsError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let paths = paths
            .into_iter()
            .map(PreservedLibPath::new)
            .collect::<Result<BTreeSet<_>, _>>()?;
        self.set_registration(PreservedLibRecord { owner, paths })
    }

    pub fn unregister(&mut self, owner: &PreservedLibOwner) -> bool {
        let key = owner.registry_key();
        if self.entries.get(&key).is_some_and(|record| {
            record.owner.cpv == owner.cpv && record.owner.counter == owner.counter
        }) {
            self.entries.remove(&key);
            true
        } else {
            false
        }
    }

    fn set_registration(
        &mut self,
        registration: PreservedLibRecord,
    ) -> Result<(), PreservedLibsError> {
        let key = registration.owner.registry_key();
        if registration.paths.is_empty() {
            if self.entries.get(&key).is_some_and(|record| {
                record.owner.cpv == registration.owner.cpv
                    && record.owner.counter == registration.owner.counter
            }) {
                self.entries.remove(&key);
            }
            return Ok(());
        }
        let inspected = self.inspect_record(&registration.paths)?;
        if let Some(path) = inspected.invalid.iter().next() {
            return Err(PreservedLibsError::InvalidPath {
                path: path.as_path().to_path_buf(),
                reason: "path is missing, is not a regular file, or is not a symlink to a registered regular file inside the root".into(),
            });
        }
        self.entries.insert(key, registration);
        Ok(())
    }

    /// Drops missing/special files and symlinks that no longer resolve to a
    /// registered regular file inside the root, matching Portage's
    /// `pruneNonExisting` ownership rule without following symlinks outside the
    /// supplied root.
    pub fn prune_non_existing(
        &mut self,
    ) -> Result<BTreeMap<PreservedLibOwner, BTreeSet<PreservedLibPath>>, PreservedLibsError> {
        let mut removed = BTreeMap::new();
        for key in self.entries.keys().cloned().collect::<Vec<_>>() {
            let record = self.entries[&key].clone();
            let inspected = self.inspect_record(&record.paths)?;
            if !inspected.invalid.is_empty() {
                removed.insert(record.owner.clone(), inspected.invalid.clone());
            }
            if inspected.valid.is_empty() {
                self.entries.remove(&key);
            } else {
                self.entries.get_mut(&key).unwrap().paths = inspected.valid.into_keys().collect();
            }
        }
        Ok(removed)
    }

    /// Plans providers owned by packages that are about to disappear. Provider
    /// chains remain intact when an outgoing provider is itself needed by a
    /// surviving provider. A visible provider owned outside `outgoing_owners`
    /// suppresses preservation through [`InstalledDynlibIndex`].
    pub fn plan_preservation(
        &self,
        index: &InstalledDynlibIndex,
        registry_owner: PreservedLibOwner,
        outgoing_owners: &BTreeSet<String>,
    ) -> Result<PreservedLibsPlan, PreservedLibsError> {
        let mut candidates = BTreeMap::new();
        for path in index.library_objects() {
            if index
                .owner_of(path)?
                .is_none_or(|owner| !outgoing_owners.contains(owner))
            {
                continue;
            }
            if let Some(provider) = self.provider_file(index, path)? {
                candidates.insert(path.to_string(), provider);
            }
        }

        let mut requirements: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for provider in candidates.keys() {
            for consumer in index.consumers_requiring(provider, outgoing_owners)? {
                requirements
                    .entry(consumer)
                    .or_default()
                    .insert(provider.clone());
            }
        }

        let mut queue = VecDeque::new();
        for (consumer, providers) in &requirements {
            if index
                .owner_of(consumer)?
                .is_none_or(|owner| !outgoing_owners.contains(owner))
            {
                queue.extend(providers.iter().cloned());
            }
        }

        let mut by_identity: BTreeMap<FileIdentity, BTreeSet<String>> = BTreeMap::new();
        for (path, provider) in &candidates {
            by_identity
                .entry(provider.identity.clone())
                .or_default()
                .insert(path.clone());
        }

        let mut retained_objects = BTreeSet::new();
        while let Some(provider) = queue.pop_front() {
            if !retained_objects.insert(provider.clone()) {
                continue;
            }
            if let Some(file) = candidates.get(&provider)
                && let Some(aliases) = by_identity.get(&file.identity)
            {
                queue.extend(aliases.iter().cloned());
            }
            if let Some(dependencies) = requirements.get(&provider) {
                queue.extend(dependencies.iter().cloned());
            }
        }

        let paths = retained_objects
            .iter()
            .filter_map(|path| candidates.get(path))
            .flat_map(|provider| provider.paths.iter().cloned())
            .collect::<BTreeSet<_>>();
        if !paths.is_empty() && !self.inspect_record(&paths)?.invalid.is_empty() {
            return Err(PreservedLibsError::InvalidRegistry {
                path: self.path.clone(),
                message: "retention plan contains an incomplete library/symlink group".into(),
            });
        }

        Ok(PreservedLibsPlan {
            registration: Some(PreservedLibRecord {
                owner: registry_owner,
                paths,
            }),
            ..PreservedLibsPlan::default()
        })
    }

    /// Plans registry/file removals using Portage's conservative graph rule:
    /// providers are removed from leaves inward, while preserved dependency
    /// cycles remain registered. Unindexed regular files are kept rather than
    /// guessed unused.
    pub fn plan_prune(
        &self,
        index: &InstalledDynlibIndex,
        removed_owners: &BTreeSet<String>,
    ) -> Result<PreservedLibsPlan, PreservedLibsError> {
        let mut path_owners: BTreeMap<PreservedLibPath, BTreeSet<PreservedLibOwner>> =
            BTreeMap::new();
        let mut path_identity = BTreeMap::new();
        let mut registry_only_removals = BTreeSet::new();

        for record in self.entries.values() {
            let inspected = self.inspect_record(&record.paths)?;
            registry_only_removals.extend(inspected.invalid);
            for (path, identity) in inspected.valid {
                path_owners
                    .entry(path.clone())
                    .or_default()
                    .insert(record.owner.clone());
                path_identity.insert(path, identity);
            }
            for path in &record.paths {
                path_owners
                    .entry(path.clone())
                    .or_default()
                    .insert(record.owner.clone());
            }
        }

        let mut groups: BTreeMap<FileIdentity, ProviderGroup> = BTreeMap::new();
        for (path, identity) in &path_identity {
            groups
                .entry(identity.clone())
                .or_default()
                .paths
                .insert(path.clone());
            match index.soname_of(path.as_str()) {
                Ok(Some(_)) => {
                    groups
                        .get_mut(identity)
                        .unwrap()
                        .indexed_paths
                        .insert(path.as_str().to_string());
                }
                Ok(None) | Err(DynlibError::UnknownObject { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        groups.retain(|_, group| !group.indexed_paths.is_empty());

        let candidate_identities = groups.keys().cloned().collect::<BTreeSet<_>>();
        let mut external_consumers = BTreeSet::new();
        let mut internal_consumers: BTreeMap<FileIdentity, BTreeSet<FileIdentity>> =
            BTreeMap::new();

        for (identity, group) in &groups {
            for provider in &group.indexed_paths {
                let soname = index
                    .soname_of(provider)?
                    .expect("provider group only contains library objects")
                    .clone();
                for consumer in index.consumers_of(provider)? {
                    let consumer_path = PreservedLibPath::new(&consumer)?;
                    if let Some(consumer_identity) = path_identity.get(&consumer_path) {
                        if candidate_identities.contains(consumer_identity) {
                            internal_consumers
                                .entry(identity.clone())
                                .or_default()
                                .insert(consumer_identity.clone());
                        } else {
                            external_consumers.insert(identity.clone());
                        }
                        continue;
                    }
                    if index
                        .owner_of(&consumer)?
                        .is_some_and(|owner| removed_owners.contains(owner))
                    {
                        continue;
                    }
                    let mut has_ordinary_provider = false;
                    for candidate in &index.providers_for(&consumer)?[&soname] {
                        if !path_identity.contains_key(candidate.as_str())
                            && index
                                .owner_of(candidate)?
                                .is_none_or(|owner| !removed_owners.contains(owner))
                        {
                            has_ordinary_provider = true;
                            break;
                        }
                    }
                    if !has_ordinary_provider {
                        external_consumers.insert(identity.clone());
                    }
                }
            }
        }

        let mut active = candidate_identities;
        loop {
            let removable = active
                .iter()
                .filter(|identity| {
                    !external_consumers.contains(*identity)
                        && internal_consumers.get(*identity).is_none_or(|consumers| {
                            consumers.iter().all(|consumer| !active.contains(consumer))
                        })
                })
                .cloned()
                .collect::<Vec<_>>();
            if removable.is_empty() {
                break;
            }
            for identity in removable {
                active.remove(&identity);
            }
        }

        let mut unlink = BTreeSet::new();
        for (identity, group) in groups {
            if !active.contains(&identity) {
                unlink.extend(group.paths);
            }
        }
        let all_removals = registry_only_removals
            .union(&unlink)
            .cloned()
            .collect::<BTreeSet<_>>();
        let removals = removals_by_owner(&path_owners, &all_removals);

        Ok(PreservedLibsPlan {
            registration: None,
            removals,
            unlink,
        })
    }

    /// Applies one previously computed plan and atomically replaces the
    /// registry. File unlink and registry replacement are intentionally not a
    /// single transaction; a failed registry write leaves stale entries that
    /// the next load safely prunes, matching Portage's recovery model.
    pub fn apply(
        &mut self,
        plan: PreservedLibsPlan,
    ) -> Result<PreservedLibsApply, PreservedLibsError> {
        if let Some(registration) = &plan.registration
            && !registration.paths.is_empty()
            && !self.inspect_record(&registration.paths)?.invalid.is_empty()
        {
            return Err(PreservedLibsError::InvalidRegistry {
                path: self.path.clone(),
                message: "retained library paths changed after planning".into(),
            });
        }

        let mut unlinked = BTreeSet::new();
        for path in &plan.unlink {
            let Some(physical) = self.checked_leaf(path)? else {
                continue;
            };
            let metadata =
                fs::symlink_metadata(&physical).map_err(|source| PreservedLibsError::Io {
                    path: physical.clone(),
                    source,
                })?;
            if !(metadata.is_file() || metadata.file_type().is_symlink()) {
                return Err(PreservedLibsError::UnsafePath {
                    path: physical,
                    reason: "refusing to unlink a non-file registry path".into(),
                });
            }
            match fs::remove_file(&physical) {
                Ok(()) => {
                    unlinked.insert(path.clone());
                }
                Err(source) if source.kind() == io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(PreservedLibsError::Io {
                        path: physical,
                        source,
                    });
                }
            }
        }

        let mut removed = plan.removals;
        let removed_set = removed
            .values()
            .flat_map(|paths| paths.iter().cloned())
            .collect::<BTreeSet<_>>();
        for record in self.entries.values_mut() {
            record.paths.retain(|path| !removed_set.contains(path));
        }
        self.entries.retain(|_, record| !record.paths.is_empty());

        let registered = plan
            .registration
            .as_ref()
            .map_or_else(BTreeSet::new, |record| record.paths.clone());
        if let Some(registration) = plan
            .registration
            .filter(|registration| !registration.paths.is_empty())
        {
            self.set_registration(registration)?;
        }
        merge_removals(&mut removed, self.prune_non_existing()?);
        let commit_status = self.commit()?;

        Ok(PreservedLibsApply {
            commit_status,
            registered,
            removed,
            unlinked,
        })
    }

    pub fn commit(&mut self) -> Result<PreservedLibsCommitStatus, PreservedLibsError> {
        if !self.force_write && self.entries == self.clean {
            return Ok(PreservedLibsCommitStatus::Unchanged);
        }
        let bytes = serde_json::to_vec_pretty(&self.document()).map_err(|error| {
            PreservedLibsError::InvalidRegistry {
                path: self.path.clone(),
                message: error.to_string(),
            }
        })?;
        let path = checked_registry_path(&self.root, true)?;
        write_atomic(&path, &bytes)?;
        self.path = path;
        self.clean = self.entries.clone();
        self.force_write = false;
        self.status = PreservedLibsLoadStatus::CurrentJson;
        Ok(PreservedLibsCommitStatus::Written)
    }

    fn document(&self) -> Value {
        let mut document = Map::new();
        for (key, record) in &self.entries {
            document.insert(
                key.clone(),
                Value::Array(vec![
                    Value::String(record.owner.cpv.clone()),
                    Value::String(record.owner.counter.clone()),
                    Value::Array(
                        record
                            .paths
                            .iter()
                            .map(|path| Value::String(path.as_str().to_string()))
                            .collect(),
                    ),
                ]),
            );
        }
        Value::Object(document)
    }

    fn inspect_record(
        &self,
        paths: &BTreeSet<PreservedLibPath>,
    ) -> Result<InspectedRecord, PreservedLibsError> {
        let mut regular = BTreeMap::new();
        let mut symlinks = BTreeMap::new();
        let mut invalid = BTreeSet::new();

        for path in paths {
            let Some(physical) = self.checked_leaf(path)? else {
                invalid.insert(path.clone());
                continue;
            };
            let metadata = match fs::symlink_metadata(&physical) {
                Ok(metadata) => metadata,
                Err(source) if source.kind() == io::ErrorKind::NotFound => {
                    invalid.insert(path.clone());
                    continue;
                }
                Err(source) => {
                    return Err(PreservedLibsError::Io {
                        path: physical,
                        source,
                    });
                }
            };
            if metadata.is_file() {
                regular.insert(path.clone(), file_identity(path, &metadata));
            } else if metadata.file_type().is_symlink() {
                let target = fs::read_link(&physical).map_err(|source| PreservedLibsError::Io {
                    path: physical,
                    source,
                })?;
                match resolve_symlink_target(path, &target) {
                    Some(target) => {
                        symlinks.insert(path.clone(), target);
                    }
                    _ => {
                        invalid.insert(path.clone());
                    }
                }
            } else {
                invalid.insert(path.clone());
            }
        }

        let mut valid = regular.clone();
        for (path, target) in symlinks {
            if let Some(identity) = regular.get(&target) {
                valid.insert(path, identity.clone());
            } else {
                invalid.insert(path);
            }
        }
        Ok(InspectedRecord { valid, invalid })
    }

    fn provider_file(
        &self,
        index: &InstalledDynlibIndex,
        path: &str,
    ) -> Result<Option<ProviderFile>, PreservedLibsError> {
        let path = PreservedLibPath::new(path)?;
        let Some(physical) = self.checked_leaf(&path)? else {
            return Ok(None);
        };
        let metadata =
            fs::symlink_metadata(&physical).map_err(|source| PreservedLibsError::Io {
                path: physical.clone(),
                source,
            })?;
        let (identity, mut paths) = if metadata.is_file() {
            (
                file_identity(&path, &metadata),
                BTreeSet::from([path.clone()]),
            )
        } else if metadata.file_type().is_symlink() {
            let target = fs::read_link(&physical).map_err(|source| PreservedLibsError::Io {
                path: physical.clone(),
                source,
            })?;
            let Some(target) = resolve_symlink_target(&path, &target) else {
                return Err(PreservedLibsError::UnsafePath {
                    path: physical,
                    reason: "provider symlink escapes the supplied root".into(),
                });
            };
            let Some(target_physical) = self.checked_leaf(&target)? else {
                return Ok(None);
            };
            let target_metadata = fs::symlink_metadata(&target_physical).map_err(|source| {
                PreservedLibsError::Io {
                    path: target_physical,
                    source,
                }
            })?;
            if !target_metadata.is_file() {
                return Ok(None);
            }
            (
                file_identity(&target, &target_metadata),
                BTreeSet::from([path.clone(), target]),
            )
        } else {
            return Ok(None);
        };

        if let Some(soname) = index.soname_of(path.as_str())? {
            let alias = path.as_path().parent().unwrap().join(&soname.soname);
            if let Ok(alias) = PreservedLibPath::new(alias)
                && let Some(alias_physical) = self.checked_leaf(&alias)?
                && let Ok(alias_metadata) = fs::symlink_metadata(&alias_physical)
            {
                if alias_metadata.is_file() && file_identity(&alias, &alias_metadata) == identity {
                    paths.insert(alias);
                } else if alias_metadata.file_type().is_symlink()
                    && let Ok(target) = fs::read_link(&alias_physical)
                    && let Some(target) = resolve_symlink_target(&alias, &target)
                    && let Some(target_physical) = self.checked_leaf(&target)?
                    && let Ok(target_metadata) = fs::symlink_metadata(target_physical)
                    && target_metadata.is_file()
                    && file_identity(&target, &target_metadata) == identity
                {
                    paths.insert(alias);
                    paths.insert(target);
                }
            }
        }

        Ok(Some(ProviderFile { identity, paths }))
    }

    fn checked_leaf(&self, path: &PreservedLibPath) -> Result<Option<PathBuf>, PreservedLibsError> {
        let physical = self.root.join(
            path.as_path()
                .strip_prefix("/")
                .expect("validated absolute path"),
        );
        let parent = physical.parent().unwrap();
        let canonical_parent = match fs::canonicalize(parent) {
            Ok(parent) => parent,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(PreservedLibsError::Io {
                    path: parent.to_path_buf(),
                    source,
                });
            }
        };
        if !canonical_parent.starts_with(&self.root) {
            return Err(PreservedLibsError::UnsafePath {
                path: parent.to_path_buf(),
                reason: "parent symlink escapes the supplied root".into(),
            });
        }
        if !canonical_parent.is_dir() {
            return Err(PreservedLibsError::UnsafePath {
                path: parent.to_path_buf(),
                reason: "parent is not a directory".into(),
            });
        }
        Ok(Some(physical))
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum FileIdentity {
    #[cfg(unix)]
    Inode(u64, u64),
    #[cfg(not(unix))]
    Path(PreservedLibPath),
}

fn file_identity(_path: &PreservedLibPath, metadata: &fs::Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileIdentity::Inode(metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        FileIdentity::Path(_path.clone())
    }
}

#[derive(Default)]
struct ProviderGroup {
    paths: BTreeSet<PreservedLibPath>,
    indexed_paths: BTreeSet<String>,
}

struct ProviderFile {
    identity: FileIdentity,
    paths: BTreeSet<PreservedLibPath>,
}

struct InspectedRecord {
    valid: BTreeMap<PreservedLibPath, FileIdentity>,
    invalid: BTreeSet<PreservedLibPath>,
}

struct DecodedRegistry {
    entries: BTreeMap<String, PreservedLibRecord>,
    status: PreservedLibsLoadStatus,
    force_write: bool,
}

fn decode_registry(bytes: &[u8]) -> DecodedRegistry {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(value) => decode_document(value, PreservedLibsLoadStatus::CurrentJson),
        Err(json_error) => match serde_pickle::value_from_slice(
            bytes,
            serde_pickle::DeOptions::new().decode_strings(),
        ) {
            Ok(value) => match pickle_to_json(value) {
                Ok(value) => decode_document(value, PreservedLibsLoadStatus::LegacyPickle),
                Err(message) => corrupt(format!(
                    "JSON decode failed ({json_error}); pickle conversion failed ({message})"
                )),
            },
            Err(pickle_error) => corrupt(format!(
                "JSON decode failed ({json_error}); pickle decode failed ({pickle_error})"
            )),
        },
    }
}

fn decode_document(value: Value, source_status: PreservedLibsLoadStatus) -> DecodedRegistry {
    let Value::Object(document) = value else {
        return corrupt("top level is not an object".into());
    };
    if document.len() > MAX_REGISTRY_ENTRIES {
        return corrupt(format!(
            "registry has {} entries; maximum is {MAX_REGISTRY_ENTRIES}",
            document.len()
        ));
    }

    let mut entries = BTreeMap::new();
    let mut warnings = Vec::new();
    for (key, value) in document {
        match decode_record(&key, value) {
            Ok(Some(record)) => {
                entries.insert(key, record);
            }
            Ok(None) => {}
            Err(message) => warnings.push(format!("{key}: {message}")),
        }
    }
    if warnings.is_empty() {
        DecodedRegistry {
            entries,
            status: source_status,
            force_write: false,
        }
    } else {
        DecodedRegistry {
            entries,
            status: PreservedLibsLoadStatus::RecoveredCorrupt {
                message: warnings.join("; "),
            },
            force_write: true,
        }
    }
}

fn decode_record(key: &str, value: Value) -> Result<Option<PreservedLibRecord>, String> {
    let fields = value
        .as_array()
        .ok_or_else(|| "record is not an array".to_string())?;
    if fields.len() != 3 {
        return Err(format!("record has {} fields instead of 3", fields.len()));
    }
    let cpv = fields[0]
        .as_str()
        .ok_or_else(|| "cpv is not a string".to_string())?;
    let counter = match &fields[1] {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        _ => return Err("counter is not a string or number".into()),
    };
    let (cp, slot) = key
        .split_once(':')
        .ok_or_else(|| "key is not category/package:slot".to_string())?;
    let owner = PreservedLibOwner::new(cpv, slot, counter).map_err(|error| error.to_string())?;
    if owner.cp() != cp || owner.registry_key() != key {
        return Err("key does not match cpv and slot".into());
    }
    let raw_paths = fields[2]
        .as_array()
        .ok_or_else(|| "paths is not an array".to_string())?;
    if raw_paths.len() > MAX_PATHS_PER_ENTRY {
        return Err(format!(
            "record has {} paths; maximum is {MAX_PATHS_PER_ENTRY}",
            raw_paths.len()
        ));
    }
    let mut paths = BTreeSet::new();
    for value in raw_paths {
        let value = value
            .as_str()
            .ok_or_else(|| "path is not a string".to_string())?;
        paths.insert(PreservedLibPath::new(value).map_err(|error| error.to_string())?);
    }
    if paths.is_empty() {
        Ok(None)
    } else {
        Ok(Some(PreservedLibRecord { owner, paths }))
    }
}

fn corrupt(message: String) -> DecodedRegistry {
    DecodedRegistry {
        entries: BTreeMap::new(),
        status: PreservedLibsLoadStatus::RecoveredCorrupt { message },
        force_write: false,
    }
}

fn pickle_to_json(value: PickleValue) -> Result<Value, String> {
    match value {
        PickleValue::None => Ok(Value::Null),
        PickleValue::Bool(value) => Ok(Value::Bool(value)),
        PickleValue::I64(value) => Ok(Value::Number(value.into())),
        PickleValue::Int(value) => value
            .to_string()
            .parse::<i64>()
            .map(|value| Value::Number(value.into()))
            .or_else(|_| Ok(Value::String(value.to_string()))),
        PickleValue::F64(value) => Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| "pickle contains a non-finite float".into()),
        PickleValue::Bytes(value) => String::from_utf8(value)
            .map(Value::String)
            .map_err(|_| "pickle contains non-UTF-8 bytes".into()),
        PickleValue::String(value) => Ok(Value::String(value)),
        PickleValue::List(values) | PickleValue::Tuple(values) => values
            .into_iter()
            .map(pickle_to_json)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        PickleValue::Set(values) | PickleValue::FrozenSet(values) => values
            .into_iter()
            .map(|value| pickle_to_json(value.into_value()))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        PickleValue::Dict(values) => values
            .into_iter()
            .map(|(key, value)| Ok((pickle_key_to_string(key)?, pickle_to_json(value)?)))
            .collect::<Result<Map<_, _>, String>>()
            .map(Value::Object),
    }
}

fn pickle_key_to_string(key: PickleKey) -> Result<String, String> {
    match key {
        PickleKey::String(value) => Ok(value),
        PickleKey::Bytes(value) => {
            String::from_utf8(value).map_err(|_| "pickle key is not UTF-8".into())
        }
        _ => Err("pickle dictionary key is not a string".into()),
    }
}

fn resolve_symlink_target(link: &PreservedLibPath, target: &Path) -> Option<PreservedLibPath> {
    let mut parts = Vec::<OsString>::new();
    if !target.is_absolute() {
        for component in link.as_path().parent()?.components() {
            if let Component::Normal(value) = component {
                parts.push(value.to_os_string());
            }
        }
    }
    for component in target.components() {
        match component {
            Component::Prefix(_) => return None,
            Component::RootDir => parts.clear(),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(value) => parts.push(value.to_os_string()),
        }
    }
    let mut resolved = PathBuf::from("/");
    for part in parts {
        resolved.push(part);
    }
    PreservedLibPath::new(resolved).ok()
}

fn removals_by_owner(
    owners: &BTreeMap<PreservedLibPath, BTreeSet<PreservedLibOwner>>,
    paths: &BTreeSet<PreservedLibPath>,
) -> BTreeMap<PreservedLibOwner, BTreeSet<PreservedLibPath>> {
    let mut result: BTreeMap<PreservedLibOwner, BTreeSet<PreservedLibPath>> = BTreeMap::new();
    for path in paths {
        for owner in owners.get(path).into_iter().flatten() {
            result
                .entry(owner.clone())
                .or_default()
                .insert(path.clone());
        }
    }
    result
}

fn merge_removals(
    target: &mut BTreeMap<PreservedLibOwner, BTreeSet<PreservedLibPath>>,
    source: BTreeMap<PreservedLibOwner, BTreeSet<PreservedLibPath>>,
) {
    for (owner, paths) in source {
        target.entry(owner).or_default().extend(paths);
    }
}

fn checked_registry_path(root: &Path, create: bool) -> Result<PathBuf, PreservedLibsError> {
    let path = root.join(PRESERVED_LIBS_REGISTRY_PATH);
    let mut parent = root.to_path_buf();
    for component in ["var", "lib", "portage"] {
        parent.push(component);
        match fs::symlink_metadata(&parent) {
            Ok(_) => {
                let canonical =
                    fs::canonicalize(&parent).map_err(|source| PreservedLibsError::Io {
                        path: parent.clone(),
                        source,
                    })?;
                if !canonical.starts_with(root) || !canonical.is_dir() {
                    return Err(PreservedLibsError::UnsafePath {
                        path: parent,
                        reason: "registry parent escapes the supplied root or is not a directory"
                            .into(),
                    });
                }
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound && create => {
                fs::create_dir(&parent).map_err(|source| PreservedLibsError::Io {
                    path: parent.clone(),
                    source,
                })?;
                let containing = parent.parent().unwrap();
                fs::File::open(containing)
                    .and_then(|directory| directory.sync_all())
                    .map_err(|source| PreservedLibsError::Io {
                        path: containing.to_path_buf(),
                        source,
                    })?;
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(path),
            Err(source) => {
                return Err(PreservedLibsError::Io {
                    path: parent,
                    source,
                });
            }
        }
    }

    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(PreservedLibsError::UnsafePath {
            path,
            reason: "registry file is a symlink".into(),
        }),
        Ok(metadata) if !metadata.is_file() => Err(PreservedLibsError::UnsafePath {
            path,
            reason: "registry path is not a regular file".into(),
        }),
        Ok(_) => Ok(path),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(source) => Err(PreservedLibsError::Io { path, source }),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), PreservedLibsError> {
    let parent = path
        .parent()
        .ok_or_else(|| PreservedLibsError::InvalidRegistry {
            path: path.to_path_buf(),
            message: "registry path has no parent".into(),
        })?;
    let filename = path.file_name().unwrap().to_string_lossy();
    for _ in 0..1000 {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(
            ".{filename}.diverge-part-{}-{counter}",
            std::process::id()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o644);
        }
        let mut file = match options.open(&temporary) {
            Ok(file) => file,
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(PreservedLibsError::Io {
                    path: temporary,
                    source,
                });
            }
        };
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, path)?;
            fs::File::open(parent)?.sync_all()
        })();
        if let Err(source) = result {
            let _ = fs::remove_file(&temporary);
            return Err(PreservedLibsError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
        return Ok(());
    }
    Err(PreservedLibsError::InvalidRegistry {
        path: path.to_path_buf(),
        message: "could not allocate an atomic-write temporary file".into(),
    })
}
