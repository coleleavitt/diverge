//! The build-info directory of a package built from its ebuild: what the
//! Python side of doebuild adds after `src_install` (the shell side,
//! phase-functions.sh's __dyn_install, runs in the bundled ebuild.sh), and
//! the saved environment. A binary package's metadata is this directory
//! (xpak-helper.py recompose / gpkg-helper.py compress read it whole).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::atom::{Atom, DEPENDENCY_ATOM_OPTIONS};
use crate::dep::{Dep, UseReduceOptions, paren_enclose, use_reduce};
use crate::executor::PhaseContext;
use crate::session::{Session, SessionError};

/// Package._dep_keys (_emerge/Package.py:113).
const DEP_KEYS: [&str; 5] = ["BDEPEND", "DEPEND", "IDEPEND", "PDEPEND", "RDEPEND"];
/// Package._runtime_keys (_emerge/Package.py:115).
const RUNTIME_KEYS: [&str; 3] = ["IDEPEND", "PDEPEND", "RDEPEND"];

/// `PORTAGE_BUILDDIR/build-info` of a build.
pub(crate) fn build_info_dir(context: &PhaseContext) -> PathBuf {
    context.dirs.build_dir.join("build-info")
}

/// doebuild's _post_src_install_write_metadata (doebuild.py:2734-2817),
/// _post_src_install_uid_fix's SIZE (:2996-2999, 3032-3041) and the
/// environment __dyn_install saves (phase-functions.sh:771-777), for a
/// package whose build-info the install phase wrote. Nothing happens for
/// an image that no build produced (no build-info).
pub(crate) fn write_post_install_metadata(
    session: &Session,
    cpv: &str,
    context: &PhaseContext,
) -> Result<(), SessionError> {
    let build_info = build_info_dir(context);
    if !build_info.is_dir() {
        return Ok(());
    }
    let Some(metadata) = session.available.metadata(cpv) else {
        return Ok(());
    };
    let eapi = metadata.eapi.as_deref().unwrap_or("0");
    let mut buffer: BTreeMap<String, String> = BTreeMap::new();
    // metadata_keys = ["IUSE"] (+ IUSE_EFFECTIVE with iuse_effective), from
    // configdict["pkg"].
    // setcpv puts every ebuild's IUSE in configdict["pkg"], "" when unset.
    buffer.insert(
        "IUSE".to_string(),
        metadata.raw("IUSE").unwrap_or_default().to_string(),
    );
    if let Some(iuse_effective) =
        crate::session::iuse_effective(metadata, &session.use_expand_config().implicit)
    {
        buffer.insert("IUSE_EFFECTIVE".to_string(), iuse_effective);
    }
    if let Some(chost) = session.configured_value("CHOST") {
        buffer.insert("CHOST".to_string(), chost.to_string());
    }
    write_value(
        &build_info,
        "BUILD_TIME",
        &format!(
            "{}\n",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_secs())
        ),
    )?;
    let use_flags: Vec<&str> = context.use_flags.iter().map(String::as_str).collect();
    let reduce = |value: &str| -> Result<Vec<Dep>, SessionError> {
        use_reduce(
            value,
            &UseReduceOptions {
                uselist: &use_flags,
                eapi: Some(eapi),
                ..UseReduceOptions::default()
            },
        )
        .map_err(|error| SessionError::Config(format!("{cpv}: {error}")))
    };
    let slot_operator = eapi_has_slot_operator(eapi);
    // _vdb_use_conditional_keys (doebuild.py:162-166).
    for key in DEP_KEYS
        .iter()
        .chain(&["LICENSE", "PROPERTIES", "RESTRICT"])
    {
        let Some(value) = metadata.raw(key) else {
            remove_value(&build_info, key)?;
            continue;
        };
        if key.ends_with("DEPEND") && slot_operator {
            continue;
        }
        let reduced = paren_enclose(&reduce(value)?);
        if reduced.is_empty() {
            remove_value(&build_info, key)?;
            continue;
        }
        buffer.insert((*key).to_string(), reduced);
    }
    if slot_operator {
        // evaluate_slot_operator_equal_deps (dep/_slot_operator.py:60-86):
        // the *DEPEND reduced with USE, each `=` slot operator bound to the
        // best installed match. With one root the running and target vardbs
        // are the same, so every key reads the same vardb.
        let installed =
            crate::vardb::load(crate::vardb::vdb_path(&session.eroot)).unwrap_or_default();
        for key in DEP_KEYS {
            let mut deps = reduce(metadata.raw(key).unwrap_or_default())?;
            if RUNTIME_KEYS.contains(&key) || key == "BDEPEND" || key == "DEPEND" {
                bind_slot_operators(&mut deps, &installed);
            }
            let value = paren_enclose(&deps);
            if value.is_empty() {
                remove_value(&build_info, key)?;
                continue;
            }
            buffer.insert(key.to_string(), value);
        }
    }
    for (key, value) in &buffer {
        write_value(&build_info, key, &format!("{value}\n"))?;
    }
    write_value(
        &build_info,
        "SIZE",
        &format!("{}\n", image_size(&context.dirs.image_dir)?),
    )?;
    save_environment(session, context, &build_info)
}

