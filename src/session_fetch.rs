use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::dep::{Dep, paren_reduce};
use crate::depgraph::ResolveParams;
use crate::executor::{AdvisoryLock, FetchError, Source};
use crate::manifest::{Manifest, ManifestError, ManifestType};
use crate::session::{MergeReport, RepoConfig, Session, SessionError};

const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DISTFILE_BYTES: u64 = 1 << 40;
const FETCH_ATTEMPTS: usize = 3;
const CONNECT_TIMEOUT_SECONDS: &str = "15";
const TRANSFER_TIMEOUT_SECONDS: &str = "300";
const MAX_MIRROR_FAILURE_CACHE_BYTES: u64 = 1024 * 1024;
const MIRROR_BACKOFF_INITIAL_SECONDS: u64 = 30;
const MIRROR_BACKOFF_MAX_SECONDS: u64 = 60 * 60;
const MIRROR_FAILURE_CACHE: &str = ".mirror-failures.json";
const MIRROR_FAILURE_CACHE_PART: &str = ".mirror-failures.json.part";
const MIRROR_FAILURE_LOCK: &str = ".locks/.internal/mirror-failures";
static SYMLINK_TEMP_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
struct FetchRuntime {
    now: u64,
    seed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FetchCandidate {
    uri: String,
    mirror: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MirrorFailure {
    failures: u32,
    retry_after: u64,
}

pub fn fetch_only(
    session: &Session,
    resolve_params: &ResolveParams,
    outcome: crate::depgraph::ResolveOutcome,
) -> Result<MergeReport, SessionError> {
    let mut report = MergeReport::default();
    let distdir = prepare_distdir(session).map_err(fetch_session_error)?;
    let mirrors = configured_mirrors(session).map_err(fetch_session_error)?;
    let policy = session.mirror_policy()?;
    let named_mirrors = named_mirrors(policy);
    let mirror_layout = crate::repository::MirrorLayoutConfig::load(&distdir, "layout.conf")
        .map_err(|error| SessionError::Config(error.to_string()))?;
    let readonly_distdirs = configured_readonly_distdirs(session).map_err(fetch_session_error)?;
    let command_templates = load_fetch_command_templates(session).map_err(fetch_session_error)?;
    let runtime = fetch_runtime(session).map_err(fetch_session_error)?;

    for (index, cpv) in outcome.mergelist.iter().enumerate() {
        if let Err(error) = fetch_cpv(
            session,
            resolve_params,
            cpv,
            &distdir,
            &mirrors,
            &named_mirrors,
            &mirror_layout,
            &readonly_distdirs,
            &command_templates,
            runtime,
        ) {
            report.failed = Some(cpv.clone());
            report.remaining = outcome.mergelist[index + 1..].to_vec();
            return Err(SessionError::Io(format!("fetch failed for {cpv}: {error}")));
        }
        report.fetched.push(cpv.clone());
    }

    Ok(report)
}

fn fetch_session_error(error: FetchError) -> SessionError {
    SessionError::Io(format!("fetch setup failed: {error}"))
}

fn fetch_runtime(session: &Session) -> Result<FetchRuntime, FetchError> {
    let now = match configured_u64(session, "DIVERGE_FETCH_NOW")? {
        Some(now) => now,
        None => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| fetch_config_error(format!("system clock is before epoch: {error}")))?
            .as_secs(),
    };
    let seed =
        configured_u64(session, "DIVERGE_FETCH_SEED")?.unwrap_or_else(|| system_fetch_seed(now));
    Ok(FetchRuntime { now, seed })
}

fn configured_u64(session: &Session, name: &str) -> Result<Option<u64>, FetchError> {
    session
        .variables
        .get(name)
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|_| fetch_config_error(format!("{name} must be an unsigned integer")))
        })
        .transpose()
}

fn system_fetch_seed(now: u64) -> u64 {
    let mut bytes = [0u8; 8];
    if File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok()
    {
        return u64::from_ne_bytes(bytes);
    }
    now.rotate_left(17)
        ^ u64::from(std::process::id())
        ^ SYMLINK_TEMP_ID.fetch_add(1, Ordering::Relaxed)
}

fn fetch_cpv(
    session: &Session,
    resolve_params: &ResolveParams,
    cpv: &str,
    distdir: &Path,
    mirrors: &[String],
    named_mirrors: &BTreeMap<String, Vec<String>>,
    mirror_layout: &crate::repository::MirrorLayoutConfig,
    readonly_distdirs: &[PathBuf],
    command_templates: &BTreeMap<String, String>,
    runtime: FetchRuntime,
) -> Result<(), FetchError> {
    let Some(metadata) = session.available.metadata(cpv) else {
        return Ok(());
    };
    let Some(src_uri) = metadata.deps.get("SRC_URI") else {
        return Ok(());
    };
    let enabled_use = resolve_params.effective_use_for(cpv, metadata);
    let sources = parse_sources(
        src_uri,
        &enabled_use,
        metadata.eapi.as_deref().unwrap_or("0"),
    )?;
    if sources.is_empty() {
        return Ok(());
    }

    let manifest = load_manifest(session, cpv)?;
    let restrictions = parse_restrictions(
        metadata.deps.get("RESTRICT").map(String::as_str),
        &enabled_use,
    )?;
    for source in sources {
        let digests = manifest
            .entry(&source.filename)
            .map(|entry| &entry.hashes)
            .cloned()
            .unwrap_or_default();
        let mirror_path = mirror_layout
            .path_for(&source.filename, &digests)
            .map_err(|error| fetch_config_error(error.to_string()))?
            .to_string_lossy()
            .into_owned();
        let candidates = source_candidates(
            &source,
            mirrors,
            named_mirrors,
            &mirror_path,
            &restrictions,
            runtime,
        )?;
        fetch_source(
            session,
            &source.filename,
            &candidates,
            distdir,
            readonly_distdirs,
            command_templates,
            &manifest,
            restrictions.fetch,
            runtime,
        )?;
    }
    Ok(())
}

