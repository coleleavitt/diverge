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

/// doebuild's _post_src_install_write_metadata (doebuild.py:2734-2817) and
/// the environment __dyn_install saves (phase-functions.sh:766-772), for a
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
    let use_set: std::collections::BTreeSet<String> = context.use_flags.iter().cloned().collect();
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
    // The *DEPEND keys are reduced with `token_class=Atom` (doebuild.py:
    // 2781-2788, dep/_slot_operator.py:68-69), and use_reduce evaluates
    // each atom's USE conditionals against the package's USE (`token =
    // token.evaluate_conditionals(uselist)`, dep/__init__.py:984-985).
    let reduce_atoms = |value: &str| -> Result<Vec<Dep>, SessionError> {
        let mut deps = reduce(value)?;
        evaluate_atom_conditionals(&mut deps, &use_set);
        Ok(deps)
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
        let reduced = if key.ends_with("DEPEND") {
            paren_enclose(&reduce_atoms(value)?)
        } else {
            paren_enclose(&reduce(value)?)
        };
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
            let mut deps = reduce_atoms(metadata.raw(key).unwrap_or_default())?;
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
    save_environment(session, context, &build_info)
}

/// `_post_src_install_soname_symlinks` (doebuild.py:3103-3352), which
/// EbuildPhase._commands_exit runs once the install phase's post-phase
/// commands (install_qa_check, which wrote NEEDED.ELF.2) succeed
/// (EbuildPhase.py:651-661). Returns the eqawarn/eerror lines it writes to
/// the install phase's output, each as `_elog_base` formats it (" * <line>").
pub(crate) fn write_soname_metadata(
    session: &Session,
    cpv: &str,
    context: &PhaseContext,
) -> Result<Vec<String>, SessionError> {
    use crate::dynlibs::{
        ElfHeader,
        NeededElfEntry,
        SonameDepsProcessor,
        compute_multilib_category,
    };

    let image_dir = &context.dirs.image_dir;
    let build_info = build_info_dir(context);
    let needed_filename = build_info.join("NEEDED.ELF.2");
    // :3121-3133: no NEEDED.ELF.2, nothing to do.
    let Some(needed) = read_optional(&needed_filename)? else {
        return Ok(Vec::new());
    };
    // :3135-3138: the RDEPEND mangling waits for NEEDED.
    inject_libc_dep(session, cpv, &build_info)?;

    let mut messages = Vec::new();
    let qa_prebuilt: Vec<String> = read_optional(&build_info.join("QA_PREBUILT"))?
        .map(|value| shell_words::split(value.trim()))
        .transpose()
        .map_err(|error| SessionError::Config(format!("{cpv}: QA_PREBUILT: {error}")))?
        .unwrap_or_default()
        .into_iter()
        .map(|pattern| pattern.trim_start_matches('/').to_string())
        .collect();
    // :3165-3172: the words joined into one anchored regex.
    let qa_soname_no_symlink = read_optional(&build_info.join("QA_SONAME_NO_SYMLINK"))?
        .and_then(|value| {
            let words: Vec<&str> = value.split_whitespace().collect();
            match words.as_slice() {
                [] => None,
                [single] => Some(format!("^{single}$")),
                many => Some(format!(
                    "^({})$",
                    many.iter()
                        .map(|word| format!("({word})"))
                        .collect::<Vec<_>>()
                        .join("|")
                )),
            }
        })
        .map(|pattern| crate::pyregex::PyRegex::compile_case_sensitive(&pattern))
        .transpose()
        .map_err(|error| SessionError::Config(format!("{cpv}: QA_SONAME_NO_SYMLINK: {error:?}")))?;

    let root = session.target_root();
    let libpaths = libpaths(session, &root)?;
    let libpath_inodes: HashSet<(u64, u64)> = libpaths
        .iter()
        .filter_map(|libpath| {
            std::fs::metadata(root.join(libpath.trim_start_matches('/')))
                .ok()
                .map(|metadata| file_identity(&metadata))
        })
        .collect();
    let mut is_libdir_cache: BTreeMap<String, bool> = BTreeMap::new();
    let mut is_libdir = |parent: &str| -> bool {
        *is_libdir_cache
            .entry(parent.to_string())
            .or_insert_with(|| {
                libpaths.contains(parent)
                    || std::fs::metadata(root.join(parent.trim_start_matches('/')))
                        .is_ok_and(|metadata| libpath_inodes.contains(&file_identity(&metadata)))
            })
    };

    let provides_exclude = read_optional(&build_info.join("PROVIDES_EXCLUDE"))?.unwrap_or_default();
    let requires_exclude = read_optional(&build_info.join("REQUIRES_EXCLUDE"))?.unwrap_or_default();
    let mut soname_deps = SonameDepsProcessor::new(&provides_exclude, &requires_exclude)
        .map_err(|error| SessionError::Config(format!("{cpv}: {error}")))?;
    let mut missing_symlinks: Vec<(String, String)> = Vec::new();
    let mut unrecognized_elf_files: Vec<NeededElfEntry> = Vec::new();
    // :3238-3299: each entry gets its multilib category and is written back.
    let mut rewritten = String::new();
    for line in needed.split_inclusive('\n') {
        let line = line.strip_suffix('\n').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let mut entry = match NeededElfEntry::parse(line) {
            Ok(entry) => entry,
            Err(_) => {
                // NeededEntry.parse's InvalidData (NeededEntry.py:41-44)
                // goes to stderr (:3249-3255).
                eprint!(
                    "\nWrong number of fields in {}: {line}\n\n\n\n",
                    needed_filename.display()
                );
                continue;
            }
        };
        let filename = image_dir.join(entry.filename.trim_start_matches('/'));
        let header = std::fs::File::open(&filename)
            .and_then(|mut file| ElfHeader::read(&mut file))
            .map_err(|error| io_error(&filename, &error))?;
        entry.multilib_category = compute_multilib_category(&header);
        rewritten.push_str(&entry.to_string());

        if entry.multilib_category.is_none() {
            let relative = entry
                .filename
                .strip_prefix(session.eprefix.as_str())
                .unwrap_or(&entry.filename)
                .trim_start_matches('/');
            if qa_prebuilt.is_empty()
                || !qa_prebuilt
                    .iter()
                    .any(|pattern| crate::executor::collision::python_fnmatch(relative, pattern))
            {
                unrecognized_elf_files.push(entry.clone());
            }
        } else {
            soname_deps
                .add(entry.clone())
                .map_err(|error| SessionError::Config(format!("{cpv}: {error}")))?;
        }

        let Some(soname) = entry.soname.as_deref() else {
            continue;
        };
        let obj = entry.filename.as_str();
        if !is_libdir(&python_dirname(obj)) {
            continue;
        }
        if qa_soname_no_symlink
            .as_ref()
            .is_some_and(|pattern| pattern.is_match_at_start(obj.trim_matches('/')))
        {
            continue;
        }
        let obj_file_path = image_dir.join(obj.trim_start_matches('/'));
        let sym_file_path = obj_file_path
            .parent()
            .map_or_else(|| PathBuf::from(soname), |parent| parent.join(soname));
        match std::fs::symlink_metadata(&sym_file_path) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&sym_file_path, &error)),
        }
        missing_symlinks.push((obj.to_string(), soname.to_string()));
    }
    crate::util::write_atomic(&needed_filename, rewritten.as_bytes())
        .map_err(|error| io_error(&needed_filename, &error))?;

    let sonames = soname_deps.process();
    if let Some(requires) = sonames.requires_metadata() {
        write_value(&build_info, "REQUIRES", &requires)?;
    }
    match sonames.provides_metadata() {
        Some(provides) => write_value(&build_info, "PROVIDES", &provides)?,
        // check_dyn_libs_inconsistent (util/_dyn_libs/dyn_libs.py:52-65).
        None => {
            if crate::dynlibs::installed_dynlibs(image_dir)
                .map_err(|error| io_error(image_dir, &error))?
            {
                messages.push(
                    " * Error! Installing dynamic libraries (.so) with blank PROVIDES!".into(),
                );
            }
        }
    }
    if !unrecognized_elf_files.is_empty() {
        messages.push(" * QA Notice: Unrecognized ELF file(s):".to_string());
        messages.push(" * ".to_string());
        for entry in &unrecognized_elf_files {
            messages.push(format!(" * \t{}", entry.to_string().trim_end()));
        }
        messages.push(" * ".to_string());
    }
    if !missing_symlinks.is_empty() {
        messages.push(" * QA Notice: Missing soname symlink(s):".to_string());
        messages.push(" * ".to_string());
        for (obj, soname) in &missing_symlinks {
            let directory = python_dirname(obj);
            let directory = directory.trim_start_matches('/');
            let link = if directory.is_empty() {
                soname.clone()
            } else {
                format!("{directory}/{soname}")
            };
            messages.push(format!(" * \t{link} -> {}", python_basename(obj)));
        }
        messages.push(" * ".to_string());
    }
    Ok(messages)
}

