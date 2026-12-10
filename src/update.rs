//! Global package-move updates, ported from Portage's `update.py`.
//!
//! Repositories ship `profiles/updates/*` files with `move a/b c/d` and
//! `slotmove a/b 0 1` directives that rename packages or change slots across
//! the tree. This module parses directives, rewrites dependency strings, and
//! applies package and slot moves to explicit VDB and binary-package roots.
//!
//! Reference:
//! - `research/portage/lib/portage/update.py` (`parse_updates`, `update_dbentry`)
//! - `research/portage/lib/portage/dbapi/vartree.py` (`vardbapi.move_ent`)
//! - `research/portage/lib/portage/dbapi/__init__.py` (`dbapi.move_slot_ent`)
//! - `research/portage/lib/portage/dbapi/bintree.py` (`binarytree.move_ent`)
//! - `research/portage/lib/portage/tests/update/test_move_ent.py`,
//!   `test_move_slot_ent.py`, `test_update_dbentry.py`

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::atom::{Atom, AtomParseOptions};
use crate::gpkg::Gpkg;
use crate::matching::{Candidate, match_from_list};
use crate::tbz2::{Tbz2, Tbz2Compression};
use crate::version::split_cpv;

const UPDATE_ATOM_OPTIONS: AtomParseOptions = AtomParseOptions {
    allow_wildcard: false,
    allow_repo: true,
};

/// A single parsed update directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCommand {
    /// `move old/cp new/cp`: rename a package.
    Move { from: String, to: String },
    /// `slotmove cp old new`: change a package's slot.
    SlotMove {
        cp: String,
        from_slot: String,
        to_slot: String,
    },
}

/// Error raised when parsing an updates file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateParseError(pub String);

impl std::fmt::Display for UpdateParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UpdateParseError {}

/// Port of `parse_updates`: parses the directive lines of an updates file.
/// Blank lines are skipped; malformed lines raise an error.
pub fn parse_updates(content: &str) -> Result<Vec<UpdateCommand>, UpdateParseError> {
    let mut commands = Vec::new();
    for line in content.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        match tokens.as_slice() {
            ["move", from, to] => {
                validate_cp(from)?;
                validate_cp(to)?;
                commands.push(UpdateCommand::Move {
                    from: (*from).to_string(),
                    to: (*to).to_string(),
                });
            }
            ["slotmove", cp, from_slot, to_slot] => {
                validate_slotmove_atom(cp)?;
                validate_slot(from_slot)?;
                validate_slot(to_slot)?;
                commands.push(UpdateCommand::SlotMove {
                    cp: (*cp).to_string(),
                    from_slot: (*from_slot).to_string(),
                    to_slot: (*to_slot).to_string(),
                });
            }
            _ => {
                return Err(UpdateParseError(format!(
                    "invalid update command: '{line}'"
                )));
            }
        }
    }
    Ok(commands)
}

fn validate_cp(cp: &str) -> Result<(), UpdateParseError> {
    // A cp must be `category/package` with no version/operator.
    match Atom::parse_with_options(cp, UPDATE_ATOM_OPTIONS) {
        Ok(atom)
            if atom.blocker.is_none()
                && atom.operator.is_none()
                && atom.version.is_none()
                && atom.slot.is_none()
                && atom.use_deps.is_none()
                && atom.repo.is_none()
                && !atom.package.contains('.') =>
        {
            Ok(())
        }
        _ => Err(UpdateParseError(format!("invalid package name: '{cp}'"))),
    }
}

fn validate_slotmove_atom(value: &str) -> Result<Atom, UpdateParseError> {
    match Atom::parse_with_options(value, UPDATE_ATOM_OPTIONS) {
        Ok(atom)
            if atom.blocker.is_none()
                && atom.slot.is_none()
                && atom.use_deps.is_none()
                && atom.repo.is_none() =>
        {
            Ok(atom)
        }
        _ => Err(UpdateParseError(format!(
            "invalid slotmove atom: '{value}'"
        ))),
    }
}