/// doebuild's `A` (doebuild.py:604-624): the distfile names of
/// `_parse_uri_map(cpv, metadata, use=PORTAGE_USE)`, the SRC_URI evaluated
/// for `enabled_use`, `->` renames applied, each name once in its first
/// position; empty when SRC_URI is invalid (InvalidDependString).
pub(crate) fn distfile_names(src_uri: &str, enabled_use: &BTreeSet<String>, eapi: &str) -> String {
    parse_sources(src_uri, enabled_use, eapi)
        .map(|sources| {
            sources
                .iter()
                .map(|source| source.filename.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

/// The directory distfiles are fetched into (DISTDIR, inside the root).
pub(crate) fn distdir_path(session: &Session) -> Result<PathBuf, SessionError> {
    prepare_distdir(session).map_err(fetch_session_error)
}

fn parse_sources(
    src_uri: &str,
    enabled_use: &BTreeSet<String>,
    eapi: &str,
) -> Result<Vec<Source>, FetchError> {
    let has_rename = src_uri.split_whitespace().any(|token| token == "->");
    let tokens = reduced_tokens(src_uri, enabled_use, "SRC_URI")?;
    if has_rename
        && eapi
            .split_once('-')
            .map_or(eapi, |(head, _)| head)
            .parse::<u32>()
            .unwrap_or(0)
            < 2
    {
        return Err(fetch_config_error(format!(
            "SRC_URI rename arrows are not supported by EAPI {eapi}"
        )));
    }
    let mut sources: Vec<Source> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let uri = &tokens[index];
        if uri == "->" {
            return Err(fetch_config_error(
                "SRC_URI has an arrow without a source URI",
            ));
        }
        if uri == "||" {
            return Err(fetch_config_error("SRC_URI does not allow disjunctions"));
        }

        let (filename, consumed) = if tokens.get(index + 1).is_some_and(|token| token == "->") {
            let filename = tokens.get(index + 2).ok_or_else(|| {
                fetch_config_error("SRC_URI rename arrow is missing its destination")
            })?;
            (validated_distfile_name(filename)?, 3)
        } else {
            let filename = filename_from_uri(uri).ok_or_else(|| {
                fetch_config_error(format!(
                    "SRC_URI has no distfile name in {}",
                    redact_uri(uri)
                ))
            })?;
            (validated_distfile_name(&filename)?, 1)
        };

        let primary_uri = has_fetchable_location(uri).then(|| uri.clone());
        if let Some(existing) = sources
            .iter_mut()
            .find(|source| source.filename == filename)
        {
            if let Some(uri) = primary_uri
                && !existing.uris.contains(&uri)
            {
                existing.uris.push(uri);
            }
        } else {
            sources.push(Source {
                filename,
                uris: primary_uri.into_iter().collect(),
            });
        }
        index += consumed;
    }
    Ok(sources)
}

fn reduced_tokens(
    value: &str,
    enabled_use: &BTreeSet<String>,
    field: &str,
) -> Result<Vec<String>, FetchError> {
    if value.len() > 1024 * 1024 {
        return Err(fetch_config_error(format!("{field} exceeds 1048576 bytes")));
    }
    let nodes = paren_reduce(value)
        .map_err(|error| fetch_config_error(format!("invalid {field}: {error}")))?;
    let mut output = Vec::new();
    reduce_nodes(&nodes, enabled_use, field, 0, &mut output)?;
    Ok(output)
}

fn reduce_nodes(
    nodes: &[Dep],
    enabled_use: &BTreeSet<String>,
    field: &str,
    depth: usize,
    output: &mut Vec<String>,
) -> Result<(), FetchError> {
    if depth > 256 {
        return Err(fetch_config_error(format!(
            "{field} nesting exceeds 256 levels"
        )));
    }
    let mut index = 0;
    while index < nodes.len() {
        match &nodes[index] {
            Dep::Token(conditional) if conditional.ends_with('?') => {
                let Some(Dep::Group(children)) = nodes.get(index + 1) else {
                    return Err(fetch_config_error(format!(
                        "invalid {field} conditional '{conditional}'"
                    )));
                };
                let negated = conditional.starts_with('!');
                let flag = conditional
                    .trim_start_matches('!')
                    .strip_suffix('?')
                    .unwrap_or(conditional);
                if enabled_use.contains(flag) != negated {
                    reduce_nodes(children, enabled_use, field, depth + 1, output)?;
                }
                index += 2;
            }
            Dep::Group(children) => {
                reduce_nodes(children, enabled_use, field, depth + 1, output)?;
                index += 1;
            }
            Dep::Token(token) => {
                output.push(token.clone());
                index += 1;
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
struct FetchRestrictions {
    fetch: bool,
    mirror: bool,
    primary_first: bool,
}

fn parse_restrictions(
    value: Option<&str>,
    enabled_use: &BTreeSet<String>,
) -> Result<FetchRestrictions, FetchError> {
    let tokens = match value {
        Some(value) => reduced_tokens(value, enabled_use, "RESTRICT")?,
        None => Vec::new(),
    };
    Ok(FetchRestrictions {
        fetch: tokens.iter().any(|token| token == "fetch"),
        mirror: tokens
            .iter()
            .any(|token| token == "mirror" || token == "nomirror"),
        primary_first: tokens.iter().any(|token| token == "primaryuri"),
    })
}

/// What the merge-list display reads from an ebuild's fetch metadata
/// (`resolver/output.py` `Display`): `getfetchsizes`, plus whether RESTRICT
/// holds `fetch` and PROPERTIES holds `interactive` under the package's USE.
#[derive(Debug, Default)]
pub(crate) struct DisplayFetchInfo {
    /// `portdbapi.getfetchsizes`: the distfiles left to download and their
    /// remaining sizes.
    pub sizes: BTreeMap<String, u64>,
    pub fetch_restrict: bool,
    pub interactive: bool,
    /// A binary package from a binhost (`pkg.remote`).
    pub remote_binary: bool,
}

/// `Display.set_pkg_info` and `verbose_size` for a binary package
/// (output.py:303-332, 633-648): `bindbapi.getfetchsizes` lists the
/// package file under its basename with the binhost's SIZE only when it
/// must be downloaded (bintree.py:460-490); a built package is never
/// fetch-restricted; `interactive` comes from its PROPERTIES reduced with
/// the built USE.
pub(crate) fn binary_display_fetch_info(
    metadata: &crate::dbapi::PackageMetadata,
) -> DisplayFetchInfo {
    let mut info = DisplayFetchInfo {
        remote_binary: crate::depgraph::is_remote_binary(metadata),
        ..DisplayFetchInfo::default()
    };
    let enabled_use: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
    info.interactive = metadata
        .deps
        .get("PROPERTIES")
        .and_then(|value| reduced_tokens(value, &enabled_use, "PROPERTIES").ok())
        .unwrap_or_default()
        .iter()
        .any(|token| token == "interactive");
    if info.remote_binary
        && let (Some(size), Some(path)) = (
            metadata
                .raw("SIZE")
                .and_then(|size| size.trim().parse::<u64>().ok()),
            metadata.raw("PATH"),
        )
    {
        let name = path.rsplit('/').next().unwrap_or(path);
        info.sizes.insert(name.to_string(), size);
    }
    info
}

/// `portdbapi.getfetchsizes(cpv, useflags=...)` and the RESTRICT/PROPERTIES
/// checks of `Display.__call__`. getfetchsizes skips a distfile the
/// Manifest has no size for (no Manifest at all gives `{}`), counts the
/// bytes not yet in DISTDIR, and counts the full size again when the file
/// there is larger than the Manifest says (corrupt).
pub(crate) fn display_fetch_info(
    session: &Session,
    resolve_params: &ResolveParams,
    cpv: &str,
) -> DisplayFetchInfo {
    let mut info = DisplayFetchInfo::default();
    let Some(metadata) = session.available.metadata(cpv) else {
        return info;
    };
    let enabled_use = resolve_params.effective_use_for(cpv, metadata);
    let tokens = |key: &str| {
        metadata
            .deps
            .get(key)
            .and_then(|value| reduced_tokens(value, &enabled_use, key).ok())
            .unwrap_or_default()
    };
    info.fetch_restrict = tokens("RESTRICT").iter().any(|token| token == "fetch");
    info.interactive = tokens("PROPERTIES")
        .iter()
        .any(|token| token == "interactive");
    let Some(src_uri) = metadata.deps.get("SRC_URI") else {
        return info;
    };
    let Ok(sources) = parse_sources(
        src_uri,
        &enabled_use,
        metadata.eapi.as_deref().unwrap_or("0"),
    ) else {
        return info;
    };
    if sources.is_empty() {
        return info;
    }
    let Ok(manifest) = load_manifest(session, cpv) else {
        return info;
    };
    let distdir = session.eroot.canonicalize().ok().and_then(|root| {
        let configured = session
            .variables
            .get("DISTDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("var/cache/distfiles"));
        let configured = within_root(&root, &session.eroot, configured);
        rooted_relative_path(&configured)
            .ok()
            .map(|relative| root.join(relative))
    });
    let readonly_distdirs = configured_readonly_distdirs(session).unwrap_or_default();
    for source in sources {
        let Some(entry) = manifest
            .entry(&source.filename)
            .filter(|entry| entry.kind == ManifestType::Dist)
        else {
            continue;
        };
        let existing = existing_distfile_size(
            distdir.as_deref(),
            &readonly_distdirs,
            &source.filename,
            entry.size,
        );
        if entry.size > existing {
            info.sizes.insert(source.filename, entry.size - existing);
        } else if entry.size < existing {
            info.sizes.insert(source.filename, entry.size);
        }
    }
    info
}

/// The bytes of `filename` getfetchsizes counts as already downloaded
/// (porttree.py:991-1026): the DISTDIR file only when its size is the
/// Manifest's, else the partial `.__download__` file (fetch.py:63), else a
/// complete copy in a PORTAGE_RO_DISTDIRS directory, else nothing.
fn existing_distfile_size(
    distdir: Option<&Path>,
    readonly_distdirs: &[PathBuf],
    filename: &str,
    fetch_size: u64,
) -> u64 {
    if let Some(distdir) = distdir {
        let complete = fs::metadata(distdir.join(filename))
            .ok()
            .filter(|stat| stat.len() == fetch_size);
        let partial = || fs::metadata(distdir.join(format!("{filename}.__download__"))).ok();
        if let Some(stat) = complete.or_else(partial) {
            return stat.len();
        }
    }
    let readonly_copy = readonly_distdirs.iter().any(|readonly| {
        fs::metadata(readonly.join(filename)).is_ok_and(|stat| stat.len() == fetch_size)
    });
    if readonly_copy { fetch_size } else { 0 }
}

fn configured_mirrors(session: &Session) -> Result<Vec<String>, FetchError> {
    let Some(value) = session.variables.get("GENTOO_MIRRORS") else {
        return Ok(Vec::new());
    };
    shell_words::split(value)
        .map_err(|error| fetch_config_error(format!("invalid GENTOO_MIRRORS: {error}")))
}

fn named_mirrors(policy: crate::config::MirrorPolicy) -> BTreeMap<String, Vec<String>> {
    let mut mirrors = policy.custom;
    for (name, values) in policy.third_party {
        let selected = mirrors.entry(name).or_default();
        for value in values {
            if !selected.contains(&value) {
                selected.push(value);
            }
        }
    }
    mirrors
}

fn valid_mirror_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn source_candidates(
    source: &Source,
    mirrors: &[String],
    named_mirrors: &BTreeMap<String, Vec<String>>,
    mirror_path: &str,
    restrictions: &FetchRestrictions,
    runtime: FetchRuntime,
) -> Result<Vec<FetchCandidate>, FetchError> {
    let mut mirror_candidates = Vec::new();
    if !restrictions.mirror {
        for mirror in mirrors {
            if restrictions.fetch && !is_local_location(mirror) {
                continue;
            }
            if let Some(uri) = mirror_uri(mirror, mirror_path) {
                push_unique_candidate(&mut mirror_candidates, uri, true);
            }
        }
    }
    rotate_mirrors(
        &mut mirror_candidates,
        runtime.seed,
        &source.filename,
        "gentoo",
    );

    let mut primary_candidates = Vec::new();
    for raw_uri in &source.uris {
        let (uri, override_fetch, explicit_mirror) =
            if let Some(uri) = raw_uri.strip_prefix("fetch+") {
                (uri, true, false)
            } else if let Some(uri) = raw_uri.strip_prefix("mirror+") {
                (uri, true, true)
            } else {
                (raw_uri.as_str(), false, false)
            };
        if let Some((name, path)) = parse_named_mirror_uri(uri)? {
            if let Some(locations) = named_mirrors.get(name) {
                let mut expanded = Vec::new();
                for location in locations {
                    if let Some(uri) = mirror_uri(location, path) {
                        push_unique_candidate(&mut expanded, uri, true);
                    }
                }
                rotate_mirrors(&mut expanded, runtime.seed, &source.filename, name);
                extend_unique_candidates(&mut primary_candidates, expanded);
            }
            continue;
        }
        if restrictions.fetch && !override_fetch {
            continue;
        }
        push_unique_candidate(&mut primary_candidates, uri.to_string(), explicit_mirror);
    }

    if restrictions.primary_first {
        extend_unique_candidates(&mut primary_candidates, mirror_candidates);
        Ok(primary_candidates)
    } else {
        extend_unique_candidates(&mut mirror_candidates, primary_candidates);
        Ok(mirror_candidates)
    }
}

fn parse_named_mirror_uri(uri: &str) -> Result<Option<(&str, &str)>, FetchError> {
    let Some(rest) = uri.strip_prefix("mirror://") else {
        return Ok(None);
    };
    let Some((name, path)) = rest.split_once('/') else {
        return Err(fetch_config_error(format!(
            "invalid named mirror URI: {}",
            redact_uri(uri)
        )));
    };
    if !valid_mirror_name(name)
        || path.is_empty()
        || path.len() > 4096
        || path.split('/').any(|component| {
            component.is_empty()
                || matches!(component, "." | "..")
                || component.chars().any(char::is_control)
        })
    {
        return Err(fetch_config_error(format!(
            "unsafe named mirror URI: {}",
            redact_uri(uri)
        )));
    }
    Ok(Some((name, path)))
}

fn push_unique_candidate(values: &mut Vec<FetchCandidate>, uri: String, mirror: bool) {
    if !values.iter().any(|candidate| candidate.uri == uri) {
        values.push(FetchCandidate { uri, mirror });
    }
}

fn extend_unique_candidates(
    values: &mut Vec<FetchCandidate>,
    candidates: impl IntoIterator<Item = FetchCandidate>,
) {
    for candidate in candidates {
        push_unique_candidate(values, candidate.uri, candidate.mirror);
    }
}

fn rotate_mirrors(values: &mut [FetchCandidate], seed: u64, filename: &str, group: &str) {
    if values.len() < 2 {
        return;
    }
    let mut digest = Sha256::new();
    digest.update(seed.to_be_bytes());
    digest.update(filename.as_bytes());
    digest.update([0]);
    digest.update(group.as_bytes());
    let digest = digest.finalize();
    let offset = u64::from_be_bytes(digest[..8].try_into().expect("SHA256 has eight bytes"))
        % values.len() as u64;
    values.rotate_left(offset as usize);
}

fn mirror_uri(base: &str, filename: &str) -> Option<String> {
    if base.is_empty() {
        return None;
    }
    if [
        "http://", "https://", "ftp://", "ftps://", "sftp://", "ssh://", "rsync://", "file://",
    ]
    .iter()
    .any(|scheme| base.starts_with(scheme))
    {
        return Some(format!("{}/{}", base.trim_end_matches('/'), filename));
    }
    let path = Path::new(base);
    path.is_absolute()
        .then(|| path.join(filename).to_string_lossy().into_owned())
}

fn has_fetchable_location(uri: &str) -> bool {
    let uri = uri
        .strip_prefix("fetch+")
        .or_else(|| uri.strip_prefix("mirror+"))
        .unwrap_or(uri);
    uri.contains("://") || Path::new(uri).is_absolute()
}

fn is_local_location(uri: &str) -> bool {
    uri.starts_with("file://") || Path::new(uri).is_absolute()
}

fn filename_from_uri(uri: &str) -> Option<String> {
    let uri = uri
        .strip_prefix("fetch+")
        .or_else(|| uri.strip_prefix("mirror+"))
        .unwrap_or(uri);
    let without_fragment = uri.split(['?', '#']).next().unwrap_or(uri);
    let filename = without_fragment
        .rsplit('/')
        .next()
        .unwrap_or(without_fragment);
    (!filename.is_empty()).then(|| filename.to_string())
}

fn validated_distfile_name(name: &str) -> Result<String, FetchError> {
    let path = Path::new(name);
    let valid = !name.is_empty()
        && name.len() <= 250
        && name != "->"
        && name != "||"
        && !name.ends_with('?')
        && !name.chars().any(char::is_control)
        && path.components().count() == 1
        && matches!(path.components().next(), Some(Component::Normal(_)));
    if !valid {
        return Err(fetch_config_error(format!("unsafe distfile name '{name}'")));
    }
    Ok(name.to_string())
}

fn fetch_source(
    session: &Session,
    filename: &str,
    candidates: &[FetchCandidate],
    distdir: &Path,
    readonly_distdirs: &[PathBuf],
    command_templates: &BTreeMap<String, String>,
    manifest: &Manifest,
    fetch_restricted: bool,
    runtime: FetchRuntime,
) -> Result<(), FetchError> {
    let entry = manifest
        .entries_of(ManifestType::Dist)
        .into_iter()
        .find(|entry| entry.name == filename)
        .ok_or_else(|| {
            FetchError::Verification(ManifestError::UnknownFile(filename.to_string()))
        })?;
    if entry.size > MAX_DISTFILE_BYTES {
        return Err(FetchError::Io(format!(
            "'{filename}' exceeds the {MAX_DISTFILE_BYTES}-byte fetch limit"
        )));
    }
    if entry.size == 0 {
        return Err(FetchError::Io(format!(
            "zero-byte distfile '{filename}' is invalid"
        )));
    }

    let destination = distdir.join(filename);
    let partial = distdir.join(format!("{filename}.part"));

    if verified_destination_file(
        &session.eroot,
        distdir,
        readonly_distdirs,
        &destination,
        filename,
        manifest,
    )? {
        return Ok(());
    }
    ensure_safe_directory(distdir, Path::new(".locks/.internal"))?;
    let lock_path = Path::new(".locks").join(filename);
    let _lock = AdvisoryLock::acquire(distdir, &lock_path)
        .map_err(|error| FetchError::Io(format!("{}: {error}", lock_path.display())))?;
    if verified_destination_file(
        &session.eroot,
        distdir,
        readonly_distdirs,
        &destination,
        filename,
        manifest,
    )? {
        return Ok(());
    }
    remove_unverified_readonly_link(
        &session.eroot,
        distdir,
        readonly_distdirs,
        &destination,
        filename,
    )?;
    validate_output_path(&partial)?;
    normalize_partial(&partial, entry.size)?;
    if verified_regular_file(&partial, filename, manifest)? {
        return activate_partial(&partial, &destination);
    }
    for readonly_distdir in readonly_distdirs {
        let source = readonly_distdir.join(filename);
        if verified_regular_file(&source, filename, manifest)? {
            if activate_readonly_symlink(
                &session.eroot,
                distdir,
                readonly_distdir,
                &source,
                &destination,
                filename,
            )? {
                return Ok(());
            }
            truncate_partial(&partial)?;
            download_file(&source, &partial, entry.size)?;
            manifest.verify_distfile(filename, &partial)?;
            return activate_partial(&partial, &destination);
        }
    }

    if candidates.is_empty() {
        let reason = if fetch_restricted {
            format!(
                "RESTRICT=fetch prevents automatic download of '{filename}'; place it in DISTDIR"
            )
        } else {
            format!("no usable source or mirror is available for '{filename}'")
        };
        return Err(FetchError::Io(reason));
    }

    let mut tried = Vec::new();
    let mut last_verification = None;
    let mut last_transport_error = None;
    let mirror_failures = load_mirror_failures(distdir)?;
    let digests = entry
        .hashes
        .iter()
        .map(|(name, value)| format!("{}:{value}", name.to_ascii_lowercase()))
        .collect::<Vec<_>>()
        .join(" ");
    for candidate in candidates {
        let uri = &candidate.uri;
        tried.push(redact_uri(uri));
        let failure_key =
            (candidate.mirror && !is_local_location(uri)).then(|| mirror_failure_key(uri));
        if failure_key.as_ref().is_some_and(|key| {
            mirror_failures
                .get(key)
                .is_some_and(|failure| failure.retry_after > runtime.now)
        }) {
            continue;
        }
        let mut candidate_failed = false;
        for _ in 0..FETCH_ATTEMPTS {
            match download_candidate(
                session,
                command_templates,
                uri,
                &partial,
                entry.size,
                &digests,
            ) {
                Ok(()) => match manifest.verify_distfile(filename, &partial) {
                    Ok(()) => {
                        if let Some(key) = &failure_key {
                            clear_mirror_failure(distdir, key)?;
                        }
                        return activate_partial(&partial, &destination);
                    }
                    Err(error) => {
                        candidate_failed = true;
                        last_verification = Some(error);
                        truncate_partial(&partial)?;
                        break;
                    }
                },
                Err(error) => {
                    candidate_failed = true;
                    last_transport_error = Some(error.to_string());
                    if partial_size(&partial)? >= entry.size {
                        truncate_partial(&partial)?;
                    }
                }
            }
        }
        if candidate_failed && let Some(key) = &failure_key {
            record_mirror_failure(distdir, key, runtime.now)?;
        }
    }

    if let Some(error) = last_verification {
        Err(FetchError::Verification(error))
    } else if let Some(error) = last_transport_error {
        Err(FetchError::Io(format!(
            "all sources failed for '{filename}' (tried {}): {error}",
            tried.join(", ")
        )))
    } else {
        Err(FetchError::AllSourcesFailed {
            filename: filename.to_string(),
            tried,
        })
    }
}

fn mirror_failure_key(uri: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(uri.as_bytes());
    format!("{:x}", digest.finalize())
}

fn load_mirror_failures(distdir: &Path) -> Result<BTreeMap<String, MirrorFailure>, FetchError> {
    let path = distdir.join(MIRROR_FAILURE_CACHE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(FetchError::Io(format!(
                "unsafe mirror failure cache: {}",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(FetchError::Io(format!("{}: {error}", path.display()))),
    }
    let text = read_text_bounded(&path, MAX_MIRROR_FAILURE_CACHE_BYTES)?;
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Ok(BTreeMap::new());
    };
    let Some(entries) = value.get("failures").and_then(serde_json::Value::as_object) else {
        return Ok(BTreeMap::new());
    };
    let mut failures = BTreeMap::new();
    for (key, value) in entries {
        if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let Some(count) = value.get("count").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let Some(retry_after) = value.get("retry_after").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        failures.insert(
            key.clone(),
            MirrorFailure {
                failures: count.min(32) as u32,
                retry_after,
            },
        );
    }
    Ok(failures)
}

fn record_mirror_failure(distdir: &Path, key: &str, now: u64) -> Result<(), FetchError> {
    update_mirror_failures(distdir, |failures| {
        let count = failures
            .get(key)
            .map_or(1, |failure| failure.failures.saturating_add(1).min(32));
        let multiplier = 1u64 << count.saturating_sub(1).min(16);
        let delay = MIRROR_BACKOFF_INITIAL_SECONDS
            .saturating_mul(multiplier)
            .min(MIRROR_BACKOFF_MAX_SECONDS);
        failures.insert(
            key.to_string(),
            MirrorFailure {
                failures: count,
                retry_after: now.saturating_add(delay),
            },
        );
    })
}

fn clear_mirror_failure(distdir: &Path, key: &str) -> Result<(), FetchError> {
    update_mirror_failures(distdir, |failures| {
        failures.remove(key);
    })
}

fn update_mirror_failures(
    distdir: &Path,
    update: impl FnOnce(&mut BTreeMap<String, MirrorFailure>),
) -> Result<(), FetchError> {
    ensure_safe_directory(distdir, Path::new(".locks"))?;
    let _lock = AdvisoryLock::acquire(distdir, Path::new(MIRROR_FAILURE_LOCK))
        .map_err(|error| FetchError::Io(format!("{MIRROR_FAILURE_LOCK}: {error}")))?;
    let mut failures = load_mirror_failures(distdir)?;
    update(&mut failures);
    write_mirror_failures(distdir, &failures)
}

fn write_mirror_failures(
    distdir: &Path,
    failures: &BTreeMap<String, MirrorFailure>,
) -> Result<(), FetchError> {
    let mut entries = serde_json::Map::new();
    for (key, failure) in failures {
        entries.insert(
            key.clone(),
            serde_json::json!({
                "count": failure.failures,
                "retry_after": failure.retry_after,
            }),
        );
    }
    let payload = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "failures": entries,
    }))
    .map_err(|error| fetch_config_error(format!("mirror failure cache: {error}")))?;
    if payload.len() as u64 > MAX_MIRROR_FAILURE_CACHE_BYTES {
        return Err(fetch_config_error(
            "mirror failure cache exceeds size limit",
        ));
    }
    let path = distdir.join(MIRROR_FAILURE_CACHE);
    let partial = distdir.join(MIRROR_FAILURE_CACHE_PART);
    validate_output_path(&path)?;
    validate_output_path(&partial)?;
    let mut file = secure_open(&partial, false)
        .map_err(|error| FetchError::Io(format!("{}: {error}", partial.display())))?;
    file.write_all(&payload)
        .and_then(|()| file.sync_all())
        .map_err(|error| FetchError::Io(format!("{}: {error}", partial.display())))?;
    fs::rename(&partial, &path)
        .map_err(|error| FetchError::Io(format!("{}: {error}", path.display())))
}

fn verified_destination_file(
    root: &Path,
    distdir: &Path,
    readonly_distdirs: &[PathBuf],
    path: &Path,
    filename: &str,
    manifest: &Manifest,
) -> Result<bool, FetchError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let Some(target) =
                safe_readonly_link_target(root, distdir, readonly_distdirs, path, filename)?
            else {
                return Err(FetchError::Io(format!(
                    "unsafe distfile symlink: {}",
                    path.display()
                )));
            };
            Ok(manifest.verify_distfile(filename, &target).is_ok())
        }
        Ok(metadata) if metadata.is_file() => Ok(manifest.verify_distfile(filename, path).is_ok()),
        Ok(_) => Err(FetchError::Io(format!(
            "unsafe non-regular fetch path: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(FetchError::Io(format!("{}: {error}", path.display()))),
    }
}

fn remove_unverified_readonly_link(
    root: &Path,
    distdir: &Path,
    readonly_distdirs: &[PathBuf],
    path: &Path,
    filename: &str,
) -> Result<(), FetchError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(FetchError::Io(format!("{}: {error}", path.display()))),
    };
    if !metadata.file_type().is_symlink() {
        return Ok(());
    }
    if safe_readonly_link_target(root, distdir, readonly_distdirs, path, filename)?.is_none() {
        return Err(FetchError::Io(format!(
            "unsafe distfile symlink: {}",
            path.display()
        )));
    }
    fs::remove_file(path).map_err(|error| FetchError::Io(format!("{}: {error}", path.display())))
}

fn safe_readonly_link_target(
    root: &Path,
    distdir: &Path,
    readonly_distdirs: &[PathBuf],
    link: &Path,
    filename: &str,
) -> Result<Option<PathBuf>, FetchError> {
    let target = fs::read_link(link)
        .map_err(|error| FetchError::Io(format!("{}: {error}", link.display())))?;
    if !target.is_absolute() {
        return Ok(None);
    }
    for readonly_distdir in readonly_distdirs {
        let expected = readonly_distdir.join(filename);
        if target == expected && safe_zero_copy_source(root, distdir, readonly_distdir, &expected)?
        {
            return Ok(Some(expected));
        }
    }
    Ok(None)
}

#[cfg(unix)]
fn activate_readonly_symlink(
    root: &Path,
    distdir: &Path,
    readonly_distdir: &Path,
    source: &Path,
    destination: &Path,
    filename: &str,
) -> Result<bool, FetchError> {
    use std::os::unix::fs::symlink;

    if !safe_zero_copy_source(root, distdir, readonly_distdir, source)? {
        return Ok(false);
    }
    validate_output_path(destination)?;
    let id = SYMLINK_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let partial = distdir.join(format!(".{filename}.link.{}.{id}", std::process::id()));
    validate_output_path(&partial)?;
    if symlink(source, &partial).is_err() {
        return Ok(false);
    }
    match fs::rename(&partial, destination) {
        Ok(()) => Ok(true),
        Err(_) => {
            let _ = fs::remove_file(&partial);
            Ok(false)
        }
    }
}

#[cfg(not(unix))]
fn activate_readonly_symlink(
    _root: &Path,
    _distdir: &Path,
    _readonly_distdir: &Path,
    _source: &Path,
    _destination: &Path,
    _filename: &str,
) -> Result<bool, FetchError> {
    Ok(false)
}

#[cfg(unix)]
fn safe_zero_copy_source(
    root: &Path,
    distdir: &Path,
    readonly_distdir: &Path,
    source: &Path,
) -> Result<bool, FetchError> {
    use std::os::unix::fs::MetadataExt;

    let root = root
        .canonicalize()
        .map_err(|error| FetchError::Io(format!("{}: {error}", root.display())))?;
    let distdir = distdir
        .canonicalize()
        .map_err(|error| FetchError::Io(format!("{}: {error}", distdir.display())))?;
    let readonly_distdir = readonly_distdir
        .canonicalize()
        .map_err(|error| FetchError::Io(format!("{}: {error}", readonly_distdir.display())))?;
    if !distdir.starts_with(&root)
        || !readonly_distdir.starts_with(&root)
        || source.parent() != Some(readonly_distdir.as_path())
    {
        return Ok(false);
    }
    let root_metadata = fs::symlink_metadata(&root)
        .map_err(|error| FetchError::Io(format!("{}: {error}", root.display())))?;
    let owner = root_metadata.uid();
    if !trusted_directory_chain(&root, &distdir, owner)?
        || !trusted_directory_chain(&root, &readonly_distdir, owner)?
    {
        return Ok(false);
    }
    let readonly_metadata = fs::symlink_metadata(&readonly_distdir)
        .map_err(|error| FetchError::Io(format!("{}: {error}", readonly_distdir.display())))?;
    if readonly_metadata.mode() & 0o222 != 0 {
        return Ok(false);
    }
    let source_metadata = fs::symlink_metadata(source)
        .map_err(|error| FetchError::Io(format!("{}: {error}", source.display())))?;
    Ok(source_metadata.is_file()
        && !source_metadata.file_type().is_symlink()
        && source_metadata.uid() == owner
        && source_metadata.mode() & 0o022 == 0)
}

#[cfg(not(unix))]
fn safe_zero_copy_source(
    _root: &Path,
    _distdir: &Path,
    _readonly_distdir: &Path,
    _source: &Path,
) -> Result<bool, FetchError> {
    Ok(false)
}

#[cfg(unix)]
fn trusted_directory_chain(root: &Path, path: &Path, owner: u32) -> Result<bool, FetchError> {
    let relative = match path.strip_prefix(root) {
        Ok(relative) => relative,
        Err(_) => return Ok(false),
    };
    let mut current = root.to_path_buf();
    if !trusted_directory(&current, owner)? {
        return Ok(false);
    }
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Ok(false);
        };
        current.push(component);
        if !trusted_directory(&current, owner)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(unix)]
fn trusted_directory(path: &Path, owner: u32) -> Result<bool, FetchError> {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::symlink_metadata(path)
        .map_err(|error| FetchError::Io(format!("{}: {error}", path.display())))?;
    Ok(!metadata.file_type().is_symlink()
        && metadata.is_dir()
        && metadata.uid() == owner
        && metadata.mode() & 0o022 == 0)
}

fn verified_regular_file(
    path: &Path,
    filename: &str,
    manifest: &Manifest,
) -> Result<bool, FetchError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(
            FetchError::Io(format!("unsafe non-regular fetch path: {}", path.display())),
        ),
        Ok(_) => Ok(manifest.verify_distfile(filename, path).is_ok()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(FetchError::Io(format!("{}: {error}", path.display()))),
    }
}

fn validate_output_path(path: &Path) -> Result<(), FetchError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(
            FetchError::Io(format!("unsafe non-regular fetch path: {}", path.display())),
        ),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(FetchError::Io(format!("{}: {error}", path.display()))),
    }
}

fn normalize_partial(path: &Path, expected_size: u64) -> Result<(), FetchError> {
    if partial_size(path)? > expected_size {
        truncate_partial(path)?;
    }
    Ok(())
}

fn partial_size(path: &Path) -> Result<u64, FetchError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(
            FetchError::Io(format!("unsafe non-regular fetch path: {}", path.display())),
        ),
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(FetchError::Io(format!("{}: {error}", path.display()))),
    }
}