/// The `>=<cpv>` atoms `_inject_libc_dep` (doebuild.py:3060-3083) adds to
/// the RDEPEND of `cpv`: one for each installed package
/// `find_libc_deps(vardb, True)` names (dep/libc.py:9-46: the first vardb
/// match of each non-blocker atom expand_new_virt yields for virtual/libc,
/// collected in a set), none when `cpv` is one of them (`pkgcmp` is not None
/// for the same package).
pub(crate) fn libc_dependencies(installed: &crate::dbapi::PackageDb, cpv: &str) -> Vec<String> {
    let mut libc_cpvs = Vec::new();
    for atom in crate::depgraph::expand_new_virt(installed, "virtual/libc") {
        if atom.blocker.is_some() {
            continue;
        }
        if let Some(first) = installed.match_atom(&atom).into_iter().next() {
            libc_cpvs.push(first);
        }
    }
    let own = crate::version::split_cpv(cpv).0;
    let mut injected = Vec::new();
    for libc in crate::pyset::str_set_order(&libc_cpvs) {
        if crate::version::split_cpv(&libc).0 == own {
            // We don't want to inject deps on ourselves (libc)
            return Vec::new();
        }
        injected.push(format!(">={libc}"));
    }
    injected
}

/// `_inject_libc_dep` (doebuild.py:3060-3100): build-info/RDEPEND with
/// [`libc_dependencies`] added.
fn inject_libc_dep(session: &Session, cpv: &str, build_info: &Path) -> Result<(), SessionError> {
    let installed = crate::vardb::load(crate::vardb::vdb_path(&session.eroot)).unwrap_or_default();
    let injected = libc_dependencies(&installed, cpv);
    if injected.is_empty() {
        return Ok(());
    }
    // :3079-3088: the existing lines joined with "\n" and stripped.
    let rdepend = read_optional(&build_info.join("RDEPEND"))?
        .map(|value| {
            value
                .split_inclusive('\n')
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string()
        })
        .filter(|value| !value.is_empty());
    let injected = injected.join(" ");
    let rdepend = match rdepend {
        Some(rdepend) => format!("{rdepend} {}", injected.trim()),
        None => injected,
    };
    write_value(build_info, "RDEPEND", &format!("{rdepend}\n"))
}

