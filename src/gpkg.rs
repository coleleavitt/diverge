//! Gentoo `gpkg-1` binary package containers (GLEP 78).
//!
//! The outer container is always an uncompressed tar. Its metadata and image
//! tar members may use any compression format supported by Portage.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::ops::{Range, RangeInclusive};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::manifest::checksum_str;

const VERSION: &str = "gpkg-1";
const MANIFEST: &str = "Manifest";
const METADATA: &str = "metadata.tar";
const IMAGE: &str = "image.tar";
const MAX_DECOMPRESSED_MEMBER_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const INITIAL_METADATA_RANGE_END: u64 = 51_200;
const MAX_REMOTE_METADATA_BYTES: u64 = 10_000_000;

/// Compression formats accepted for `gpkg-1` metadata and image members.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpkgCompression {
    None,
    Gzip,
    Bzip2,
    Lz4,
    Lzip,
    Lzop,
    Xz,
    Zstd,
}

impl GpkgCompression {
    fn extension(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Gzip => ".gz",
            Self::Bzip2 => ".bz2",
            Self::Lz4 => ".lz4",
            Self::Lzip => ".lz",
            Self::Lzop => ".lzo",
            Self::Xz => ".xz",
            Self::Zstd => ".zst",
        }
    }

    fn from_member(name: &str, stem: &str) -> Option<Self> {
        [
            Self::None,
            Self::Gzip,
            Self::Bzip2,
            Self::Lz4,
            Self::Lzip,
            Self::Lzop,
            Self::Xz,
            Self::Zstd,
        ]
        .into_iter()
        .find(|compression| name == format!("{stem}.tar{}", compression.extension()))
    }

    pub fn from_name(name: &str) -> Result<Self, GpkgError> {
        match name {
            "" | "none" => Ok(Self::None),
            "gzip" => Ok(Self::Gzip),
            "bzip2" => Ok(Self::Bzip2),
            "lz4" => Ok(Self::Lz4),
            "lzip" => Ok(Self::Lzip),
            "lzop" => Ok(Self::Lzop),
            "xz" => Ok(Self::Xz),
            "zstd" => Ok(Self::Zstd),
            other => Err(GpkgError::UnsupportedCompression(other.to_string())),
        }
    }

    /// Copies a stream through this compressor without buffering the input or
    /// output as a complete member.
    pub fn compress_stream(
        self,
        input: impl Read + Send,
        output: impl Write,
    ) -> Result<u64, GpkgError> {
        copy_filter_stream(self, false, input, output)
    }

    /// Copies a stream through this decompressor without buffering the input
    /// or output as a complete member.
    pub fn decompress_stream(
        self,
        input: impl Read + Send,
        output: impl Write,
    ) -> Result<u64, GpkgError> {
        copy_filter_stream(self, true, input, output)
    }
}

/// Configuration used to emit Portage-compatible OpenPGP signatures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpkgSigningConfig {
    pub command_template: String,
    pub gpg_home: PathBuf,
    pub key: String,
    pub digest: String,
}

/// Effective Portage policy for signatures on a binary package source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpkgSignaturePolicy {
    Ignore,
    VerifyIfPresent,
    Require,
}

impl GpkgSignaturePolicy {
    /// Resolves `binrepos.conf` and FEATURES precedence used by Portage.
    pub fn from_portage(
        repository_verify: Option<bool>,
        request_signature: bool,
        ignore_signature: bool,
    ) -> Self {
        if request_signature {
            Self::Require
        } else if ignore_signature {
            Self::Ignore
        } else {
            match repository_verify {
                Some(true) => Self::Require,
                Some(false) => Self::Ignore,
                None => Self::VerifyIfPresent,
            }
        }
    }
}

/// Filesystem measurements that determine Portage's gpkg tar formats.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpkgImageStats {
    pub max_prefix_length: u64,
    pub max_name_length: u64,
    pub max_link_length: u64,
    pub max_file_size: u64,
    pub total_file_size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpkgTarFormat {
    Ustar,
    Gnu,
}

impl GpkgImageStats {
    pub fn scan(root: impl AsRef<Path>) -> Result<Self, GpkgError> {
        let root = root.as_ref();
        let mut stats = Self::default();
        scan_image_directory(root, root, &mut stats)?;
        Ok(stats)
    }

    pub fn tar_formats(self) -> (GpkgTarFormat, GpkgTarFormat) {
        let container = if self.total_file_size < 8_000_000_000 {
            GpkgTarFormat::Ustar
        } else {
            GpkgTarFormat::Gnu
        };
        let image = if self.max_file_size >= 8_000_000_000
            || self.max_prefix_length >= 155
            || self.max_name_length >= 100
            || self.max_link_length >= 100
        {
            GpkgTarFormat::Gnu
        } else {
            GpkgTarFormat::Ustar
        };
        (container, image)
    }
}

/// A binary package container: metadata, raw inner image tar, and an optional
/// detached image signature for verification by a caller-provided backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gpkg {
    pub metadata: BTreeMap<String, Vec<u8>>,
    pub image: Vec<u8>,
    pub signature: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpkgError {
    Malformed(String),
    ChecksumMismatch(String),
    UnsafePath(String),
    UnsupportedCompression(String),
    ExternalTool(String),
    DecompressedTooLarge(String),
    MissingSignature(String),
    InvalidSignature(String),
    /// GnuPG rejected a signature (checksum_helper.finish /
    /// _check_gpg_status, gpkg.py:590-659): its stderr (the `--status-fd 2`
    /// status lines included), line by line.
    GpgRejected(Vec<String>),
    Signing(String),
    SignedPackage(String),
    Io(String),
}

impl fmt::Display for GpkgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(message) => write!(f, "malformed gpkg: {message}"),
            Self::ChecksumMismatch(message) => write!(f, "gpkg checksum mismatch: {message}"),
            Self::UnsafePath(path) => write!(f, "unsafe gpkg path '{path}'"),
            Self::UnsupportedCompression(name) => {
                write!(f, "unsupported compressed gpkg member '{name}'")
            }
            Self::ExternalTool(message) => write!(f, "gpkg external tool failed: {message}"),
            Self::DecompressedTooLarge(name) => {
                write!(
                    f,
                    "decompressed gpkg member '{name}' exceeds the safety limit"
                )
            }
            Self::MissingSignature(name) => write!(f, "gpkg signature missing for '{name}'"),
            Self::InvalidSignature(message) => {
                write!(f, "gpkg OpenPGP verification failed: {message}")
            }
            // InvalidSignature("GnuPG verification failed") (gpkg.py:612, 659).
            Self::GpgRejected(_) => write!(f, "GnuPG verification failed"),
            Self::Signing(message) => write!(f, "gpkg OpenPGP signing failed: {message}"),
            Self::SignedPackage(message) => write!(f, "signed gpkg cannot be updated: {message}"),
            Self::Io(message) => write!(f, "gpkg I/O failed: {message}"),
        }
    }
}