fn truncate_partial(path: &Path) -> Result<(), FetchError> {
    secure_open(path, false)
        .and_then(|file| file.set_len(0))
        .map_err(|error| FetchError::Io(format!("{}: {error}", path.display())))
}

fn activate_partial(partial: &Path, destination: &Path) -> Result<(), FetchError> {
    validate_output_path(destination)?;
    fs::rename(partial, destination)
        .map_err(|error| FetchError::Io(format!("{}: {error}", destination.display())))
}

fn download_candidate(
    session: &Session,
    command_templates: &BTreeMap<String, String>,
    uri: &str,
    partial: &Path,
    expected_size: u64,
    digests: &str,
) -> Result<(), FetchError> {
    if let Some(path) = local_uri_path(uri) {
        download_file(&path, partial, expected_size)
    } else {
        let protocol = validated_remote_protocol(uri)?;
        let resume = partial_size(partial)? > 0;
        let configured =
            configured_fetch_command(command_templates, protocol, resume).or_else(|| {
                if resume {
                    configured_fetch_command(command_templates, protocol, false)
                } else {
                    None
                }
            });
        let unsafe_secure_shell_template = matches!(protocol, "ssh" | "sftp")
            && configured
                .as_ref()
                .is_some_and(|(_, template)| configured_command_invokes_shell(template));
        if configured.is_some() && !unsafe_secure_shell_template {
            return crate::runtime::block_on(download_configured(
                session,
                command_templates,
                protocol,
                uri,
                partial,
                expected_size,
                digests,
            ));
        }
        crate::runtime::block_on(async {
            match protocol {
                "http" | "https" => download_curl(uri, partial, expected_size, "=http,https").await,
                "ftp" | "ftps" => download_curl(uri, partial, expected_size, "=ftp,ftps").await,
                "sftp" => download_curl(uri, partial, expected_size, "=sftp").await,
                "ssh" => download_ssh(uri, partial, expected_size).await,
                "rsync" => download_rsync(uri, partial, expected_size).await,
                _ => unreachable!("validated protocol is exhaustive"),
            }
        })
    }
}