/// `portage.util.getlibpaths(ROOT, env=settings)` (util/__init__.py:
/// 1960-1980): LD_LIBRARY_PATH, ROOT/etc/ld.so.conf with its `include`
/// globs, /usr/lib and /lib, normalized.
fn libpaths(session: &Session, root: &Path) -> Result<HashSet<String>, SessionError> {
    fn read_ld_so_conf(
        path: &Path,
        out: &mut Vec<String>,
        depth: usize,
    ) -> Result<(), SessionError> {
        // A self-including file would recurse forever in Python too; bound it.
        if depth > 32 {
            return Ok(());
        }
        let Some(content) = read_optional(path)? else {
            return Ok(());
        };
        for line in crate::util::grabfile(&content) {
            // _ld_so_include_re = r"^include\s+(\S.*)"
            let include = line
                .strip_prefix("include")
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .map(str::trim_start)
                .filter(|rest| !rest.is_empty());
            match include {
                Some(pattern) => {
                    let base = path.parent().unwrap_or(Path::new("/"));
                    for included in glob_paths(&base.join(pattern)) {
                        read_ld_so_conf(&included, out, depth + 1)?;
                    }
                }
                None => out.push(line),
            }
        }
        Ok(())
    }
    let mut paths: Vec<String> = session
        .calling_environment
        .get("LD_LIBRARY_PATH")
        .map(String::as_str)
        .or_else(|| session.configured_value("LD_LIBRARY_PATH"))
        .unwrap_or_default()
        .split(':')
        .map(str::to_string)
        .collect();
    read_ld_so_conf(&root.join("etc/ld.so.conf"), &mut paths, 0)?;
    paths.push("/usr/lib".to_string());
    paths.push("/lib".to_string());
    Ok(paths
        .iter()
        .filter(|path| !path.is_empty())
        .map(|path| crate::util::normalize_path(path))
        .collect())
}

/// `glob.glob(pattern)` for an absolute pattern: each component matched
/// with fnmatch against the directory's entries (hidden ones only by a
/// pattern starting with "."). The order does not matter to the caller.
fn glob_paths(pattern: &Path) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::from("/")];
    for component in pattern.components().skip(1) {
        let part = component.as_os_str().to_string_lossy();
        let magic = part.contains(['*', '?', '[']);
        let mut next = Vec::new();
        for base in &found {
            if !magic {
                let path = base.join(part.as_ref());
                if std::fs::symlink_metadata(&path).is_ok() {
                    next.push(path);
                }
                continue;
            }
            let Ok(entries) = std::fs::read_dir(base) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') && !part.starts_with('.') {
                    continue;
                }
                if crate::executor::collision::python_fnmatch(&name, &part) {
                    next.push(entry.path());
                }
            }
        }
        found = next;
    }
    found
}

