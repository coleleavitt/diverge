//! Manifest parsing and checksum verification, ported from Portage.
//!
//! A Manifest2 file has one entry per line:
//! `TYPE filename size HASH1 value1 HASH2 value2 ...` where `TYPE` is one of
//! `AUX`, `MISC`, `DIST`, `EBUILD`. This module parses those lines and verifies
//! a file's bytes against the recorded size and digests.
//!
//! Reference:
//! - `research/portage/lib/portage/manifest.py`
//! - `research/portage/lib/portage/checksum.py`
//! - `research/portage/lib/portage/tests/util/test_checksum.py`

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use blake2::Blake2b512;
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use whirlpool::Whirlpool;

/// Computes a lowercase hex digest of `data` for a Manifest hash name.
/// Supported names mirror Portage's `checksum` identifiers; unknown names
/// return `None`.
pub fn checksum_str(data: &[u8], algo: &str) -> Option<String> {
    match algo.to_ascii_uppercase().as_str() {
        "MD5" => Some(hex_digest(&Md5::digest(data))),
        "SHA1" => Some(hex_digest(&Sha1::digest(data))),
        "SHA256" => Some(hex_digest(&Sha256::digest(data))),
        "SHA512" => Some(hex_digest(&Sha512::digest(data))),
        "BLAKE2B" => Some(hex_digest(&Blake2b512::digest(data))),
        "WHIRLPOOL" => Some(hex_digest(&Whirlpool::digest(data))),
        _ => None,
    }
}

/// Computes a Manifest digest from a file using bounded memory.
pub fn checksum_file(path: impl AsRef<Path>, algo: &str) -> io::Result<Option<String>> {
    let file = std::fs::File::open(path)?;
    match algo.to_ascii_uppercase().as_str() {
        "MD5" => digest_reader::<Md5>(file).map(Some),
        "SHA1" => digest_reader::<Sha1>(file).map(Some),
        "SHA256" => digest_reader::<Sha256>(file).map(Some),
        "SHA512" => digest_reader::<Sha512>(file).map(Some),
        "BLAKE2B" => digest_reader::<Blake2b512>(file).map(Some),
        "WHIRLPOOL" => digest_reader::<Whirlpool>(file).map(Some),
        _ => Ok(None),
    }
}

fn digest_reader<D>(mut reader: impl Read) -> io::Result<String>
where
    D: Digest + Default,
{
    let mut digest = D::default();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(hex_digest(&digest.finalize()))
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut value = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        value.push_str(&format!("{byte:02x}"));
    }
    value
}

/// The entry kind in the first column of a Manifest line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestType {
    Aux,
    Misc,
    Dist,
    Ebuild,
}

impl ManifestType {
    fn parse(token: &str) -> Option<Self> {
        match token {
            "AUX" => Some(Self::Aux),
            "MISC" => Some(Self::Misc),
            "DIST" => Some(Self::Dist),
            "EBUILD" => Some(Self::Ebuild),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Aux => "AUX",
            Self::Misc => "MISC",
            Self::Dist => "DIST",
            Self::Ebuild => "EBUILD",
        }
    }
}

/// One parsed Manifest entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    pub kind: ManifestType,
    pub name: String,
    pub size: u64,
    /// Hash name (uppercase) -> recorded hex digest, in file order.
    pub hashes: BTreeMap<String, String>,
}