fn validated_remote_protocol(uri: &str) -> Result<&str, FetchError> {
    if uri.len() > 16 * 1024
        || uri
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(fetch_config_error(format!(
            "unsafe source URI: {}",
            redact_uri(uri)
        )));
    }
    let Some((protocol, rest)) = uri.split_once("://") else {
        return Err(fetch_config_error(format!(
            "source URI has no protocol: {}",
            redact_uri(uri)
        )));
    };
    if !matches!(
        protocol,
        "http" | "https" | "ftp" | "ftps" | "sftp" | "ssh" | "rsync"
    ) || rest.is_empty()
    {
        return Err(fetch_config_error(format!(
            "unsupported source protocol: {}",
            redact_uri(uri)
        )));
    }
    let without_query = rest.split(['?', '#']).next().unwrap_or(rest);
    let (authority, path) = without_query.split_once('/').unwrap_or((without_query, ""));
    if authority.is_empty()
        || authority.len() > 1024
        || path.len() > 8192
        || path
            .split('/')
            .any(|component| matches!(component, "." | ".."))
        || path.contains('\\')
    {
        return Err(fetch_config_error(format!(
            "unsafe source URI path: {}",
            redact_uri(uri)
        )));
    }
    if matches!(protocol, "rsync" | "ssh")
        && (uri.contains('?')
            || uri.contains('#')
            || (protocol == "rsync"
                && authority
                    .rsplit_once('@')
                    .is_some_and(|(user, _)| user.contains(':'))))
    {
        return Err(fetch_config_error(format!(
            "unsafe {protocol} URI: {}",
            redact_uri(uri)
        )));
    }
    Ok(protocol)
}

