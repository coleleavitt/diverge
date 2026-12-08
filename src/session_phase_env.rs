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
    pub(crate) iuse: Vec<String>,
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
        crate::session::apply_package_phase_environment(&mut configured, &self.packages)?;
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
                        &sources.iuse,
                        &sources.eapi,
                    )
                });
            configured.insert("A".to_string(), distfiles.unwrap_or_default());
        }
        self.repo_revisions.apply(&mut configured);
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

    use super::{SessionPhaseEnvironment, config_environment};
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

    /// config.environ (config.py:3250-3269): every configuration variable
    /// but environ_filter and env_blacklist, the calling environment above
    /// make.conf (USE_ORDER "env:..."), and doebuild's MAKEOPTS default
    /// (doebuild.py:675-683).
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
                    iuse: vec!["doc".to_string()],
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
}