/// Error raised when parsing or verifying a Manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// A line did not match the `TYPE name size hash...` grammar.
    MalformedLine(String),
    /// A hash column list had an odd length (missing a value).
    UnpairedHash(String),
    /// The requested file is not present in the Manifest.
    UnknownFile(String),
    /// The file's size did not match the recorded size.
    SizeMismatch {
        name: String,
        expected: u64,
        actual: u64,
    },
    /// A digest did not match the recorded value.
    DigestMismatch { name: String, algo: String },
    /// No usable (recognized) hash was recorded for the file.
    NoUsableHash(String),
    /// A filesystem-backed manifest path escaped its package directory.
    UnsafePath(String),
    /// An I/O error while reading a file to add.
    Io(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedLine(line) => write!(f, "malformed manifest line: '{line}'"),
            Self::UnpairedHash(line) => write!(f, "unpaired hash in manifest line: '{line}'"),
            Self::UnknownFile(name) => write!(f, "file not in manifest: '{name}'"),
            Self::SizeMismatch {
                name,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "size mismatch for '{name}': expected {expected}, got {actual}"
                )
            }
            Self::DigestMismatch { name, algo } => {
                write!(f, "{algo} digest mismatch for '{name}'")
            }
            Self::NoUsableHash(name) => write!(f, "no usable hash for '{name}'"),
            Self::UnsafePath(path) => write!(f, "unsafe manifest path: '{path}'"),
            Self::Io(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ManifestError {}

/// A parsed Manifest: entries keyed by `(type, name)` preserving file order.
#[derive(Debug, Clone, Default)]
pub struct Manifest {
    entries: Vec<ManifestEntry>,
    package_dir: Option<PathBuf>,
    required_hashes: Vec<String>,
}

impl Manifest {
    /// Parses Manifest text. Blank lines are skipped; unknown leading tokens
    /// cause a [`ManifestError::MalformedLine`].
    pub fn parse(content: &str) -> Result<Self, ManifestError> {
        let mut entries = Vec::new();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            entries.push(parse_entry(line)?);
        }
        Ok(Self {
            entries,
            package_dir: None,
            required_hashes: Vec::new(),
        })
    }

    /// Creates an initially empty Manifest backed by a package directory.
    pub fn for_package_dir<I, S>(
        package_dir: impl AsRef<Path>,
        required_hashes: I,
    ) -> Result<Self, ManifestError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let package_dir = package_dir.as_ref().canonicalize().map_err(|error| {
            ManifestError::Io(format!("{}: {error}", package_dir.as_ref().display()))
        })?;
        let mut hashes = Vec::new();
        for hash in required_hashes {
            let hash = hash.as_ref().to_ascii_uppercase();
            if checksum_str(b"", &hash).is_none() {
                return Err(ManifestError::NoUsableHash(hash));
            }
            if !hashes.contains(&hash) {
                hashes.push(hash);
            }
        }
        if hashes.is_empty() {
            return Err(ManifestError::NoUsableHash("required hashes".to_string()));
        }
        Ok(Self {
            entries: Vec::new(),
            package_dir: Some(package_dir),
            required_hashes: hashes,
        })
    }

    /// Adds a package file and computes every configured required digest.
    pub fn add_file(
        &mut self,
        kind: ManifestType,
        relative_path: impl AsRef<Path>,
    ) -> Result<(), ManifestError> {
        let relative_path = relative_path.as_ref();
        if relative_path.as_os_str().is_empty()
            || relative_path.is_absolute()
            || relative_path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(ManifestError::UnsafePath(
                relative_path.to_string_lossy().into_owned(),
            ));
        }
        let package_dir = self
            .package_dir
            .as_ref()
            .ok_or_else(|| ManifestError::Io("manifest has no package directory".to_string()))?;
        let path = package_dir.join(relative_path);
        let canonical = path
            .canonicalize()
            .map_err(|error| ManifestError::Io(format!("{}: {error}", path.display())))?;
        if !canonical.starts_with(package_dir) || !canonical.is_file() {
            return Err(ManifestError::UnsafePath(
                relative_path.to_string_lossy().into_owned(),
            ));
        }
        let size = std::fs::metadata(&canonical)
            .map_err(|error| ManifestError::Io(format!("{}: {error}", canonical.display())))?
            .len();
        let name_path = if kind == ManifestType::Aux {
            relative_path.strip_prefix("files").map_err(|_| {
                ManifestError::UnsafePath(relative_path.to_string_lossy().into_owned())
            })?
        } else {
            relative_path
        };
        if name_path.as_os_str().is_empty() {
            return Err(ManifestError::UnsafePath(
                relative_path.to_string_lossy().into_owned(),
            ));
        }
        let name = name_path.to_string_lossy().into_owned();
        let hashes = self
            .required_hashes
            .iter()
            .map(|hash| {
                let digest = checksum_file(&canonical, hash)
                    .map_err(|error| {
                        ManifestError::Io(format!("{}: {error}", canonical.display()))
                    })?
                    .ok_or_else(|| ManifestError::NoUsableHash(hash.clone()))?;
                Ok((hash.clone(), digest))
            })
            .collect::<Result<_, ManifestError>>()?;
        let entry = ManifestEntry {
            kind,
            name: name.clone(),
            size,
            hashes,
        };
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|entry| entry.kind == kind && entry.name == name)
        {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
        Ok(())
    }

    /// Returns one recorded digest by exact type, name, and algorithm.
    pub fn file_hash(
        &self,
        kind: ManifestType,
        name: &str,
        algorithm: &str,
    ) -> Result<&str, ManifestError> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.kind == kind && entry.name == name)
            .ok_or_else(|| ManifestError::UnknownFile(name.to_string()))?;
        entry
            .hashes
            .get(&algorithm.to_ascii_uppercase())
            .map(String::as_str)
            .ok_or_else(|| ManifestError::NoUsableHash(algorithm.to_string()))
    }

    /// Looks up an entry by file name (ignoring type).
    pub fn entry(&self, name: &str) -> Option<&ManifestEntry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// All entries of a given type.
    pub fn entries_of(&self, kind: ManifestType) -> Vec<&ManifestEntry> {
        self.entries.iter().filter(|e| e.kind == kind).collect()
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Verifies `data` against the recorded size and every recognized digest
    /// for `name`. Unknown hash algorithms in the Manifest are skipped, but at
    /// least one recognized hash must match (mirrors Portage requiring a usable
    /// hash). Returns `Ok(())` on success.
    pub fn verify(&self, name: &str, data: &[u8]) -> Result<(), ManifestError> {
        let entry = self
            .entry(name)
            .ok_or_else(|| ManifestError::UnknownFile(name.to_string()))?;

        let actual_size = data.len() as u64;
        if actual_size != entry.size {
            return Err(ManifestError::SizeMismatch {
                name: name.to_string(),
                expected: entry.size,
                actual: actual_size,
            });
        }

        let mut checked_any = false;
        for (algo, expected) in &entry.hashes {
            let Some(actual) = checksum_str(data, algo) else {
                continue; // Unknown algorithm: skip, like Portage's filter.
            };
            checked_any = true;
            if &actual != expected {
                return Err(ManifestError::DigestMismatch {
                    name: name.to_string(),
                    algo: algo.clone(),
                });
            }
        }

        if checked_any {
            Ok(())
        } else {
            Err(ManifestError::NoUsableHash(name.to_string()))
        }
    }

    /// Verifies a regular file against its recorded size and digests without
    /// loading the file into memory.
    pub fn verify_file(&self, name: &str, path: impl AsRef<Path>) -> Result<(), ManifestError> {
        let entry = self
            .entry(name)
            .ok_or_else(|| ManifestError::UnknownFile(name.to_string()))?;
        verify_file_entry(entry, name, path.as_ref())
    }

    /// Verifies the exact `DIST` entry even when another Manifest type has the
    /// same name.
    pub fn verify_distfile(&self, name: &str, path: impl AsRef<Path>) -> Result<(), ManifestError> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.kind == ManifestType::Dist && entry.name == name)
            .ok_or_else(|| ManifestError::UnknownFile(name.to_string()))?;
        verify_file_entry(entry, name, path.as_ref())
    }

    /// Renders the Manifest back to its canonical text form (entries in order).
    pub fn render(&self) -> String {
        let mut out = String::new();
        for entry in &self.entries {
            out.push_str(entry.kind.as_str());
            out.push(' ');
            out.push_str(&entry.name);
            out.push(' ');
            out.push_str(&entry.size.to_string());
            for (algo, value) in &entry.hashes {
                out.push_str(&format!(" {algo} {value}"));
            }
            out.push('\n');
        }
        out
    }
}

