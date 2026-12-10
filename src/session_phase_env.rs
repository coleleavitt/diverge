//! The ebuild environment Portage's `config.environ()` hands every phase:
//! the configuration's variables (the calling environment, make.conf, the
//! profiles' make.defaults, make.globals and env.d) with the internal and
//! filtered ones left out, and doebuild's defaults on top.
//!
//! References: `lib/portage/package/ebuild/config.py` (`environ`,
//! `regenerate`), `lib/portage/package/ebuild/_config/special_env_vars.py`
//! and `lib/portage/package/ebuild/doebuild.py` (`doebuild_environment`).

use std::collections::BTreeMap;

use crate::session::Session;

/// special_env_vars.py `environ_filter`: variables config.environ() never
/// exports (config.py:3251).
const ENVIRON_FILTER: &[&str] = &[
    "ACCEPT_CHOSTS",
    "ACCEPT_KEYWORDS",
    "ACCEPT_PROPERTIES",
    "ACCEPT_RESTRICT",
    "AUTOCLEAN",
    "BDEPEND",
    "BINPKG_COMPRESS",
    "BINPKG_COMPRESS_FLAGS",
    "CLEAN_DELAY",
    "COLLISION_IGNORE",
    "CONFIG_PROTECT",
    "CONFIG_PROTECT_MASK",
    "DEPEND",
    "EGENCACHE_DEFAULT_OPTS",
    "EMERGE_DEFAULT_OPTS",
    "EMERGE_LOG_DIR",
    "EMERGE_WARNING_DELAY",
    "FETCHCOMMAND",
    "FETCHCOMMAND_FTP",
    "FETCHCOMMAND_HTTP",
    "FETCHCOMMAND_HTTPS",
    "FETCHCOMMAND_RSYNC",
    "FETCHCOMMAND_SFTP",
    "FETCHCOMMAND_SSH",
    "FETCH_WRAPPER",
    "GENTOO_MIRRORS",
    "GLOBSORT",
    "HISTFILE",
    "IDEPEND",
    "INFOPATH",
    "MANPATH",
    "NOCONFMEM",
    "O",
    "PDEPEND",
    "PORTAGE_BACKGROUND",
    "PORTAGE_BACKGROUND_UNMERGE",
    "PORTAGE_BINHOST",
    "PORTAGE_BINPKG_FORMAT",
    "PORTAGE_BUILDDIR_LOCKED",
    "PORTAGE_CHECKSUM_FILTER",
    "PORTAGE_ELOG_CLASSES",
    "PORTAGE_ELOG_MAILFROM",
    "PORTAGE_ELOG_MAILSUBJECT",
    "PORTAGE_ELOG_MAILURI",
    "PORTAGE_ELOG_SYSTEM",
    "PORTAGE_FETCH_CHECKSUM_TRY_MIRRORS",
    "PORTAGE_FETCH_RESUME_MIN_SIZE",
    "PORTAGE_GPG_DIR",
    "PORTAGE_GPG_KEY",
    "PORTAGE_GPG_SIGNING_COMMAND",
    "PORTAGE_IONICE_COMMAND",
    "PORTAGE_LOGDIR",
    "PORTAGE_LOGDIR_CLEAN",
    "PORTAGE_LOG_FILTER_FILE_CMD",
    "PORTAGE_PACKAGE_EMPTY_ABORT",
    "PORTAGE_REPO_DUPLICATE_WARN",
    "PORTAGE_RO_DISTDIRS",
    "PORTAGE_RSYNC_EXTRA_OPTS",
    "PORTAGE_RSYNC_OPTS",
    "PORTAGE_RSYNC_RETRIES",
    "PORTAGE_SSH_OPTS",
    "PORTAGE_SYNC_STALE",
    "PORTAGE_TRUST_HELPER",
    "PORTAGE_USE",
    "POSIXLY_CORRECT",
    "PYTHONUTF8",
    "QUICKPKG_DEFAULT_OPTS",
    "RDEPEND",
    "REPOMAN_DEFAULT_OPTS",
    "RESUMECOMMAND",
    "RESUMECOMMAND_FTP",
    "RESUMECOMMAND_HTTP",
    "RESUMECOMMAND_HTTPS",
    "RESUMECOMMAND_RSYNC",
    "RESUMECOMMAND_SFTP",
    "RESUMECOMMAND_SSH",
    "SRC_URI",
    "SYNC",
    "UNINSTALL_IGNORE",
    "USER",
    "USE_EXPAND_HIDDEN",
    "USE_ORDER",
    "__PORTAGE_HELPER",
];