impl std::error::Error for GpkgError {}

impl Gpkg {
    pub fn new(metadata: BTreeMap<String, Vec<u8>>, image: Vec<u8>) -> Self {
        Self {
            metadata,
            image,
            signature: None,
        }
    }

    /// Attaches opaque detached-signature bytes. Cryptographic verification is
    /// performed only if the caller later supplies a real verifier.
    pub fn with_signature(mut self, signature: Vec<u8>) -> Self {
        self.signature = Some(signature);
        self
    }

    pub fn metadata_str(&self, key: &str) -> Option<String> {
        self.metadata
            .get(key)
            .map(|value| String::from_utf8_lossy(value).into_owned())
    }

    pub fn size(&self) -> usize {
        self.encode().len()
    }

    /// Serializes an unsigned, uncompressed Portage `gpkg-1` container.
    pub fn encode(&self) -> Vec<u8> {
        self.try_encode().expect("gpkg metadata paths are valid")
    }

    pub fn try_encode(&self) -> Result<Vec<u8>, GpkgError> {
        self.try_encode_with_compression(GpkgCompression::None)
    }

    /// Serializes a Portage `gpkg-1` with both inner tar members compressed by
    /// the selected standard compressor.
    pub fn try_encode_with_compression(
        &self,
        compression: GpkgCompression,
    ) -> Result<Vec<u8>, GpkgError> {
        let prefix = self.basename()?;
        self.try_encode_with_prefix(&prefix, compression)
    }

    fn try_encode_with_prefix(
        &self,
        prefix: &str,
        compression: GpkgCompression,
    ) -> Result<Vec<u8>, GpkgError> {
        validate_prefix(prefix)?;
        let metadata = compress_member(compression, &metadata_tar(&self.metadata)?)?;
        let image = compress_member(compression, &self.image)?;
        let metadata_name = format!("{METADATA}{}", compression.extension());
        let image_name = format!("{IMAGE}{}", compression.extension());
        let mut members = vec![
            (VERSION.to_string(), Vec::new()),
            (metadata_name, metadata),
            (image_name.clone(), image),
        ];
        if let Some(signature) = &self.signature {
            members.push((format!("{image_name}.sig"), signature.clone()));
        }

        let manifest = members
            .iter()
            .map(|(name, data)| manifest_line(name, data))
            .collect::<String>()
            .into_bytes();
        members.push((MANIFEST.to_string(), manifest));

        encode_outer(prefix, members)
    }

    /// Serializes a signed Portage `gpkg-1`: metadata and image have detached
    /// signatures, and the Manifest is clear-signed.
    pub fn try_encode_signed(
        &self,
        compression: GpkgCompression,
        signing: &GpkgSigningConfig,
    ) -> Result<Vec<u8>, GpkgError> {
        let prefix = self.basename()?;
        self.try_encode_signed_with_prefix(&prefix, compression, signing)
    }

    fn try_encode_signed_with_prefix(
        &self,
        prefix: &str,
        compression: GpkgCompression,
        signing: &GpkgSigningConfig,
    ) -> Result<Vec<u8>, GpkgError> {
        validate_prefix(prefix)?;
        let metadata = compress_member(compression, &metadata_tar(&self.metadata)?)?;
        let image = compress_member(compression, &self.image)?;
        let metadata_name = format!("{METADATA}{}", compression.extension());
        let image_name = format!("{IMAGE}{}", compression.extension());
        let metadata_signature = run_gpg_sign(signing, &metadata, true)?;
        let image_signature = run_gpg_sign(signing, &image, true)?;
        let mut members = vec![
            (VERSION.to_string(), Vec::new()),
            (metadata_name.clone(), metadata),
            (format!("{metadata_name}.sig"), metadata_signature),
            (image_name.clone(), image),
            (format!("{image_name}.sig"), image_signature),
        ];
        let manifest = members
            .iter()
            .map(|(name, data)| manifest_line(name, data))
            .collect::<String>();
        members.push((
            MANIFEST.to_string(),
            run_gpg_sign(signing, manifest.as_bytes(), false)?,
        ));

        encode_outer(prefix, members)
    }

    /// Parses and verifies the outer tar structure and every Manifest member.
    pub fn decode(bytes: &[u8]) -> Result<Self, GpkgError> {
        let entries = read_tar(bytes)?;
        let (_, members) = outer_members(entries)?;

        let version = members
            .get(VERSION)
            .ok_or_else(|| GpkgError::Malformed("missing gpkg-1 member".to_string()))?;
        if version.kind != TarKind::File || !version.data.is_empty() {
            return Err(GpkgError::Malformed("invalid gpkg-1 member".to_string()));
        }
        let manifest = members
            .get(MANIFEST)
            .ok_or_else(|| GpkgError::Malformed("missing Manifest".to_string()))?;
        if manifest.kind != TarKind::File {
            return Err(GpkgError::Malformed("Manifest is not a file".to_string()));
        }
        let manifest_data = cleartext_payload(&manifest.data)?;
        let manifest_text = std::str::from_utf8(&manifest_data)
            .map_err(|err| GpkgError::Malformed(format!("Manifest is not UTF-8: {err}")))?;
        verify_manifest(manifest_text, &members)?;

        let (metadata_name, metadata_member, metadata_compression) =
            required_member(&members, "metadata")?;
        let (image_name, image_member, image_compression) = required_member(&members, "image")?;
        for name in members.keys() {
            if name != VERSION
                && name != MANIFEST
                && name != metadata_name
                && name != image_name
                && name != &format!("{metadata_name}.sig")
                && name != &format!("{image_name}.sig")
            {
                return Err(GpkgError::Malformed(format!("unknown member '{name}'")));
            }
        }

        Ok(Self {
            metadata: parse_metadata_tar(&decompress_member(
                metadata_compression,
                metadata_name,
                &metadata_member.data,
            )?)?,
            image: decompress_member(image_compression, image_name, &image_member.data)?,
            signature: members
                .get(&format!("{image_name}.sig"))
                .map(|entry| entry.data.clone()),
        })
    }

    /// Verifies the clear-signed Manifest and detached metadata/image
    /// signatures with Portage's configured GnuPG command template.
    pub fn verify_openpgp(
        bytes: &[u8],
        command_template: &str,
        gpg_home: &Path,
    ) -> Result<(), GpkgError> {
        let (_, members) = outer_members(read_tar(bytes)?)?;
        let manifest = members
            .get(MANIFEST)
            .ok_or_else(|| GpkgError::Malformed("missing Manifest".to_string()))?;
        // _verify_binpkg hands the Manifest to GnuPG whether or not it is
        // clear-signed (gpkg.py:1749-1761); an unsigned one fails there.
        let verified_manifest = run_gpg(
            command_template,
            gpg_home,
            GpgInput::ClearSigned(&manifest.data),
        )?;
        let manifest_text = std::str::from_utf8(&verified_manifest)
            .map_err(|err| GpkgError::Malformed(format!("Manifest is not UTF-8: {err}")))?;

        let mut signed_members = Vec::new();
        for stem in ["metadata", "image"] {
            let (name, member, _) = required_member(&members, stem)?;
            let signature_name = format!("{name}.sig");
            let signature = members
                .get(&signature_name)
                .ok_or_else(|| GpkgError::MissingSignature(name.to_string()))?;
            signed_members.push((member, signature));
        }
        verify_manifest(manifest_text, &members)?;
        for (member, signature) in signed_members {
            run_gpg(
                command_template,
                gpg_home,
                GpgInput::Detached {
                    data: &member.data,
                    signature: &signature.data,
                },
            )?;
        }
        Ok(())
    }