fn load_fetch_command_templates(session: &Session) -> Result<BTreeMap<String, String>, FetchError> {
    let mut templates: BTreeMap<String, String> = session
        .variables
        .iter()
        .filter(|(name, _)| fetch_command_variable(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut paths = vec![
        session
            .config_root
            .join("usr/share/portage/config/make.globals"),
    ];
    let make_conf = session.config_root.join("etc/portage/make.conf");
    if make_conf.is_dir() {
        let mut fragments = fs::read_dir(&make_conf)
            .map_err(|error| FetchError::Io(format!("{}: {error}", make_conf.display())))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| FetchError::Io(format!("{}: {error}", make_conf.display())))?;
        fragments.sort_by_key(|entry| entry.file_name());
        paths.extend(fragments.into_iter().map(|entry| entry.path()));
    } else {
        paths.push(make_conf);
    }

    let mut expansion = session.variables.clone();
    for name in ["URI", "DISTDIR", "FILE", "DIGESTS", "PORTAGE_SSH_OPTS"] {
        expansion.insert(name.to_string(), format!("${{{name}}}"));
    }
    for path in paths {
        let text = match read_text_bounded(&path, 1024 * 1024) {
            Ok(text) => text,
            Err(FetchError::Io(_)) if !path.exists() => continue,
            Err(error) => return Err(error),
        };
        let parsed = crate::config::getconfig(&text, false, &std::collections::HashMap::new())
            .map_err(|error| FetchError::Io(format!("{}: {error}", path.display())))?;
        for (name, value) in parsed {
            if fetch_command_variable(&name) {
                templates.insert(name, crate::config::varexpand(&value, &expansion));
            }
        }
    }
    Ok(templates)
}

fn fetch_command_variable(name: &str) -> bool {
    name == "FETCHCOMMAND"
        || name == "RESUMECOMMAND"
        || name.starts_with("FETCHCOMMAND_")
        || name.starts_with("RESUMECOMMAND_")
}

fn configured_fetch_command<'a>(
    command_templates: &'a BTreeMap<String, String>,
    protocol: &str,
    resume: bool,
) -> Option<(String, &'a str)> {
    let prefix = if resume {
        "RESUMECOMMAND"
    } else {
        "FETCHCOMMAND"
    };
    let protocol_key = format!("{prefix}_{}", protocol.to_ascii_uppercase());
    command_templates
        .get(&protocol_key)
        .filter(|value| !value.trim().is_empty())
        .map(|value| (protocol_key, value.as_str()))
        .or_else(|| {
            command_templates
                .get(prefix)
                .filter(|value| !value.trim().is_empty())
                .map(|value| (prefix.to_string(), value.as_str()))
        })
}