/// special_env_vars.py `environ_whitelist`: once `${T}/environment` holds
/// the saved ebuild environment, the only variables config.environ() still
/// passes in (config.py:3259-3268, bug #189417), with the
/// `^(CCACHE_|DISTCC_|QEMU_)` names of `environ_whitelist_re`.
const ENVIRON_WHITELIST: &[&str] = &[
    "A",
    "AA",
    "ACCEPT_LICENSE",
    "BASH_ENV",
    "BASH_FUNC____in_portage_iuse%%",
    "BINPKG_FORMAT",
    "BROOT",
    "BUILD_ID",
    "BUILD_PREFIX",
    "CATEGORY",
    "COLORTERM",
    "COLUMNS",
    "CVS_RSH",
    "D",
    "DISPLAY",
    "DISTDIR",
    "DOC_SYMLINKS_DIR",
    "EAPI",
    "EBUILD",
    "EBUILD_FORCE_TEST",
    "EBUILD_PHASE",
    "EBUILD_PHASE_FUNC",
    "ECHANGELOG_USER",
    "ECLASSDIR",
    "ECLASS_DEPTH",
    "ED",
    "EDITOR",
    "EMERGE_FROM",
    "ENV_UNSET",
    "EPREFIX",
    "EROOT",
    "ESYSROOT",
    "FEATURES",
    "FILESDIR",
    "GPG_AGENT_INFO",
    "HOME",
    "INSTALL_MASK",
    "LANG",
    "LC_ALL",
    "LC_COLLATE",
    "LC_CTYPE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_PAPER",
    "LC_TIME",
    "LD_PRELOAD",
    "LESS",
    "LESSOPEN",
    "LOCPATH",
    "LOGNAME",
    "LS_COLORS",
    "MAKEFLAGS",
    "MAKEOPTS",
    "MERGE_TYPE",
    "NINJAOPTS",
    "NOCOLOR",
    "NO_COLOR",
    "P",
    "PAGER",
    "PATH",
    "PF",
    "PKGDIR",
    "PKGUSE",
    "PKG_INSTALL_MASK",
    "PKG_LOGDIR",
    "PKG_TMPDIR",
    "PM_EBUILD_HOOK_DIR",
    "PN",
    "PORTAGE_ACTUAL_DISTDIR",
    "PORTAGE_ARCHLIST",
    "PORTAGE_BASHRC",
    "PORTAGE_BASHRC_FILES",
    "PORTAGE_BINPKG_FILE",
    "PORTAGE_BINPKG_TAR_OPTS",
    "PORTAGE_BINPKG_TMPFILE",
    "PORTAGE_BIN_PATH",
    "PORTAGE_BUILDDIR",
    "PORTAGE_BUILD_GROUP",
    "PORTAGE_BUILD_USER",
    "PORTAGE_BUNZIP2_COMMAND",
    "PORTAGE_BZIP2_COMMAND",
    "PORTAGE_COLORMAP",
    "PORTAGE_COMPRESS",
    "PORTAGE_COMPRESSION_COMMAND",
    "PORTAGE_COMPRESS_EXCLUDE_SUFFIXES",
    "PORTAGE_CONFIGROOT",
    "PORTAGE_DEBUG",
    "PORTAGE_DEPCACHEDIR",
    "PORTAGE_DOHTML_UNWARNED_SKIPPED_EXTENSIONS",
    "PORTAGE_DOHTML_UNWARNED_SKIPPED_FILES",
    "PORTAGE_DOHTML_WARN_ON_SKIPPED_FILES",
    "PORTAGE_EBUILD_EXIT_FD",
    "PORTAGE_EBUILD_EXIT_FILE",
    "PORTAGE_ECLASS_LOCATIONS",
    "PORTAGE_FEATURES",
    "PORTAGE_GID",
    "PORTAGE_GRPNAME",
    "PORTAGE_INST_GID",
    "PORTAGE_INST_UID",
    "PORTAGE_INTERNAL_CALLER",
    "PORTAGE_IPC_ALIVE_FD",
    "PORTAGE_IPC_DAEMON",
    "PORTAGE_IUSE",
    "PORTAGE_LOG_FILE",
    "PORTAGE_OVERRIDE_EPREFIX",
    "PORTAGE_PIPE_FD",
    "PORTAGE_PROPERTIES",
    "PORTAGE_PYM_PATH",
    "PORTAGE_PYTHON",
    "PORTAGE_PYTHONPATH",
    "PORTAGE_QUIET",
    "PORTAGE_REPOSITORIES",
    "PORTAGE_REPO_NAME",
    "PORTAGE_REPO_REVISIONS",
    "PORTAGE_RESTRICT",
    "PORTAGE_SOCKS5_PROXY",
    "PORTAGE_TMPDIR",
    "PORTAGE_UPDATE_ENV",
    "PORTAGE_USERNAME",
    "PORTAGE_VERBOSE",
    "PORTAGE_WORKDIR_MODE",
    "PORTAGE_XATTR_EXCLUDE",
    "PORTDIR",
    "PORTDIR_OVERLAY",
    "PR",
    "PREROOTPATH",
    "PV",
    "PVR",
    "PYTHONDONTWRITEBYTECODE",
    "REPLACED_BY_VERSION",
    "REPLACING_VERSIONS",
    "ROOT",
    "ROOTPATH",
    "SANDBOX_LOG",
    "SSH_AGENT_PID",
    "SSH_AUTH_SOCK",
    "STY",
    "SYSROOT",
    "T",
    "TEMP",
    "TERM",
    "TERMCAP",
    "TMP",
    "TMPDIR",
    "USER",
    "USERLAND",
    "USE_EXPAND",
    "USE_ORDER",
    "WINDOW",
    "WORKDIR",
    "XARGS",
    "XAUTHORITY",
    "__PORTAGE_TEST_HARDLINK_LOCKS",
    "ftp_proxy",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// util/locale.py:21-35 `locale_categories`.
const LOCALE_CATEGORIES: &[&str] = &[
    "LC_COLLATE",
    "LC_CTYPE",
    "LC_MONETARY",
    "LC_MESSAGES",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_ADDRESS",
    "LC_IDENTIFICATION",
    "LC_MEASUREMENT",
    "LC_NAME",
    "LC_PAPER",
    "LC_TELEPHONE",
];

/// Whether `name` passes `environ_whitelist` or `environ_whitelist_re`.
pub(crate) fn environ_whitelisted(name: &str) -> bool {
    ENVIRON_WHITELIST.binary_search(&name).is_ok()
        || ["CCACHE_", "DISTCC_", "QEMU_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// `config.environ()` for a phase: every configuration variable but the
/// `env_blacklist` (config.py:765-769) and `environ_filter` ones, the
/// incremental variables stacked (config.py:2761-2808, sorted), and
/// doebuild_environment's MAKEOPTS default (doebuild.py:675-683).
///
/// USE and FEATURES are not here: the phase context and
/// [`Session::phase_environment`] set them.
pub(crate) fn config_environment(session: &Session) -> BTreeMap<String, String> {
    let mut environment: BTreeMap<String, String> = BTreeMap::new();
    if let Some(profile) = &session.profile {
        environment.extend(profile.variables.clone());
    }
    environment.extend(session.variables.clone());
    // USE_ORDER puts the calling environment ("env") above make.conf.
    environment.extend(session.calling_environment.clone());
    for name in crate::config::INCREMENTAL_VARIABLES {
        if environment.contains_key(*name) {
            let mut tokens = session.configured_tokens(name);
            tokens.sort();
            environment.insert((*name).to_string(), tokens.join(" "));
        }
    }
    // config.__init__ (config.py:1040-1051): USERLAND defaults to GNU
    // (BSD on a BSD or DragonFly system).
    environment
        .entry("USERLAND".to_string())
        .or_insert_with(|| {
            if cfg!(any(
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "dragonfly"
            )) {
                "BSD".to_string()
            } else {
                "GNU".to_string()
            }
        });
    // config.__init__ (config.py:1036-1038): CBUILD defaults to CHOST.
    if !environment.contains_key("CBUILD")
        && let Some(chost) = environment.get("CHOST").cloned()
    {
        environment.insert("CBUILD".to_string(), chost);
    }
    environment.insert(
        "ACCEPT_LICENSE".to_string(),
        session.accept_license().join(" "),
    );
    // doebuild_environment reads the whole configuration, not only what
    // config.environ exports.
    let mut settings = environment.clone();
    environment.retain(|name, _| {
        ENVIRON_FILTER.binary_search(&name.as_str()).is_err()
            && !crate::config::PACKAGE_ENV_INTERNAL_VARIABLES.contains(&name.as_str())
            && name != "USE"
            && name != "FEATURES"
    });
    // doebuild.py:675-683: MAKEOPTS conflicts with MAKEFLAGS.
    if !environment.contains_key("MAKEOPTS") && !environment.contains_key("MAKEFLAGS") {
        let jobs = std::thread::available_parallelism().map_or(1, usize::from);
        environment.insert("MAKEOPTS".to_string(), format!("-j{jobs}"));
        environment
            .entry("GNUMAKEFLAGS".to_string())
            .or_insert_with(|| format!("--load-average {jobs} --output-sync=line"));
    }
    if let Some(makeopts) = environment.get("MAKEOPTS") {
        settings.insert("MAKEOPTS".to_string(), makeopts.clone());
    }
    if let Some(command) = compression_command(&settings) {
        environment.insert("PORTAGE_COMPRESSION_COMMAND".to_string(), command);
    }
    environment
}

/// `_compressors[...]["compress"]` (util/compression_probe.py:9-50).
fn compressor(name: &str) -> Option<&'static str> {
    Some(match name {
        "bzip2" => "${PORTAGE_BZIP2_COMMAND} ${BINPKG_COMPRESS_FLAGS}",
        "gzip" => "gzip ${BINPKG_COMPRESS_FLAGS}",
        "lz4" => "lz4 ${BINPKG_COMPRESS_FLAGS}",
        "lzip" => "lzip ${BINPKG_COMPRESS_FLAGS}",
        "lzop" => "lzop ${BINPKG_COMPRESS_FLAGS}",
        "xz" => "xz -T{JOBS} --memlimit-compress=50% -q ${BINPKG_COMPRESS_FLAGS}",
        "zstd" => "zstd -T{JOBS} ${BINPKG_COMPRESS_FLAGS}",
        _ => return None,
    })
}

/// doebuild_environment's PORTAGE_COMPRESSION_COMMAND (doebuild.py:
/// 727-780): BINPKG_COMPRESS's compressor (default bzip2) with
/// BINPKG_COMPRESS_FLAGS_<NAME> in place of BINPKG_COMPRESS_FLAGS when set,
/// {JOBS} from MAKEOPTS, expanded against the configuration; "cat" for an
/// empty BINPKG_COMPRESS; unset for an unknown method or a compressor not
/// on PATH (where Portage also writes a warning, which the port leaves out:
/// it builds this environment once per phase, not once per doebuild).
fn compression_command(environment: &BTreeMap<String, String>) -> Option<String> {
    let name = environment
        .get("BINPKG_COMPRESS")
        .map_or("bzip2", String::as_str);
    let Some(template) = compressor(name) else {
        return name.is_empty().then(|| "cat".to_string());
    };
    let mut template = template.to_string();
    let flags = format!("BINPKG_COMPRESS_FLAGS_{}", name.to_uppercase());
    if environment.contains_key(&flags) {
        template = template.replace("${BINPKG_COMPRESS_FLAGS}", &format!("${{{flags}}}"));
    }
    let template = template.replace(
        "{JOBS}",
        &makeopts_to_job_count(environment.get("MAKEOPTS").map_or("1", String::as_str)),
    );
    let settings: std::collections::HashMap<String, String> = environment
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let binary = shell_words::split(&crate::config::varexpand(&template, &settings))
        .ok()?
        .into_iter()
        .next()?;
    crate::sync::find_binary(&binary)?;
    let words: Vec<String> = shell_words::split(&template)
        .ok()?
        .iter()
        .map(|word| crate::config::varexpand(word, &settings))
        .filter(|word| !word.is_empty())
        .collect();
    Some(words.join(" "))
}

/// `makeopts_to_job_count` (util/cpuinfo.py:55-70): the last `-jN` or
/// `--jobs= N` count in MAKEOPTS, else the CPU count.
fn makeopts_to_job_count(makeopts: &str) -> String {
    let cpus = || {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .to_string()
    };
    if makeopts.is_empty() {
        return cpus();
    }
    // re.match(r".*(j|--jobs=\s)\s*([0-9]+)", makeopts): the greedy `.*`
    // takes the last place a "j" (or "--jobs=" and a space) is followed by
    // optional whitespace and digits.
    let bytes = makeopts.as_bytes();
    for start in (0..bytes.len()).rev() {
        let after = if bytes[start] == b'j' {
            start + 1
        } else if makeopts[start..].starts_with("--jobs=")
            && bytes.get(start + 7).is_some_and(u8::is_ascii_whitespace)
        {
            start + 8
        } else {
            continue;
        };
        let rest = makeopts[after..].trim_start();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            return digits;
        }
    }
    cpus()
}

/// What a session adds to a phase's own environment: config.environ()'s
/// configuration variables ([`crate::session_phase_env`]), the session's
/// settings (FEATURES, DISTDIR, ...) and each package's package.env.
#[derive(Clone)]
pub(crate) struct SessionPhaseEnvironment {
    pub(crate) config: BTreeMap<String, String>,
    pub(crate) session: BTreeMap<String, String>,
    pub(crate) packages: Result<BTreeMap<String, BTreeMap<String, String>>, String>,
    /// Each ebuild's SRC_URI, for doebuild's `A`.
    pub(crate) sources: BTreeMap<String, PackageSources>,
    pub(crate) repo_revisions: crate::session_repo_revisions::RepoRevisions,
}

/// What doebuild reads to compute a package's `A`: its SRC_URI, IUSE and
/// EAPI.
#[derive(Clone, Debug)]
pub(crate) struct PackageSources {
    pub(crate) src_uri: String,
    pub(crate) properties: String,
    pub(crate) restrict: String,
    pub(crate) eapi: String,
}

impl SessionPhaseEnvironment {
    pub(crate) fn configure(
        &self,
        phase: crate::executor::Phase,
        environment: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, String> {
        use crate::executor::Phase;
        // config.environ (config.py:3237-3268): once ${T}/environment holds
        // the saved ebuild environment, only environ_whitelist variables
        // come in from the configuration, so that variables an ebuild unset
        // stay unset (bug #189417). Not for clean, cleanrm, depend, fetch.
        let saved_environment = !matches!(phase, Phase::Clean | Phase::Depend | Phase::Fetch)
            && environment
                .get("T")
                .is_some_and(|temp| std::path::Path::new(temp).join("environment").exists());
        let mut configured: BTreeMap<String, String> = self
            .config
            .iter()
            .filter(|(name, _)| {
                !saved_environment || crate::session_phase_env::environ_whitelisted(name)
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        configured.extend(environment.clone());
        configured.extend(self.session.clone());
        crate::session::apply_package_phase_environment(
            &mut configured,
            &self.packages,
            saved_environment,
        )?;
        // doebuild (doebuild.py:604-624) puts A in the package's config layer
        // for every phase but depend: the distfiles of SRC_URI under the
        // package's USE.
        if phase != Phase::Depend
            && let (Some(category), Some(pf)) = (configured.get("CATEGORY"), configured.get("PF"))
        {
            let distfiles = self
                .sources
                .get(&format!("{category}/{pf}"))
                .map(|sources| {
                    let enabled_use = configured
                        .get("USE")
                        .map(|value| value.split_whitespace().map(str::to_string).collect())
                        .unwrap_or_default();
                    crate::session_fetch::distfile_names(
                        &sources.src_uri,
                        &enabled_use,
                        &sources.eapi,
                    )
                });
            configured.insert("A".to_string(), distfiles.unwrap_or_default());
        }
        // config._lazy_vars (config.py:1694-1705): PORTAGE_PROPERTIES and
        // PORTAGE_RESTRICT are the package's PROPERTIES and RESTRICT reduced
        // with its USE, flattened, deduplicated and sorted ("" when the
        // string is invalid).
        if let (Some(category), Some(pf)) = (configured.get("CATEGORY"), configured.get("PF"))
            && let Some(sources) = self.sources.get(&format!("{category}/{pf}"))
        {
            let enabled_use: Vec<&str> = configured
                .get("USE")
                .map(|value| value.split_whitespace().collect())
                .unwrap_or_default();
            let options = crate::dep::UseReduceOptions {
                uselist: &enabled_use,
                ..crate::dep::UseReduceOptions::default()
            };
            let flattened = |value: &str| {
                let tokens: std::collections::BTreeSet<String> =
                    crate::dep::use_reduce(value, &options)
                        .map(|reduced| crate::dep::flatten(&reduced).into_iter().collect())
                        .unwrap_or_default();
                tokens.into_iter().collect::<Vec<_>>().join(" ")
            };
            let properties = flattened(&sources.properties);
            let restrict = flattened(&sources.restrict);
            configured.insert("PORTAGE_PROPERTIES".to_string(), properties);
            configured.insert("PORTAGE_RESTRICT".to_string(), restrict);
        }
        self.repo_revisions.apply(&mut configured);
        for (name, value) in use_expand_variables(&configured) {
            if !saved_environment || environ_whitelisted(&name) {
                configured.insert(name, value);
            }
        }
        // doebuild_environment pops PORTDIR_OVERLAY (doebuild.py:514), and
        // config.environ drops PORTDIR and ECLASSDIR for an EAPI that does
        // not export them, every EAPI after 6 (config.py:3350-3353,
        // eapi.py:298-302).
        configured.remove("PORTDIR_OVERLAY");
        let exports_portdir = configured
            .get("EAPI")
            .and_then(|eapi| eapi.parse::<u32>().ok())
            .is_none_or(|eapi| eapi <= 6);
        if !exports_portdir {
            configured.remove("PORTDIR");
            configured.remove("ECLASSDIR");
        }
        // EbuildPhase._setup_locale (EbuildPhase.py:51-56) for EAPIs with
        // posixish_locale (6 on): split_LC_ALL (util/locale.py:164-176) sets
        // every locale category to LC_ALL, and config.environ drops the
        // emptied LC_ALL (config.py:3337-3348). The LC_CTYPE sanity check
        // that follows only changes a locale whose ASCII case mapping is not
        // POSIX's.
        let posixish = configured
            .get("EAPI")
            .and_then(|eapi| eapi.parse::<u32>().ok())
            .is_some_and(|eapi| eapi >= 6);
        // The removal happens whether or not LC_ALL is empty.
        if posixish
            && let Some(lc_all) = configured.remove("LC_ALL")
            && !lc_all.is_empty()
        {
            for category in LOCALE_CATEGORIES {
                configured.insert((*category).to_string(), lc_all.clone());
            }
        }
        Ok(configured)
    }
}

/// The USE_EXPAND variables config.setcpv puts in the package's environment
/// (config.py:2234-2264): each USE_EXPAND name, upper-cased, with the value
/// `_lazy_use_expand.__getitem__` gives it (config.py:1707-1775): the
/// enabled flags of its prefix, in the order of the variable's configured
/// value (`_use_expand_dict`, config.py:2811-2817) and then sorted, kept
/// only where the package's IUSE has them and once each.
///
/// `configured` holds USE (PORTAGE_USE, which config.environ exports as USE,
/// config.py:3292) and the package's IUSE_EFFECTIVE. A `<prefix>_*` wildcard
/// needs no step of its own here: setcpv already added the unmasked IUSE
/// flags it stands for to USE (:2260-2261), and "*" itself is never in
/// has_iuse, so the wildcard branch of __getitem__ leaves the same value.
/// Before EAPI 5 (no IUSE_EFFECTIVE) portage_iuse is the explicit IUSE plus
/// _get_implicit_iuse (config.py:2356-2387); the USE flags that survived
/// setcpv's IUSE filter (:2224-2232) are in it, except those only the
/// USE_EXPAND_HIDDEN `<prefix>_.*` patterns let through, whose suffix is
/// the literal ".*" in has_iuse.
fn use_expand_variables(configured: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let words = |name: &str| -> Vec<&str> {
        configured
            .get(name)
            .map(|value| value.split_whitespace().collect())
            .unwrap_or_default()
    };
    let use_flags: std::collections::BTreeSet<&str> = words("USE").into_iter().collect();
    let portage_iuse: std::collections::BTreeSet<String> = if configured
        .contains_key("IUSE_EFFECTIVE")
    {
        words("IUSE_EFFECTIVE")
            .into_iter()
            .map(str::to_string)
            .collect()
    } else {
        let hidden: Vec<String> = words("USE_EXPAND_HIDDEN")
            .into_iter()
            .map(|name| format!("{}_", name.to_lowercase()))
            .collect();
        let explicit: std::collections::BTreeSet<&str> = words("IUSE")
            .into_iter()
            .map(|flag| flag.trim_start_matches(['+', '-']))
            .collect();
        use_flags
            .iter()
            .filter(|flag| {
                explicit.contains(*flag) || !hidden.iter().any(|prefix| flag.starts_with(prefix))
            })
            .map(|flag| (*flag).to_string())
            .collect()
    };
    words("USE_EXPAND")
        .into_iter()
        .map(|name| {
            let key = name.to_uppercase();
            let prefix = format!("{}_", name.to_lowercase());
            let expand_flags: std::collections::BTreeSet<&str> = use_flags
                .iter()
                .filter_map(|flag| flag.strip_prefix(prefix.as_str()))
                .collect();
            let has_iuse: std::collections::BTreeSet<&str> = portage_iuse
                .iter()
                .filter_map(|flag| flag.strip_prefix(prefix.as_str()))
                .collect();
            let configured_order = words(&key);
            let mut var_split: Vec<&str> = configured_order
                .iter()
                .copied()
                .filter(|flag| expand_flags.contains(flag))
                .collect();
            var_split.extend(
                expand_flags
                    .iter()
                    .copied()
                    .filter(|flag| !configured_order.contains(flag)),
            );
            let mut remaining: std::collections::BTreeSet<&str> = has_iuse
                .iter()
                .copied()
                .filter(|flag| var_split.contains(flag))
                .collect();
            let value: Vec<&str> = var_split
                .into_iter()
                .filter(|flag| remaining.remove(flag))
                .collect();
            (key, value.join(" "))
        })
        .collect()
}

/// has_version and best_version against the installed packages of the
/// root being merged to: QueryCommand.__call__
/// (lib/portage/package/ebuild/_ipc/QueryCommand.py), which emerge's ebuild
/// IPC daemon runs for phase-helpers.sh's
/// ___best_version_and_has_version_common.
#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct InstalledQueries {
    eroot: std::path::PathBuf,
}

#[cfg(unix)]
impl InstalledQueries {
    pub(crate) fn new(session: &Session) -> Self {
        Self {
            eroot: session.eroot.clone(),
        }
    }
}

#[cfg(unix)]
impl crate::executor::PhaseQueries for InstalledQueries {
    fn query(&self, command: &str, root: &str, atom: &str) -> crate::executor::QueryReply {
        let reply = |stdout: String, stderr: String, code: i32| crate::executor::QueryReply {
            stdout,
            stderr,
            code,
        };
        // `root = normalize_path(root or os.sep).rstrip(os.sep) + os.sep`
        // and `if root not in db`: the only root here is EROOT.
        let normalized = std::path::Path::new(if root.is_empty() { "/" } else { root })
            .components()
            .collect::<std::path::PathBuf>();
        if normalized != self.eroot.components().collect::<std::path::PathBuf>() {
            let shown = format!("{}/", normalized.to_string_lossy().trim_end_matches('/'));
            return reply(
                String::new(),
                format!("{command}: Invalid ROOT: {shown}\n"),
                3,
            );
        }
        if command != "has_version" && command != "best_version" {
            return reply(String::new(), format!("Invalid command: {command}\n"), 3);
        }
        // allow_repo=eapi_has_repo_deps(eapi): no released EAPI has repo
        // deps.
        let Ok(atom) = crate::atom::Atom::parse(atom) else {
            return reply(
                String::new(),
                format!("{command}: Invalid atom: {atom}\n"),
                2,
            );
        };
        let installed = match crate::vardb::load(crate::vardb::vdb_path(&self.eroot)) {
            Ok(installed) => installed,
            Err(error) => return reply(String::new(), format!("{command}: {error}\n"), 3),
        };
        // vardb.match sorts ascending, so `best` is the last match.
        let matches = installed.match_atom(&atom);
        if command == "has_version" {
            reply(String::new(), String::new(), i32::from(matches.is_empty()))
        } else {
            let best = matches.last().cloned().unwrap_or_default();
            reply(format!("{best}\n"), String::new(), 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use super::{
        SessionPhaseEnvironment,
        config_environment,
        makeopts_to_job_count,
        use_expand_variables,
    };
    use crate::dbapi::PackageDb;
    use crate::executor::Phase;
    use crate::session::Session;

    fn session(
        root: &std::path::Path,
        variables: &[(&str, &str)],
        calling: &[(&str, &str)],
    ) -> Session {
        Session {
            config_root: root.to_path_buf(),
            eroot: root.to_path_buf(),
            eprefix: String::new(),
            variables: variables
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect::<HashMap<_, _>>(),
            calling_environment: calling
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            available: PackageDb::new(),
            installed: PackageDb::new(),
            profile: None,
            repos: Vec::new(),
        }
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    /// config.setcpv exports every USE_EXPAND variable (config.py:2257-2264),
    /// with _lazy_use_expand's value (config.py:1735-1775): the enabled
    /// flags of its prefix in the configured value's order, then sorted,
    /// filtered to the package's IUSE_EFFECTIVE, each once; "" when none.
    #[test]
    fn use_expand_variables_follow_lazy_use_expand() {
        let configured = map(&[
            ("USE_EXPAND", "ALSA_CARDS CAMERAS video_cards"),
            ("ALSA_CARDS", "usb hda usb"),
            (
                "USE",
                "alsa_cards_hda alsa_cards_usb alsa_cards_zz video_cards_radeon",
            ),
            (
                "IUSE_EFFECTIVE",
                "alsa_cards_hda alsa_cards_usb alsa_cards_zz camera_x video_cards_radeon",
            ),
        ]);
        assert_eq!(
            use_expand_variables(&configured),
            [
                ("ALSA_CARDS".to_string(), "usb hda zz".to_string()),
                ("CAMERAS".to_string(), String::new()),
                ("VIDEO_CARDS".to_string(), "radeon".to_string()),
            ]
        );
    }

    /// Before EAPI 5 portage_iuse is the explicit IUSE plus
    /// _get_implicit_iuse (config.py:2356-2387); a flag only its
    /// USE_EXPAND_HIDDEN `<prefix>_.*` pattern admits has the suffix ".*"
    /// in has_iuse and never matches.
    #[test]
    fn use_expand_variables_before_iuse_effective() {
        let configured = map(&[
            ("USE_EXPAND", "KERNEL ALSA_CARDS"),
            ("USE_EXPAND_HIDDEN", "KERNEL"),
            ("IUSE", "+alsa_cards_hda kernel_freebsd"),
            ("USE", "alsa_cards_hda kernel_linux kernel_freebsd"),
        ]);
        assert_eq!(
            use_expand_variables(&configured),
            [
                ("KERNEL".to_string(), "freebsd".to_string()),
                ("ALSA_CARDS".to_string(), "hda".to_string()),
            ]
        );
    }

    /// doebuild_environment pops PORTDIR_OVERLAY (doebuild.py:514);
    /// config.environ drops PORTDIR and ECLASSDIR after EAPI 6
    /// (config.py:3350-3353, eapi.py:298-302).
    #[test]
    fn portdir_is_exported_only_up_to_eapi_6() {
        let environment = SessionPhaseEnvironment {
            config: map(&[
                ("PORTDIR", "/var/db/repos/gentoo"),
                ("ECLASSDIR", "/var/db/repos/gentoo/eclass"),
                ("PORTDIR_OVERLAY", "/overlay"),
            ]),
            session: BTreeMap::new(),
            packages: Ok(BTreeMap::new()),
            sources: BTreeMap::new(),
            repo_revisions: Default::default(),
        };
        let configured = |eapi: &str| {
            environment
                .configure(Phase::SrcInstall, &map(&[("EAPI", eapi)]))
                .unwrap()
        };
        let eapi6 = configured("6");
        assert_eq!(
            eapi6.get("PORTDIR").map(String::as_str),
            Some("/var/db/repos/gentoo")
        );
        assert!(eapi6.contains_key("ECLASSDIR"));
        assert!(!eapi6.contains_key("PORTDIR_OVERLAY"));
        let eapi7 = configured("7");
        assert!(!eapi7.contains_key("PORTDIR"));
        assert!(!eapi7.contains_key("ECLASSDIR"));
    }

    /// config.environ (config.py:3250-3269): every configuration variable
    /// but environ_filter and env_blacklist, the calling environment above
    /// make.conf (USE_ORDER "env:..."), and doebuild's MAKEOPTS default
    /// (doebuild.py:675-683).
    /// config.__init__ defaults CBUILD to CHOST (config.py:1036-1038) and
    /// USERLAND to GNU on Linux (:1040-1051); config.environ exports
    /// neither over a configured value.
    #[test]
    fn config_environment_defaults_cbuild_and_userland() {
        let dir = tempfile::tempdir().unwrap();
        let environment = config_environment(&session(
            dir.path(),
            &[("CHOST", "x86_64-pc-linux-gnu")],
            &[],
        ));
        assert_eq!(environment["CBUILD"], "x86_64-pc-linux-gnu");
        assert_eq!(environment["USERLAND"], "GNU");

        let environment = config_environment(&session(
            dir.path(),
            &[
                ("CHOST", "x86_64-pc-linux-gnu"),
                ("CBUILD", "aarch64-unknown-linux-gnu"),
            ],
            &[("USERLAND", "BSD")],
        ));
        assert_eq!(environment["CBUILD"], "aarch64-unknown-linux-gnu");
        assert_eq!(environment["USERLAND"], "BSD");
        assert!(!config_environment(&session(dir.path(), &[], &[])).contains_key("CBUILD"));
    }

    /// doebuild_environment's PORTAGE_COMPRESSION_COMMAND (doebuild.py:
    /// 727-780) from _compressors (util/compression_probe.py:9-50): the
    /// BINPKG_COMPRESS compressor (bzip2 by default) expanded against the
    /// configuration, {JOBS} from MAKEOPTS, the per-method flags in place of
    /// BINPKG_COMPRESS_FLAGS; "cat" when BINPKG_COMPRESS is empty; nothing
    /// for an unknown method.
    #[test]
    fn config_environment_sets_the_binpkg_compression_command() {
        let dir = tempfile::tempdir().unwrap();
        let command = |variables: &[(&str, &str)]| {
            config_environment(&session(dir.path(), variables, &[]))
                .get("PORTAGE_COMPRESSION_COMMAND")
                .cloned()
        };
        if crate::sync::find_binary("bzip2").is_some() {
            assert_eq!(
                command(&[
                    ("PORTAGE_BZIP2_COMMAND", "bzip2"),
                    ("BINPKG_COMPRESS_FLAGS", "-9")
                ]),
                Some("bzip2 -9".to_string())
            );
        }
        if crate::sync::find_binary("zstd").is_some() {
            assert_eq!(
                command(&[
                    ("BINPKG_COMPRESS", "zstd"),
                    ("MAKEOPTS", "-j3 -l4"),
                    ("BINPKG_COMPRESS_FLAGS", "-1"),
                    ("BINPKG_COMPRESS_FLAGS_ZSTD", "-19"),
                ]),
                Some("zstd -T3 -19".to_string())
            );
        }
        assert_eq!(command(&[("BINPKG_COMPRESS", "")]), Some("cat".to_string()));
        assert_eq!(command(&[("BINPKG_COMPRESS", "brotli")]), None);
    }

    /// makeopts_to_job_count (util/cpuinfo.py:55-70): the last -jN or
    /// "--jobs= N" count, else the CPU count.
    #[test]
    fn makeopts_job_count_takes_the_last_jobs_option() {
        let cpus = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .to_string();
        assert_eq!(makeopts_to_job_count("-j4"), "4");
        assert_eq!(makeopts_to_job_count("-j2 -l3 -j 5"), "5");
        assert_eq!(makeopts_to_job_count("--jobs= 6"), "6");
        assert_eq!(makeopts_to_job_count("--jobs=6"), cpus);
        assert_eq!(makeopts_to_job_count("-l3"), cpus);
        assert_eq!(makeopts_to_job_count(""), cpus);
    }

    #[test]
    fn config_environment_exports_configuration_without_filtered_variables() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(
            dir.path(),
            &[
                ("CFLAGS", ""),
                ("LDFLAGS", "-Wl,-O1"),
                ("PORTAGE_COMPRESS", "bzip2"),
                ("CONFIG_PROTECT", "/etc"),
                ("ACCEPT_KEYWORDS", "x86"),
                ("SRC_URI", "https://example.org/a.tar.gz"),
                ("USE", "foo"),
                ("FEATURES", "sandbox"),
            ],
            &[
                ("CFLAGS", "-O1"),
                ("PATH", "/usr/bin:/bin"),
                ("ROOT", "/elsewhere"),
            ],
        );

        let environment = config_environment(&session);

        assert_eq!(environment["CFLAGS"], "-O1");
        assert_eq!(environment["LDFLAGS"], "-Wl,-O1");
        assert_eq!(environment["PORTAGE_COMPRESS"], "bzip2");
        assert_eq!(environment["PATH"], "/usr/bin:/bin");
        assert_eq!(environment["ACCEPT_LICENSE"], "* -@EULA");
        for filtered in [
            "CONFIG_PROTECT",
            "ACCEPT_KEYWORDS",
            "SRC_URI",
            "ROOT",
            "USE",
            "FEATURES",
        ] {
            assert!(!environment.contains_key(filtered), "{filtered} exported");
        }
        assert!(environment["MAKEOPTS"].starts_with("-j"));
        assert!(environment["GNUMAKEFLAGS"].ends_with("--output-sync=line"));
    }

    /// doebuild.py:675-676: no MAKEOPTS default when MAKEFLAGS is set.
    #[test]
    fn config_environment_keeps_makeflags_without_a_makeopts_default() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(dir.path(), &[("MAKEFLAGS", "-j3")], &[]);

        let environment = config_environment(&session);

        assert_eq!(environment["MAKEFLAGS"], "-j3");
        assert!(!environment.contains_key("MAKEOPTS"));
        assert!(!environment.contains_key("GNUMAKEFLAGS"));
    }

    /// config.environ (config.py:3237-3268): once ${T}/environment exists,
    /// only environ_whitelist variables come from the configuration (bug
    /// #189417), except for the clean, depend and fetch phases; the phase's
    /// own variables always do.
    #[test]
    fn saved_environment_limits_configuration_to_the_whitelist() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("temp");
        std::fs::create_dir_all(&temp).unwrap();
        let environment = SessionPhaseEnvironment {
            config: BTreeMap::from([
                ("CFLAGS".to_string(), "-O2".to_string()),
                ("MAKEOPTS".to_string(), "-j2".to_string()),
                ("CCACHE_DIR".to_string(), "/cache".to_string()),
            ]),
            session: BTreeMap::from([("FEATURES".to_string(), "sandbox".to_string())]),
            packages: Ok(BTreeMap::new()),
            sources: BTreeMap::new(),
            repo_revisions: Default::default(),
        };
        let phase = BTreeMap::from([("T".to_string(), temp.to_string_lossy().into_owned())]);

        let before = environment.configure(Phase::SrcCompile, &phase).unwrap();
        assert_eq!(before["CFLAGS"], "-O2");

        std::fs::write(temp.join("environment"), "").unwrap();
        let after = environment.configure(Phase::SrcCompile, &phase).unwrap();
        assert!(!after.contains_key("CFLAGS"));
        assert_eq!(after["MAKEOPTS"], "-j2");
        assert_eq!(after["CCACHE_DIR"], "/cache");
        assert_eq!(after["FEATURES"], "sandbox");
        assert_eq!(after["T"], phase["T"]);

        let clean = environment.configure(Phase::Clean, &phase).unwrap();
        assert_eq!(clean["CFLAGS"], "-O2");
    }

    /// config.environ applies the same whitelist to configdict["pkg"]
    /// (config.py:3251-3268): the package's metadata (IUSE, KEYWORDS) comes
    /// in only until ${T}/environment holds the saved environment, while a
    /// whitelisted key (PKGUSE) always does.
    #[test]
    fn saved_environment_limits_package_metadata_to_the_whitelist() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("temp");
        std::fs::create_dir_all(&temp).unwrap();
        let environment = SessionPhaseEnvironment {
            config: BTreeMap::new(),
            session: BTreeMap::new(),
            packages: Ok(BTreeMap::from([(
                "app-misc/tool-1".to_string(),
                map(&[("IUSE", "doc"), ("KEYWORDS", "amd64"), ("PKGUSE", "doc")]),
            )])),
            sources: BTreeMap::new(),
            repo_revisions: Default::default(),
        };
        let phase = map(&[
            ("T", &temp.to_string_lossy()),
            ("CATEGORY", "app-misc"),
            ("PF", "tool-1"),
        ]);

        let before = environment.configure(Phase::PkgSetup, &phase).unwrap();
        assert_eq!(before["IUSE"], "doc");
        assert_eq!(before["KEYWORDS"], "amd64");

        std::fs::write(temp.join("environment"), "").unwrap();
        let after = environment.configure(Phase::SrcCompile, &phase).unwrap();
        assert!(!after.contains_key("IUSE"));
        assert!(!after.contains_key("KEYWORDS"));
        assert_eq!(after["PKGUSE"], "doc");
    }

    /// EbuildPhase._setup_locale / split_LC_ALL: from EAPI 6 on LC_ALL
    /// becomes the LC_* categories; before EAPI 6 it stays.
    #[test]
    fn lc_all_is_split_for_posixish_locale_eapis() {
        let environment = SessionPhaseEnvironment {
            config: BTreeMap::from([("LC_ALL".to_string(), "C.UTF-8".to_string())]),
            session: BTreeMap::new(),
            packages: Ok(BTreeMap::new()),
            sources: BTreeMap::new(),
            repo_revisions: Default::default(),
        };
        let phase = |eapi: &str| BTreeMap::from([("EAPI".to_string(), eapi.to_string())]);

        let split = environment
            .configure(Phase::SrcCompile, &phase("8"))
            .unwrap();
        assert!(!split.contains_key("LC_ALL"));
        assert_eq!(split["LC_CTYPE"], "C.UTF-8");
        assert_eq!(split["LC_TELEPHONE"], "C.UTF-8");

        let kept = environment
            .configure(Phase::SrcCompile, &phase("5"))
            .unwrap();
        assert_eq!(kept["LC_ALL"], "C.UTF-8");
        assert!(!kept.contains_key("LC_CTYPE"));
    }

    fn install(root: &std::path::Path, cpv: &str) {
        let dir = root.join("var/db/pkg").join(cpv);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SLOT"), "0\n").unwrap();
        std::fs::write(dir.join("EAPI"), "8\n").unwrap();
    }

    /// QueryCommand.__call__ (_ipc/QueryCommand.py): has_version exits 0 or
    /// 1, best_version prints the best match, an invalid atom is 2 and an
    /// unknown root 3.
    #[cfg(unix)]
    #[test]
    fn installed_queries_answer_like_query_command() {
        use crate::executor::PhaseQueries;

        let dir = tempfile::tempdir().unwrap();
        install(dir.path(), "dev-build/cmake-3.31.1");
        install(dir.path(), "dev-build/cmake-4.1.2");
        let queries = super::InstalledQueries::new(&session(dir.path(), &[], &[]));
        let root = dir.path().to_string_lossy().into_owned();

        assert_eq!(
            queries
                .query("has_version", &root, ">=dev-build/cmake-4")
                .code,
            0
        );
        assert_eq!(
            queries
                .query("has_version", &root, ">=dev-build/cmake-5")
                .code,
            1
        );
        let best = queries.query("best_version", &root, "dev-build/cmake");
        assert_eq!(
            (best.stdout.as_str(), best.code),
            ("dev-build/cmake-4.1.2\n", 0)
        );
        let none = queries.query("best_version", &root, "dev-build/ninja");
        assert_eq!((none.stdout.as_str(), none.code), ("\n", 0));
        assert_eq!(queries.query("has_version", &root, "not an atom").code, 2);
        let other = queries.query("has_version", "/elsewhere", "dev-build/cmake");
        assert_eq!(other.code, 3);
        assert_eq!(other.stderr, "has_version: Invalid ROOT: /elsewhere/\n");
    }

    /// doebuild's A (doebuild.py:604-624) is `" ".join(uri_map)` of
    /// _parse_uri_map (porttree.py:1720-1765): each distfile once, in first
    /// position, renames applied, USE conditionals evaluated; none for
    /// depend.
    #[test]
    fn a_lists_each_distfile_once_with_renames() {
        let environment = SessionPhaseEnvironment {
            config: BTreeMap::new(),
            session: BTreeMap::new(),
            packages: Ok(BTreeMap::new()),
            repo_revisions: Default::default(),
            sources: BTreeMap::from([(
                "app-misc/p-1".to_string(),
                super::PackageSources {
                    src_uri: "http://h/a.tgz http://h/b.tgz http://m/a.tgz -> c.tgz \
                              doc? ( http://h/d.tgz )"
                        .to_string(),
                    properties: String::new(),
                    restrict: String::new(),
                    eapi: "8".to_string(),
                },
            )]),
        };
        let context = BTreeMap::from([
            ("CATEGORY".to_string(), "app-misc".to_string()),
            ("PF".to_string(), "p-1".to_string()),
            ("USE".to_string(), String::new()),
        ]);
        let configured = environment
            .configure(crate::executor::Phase::SrcUnpack, &context)
            .unwrap();
        assert_eq!(configured["A"], "a.tgz b.tgz c.tgz");
        let configured = environment
            .configure(crate::executor::Phase::Depend, &context)
            .unwrap();
        assert!(!configured.contains_key("A"));
    }

    /// config._lazy_vars (config.py:1694-1705): PORTAGE_PROPERTIES and
    /// PORTAGE_RESTRICT are PROPERTIES and RESTRICT reduced with the
    /// package's USE, flattened, deduplicated and sorted; an invalid string
    /// gives "".
    #[test]
    fn portage_restrict_and_properties_are_the_reduced_sorted_tokens() {
        let environment = SessionPhaseEnvironment {
            config: BTreeMap::new(),
            session: BTreeMap::new(),
            packages: Ok(BTreeMap::new()),
            repo_revisions: Default::default(),
            sources: BTreeMap::from([(
                "app-misc/p-1".to_string(),
                super::PackageSources {
                    src_uri: String::new(),
                    properties: "live doc? ( interactive live ) !doc? ( test_network )".to_string(),
                    restrict: "test strip test bindist? ( ( mirror ) ".to_string(),
                    eapi: "8".to_string(),
                },
            )]),
        };
        let context = BTreeMap::from([
            ("CATEGORY".to_string(), "app-misc".to_string()),
            ("PF".to_string(), "p-1".to_string()),
            ("USE".to_string(), "doc".to_string()),
        ]);
        let configured = environment
            .configure(crate::executor::Phase::SrcCompile, &context)
            .unwrap();
        assert_eq!(configured["PORTAGE_PROPERTIES"], "interactive live");
        assert_eq!(configured["PORTAGE_RESTRICT"], "");
    }
}