    /// Applies Portage's signature policy while retaining Manifest checksum
    /// verification for ignored and unsigned packages.
    pub fn verify_openpgp_with_policy(
        bytes: &[u8],
        command_template: &str,
        gpg_home: &Path,
        policy: GpkgSignaturePolicy,
    ) -> Result<(), GpkgError> {
        let (_, members) = outer_members(read_tar(bytes)?)?;
        let signed = package_has_signature(&members);
        match policy {
            GpkgSignaturePolicy::Ignore => Self::decode(bytes).map(drop),
            GpkgSignaturePolicy::VerifyIfPresent if !signed => Self::decode(bytes).map(drop),
            GpkgSignaturePolicy::VerifyIfPresent | GpkgSignaturePolicy::Require => {
                Self::verify_openpgp(bytes, command_template, gpg_home)
            }
        }
    }

    /// Fetches only the leading gpkg range needed for metadata. The callback
    /// maps directly to an HTTP inclusive `Range` request.
    pub fn metadata_from_range_fetch(
        mut fetch: impl FnMut(RangeInclusive<u64>) -> Result<Vec<u8>, GpkgError>,
        command_template: &str,
        gpg_home: &Path,
        policy: GpkgSignaturePolicy,
    ) -> Result<BTreeMap<String, Vec<u8>>, GpkgError> {
        let mut bytes = fetch(0..=INITIAL_METADATA_RANGE_END)?;
        if bytes.len() as u64 > MAX_REMOTE_METADATA_BYTES {
            return Err(GpkgError::Malformed(
                "remote metadata response is too large".to_string(),
            ));
        }
        let layout = remote_metadata_layout(&bytes)?;
        let required = (layout.next_header as u64)
            .checked_add(512)
            .ok_or_else(|| GpkgError::Malformed("remote metadata range overflow".to_string()))?;
        if required > MAX_REMOTE_METADATA_BYTES {
            return Err(GpkgError::Malformed(format!(
                "remote metadata is too large ({required} bytes)"
            )));
        }
        fetch_through(&mut bytes, required, &mut fetch)?;

        let signature = remote_metadata_signature(&bytes, &layout)?;
        if let Some(signature) = signature {
            let required = signature.data_end;
            if required > MAX_REMOTE_METADATA_BYTES {
                return Err(GpkgError::Malformed(format!(
                    "remote metadata signature is too large ({required} bytes)"
                )));
            }
            fetch_through(&mut bytes, required, &mut fetch)?;
            if policy != GpkgSignaturePolicy::Ignore {
                run_gpg(
                    command_template,
                    gpg_home,
                    GpgInput::Detached {
                        data: bytes.get(layout.data.clone()).ok_or_else(|| {
                            GpkgError::Malformed("truncated remote metadata".to_string())
                        })?,
                        signature: bytes.get(signature.data).ok_or_else(|| {
                            GpkgError::Malformed("truncated remote metadata signature".to_string())
                        })?,
                    },
                )?;
            }
        } else if policy == GpkgSignaturePolicy::Require {
            return Err(GpkgError::MissingSignature(layout.name));
        }

        let metadata = bytes
            .get(layout.data)
            .ok_or_else(|| GpkgError::Malformed("truncated remote metadata".to_string()))?;
        parse_metadata_tar(&decompress_member(
            layout.compression,
            &layout.name,
            metadata,
        )?)
    }

    /// Atomically replaces package metadata. Signed inputs are rejected unless
    /// a signing configuration is supplied, in which case all signatures are
    /// regenerated.
    pub fn update_metadata_file(
        path: impl AsRef<Path>,
        metadata: BTreeMap<String, Vec<u8>>,
        signing: Option<&GpkgSigningConfig>,
    ) -> Result<(), GpkgError> {
        let path = path.as_ref();
        let bytes = fs::read(path).map_err(|err| io_error(path, err))?;
        let (prefix, members) = outer_members(read_tar(&bytes)?)?;
        let (_, _, metadata_compression) = required_member(&members, "metadata")?;
        let (_, _, image_compression) = required_member(&members, "image")?;
        if metadata_compression != image_compression {
            return Err(GpkgError::Malformed(
                "metadata and image use different compression".to_string(),
            ));
        }
        let signed = package_has_signature(&members);
        if signed && signing.is_none() {
            return Err(GpkgError::SignedPackage(path.display().to_string()));
        }

        let mut package = Self::decode(&bytes)?;
        package.metadata = metadata;
        let updated = if let Some(signing) = signing {
            package.try_encode_signed_with_prefix(&prefix, image_compression, signing)?
        } else {
            package.try_encode_with_prefix(&prefix, image_compression)?
        };
        atomic_replace(path, &updated)
    }

    /// Delegates detached-signature verification to a caller-provided
    /// cryptographic backend. Unsigned packages return `false`.
    pub fn verify_signature(&self, verify: impl Fn(&[u8], &[u8]) -> bool) -> bool {
        self.signature
            .as_ref()
            .is_some_and(|signature| verify(&self.image, signature))
    }

    /// The container's top directory: __dyn_package passes
    /// "${PF}${BUILD_ID:+-${BUILD_ID}}" to gpkg-helper.py compress
    /// (misc-functions.sh:634-637). PF and BUILD_ID are the build-info
    /// files of the same names; without PF the CPV's.
    fn basename(&self) -> Result<String, GpkgError> {
        let pf = self
            .metadata_str("PF")
            .map(|pf| pf.trim().to_string())
            .or_else(|| {
                self.metadata_str("CPV")
                    .and_then(|cpv| cpv.rsplit_once('/').map(|(_, value)| value.to_string()))
            })
            .unwrap_or_else(|| "package".to_string());
        let basename = match self.metadata_str("BUILD_ID") {
            Some(build_id) if !build_id.trim().is_empty() => format!("{pf}-{}", build_id.trim()),
            _ => pf,
        };
        if safe_relative(Path::new(&basename)) && Path::new(&basename).components().count() == 1 {
            Ok(basename)
        } else {
            Err(GpkgError::UnsafePath(basename))
        }
    }
}