fn configured_command_invokes_shell(template: &str) -> bool {
    let Ok(tokens) = shell_words::split(template) else {
        return false;
    };
    let Some(executable) = tokens.first() else {
        return false;
    };
    let executable = Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(executable);
    matches!(
        executable,
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "fish" | "env"
    )
}

async fn download_configured(
    session: &Session,
    command_templates: &BTreeMap<String, String>,
    protocol: &str,
    uri: &str,
    partial: &Path,
    expected_size: u64,
    digests: &str,
) -> Result<(), FetchError> {
    let mut resume = partial_size(partial)? > 0;
    let configured = configured_fetch_command(command_templates, protocol, resume).or_else(|| {
        if resume {
            resume = false;
            configured_fetch_command(command_templates, protocol, false)
        } else {
            None
        }
    });
    let Some((name, template)) = configured else {
        return Err(fetch_config_error(format!(
            "no configured command for protocol '{protocol}'"
        )));
    };
    if !resume && partial_size(partial)? > 0 {
        truncate_partial(partial)?;
    }
    let argv = expand_fetch_command(session, &name, template, uri, partial, digests)?;
    run_bounded_command(&argv, partial, expected_size, &name).await
}

fn expand_fetch_command(
    session: &Session,
    name: &str,
    template: &str,
    uri: &str,
    partial: &Path,
    digests: &str,
) -> Result<Vec<String>, FetchError> {
    if template.len() > 64 * 1024
        || template.contains("$(")
        || template.contains('`')
        || template.chars().any(|character| character.is_control())
    {
        return Err(fetch_config_error(format!("unsafe {name} template")));
    }
    if !template.contains("${URI}") || !template.contains("${FILE}") {
        return Err(fetch_config_error(format!(
            "{name} must contain ${{URI}} and ${{FILE}}"
        )));
    }
    let distdir = partial
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(|| fetch_config_error("fetch command DISTDIR is not valid UTF-8"))?;
    let file = partial
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| fetch_config_error("fetch command FILE is not valid UTF-8"))?;
    let ssh_opts = session
        .variables
        .get("PORTAGE_SSH_OPTS")
        .map(String::as_str)
        .unwrap_or("");
    let tokens = shell_words::split(template)
        .map_err(|error| fetch_config_error(format!("invalid {name}: {error}")))?;
    if tokens.is_empty() || tokens.len() > 128 {
        return Err(fetch_config_error(format!("invalid {name} argument count")));
    }
    let mut argv = Vec::with_capacity(tokens.len());
    for token in tokens {
        let expanded = token
            .replace("${URI}", uri)
            .replace("${DISTDIR}", distdir)
            .replace("${FILE}", file)
            .replace("${DIGESTS}", digests)
            .replace("${PORTAGE_SSH_OPTS}", ssh_opts);
        if expanded.len() > 64 * 1024 || expanded.contains("${") || expanded.contains('\0') {
            return Err(fetch_config_error(format!(
                "unsupported placeholder in {name}"
            )));
        }
        argv.push(expanded);
    }
    let executable = Path::new(&argv[0])
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&argv[0]);
    if matches!(
        executable,
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "fish" | "env"
    ) {
        return Err(fetch_config_error(format!(
            "{name} may not invoke a shell interpreter"
        )));
    }
    Ok(argv)
}