fn validate_slot(slot: &str) -> Result<(), UpdateParseError> {
    let candidate = format!("cat/pkg:{slot}");
    match Atom::parse_with_options(&candidate, UPDATE_ATOM_OPTIONS) {
        Ok(atom)
            if atom.slot.as_ref().is_some_and(|parsed| {
                valid_slot_lead(slot)
                    && parsed.slot.as_deref() == Some(slot)
                    && parsed.sub_slot.is_none()
                    && parsed.operator.is_none()
            }) =>
        {
            Ok(())
        }
        _ => Err(UpdateParseError(format!("invalid slot: '{slot}'"))),
    }
}

/// Applies one update command to a dependency string, rewriting matching atom
/// tokens while preserving surrounding whitespace. Mirrors `update_dbentry`.
pub fn update_dbentry(command: &UpdateCommand, content: &str) -> String {
    match command {
        UpdateCommand::Move { from, to } => {
            rewrite_tokens(content, |token| move_token(token, from, to))
        }
        UpdateCommand::SlotMove {
            cp,
            from_slot,
            to_slot,
        } => rewrite_tokens(content, |token| {
            slotmove_token(token, cp, from_slot, to_slot)
        }),
    }
}

/// Applies a sequence of update commands in order.
pub fn update_dbentries(commands: &[UpdateCommand], content: &str) -> String {
    commands
        .iter()
        .fold(content.to_string(), |acc, cmd| update_dbentry(cmd, &acc))
}

/// Rewrites whitespace-separated tokens with `f`, preserving the exact original
/// separators (so `a   b` stays `a   b`).
fn rewrite_tokens(content: &str, f: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut chars = content.char_indices().peekable();
    let mut token_start = None;

    let flush = |out: &mut String, token: &str| match f(token) {
        Some(replacement) => out.push_str(&replacement),
        None => out.push_str(token),
    };

    while let Some((idx, ch)) = chars.next() {
        if ch.is_whitespace() {
            if let Some(start) = token_start.take() {
                flush(&mut out, &content[start..idx]);
            }
            out.push(ch);
        } else if token_start.is_none() {
            token_start = Some(idx);
        }
        if chars.peek().is_none()
            && let Some(start) = token_start.take()
        {
            flush(&mut out, &content[start..]);
        }
    }
    out
}

/// Rewrites a single dependency token under a `move` directive: if its cp
/// equals `from`, replace it with `to` (preserving operator/version/slot/use).
fn move_token(token: &str, from: &str, to: &str) -> Option<String> {
    let atom = Atom::parse_with_options(token, UPDATE_ATOM_OPTIONS).ok()?;
    if atom.cp() != from {
        return None;
    }
    // Replace only the first occurrence of the cp, like upstream's replace(.,1).
    Some(token.replacen(from, to, 1))
}

/// Rewrites a single token under a `slotmove`: if its cp equals `cp` and it
/// carries the old slot (or no slot), update the slot to `to_slot`.
fn slotmove_token(token: &str, cp: &str, from_slot: &str, to_slot: &str) -> Option<String> {
    let selector = validate_slotmove_atom(cp).ok()?;
    if selector.operator.is_some() || selector.version.is_some() {
        return None;
    }
    let atom = Atom::parse_with_options(token, UPDATE_ATOM_OPTIONS).ok()?;
    if atom.cp() != selector.cp() || atom.version.is_some() {
        return None;
    }
    // Only rewrite when the token explicitly references the old slot.
    if atom.slot() == Some(from_slot) {
        Some(token.replacen(&format!(":{from_slot}"), &format!(":{to_slot}"), 1))
    } else {
        None
    }
}