fn copy_filter_stream(
    compression: GpkgCompression,
    decompress: bool,
    mut input: impl Read + Send,
    mut output: impl Write,
) -> Result<u64, GpkgError> {
    let Some((program, arguments)) = compression_command(compression, decompress) else {
        return io::copy(&mut input, &mut output).map_err(|err| GpkgError::Io(err.to_string()));
    };
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (output_result, input_result, status) = crate::runtime::block_on(async {
        let mut child = {
            let _runtime = crate::runtime::handle().enter();
            tokio::process::Command::from(command).spawn()
        }
        .map_err(|err| GpkgError::ExternalTool(format!("{program}: {err}")))?;
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        // The local input and output are read and written in place; only
        // the child's pipes are awaited.
        let feed = async move {
            let mut buffer = vec![0_u8; 64 * 1024];
            let mut copied = 0_u64;
            loop {
                let read = input.read(&mut buffer)?;
                if read == 0 {
                    return Ok::<_, io::Error>(copied);
                }
                stdin.write_all(&buffer[..read]).await?;
                copied += read as u64;
            }
        };
        let drain = async {
            let mut buffer = vec![0_u8; 64 * 1024];
            let mut copied = 0_u64;
            let result = loop {
                let read = match stdout.read(&mut buffer).await {
                    Ok(0) => break Ok(copied),
                    Ok(read) => read,
                    Err(error) => break Err(error),
                };
                if let Err(error) = output.write_all(&buffer[..read]) {
                    break Err(error);
                }
                copied += read as u64;
            };
            if result.is_err() {
                let _ = child.start_kill();
            }
            result
        };
        let (input_result, output_result) = crate::runtime::join(feed, drain).await;
        Ok::<_, GpkgError>((output_result, input_result, child.wait().await))
    })?;
    let output_size = output_result.map_err(|err| GpkgError::Io(err.to_string()))?;
    input_result.map_err(|err| GpkgError::ExternalTool(format!("{program}: {err}")))?;
    let status = status.map_err(|err| GpkgError::ExternalTool(format!("{program}: {err}")))?;
    if !status.success() {
        return Err(GpkgError::ExternalTool(format!(
            "{program} exited with {status}"
        )));
    }
    Ok(output_size)
}

fn scan_image_directory(
    root: &Path,
    directory: &Path,
    stats: &mut GpkgImageStats,
) -> Result<(), GpkgError> {
    let mut entries = fs::read_dir(directory)
        .map_err(|err| io_error(directory, err))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| io_error(directory, err))?;
    entries.sort_by(|left, right| {
        left.file_name()
            .as_bytes()
            .cmp(right.file_name().as_bytes())
    });

    for entry in entries {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .map_err(|err| GpkgError::UnsafePath(err.to_string()))?;
        let metadata = fs::symlink_metadata(&path).map_err(|err| io_error(&path, err))?;
        let symlink = metadata.file_type().is_symlink();
        let points_to_directory = symlink && fs::metadata(&path).is_ok_and(|meta| meta.is_dir());
        if metadata.is_dir() || points_to_directory {
            stats.max_prefix_length = stats
                .max_prefix_length
                .max(6 + relative.as_os_str().as_bytes().len() as u64);
            if symlink {
                let target = fs::read_link(&path).map_err(|err| io_error(&path, err))?;
                stats.max_link_length = stats
                    .max_link_length
                    .max(target.as_os_str().as_bytes().len() as u64);
            } else {
                scan_image_directory(root, &path, stats)?;
            }
            continue;
        }

        stats.max_name_length = stats
            .max_name_length
            .max(entry.file_name().as_bytes().len() as u64);
        let archive_path_length = 6 + relative.as_os_str().as_bytes().len() as u64;
        if symlink {
            let target = fs::read_link(&path).map_err(|err| io_error(&path, err))?;
            stats.max_link_length = stats
                .max_link_length
                .max(target.as_os_str().as_bytes().len() as u64);
            continue;
        }
        if metadata.nlink() > 1 {
            stats.max_link_length = stats.max_link_length.max(archive_path_length);
        }
        stats.max_file_size = stats.max_file_size.max(metadata.len());
        stats.total_file_size = stats
            .total_file_size
            .checked_add(metadata.len())
            .ok_or_else(|| GpkgError::Malformed("image size overflow".to_string()))?;
    }
    Ok(())
}

#[derive(Debug)]
struct RemoteMetadataLayout {
    prefix: String,
    name: String,
    compression: GpkgCompression,
    data: Range<usize>,
    next_header: usize,
}

#[derive(Debug)]
struct RemoteSignatureLayout {
    data: Range<usize>,
    data_end: u64,
}

#[derive(Debug)]
struct RawOuterMember {
    prefix: String,
    name: String,
    data: Range<usize>,
    next_header: usize,
}

fn remote_metadata_layout(bytes: &[u8]) -> Result<RemoteMetadataLayout, GpkgError> {
    let version = raw_outer_member(bytes, 0)?;
    if version.name != VERSION || !version.data.is_empty() {
        return Err(GpkgError::Malformed(
            "remote package does not begin with gpkg-1".to_string(),
        ));
    }
    let metadata = raw_outer_member(bytes, version.next_header)?;
    if metadata.prefix != version.prefix {
        return Err(GpkgError::Malformed(
            "remote gpkg has multiple prefixes".to_string(),
        ));
    }
    let compression =
        GpkgCompression::from_member(&metadata.name, "metadata").ok_or_else(|| {
            GpkgError::Malformed("metadata is not the second gpkg member".to_string())
        })?;
    Ok(RemoteMetadataLayout {
        prefix: metadata.prefix,
        name: metadata.name,
        compression,
        data: metadata.data,
        next_header: metadata.next_header,
    })
}

fn remote_metadata_signature(
    bytes: &[u8],
    metadata: &RemoteMetadataLayout,
) -> Result<Option<RemoteSignatureLayout>, GpkgError> {
    let block = bytes
        .get(metadata.next_header..metadata.next_header.saturating_add(512))
        .ok_or_else(|| GpkgError::Malformed("truncated remote gpkg prefix".to_string()))?;
    if block.iter().all(|byte| *byte == 0) {
        return Ok(None);
    }
    let signature = raw_outer_member(bytes, metadata.next_header)?;
    if signature.prefix != metadata.prefix {
        return Err(GpkgError::Malformed(
            "remote gpkg has multiple prefixes".to_string(),
        ));
    }
    if signature.name != format!("{}.sig", metadata.name) {
        return Ok(None);
    }
    Ok(Some(RemoteSignatureLayout {
        data_end: signature.data.end as u64,
        data: signature.data,
    }))
}

