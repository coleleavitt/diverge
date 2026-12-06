//! Portage tbz2 binary packages: a compressed image tar followed by XPAK
//! metadata and its length trailer.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::xpak::{XpakError, decodeint, encodeint};

pub(crate) const MAX_PACKAGE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_XPAK_BYTES: usize = 256 * 1024 * 1024;
const MAX_TAR_ENTRIES: usize = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tbz2Compression {
    None,
    Bzip2,
    Gzip,
    Lz4,
    Lzip,
    Lzop,
    Xz,
    Zstd,
}

impl Tbz2Compression {
    pub fn from_name(name: &str) -> Result<Self, Tbz2Error> {
        match name.trim().to_ascii_lowercase().as_str() {
            "" | "none" => Ok(Self::None),
            "bzip2" | "bz2" => Ok(Self::Bzip2),
            "gzip" | "gz" => Ok(Self::Gzip),
            "lz4" => Ok(Self::Lz4),
            "lzip" => Ok(Self::Lzip),
            "lzop" | "lzo" => Ok(Self::Lzop),
            "xz" => Ok(Self::Xz),
            "zstd" | "zst" => Ok(Self::Zstd),
            other => Err(Tbz2Error::UnsupportedCompression(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tbz2 {
    /// Lossy UTF-8 compatibility view of the byte-keyed XPAK metadata.
    pub metadata: BTreeMap<String, Vec<u8>>,
    pub image: Vec<u8>,
    raw_metadata: Option<BTreeMap<Vec<u8>, Vec<u8>>>,
    original_metadata: Option<BTreeMap<String, Vec<u8>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tbz2Error {
    Malformed(String),
    Xpak(XpakError),
    MetadataTooLarge,
    ExternalTool(String),
    PackageTooLarge,
    DecompressedTooLarge,
    UnsafePath(String),
    UnsupportedEntry(String),
    UnsupportedCompression(String),
}

impl fmt::Display for Tbz2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(message) => write!(f, "malformed tbz2: {message}"),
            Self::Xpak(error) => write!(f, "malformed tbz2 metadata: {error}"),
            Self::MetadataTooLarge => f.write_str("tbz2 XPAK metadata exceeds the format limit"),
            Self::ExternalTool(message) => write!(f, "tbz2 external tool failed: {message}"),
            Self::PackageTooLarge => f.write_str("tbz2 package exceeds the safety limit"),
            Self::DecompressedTooLarge => {
                f.write_str("decompressed tbz2 image exceeds the safety limit")
            }
            Self::UnsafePath(path) => write!(f, "unsafe tbz2 image path '{path}'"),
            Self::UnsupportedEntry(path) => {
                write!(f, "unsupported tbz2 image entry '{path}'")
            }
            Self::UnsupportedCompression(name) => {
                write!(f, "unsupported tbz2 compression '{name}'")
            }
        }
    }
}

impl std::error::Error for Tbz2Error {}

impl Tbz2 {
    pub fn new(metadata: BTreeMap<String, Vec<u8>>, image: Vec<u8>) -> Self {
        Self {
            metadata,
            image,
            raw_metadata: None,
            original_metadata: None,
        }
    }

    pub fn try_encode_with_compression(
        &self,
        compression: Tbz2Compression,
    ) -> Result<Vec<u8>, Tbz2Error> {
        validate_image_archive(&self.image, MAX_PACKAGE_BYTES)?;
        let image = run_compression_filter(
            compression,
            false,
            &self.image,
            MAX_PACKAGE_BYTES,
            Tbz2Error::PackageTooLarge,
        )?;
        let metadata =
            raw_xpak_mem_checked(&self.raw_metadata_for_encoding()).map_err(Tbz2Error::Xpak)?;
        if metadata.len() > MAX_XPAK_BYTES {
            return Err(Tbz2Error::MetadataTooLarge);
        }
        let metadata_len =
            u32::try_from(metadata.len()).map_err(|_| Tbz2Error::MetadataTooLarge)?;
        let total = image
            .len()
            .checked_add(metadata.len())
            .and_then(|length| length.checked_add(8))
            .ok_or(Tbz2Error::PackageTooLarge)?;
        if total as u64 > MAX_PACKAGE_BYTES {
            return Err(Tbz2Error::PackageTooLarge);
        }
        let mut package = Vec::with_capacity(total);
        package.extend_from_slice(&image);
        package.extend_from_slice(&metadata);
        package.extend_from_slice(&encodeint(metadata_len));
        package.extend_from_slice(b"STOP");
        Ok(package)
    }

    pub fn is_format(bytes: &[u8]) -> bool {
        bytes.len() >= 16
            && &bytes[bytes.len() - 16..bytes.len() - 8] == b"XPAKSTOP"
            && &bytes[bytes.len() - 4..] == b"STOP"
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Tbz2Error> {
        Self::decode_with_limit(bytes, MAX_PACKAGE_BYTES)
    }

    pub fn decode_with_limit(bytes: &[u8], image_limit: u64) -> Result<Self, Tbz2Error> {
        let image_limit = image_limit.min(MAX_PACKAGE_BYTES);
        let (image_end, raw_metadata) = split_raw_metadata(bytes)?;
        let metadata = lossy_metadata(&raw_metadata);
        let compressed = &bytes[..image_end];
        let compression = detect_compression(compressed);
        let image = run_compression_filter(
            compression,
            true,
            compressed,
            image_limit,
            Tbz2Error::DecompressedTooLarge,
        )?;
        validate_image_archive(&image, image_limit)?;
        Ok(Self {
            original_metadata: Some(metadata.clone()),
            metadata,
            image,
            raw_metadata: Some(raw_metadata),
        })
    }

    /// Reads only the XPAK trailer, without decompressing the image archive.
    pub fn metadata_from_bytes(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, Tbz2Error> {
        split_raw_metadata(bytes).map(|(_, metadata)| lossy_metadata(&metadata))
    }

    /// Returns exact XPAK metadata names without UTF-8 conversion.
    pub fn raw_metadata(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        self.raw_metadata_for_encoding()
    }

    /// Reads exact XPAK metadata names without decompressing the image archive.
    pub fn raw_metadata_from_bytes(bytes: &[u8]) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, Tbz2Error> {
        split_raw_metadata(bytes).map(|(_, metadata)| metadata)
    }

    /// Applies Portage-style metadata updates while preserving the compressed
    /// image bytes exactly. Empty values remove their metadata key.
    pub fn update_metadata(
        bytes: &[u8],
        updates: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Vec<u8>, Tbz2Error> {
        let (image_end, mut metadata) = split_raw_metadata(bytes)?;
        for (key, value) in updates {
            metadata.insert(key.as_bytes().to_vec(), value.clone());
        }
        metadata.retain(|_, value| !value.is_empty());
        let segment = raw_xpak_mem_checked(&metadata).map_err(Tbz2Error::Xpak)?;
        if segment.len() > MAX_XPAK_BYTES {
            return Err(Tbz2Error::MetadataTooLarge);
        }
        let segment_len = u32::try_from(segment.len()).map_err(|_| Tbz2Error::MetadataTooLarge)?;
        let total = image_end
            .checked_add(segment.len())
            .and_then(|length| length.checked_add(8))
            .ok_or(Tbz2Error::PackageTooLarge)?;
        if total as u64 > MAX_PACKAGE_BYTES {
            return Err(Tbz2Error::PackageTooLarge);
        }
        let mut updated = Vec::with_capacity(total);
        updated.extend_from_slice(&bytes[..image_end]);
        updated.extend_from_slice(&segment);
        updated.extend_from_slice(&encodeint(segment_len));
        updated.extend_from_slice(b"STOP");
        Ok(updated)
    }

    fn raw_metadata_for_encoding(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let (Some(raw), Some(original)) = (&self.raw_metadata, &self.original_metadata) else {
            return self
                .metadata
                .iter()
                .map(|(name, value)| (name.as_bytes().to_vec(), value.clone()))
                .collect();
        };
        if &self.metadata == original {
            return raw.clone();
        }

        let mut merged = raw.clone();
        let valid_names = raw
            .keys()
            .filter_map(|name| {
                std::str::from_utf8(name)
                    .ok()
                    .map(|text| (name.clone(), text.to_string()))
            })
            .collect::<Vec<_>>();
        for (raw_name, text_name) in valid_names {
            match (original.get(&text_name), self.metadata.get(&text_name)) {
                (_, None) => {
                    merged.remove(&raw_name);
                }
                (Some(original), Some(current)) if original != current => {
                    merged.insert(raw_name, current.clone());
                }
                _ => {}
            }
        }
        for (name, value) in &self.metadata {
            let raw_name = name.as_bytes().to_vec();
            if original.get(name) != Some(value) {
                merged.insert(raw_name, value.clone());
            }
        }
        merged
    }
}

fn split_raw_metadata(bytes: &[u8]) -> Result<(usize, BTreeMap<Vec<u8>, Vec<u8>>), Tbz2Error> {
    if bytes.len() as u64 > MAX_PACKAGE_BYTES {
        return Err(Tbz2Error::PackageTooLarge);
    }
    if bytes.len() < 32 || &bytes[bytes.len() - 4..] != b"STOP" {
        return Err(Tbz2Error::Malformed("missing XPAK trailer".to_string()));
    }
    let metadata_len = decodeint(&bytes[bytes.len() - 8..bytes.len() - 4])
        .ok_or_else(|| Tbz2Error::Malformed("truncated XPAK length".to_string()))?
        as usize;
    if metadata_len > MAX_XPAK_BYTES {
        return Err(Tbz2Error::MetadataTooLarge);
    }
    let trailer_len = metadata_len
        .checked_add(8)
        .ok_or(Tbz2Error::MetadataTooLarge)?;
    let image_end = bytes
        .len()
        .checked_sub(trailer_len)
        .ok_or_else(|| Tbz2Error::Malformed("invalid XPAK length".to_string()))?;
    let metadata = raw_xpak_parse(&bytes[image_end..bytes.len() - 8]).map_err(Tbz2Error::Xpak)?;
    Ok((image_end, metadata))
}

fn lossy_metadata(raw: &BTreeMap<Vec<u8>, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
    raw.iter()
        .map(|(name, value)| (String::from_utf8_lossy(name).into_owned(), value.clone()))
        .collect()
}

fn raw_xpak_mem_checked(metadata: &BTreeMap<Vec<u8>, Vec<u8>>) -> Result<Vec<u8>, XpakError> {
    let mut index = Vec::new();
    let mut data = Vec::new();
    let mut data_offset = 0u32;
    for (name, value) in metadata {
        let name_len = u32::try_from(name.len()).map_err(|_| XpakError::TooLarge)?;
        let value_len = u32::try_from(value.len()).map_err(|_| XpakError::TooLarge)?;
        let next_offset = data_offset
            .checked_add(value_len)
            .ok_or(XpakError::TooLarge)?;
        index.extend_from_slice(&encodeint(name_len));
        index.extend_from_slice(name);
        index.extend_from_slice(&encodeint(data_offset));
        index.extend_from_slice(&encodeint(value_len));
        data.extend_from_slice(value);
        data_offset = next_offset;
    }
    let index_len = u32::try_from(index.len()).map_err(|_| XpakError::TooLarge)?;
    let data_len = u32::try_from(data.len()).map_err(|_| XpakError::TooLarge)?;
    let mut segment = Vec::with_capacity(24 + index.len() + data.len());
    segment.extend_from_slice(b"XPAKPACK");
    segment.extend_from_slice(&encodeint(index_len));
    segment.extend_from_slice(&encodeint(data_len));
    segment.extend_from_slice(&index);
    segment.extend_from_slice(&data);
    segment.extend_from_slice(b"XPAKSTOP");
    Ok(segment)
}

fn raw_xpak_parse(segment: &[u8]) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, XpakError> {
    if !segment.starts_with(b"XPAKPACK") || !segment.ends_with(b"XPAKSTOP") {
        return Err(XpakError::BadMagic);
    }
    if segment.len() < 24 {
        return Err(XpakError::Truncated);
    }
    let index_len = decodeint(&segment[8..12]).ok_or(XpakError::Truncated)? as usize;
    let data_len = decodeint(&segment[12..16]).ok_or(XpakError::Truncated)? as usize;
    let data_start = 16usize.checked_add(index_len).ok_or(XpakError::Truncated)?;
    let data_end = data_start
        .checked_add(data_len)
        .ok_or(XpakError::Truncated)?;
    let segment_end = data_end.checked_add(8).ok_or(XpakError::Truncated)?;
    if segment_end != segment.len() {
        return Err(XpakError::Truncated);
    }
    let index = &segment[16..data_start];
    let data = &segment[data_start..data_end];
    let mut metadata = BTreeMap::new();
    let mut position = 0usize;
    let mut expected_offset = 0usize;
    while position < index.len() {
        let name_len_end = position.checked_add(4).ok_or(XpakError::Truncated)?;
        let name_len = decodeint(
            index
                .get(position..name_len_end)
                .ok_or(XpakError::Truncated)?,
        )
        .ok_or(XpakError::Truncated)? as usize;
        position = name_len_end;
        let name_end = position.checked_add(name_len).ok_or(XpakError::Truncated)?;
        let name = index
            .get(position..name_end)
            .ok_or(XpakError::Truncated)?
            .to_vec();
        position = name_end;
        let offset_end = position.checked_add(4).ok_or(XpakError::Truncated)?;
        let offset = decodeint(
            index
                .get(position..offset_end)
                .ok_or(XpakError::Truncated)?,
        )
        .ok_or(XpakError::Truncated)? as usize;
        position = offset_end;
        let size_end = position.checked_add(4).ok_or(XpakError::Truncated)?;
        let size = decodeint(index.get(position..size_end).ok_or(XpakError::Truncated)?)
            .ok_or(XpakError::Truncated)? as usize;
        position = size_end;
        if offset != expected_offset {
            return Err(XpakError::MalformedIndex);
        }
        let value_end = offset.checked_add(size).ok_or(XpakError::Truncated)?;
        let value = data
            .get(offset..value_end)
            .ok_or(XpakError::Truncated)?
            .to_vec();
        if metadata.insert(name.clone(), value).is_some() {
            return Err(XpakError::DuplicateName(
                String::from_utf8_lossy(&name).into_owned(),
            ));
        }
        expected_offset = value_end;
    }
    if expected_offset != data.len() {
        return Err(XpakError::MalformedIndex);
    }
    Ok(metadata)
}

fn detect_compression(bytes: &[u8]) -> Tbz2Compression {
    if bytes.starts_with(b"BZh") {
        Tbz2Compression::Bzip2
    } else if bytes.starts_with(&[0x1f, 0x8b]) {
        Tbz2Compression::Gzip
    } else if bytes.starts_with(&[0x04, 0x22, 0x4d, 0x18])
        || bytes.starts_with(&[0x02, 0x21, 0x4c, 0x18])
    {
        Tbz2Compression::Lz4
    } else if bytes.starts_with(b"LZIP") {
        Tbz2Compression::Lzip
    } else if bytes.starts_with(&[0x89, b'L', b'Z', b'O', 0x00, 0x0d, 0x0a, 0x1a, 0x0a]) {
        Tbz2Compression::Lzop
    } else if bytes.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]) {
        Tbz2Compression::Xz
    } else if bytes.len() >= 4
        && (0x22..=0x28).contains(&bytes[0])
        && bytes[1..4] == [0xb5, 0x2f, 0xfd]
    {
        Tbz2Compression::Zstd
    } else {
        Tbz2Compression::None
    }
}

fn run_compression_filter(
    compression: Tbz2Compression,
    decompress: bool,
    input: &[u8],
    limit: u64,
    too_large: Tbz2Error,
) -> Result<Vec<u8>, Tbz2Error> {
    let command: Option<(&str, &[&str])> = match (compression, decompress) {
        (Tbz2Compression::None, _) => None,
        (Tbz2Compression::Bzip2, false) => Some(("bzip2", &["-9", "-c"])),
        (Tbz2Compression::Bzip2, true) => Some(("bzip2", &["-d", "-c"])),
        (Tbz2Compression::Gzip, false) => Some(("gzip", &["-n", "-c"])),
        (Tbz2Compression::Gzip, true) => Some(("gzip", &["-d", "-c"])),
        (Tbz2Compression::Lz4, false) => Some(("lz4", &["-q", "-c"])),
        (Tbz2Compression::Lz4, true) => Some(("lz4", &["-q", "-d", "-c"])),
        (Tbz2Compression::Lzip, false) => Some(("lzip", &["-c"])),
        (Tbz2Compression::Lzip, true) => Some(("lzip", &["-d", "-c"])),
        (Tbz2Compression::Lzop, false) => Some(("lzop", &["-c"])),
        (Tbz2Compression::Lzop, true) => Some(("lzop", &["-d", "-c"])),
        (Tbz2Compression::Xz, false) => Some(("xz", &["-T1", "-q", "-c"])),
        (Tbz2Compression::Xz, true) => Some(("xz", &["-T1", "-q", "-d", "-c"])),
        (Tbz2Compression::Zstd, false) => Some(("zstd", &["-T1", "-q", "-c"])),
        (Tbz2Compression::Zstd, true) => Some(("zstd", &["-T1", "-q", "-d", "-c", "--long=31"])),
    };
    let Some((program, arguments)) = command else {
        if input.len() as u64 > limit {
            return Err(too_large);
        }
        return Ok(input.to_vec());
    };
    run_filter(program, arguments, input, limit, too_large)
}

pub(crate) fn validate_image_archive(bytes: &[u8], image_limit: u64) -> Result<(), Tbz2Error> {
    let mut archive = tar::Archive::new(Cursor::new(bytes));
    let entries = archive
        .entries()
        .map_err(|err| Tbz2Error::Malformed(format!("image tar: {err}")))?;
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let mut symlinks = HashSet::new();
    let mut logical_size = 0u64;
    for entry in entries {
        if paths.len() == MAX_TAR_ENTRIES {
            return Err(Tbz2Error::Malformed(
                "image tar has too many entries".to_string(),
            ));
        }
        let entry = entry.map_err(|err| Tbz2Error::Malformed(format!("image tar: {err}")))?;
        let raw_path = entry
            .path()
            .map_err(|err| Tbz2Error::UnsafePath(err.to_string()))?;
        let path = normalize_tar_path(&raw_path)?;
        let kind = entry.header().entry_type();
        if path.as_os_str().is_empty() && !kind.is_dir() {
            return Err(Tbz2Error::UnsafePath(raw_path.display().to_string()));
        }
        if seen.contains(&path) {
            return Err(Tbz2Error::UnsafePath(format!(
                "duplicate {}",
                raw_path.display()
            )));
        }
        if kind.is_symlink() {
            symlinks.insert(path.clone());
        } else if kind.is_hard_link() {
            let target = entry
                .link_name()
                .map_err(|err| Tbz2Error::UnsafePath(err.to_string()))?
                .ok_or_else(|| Tbz2Error::UnsafePath(raw_path.display().to_string()))?;
            let target = normalize_tar_path(&target)?;
            if !seen.contains(&target) {
                return Err(Tbz2Error::UnsafePath(format!(
                    "{} -> {}",
                    raw_path.display(),
                    target.display()
                )));
            }
        } else if !kind.is_file()
            && !kind.is_dir()
            && !kind.is_fifo()
            && !kind.is_character_special()
            && !kind.is_block_special()
        {
            return Err(Tbz2Error::UnsupportedEntry(raw_path.display().to_string()));
        }
        logical_size = logical_size
            .checked_add(entry.size())
            .ok_or(Tbz2Error::DecompressedTooLarge)?;
        if logical_size > image_limit {
            return Err(Tbz2Error::DecompressedTooLarge);
        }
        seen.insert(path.clone());
        paths.push(path);
    }
    for path in paths {
        if path
            .ancestors()
            .skip(1)
            .any(|ancestor| symlinks.contains(ancestor))
        {
            return Err(Tbz2Error::UnsafePath(format!(
                "{} descends through a symlink",
                path.display()
            )));
        }
    }
    Ok(())
}

fn normalize_tar_path(path: &Path) -> Result<PathBuf, Tbz2Error> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(component) => normalized.push(component),
            _ => return Err(Tbz2Error::UnsafePath(path.display().to_string())),
        }
    }
    Ok(normalized)
}

fn run_filter(
    program: &str,
    arguments: &[&str],
    input: &[u8],
    limit: u64,
    too_large: Tbz2Error,
) -> Result<Vec<u8>, Tbz2Error> {
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| Tbz2Error::ExternalTool(format!("{program}: {err}")))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (output, read_result, write_result, status) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let mut output = Vec::new();
        let read_result = (&mut stdout).take(limit + 1).read_to_end(&mut output);
        if output.len() as u64 > limit {
            let _ = child.kill();
        }
        let status = child.wait();
        (output, read_result, writer.join().unwrap(), status)
    });
    if output.len() as u64 > limit {
        return Err(too_large);
    }
    read_result.map_err(|err| Tbz2Error::ExternalTool(format!("{program}: {err}")))?;
    write_result.map_err(|err| Tbz2Error::ExternalTool(format!("{program}: {err}")))?;
    let status = status.map_err(|err| Tbz2Error::ExternalTool(format!("{program}: {err}")))?;
    if !status.success() {
        return Err(Tbz2Error::ExternalTool(format!(
            "{program} exited with {status}"
        )));
    }
    Ok(output)
}
