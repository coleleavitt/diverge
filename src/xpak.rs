//! XPAK binary-package metadata segment, ported from Portage's `xpak.py`.
//!
//! An XPAK segment stores a package's metadata files (`SLOT`, `USE`, `DEPEND`,
//! ...) appended after the tarball in a `.tbz2`/`.xpak`. The format is:
//!
//! ```text
//! "XPAKPACK" <u32 index_len> <u32 data_len> <index> <data> "XPAKSTOP"
//! index := repeated [ <u32 name_len> <name> <u32 data_offset> <u32 data_len> ]
//! ```
//!
//! All integers are 4-byte big-endian. This module ports `encodeint`/
//! `decodeint`, `xpak_mem` (build), and `xsplit_mem`/`getindex` (parse).
//!
//! Reference: `research/portage/lib/portage/xpak.py`,
//! `research/portage/lib/portage/tests/xpak/test_decodeint.py`

use std::collections::BTreeMap;

/// Port of `encodeint`: a u32 as 4 big-endian bytes.
pub fn encodeint(value: u32) -> [u8; 4] {
    value.to_be_bytes()
}

/// Port of `decodeint`: 4 big-endian bytes to a u32. Returns `None` if fewer
/// than 4 bytes are available.
pub fn decodeint(bytes: &[u8]) -> Option<u32> {
    let arr: [u8; 4] = bytes.get(0..4)?.try_into().ok()?;
    Some(u32::from_be_bytes(arr))
}

const MAGIC_START: &[u8] = b"XPAKPACK";
const MAGIC_STOP: &[u8] = b"XPAKSTOP";

/// Error raised when parsing an XPAK segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XpakError {
    /// The segment did not start with `XPAKPACK` or end with `XPAKSTOP`.
    BadMagic,
    /// The segment was truncated relative to its declared lengths.
    Truncated,
    /// An index or data field exceeds XPAK's 32-bit limits.
    TooLarge,
    /// A metadata name is not valid UTF-8.
    InvalidName,
    /// More than one index entry used the same metadata name.
    DuplicateName(String),
    /// Index entries do not describe the data segment in order.
    MalformedIndex,
}

impl std::fmt::Display for XpakError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadMagic => f.write_str("invalid XPAK magic"),
            Self::Truncated => f.write_str("truncated XPAK segment"),
            Self::TooLarge => f.write_str("XPAK segment exceeds the format limit"),
            Self::InvalidName => f.write_str("XPAK metadata name is not valid UTF-8"),
            Self::DuplicateName(name) => write!(f, "duplicate XPAK metadata name '{name}'"),
            Self::MalformedIndex => f.write_str("malformed XPAK index"),
        }
    }
}

impl std::error::Error for XpakError {}

/// Port of `xpak_mem`: builds an XPAK segment from a name -> bytes map. Entries
/// are emitted in sorted key order for determinism.
pub fn xpak_mem(data: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    xpak_mem_checked(data).expect("XPAK metadata exceeds the format limit")
}

pub fn xpak_mem_checked(data: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, XpakError> {
    let mut index = Vec::new();
    let mut blob = Vec::new();
    let mut data_pos: u32 = 0;

    for (name, value) in data {
        let name_bytes = name.as_bytes();
        let name_len = u32::try_from(name_bytes.len()).map_err(|_| XpakError::TooLarge)?;
        let size = u32::try_from(value.len()).map_err(|_| XpakError::TooLarge)?;
        let next_data_pos = data_pos.checked_add(size).ok_or(XpakError::TooLarge)?;
        index.extend_from_slice(&encodeint(name_len));
        index.extend_from_slice(name_bytes);
        index.extend_from_slice(&encodeint(data_pos));
        index.extend_from_slice(&encodeint(size));
        blob.extend_from_slice(value);
        data_pos = next_data_pos;
    }

    let index_len = u32::try_from(index.len()).map_err(|_| XpakError::TooLarge)?;
    let data_len = u32::try_from(blob.len()).map_err(|_| XpakError::TooLarge)?;

    let mut out = Vec::new();
    out.extend_from_slice(MAGIC_START);
    out.extend_from_slice(&encodeint(index_len));
    out.extend_from_slice(&encodeint(data_len));
    out.extend_from_slice(&index);
    out.extend_from_slice(&blob);
    out.extend_from_slice(MAGIC_STOP);
    Ok(out)
}

/// Port of `xsplit_mem` + `getindex`: parses an XPAK segment into a name ->
/// bytes map.
pub fn xpak_parse(segment: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, XpakError> {
    if !segment.starts_with(MAGIC_START) || !segment.ends_with(MAGIC_STOP) {
        return Err(XpakError::BadMagic);
    }
    if segment.len() < 24 {
        return Err(XpakError::Truncated);
    }
    let index_len = decodeint(&segment[8..12]).ok_or(XpakError::Truncated)? as usize;
    let data_len = decodeint(&segment[12..16]).ok_or(XpakError::Truncated)? as usize;

    let index_start = 16usize;
    let data_start = index_start
        .checked_add(index_len)
        .ok_or(XpakError::Truncated)?;
    let data_end = data_start
        .checked_add(data_len)
        .ok_or(XpakError::Truncated)?;
    let segment_end = data_end
        .checked_add(MAGIC_STOP.len())
        .ok_or(XpakError::Truncated)?;
    if segment_end != segment.len() {
        return Err(XpakError::Truncated);
    }

    let index = &segment[index_start..data_start];
    let data = &segment[data_start..data_end];

    let mut result = BTreeMap::new();
    let mut pos = 0usize;
    let mut expected_offset = 0usize;
    while pos < index.len() {
        let length_end = pos.checked_add(4).ok_or(XpakError::Truncated)?;
        let name_len = decodeint(index.get(pos..length_end).ok_or(XpakError::Truncated)?)
            .ok_or(XpakError::Truncated)? as usize;
        pos = length_end;
        let name_end = pos.checked_add(name_len).ok_or(XpakError::Truncated)?;
        let name_bytes = index.get(pos..name_end).ok_or(XpakError::Truncated)?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| XpakError::InvalidName)?
            .to_string();
        pos = name_end;
        let offset_end = pos.checked_add(4).ok_or(XpakError::Truncated)?;
        let offset = decodeint(index.get(pos..offset_end).ok_or(XpakError::Truncated)?)
            .ok_or(XpakError::Truncated)? as usize;
        pos = offset_end;
        let size_end = pos.checked_add(4).ok_or(XpakError::Truncated)?;
        let size = decodeint(index.get(pos..size_end).ok_or(XpakError::Truncated)?)
            .ok_or(XpakError::Truncated)? as usize;
        pos = size_end;
        if offset != expected_offset {
            return Err(XpakError::MalformedIndex);
        }
        let value_end = offset.checked_add(size).ok_or(XpakError::Truncated)?;
        let value = data.get(offset..value_end).ok_or(XpakError::Truncated)?;
        if result.insert(name.clone(), value.to_vec()).is_some() {
            return Err(XpakError::DuplicateName(name));
        }
        expected_offset = value_end;
    }
    if expected_offset != data.len() {
        return Err(XpakError::MalformedIndex);
    }
    Ok(result)
}