/// eapi.py `eapi_has_slot_operator`: every EAPI but 0 through 4-slot-abi.
fn eapi_has_slot_operator(eapi: &str) -> bool {
    !matches!(
        eapi,
        "0" | "1" | "2" | "3" | "4" | "4-python" | "4-slot-abi"
    )
}

/// _eval_deps (dep/_slot_operator.py:89-130): an atom with the `=` slot
/// operator takes `<slot>/<sub_slot>=` from the best installed match; one
/// with no match stays as it is.
fn bind_slot_operators(deps: &mut [Dep], installed: &crate::dbapi::PackageDb) {
    for dep in deps {
        match dep {
            Dep::Group(inner) => bind_slot_operators(inner, installed),
            Dep::Token(token) => {
                let Ok(mut atom) = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS) else {
                    continue;
                };
                if atom.slot_operator() != Some("=") {
                    continue;
                }
                let Some(best) = installed.match_atom(&atom).pop() else {
                    continue;
                };
                let Some(found) = installed.metadata(&best) else {
                    continue;
                };
                let slot = found.slot.clone().unwrap_or_else(|| "0".to_string());
                let sub_slot = found.sub_slot.clone().unwrap_or_else(|| slot.clone());
                if let Some(slot_dependency) = atom.slot.as_mut() {
                    slot_dependency.slot = Some(slot);
                    slot_dependency.sub_slot = Some(sub_slot);
                }
                *token = atom.to_string();
            }
        }
    }
}

/// The size _post_src_install_uid_fix counts: every regular file under D
/// once per inode (doebuild.py:2996-2999).
fn image_size(image: &Path) -> Result<u64, SessionError> {
    let mut size = 0;
    let mut inodes = HashSet::new();
    let mut pending = vec![image.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error(&directory, &error)),
        };
        for entry in entries {
            let entry = entry.map_err(|error| io_error(&directory, &error))?;
            let path = entry.path();
            let metadata =
                std::fs::symlink_metadata(&path).map_err(|error| io_error(&path, &error))?;
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() {
                #[cfg(unix)]
                let first = inodes.insert(std::os::unix::fs::MetadataExt::ino(&metadata));
                #[cfg(not(unix))]
                let first = inodes.insert(path.clone());
                if first {
                    size += metadata.len();
                }
            }
        }
    }
    Ok(size)
}

/// __dyn_install's `__save_ebuild_env ... > build-info/environment` and
/// `${PORTAGE_BZIP2_COMMAND} -f9 environment` (phase-functions.sh:771-777):
/// the environment the install phase saved (`${T}/environment`), bzip2ed.
fn save_environment(
    session: &Session,
    context: &PhaseContext,
    build_info: &Path,
) -> Result<(), SessionError> {
    let saved = context.dirs.temp_dir.join("environment");
    if !saved.is_file() {
        return Ok(());
    }
    let environment = build_info.join("environment");
    std::fs::copy(&saved, &environment).map_err(|error| io_error(&environment, &error))?;
    let bzip2 = session
        .configured_value("PORTAGE_BZIP2_COMMAND")
        .unwrap_or("bzip2");
    let words = shell_words::split(bzip2)
        .map_err(|error| SessionError::Config(format!("PORTAGE_BZIP2_COMMAND: {error}")))?;
    let Some((program, arguments)) = words.split_first() else {
        return Err(SessionError::Config(
            "PORTAGE_BZIP2_COMMAND is empty".to_string(),
        ));
    };
    let mut command = std::process::Command::new(program);
    command.args(arguments).arg("-f9").arg(&environment);
    let output = crate::runtime::block_on(crate::executor::spawn::output(command))
        .map_err(|error| io_error(&environment, &error))?;
    if !output.status.success() {
        return Err(SessionError::Io(format!(
            "{program} -f9 {}: {}",
            environment.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// The build-info files as binary package metadata (xpak-helper.py
/// recompose and gpkg-helper.py compress take the whole directory), or
/// None when no build wrote one.
pub(crate) fn read_build_info(
    build_info: &Path,
) -> Result<Option<BTreeMap<String, Vec<u8>>>, SessionError> {
    let entries = match std::fs::read_dir(build_info) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(build_info, &error)),
    };
    let mut metadata = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|error| io_error(build_info, &error))?;
        let path = entry.path();
        if !entry
            .file_type()
            .map_err(|error| io_error(&path, &error))?
            .is_file()
        {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let bytes = std::fs::read(&path).map_err(|error| io_error(&path, &error))?;
        metadata.insert(name, bytes);
    }
    Ok(Some(metadata))
}

fn write_value(build_info: &Path, key: &str, value: &str) -> Result<(), SessionError> {
    let path = build_info.join(key);
    std::fs::write(&path, value).map_err(|error| io_error(&path, &error))
}

fn remove_value(build_info: &Path, key: &str) -> Result<(), SessionError> {
    let path = build_info.join(key);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(&path, &error)),
    }
}

fn io_error(path: &Path, error: &impl std::fmt::Display) -> SessionError {
    SessionError::Io(format!("{}: {error}", path.display()))
}