/// Renames matching installed-package directories below an explicit VDB root.
///
/// The return value matches `vardbapi.move_ent`: eligible entries count as a
/// move even when an existing destination makes the filesystem change a no-op.
pub fn move_ent(
    vdb_root: &Path,
    from: &str,
    to: &str,
    repo_match: Option<&dyn Fn(&str) -> bool>,
) -> io::Result<usize> {
    validate_cp_input(from)?;
    validate_cp_input(to)?;

    let mut moves = 0;
    for entry in vdb_entries(vdb_root, from)? {
        if !matches_repo(&entry.repo, repo_match) || !path_exists(&entry.path)? {
            continue;
        }

        let new_cpv = entry.cpv.replacen(from, to, 1);
        let (new_category, new_pf) = new_cpv
            .split_once('/')
            .expect("validated package keys contain one slash");
        moves += 1;

        ensure_directory(vdb_root)?;
        let category_path = vdb_root.join(new_category);
        ensure_directory(&category_path)?;
        let new_path = category_path.join(new_pf);
        if path_exists(&new_path)? {
            continue;
        }

        fs::rename(&entry.path, &new_path)?;
        let old_pf = entry
            .path
            .file_name()
            .expect("VDB entry has a package filename")
            .to_string_lossy();
        if old_pf != new_pf {
            match fs::rename(
                new_path.join(format!("{old_pf}.ebuild")),
                new_path.join(format!("{new_pf}.ebuild")),
            ) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        write_atomic(&new_path.join("PF"), format!("{new_pf}\n").as_bytes())?;
        write_atomic(
            &new_path.join("CATEGORY"),
            format!("{new_category}\n").as_bytes(),
        )?;
    }
    Ok(moves)
}

/// Changes `SLOT` for matching installed-package entries below a VDB root.
pub fn move_slot_ent(
    vdb_root: &Path,
    cp: &str,
    from_slot: &str,
    to_slot: &str,
    repo_match: Option<&dyn Fn(&str) -> bool>,
) -> io::Result<usize> {
    let selector = validate_slotmove_atom_input(cp)?;
    validate_slot_input(from_slot)?;
    validate_slot_input(to_slot)?;

    let mut moves = 0;
    for entry in vdb_entries(vdb_root, &selector.cp())? {
        if entry.slot != from_slot
            || !matches_update_atom(&selector, &entry.cpv, &entry.slot, &entry.repo)
            || !matches_repo(&entry.repo, repo_match)
        {
            continue;
        }
        moves += 1;
        let slot = moved_slot(from_slot, to_slot, entry.sub_slot.as_deref());
        write_atomic(&entry.path.join("SLOT"), format!("{slot}\n").as_bytes())?;
        // move_slot_ent writes SLOT through aux_update (dbapi/__init__.py:
        // 449-491), which rebuilds the metadata file.
        crate::vardb::rebuild_metadata_file_after_update(&entry.path);
    }
    Ok(moves)
}

/// Copies matching unsigned binary packages to their moved package key.
///
/// xpak and gpkg packages are decoded and rewritten using the crate's existing
/// container implementations. The original package remains in place, matching
/// Portage's copy-on-write binary move behavior. Signed gpkg files are ignored.
pub fn move_binary_ent(
    pkgdir: &Path,
    from: &str,
    to: &str,
    repo_match: Option<&dyn Fn(&str) -> bool>,
) -> io::Result<usize> {
    validate_cp_input(from)?;
    validate_cp_input(to)?;

    let entries = binary_entries(pkgdir)?;
    let catalog: Vec<_> = entries
        .iter()
        .map(|entry| {
            (
                entry.cpv.clone(),
                metadata_text(entry.package.metadata(), "BUILD_TIME"),
            )
        })
        .collect();
    let mut moves = 0;

    for mut entry in entries {
        if entry.cp != from
            || !matches_repo(&entry.repo, repo_match)
            || entry.package.is_signed()
            || fs::metadata(&entry.path)?.permissions().readonly()
        {
            continue;
        }

        let new_cpv = entry.cpv.replacen(from, to, 1);
        let build_time = metadata_text(entry.package.metadata(), "BUILD_TIME");
        if catalog
            .iter()
            .any(|(cpv, time)| cpv == &new_cpv && time == &build_time)
        {
            continue;
        }

        let old_pf = entry.cpv.rsplit_once('/').unwrap().1;
        let new_pf = new_cpv.rsplit_once('/').unwrap().1;
        if old_pf != new_pf && catalog.iter().any(|(cpv, _)| cpv == &new_cpv) {
            continue;
        }

        let destination = binary_destination(pkgdir, &entry, &new_cpv)?;
        if old_pf != new_pf && path_exists(&destination)? {
            continue;
        }

        rewrite_moved_metadata(entry.package.metadata_mut(), from, to, &new_cpv);
        moves += 1;
        ensure_binary_parent(pkgdir, &destination)?;
        write_atomic(&destination, &entry.package.encode()?)?;
    }
    Ok(moves)
}

/// Changes `SLOT` for matching binary packages in place.
///
/// Portage cannot rewrite signed gpkg metadata, so matching signed files are
/// removed as stale. They still contribute to the returned match count.
pub fn move_binary_slot_ent(
    pkgdir: &Path,
    cp: &str,
    from_slot: &str,
    to_slot: &str,
    repo_match: Option<&dyn Fn(&str) -> bool>,
) -> io::Result<usize> {
    let selector = validate_slotmove_atom_input(cp)?;
    validate_slot_input(from_slot)?;
    validate_slot_input(to_slot)?;

    let mut moves = 0;
    for mut entry in binary_entries(pkgdir)? {
        if entry.cp != selector.cp()
            || entry.slot != from_slot
            || !matches_update_atom(&selector, &entry.cpv, &entry.slot, &entry.repo)
            || !matches_repo(&entry.repo, repo_match)
        {
            continue;
        }
        moves += 1;
        if entry.package.is_signed() {
            match fs::remove_file(&entry.path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            continue;
        }

        let slot = moved_slot(from_slot, to_slot, entry.sub_slot.as_deref());
        entry
            .package
            .metadata_mut()
            .insert("SLOT".to_string(), format!("{slot}\n").into_bytes());
        write_atomic(&entry.path, &entry.package.encode()?)?;
    }
    Ok(moves)
}

#[derive(Debug)]
struct VdbEntry {
    cpv: String,
    path: PathBuf,
    repo: String,
    slot: String,
    sub_slot: Option<String>,
}

fn vdb_entries(vdb_root: &Path, cp: &str) -> io::Result<Vec<VdbEntry>> {
    let category = cp
        .split_once('/')
        .expect("validated package keys contain one slash")
        .0;
    let category_path = vdb_root.join(category);
    let directory = match fs::read_dir(&category_path) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };

    let mut paths = Vec::new();
    for item in directory {
        let item = item?;
        if item.file_type()?.is_dir() {
            paths.push(item.path());
        }
    }
    paths.sort();

    let mut entries = Vec::new();
    for path in paths {
        let Some(pf) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let cpv = format!("{category}/{pf}");
        let Ok(atom) = Atom::parse(&format!("={cpv}")) else {
            continue;
        };
        if atom.version.is_none() || atom.cp() != cp {
            continue;
        }
        let raw_slot = read_optional_text(&path.join("SLOT"))?.unwrap_or_else(|| "0".to_string());
        let Some((slot, sub_slot)) = parse_slot_value(&raw_slot) else {
            continue;
        };
        entries.push(VdbEntry {
            cpv,
            path: path.clone(),
            repo: read_optional_text(&path.join("repository"))?.unwrap_or_default(),
            slot,
            sub_slot,
        });
    }
    Ok(entries)
}

enum BinaryPackage {
    Gpkg(Gpkg),
    Xpak(Tbz2),
}

impl BinaryPackage {
    fn metadata(&self) -> &BTreeMap<String, Vec<u8>> {
        match self {
            Self::Gpkg(package) => &package.metadata,
            Self::Xpak(package) => &package.metadata,
        }
    }

    fn metadata_mut(&mut self) -> &mut BTreeMap<String, Vec<u8>> {
        match self {
            Self::Gpkg(package) => &mut package.metadata,
            Self::Xpak(package) => &mut package.metadata,
        }
    }

    fn is_signed(&self) -> bool {
        matches!(self, Self::Gpkg(package) if package.signature.is_some())
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        match self {
            Self::Gpkg(package) => package.try_encode().map_err(invalid_data),
            Self::Xpak(package) => package
                .try_encode_with_compression(Tbz2Compression::None)
                .map_err(invalid_data),
        }
    }
}

struct BinaryEntry {
    path: PathBuf,
    package: BinaryPackage,
    cpv: String,
    cp: String,
    repo: String,
    slot: String,
    sub_slot: Option<String>,
}

fn binary_entries(pkgdir: &Path) -> io::Result<Vec<BinaryEntry>> {
    let mut entries = Vec::new();
    for path in binary_paths(pkgdir)? {
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let package = if path.to_string_lossy().ends_with(".gpkg.tar") {
            match Gpkg::decode(&bytes) {
                Ok(package) => BinaryPackage::Gpkg(package),
                Err(_) => continue,
            }
        } else {
            match Tbz2::decode(&bytes) {
                Ok(package) => BinaryPackage::Xpak(package),
                Err(_) => continue,
            }
        };
        let metadata = package.metadata();
        let cpv = metadata_text(metadata, "CPV").or_else(|| {
            Some(format!(
                "{}/{}",
                metadata_text(metadata, "CATEGORY")?,
                metadata_text(metadata, "PF")?
            ))
        });
        let Some(cpv) = cpv else {
            continue;
        };
        let Ok(atom) = Atom::parse(&format!("={cpv}")) else {
            continue;
        };
        if atom.version.is_none() {
            continue;
        }
        let raw_slot = metadata_text(metadata, "SLOT").unwrap_or_else(|| "0".to_string());
        let Some((slot, sub_slot)) = parse_slot_value(&raw_slot) else {
            continue;
        };
        let repo = metadata_text(metadata, "repository").unwrap_or_default();
        entries.push(BinaryEntry {
            path,
            package,
            cpv,
            cp: atom.cp(),
            repo,
            slot,
            sub_slot,
        });
    }
    Ok(entries)
}

fn binary_paths(pkgdir: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::symlink_metadata(pkgdir) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "binary package root is not a directory: {}",
                    pkgdir.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }

    let mut directories = vec![pkgdir.to_path_buf()];
    let mut paths = Vec::new();
    while let Some(directory) = directories.pop() {
        for item in fs::read_dir(directory)? {
            let item = item?;
            let file_type = item.file_type()?;
            let path = item.path();
            if file_type.is_dir() {
                directories.push(path);
            } else if file_type.is_file()
                && (path.to_string_lossy().ends_with(".gpkg.tar")
                    || path
                        .extension()
                        .is_some_and(|extension| extension == "tbz2"))
            {
                paths.push(path);
            }
        }
    }
    paths.sort();
    Ok(paths)
}