fn raw_outer_member(bytes: &[u8], offset: usize) -> Result<RawOuterMember, GpkgError> {
    let block = bytes
        .get(offset..offset.saturating_add(512))
        .ok_or_else(|| GpkgError::Malformed("truncated remote gpkg header".to_string()))?;
    if block.iter().all(|byte| *byte == 0) {
        return Err(GpkgError::Malformed(
            "unexpected end of remote gpkg".to_string(),
        ));
    }
    let mut header = tar::Header::new_old();
    header.as_mut_bytes().copy_from_slice(block);
    let expected = header
        .cksum()
        .map_err(|err| GpkgError::Malformed(err.to_string()))?;
    let actual = block
        .iter()
        .enumerate()
        .map(|(index, byte)| {
            if (148..156).contains(&index) {
                b' ' as u32
            } else {
                *byte as u32
            }
        })
        .sum::<u32>();
    if expected != actual {
        return Err(GpkgError::Malformed(
            "invalid remote gpkg header checksum".to_string(),
        ));
    }
    if !header.entry_type().is_file() {
        return Err(GpkgError::Malformed(
            "remote gpkg member is not a file".to_string(),
        ));
    }
    let path = header
        .path()
        .map_err(|err| GpkgError::Malformed(err.to_string()))?;
    let (prefix, name) = outer_path_parts(&path)?;
    let size = usize::try_from(
        header
            .entry_size()
            .map_err(|err| GpkgError::Malformed(err.to_string()))?,
    )
    .map_err(|_| GpkgError::Malformed("remote gpkg member is too large".to_string()))?;
    let data_start = offset
        .checked_add(512)
        .ok_or_else(|| GpkgError::Malformed("remote gpkg offset overflow".to_string()))?;
    let data_end = data_start
        .checked_add(size)
        .ok_or_else(|| GpkgError::Malformed("remote gpkg size overflow".to_string()))?;
    let next_header = usize::try_from(align_512(data_end as u64))
        .map_err(|_| GpkgError::Malformed("remote gpkg offset overflow".to_string()))?;
    Ok(RawOuterMember {
        prefix,
        name,
        data: data_start..data_end,
        next_header,
    })
}

fn outer_path_parts(path: &Path) -> Result<(String, String), GpkgError> {
    let mut components = path.components();
    let (Some(Component::Normal(prefix)), Some(Component::Normal(name)), None) =
        (components.next(), components.next(), components.next())
    else {
        return Err(GpkgError::Malformed(format!(
            "gpkg member '{}' is not one level below its prefix",
            path.display()
        )));
    };
    Ok((
        prefix
            .to_str()
            .ok_or_else(|| GpkgError::Malformed("non-UTF-8 gpkg prefix".to_string()))?
            .to_string(),
        name.to_str()
            .ok_or_else(|| GpkgError::Malformed("non-UTF-8 gpkg member".to_string()))?
            .to_string(),
    ))
}

fn fetch_through(
    bytes: &mut Vec<u8>,
    required: u64,
    fetch: &mut impl FnMut(RangeInclusive<u64>) -> Result<Vec<u8>, GpkgError>,
) -> Result<(), GpkgError> {
    let required = usize::try_from(required)
        .map_err(|_| GpkgError::Malformed("remote gpkg range is too large".to_string()))?;
    if bytes.len() >= required {
        return Ok(());
    }
    let start = bytes.len() as u64;
    let requested = required - bytes.len();
    let extra = fetch(start..=(required as u64 - 1))?;
    if extra.len() > requested {
        if extra.starts_with(bytes) {
            *bytes = extra;
        } else {
            return Err(GpkgError::Malformed(
                "remote gpkg returned bytes outside the requested range".to_string(),
            ));
        }
    } else {
        bytes.extend_from_slice(&extra);
    }
    if bytes.len() as u64 > MAX_REMOTE_METADATA_BYTES {
        return Err(GpkgError::Malformed(
            "remote metadata response is too large".to_string(),
        ));
    }
    if bytes.len() < required {
        return Err(GpkgError::Malformed(format!(
            "remote gpkg range ended at {} instead of {required}",
            bytes.len()
        )));
    }
    Ok(())
}

fn align_512(value: u64) -> u64 {
    value.saturating_add(511) / 512 * 512
}

fn package_has_signature(members: &BTreeMap<String, TarEntry>) -> bool {
    members.keys().any(|name| name.ends_with(".sig"))
        || members.get(MANIFEST).is_some_and(|manifest| {
            manifest
                .data
                .starts_with(b"-----BEGIN PGP SIGNED MESSAGE-----")
        })
}

fn validate_prefix(prefix: &str) -> Result<(), GpkgError> {
    if safe_relative(Path::new(prefix)) && Path::new(prefix).components().count() == 1 {
        Ok(())
    } else {
        Err(GpkgError::UnsafePath(prefix.to_string()))
    }
}

