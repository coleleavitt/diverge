//! Typed, root-scoped persistence for Portage's emerge resume state.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Number, Value};
use serde_pickle::value::{HashableValue as PickleKey, Value as PickleValue};

const MTIMEDB_PATH: &str = "var/cache/edb/mtimedb";
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MtimeDbCommitStatus {
    Unchanged,
    Written,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MtimeDbLoadStatus {
    Missing,
    Empty,
    CurrentJson,
    LegacyJson,
    LegacyPickle,
    RecoveredCorrupt { message: String },
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ResumeOptionName(String);

impl ResumeOptionName {
    pub fn new(name: impl Into<String>) -> Result<Self, MtimeDbError> {
        let name = name.into();
        if name.len() > 2 && name.starts_with("--") {
            Ok(Self(name))
        } else {
            Err(MtimeDbError::InvalidOptionName(name))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for ResumeOptionName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ResumeOptionValue {
    Bool(bool),
    Integer(i64),
    Float(f64),
    String(String),
    StringList(Vec<String>),
}

pub type ResumeOptions = BTreeMap<ResumeOptionName, ResumeOptionValue>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResumePackageKind {
    Ebuild,
    Binary,
    Installed,
    Other(String),
}

impl ResumePackageKind {
    fn parse(value: String) -> Self {
        match value.as_str() {
            "ebuild" => Self::Ebuild,
            "binary" => Self::Binary,
            "installed" => Self::Installed,
            _ => Self::Other(value),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Ebuild => "ebuild",
            Self::Binary => "binary",
            Self::Installed => "installed",
            Self::Other(value) => value,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResumeOperation {
    Merge,
    Uninstall,
    NoMerge,
    Other(String),
}

impl ResumeOperation {
    fn parse(value: String) -> Self {
        match value.as_str() {
            "merge" => Self::Merge,
            "uninstall" => Self::Uninstall,
            "nomerge" => Self::NoMerge,
            _ => Self::Other(value),
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Merge => "merge",
            Self::Uninstall => "uninstall",
            Self::NoMerge => "nomerge",
            Self::Other(value) => value,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResumeTask {
    package_kind: ResumePackageKind,
    root: PathBuf,
    cpv: String,
    operation: ResumeOperation,
}

impl ResumeTask {
    pub fn new(
        package_kind: ResumePackageKind,
        root: impl AsRef<Path>,
        cpv: impl Into<String>,
        operation: ResumeOperation,
    ) -> Self {
        Self {
            package_kind,
            root: root.as_ref().to_path_buf(),
            cpv: cpv.into(),
            operation,
        }
    }

    pub fn package_kind(&self) -> &ResumePackageKind {
        &self.package_kind
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn cpv(&self) -> &str {
        &self.cpv
    }

    pub fn operation(&self) -> &ResumeOperation {
        &self.operation
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        let fields = value
            .as_array()
            .ok_or_else(|| "resume task is not an array".to_string())?;
        if fields.len() != 4 {
            return Err(format!(
                "resume task has {} fields instead of 4",
                fields.len()
            ));
        }
        let field = |index: usize| {
            fields[index]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("resume task field {index} is not a string"))
        };
        Ok(Self::new(
            ResumePackageKind::parse(field(0)?),
            Path::new(&field(1)?),
            field(2)?,
            ResumeOperation::parse(field(3)?),
        ))
    }

    fn to_value(&self) -> Value {
        Value::Array(vec![
            Value::String(self.package_kind.as_str().to_string()),
            Value::String(self.root.to_string_lossy().into_owned()),
            Value::String(self.cpv.clone()),
            Value::String(self.operation.as_str().to_string()),
        ])
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResumeState {
    favorites: Vec<String>,
    mergelist: Vec<ResumeTask>,
    options: ResumeOptions,
    extra: Map<String, Value>,
}

impl ResumeState {
    pub fn new(favorites: Vec<String>, mergelist: Vec<ResumeTask>, options: ResumeOptions) -> Self {
        Self {
            favorites,
            mergelist,
            options,
            extra: Map::new(),
        }
    }

    pub fn favorites(&self) -> &[String] {
        &self.favorites
    }

    pub fn favorites_mut(&mut self) -> &mut Vec<String> {
        &mut self.favorites
    }

    pub fn mergelist(&self) -> &[ResumeTask] {
        &self.mergelist
    }

    pub fn mergelist_mut(&mut self) -> &mut Vec<ResumeTask> {
        &mut self.mergelist
    }

    pub fn options(&self) -> &ResumeOptions {
        &self.options
    }

    pub fn options_mut(&mut self) -> &mut ResumeOptions {
        &mut self.options
    }

    pub fn options_for_resume(&self, current: &ResumeOptions) -> ResumeOptions {
        let mut options = self.options.clone();
        for transient in ["--ask", "--color", "--skipfirst", "--tree"] {
            options.remove(transient);
        }
        options.extend(
            current
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        options
    }

    pub fn skip_first_merge(&mut self) -> Option<ResumeTask> {
        let index = self
            .mergelist
            .iter()
            .position(|task| task.operation == ResumeOperation::Merge)?;
        Some(self.mergelist.remove(index))
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        let mut object = value
            .as_object()
            .cloned()
            .ok_or_else(|| "resume state is not an object".to_string())?;

        let favorites = object
            .remove("favorites")
            .ok_or_else(|| "resume state has no favorites".to_string())?
            .as_array()
            .ok_or_else(|| "resume favorites is not an array".to_string())?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "resume favorite is not a string".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;

        let mergelist = object
            .remove("mergelist")
            .ok_or_else(|| "resume state has no mergelist".to_string())?
            .as_array()
            .ok_or_else(|| "resume mergelist is not an array".to_string())?
            .iter()
            .map(ResumeTask::from_value)
            .collect::<Result<Vec<_>, _>>()?;
        if mergelist.is_empty() {
            return Err("resume mergelist is empty".into());
        }

        let options = parse_options(
            object
                .remove("myopts")
                .ok_or_else(|| "resume state has no myopts".to_string())?,
        )?;

        Ok(Self {
            favorites,
            mergelist,
            options,
            extra: object,
        })
    }

    fn to_value(&self) -> Value {
        let mut object = self.extra.clone();
        object.insert(
            "favorites".into(),
            Value::Array(self.favorites.iter().cloned().map(Value::String).collect()),
        );
        object.insert(
            "mergelist".into(),
            Value::Array(self.mergelist.iter().map(ResumeTask::to_value).collect()),
        );
        object.insert("myopts".into(), options_to_value(&self.options));
        Value::Object(object)
    }
}

fn parse_options(value: Value) -> Result<ResumeOptions, String> {
    if let Some(options) = value.as_array() {
        return options
            .iter()
            .map(|name| {
                let name = name
                    .as_str()
                    .ok_or_else(|| "legacy resume myopts contains a non-string".to_string())?;
                Ok((
                    ResumeOptionName::new(name).map_err(|error| error.to_string())?,
                    ResumeOptionValue::Bool(true),
                ))
            })
            .collect();
    }
    let object = value
        .as_object()
        .ok_or_else(|| "resume myopts is not an object".to_string())?;
    object
        .iter()
        .map(|(name, value)| {
            let name = ResumeOptionName::new(name.clone()).map_err(|error| error.to_string())?;
            let value = option_value_from_json(value)?;
            Ok((name, value))
        })
        .collect()
}

fn option_value_from_json(value: &Value) -> Result<ResumeOptionValue, String> {
    match value {
        Value::Bool(value) => Ok(ResumeOptionValue::Bool(*value)),
        Value::Number(value) => value
            .as_i64()
            .map(ResumeOptionValue::Integer)
            .or_else(|| value.as_f64().map(ResumeOptionValue::Float))
            .ok_or_else(|| "resume option number is not representable".to_string()),
        Value::String(value) => Ok(ResumeOptionValue::String(value.clone())),
        Value::Array(values) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "resume option list contains a non-string".to_string())
            })
            .collect::<Result<Vec<_>, _>>()
            .map(ResumeOptionValue::StringList),
        Value::Null | Value::Object(_) => Err("unsupported resume option value".to_string()),
    }
}

fn options_to_value(options: &ResumeOptions) -> Value {
    Value::Object(
        options
            .iter()
            .map(|(name, value)| (name.as_str().to_string(), option_value_to_json(value)))
            .collect(),
    )
}

fn option_value_to_json(value: &ResumeOptionValue) -> Value {
    match value {
        ResumeOptionValue::Bool(value) => Value::Bool(*value),
        ResumeOptionValue::Integer(value) => Value::Number((*value).into()),
        ResumeOptionValue::Float(value) => Number::from_f64(*value)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        ResumeOptionValue::String(value) => Value::String(value.clone()),
        ResumeOptionValue::StringList(values) => {
            Value::Array(values.iter().cloned().map(Value::String).collect())
        }
    }
}

#[derive(Debug)]
pub enum MtimeDbError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    InvalidOptionName(String),
    InvalidState {
        path: PathBuf,
        message: String,
    },
    UnsafePath {
        path: PathBuf,
        reason: String,
    },
}

impl fmt::Display for MtimeDbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::InvalidOptionName(name) => write!(f, "invalid emerge option name {name:?}"),
            Self::InvalidState { path, message } => {
                write!(f, "invalid mtimedb {}: {message}", path.display())
            }
            Self::UnsafePath { path, reason } => {
                write!(f, "unsafe mtimedb path {}: {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for MtimeDbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidOptionName(_) | Self::InvalidState { .. } | Self::UnsafePath { .. } => {
                None
            }
        }
    }
}

#[derive(Debug)]
pub struct MtimeDb {
    root: PathBuf,
    path: PathBuf,
    status: MtimeDbLoadStatus,
    document: Map<String, Value>,
    resume: Option<ResumeState>,
    resume_backup: Option<ResumeState>,
    clean: Value,
}

impl MtimeDb {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, MtimeDbError> {
        let root = root
            .as_ref()
            .canonicalize()
            .map_err(|source| MtimeDbError::Io {
                path: root.as_ref().to_path_buf(),
                source,
            })?;
        let path = checked_path(&root, false)?;

        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::empty(root, path, MtimeDbLoadStatus::Missing));
            }
            Err(source) => return Err(MtimeDbError::Io { path, source }),
        };
        if bytes.is_empty() {
            return Ok(Self::empty(root, path, MtimeDbLoadStatus::Empty));
        }
        let (mut document, mut status) = match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(document)) => (document, MtimeDbLoadStatus::CurrentJson),
            Ok(_) => {
                return Ok(Self::empty(
                    root,
                    path,
                    MtimeDbLoadStatus::RecoveredCorrupt {
                        message: "JSON top level is not an object".into(),
                    },
                ));
            }
            Err(json_error) => {
                let pickle = match serde_pickle::value_from_slice(
                    &bytes,
                    serde_pickle::DeOptions::new().decode_strings(),
                ) {
                    Ok(pickle) => pickle,
                    Err(pickle_error) => {
                        return Ok(Self::empty(
                            root,
                            path,
                            MtimeDbLoadStatus::RecoveredCorrupt {
                                message: format!(
                                    "JSON decode failed ({json_error}); pickle decode failed ({pickle_error})"
                                ),
                            },
                        ));
                    }
                };
                let value = match pickle_to_json(pickle) {
                    Ok(value) => value,
                    Err(message) => {
                        return Ok(Self::empty(
                            root,
                            path,
                            MtimeDbLoadStatus::RecoveredCorrupt {
                                message: format!(
                                    "JSON decode failed ({json_error}); pickle conversion failed ({message})"
                                ),
                            },
                        ));
                    }
                };
                let Some(document) = value.as_object().cloned() else {
                    return Ok(Self::empty(
                        root,
                        path,
                        MtimeDbLoadStatus::RecoveredCorrupt {
                            message: "legacy pickle top level is not a dictionary".into(),
                        },
                    ));
                };
                (document, MtimeDbLoadStatus::LegacyPickle)
            }
        };
        let legacy_keys = migrate_legacy_keys(&mut document);
        if legacy_keys && status == MtimeDbLoadStatus::CurrentJson {
            status = MtimeDbLoadStatus::LegacyJson;
        }
        Ok(Self::from_document(root, path, status, document))
    }

    fn empty(root: PathBuf, path: PathBuf, status: MtimeDbLoadStatus) -> Self {
        let mut document = Map::new();
        document.insert("info".into(), Value::Object(Map::new()));
        document.insert("ldpath".into(), Value::Object(Map::new()));
        document.insert("starttime".into(), Value::Number(0.into()));
        document.insert("updates".into(), Value::Object(Map::new()));
        document.insert("version".into(), Value::String(String::new()));
        let mut db = Self {
            root,
            path,
            status,
            document,
            resume: None,
            resume_backup: None,
            clean: Value::Null,
        };
        db.clean = Value::Object(db.document());
        db
    }

    fn from_document(
        root: PathBuf,
        path: PathBuf,
        status: MtimeDbLoadStatus,
        mut document: Map<String, Value>,
    ) -> Self {
        let mut recovery = Vec::new();
        let resume = document.remove("resume").and_then(|value| {
            ResumeState::from_value(&value)
                .map_err(|message| recovery.push(format!("resume: {message}")))
                .ok()
        });
        let resume_backup = document.remove("resume_backup").and_then(|value| {
            ResumeState::from_value(&value)
                .map_err(|message| recovery.push(format!("resume_backup: {message}")))
                .ok()
        });

        for (key, default) in [
            ("info", Value::Object(Map::new())),
            ("ldpath", Value::Object(Map::new())),
            ("starttime", Value::Number(0.into())),
            ("updates", Value::Object(Map::new())),
            ("version", Value::String(String::new())),
        ] {
            document.entry(key).or_insert(default);
        }

        let status = if recovery.is_empty() {
            status
        } else {
            MtimeDbLoadStatus::RecoveredCorrupt {
                message: recovery.join("; "),
            }
        };
        let mut db = Self {
            root,
            path,
            status,
            document,
            resume,
            resume_backup,
            clean: Value::Null,
        };
        db.clean = Value::Object(db.document());
        db
    }

    /// The mtime `_global_updates` recorded for a profiles/updates file
    /// (`mtimedb["updates"][path]`), if any.
    pub fn update_mtime(&self, file: &str) -> Option<i64> {
        self.document
            .get("updates")?
            .as_object()?
            .get(file)?
            .as_i64()
    }

    /// Records processed profiles/updates files (`prev_mtimes.update`).
    pub fn record_update_mtimes(&mut self, entries: impl IntoIterator<Item = (String, i64)>) {
        let updates = self
            .document
            .entry("updates")
            .or_insert_with(|| Value::Object(Map::new()));
        if !updates.is_object() {
            *updates = Value::Object(Map::new());
        }
        if let Value::Object(map) = updates {
            for (file, mtime) in entries {
                map.insert(file, Value::from(mtime));
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load_status(&self) -> &MtimeDbLoadStatus {
        &self.status
    }

    pub fn resume(&self) -> Option<&ResumeState> {
        self.resume.as_ref()
    }

    pub fn resume_mut(&mut self) -> Option<&mut ResumeState> {
        self.resume.as_mut()
    }

    pub fn resume_backup(&self) -> Option<&ResumeState> {
        self.resume_backup.as_ref()
    }

    pub fn set_resume(&mut self, resume: ResumeState) {
        self.resume = Some(resume);
    }

    pub fn clear_resume(&mut self) {
        self.resume = None;
    }

    pub fn set_resume_backup(&mut self, resume: ResumeState) {
        self.resume_backup = Some(resume);
    }

    pub fn clear_resume_backup(&mut self) {
        self.resume_backup = None;
    }

    pub fn promote_resume_backup(&mut self) -> bool {
        if self.resume.is_some() {
            return false;
        }
        let Some(backup) = self.resume_backup.take() else {
            return false;
        };
        self.resume = Some(backup);
        true
    }

    pub fn commit(&mut self) -> Result<MtimeDbCommitStatus, MtimeDbError> {
        for resume in [self.resume.as_ref(), self.resume_backup.as_ref()]
            .into_iter()
            .flatten()
        {
            validate_resume_state(resume).map_err(|message| MtimeDbError::InvalidState {
                path: self.path.clone(),
                message,
            })?;
        }
        let current = Value::Object(self.document());
        if current == self.clean {
            return Ok(MtimeDbCommitStatus::Unchanged);
        }

        let mut written = current.as_object().cloned().unwrap();
        written.insert(
            "version".into(),
            Value::String(env!("CARGO_PKG_VERSION").into()),
        );
        let bytes =
            serde_json::to_vec_pretty(&Value::Object(written.clone())).map_err(|error| {
                MtimeDbError::InvalidState {
                    path: self.path.clone(),
                    message: error.to_string(),
                }
            })?;
        let path = checked_path(&self.root, true)?;
        write_atomic(&path, &bytes)?;

        self.document = written.clone();
        self.document.remove("resume");
        self.document.remove("resume_backup");
        self.clean = Value::Object(written);
        self.status = MtimeDbLoadStatus::CurrentJson;
        Ok(MtimeDbCommitStatus::Written)
    }

    fn document(&self) -> Map<String, Value> {
        let mut document = self.document.clone();
        if let Some(resume) = &self.resume {
            document.insert("resume".into(), resume.to_value());
        }
        if let Some(resume) = &self.resume_backup {
            document.insert("resume_backup".into(), resume.to_value());
        }
        document
    }
}

fn validate_resume_state(resume: &ResumeState) -> Result<(), String> {
    if resume.mergelist.is_empty() {
        return Err("resume mergelist is empty".into());
    }
    for task in &resume.mergelist {
        if task.root.to_str().is_none() {
            return Err(format!(
                "resume task root for {} is not valid UTF-8",
                task.cpv
            ));
        }
    }
    for (name, value) in &resume.options {
        if matches!(value, ResumeOptionValue::Float(value) if !value.is_finite()) {
            return Err(format!(
                "resume option {} contains a non-finite number",
                name.as_str()
            ));
        }
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), MtimeDbError> {
    let parent = path.parent().ok_or_else(|| MtimeDbError::InvalidState {
        path: path.to_path_buf(),
        message: "mtimedb path has no parent".into(),
    })?;
    let filename = path.file_name().unwrap().to_string_lossy();
    for _ in 0..1000 {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(
            ".{filename}.diverge-part-{}-{counter}",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o644);
        }
        let mut file = match options.open(&temporary) {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(MtimeDbError::Io {
                    path: temporary,
                    source,
                });
            }
        };

        let result = (|| {
            file.write_all(bytes)?;
            #[cfg(unix)]
            std::fs::set_permissions(
                &temporary,
                <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o644),
            )?;
            file.sync_all()?;
            std::fs::rename(&temporary, path)?;
            std::fs::File::open(parent)?.sync_all()
        })();
        if let Err(source) = result {
            let _ = std::fs::remove_file(&temporary);
            return Err(MtimeDbError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
        return Ok(());
    }

    Err(MtimeDbError::InvalidState {
        path: path.to_path_buf(),
        message: "could not allocate an atomic-write temporary file".into(),
    })
}

fn checked_path(root: &Path, create_parents: bool) -> Result<PathBuf, MtimeDbError> {
    let path = root.join(MTIMEDB_PATH);
    let mut parent = root.to_path_buf();
    for component in ["var", "cache", "edb"] {
        parent.push(component);
        match std::fs::symlink_metadata(&parent) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(MtimeDbError::UnsafePath {
                    path: parent,
                    reason: "parent is a symlink".into(),
                });
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(MtimeDbError::UnsafePath {
                    path: parent,
                    reason: "parent is not a directory".into(),
                });
            }
            Ok(_) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound && create_parents => {
                create_directory(&parent)?;
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(path);
            }
            Err(source) => {
                return Err(MtimeDbError::Io {
                    path: parent,
                    source,
                });
            }
        }
    }

    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(MtimeDbError::UnsafePath {
            path,
            reason: "file is a symlink".into(),
        }),
        Ok(metadata) if !metadata.is_file() => Err(MtimeDbError::UnsafePath {
            path,
            reason: "path is not a regular file".into(),
        }),
        Ok(_) => Ok(path),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(path),
        Err(source) => Err(MtimeDbError::Io { path, source }),
    }
}

fn create_directory(path: &Path) -> Result<(), MtimeDbError> {
    match std::fs::create_dir(path) {
        Ok(()) => {
            let parent = path.parent().unwrap();
            std::fs::File::open(parent)
                .and_then(|directory| directory.sync_all())
                .map_err(|source| MtimeDbError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
        }
        Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(source) => {
            return Err(MtimeDbError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|source| MtimeDbError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(MtimeDbError::UnsafePath {
            path: path.to_path_buf(),
            reason: "created parent is not a real directory".into(),
        });
    }
    Ok(())
}

fn migrate_legacy_keys(document: &mut Map<String, Value>) -> bool {
    let legacy = document.contains_key("old") || document.contains_key("cur");
    if let Some(updates) = document.remove("old") {
        document.insert("updates".into(), updates);
    }
    document.remove("cur");
    legacy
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
            .map_err(|_| "legacy pickle contains an integer outside JSON's supported range".into()),
        PickleValue::F64(value) => Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| "legacy pickle contains a non-finite float".into()),
        PickleValue::Bytes(value) => String::from_utf8(value)
            .map(Value::String)
            .map_err(|_| "legacy pickle contains non-UTF-8 bytes".into()),
        PickleValue::String(value) => Ok(Value::String(value)),
        PickleValue::List(values) | PickleValue::Tuple(values) => values
            .into_iter()
            .map(pickle_to_json)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        PickleValue::Dict(values) => values
            .into_iter()
            .map(|(key, value)| Ok((pickle_key_to_string(key)?, pickle_to_json(value)?)))
            .collect::<Result<Map<_, _>, String>>()
            .map(Value::Object),
        PickleValue::Set(_) | PickleValue::FrozenSet(_) => {
            Err("legacy pickle contains a set that JSON mtimedb cannot represent".into())
        }
    }
}

fn pickle_key_to_string(key: PickleKey) -> Result<String, String> {
    match key {
        PickleKey::String(value) => Ok(value),
        PickleKey::Bytes(value) => String::from_utf8(value)
            .map_err(|_| "legacy pickle contains a non-UTF-8 dictionary key".into()),
        _ => Err("legacy pickle contains a non-string dictionary key".into()),
    }
}