#[cfg(unix)]
fn file_identity(metadata: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

/// `os.path.dirname`.
fn python_dirname(path: &str) -> String {
    match path.rfind('/') {
        Some(index) => {
            let head = &path[..=index];
            let trimmed = head.trim_end_matches('/');
            if trimmed.is_empty() {
                head.to_string()
            } else {
                trimmed.to_string()
            }
        }
        None => String::new(),
    }
}

/// `os.path.basename`.
fn python_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A build-info file's text, or None when it does not exist.
fn read_optional(path: &Path) -> Result<Option<String>, SessionError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(path, &error)),
    }
}

/// eapi.py `eapi_has_slot_operator`: every EAPI but 0 through 4-slot-abi.
fn eapi_has_slot_operator(eapi: &str) -> bool {
    !matches!(
        eapi,
        "0" | "1" | "2" | "3" | "4" | "4-python" | "4-slot-abi"
    )
}

/// `Atom.evaluate_conditionals(uselist)` on every atom of `deps`
/// (dep/__init__.py:984-985, 2304-2323).
fn evaluate_atom_conditionals(deps: &mut [Dep], use_enabled: &std::collections::BTreeSet<String>) {
    for dep in deps {
        match dep {
            Dep::Group(inner) => evaluate_atom_conditionals(inner, use_enabled),
            Dep::Token(token) => {
                let Ok(atom) = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS) else {
                    continue;
                };
                if let Some(evaluated) =
                    crate::depgraph::evaluate_use_conditionals(&atom, use_enabled)
                {
                    *token = evaluated.to_string();
                }
            }
        }
    }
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

/// __dyn_install's `__save_ebuild_env --exclude-init-phases |
/// __filter_readonly_variables ... > build-info/environment` and
/// `${PORTAGE_BZIP2_COMMAND} -f9 environment` (phase-functions.sh:766-772):
/// the dump the driver wrote there (`build-info/.environment.raw`),
/// filtered, then bzip2ed.
fn save_environment(
    session: &Session,
    context: &PhaseContext,
    build_info: &Path,
) -> Result<(), SessionError> {
    let raw = build_info.join(".environment.raw");
    if !raw.is_file() {
        return Ok(());
    }
    compress_saved_environment(session, context, &raw, &build_info.join("environment"))
}

/// The end of pkg_postinst with PORTAGE_UPDATE_ENV (phase-functions.sh:
/// 1091-1101): the environment the phase dumped (`${T}/
/// .update_environment.raw`) filtered like build-info's, bzip2ed, and
/// written over the installed entry's environment.bz2.
pub(crate) fn update_installed_environment(
    session: &Session,
    context: &PhaseContext,
    destination: &Path,
) -> Result<(), SessionError> {
    let raw = context.dirs.temp_dir.join(".update_environment.raw");
    if !raw.is_file() {
        return Ok(());
    }
    let environment = context.dirs.temp_dir.join(".update_environment");
    compress_saved_environment(session, context, &raw, &environment)?;
    let compressed = environment.with_extension("bz2");
    let copied = std::fs::copy(&compressed, destination)
        .map(|_| ())
        .map_err(|error| io_error(destination, &error));
    let _ = std::fs::remove_file(&compressed);
    copied
}

/// `__filter_readonly_variables --filter-path --filter-sandbox
/// --allow-extra-vars` of the driver's dump `raw` into `environment`.
///
/// The filter gates BROOT, the prefix variables and ESYSROOT on the running
/// phase's own `${EAPI}` (phase-functions.sh:139-152, bin/eapi.sh
/// ___eapi_has_*). For a binary package that is the binary's EAPI, whether
/// or not an ebuild of the cpv still exists, so this reads the phase
/// context's EAPI, never the repository's metadata.
fn filter_saved_environment(
    context: &PhaseContext,
    raw: &Path,
    environment: &Path,
) -> Result<(), SessionError> {
    crate::executor::ebuild_sh::save_build_info_environment(&context.eapi, raw, environment)
        .map_err(|error| io_error(environment, &error))
}