fn binary_destination(pkgdir: &Path, entry: &BinaryEntry, new_cpv: &str) -> io::Result<PathBuf> {
    let (new_cp, version) = split_cpv(new_cpv);
    if version.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid binary package CPV: '{new_cpv}'"),
        ));
    }
    let (category, package) = new_cp.split_once('/').unwrap();
    let pf = new_cpv.rsplit_once('/').unwrap().1;
    match &entry.package {
        BinaryPackage::Xpak(_) => Ok(pkgdir.join(category).join(format!("{pf}.tbz2"))),
        BinaryPackage::Gpkg(_) => match binary_build_id(entry) {
            Some(build_id) => Ok(pkgdir
                .join(category)
                .join(package)
                .join(format!("{pf}-{build_id}.gpkg.tar"))),
            None => Ok(pkgdir.join(category).join(format!("{pf}.gpkg.tar"))),
        },
    }
}

fn binary_build_id(entry: &BinaryEntry) -> Option<String> {
    metadata_text(entry.package.metadata(), "BUILD_ID")
        .filter(|value| value.parse::<u64>().is_ok())
        .or_else(|| {
            let pf = entry.cpv.rsplit_once('/').unwrap().1;
            entry
                .path
                .file_name()?
                .to_str()?
                .strip_prefix(&format!("{pf}-"))?
                .strip_suffix(".gpkg.tar")?
                .parse::<u64>()
                .ok()
                .map(|value| value.to_string())
        })
}