/// Runs a fetch command whose output file is checked every 10 ms while it
/// runs: a symlink, a non-file or an oversized output kills its process
/// group, as does the 300 s deadline.
async fn run_bounded_command(
    argv: &[String],
    partial: &Path,
    expected_size: u64,
    label: &str,
) -> Result<(), FetchError> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(partial.parent().unwrap_or_else(|| Path::new("/")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_bounded_child(&mut command, expected_size)?;
    let mut child = spawn(command).map_err(|error| FetchError::Io(format!("{label}: {error}")))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Ok(status) = tokio::time::timeout(Duration::from_millis(10), child.wait()).await {
            break status.map_err(|error| FetchError::Io(format!("{label}: {error}")))?;
        }
        match fs::symlink_metadata(partial) {
            Ok(metadata)
                if metadata.file_type().is_symlink()
                    || !metadata.is_file()
                    || metadata.len() > expected_size =>
            {
                terminate_bounded_child(&mut child).await;
                return Err(FetchError::Io(format!(
                    "{label} produced an unsafe or oversized output"
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                terminate_bounded_child(&mut child).await;
                return Err(FetchError::Io(format!("{}: {error}", partial.display())));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            terminate_bounded_child(&mut child).await;
            return Err(FetchError::Io(format!("{label} timed out")));
        }
    };
    if !status.success() {
        return Err(FetchError::Io(format!("{label} failed ({status})")));
    }
    validate_output_path(partial)?;
    let size = partial_size(partial)?;
    if size > expected_size {
        return Err(FetchError::Io(format!(
            "{label} output exceeds Manifest size"
        )));
    }
    File::open(partial)
        .and_then(|file| file.sync_all())
        .map_err(|error| FetchError::Io(format!("{}: {error}", partial.display())))
}

#[cfg(target_os = "linux")]
fn configure_bounded_child(command: &mut Command, expected_size: u64) -> Result<(), FetchError> {
    use std::os::unix::process::CommandExt;

    command.process_group(0);
    crate::sync::set_command_file_size_limit(command, expected_size);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn configure_bounded_child(_command: &mut Command, _expected_size: u64) -> Result<(), FetchError> {
    Ok(())
}

/// Starts a fetch child on the runtime.
fn spawn(command: Command) -> std::io::Result<tokio::process::Child> {
    let _runtime = crate::runtime::handle().enter();
    tokio::process::Command::from(command).spawn()
}

async fn terminate_bounded_child(child: &mut tokio::process::Child) {
    #[cfg(target_os = "linux")]
    if let Some(pid) = child.id() {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        // SAFETY: kill(2) with the negated pid of our own child's process group.
        let _ = unsafe { kill(-(pid as i32), SIGKILL) };
    }
    let _ = child.kill().await;
}

fn local_uri_path(uri: &str) -> Option<PathBuf> {
    if let Some(path) = uri.strip_prefix("file://localhost") {
        let path = PathBuf::from(path);
        return path.is_absolute().then_some(path);
    }
    if let Some(path) = uri.strip_prefix("file://") {
        let path = PathBuf::from(path);
        return path.is_absolute().then_some(path);
    }
    Path::new(uri).is_absolute().then(|| PathBuf::from(uri))
}

fn download_file(source: &Path, partial: &Path, expected_size: u64) -> Result<(), FetchError> {
    let metadata = fs::metadata(source)
        .map_err(|error| FetchError::Io(format!("{}: {error}", source.display())))?;
    if !metadata.is_file() {
        return Err(FetchError::Io(format!(
            "local source is not a regular file: {}",
            source.display()
        )));
    }
    if metadata.len() > expected_size {
        return Err(FetchError::Io(format!(
            "local source exceeds Manifest size: {}",
            source.display()
        )));
    }

    let mut input = File::open(source)
        .map_err(|error| FetchError::Io(format!("{}: {error}", source.display())))?;
    let mut offset = partial_size(partial)?;
    if offset > metadata.len() {
        truncate_partial(partial)?;
        offset = 0;
    }
    input
        .seek(SeekFrom::Start(offset))
        .map_err(|error| FetchError::Io(format!("{}: {error}", source.display())))?;
    append_bounded(&mut input, partial, expected_size, offset)
}

async fn download_curl(
    uri: &str,
    partial: &Path,
    expected_size: u64,
    protocols: &str,
) -> Result<(), FetchError> {
    let offset = partial_size(partial)?;
    let mut command = Command::new("curl");
    command.args([
        "--disable",
        "--silent",
        "--show-error",
        "--fail",
        "--location",
        "--max-redirs",
        "5",
        "--proto",
        protocols,
        "--proto-redir",
        protocols,
        "--connect-timeout",
        CONNECT_TIMEOUT_SECONDS,
        "--max-time",
        TRANSFER_TIMEOUT_SECONDS,
    ]);
    let range;
    if offset > 0 {
        range = format!("{offset}-");
        command.args(["--range", &range]);
    }
    command
        .arg("--url")
        .arg(uri)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = spawn(command).map_err(|error| FetchError::Io(format!("curl: {error}")))?;
    let result = append_bounded_async(
        child.stdout.as_mut().expect("curl stdout is piped"),
        partial,
        expected_size,
        offset,
    )
    .await;
    if result.is_err() {
        let _ = child.start_kill();
    }
    let status = child
        .wait()
        .await
        .map_err(|error| FetchError::Io(format!("curl: {error}")))?;
    result?;
    if !status.success() {
        if offset > 0 && status.code() == Some(33) {
            truncate_partial(partial)?;
        }
        return Err(FetchError::Io(format!(
            "download failed from {} ({status})",
            redact_uri(uri)
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SshLocation {
    remote: String,
    port: Option<u16>,
}

async fn download_ssh(uri: &str, partial: &Path, expected_size: u64) -> Result<(), FetchError> {
    let location = parse_ssh_location(uri)?;
    let destination = partial
        .to_str()
        .ok_or_else(|| fetch_config_error("ssh destination is not valid UTF-8"))?;
    truncate_partial(partial)?;
    let mut argv = vec![
        "scp".to_string(),
        "-B".to_string(),
        "-q".to_string(),
        "-F".to_string(),
        "/dev/null".to_string(),
        "-oBatchMode=yes".to_string(),
        format!("-oConnectTimeout={CONNECT_TIMEOUT_SECONDS}"),
        "-oConnectionAttempts=1".to_string(),
        "-oStrictHostKeyChecking=yes".to_string(),
        "-oClearAllForwardings=yes".to_string(),
    ];
    if let Some(port) = location.port {
        argv.extend(["-P".to_string(), port.to_string()]);
    }
    argv.extend(["--".to_string(), location.remote, destination.to_string()]);
    run_bounded_command(&argv, partial, expected_size, "ssh fetch").await
}

fn parse_ssh_location(uri: &str) -> Result<SshLocation, FetchError> {
    let Some(rest) = uri.strip_prefix("ssh://") else {
        return Err(fetch_config_error("invalid ssh source protocol"));
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return Err(fetch_config_error(format!(
            "ssh source has no path: {}",
            redact_uri(uri)
        )));
    };
    let (user, host_port) = match authority.rsplit_once('@') {
        Some((user, host)) if valid_ssh_user(user) && !host.contains('@') => (Some(user), host),
        Some(_) => {
            return Err(fetch_config_error(format!(
                "unsafe ssh user or host: {}",
                redact_uri(uri)
            )));
        }
        None => (None, authority),
    };
    let (host, port) = parse_ssh_host_port(host_port)
        .ok_or_else(|| fetch_config_error(format!("unsafe ssh host: {}", redact_uri(uri))))?;
    if !valid_ssh_path(path) {
        return Err(fetch_config_error(format!(
            "unsafe ssh path: {}",
            redact_uri(uri)
        )));
    }
    let login = user.map_or(host.clone(), |user| format!("{user}@{host}"));
    Ok(SshLocation {
        remote: format!("{login}:/{path}"),
        port,
    })
}

fn valid_ssh_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 64
        && user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn parse_ssh_host_port(value: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = value.strip_prefix('[') {
        let (host, suffix) = rest.split_once(']')?;
        let host = host.parse::<std::net::Ipv6Addr>().ok()?;
        let port = parse_ssh_port_suffix(suffix)?;
        return Some((format!("[{host}]"), port));
    }
    if value.matches(':').count() > 1 {
        return None;
    }
    let (host, port) = match value.rsplit_once(':') {
        Some((host, port)) => (host, Some(parse_ssh_port(port)?)),
        None => (value, None),
    };
    valid_ssh_hostname(host).then(|| (host.to_string(), port))
}

fn parse_ssh_port_suffix(suffix: &str) -> Option<Option<u16>> {
    if suffix.is_empty() {
        Some(None)
    } else {
        suffix.strip_prefix(':').and_then(parse_ssh_port).map(Some)
    }
}

fn parse_ssh_port(value: &str) -> Option<u16> {
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0 && value.bytes().all(|byte| byte.is_ascii_digit()))
}

fn valid_ssh_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
        })
}

fn valid_ssh_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 8192
        && path.split('/').all(|component| {
            !component.is_empty()
                && !matches!(component, "." | "..")
                && component.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || matches!(byte, b'.' | b'_' | b'-' | b'+' | b',' | b'@' | b'=')
                })
        })
}

async fn download_rsync(uri: &str, partial: &Path, expected_size: u64) -> Result<(), FetchError> {
    let max_size = format!("--max-size={expected_size}");
    let destination = partial
        .to_str()
        .ok_or_else(|| fetch_config_error("rsync destination is not valid UTF-8"))?;
    let argv = vec![
        "rsync".to_string(),
        "--no-motd".to_string(),
        "--contimeout=15".to_string(),
        "--timeout=300".to_string(),
        max_size,
        "--partial".to_string(),
        "--append-verify".to_string(),
        "--".to_string(),
        uri.to_string(),
        destination.to_string(),
    ];
    run_bounded_command(&argv, partial, expected_size, "rsync fetch").await
}

fn append_bounded(
    reader: &mut impl Read,
    partial: &Path,
    expected_size: u64,
    offset: u64,
) -> Result<(), FetchError> {
    let mut output = BoundedPartial::open(partial, expected_size, offset)?;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| FetchError::Io(format!("download stream: {error}")))?;
        if read == 0 {
            return output.finish();
        }
        output.append(&buffer[..read])?;
    }
}

/// [`append_bounded`] for a download read on the runtime (curl's stdout).
async fn append_bounded_async(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    partial: &Path,
    expected_size: u64,
    offset: u64,
) -> Result<(), FetchError> {
    let mut output = BoundedPartial::open(partial, expected_size, offset)?;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|error| FetchError::Io(format!("download stream: {error}")))?;
        if read == 0 {
            return output.finish();
        }
        output.append(&buffer[..read])?;
    }
}