fn atomic_replace(path: &Path, bytes: &[u8]) -> Result<(), GpkgError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| GpkgError::UnsafePath(path.display().to_string()))?;
    let (temporary, mut file) = loop {
        let temporary = parent.join(format!(
            ".{name}.diverge-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&temporary)
        {
            Ok(file) => break (temporary, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(io_error(&temporary, err)),
        }
    };
    let result = (|| {
        file.write_all(bytes)
            .map_err(|err| io_error(&temporary, err))?;
        file.sync_all().map_err(|err| io_error(&temporary, err))?;
        drop(file);
        fs::rename(&temporary, path).map_err(|err| io_error(path, err))?;
        fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|err| io_error(parent, err))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn io_error(path: &Path, error: io::Error) -> GpkgError {
    GpkgError::Io(format!("{}: {error}", path.display()))
}

fn encode_outer(prefix: &str, members: Vec<(String, Vec<u8>)>) -> Result<Vec<u8>, GpkgError> {
    let mut out = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut out);
        for (name, data) in members {
            append_bytes(&mut builder, &format!("{prefix}/{name}"), &data, 0o644)?;
        }
        builder
            .finish()
            .map_err(|err| GpkgError::Malformed(err.to_string()))?;
    }
    pad_tar_record(&mut out);
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TarKind {
    File,
    Directory,
    Symlink,
    Hardlink,
    Fifo,
    CharacterDevice,
    BlockDevice,
    Other,
}

#[derive(Debug, Clone)]
pub(crate) struct TarEntry {
    pub(crate) path: PathBuf,
    pub(crate) kind: TarKind,
    pub(crate) data: Vec<u8>,
    pub(crate) link_name: Option<PathBuf>,
    pub(crate) mode: u32,
    pub(crate) uid: u64,
    pub(crate) gid: u64,
    pub(crate) device_major: Option<u32>,
    pub(crate) device_minor: Option<u32>,
    pub(crate) xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    size: u64,
}

pub(crate) fn read_tar(bytes: &[u8]) -> Result<Vec<TarEntry>, GpkgError> {
    let mut archive = tar::Archive::new(Cursor::new(bytes));
    let entries = archive
        .entries()
        .map_err(|err| GpkgError::Malformed(err.to_string()))?;
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for entry in entries {
        let mut entry = entry.map_err(|err| GpkgError::Malformed(err.to_string()))?;
        let path = entry
            .path()
            .map_err(|err| GpkgError::Malformed(err.to_string()))?
            .into_owned();
        if !safe_relative(&path) {
            return Err(GpkgError::UnsafePath(path.display().to_string()));
        }
        if !seen.insert(path.clone()) {
            return Err(GpkgError::UnsafePath(format!(
                "duplicate {}",
                path.display()
            )));
        }
        let entry_type = entry.header().entry_type();
        let kind = if entry_type.is_file() {
            TarKind::File
        } else if entry_type.is_dir() {
            TarKind::Directory
        } else if entry_type.is_symlink() {
            TarKind::Symlink
        } else if entry_type.is_hard_link() {
            TarKind::Hardlink
        } else if entry_type.is_fifo() {
            TarKind::Fifo
        } else if entry_type.is_character_special() {
            TarKind::CharacterDevice
        } else if entry_type.is_block_special() {
            TarKind::BlockDevice
        } else {
            TarKind::Other
        };
        let size = entry.size();
        let mode = entry
            .header()
            .mode()
            .map_err(|err| GpkgError::Malformed(err.to_string()))?;
        let uid = entry
            .header()
            .uid()
            .map_err(|err| GpkgError::Malformed(err.to_string()))?;
        let gid = entry
            .header()
            .gid()
            .map_err(|err| GpkgError::Malformed(err.to_string()))?;
        let (device_major, device_minor) =
            if matches!(kind, TarKind::CharacterDevice | TarKind::BlockDevice) {
                (
                    entry
                        .header()
                        .device_major()
                        .map_err(|err| GpkgError::Malformed(err.to_string()))?,
                    entry
                        .header()
                        .device_minor()
                        .map_err(|err| GpkgError::Malformed(err.to_string()))?,
                )
            } else {
                (None, None)
            };
        let link_name = entry
            .link_name()
            .map_err(|err| GpkgError::Malformed(err.to_string()))?
            .map(|path| path.into_owned());
        let mut xattrs = Vec::new();
        let mut xattr_names = HashSet::new();
        if let Some(extensions) = entry
            .pax_extensions()
            .map_err(|err| GpkgError::Malformed(err.to_string()))?
        {
            for extension in extensions {
                let extension = extension.map_err(|err| GpkgError::Malformed(err.to_string()))?;
                let Some(name) = extension.key_bytes().strip_prefix(b"SCHILY.xattr.") else {
                    continue;
                };
                if name.is_empty() || name.contains(&0) || name.contains(&b'/') {
                    return Err(GpkgError::UnsafePath(format!(
                        "invalid xattr name for {}",
                        path.display()
                    )));
                }
                if !xattr_names.insert(name.to_vec()) {
                    return Err(GpkgError::UnsafePath(format!(
                        "duplicate xattr for {}",
                        path.display()
                    )));
                }
                xattrs.push((name.to_vec(), extension.value_bytes().to_vec()));
            }
        }
        let mut data = Vec::new();
        entry
            .read_to_end(&mut data)
            .map_err(|err| GpkgError::Malformed(err.to_string()))?;
        result.push(TarEntry {
            path,
            kind,
            data,
            link_name,
            mode,
            uid,
            gid,
            device_major,
            device_minor,
            xattrs,
            size,
        });
    }
    Ok(result)
}

pub(crate) fn append_bytes(
    builder: &mut tar::Builder<impl std::io::Write>,
    path: &str,
    data: &[u8],
    mode: u32,
) -> Result<(), GpkgError> {
    if !safe_relative(Path::new(path)) {
        return Err(GpkgError::UnsafePath(path.to_string()));
    }
    let mut header = tar::Header::new_ustar();
    header.set_size(data.len() as u64);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    builder
        .append_data(&mut header, path, data)
        .map_err(|err| GpkgError::Malformed(err.to_string()))
}

pub(crate) fn pad_tar_record(bytes: &mut Vec<u8>) {
    const RECORD_SIZE: usize = 10 * 1024;
    let remainder = bytes.len() % RECORD_SIZE;
    if remainder != 0 {
        bytes.resize(bytes.len() + RECORD_SIZE - remainder, 0);
    }
}

fn metadata_tar(metadata: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, GpkgError> {
    let mut out = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut out);
        for (name, data) in metadata {
            let path = format!("metadata/{name}");
            if !safe_relative(Path::new(name)) {
                return Err(GpkgError::UnsafePath(path));
            }
            append_bytes(&mut builder, &path, data, 0o644)?;
        }
        builder
            .finish()
            .map_err(|err| GpkgError::Malformed(err.to_string()))?;
    }
    pad_tar_record(&mut out);
    Ok(out)
}

fn parse_metadata_tar(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, GpkgError> {
    let mut metadata = BTreeMap::new();
    for entry in read_tar(bytes)? {
        if entry.kind == TarKind::Directory {
            continue;
        }
        if entry.kind != TarKind::File {
            return Err(GpkgError::Malformed(format!(
                "metadata member '{}' is not a file",
                entry.path.display()
            )));
        }
        let name = entry
            .path
            .strip_prefix("metadata")
            .ok()
            .filter(|name| !name.as_os_str().is_empty())
            .and_then(Path::to_str)
            .ok_or_else(|| {
                GpkgError::UnsafePath(format!("metadata member '{}'", entry.path.display()))
            })?
            .trim_start_matches('/');
        if metadata.insert(name.to_string(), entry.data).is_some() {
            return Err(GpkgError::UnsafePath(format!("duplicate metadata/{name}")));
        }
    }
    Ok(metadata)
}

fn outer_members(
    entries: Vec<TarEntry>,
) -> Result<(String, BTreeMap<String, TarEntry>), GpkgError> {
    let mut prefix = None;
    let mut members = BTreeMap::new();
    for entry in entries {
        let mut components = entry.path.components();
        let (Some(Component::Normal(root)), Some(Component::Normal(name)), None) =
            (components.next(), components.next(), components.next())
        else {
            return Err(GpkgError::Malformed(format!(
                "gpkg member '{}' is not one level below its prefix",
                entry.path.display()
            )));
        };
        let root = root
            .to_str()
            .ok_or_else(|| {
                GpkgError::Malformed(format!("non-UTF-8 prefix in '{}'", entry.path.display()))
            })?
            .to_string();
        let name = name
            .to_str()
            .ok_or_else(|| {
                GpkgError::Malformed(format!("non-UTF-8 member in '{}'", entry.path.display()))
            })?
            .to_string();
        if prefix.as_deref().is_some_and(|expected| expected != root) {
            return Err(GpkgError::Malformed("multiple gpkg prefixes".to_string()));
        }
        prefix.get_or_insert(root);
        if members.insert(name.clone(), entry).is_some() {
            return Err(GpkgError::Malformed(format!("duplicate member '{name}'")));
        }
    }
    let prefix = prefix.ok_or_else(|| GpkgError::Malformed("empty tar".to_string()))?;
    Ok((prefix, members))
}

fn required_member<'a>(
    members: &'a BTreeMap<String, TarEntry>,
    stem: &str,
) -> Result<(&'a str, &'a TarEntry, GpkgCompression), GpkgError> {
    let mut matches = members.iter().filter_map(|(name, entry)| {
        GpkgCompression::from_member(name, stem)
            .map(|compression| (name.as_str(), entry, compression))
    });
    let Some((name, entry, compression)) = matches.next() else {
        if let Some(name) = members
            .keys()
            .find(|name| name.starts_with(&format!("{stem}.tar")) && !name.ends_with(".sig"))
        {
            return Err(GpkgError::UnsupportedCompression(name.clone()));
        }
        return Err(GpkgError::Malformed(format!("missing {stem}.tar")));
    };
    if matches.next().is_some() {
        return Err(GpkgError::Malformed(format!("multiple {stem} members")));
    }
    if entry.kind != TarKind::File {
        return Err(GpkgError::Malformed(format!("'{name}' is not a file")));
    }
    Ok((name, entry, compression))
}

fn compress_member(compression: GpkgCompression, bytes: &[u8]) -> Result<Vec<u8>, GpkgError> {
    let Some((program, arguments)) = compression_command(compression, false) else {
        return Ok(bytes.to_vec());
    };
    let limit = (bytes.len() as u64)
        .saturating_mul(2)
        .saturating_add(1024 * 1024);
    run_filter(program, arguments, bytes, limit, "compression")
}

fn decompress_member(
    compression: GpkgCompression,
    name: &str,
    bytes: &[u8],
) -> Result<Vec<u8>, GpkgError> {
    let Some((program, arguments)) = compression_command(compression, true) else {
        return Ok(bytes.to_vec());
    };
    run_filter(
        program,
        arguments,
        bytes,
        MAX_DECOMPRESSED_MEMBER_BYTES,
        name,
    )
    .map_err(|error| match error {
        GpkgError::DecompressedTooLarge(_) => GpkgError::DecompressedTooLarge(name.to_string()),
        other => other,
    })
}

fn compression_command(
    compression: GpkgCompression,
    decompress: bool,
) -> Option<(&'static str, &'static [&'static str])> {
    match (compression, decompress) {
        (GpkgCompression::None, _) => None,
        (GpkgCompression::Gzip, false) => Some(("gzip", &["-n", "-c"])),
        (GpkgCompression::Gzip, true) => Some(("gzip", &["-d", "-c"])),
        (GpkgCompression::Bzip2, false) => Some(("bzip2", &["-c"])),
        (GpkgCompression::Bzip2, true) => Some(("bzip2", &["-d", "-c"])),
        (GpkgCompression::Lz4, false) => Some(("lz4", &["-q", "-c"])),
        (GpkgCompression::Lz4, true) => Some(("lz4", &["-q", "-d", "-c"])),
        (GpkgCompression::Lzip, false) => Some(("lzip", &["-c"])),
        (GpkgCompression::Lzip, true) => Some(("lzip", &["-d", "-c"])),
        (GpkgCompression::Lzop, false) => Some(("lzop", &["-c"])),
        (GpkgCompression::Lzop, true) => Some(("lzop", &["-d", "-c"])),
        (GpkgCompression::Xz, false) => Some(("xz", &["-T1", "-q", "-c"])),
        (GpkgCompression::Xz, true) => Some(("xz", &["-T1", "-d", "-c"])),
        (GpkgCompression::Zstd, false) => Some(("zstd", &["-T1", "-q", "-c"])),
        (GpkgCompression::Zstd, true) => Some(("zstd", &["-T1", "-q", "-d", "-c", "--long=31"])),
    }
}

fn run_filter(
    program: &str,
    arguments: &[&str],
    input: &[u8],
    limit: u64,
    label: &str,
) -> Result<Vec<u8>, GpkgError> {
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let piped =
        crate::runtime::block_on(crate::executor::spawn::pipe_through(command, input, limit))
            .map_err(|err| GpkgError::ExternalTool(format!("{program}: {err}")))?;
    if piped.over_limit {
        return Err(GpkgError::DecompressedTooLarge(label.to_string()));
    }
    piped
        .read
        .map_err(|err| GpkgError::ExternalTool(format!("{program}: {err}")))?;
    piped
        .write
        .map_err(|err| GpkgError::ExternalTool(format!("{program}: {err}")))?;
    let status = piped
        .status
        .map_err(|err| GpkgError::ExternalTool(format!("{program}: {err}")))?;
    if !status.success() {
        return Err(GpkgError::ExternalTool(format!(
            "{program} exited with {status}"
        )));
    }
    Ok(piped.stdout)
}

fn cleartext_payload(data: &[u8]) -> Result<Vec<u8>, GpkgError> {
    if !data.starts_with(b"-----BEGIN PGP SIGNED MESSAGE-----") {
        return Ok(data.to_vec());
    }
    let text = std::str::from_utf8(data)
        .map_err(|err| GpkgError::Malformed(format!("Manifest is not UTF-8: {err}")))?;
    let mut lines = text.lines();
    if lines.next() != Some("-----BEGIN PGP SIGNED MESSAGE-----") {
        return Err(GpkgError::Malformed(
            "invalid clear-signed Manifest".to_string(),
        ));
    }
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
    }
    let mut payload = String::new();
    let mut found_signature = false;
    for line in lines {
        if line == "-----BEGIN PGP SIGNATURE-----" {
            found_signature = true;
            break;
        }
        payload.push_str(line.strip_prefix("- ").unwrap_or(line));
        payload.push('\n');
    }
    if !found_signature {
        return Err(GpkgError::Malformed(
            "clear-signed Manifest has no signature".to_string(),
        ));
    }
    Ok(payload.into_bytes())
}

#[derive(Clone, Copy)]
enum GpgInput<'a> {
    ClearSigned(&'a [u8]),
    Detached { data: &'a [u8], signature: &'a [u8] },
}

fn run_gpg_sign(
    config: &GpkgSigningConfig,
    data: &[u8],
    detached: bool,
) -> Result<Vec<u8>, GpkgError> {
    let mut command = shell_words::split(&config.command_template)
        .map_err(|err| GpkgError::Signing(err.to_string()))?;
    if command.is_empty() {
        return Err(GpkgError::Signing("empty GnuPG command".to_string()));
    }
    let mut arguments = Vec::new();
    let mut saw_config = false;
    for argument in command.drain(1..) {
        match argument.as_str() {
            "[PORTAGE_CONFIG]" => {
                if saw_config {
                    return Err(GpkgError::Signing(
                        "GnuPG command has multiple [PORTAGE_CONFIG] placeholders".to_string(),
                    ));
                }
                saw_config = true;
                arguments.extend([
                    "--homedir".to_string(),
                    config.gpg_home.display().to_string(),
                    "--digest-algo".to_string(),
                    config.digest.clone(),
                    "--local-user".to_string(),
                    config.key.clone(),
                    if detached {
                        "--detach-sig".to_string()
                    } else {
                        "--clear-sign".to_string()
                    },
                    "--batch".to_string(),
                    "--no-tty".to_string(),
                ]);
            }
            _ if argument.contains("[PORTAGE_CONFIG]") => {
                return Err(GpkgError::Signing(
                    "GnuPG placeholders must be separate arguments".to_string(),
                ));
            }
            _ => arguments.push(argument),
        }
    }
    if !saw_config {
        return Err(GpkgError::Signing(
            "GnuPG command is missing [PORTAGE_CONFIG]".to_string(),
        ));
    }

    let mut gpg = Command::new(&command[0]);
    gpg.args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let piped = crate::runtime::block_on(crate::executor::spawn::pipe_through(gpg, data, u64::MAX))
        .map_err(|err| GpkgError::Signing(format!("{}: {err}", command[0])))?;
    piped
        .write
        .map_err(|err| GpkgError::Signing(err.to_string()))?;
    let status = piped
        .read
        .and(piped.status)
        .map_err(|err| GpkgError::Signing(err.to_string()))?;
    if !status.success() || piped.stdout.is_empty() {
        return Err(GpkgError::Signing(format!(
            "{} exited with {status}",
            command[0]
        )));
    }
    Ok(piped.stdout)
}

fn run_gpg(
    command_template: &str,
    gpg_home: &Path,
    input: GpgInput<'_>,
) -> Result<Vec<u8>, GpkgError> {
    let mut command = shell_words::split(command_template)
        .map_err(|err| GpkgError::InvalidSignature(err.to_string()))?;
    if command.is_empty() {
        return Err(GpkgError::InvalidSignature(
            "empty GnuPG command".to_string(),
        ));
    }
    let signature_file = match input {
        GpgInput::Detached { signature, .. } => Some(TemporaryFile::new(signature)?),
        GpgInput::ClearSigned(_) => None,
    };
    let mut arguments = Vec::new();
    let mut saw_signature = false;
    for argument in command.drain(1..) {
        match argument.as_str() {
            "[PORTAGE_CONFIG]" => {
                arguments.push("--homedir".to_string());
                arguments.push(gpg_home.display().to_string());
            }
            "[SIGNATURE]" => {
                saw_signature = true;
                if let Some(signature_file) = &signature_file {
                    arguments.push(signature_file.path.display().to_string());
                    arguments.push("-".to_string());
                } else {
                    arguments.extend(["--output".to_string(), "-".to_string(), "-".to_string()]);
                }
            }
            _ if argument.contains("[PORTAGE_CONFIG]") || argument.contains("[SIGNATURE]") => {
                return Err(GpkgError::InvalidSignature(
                    "GnuPG placeholders must be separate arguments".to_string(),
                ));
            }
            _ => arguments.push(argument),
        }
    }
    if !saw_signature {
        return Err(GpkgError::InvalidSignature(
            "GnuPG command is missing [SIGNATURE]".to_string(),
        ));
    }
    let data = match input {
        GpgInput::ClearSigned(data) | GpgInput::Detached { data, .. } => data,
    };
    let mut gpg = Command::new(&command[0]);
    gpg.args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let piped = crate::runtime::block_on(crate::executor::spawn::pipe_through(gpg, data, u64::MAX))
        .map_err(|err| GpkgError::InvalidSignature(err.to_string()))?;
    piped
        .write
        .map_err(|err| GpkgError::InvalidSignature(err.to_string()))?;
    let exit = piped
        .read
        .and(piped.status)
        .map_err(|err| GpkgError::InvalidSignature(err.to_string()))?;
    let status = String::from_utf8_lossy(&piped.stderr);
    let good = status
        .lines()
        .any(|line| line.starts_with("[GNUPG:] GOODSIG "));
    let trusted = status.lines().any(|line| {
        line == "[GNUPG:] TRUST_FULLY 0 pgp"
            || line == "[GNUPG:] TRUST_ULTIMATE 0 pgp"
            || line.starts_with("[GNUPG:] TRUST_FULLY ")
            || line.starts_with("[GNUPG:] TRUST_ULTIMATE ")
    });
    if !exit.success() || !good || !trusted {
        return Err(GpkgError::GpgRejected(
            status.lines().map(str::to_string).collect(),
        ));
    }
    Ok(piped.stdout)
}

struct TemporaryFile {
    path: PathBuf,
}

impl TemporaryFile {
    fn new(bytes: &[u8]) -> Result<Self, GpkgError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..1000 {
            let path = std::env::temp_dir().join(format!(
                "diverge-gpkg-{}-{}.sig",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(mut file) => {
                    if let Err(err) = file.write_all(bytes) {
                        let _ = std::fs::remove_file(&path);
                        return Err(GpkgError::InvalidSignature(err.to_string()));
                    }
                    return Ok(Self { path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(GpkgError::InvalidSignature(err.to_string())),
            }
        }
        Err(GpkgError::InvalidSignature(
            "could not create signature temporary file".to_string(),
        ))
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug)]
struct ManifestRecord {
    size: u64,
    hashes: BTreeMap<String, String>,
}

fn verify_manifest(text: &str, members: &BTreeMap<String, TarEntry>) -> Result<(), GpkgError> {
    let mut records = BTreeMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 || fields[0] != "DATA" || !(fields.len() - 3).is_multiple_of(2) {
            return Err(GpkgError::Malformed(format!(
                "invalid Manifest line '{line}'"
            )));
        }
        let size = fields[2]
            .parse()
            .map_err(|_| GpkgError::Malformed(format!("invalid Manifest size in '{line}'")))?;
        let hashes = fields[3..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| (pair[0].to_ascii_uppercase(), pair[1].to_string()))
            .collect();
        if records
            .insert(fields[1].to_string(), ManifestRecord { size, hashes })
            .is_some()
        {
            return Err(GpkgError::Malformed(format!(
                "duplicate Manifest entry '{}'",
                fields[1]
            )));
        }
    }

    for (name, entry) in members.iter().filter(|(name, _)| name.as_str() != MANIFEST) {
        let record = records
            .remove(name)
            .ok_or_else(|| GpkgError::ChecksumMismatch(format!("missing {name}")))?;
        if record.size != entry.size {
            return Err(GpkgError::ChecksumMismatch(format!("{name} size")));
        }
        let mut checked = false;
        for (algorithm, expected) in record.hashes {
            let Some(actual) = checksum_str(&entry.data, &algorithm) else {
                continue;
            };
            checked = true;
            if !actual.eq_ignore_ascii_case(&expected) {
                return Err(GpkgError::ChecksumMismatch(format!("{name} {algorithm}")));
            }
        }
        if !checked {
            return Err(GpkgError::ChecksumMismatch(format!(
                "{name} has no supported hash"
            )));
        }
    }
    if let Some(name) = records.keys().next() {
        return Err(GpkgError::ChecksumMismatch(format!(
            "missing member {name}"
        )));
    }
    Ok(())
}

fn manifest_line(name: &str, data: &[u8]) -> String {
    format!(
        "DATA {name} {} BLAKE2B {} SHA512 {}\n",
        data.len(),
        checksum_str(data, "BLAKE2B").unwrap(),
        checksum_str(data, "SHA512").unwrap()
    )
}

fn safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}