fn verify_file_entry(entry: &ManifestEntry, name: &str, path: &Path) -> Result<(), ManifestError> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| ManifestError::Io(format!("{}: {error}", path.display())))?;
    if !metadata.file_type().is_file() {
        return Err(ManifestError::UnsafePath(path.display().to_string()));
    }
    if metadata.len() != entry.size {
        return Err(ManifestError::SizeMismatch {
            name: name.to_string(),
            expected: entry.size,
            actual: metadata.len(),
        });
    }

    let mut checked_any = false;
    for (algorithm, expected) in &entry.hashes {
        let Some(actual) = checksum_file(path, algorithm)
            .map_err(|error| ManifestError::Io(format!("{}: {error}", path.display())))?
        else {
            continue;
        };
        checked_any = true;
        if &actual != expected {
            return Err(ManifestError::DigestMismatch {
                name: name.to_string(),
                algo: algorithm.clone(),
            });
        }
    }
    if checked_any {
        Ok(())
    } else {
        Err(ManifestError::NoUsableHash(name.to_string()))
    }
}

fn parse_entry(line: &str) -> Result<ManifestEntry, ManifestError> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 3 {
        return Err(ManifestError::MalformedLine(line.to_string()));
    }
    let kind = ManifestType::parse(tokens[0])
        .ok_or_else(|| ManifestError::MalformedLine(line.to_string()))?;
    let name = tokens[1].to_string();
    let size: u64 = tokens[2]
        .parse()
        .map_err(|_| ManifestError::MalformedLine(line.to_string()))?;

    let (hash_pairs, remainder) = tokens[3..].as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(ManifestError::UnpairedHash(line.to_string()));
    }
    let mut hashes = BTreeMap::new();
    for [algo, value] in hash_pairs {
        hashes.insert(algo.to_ascii_uppercase(), value.to_string());
    }
    Ok(ManifestEntry {
        kind,
        name,
        size,
        hashes,
    })
}