/// A partial distfile being appended to, never past the Manifest size.
struct BoundedPartial<'a> {
    file: File,
    path: &'a Path,
    written: u64,
    expected_size: u64,
}

impl<'a> BoundedPartial<'a> {
    fn open(path: &'a Path, expected_size: u64, offset: u64) -> Result<Self, FetchError> {
        if offset > expected_size {
            return Err(FetchError::Io(format!(
                "partial file exceeds Manifest size: {}",
                path.display()
            )));
        }
        let file = secure_open(path, true)
            .map_err(|error| FetchError::Io(format!("{}: {error}", path.display())))?;
        Ok(Self {
            file,
            path,
            written: offset,
            expected_size,
        })
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), FetchError> {
        if self.written.saturating_add(bytes.len() as u64) > self.expected_size {
            return Err(FetchError::Io(format!(
                "download exceeds Manifest size for {}",
                self.path.display()
            )));
        }
        self.file
            .write_all(bytes)
            .map_err(|error| FetchError::Io(format!("{}: {error}", self.path.display())))?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    fn finish(self) -> Result<(), FetchError> {
        self.file
            .sync_data()
            .map_err(|error| FetchError::Io(format!("{}: {error}", self.path.display())))
    }
}

fn secure_open(path: &Path, append: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true);
    if append {
        options.append(true);
    } else {
        options.truncate(true);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(0x2_0000); // O_NOFOLLOW
    }
    options.open(path)
}

fn load_manifest(session: &Session, cpv: &str) -> Result<Manifest, FetchError> {
    let path = manifest_path(session, cpv)
        .ok_or_else(|| FetchError::Io(format!("could not locate Manifest for '{cpv}'")))?;
    let text = read_text_bounded(&path, MAX_MANIFEST_BYTES)?;
    Manifest::parse(&text).map_err(FetchError::from)
}

fn read_text_bounded(path: &Path, limit: u64) -> Result<String, FetchError> {
    let file =
        File::open(path).map_err(|error| FetchError::Io(format!("{}: {error}", path.display())))?;
    let mut text = String::new();
    file.take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|error| FetchError::Io(format!("{}: {error}", path.display())))?;
    if text.len() as u64 > limit {
        return Err(FetchError::Io(format!(
            "{} exceeds {limit} bytes",
            path.display()
        )));
    }
    Ok(text)
}

fn manifest_path(session: &Session, cpv: &str) -> Option<PathBuf> {
    let (cp, _) = crate::version::split_cpv(cpv);
    let (category, package) = cp.split_once('/')?;
    for repo in matching_repos(session, cpv) {
        let path = repo.location.join(category).join(package).join("Manifest");
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn matching_repos<'a>(session: &'a Session, cpv: &str) -> Vec<&'a RepoConfig> {
    let repo_name = session
        .available
        .metadata(cpv)
        .and_then(|metadata| metadata.repo.as_deref());
    session
        .repos
        .iter()
        .filter(|repo| repo_name.is_none_or(|name| name == repo.name))
        .collect()
}

fn prepare_distdir(session: &Session) -> Result<PathBuf, FetchError> {
    let root = session
        .eroot
        .canonicalize()
        .map_err(|error| FetchError::Io(format!("{}: {error}", session.eroot.display())))?;
    let configured = session
        .variables
        .get("DISTDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("var/cache/distfiles"));
    let configured = within_root(&root, &session.eroot, configured);
    let relative = rooted_relative_path(&configured)?;
    ensure_safe_directory(&root, &relative)
}

fn configured_readonly_distdirs(session: &Session) -> Result<Vec<PathBuf>, FetchError> {
    let Some(value) = session.variables.get("PORTAGE_RO_DISTDIRS") else {
        return Ok(Vec::new());
    };
    let root = session
        .eroot
        .canonicalize()
        .map_err(|error| FetchError::Io(format!("{}: {error}", session.eroot.display())))?;
    let configured = shell_words::split(value)
        .map_err(|error| fetch_config_error(format!("invalid PORTAGE_RO_DISTDIRS: {error}")))?;
    let mut directories = Vec::new();
    for value in configured {
        let value = within_root(&root, &session.eroot, PathBuf::from(value));
        let relative = rooted_relative_path(&value)?;
        let path = root.join(&relative);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(FetchError::Io(format!("{}: {error}", path.display())));
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(FetchError::Io(format!(
                "unsafe read-only distdir: {}",
                path.display()
            )));
        }
        let canonical = path
            .canonicalize()
            .map_err(|error| FetchError::Io(format!("{}: {error}", path.display())))?;
        if !canonical.starts_with(&root) {
            return Err(FetchError::Io(format!(
                "read-only distdir escapes {}: {}",
                root.display(),
                path.display()
            )));
        }
        if !directories.contains(&canonical) {
            directories.push(canonical);
        }
    }
    Ok(directories)
}

/// A configured path that already names a place inside the root (a
/// prefix's make.conf writes DISTDIR with EPREFIX in it, as Portage's
/// defaults do), relative to the root; other paths are left to the rooting.
fn within_root(canonical_root: &Path, root: &Path, path: PathBuf) -> PathBuf {
    for base in [canonical_root, root] {
        if base != Path::new("/")
            && let Ok(rest) = path.strip_prefix(base)
        {
            return rest.to_path_buf();
        }
    }
    path
}

fn rooted_relative_path(path: &Path) -> Result<PathBuf, FetchError> {
    let relative = if path.is_absolute() {
        path.strip_prefix("/")
            .expect("absolute paths have a root component")
    } else {
        path
    };
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(FetchError::Io(format!(
            "unsafe rooted path: {}",
            path.display()
        )));
    }
    Ok(relative.to_path_buf())
}

fn ensure_safe_directory(root: &Path, relative: &Path) -> Result<PathBuf, FetchError> {
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(FetchError::Io(format!(
            "unsafe rooted directory: {}",
            relative.display()
        )));
    }
    let root = root
        .canonicalize()
        .map_err(|error| FetchError::Io(format!("{}: {error}", root.display())))?;
    let mut current = root.clone();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            unreachable!("relative path was validated")
        };
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(FetchError::Io(format!(
                    "rooted directory contains a symlink or non-directory: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(&current).map_err(|error| {
                            FetchError::Io(format!("{}: {error}", current.display()))
                        })?;
                        if metadata.file_type().is_symlink() || !metadata.is_dir() {
                            return Err(FetchError::Io(format!(
                                "rooted directory contains a symlink or non-directory: {}",
                                current.display()
                            )));
                        }
                    }
                    Err(error) => {
                        return Err(FetchError::Io(format!("{}: {error}", current.display())));
                    }
                }
            }
            Err(error) => {
                return Err(FetchError::Io(format!("{}: {error}", current.display())));
            }
        }
    }
    let canonical = current
        .canonicalize()
        .map_err(|error| FetchError::Io(format!("{}: {error}", current.display())))?;
    if !canonical.starts_with(&root) {
        return Err(FetchError::Io(format!(
            "rooted directory escapes {}: {}",
            root.display(),
            current.display()
        )));
    }
    Ok(canonical)
}

fn fetch_config_error(message: impl Into<String>) -> FetchError {
    FetchError::Io(message.into())
}

fn redact_uri(uri: &str) -> String {
    let stripped = uri
        .strip_prefix("fetch+")
        .or_else(|| uri.strip_prefix("mirror+"))
        .unwrap_or(uri);
    let stripped = stripped.split(['?', '#']).next().unwrap_or(stripped);
    let Some((scheme, rest)) = stripped.split_once("://") else {
        return stripped.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let Some((_, host)) = authority.rsplit_once('@') else {
        return stripped.to_string();
    };
    format!("{scheme}://***@{host}{path}")
}
