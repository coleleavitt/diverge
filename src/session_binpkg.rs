use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::binrepo::{
    BinRepo,
    BinaryRepositoryPolicy,
    BinarySelectionInput,
    BinpkgEmitOptions,
    IndexRefresh,
    PackageEntry,
    PackagesIndex,
    PopulatedRemoteIndex,
    acquire_selected_package_with_refresh,
    emit_gpkg,
    emit_tbz2,
    load_binrepos_with_roots,
    populate_remote_index,
};
use crate::dbapi::PackageMetadata;
use crate::depgraph::{BinaryPackageCandidate, BinaryPackages};
use crate::gpkg::{Gpkg, GpkgCompression, GpkgError, GpkgSignaturePolicy, GpkgSigningConfig};
use crate::session::{Session, SessionError};
use crate::session_binpkg_archive::{
    image_archive,
    unpack_image_archive,
    unpack_xpak_image_archive,
    xpak_image_archive,
};
use crate::tbz2::{Tbz2, Tbz2Compression};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinpkgFormat {
    Gpkg,
    Xpak,
}

impl BinpkgFormat {
    fn parse(value: &str) -> Result<Self, SessionError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "gpkg" => Ok(Self::Gpkg),
            "xpak" | "tbz2" => Ok(Self::Xpak),
            other => Err(SessionError::Config(format!(
                "unsupported binary package format '{other}'"
            ))),
        }
    }
}

/// Packs `image` into PKGDIR. The metadata is `build_info`'s files, as
/// __dyn_package hands PORTAGE_BUILDDIR/build-info to xpak-helper.py
/// recompose or gpkg-helper.py compress (misc-functions.sh:597-645); an
/// image no build produced gets metadata from the package's ebuild.
pub(crate) fn write_binary_package_with_format(
    session: &Session,
    cpv: &str,
    image: &Path,
    requested_format: Option<&str>,
    build_info: Option<&Path>,
) -> Result<crate::binrepo::EmittedBinpkg, SessionError> {
    let format = selected_format(session, requested_format)?;
    let built_metadata = match build_info {
        Some(build_info) => crate::session_build_info::read_build_info(build_info)?,
        None => None,
    };
    let metadata = || {
        built_metadata.clone().unwrap_or_else(|| {
            let mut metadata = metadata_map(session, cpv);
            let name: &[u8] = match format {
                BinpkgFormat::Gpkg => b"gpkg",
                BinpkgFormat::Xpak => b"xpak",
            };
            metadata.insert("BINPKG_FORMAT".to_string(), name.to_vec());
            metadata
        })
    };
    match format {
        BinpkgFormat::Gpkg => {
            let emitted = emit_gpkg(
                &pkgdir_path(session),
                Gpkg::new(metadata(), image_archive(image)?),
                &emit_options(session, BinpkgFormat::Gpkg)?,
            )
            .map_err(|err| SessionError::Io(err.to_string()))?;
            Ok(emitted)
        }
        BinpkgFormat::Xpak => {
            if feature_enabled(session, "binpkg-signing") {
                return Err(SessionError::Config(
                    "binpkg-signing requires BINPKG_FORMAT=gpkg".to_string(),
                ));
            }
            let compression = Tbz2Compression::from_name(
                session
                    .variables
                    .get("BINPKG_COMPRESS")
                    .map(String::as_str)
                    .unwrap_or("bzip2"),
            )
            .map_err(|err| SessionError::Config(err.to_string()))?;
            let package = Tbz2::new(
                metadata(),
                xpak_image_archive(image, feature_enabled(session, "xattr"))?,
            );
            let emitted = emit_tbz2(
                &pkgdir_path(session),
                package,
                compression,
                &emit_options(session, BinpkgFormat::Xpak)?,
            )
            .map_err(|err| SessionError::Io(err.to_string()))?;
            Ok(emitted)
        }
    }
}