fn rewrite_moved_metadata(
    metadata: &mut BTreeMap<String, Vec<u8>>,
    from: &str,
    to: &str,
    new_cpv: &str,
) {
    let command = UpdateCommand::Move {
        from: from.to_string(),
        to: to.to_string(),
    };
    for (key, value) in metadata.iter_mut() {
        if matches!(key.as_str(), "CONTENTS" | "environment.bz2") {
            continue;
        }
        let Ok(content) = std::str::from_utf8(value) else {
            continue;
        };
        let updated = update_dbentry(&command, content);
        if updated != content {
            *value = updated.into_bytes();
        }
    }

    let (category, pf) = new_cpv.split_once('/').unwrap();
    let old_pf = metadata_text(metadata, "PF");
    metadata.insert("CPV".to_string(), new_cpv.as_bytes().to_vec());
    metadata.insert("PF".to_string(), format!("{pf}\n").into_bytes());
    metadata.insert("CATEGORY".to_string(), format!("{category}\n").into_bytes());
    if let Some(old_pf) = old_pf
        && old_pf != pf
        && let Some(ebuild) = metadata.remove(&format!("{old_pf}.ebuild"))
    {
        metadata.insert(format!("{pf}.ebuild"), ebuild);
    }
}

fn ensure_binary_parent(pkgdir: &Path, path: &Path) -> io::Result<()> {
    ensure_directory(pkgdir)?;
    let relative = path.strip_prefix(pkgdir).map_err(invalid_data)?;
    let mut current = pkgdir.to_path_buf();
    for component in relative.parent().into_iter().flat_map(Path::components) {
        current.push(component);
        ensure_directory(&current)?;
    }
    Ok(())
}