/// [`filter_saved_environment`], then `${PORTAGE_BZIP2_COMMAND} -f9` of the
/// result (environment.bz2 beside it).
fn compress_saved_environment(
    session: &Session,
    context: &PhaseContext,
    raw: &Path,
    environment: &Path,
) -> Result<(), SessionError> {
    filter_saved_environment(context, raw, environment)?;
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
    command.args(arguments).arg("-f9").arg(environment);
    let output = crate::runtime::block_on(crate::executor::spawn::output(command))
        .map_err(|error| io_error(environment, &error))?;
    if !output.status.success() {
        return Err(SessionError::Io(format!(
            "{program} -f9 {}: {}",
            environment.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// EbuildBuild._record_binpkg_info (EbuildBuild.py:500-523): the binary
/// package the build made is recorded in its build-info, for the vdb:
/// BINPKGMD5 (the package file's MD5) and, with a build id, BUILD_ID.
pub(crate) fn record_binpkg_info(
    build_info: &Path,
    emitted: &crate::binrepo::EmittedBinpkg,
) -> Result<(), SessionError> {
    let bytes = std::fs::read(&emitted.path).map_err(|error| io_error(&emitted.path, &error))?;
    let md5 = crate::manifest::checksum_str(&bytes, "MD5").unwrap_or_default();
    write_value(build_info, "BINPKGMD5", &format!("{md5}\n"))?;
    if let Some(build_id) = emitted.build_id {
        write_value(build_info, "BUILD_ID", &format!("{build_id}\n"))?;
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

#[cfg(test)]
mod saved_environment_eapi_tests {
    use super::filter_saved_environment;
    use crate::executor::{BuildDirs, PhaseContext};

    fn context(dir: &std::path::Path, eapi: &str) -> PhaseContext {
        PhaseContext {
            ebuild: dir.join("missing.ebuild"),
            cpv: "dev-libs/no-ebuild-2".to_string(),
            eapi: eapi.to_string(),
            root: dir.to_path_buf(),
            eprefix: dir.to_string_lossy().into_owned(),
            dirs: BuildDirs::new(dir.join("build"), dir),
            use_flags: Vec::new(),
        }
    }

    fn filtered_names(eapi: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join(".environment.raw");
        std::fs::write(
            &raw,
            "declare -x BROOT=\"/p\"\ndeclare -x EPREFIX=\"/p\"\ndeclare -x KEEP=\"1\"\n",
        )
        .unwrap();
        let environment = dir.path().join("environment");
        filter_saved_environment(&context(dir.path(), eapi), &raw, &environment).unwrap();
        std::fs::read_to_string(&environment)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("declare -x "))
            .map(|line| line.split('=').next().unwrap().to_string())
            .collect()
    }

    // phase-functions.sh:139-152: __filter_readonly_variables drops BROOT
    // (___eapi_has_BROOT, EAPI 7+) and EPREFIX (___eapi_has_prefix_variables,
    // EAPI 3+) by the phase's EAPI, which for a binary package with no
    // ebuild left is the binary's own EAPI (the phase context's).
    #[test]
    fn binary_without_ebuild_filters_by_its_own_eapi() {
        assert_eq!(filtered_names("8"), ["KEEP"]);
        assert_eq!(filtered_names("0"), ["BROOT", "EPREFIX", "KEEP"]);
    }
}

#[cfg(test)]
mod atom_conditional_tests {
    use std::collections::BTreeSet;

    use super::evaluate_atom_conditionals;
    use crate::dep::{UseReduceOptions, paren_enclose, use_reduce};

    // doebuild.py:2781-2788 reduces *DEPEND with token_class=Atom, and
    // use_reduce evaluates each atom's USE conditionals (dep/__init__.py:
    // 984-985, _use_dep.evaluate_conditionals :1262-1320).
    #[test]
    fn recorded_dependencies_have_their_use_conditionals_evaluated() {
        let use_enabled: BTreeSet<String> = ["nls", "ssl"].map(str::to_string).into();
        let uselist: Vec<&str> = use_enabled.iter().map(String::as_str).collect();
        let mut deps = use_reduce(
            ">=app-crypt/gnupg-2.4.8-r2[alternatives(-),nls?,ssl?,tofu?] \
             !app-misc/old[ssl=,!nls=,!tofu?] || ( dev-libs/a[tofu=] dev-libs/b )",
            &UseReduceOptions {
                uselist: &uselist,
                ..UseReduceOptions::default()
            },
        )
        .unwrap();
        evaluate_atom_conditionals(&mut deps, &use_enabled);
        assert_eq!(
            paren_enclose(&deps),
            ">=app-crypt/gnupg-2.4.8-r2[alternatives(-),nls,ssl] \
             !app-misc/old[ssl,-nls,-tofu] || ( dev-libs/a[-tofu] dev-libs/b )"
        );
    }
}