pub(crate) fn extract_selected_binary_package(
    session: &Session,
    input: BinarySelectionInput<'_>,
    policy: BinaryRepositoryPolicy,
    allow_remote: bool,
) -> Result<Option<ExtractedBinary>, SessionError> {
    let local = local_package_path_selected(session, input, policy)?;
    let (path, signature_policy) = if let Some(local) = local {
        (local, policy.signature)
    } else if !allow_remote {
        return Ok(None);
    } else {
        let repos =
            load_binrepos_with_roots(&session.portage_roots(), &session.eroot, &session.variables)
                .map_err(|err| SessionError::Config(err.to_string()))?;
        let mut first_error = None;
        let mut acquired = None;
        for repo in repos.iter().rev() {
            let signature = repository_signature_policy(policy.signature, repo.verify_signature);
            let repository_policy = BinaryRepositoryPolicy {
                signature,
                ..policy
            };
            match acquire_selected_package_with_refresh(
                std::slice::from_ref(repo),
                input,
                repository_policy,
                &pkgdir_path(session),
                IndexRefresh::IfExpired,
            ) {
                Ok(Some(path)) => {
                    acquired = Some((path, signature));
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        let Some(acquired) = acquired else {
            if let Some(error) = first_error {
                return Err(SessionError::Io(error.to_string()));
            }
            return Ok(None);
        };
        acquired
    };
    let bytes = std::fs::read(&path)
        .map_err(|err| SessionError::Io(format!("{}: {err}", path.display())))?;
    let (archive, metadata, xpak) = if Tbz2::is_format(&bytes) {
        if signature_policy == GpkgSignaturePolicy::Require {
            return Err(SessionError::Io(
                "signed binary packages require gpkg format".to_string(),
            ));
        }
        let package = Tbz2::decode(&bytes).map_err(|err| SessionError::Io(err.to_string()))?;
        (package.image, package.metadata, true)
    } else {
        let command = session
            .variables
            .get("BINPKG_GPG_VERIFY_BASE_COMMAND")
            .map(String::as_str)
            .unwrap_or("/usr/bin/gpg --verify --batch --no-tty --no-auto-check-trustdb --status-fd 2 [PORTAGE_CONFIG] [SIGNATURE]");
        let home = session
            .variables
            .get("BINPKG_GPG_VERIFY_GPG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| session.config_root.join("etc/portage/gnupg"));
        // Binpkg._unpack_metadata's bintree.dbapi.unpack_metadata verifies
        // the gpkg (gpkg._verify_binpkg); an exception there makes the
        // package unusable (Binpkg.py:458-470).
        let verified = Gpkg::verify_openpgp_with_policy(&bytes, command, &home, signature_policy)
            .and_then(|()| Gpkg::decode(&bytes));
        match verified {
            Ok(gpkg) => (gpkg.image, gpkg.metadata, false),
            Err(error) => {
                let stderr = match &error {
                    GpkgError::GpgRejected(lines) => show_gpg_error(session, lines),
                    _ => String::new(),
                };
                return Ok(Some(ExtractedBinary::Unusable(BinpkgUnusable {
                    path,
                    error: error.to_string(),
                    stderr,
                })));
            }
        }
    };
    let image = extracted_image_path(session, input.cpv)?;
    match std::fs::remove_dir_all(&image) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(SessionError::Io(format!("{}: {err}", image.display()))),
    }
    std::fs::create_dir_all(&image)
        .map_err(|err| SessionError::Io(format!("{}: {err}", image.display())))?;
    let unpacked = if xpak {
        unpack_xpak_image_archive(
            &archive,
            &image,
            feature_enabled(session, "xattr"),
            session
                .variables
                .get("PORTAGE_XATTR_EXCLUDE")
                .map(String::as_str),
        )
    } else {
        unpack_image_archive(&archive, &image)
    };
    if let Err(error) = unpacked {
        let _ = std::fs::remove_dir_all(&image);
        return Err(error);
    }
    let build_info = image.with_file_name("build-info");
    let metadata = unpack_metadata(&build_info, input.cpv, metadata)?;
    // Binpkg._unpack_metadata stores the package's md5sum in the vdb
    // (Binpkg.py:435-446): the index's MD5, which bintree records from the
    // file itself, else perform_md5 of the file.
    let md5_path = build_info.join("BINPKGMD5");
    let md5 = crate::manifest::checksum_str(&bytes, "MD5").unwrap_or_default();
    std::fs::write(&md5_path, format!("{md5}\n"))
        .map_err(|err| SessionError::Io(format!("{}: {err}", md5_path.display())))?;
    Ok(Some(ExtractedBinary::Image(BinaryImage {
        image,
        ebuild: build_info.join(format!(
            "{}.ebuild",
            input.cpv.split_once('/').map_or(input.cpv, |(_, pf)| pf)
        )),
        metadata,
    })))
}

/// Binpkg._unpack_metadata (Binpkg.py:327-373): the package's metadata
/// files into its build-info directory, with CATEGORY and PF from the cpv
/// when it lacks them; read back as the package's metadata, which the
/// phases and the installed package's vdb entry use.
fn unpack_metadata(
    build_info: &Path,
    cpv: &str,
    metadata: BTreeMap<String, Vec<u8>>,
) -> Result<crate::dbapi::PackageMetadata, SessionError> {
    let io_error =
        |path: &Path, err: std::io::Error| SessionError::Io(format!("{}: {err}", path.display()));
    match std::fs::remove_dir_all(build_info) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(io_error(build_info, err)),
    }
    std::fs::create_dir_all(build_info).map_err(|err| io_error(build_info, err))?;
    for (key, value) in &metadata {
        if key.is_empty() || key.contains('/') || key == "." || key == ".." {
            return Err(SessionError::Io(format!(
                "unsafe binary package metadata key '{key}'"
            )));
        }
        let path = build_info.join(key);
        std::fs::write(&path, value).map_err(|err| io_error(&path, err))?;
    }
    let (category, pf) = cpv
        .split_once('/')
        .ok_or_else(|| SessionError::Config(format!("invalid cpv '{cpv}'")))?;
    for (key, value) in [("CATEGORY", category), ("PF", pf)] {
        let empty = metadata
            .get(key)
            .is_none_or(|stored| String::from_utf8_lossy(stored).trim().is_empty());
        if empty {
            let path = build_info.join(key);
            std::fs::write(&path, format!("{value}\n")).map_err(|err| io_error(&path, err))?;
        }
    }
    Ok(crate::vardb::read_package_dir(build_info))
}

/// A usable binary package, unpacked: its image, the ebuild its phases
/// run (build-info/<PF>.ebuild, Binpkg.py:81-83) and its metadata.
pub(crate) struct BinaryImage {
    pub(crate) image: PathBuf,
    pub(crate) ebuild: PathBuf,
    pub(crate) metadata: crate::dbapi::PackageMetadata,
}

/// What Binpkg got from a selected binary package.
pub(crate) enum ExtractedBinary {
    /// Its image and metadata, unpacked.
    Image(BinaryImage),
    /// It failed verification.
    Unusable(BinpkgUnusable),
}

/// A binary package Binpkg._unpack_metadata could not use: the task
/// fails with "!!! Error extracting '<path>', <error>" in its log
/// (Binpkg.py:458-470), after what gpkg's checksum_helper wrote to stderr.
pub(crate) struct BinpkgUnusable {
    pub(crate) path: PathBuf,
    pub(crate) error: String,
    pub(crate) stderr: String,
}

/// checksum_helper.show_gpg_error for a verification (gpkg.py:540-588):
/// a summary when exactly one known status explains the failure, then
/// GnuPG's raw output, each line through EOutput.eerror (" * " on stderr).
fn show_gpg_error(session: &Session, gpg_error_lines: &[String]) -> String {
    let trust_helper = session
        .variables
        .get("PORTAGE_TRUST_HELPER")
        .map(String::as_str)
        .unwrap_or_default();
    let trust_helper_msg = [
        "\tPossible fix:".to_string(),
        format!("\tTry running '{trust_helper}', i.e., $PORTAGE_TRUST_HELPER, as root"),
    ];
    // `re.match` anchors at the start of each line.
    let matches = |prefix: &str| gpg_error_lines.iter().any(|line| line.starts_with(prefix));
    let mut errors = 0;
    let mut error_summaries = Vec::new();
    if matches("[GNUPG:] NODATA") {
        errors += 1;
        error_summaries.push("binpkg appears unsigned (missing any signature)".to_string());
    }
    if matches("[GNUPG:] NO_PUBKEY") {
        errors += 1;
        error_summaries.push("binpkg signed with at least one unknown key.".to_string());
        error_summaries.extend(trust_helper_msg.clone());
    }
    if matches("[GNUPG:] TRUST_UNDEFINED") {
        errors += 1;
        error_summaries.push("binpkg signed with a known key of undefined trust.".to_string());
        error_summaries.extend(trust_helper_msg);
    }
    if errors != 1 {
        error_summaries = vec!["(none available)".to_string()];
    }
    let mut msg = vec!["Binary package is not usable (verification failed):".to_string()];
    msg.push(" Summary:".to_string());
    msg.extend(error_summaries.iter().map(|line| format!("\t{line}")));
    msg.push(String::new());
    msg.push(" Raw GnuPG output:".to_string());
    msg.extend(gpg_error_lines.iter().map(|line| format!("\t{line}")));
    msg.iter().map(|line| format!(" * {line}\n")).collect()
}

fn repository_signature_policy(
    policy: GpkgSignaturePolicy,
    verify_signature: bool,
) -> GpkgSignaturePolicy {
    match (policy, verify_signature) {
        (GpkgSignaturePolicy::VerifyIfPresent, true) => GpkgSignaturePolicy::Require,
        (policy, _) => policy,
    }
}

pub(crate) fn local_package_path_selected(
    session: &Session,
    input: BinarySelectionInput<'_>,
    policy: BinaryRepositoryPolicy,
) -> Result<Option<PathBuf>, SessionError> {
    if !policy.allows(input) {
        return Ok(None);
    }
    let pkgdir = pkgdir_path(session);
    let index = match std::fs::read_to_string(pkgdir.join("Packages")) {
        Ok(text) => PackagesIndex::parse(&text).map_err(|err| SessionError::Io(err.to_string()))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => PackagesIndex {
            header: BTreeMap::new(),
            packages: Vec::new(),
        },
        Err(err) => return Err(SessionError::Io(format!("{}: {err}", pkgdir.display()))),
    };
    if let Some(relative) = index
        .select(input, policy)
        .and_then(|package| package.get("PATH"))
    {
        let relative = Path::new(relative);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err(SessionError::Io(format!(
                "unsafe binary package path '{}'",
                relative.display()
            )));
        }
        let root = std::fs::canonicalize(&pkgdir)
            .map_err(|err| SessionError::Io(format!("{}: {err}", pkgdir.display())))?;
        match std::fs::canonicalize(root.join(relative)) {
            Ok(path) if path.starts_with(&root) && path.is_file() => return Ok(Some(path)),
            Ok(_) => {
                return Err(SessionError::Io(format!(
                    "unsafe binary package path '{}'",
                    relative.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(SessionError::Io(format!("{}: {err}", relative.display()))),
        }
    }
    let preferred = selected_format(session, None)?;
    if input.build_id.is_some() {
        return Ok(None);
    }
    for format in [preferred, alternate_format(preferred)] {
        if policy.signature == GpkgSignaturePolicy::Require && format == BinpkgFormat::Xpak {
            continue;
        }
        let direct = package_path(session, input.cpv, format)?;
        if direct.is_file() {
            return Ok(Some(direct));
        }
        if format == BinpkgFormat::Xpak {
            let alternate = direct.with_extension("xpak");
            if alternate.is_file() {
                return Ok(Some(alternate));
            }
        }
    }
    Ok(None)
}

/// What bintree.populate found: the binary package candidates, and the
/// warnings it wrote while reading PKGDIR's and the binhosts' indexes.
#[derive(Clone)]
pub(crate) struct BinaryCandidates {
    pub(crate) packages: BinaryPackages,
    pub(crate) warnings: String,
}

/// What one [`binary_candidates`] call read, and the inputs it read it for.
struct Population {
    key: PopulationKey,
    populated: BinaryCandidates,
}

#[derive(PartialEq)]
struct PopulationKey {
    config_root: PathBuf,
    eroot: PathBuf,
    pkgdir: PathBuf,
    /// PKGDIR's Packages file as it was read (size and mtime): a package
    /// built later in the run rewrites it.
    local_index: Option<(u64, std::time::SystemTime)>,
    include_remote: bool,
    signature: GpkgSignaturePolicy,
    pretend: bool,
}

/// What the open [`PopulationScope`] has read.
#[derive(Default)]
struct ScopeReads {
    populations: Vec<Population>,
    /// Each binhost's index, by (sync-uri, index cache, --pretend): a
    /// population made again because PKGDIR changed during the run does not
    /// ask the binhosts again, as emerge's one populate does not.
    remote: Vec<((String, PathBuf, bool), PopulatedRemoteIndex)>,
}

thread_local! {
    /// What the current [`PopulationScope`] read, if one is open.
    static POPULATIONS: std::cell::RefCell<Option<ScopeReads>> =
        const { std::cell::RefCell::new(None) };
}

/// While alive, [`binary_candidates`] reads each bintree once. emerge
/// populates the bintree once per run (run_action's `bintree.populate`,
/// actions.py:4023-4029); the depgraph and the display then query the
/// populated bindbapi, which populates only `if not
/// self.bintree.populated` (bintree.py:164-186). The port asks for the
/// packages at each resolve and display step instead. One scope covers
/// one `run`, so a later run reads the indexes afresh.
pub(crate) struct PopulationScope(());

impl PopulationScope {
    pub(crate) fn enter() -> Self {
        POPULATIONS.with(|reads| *reads.borrow_mut() = Some(ScopeReads::default()));
        Self(())
    }
}

impl Drop for PopulationScope {
    fn drop(&mut self) {
        POPULATIONS.with(|populations| *populations.borrow_mut() = None);
    }
}

fn local_index_stamp(pkgdir: &Path) -> Option<(u64, std::time::SystemTime)> {
    let metadata = std::fs::metadata(pkgdir.join("Packages")).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// bintree.populate (see [`populate_binary_candidates`]), read once per
/// [`PopulationScope`] for the same inputs.
pub(crate) fn binary_candidates(
    session: &Session,
    include_remote: bool,
    signature: GpkgSignaturePolicy,
    pretend: bool,
) -> Result<BinaryCandidates, SessionError> {
    let pkgdir = pkgdir_path(session);
    let key = PopulationKey {
        config_root: session.config_root.clone(),
        eroot: session.eroot.clone(),
        local_index: local_index_stamp(&pkgdir),
        pkgdir,
        include_remote,
        signature,
        pretend,
    };
    let known = POPULATIONS.with(|reads| {
        reads.borrow().as_ref().map(|reads| {
            reads
                .populations
                .iter()
                .find(|population| population.key == key)
                .map(|population| population.populated.clone())
        })
    });
    match known {
        Some(Some(populated)) => Ok(populated),
        Some(None) => {
            let populated =
                populate_binary_candidates(session, include_remote, signature, pretend)?;
            POPULATIONS.with(|reads| {
                if let Some(reads) = reads.borrow_mut().as_mut() {
                    reads.populations.push(Population {
                        key,
                        populated: populated.clone(),
                    });
                }
            });
            Ok(populated)
        }
        None => populate_binary_candidates(session, include_remote, signature, pretend),
    }
}

/// [`populate_remote_index`], read once per [`PopulationScope`]: emerge
/// runs `_populate_remote_repo` for each binhost once, in run_action's
/// populate (actions.py:4023-4029; the `_populating` guard, bintree.py:
/// 893-894).
pub(crate) fn remote_index(repo: &BinRepo, pretend: bool) -> PopulatedRemoteIndex {
    let key = (repo.sync_uri.clone(), repo.index_cache.clone(), pretend);
    let known = POPULATIONS.with(|reads| {
        reads.borrow().as_ref().map(|reads| {
            reads
                .remote
                .iter()
                .find(|(read, _)| *read == key)
                .map(|(_, populated)| populated.clone())
        })
    });
    match known {
        Some(Some(populated)) => populated,
        Some(None) => {
            let populated = populate_remote_index(repo, pretend);
            POPULATIONS.with(|reads| {
                if let Some(reads) = reads.borrow_mut().as_mut() {
                    reads.remote.push((key, populated.clone()));
                }
            });
            populated
        }
        None => populate_remote_index(repo, pretend),
    }
}

/// bintree.populate: PKGDIR's packages (_populate_local), then with
/// `include_remote` each binhost's (_populate_remote_repo).
///
/// With FEATURES binpkg-request-signature (`signature` Require) XPAK
/// packages are left out, locally with "Local XPAK packages are ignored
/// ..." once (bintree.py:992-998, 1023-1033, 1065-1075); a binhost also
/// leaves them out when its binrepos.conf sets verify-signature
/// (gpkg_only, :1395), skipping first a remote instance whose instance key
/// a local package has (:1832-1835), then warning once per binhost
/// (:1837-1859).
fn populate_binary_candidates(
    session: &Session,
    include_remote: bool,
    signature: GpkgSignaturePolicy,
    pretend: bool,
) -> Result<BinaryCandidates, SessionError> {
    let request_signature = signature == GpkgSignaturePolicy::Require;
    let mut warnings = String::new();
    let local = match std::fs::read_to_string(pkgdir_path(session).join("Packages")) {
        Ok(text) => {
            PackagesIndex::parse(&text)
                .map_err(|error| SessionError::Io(error.to_string()))?
                .packages
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(SessionError::Io(error.to_string())),
    };
    let (local, ignored): (Vec<_>, Vec<_>) = local.into_iter().partition(|entry| {
        !request_signature
            || entry
                .get("PATH")
                .is_some_and(|path| path.ends_with(".gpkg.tar"))
    });
    if !ignored.is_empty() {
        warnings.push_str("Local XPAK packages are ignored due to 'binpkg-request-signature'.\n");
    }
    let local_keys: HashSet<_> = local.iter().map(instance_key).collect();
    let mut packages = binary_candidates_from_entries(local, false);
    if include_remote {
        let repos =
            load_binrepos_with_roots(&session.portage_roots(), &session.eroot, &session.variables)
                .map_err(|error| SessionError::Config(error.to_string()))?;
        if repos.is_empty() {
            // bintree.populate (bintree.py:950-958).
            warnings.push_str(&crate::dbapi::BinaryTreeWarning::MissingBinrepo.to_string());
        }
        let mut remote = Vec::new();
        for repo in &repos {
            let populated = remote_index(repo, pretend);
            warnings.push_str(&populated.messages);
            let Some(index) = populated.index else {
                continue;
            };
            let gpkg_only = request_signature || repo.verify_signature;
            let base_uri = index.header.get("URI").unwrap_or(&repo.sync_uri);
            let mut warned = false;
            for entry in index.packages {
                if local_keys.contains(&instance_key(&entry)) {
                    continue;
                }
                if gpkg_only {
                    let path = entry.get("PATH").unwrap_or_default();
                    // get_binpkg_format(path, remote=True) (binpkg.py:13-27).
                    if !path.ends_with(".gpkg.tar") {
                        if !path.ends_with(".tbz2") && !path.ends_with(".xpak") {
                            warnings.push_str(&format!(
                                "Unsupported binary package format from '{path}'\n"
                            ));
                        } else if !warned {
                            warnings.push_str(&format!(
                                "[{}] Remote XPAK binpkgs in '{base_uri}' ignored: signatures are missing (FEATURES=binpkg-request-signature or verify-signature in binrepos.conf).\n",
                                repo.name
                            ));
                            warned = true;
                        }
                        continue;
                    }
                }
                remote.push(entry);
            }
        }
        packages.extend(binary_candidates_from_entries(remote, true));
    }
    Ok(BinaryCandidates {
        packages: packages.into(),
        warnings,
    })
}

/// fakedbapi._instance_key_multi_instance (dbapi/virtual.py:53-55):
/// (cpv, build_id, file_size, build_time, mtime).
fn instance_key(entry: &PackageEntry) -> [Option<String>; 5] {
    ["CPV", "BUILD_ID", "SIZE", "BUILD_TIME", "MTIME"].map(|key| entry.get(key).map(str::to_string))
}

fn binary_candidates_from_entries(
    entries: Vec<PackageEntry>,
    remote: bool,
) -> Vec<BinaryPackageCandidate> {
    entries
        .into_iter()
        .filter_map(|entry| {
            let cpv = entry.get("CPV")?.to_string();
            Some(BinaryPackageCandidate::new(cpv, entry_metadata(&entry)).with_remote(remote))
        })
        .collect()
}

fn entry_metadata(entry: &PackageEntry) -> PackageMetadata {
    let slot = entry.get("SLOT").unwrap_or("0");
    let (slot, sub_slot) = slot.split_once('/').map_or_else(
        || (slot.to_string(), None),
        |(slot, sub)| (slot.to_string(), Some(sub.to_string())),
    );
    let tokens = |key: &str| -> Vec<String> {
        entry
            .get(key)
            .into_iter()
            .flat_map(str::split_whitespace)
            .map(str::to_string)
            .collect()
    };
    let mut deps = BTreeMap::new();
    for key in [
        // Raw IUSE keeps the `+` defaults config.setcpv(pkg) reads.
        "IUSE",
        "DEPEND",
        "RDEPEND",
        "PDEPEND",
        "BDEPEND",
        "IDEPEND",
        "REQUIRED_USE",
        "CHOST",
        "LICENSE",
        "PROPERTIES",
        "RESTRICT",
        "PROVIDES",
        "REQUIRES",
        "BUILD_ID",
        "BUILD_TIME",
        // A binhost package's file and size (bindbapi.getfetchsizes).
        "PATH",
        "SIZE",
    ] {
        if let Some(value) = entry.get(key) {
            deps.insert(key.to_string(), value.to_string());
        }
    }
    PackageMetadata {
        slot: Some(slot),
        sub_slot,
        repo: entry.get("repository").map(str::to_string),
        eapi: entry.get("EAPI").map(str::to_string),
        iuse: tokens("IUSE")
            .into_iter()
            .map(|flag| flag.trim_start_matches(['+', '-']).to_string())
            .collect(),
        use_enabled: tokens("USE"),
        keywords: tokens("KEYWORDS"),
        deps,
    }
}

fn emit_options(
    session: &Session,
    format: BinpkgFormat,
) -> Result<BinpkgEmitOptions, SessionError> {
    let compression = match format {
        BinpkgFormat::Gpkg => GpkgCompression::from_name(
            session
                .variables
                .get("BINPKG_COMPRESS")
                .map(String::as_str)
                .unwrap_or("none"),
        )
        .map_err(|err| SessionError::Config(err.to_string()))?,
        BinpkgFormat::Xpak => GpkgCompression::None,
    };
    let signing = if feature_enabled(session, "binpkg-signing") {
        Some(GpkgSigningConfig {
            command_template: required_variable(session, "BINPKG_GPG_SIGNING_BASE_COMMAND")?,
            gpg_home: PathBuf::from(required_variable(session, "BINPKG_GPG_SIGNING_GPG_HOME")?),
            key: required_variable(session, "BINPKG_GPG_SIGNING_KEY")?,
            digest: session
                .variables
                .get("BINPKG_GPG_SIGNING_DIGEST")
                .cloned()
                .unwrap_or_else(|| "SHA512".to_string()),
        })
    } else {
        None
    };
    // bintree._update_pkgindex_header (bintree.py:2360-2412): without a
    // profile or IUSE_IMPLICIT the header keeps what it holds (and VERSION);
    // else PROFILE, VERSION, URI and TTL, the settings it publishes and the
    // USE_EXPAND_VALUES_* of USE_EXPAND_IMPLICIT, each dropped when empty
    // (an empty value here removes the key).
    let mut index_header = BTreeMap::new();
    let profile = ["etc/portage/make.profile", "etc/make.profile"]
        .iter()
        .map(|relative| session.config_root.join(relative))
        .find(|path| path.exists());
    if let Some(profile) = profile.filter(|_| session.variables.contains_key("IUSE_IMPLICIT")) {
        let profile = std::fs::canonicalize(&profile).unwrap_or(profile);
        let portdir = session
            .variables
            .get("PORTDIR")
            .map(PathBuf::from)
            .or_else(|| session.repos.first().map(|repo| repo.location.clone()));
        let profiles_base = portdir.map(|portdir| {
            std::fs::canonicalize(&portdir)
                .unwrap_or(portdir)
                .join("profiles")
        });
        let relative = profiles_base
            .as_deref()
            .and_then(|base| profile.strip_prefix(base).ok())
            .unwrap_or(&profile);
        index_header.insert(
            "PROFILE".to_string(),
            relative.to_string_lossy().into_owned(),
        );
        index_header.insert("VERSION".to_string(), "0".to_string());
        let value = |key: &str| session.variables.get(key).cloned().unwrap_or_default();
        index_header.insert("URI".to_string(), value("PORTAGE_BINHOST_HEADER_URI"));
        index_header.insert("TTL".to_string(), value("PORTAGE_BINHOST_TTL"));
        let use_expand_implicit = value("USE_EXPAND_IMPLICIT");
        let use_expand_unprefixed = value("USE_EXPAND_UNPREFIXED");
        for key in [
            "ACCEPT_KEYWORDS",
            "ACCEPT_LICENSE",
            "ACCEPT_PROPERTIES",
            "ACCEPT_RESTRICT",
            "CBUILD",
            "CONFIG_PROTECT",
            "CONFIG_PROTECT_MASK",
            "FEATURES",
            "GENTOO_MIRRORS",
            "INSTALL_MASK",
            "IUSE_IMPLICIT",
            "USE",
            "USE_EXPAND",
            "USE_EXPAND_HIDDEN",
            "USE_EXPAND_IMPLICIT",
            "USE_EXPAND_UNPREFIXED",
        ]
        .into_iter()
        .chain(use_expand_implicit.split_whitespace())
        .chain(use_expand_unprefixed.split_whitespace())
        {
            index_header.insert(key.to_string(), value(key));
        }
        for key in use_expand_implicit.split_whitespace() {
            let key = format!("USE_EXPAND_VALUES_{key}");
            index_header.insert(key.clone(), value(&key));
        }
    }
    // _pkgindex_default_header_data (bintree.py:617-620): a new index's CHOST.
    let index_defaults = BTreeMap::from([(
        "CHOST".to_string(),
        session.variables.get("CHOST").cloned().unwrap_or_default(),
    )]);

    Ok(BinpkgEmitOptions {
        compression,
        multi_instance: feature_enabled(session, "binpkg-multi-instance"),
        compress_index: feature_enabled(session, "compress-index"),
        signing,
        index_header,
        index_defaults,
    })
}

pub(crate) fn quickpkg_emit_options(session: &Session) -> Result<BinpkgEmitOptions, SessionError> {
    let format = selected_format(session, None)?;
    if format == BinpkgFormat::Xpak && feature_enabled(session, "binpkg-signing") {
        return Err(SessionError::Config(
            "binpkg-signing requires BINPKG_FORMAT=gpkg".to_string(),
        ));
    }
    emit_options(session, format)
}

fn required_variable(session: &Session, name: &str) -> Result<String, SessionError> {
    session
        .variables
        .get(name)
        .filter(|value| !value.is_empty())
        .cloned()
        .ok_or_else(|| SessionError::Config(format!("{name} is required for binpkg-signing")))
}

fn feature_enabled(session: &Session, feature: &str) -> bool {
    let mut enabled = false;
    for token in session
        .variables
        .get("FEATURES")
        .into_iter()
        .flat_map(|features| features.split_whitespace())
    {
        if token == "-*" || token == format!("-{feature}") {
            enabled = false;
        } else if token == feature {
            enabled = true;
        }
    }
    enabled
}

fn metadata_map(session: &Session, cpv: &str) -> BTreeMap<String, Vec<u8>> {
    let mut data = BTreeMap::new();
    data.insert("CPV".to_string(), cpv.as_bytes().to_vec());
    if let Some((category, pf)) = cpv.split_once('/') {
        data.insert("CATEGORY".to_string(), category.as_bytes().to_vec());
        data.insert("PF".to_string(), pf.as_bytes().to_vec());
    }
    if let Some(metadata) = session.available.metadata(cpv) {
        insert_aux(metadata, &mut data);
        data.insert(
            "USE".to_string(),
            desired_use(session, metadata).into_bytes(),
        );
    }
    data
}

fn insert_aux(metadata: &PackageMetadata, data: &mut BTreeMap<String, Vec<u8>>) {
    for key in ["SLOT", "repository", "EAPI", "IUSE", "USE", "KEYWORDS"] {
        if let Some(value) = metadata.aux(key) {
            data.insert(key.to_string(), value.into_bytes());
        }
    }
    for (key, value) in &metadata.deps {
        data.insert(key.clone(), value.clone().into_bytes());
    }
}

fn desired_use(session: &Session, metadata: &PackageMetadata) -> String {
    let configured = session.use_flags();
    metadata
        .iuse
        .iter()
        .filter(|flag| configured.contains(flag))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

fn package_path(
    session: &Session,
    cpv: &str,
    format: BinpkgFormat,
) -> Result<PathBuf, SessionError> {
    let (cp, _) = crate::version::split_cpv(cpv);
    let Some((category, _)) = cp.split_once('/') else {
        return Err(SessionError::Config(format!("invalid cpv '{cpv}'")));
    };
    let pf = cpv.split_once('/').map(|(_, pf)| pf).unwrap_or(cpv);
    let extension = match format {
        BinpkgFormat::Gpkg => "gpkg.tar",
        BinpkgFormat::Xpak => "tbz2",
    };
    Ok(pkgdir_path(session)
        .join(category)
        .join(format!("{pf}.{extension}")))
}

fn selected_format(
    session: &Session,
    requested_format: Option<&str>,
) -> Result<BinpkgFormat, SessionError> {
    if let Some(value) = requested_format {
        let value = value.trim().to_ascii_lowercase();
        if value != "tar" {
            return BinpkgFormat::parse(&value);
        }
    } else if let Some(value) = session.variables.get("PORTAGE_BINPKG_FORMAT") {
        let formats: Vec<&str> = value.split_whitespace().collect();
        if formats.len() == 1 && matches!(formats[0], "gpkg" | "xpak" | "tbz2") {
            return BinpkgFormat::parse(formats[0]);
        }
        if formats.iter().any(|format| *format != "tar") {
            return Err(SessionError::Config(format!(
                "unsupported package output format '{value}'"
            )));
        }
    }
    BinpkgFormat::parse(
        session
            .variables
            .get("BINPKG_FORMAT")
            .map(String::as_str)
            .unwrap_or("gpkg"),
    )
}

fn alternate_format(format: BinpkgFormat) -> BinpkgFormat {
    match format {
        BinpkgFormat::Gpkg => BinpkgFormat::Xpak,
        BinpkgFormat::Xpak => BinpkgFormat::Gpkg,
    }
}

fn extracted_image_path(session: &Session, cpv: &str) -> Result<PathBuf, SessionError> {
    let (cp, _) = crate::version::split_cpv(cpv);
    let Some((category, _)) = cp.split_once('/') else {
        return Err(SessionError::Config(format!("invalid cpv '{cpv}'")));
    };
    let pf = cpv.split_once('/').map(|(_, pf)| pf).unwrap_or(cpv);
    Ok(session
        .eroot
        .join("var/tmp/diverge-binpkg")
        .join(category)
        .join(pf)
        .join("image"))
}

pub(crate) fn pkgdir_path(session: &Session) -> PathBuf {
    session
        .variables
        .get("PKGDIR")
        .map(|path| root_path(&session.eroot, Path::new(path)))
        .unwrap_or_else(|| session.eroot.join("var/cache/binpkgs"))
}

fn root_path(root: &Path, path: &Path) -> PathBuf {
    // A path already inside the root (a prefix's make.conf PKGDIR) as is.
    if path.is_absolute() && root != Path::new("/") && path.starts_with(root) {
        return path.to_path_buf();
    }
    if path.is_absolute() && root != Path::new("/") {
        root.join(path.strip_prefix("/").unwrap_or(path))
    } else if path.is_relative() {
        root.join(path)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binrepo::{BinaryPackageRole, EbuildAvailability};

    #[test]
    fn requested_format_overrides_binpkg_format() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = root.join("var/db/repos/gentoo");
        write(&repo.join("profiles/repo_name"), b"gentoo\n");
        write(
            &repo.join("app-misc/hello/hello-1.ebuild"),
            b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
        );
        write(
            &root.join("etc/portage/repos.conf"),
            format!("[gentoo]\nlocation = {}\n", repo.display()).as_bytes(),
        );
        write(
            &root.join("etc/portage/make.conf"),
            b"ARCH=amd64\nACCEPT_KEYWORDS=amd64\nBINPKG_FORMAT=gpkg\n",
        );
        let image = root.join("image");
        write(&image.join("usr/bin/hello"), b"hello\n");
        let session = Session::load(root, root).unwrap();

        let package = write_binary_package_with_format(
            &session,
            "app-misc/hello-1",
            &image,
            Some("xpak"),
            None,
        )
        .unwrap()
        .path;

        assert_eq!(
            package.extension().and_then(|value| value.to_str()),
            Some("tbz2")
        );
        assert!(Tbz2::decode(&std::fs::read(package).unwrap()).is_ok());
        let input = BinarySelectionInput::new(
            "app-misc/hello-1",
            BinaryPackageRole::Argument,
            EbuildAvailability::Visible,
        );
        let policy = BinaryRepositoryPolicy::default();
        assert!(
            local_package_path_selected(&session, input, policy)
                .unwrap()
                .is_some()
        );
        let Some(ExtractedBinary::Image(extracted)) =
            extract_selected_binary_package(&session, input, policy, true).unwrap()
        else {
            panic!("the package was not extracted");
        };
        assert_eq!(
            std::fs::read(extracted.image.join("usr/bin/hello")).unwrap(),
            b"hello\n"
        );
    }

    #[test]
    fn typed_extraction_honors_gpkg_signature_policy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = root.join("var/db/repos/gentoo");
        write(&repo.join("profiles/repo_name"), b"gentoo\n");
        write(
            &repo.join("app-misc/hello/hello-1.ebuild"),
            b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
        );
        write(
            &root.join("etc/portage/repos.conf"),
            format!("[gentoo]\nlocation = {}\n", repo.display()).as_bytes(),
        );
        write(
            &root.join("etc/portage/make.conf"),
            b"ARCH=amd64\nACCEPT_KEYWORDS=amd64\nBINPKG_FORMAT=gpkg\n",
        );
        let source_image = root.join("source-image");
        write(&source_image.join("usr/bin/hello"), b"hello\n");
        let session = Session::load(root, root).unwrap();
        let package = Gpkg::new(
            BTreeMap::from([("CPV".to_string(), b"app-misc/hello-1".to_vec())]),
            image_archive(&source_image).unwrap(),
        )
        .with_signature(b"not an OpenPGP signature".to_vec());
        write(
            &package_path(&session, "app-misc/hello-1", BinpkgFormat::Gpkg).unwrap(),
            &package.encode(),
        );
        let input = BinarySelectionInput::new(
            "app-misc/hello-1",
            BinaryPackageRole::Argument,
            EbuildAvailability::Visible,
        );
        // Any `.sig` member makes _verify_binpkg hand the Manifest to GnuPG
        // (gpkg.py:1717-1761), and an unsigned one fails there.
        assert_eq!(
            unusable_error(extract_selected_binary_package(
                &session,
                input,
                BinaryRepositoryPolicy::default(),
                false,
            )),
            "GnuPG verification failed"
        );

        let extracted = extract_selected_binary_package(
            &session,
            input,
            BinaryRepositoryPolicy {
                signature: GpkgSignaturePolicy::Ignore,
                ..BinaryRepositoryPolicy::default()
            },
            false,
        )
        .unwrap();
        let Some(ExtractedBinary::Image(extracted)) = extracted else {
            panic!("the package was not extracted");
        };
        assert_eq!(
            std::fs::read(extracted.image.join("usr/bin/hello")).unwrap(),
            b"hello\n"
        );

        assert_eq!(
            unusable_error(extract_selected_binary_package(
                &session,
                input,
                BinaryRepositoryPolicy {
                    signature: GpkgSignaturePolicy::Require,
                    ..BinaryRepositoryPolicy::default()
                },
                false,
            )),
            "GnuPG verification failed"
        );
    }

    fn unusable_error(extracted: Result<Option<ExtractedBinary>, SessionError>) -> String {
        match extracted {
            Ok(Some(ExtractedBinary::Unusable(unusable))) => unusable.error,
            Ok(Some(ExtractedBinary::Image(binary))) => {
                panic!("extracted {}", binary.image.display())
            }
            Ok(None) => panic!("no package"),
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn remote_extraction_uses_selected_repository_signature_policy() {
        let dir = tempfile::tempdir().unwrap();
        let source_image = dir.path().join("source-image");
        write(&source_image.join("usr/bin/hello"), b"hello\n");
        let image = image_archive(&source_image).unwrap();
        let metadata = BTreeMap::from([("CPV".to_string(), b"app-misc/hello-1".to_vec())]);
        let unsigned = Gpkg::new(metadata.clone(), image.clone()).encode();
        let untrusted = Gpkg::new(metadata, image)
            .with_signature(b"not an OpenPGP signature".to_vec())
            .encode();

        assert_eq!(
            extract_remote_package(&unsigned, false, GpkgSignaturePolicy::VerifyIfPresent).unwrap(),
            b"hello\n"
        );
        let strict_default =
            extract_remote_package(&untrusted, false, GpkgSignaturePolicy::VerifyIfPresent)
                .unwrap_err();
        assert!(
            strict_default
                .to_string()
                .contains("GnuPG verification failed")
        );
        assert_eq!(
            extract_remote_package(&untrusted, true, GpkgSignaturePolicy::Ignore).unwrap(),
            b"hello\n"
        );

        let required =
            extract_remote_package(&unsigned, true, GpkgSignaturePolicy::VerifyIfPresent)
                .unwrap_err();
        assert!(required.to_string().contains("GnuPG verification failed"));
        let overridden =
            extract_remote_package(&unsigned, false, GpkgSignaturePolicy::Require).unwrap_err();
        assert!(overridden.to_string().contains("GnuPG verification failed"));
    }

    fn extract_remote_package(
        package: &[u8],
        verify_signature: bool,
        signature: GpkgSignaturePolicy,
    ) -> Result<Vec<u8>, SessionError> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = root.join("var/db/repos/gentoo");
        write(&repo.join("profiles/repo_name"), b"gentoo\n");
        write(
            &repo.join("app-misc/hello/hello-1.ebuild"),
            b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
        );
        write(
            &root.join("etc/portage/repos.conf"),
            format!("[gentoo]\nlocation = {}\n", repo.display()).as_bytes(),
        );
        write(
            &root.join("etc/portage/make.conf"),
            b"ARCH=amd64\nACCEPT_KEYWORDS=amd64\nBINPKG_FORMAT=gpkg\n",
        );

        let binhost = root.join("binhost");
        let relative = "app-misc/hello/hello-1-1.gpkg.tar";
        write(&binhost.join(relative), package);
        write(
            &binhost.join("Packages"),
            format!(
                "VERSION: 0\nTIMESTAMP: 1\nPACKAGES: 1\n\nCPV: app-misc/hello-1\nPATH: {relative}\nSIZE: {}\nSHA512: {}\nSLOT: 0\n\n",
                package.len(),
                crate::manifest::checksum_str(package, "SHA512").unwrap(),
            )
            .as_bytes(),
        );
        write(
            &root.join("etc/portage/binrepos.conf"),
            format!(
                "[remote]\nsync-uri = file://{}\nverify-signature = {verify_signature}\n",
                binhost.display()
            )
            .as_bytes(),
        );

        let session = Session::load(root, root).unwrap();
        let input = BinarySelectionInput::new(
            "app-misc/hello-1",
            BinaryPackageRole::Argument,
            EbuildAvailability::Visible,
        );
        let image = extract_selected_binary_package(
            &session,
            input,
            BinaryRepositoryPolicy {
                signature,
                ..BinaryRepositoryPolicy::default()
            },
            true,
        )?
        .ok_or_else(|| SessionError::Io("remote package was not selected".to_string()))?;
        let image = match image {
            ExtractedBinary::Image(image) => image,
            ExtractedBinary::Unusable(unusable) => return Err(SessionError::Io(unusable.error)),
        };
        std::fs::read(image.image.join("usr/bin/hello"))
            .map_err(|error| SessionError::Io(error.to_string()))
    }

    // run_action populates the bintree once per emerge (actions.py:
    // 4023-4029, bintree.populate's `_populating` guard, bintree.py:893-894):
    // within one run a binhost's index is read once, however many
    // populations (one per PKGDIR state) read it; a later run reads it again.
    #[test]
    fn a_binhost_index_is_read_once_per_population_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let binhost = root.join("binhost");
        let index = |timestamp: u64, packages: &str| {
            write(
                &binhost.join("Packages"),
                format!("VERSION: 0\nTIMESTAMP: {timestamp}\nPACKAGES: 0\n\n{packages}").as_bytes(),
            )
        };
        index(
            1_710_000_000,
            "CPV: app-misc/hello-1\nPATH: app-misc/hello-1.gpkg.tar\n\n",
        );
        write(
            &root.join("etc/portage/binrepos.conf"),
            format!("[local]\nsync-uri = file://{}\n", binhost.display()).as_bytes(),
        );
        let repos =
            crate::binrepo::load_binrepos(root, root, &std::collections::HashMap::new()).unwrap();
        let packages = || {
            remote_index(&repos[0], true)
                .index
                .map(|index| index.packages.len())
        };

        {
            let _scope = PopulationScope::enter();
            assert_eq!(packages(), Some(1));
            index(1_710_000_001, "");
            assert_eq!(packages(), Some(1));
        }
        assert_eq!(packages(), Some(0));
    }

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
}
