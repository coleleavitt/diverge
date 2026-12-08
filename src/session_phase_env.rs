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
    environment.insert(
        "ACCEPT_LICENSE".to_string(),
        session.accept_license().join(" "),
    );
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
    environment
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
            return reply(String::new(), format!("{command}: Invalid ROOT: {shown}\n"), 3);
        }
        if command != "has_version" && command != "best_version" {
            return reply(String::new(), format!("Invalid command: {command}\n"), 3);
        }
        // allow_repo=eapi_has_repo_deps(eapi): no released EAPI has repo
        // deps.
        let Ok(atom) = crate::atom::Atom::parse(atom) else {
            return reply(String::new(), format!("{command}: Invalid atom: {atom}\n"), 2);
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