fn parse_slot_value(value: &str) -> Option<(String, Option<String>)> {
    let value = value.trim();
    if value.split('/').any(|part| !valid_slot_lead(part)) {
        return None;
    }
    let atom = Atom::parse(&format!("cat/pkg:{value}")).ok()?;
    let slot = atom.slot?;
    if slot.operator.is_some() {
        return None;
    }
    Some((slot.slot?, slot.sub_slot))
}

fn valid_slot_lead(slot: &str) -> bool {
    slot.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn moved_slot(from_slot: &str, to_slot: &str, sub_slot: Option<&str>) -> String {
    match sub_slot {
        Some(sub_slot) if sub_slot != from_slot && sub_slot != to_slot => {
            format!("{to_slot}/{sub_slot}")
        }
        _ => to_slot.to_string(),
    }
}

fn metadata_text(metadata: &BTreeMap<String, Vec<u8>>, key: &str) -> Option<String> {
    std::str::from_utf8(metadata.get(key)?)
        .ok()
        .map(|value| value.trim().to_string())
}

fn read_optional_text(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(value) => Ok(Some(value.trim().to_string())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn matches_repo(repo: &str, repo_match: Option<&dyn Fn(&str) -> bool>) -> bool {
    repo_match.is_none_or(|matches| matches(repo))
}

fn matches_update_atom(selector: &Atom, cpv: &str, slot: &str, repo: &str) -> bool {
    let mut candidate = Candidate::new(cpv).with_slot(slot);
    if !repo.is_empty() {
        candidate = candidate.with_repo(repo);
    }
    !match_from_list(selector, &[candidate]).is_empty()
}

fn validate_cp_input(cp: &str) -> io::Result<()> {
    validate_cp(cp).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

fn validate_slotmove_atom_input(value: &str) -> io::Result<Atom> {
    validate_slotmove_atom(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

fn validate_slot_input(slot: &str) -> io::Result<()> {
    validate_slot(slot).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

fn path_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path is not a directory: {}", path.display()),
            ))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(path)?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no filename"))?
        .to_string_lossy();
    let mut temp_path;
    let mut file;
    loop {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        temp_path = parent.join(format!(".{name}.diverge-{}-{counter}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(opened) => {
                file = opened;
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }

    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    drop(file);
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}
