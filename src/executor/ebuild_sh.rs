//! A bundled subset of Portage's `ebuild.sh` runtime plus an [`EbuildSpawner`]
//! that runs a *real* ebuild phase against its build environment.
//!
//! This is the "real ebuild build" path: instead of requiring a pre-built image
//! (the `image_for` override) or the host's full Portage install, it ships the
//! phase defaults, archive/patch/configure helpers, QA logging, eclass support,
//! and install functions (`into`/`insinto`/`exeinto`, `dodir`,
//! `dobin`/`dosbin`, `doexe`, `doins`, `dolib*`, `dosym`, `dodoc`, `doman`,
//! `keepdir`, `newbin`/`newins`, `fperms`/`fowners`) as a shell library, sources
//! it together with the ebuild, and invokes the requested phase function with
//! the explicit phase environment. A real `src_install` then populates `$D`,
//! which the merge installs into `ROOT`.
//!
//! Safety: ebuilds are untrusted shell code. Requested isolation is enforced by
//! Bubblewrap; execution without isolation still requires
//! `DIVERGE_ALLOW_UNSANDBOXED_EBUILD=1`. Spawns use structured argv and a
//! cleared explicit environment.
//!
//! Reference: `research/portage/bin/phase-helpers.sh`, `bin/ebuild.sh`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use super::phase::{Phase, PhaseOutcome, PhaseSpawner, eapi_number};
use super::spawn::{ProcessGroupControl, SpawnCommand, SpawnError, StderrMode};
use crate::socks5::Socks5ProxyManager;

const MAX_SAVED_ENVIRONMENT_BYTES: u64 = 64 * 1024 * 1024;
const FAKEROOT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const LOG_HELPER_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_BASH_SYNTAX_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_BASH_SYNTAX_DIAGNOSTIC_BYTES: usize = 64 * 1024;
/// The install QA checks the driver sources from install-qa-check.d, as
/// Portage ships them in bin/install-qa-check.d (verbatim, so die reports the
/// check's own file and lines).
const INSTALL_QA_CHECKS: &[(&str, &str)] =
    &[("05prefix", include_str!("install-qa-check.d/05prefix"))];
/// The control file naming a phase whose post-phase commands are running.
const POST_PHASE_FILE: &str = ".diverge_post_phase";

/// The phase whose post-phase commands (doebuild.py `_post_phase_cmds`, run
/// by EbuildPhase._ebuild_exit through MiscFunctionsProcess) failed in the
/// last phase run under `build_dir`, e.g. "install": EbuildPhase._post_phase_exit
/// (EbuildPhase.py:484-487) then writes `!!! post <phase> failed; exiting.`.
pub fn failed_post_phase(build_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(build_dir.join(POST_PHASE_FILE)).ok()?;
    let phase = text.trim();
    (!phase.is_empty()).then(|| phase.to_string())
}

/// phase-functions.sh:17-37 `portage_readonly_vars`.
const PORTAGE_READONLY_VARS: &[&str] = &[
    "D",
    "EBUILD_PHASE_FUNC",
    "EBUILD_SH_ARGS",
    "EBUILD_PHASE",
    "EMERGE_FROM",
    "EBUILD",
    "EROOT",
    "ED",
    "FILESDIR",
    "MERGE_TYPE",
    "PORTAGE_EBUILD_EXTRA_SOURCE",
    "PORTAGE_EBUILD_EXIT_FD",
    "PORTAGE_EBUILD_EXIT_FILE",
    "PORTAGE_ECLASS_LOCATIONS",
    "PORTAGE_IPC_ALIVE_FD",
    "PORTAGE_EXPLICIT_INHERIT",
    "PORTAGE_OVERRIDE_EPREFIX",
    "PORTAGE_BINPKG_TAR_OPTS",
    "PORTAGE_INTERNAL_CALLER",
    "PORTAGE_ACTUAL_DISTDIR",
    "PORTAGE_BINPKG_TMPFILE",
    "PORTAGE_XATTR_EXCLUDE",
    "PORTAGE_REPOSITORIES",
    "PORTAGE_WORKDIR_MODE",
    "PORTAGE_BINPKG_FILE",
    "PORTAGE_BUILD_GROUP",
    "PORTAGE_DEPCACHEDIR",
    "PM_EBUILD_HOOK_DIR",
    "PORTAGE_BUILD_USER",
    "PORTAGE_CONFIGROOT",
    "PORTAGE_IPC_DAEMON",
    "PORTAGE_PROPERTIES",
    "PORTAGE_PYTHONPATH",
    "PORTAGE_UPDATE_ENV",
    "PORTAGE_REPO_NAME",
    "PORTAGE_ARCHLIST",
    "PORTAGE_BIN_PATH",
    "PORTAGE_BUILDDIR",
    "PORTAGE_COLORMAP",
    "PORTAGE_INST_GID",
    "PORTAGE_INST_UID",
    "PORTAGE_LOG_FILE",
    "PORTAGE_PYM_PATH",
    "PORTAGE_RESTRICT",
    "PORTAGE_USERNAME",
    "PORTAGE_GRPNAME",
    "PORTAGE_VERBOSE",
    "PORTAGE_BASHRC",
    "PORTAGE_PYTHON",
    "PORTAGE_TMPDIR",
    "PORTAGE_DEBUG",
    "PORTAGE_IUSE",
    "PORTAGE_GID",
    "REPLACED_BY_VERSION",
    "REPLACING_VERSIONS",
    "T",
    "WORKDIR",
    "__PORTAGE_TEST_HARDLINK_LOCKS",
    "__PORTAGE_HELPER",
    "portage_mutable_filtered_vars",
    "portage_saved_readonly_vars",
    "portage_readonly_metadata",
    "portage_readonly_vars",
];

/// The variables __filter_readonly_variables takes for bash's own: what a
/// hygienic bash sets (phase-functions.sh:104-109, without PATH and SHELL,
/// :91) and the ones it lists (:116-131).
const BASH_VARS: &[&str] = &[
    "BASH",
    "BASHOPTS",
    "BASHPID",
    "BASH_ALIASES",
    "BASH_ARGC",
    "BASH_ARGV",
    "BASH_ARGV0",
    "BASH_CMDS",
    "BASH_COMMAND",
    "BASH_EXECUTION_STRING",
    "BASH_LINENO",
    "BASH_MONOSECONDS",
    "BASH_SOURCE",
    "BASH_SUBSHELL",
    "BASH_VERSINFO",
    "BASH_VERSION",
    "COMP_WORDBREAKS",
    "DIRSTACK",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "EUID",
    "GROUPS",
    "HISTCMD",
    "HOSTNAME",
    "HOSTTYPE",
    "IFS",
    "LINENO",
    "MACHTYPE",
    "OPTERR",
    "OPTIND",
    "OSTYPE",
    "PIPESTATUS",
    "PPID",
    "PS4",
    "PWD",
    "RANDOM",
    "SECONDS",
    "SHELLOPTS",
    "SHLVL",
    "SRANDOM",
    "TERM",
    "UID",
    "_",
    "BASH_LOADABLES_PATH",
    "BASH_XTRACEFD",
    "BASH_REMATCH",
    "BASH_TRAPSIG",
    "BASH_COMPAT",
    "BASH_ENV",
    "COMP_CWORD",
    "COMP_POINT",
    "COMP_WORDS",
    "CHILD_MAX",
    "COMPREPLY",
    "COMP_LINE",
    "COMP_TYPE",
    "COMP_KEY",
    "COLUMNS",
    "CDPATH",
    "COPROC",
    "EXECIGNORE",
    "ENV",
    "FUNCNAME",
    "FUNCNEST",
    "FIGNORE",
    "FCEDIT",
    "GLOBIGNORE",
    "GLOBSORT",
    "HISTTIMEFORMAT",
    "HISTFILESIZE",
    "HISTCONTROL",
    "HISTIGNORE",
    "HISTFILE",
    "HISTSIZE",
    "HOSTFILE",
    "HOME",
    "INSIDE_EMACS",
    "IGNOREEOF",
    "INPUTRC",
    "LINES",
    "MAILCHECK",
    "MAILPATH",
    "MAPFILE",
    "MAIL",
    "OLDPWD",
    "OPTARG",
    "POSIXLY_CORRECT",
    "PROMPT_COMMAND",
    "PROMPT_DIRTRIM",
    "PS0",
    "PS1",
    "PS2",
    "PS3",
    "READLINE_ARGUMENT",
    "READLINE_POINT",
    "READLINE_LINE",
    "READLINE_MARK",
    "REPLY",
    "TIMEFORMAT",
    "TMPDIR",
    "TMOUT",
    "auto_resume",
    "histchars",
    "BASH_FUNC_.*",
];

/// The variables save-ebuild-env.sh's __save_ebuild_env unsets before it
/// writes the environment (save-ebuild-env.sh:47-176).
const SAVE_EBUILD_ENV_UNSET: &[&str] = &[
    "BLOCK_SIZE",
    "COLORTERM",
    "COLUMNS",
    "DF_BLOCK_SIZE",
    "DU_BLOCK_SIZE",
    "HOME",
    "LS_BLOCK_SIZE",
    "LS_COLORS",
    "POSIXLY_CORRECT",
    "PWD",
    "QUOTING_STYLE",
    "TABSIZE",
    "TERM",
    "TIME_STYLE",
    "TMPDIR",
    "DISPLAY",
    "EDITOR",
    "LESS",
    "LESSOPEN",
    "LOGNAME",
    "PAGER",
    "TERMCAP",
    "USER",
    "ftp_proxy",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSH_.*",
    "XDG_CONFIG_.*",
    "XDG_CURRENT_.*",
    "XDG_DATA_.*",
    "XDG_MENU_.*",
    "XDG_RUNTIME_.*",
    "XDG_SEAT_.*",
    "XDG_SESSION_.*",
    "CVS_RSH",
    "ECHANGELOG_USER",
    "GPG_AGENT_INFO",
    "SHELL_SETS_TITLE",
    "STY",
    "WINDOW",
    "XAUTHORITY",
    "XDG_VTNR",
    "ACCEPT_LICENSE",
    "BUILD_PREFIX",
    "DISTDIR",
    "DOC_SYMLINKS_DIR",
    "EBUILD_FORCE_TEST",
    "FAKEROOTKEY",
    "LD_PRELOAD",
    "NOCOLOR",
    "NO_COLOR",
    "PKGDIR",
    "PKGUSE",
    "PKG_LOGDIR",
    "PKG_TMPDIR",
    "PORTAGE_BASHRC_FILES",
    "PORTAGE_COMPRESS",
    "PORTAGE_COMPRESS_EXCLUDE_SUFFIXES",
    "PORTAGE_DOHTML_UNWARNED_SKIPPED_EXTENSIONS",
    "PORTAGE_DOHTML_UNWARNED_SKIPPED_FILES",
    "PORTAGE_DOHTML_WARN_ON_SKIPPED_FILES",
    "PORTAGE_QUIET",
    "PORTAGE_SANDBOX_DENY",
    "PORTAGE_SANDBOX_PREDICT",
    "PORTAGE_SANDBOX_READ",
    "PORTAGE_SANDBOX_WRITE",
    "PORTAGE_SOCKS5_PROXY",
    "PREROOTPATH",
    "ROOT",
    "ROOTPATH",
    "RPMDIR",
    "USE_EXPAND",
    "COLS",
    "EBUILD_MASTER_PID",
    "ECLASS_DEPTH",
    "ENDCOL",
    "LAST_E_CMD",
    "LAST_E_LEN",
    "MISC_FUNCTIONS_ARGS",
    "MOPREFIX",
    "PORTAGE_BASHRCS_SOURCED",
    "PORTAGE_COLOR_BAD",
    "PORTAGE_COLOR_BRACKET",
    "PORTAGE_COLOR_ERR",
    "PORTAGE_COLOR_GOOD",
    "PORTAGE_COLOR_HILITE",
    "PORTAGE_COLOR_INFO",
    "PORTAGE_COLOR_LOG",
    "PORTAGE_COLOR_NORMAL",
    "PORTAGE_COLOR_QAWARN",
    "PORTAGE_COLOR_WARN",
    "PORTAGE_NONFATAL",
    "QA_INTERCEPTORS",
    "RC_ENDCOL",
    "TEMP",
    "TMP",
    "XARGS",
    "_RC_GET_KV_CACHE",
    "INSTALL_MASK",
    "PKG_INSTALL_MASK",
    "CCACHE_.*",
    "DISTCC_.*",
];

/// How a saved environment is filtered (__filter_readonly_variables'
/// options).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SavedEnvironmentFilter {
    /// After a phase: `__save_ebuild_env | __filter_readonly_variables
    /// --filter-features` (phase-functions.sh:1209-1210).
    AfterPhase,
    /// An installed package's environment.bz2 loaded for pkg_prerm and the
    /// like: __preprocess_ebuild_env's `--filter-features --filter-locale
    /// --filter-path --filter-sandbox` (phase-functions.sh:205), then
    /// __save_ebuild_env.
    Preprocess,
    /// The build-info environment __dyn_install saves: `__save_ebuild_env
    /// --exclude-init-phases | __filter_readonly_variables --filter-path
    /// --filter-sandbox --allow-extra-vars` (phase-functions.sh:766-768).
    /// The driver unsets the --exclude-init-phases variables before its
    /// dump.
    BuildInfo,
}

/// The names (exact, or with a trailing `.*`) a saved environment drops:
/// __filter_readonly_variables' filtered_vars (phase-functions.sh:132-191)
/// for `eapi`, what __save_ebuild_env unsets, and the driver's own
/// `DIVERGE_*`/`__DIVERGE_*` state.
fn saved_environment_filters(
    eapi: Option<u8>,
    filter: SavedEnvironmentFilter,
    binary: bool,
) -> Vec<&'static str> {
    let mut filters: Vec<&str> = Vec::new();
    filters.extend(PORTAGE_READONLY_VARS);
    filters.push("_portage_filter_opts");
    filters.extend(BASH_VARS);
    filters.push("___.*");
    filters.push("SYSROOT");
    // ___eapi_has_BROOT, ___eapi_has_prefix_variables, ___eapi_has_SYSROOT
    // and ___eapi_has_PORTDIR_ECLASSDIR (bin/eapi.sh).
    let eapi = eapi.unwrap_or(0);
    if eapi >= 7 {
        filters.push("BROOT");
    }
    if eapi >= 3 {
        filters.extend(["ED", "EPREFIX", "EROOT"]);
        if eapi >= 7 {
            filters.push("ESYSROOT");
        }
    }
    if eapi < 7 {
        filters.extend(["PORTDIR", "ECLASSDIR"]);
    }
    if filter != SavedEnvironmentFilter::BuildInfo {
        filters.extend(["FEATURES", "PORTAGE_FEATURES"]);
    }
    match filter {
        SavedEnvironmentFilter::AfterPhase => filters.extend([
            "SANDBOX_DEBUG_LOG",
            "SANDBOX_DISABLED",
            "SANDBOX_ACTIVE",
            "SANDBOX_BASHRC",
            "SANDBOX_LIB",
            "SANDBOX_LOG",
            "SANDBOX_ON",
        ]),
        SavedEnvironmentFilter::BuildInfo => {
            filters.push("SANDBOX_.*");
            filters.push("PATH");
        }
        SavedEnvironmentFilter::Preprocess => {
            filters.push("SANDBOX_.*");
            filters.push("PATH");
            filters.extend([
                "LC_MESSAGES",
                "LC_MONETARY",
                "LC_COLLATE",
                "LC_NUMERIC",
                "LC_CTYPE",
                "LC_PAPER",
                "LC_TIME",
                "LC_ALL",
                "LANG",
                "LOCPATH",
            ]);
        }
    }
    // phase-functions.sh:178-191: nothing more with --allow-extra-vars;
    // for EMERGE_FROM=binary only the package-name variables (a package
    // rename may apply to the binary package); otherwise
    // portage_mutable_filtered_vars and portage_saved_readonly_vars
    // (:39-47).
    if filter != SavedEnvironmentFilter::BuildInfo {
        if binary {
            filters.extend(["CATEGORY", "PVR", "PF", "PN", "PR", "PV", "P"]);
        } else {
            filters.extend([
                "AA", "HOSTNAME", "A", "CATEGORY", "PVR", "PF", "PN", "PR", "PV", "P",
            ]);
        }
    }
    filters.extend(SAVE_EBUILD_ENV_UNSET);
    // The driver's own state: its DIVERGE_* variables, the build user and
    // group it runs as, the helpers' group default and ebegin/eend count
    // (a local of __ebuild_phase in Portage, phase-functions.sh:262).
    filters.extend([
        "DIVERGE_.*",
        "__DIVERGE_.*",
        "PORTAGE_BUILD_UID",
        "PORTAGE_BUILD_GID",
        "PORTAGE_BIN_GROUP",
        "__EBEGIN_EEND_COUNT",
    ]);
    filters.sort_unstable();
    filters.dedup();
    filters
}

/// The build-info `environment` of a package from the raw dump the driver
/// wrote at __dyn_install's point (`build-info/.environment.raw`), filtered
/// as [`SavedEnvironmentFilter::BuildInfo`]; the dump is removed.
pub(crate) fn save_build_info_environment(
    eapi: &str,
    raw_environment: &Path,
    environment: &Path,
) -> io::Result<()> {
    let filters =
        saved_environment_filters(eapi_number(eapi), SavedEnvironmentFilter::BuildInfo, false);
    let filtered = (|| -> io::Result<()> {
        let input = BufReader::new(File::open(raw_environment)?);
        let output = File::create(environment)?;
        filter_bash_environment(&filters, input, output)
    })();
    let _ = std::fs::remove_file(raw_environment);
    filtered
}

/// Failure from a bounded `bash -n` source validation.
#[derive(Debug)]
pub enum BashSyntaxError {
    InvalidTimeout,
    Io {
        path: PathBuf,
        source: io::Error,
    },
    InvalidPath {
        path: PathBuf,
        reason: &'static str,
    },
    SourceTooLarge {
        path: PathBuf,
        size: u64,
        maximum: u64,
    },
    TimedOut {
        path: PathBuf,
        timeout: Duration,
    },
    Process {
        path: PathBuf,
        source: SpawnError,
    },
    InvalidSyntax {
        path: PathBuf,
        status: Option<i32>,
        diagnostics: String,
    },
}

impl fmt::Display for BashSyntaxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTimeout => formatter.write_str("bash syntax timeout must be non-zero"),
            Self::Io { path, source } => {
                write!(formatter, "could not inspect {}: {source}", path.display())
            }
            Self::InvalidPath { path, reason } => {
                write!(
                    formatter,
                    "invalid bash source {}: {reason}",
                    path.display()
                )
            }
            Self::SourceTooLarge {
                path,
                size,
                maximum,
            } => write!(
                formatter,
                "bash source {} is {size} bytes; maximum is {maximum}",
                path.display()
            ),
            Self::TimedOut { path, timeout } => write!(
                formatter,
                "bash syntax validation for {} exceeded {timeout:?}",
                path.display()
            ),
            Self::Process { path, source } => write!(
                formatter,
                "could not validate bash syntax for {}: {source}",
                path.display()
            ),
            Self::InvalidSyntax {
                path,
                status,
                diagnostics,
            } => {
                write!(
                    formatter,
                    "invalid bash syntax in {} (status {}): {}",
                    path.display(),
                    status.map_or_else(|| "unknown".to_string(), |status| status.to_string()),
                    diagnostics
                )
            }
        }
    }
}

impl std::error::Error for BashSyntaxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Process { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Validates one root-contained regular source with the fixed argv
/// `bash --noprofile --norc -n -- <path>`.
pub fn validate_bash_syntax(
    bash: impl AsRef<OsStr>,
    root: impl AsRef<Path>,
    source: impl AsRef<Path>,
    timeout: Duration,
) -> Result<(), BashSyntaxError> {
    if timeout.is_zero() {
        return Err(BashSyntaxError::InvalidTimeout);
    }

    let supplied_root = root.as_ref();
    let root = std::fs::canonicalize(supplied_root).map_err(|source| BashSyntaxError::Io {
        path: supplied_root.to_path_buf(),
        source,
    })?;
    if !root.is_dir() {
        return Err(BashSyntaxError::InvalidPath {
            path: root,
            reason: "validation root is not a directory",
        });
    }

    let supplied_source = source.as_ref();
    let candidate = if supplied_source.is_absolute() {
        supplied_source.to_path_buf()
    } else {
        root.join(supplied_source)
    };
    let metadata = std::fs::symlink_metadata(&candidate).map_err(|source| BashSyntaxError::Io {
        path: candidate.clone(),
        source,
    })?;
    if !metadata.file_type().is_file() {
        return Err(BashSyntaxError::InvalidPath {
            path: candidate,
            reason: "source is not a regular file",
        });
    }
    let source = std::fs::canonicalize(&candidate).map_err(|error| BashSyntaxError::Io {
        path: candidate,
        source: error,
    })?;
    if !source.starts_with(&root) {
        return Err(BashSyntaxError::InvalidPath {
            path: source,
            reason: "source escapes the validation root",
        });
    }
    if metadata.len() > MAX_BASH_SYNTAX_SOURCE_BYTES {
        return Err(BashSyntaxError::SourceTooLarge {
            path: source,
            size: metadata.len(),
            maximum: MAX_BASH_SYNTAX_SOURCE_BYTES,
        });
    }

    let output = crate::runtime::block_on(
        SpawnCommand::new(bash)
            .args(["--noprofile", "--norc", "-n", "--"])
            .arg(&source)
            .env_clear()
            .communicate(&[], StderrMode::Merged, timeout),
    )
    .map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            BashSyntaxError::TimedOut {
                path: source.clone(),
                timeout,
            }
        } else {
            BashSyntaxError::Process {
                path: source.clone(),
                source: error,
            }
        }
    })?;
    if output.status.success() {
        return Ok(());
    }

    Err(BashSyntaxError::InvalidSyntax {
        path: source,
        status: output.status.return_code(),
        diagnostics: bounded_bash_diagnostics(&output.stdout),
    })
}

fn bounded_bash_diagnostics(output: &[u8]) -> String {
    let truncated = output.len() > MAX_BASH_SYNTAX_DIAGNOSTIC_BYTES;
    let mut diagnostics =
        String::from_utf8_lossy(&output[..output.len().min(MAX_BASH_SYNTAX_DIAGNOSTIC_BYTES)])
            .trim_end()
            .to_string();
    if diagnostics.is_empty() {
        diagnostics.push_str("bash exited without diagnostics");
    }
    if truncated {
        diagnostics.push_str("\n[diagnostics truncated at 65536 bytes]");
    }
    diagnostics
}

/// Filters serialized `declare -p` output without sourcing it.
///
/// Portage's internal filter patterns are exact variable names or anchored
/// expressions containing `.*`. Other regular-expression syntax is rejected
/// so an unsupported pattern cannot silently leave a protected variable in
/// the environment.
pub fn filter_bash_environment<R, W, P>(patterns: &[P], input: R, mut output: W) -> io::Result<()>
where
    R: BufRead,
    W: Write,
    P: AsRef<str>,
{
    for pattern in patterns {
        validate_filter_pattern(pattern.as_ref())?;
    }

    let mut input = input.take(MAX_SAVED_ENVIRONMENT_BYTES + 1);
    let mut line = Vec::new();
    let mut total = 0_u64;
    let mut multiline_quote: Option<(u8, bool)> = None;
    let mut heredoc_delimiter: Option<Vec<u8>> = None;
    let mut in_function = false;

    loop {
        line.clear();
        let read = input.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_SAVED_ENVIRONMENT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "saved bash environment exceeds 64 MiB",
            ));
        }
        let body = line_body(&line);

        if let Some((quote, filtered)) = multiline_quote {
            if !filtered {
                write_without_control_a(&mut output, &line)?;
            }
            if has_end_quote(quote, body) {
                multiline_quote = None;
            }
            continue;
        }

        if heredoc_delimiter.is_none() && !in_function {
            if let Some((name, quote, quoted_value)) = assignment(&line) {
                let filtered = should_filter(name, patterns);
                if let Some(quote) = quote
                    && !has_end_quote(quote, quoted_value)
                {
                    multiline_quote = Some((quote, filtered));
                }
                if !filtered {
                    let declaration = without_readonly(&line);
                    write_without_control_a(&mut output, declaration.as_ref())?;
                }
                continue;
            }
            if let Some(name) = declaration(&line) {
                if !should_filter(name, patterns) {
                    output.write_all(without_readonly(&line).as_ref())?;
                }
                continue;
            }
        }

        if let Some(delimiter) = heredoc_delimiter.as_deref() {
            if body == delimiter {
                heredoc_delimiter = None;
            }
            output.write_all(&line)?;
            continue;
        }
        if let Some(delimiter) = heredoc_start(body) {
            heredoc_delimiter = Some(delimiter.to_vec());
            output.write_all(&line)?;
            continue;
        }
        if in_function {
            if body == b"}" {
                in_function = false;
            }
            output.write_all(&line)?;
            continue;
        }
        if function_start(body) {
            in_function = true;
        }
        output.write_all(&line)?;
    }

    Ok(())
}

fn validate_filter_pattern(pattern: &str) -> io::Result<()> {
    let bytes = pattern.as_bytes();
    let mut index = 0;
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty bash environment filter pattern",
        ));
    }
    while index < bytes.len() {
        if bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_' {
            index += 1;
        } else if bytes[index..].starts_with(b".*") {
            index += 2;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported bash environment filter pattern: {pattern}"),
            ));
        }
    }
    Ok(())
}

fn should_filter<P: AsRef<str>>(name: &[u8], patterns: &[P]) -> bool {
    !valid_variable_name(name)
        || patterns
            .iter()
            .any(|pattern| matches_filter_pattern(name, pattern.as_ref().as_bytes()))
}

fn valid_variable_name(name: &[u8]) -> bool {
    name.first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn matches_filter_pattern(name: &[u8], pattern: &[u8]) -> bool {
    let parts: Vec<&[u8]> = pattern.split(|byte| *byte == b'*').collect();
    if parts.len() == 1 {
        return name == pattern;
    }

    // Validation guarantees every `*` is the second byte of `.*`. Split on
    // the complete token so the literal dots do not become part of a chunk.
    let chunks: Vec<&[u8]> = pattern
        .split(|byte| *byte == b'*' || *byte == b'.')
        .collect();
    let leading_wildcard = pattern.starts_with(b".*");
    let trailing_wildcard = pattern.ends_with(b".*");
    let chunks: Vec<&[u8]> = chunks
        .into_iter()
        .filter(|chunk| !chunk.is_empty())
        .collect();
    let mut offset = 0;

    for (index, chunk) in chunks.iter().enumerate() {
        if index == 0 && !leading_wildcard {
            if !name.starts_with(chunk) {
                return false;
            }
            offset = chunk.len();
            continue;
        }
        let Some(found) = find_bytes(&name[offset..], chunk) else {
            return false;
        };
        offset += found + chunk.len();
    }

    trailing_wildcard || chunks.last().is_none_or(|chunk| name.ends_with(chunk))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn line_body(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n")
        .and_then(|line| line.strip_suffix(b"\r").or(Some(line)))
        .unwrap_or(line)
}

fn skip_whitespace(line: &[u8], mut index: usize) -> usize {
    while line.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    index
}

fn declaration_name_start(line: &[u8]) -> Option<usize> {
    let body = line_body(line);
    let mut index = b"declare".len();
    if !body.starts_with(b"declare") || !body.get(index).is_some_and(u8::is_ascii_whitespace) {
        return None;
    }
    index = skip_whitespace(body, index);
    if body.get(index) == Some(&b'-') {
        index += 1;
        while body
            .get(index)
            .is_some_and(|byte| !byte.is_ascii_whitespace())
        {
            index += 1;
        }
        if !body.get(index).is_some_and(u8::is_ascii_whitespace) {
            return None;
        }
        index = skip_whitespace(body, index);
    }
    Some(index)
}

fn assignment(line: &[u8]) -> Option<(&[u8], Option<u8>, &[u8])> {
    let body = line_body(line);
    let start = if body.starts_with(b"declare") {
        declaration_name_start(line)?
    } else if body.starts_with(b"export")
        && body
            .get(b"export".len())
            .is_some_and(u8::is_ascii_whitespace)
    {
        skip_whitespace(body, b"export".len())
    } else {
        0
    };
    let equals = body[start..]
        .iter()
        .position(|byte| *byte == b'=' || byte.is_ascii_whitespace())?
        + start;
    if body[equals] != b'=' || equals == start {
        return None;
    }
    let quote = body
        .get(equals + 1)
        .copied()
        .filter(|byte| matches!(byte, b'\'' | b'"'));
    let quoted_value = if quote.is_some() {
        &body[(equals + 2).min(body.len())..]
    } else {
        &body[(equals + 1).min(body.len())..]
    };
    Some((&body[start..equals], quote, quoted_value))
}

fn declaration(line: &[u8]) -> Option<&[u8]> {
    let body = line_body(line);
    let start = declaration_name_start(line)?;
    let end = body[..]
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())?
        + 1;
    if start >= end || body[start..end].iter().any(u8::is_ascii_whitespace) {
        return None;
    }
    Some(&body[start..end])
}

fn has_end_quote(quote: u8, line: &[u8]) -> bool {
    let Some(index) = line.iter().rposition(|byte| !byte.is_ascii_whitespace()) else {
        return false;
    };
    line[index] == quote && !(quote == b'"' && index > 0 && line[index - 1] == b'\\')
}

fn without_readonly(line: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let body = line_body(line);
    let mut index = b"declare".len();
    if !body.starts_with(b"declare") || !body.get(index).is_some_and(u8::is_ascii_whitespace) {
        return std::borrow::Cow::Borrowed(line);
    }
    index = skip_whitespace(body, index);
    if body.get(index) != Some(&b'-') {
        return std::borrow::Cow::Borrowed(line);
    }
    let option_start = index + 1;
    let mut option_end = option_start;
    while body
        .get(option_end)
        .is_some_and(|byte| !byte.is_ascii_whitespace())
    {
        option_end += 1;
    }
    if !body[option_start..option_end].contains(&b'r') {
        return std::borrow::Cow::Borrowed(line);
    }
    let rest = skip_whitespace(body, option_end);
    let options: Vec<u8> = body[option_start..option_end]
        .iter()
        .copied()
        .filter(|byte| *byte != b'r')
        .collect();
    let mut filtered = b"declare".to_vec();
    if !options.is_empty() {
        filtered.extend_from_slice(b" -");
        filtered.extend_from_slice(&options);
    }
    filtered.push(b' ');
    filtered.extend_from_slice(&body[rest..]);
    if line.ends_with(b"\n") {
        filtered.push(b'\n');
    }
    std::borrow::Cow::Owned(filtered)
}

fn heredoc_start(line: &[u8]) -> Option<&[u8]> {
    let marker = line
        .windows(2)
        .enumerate()
        .rfind(|(index, window)| {
            *window == b"<<" && *index > 0 && line[*index - 1].is_ascii_whitespace()
        })?
        .0;
    let mut delimiter = &line[marker + 2..];
    if let Some(stripped) = delimiter.strip_prefix(b"-") {
        delimiter = stripped;
    }
    (!delimiter.is_empty()
        && delimiter
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_'))
    .then_some(delimiter)
}

fn function_start(line: &[u8]) -> bool {
    let mut index = 0;
    while line
        .get(index)
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        index += 1;
    }
    index > 0
        && {
            index = skip_whitespace(line, index);
            line.get(index..index + 2) == Some(b"()")
        }
        && line[index + 2..].iter().all(u8::is_ascii_whitespace)
}

fn write_without_control_a(output: &mut impl Write, line: &[u8]) -> io::Result<()> {
    for part in line.split(|byte| *byte == 1) {
        output.write_all(part)?;
    }
    Ok(())
}

/// The bundled shell runtime sourced before each ebuild phase.
pub const EBUILD_HELPERS: &str = r#"# diverge bundled ebuild install helpers (subset of Portage phase-helpers.sh)
__E_DESTTREE="/usr"
__E_INSDESTTREE=""
__E_EXEDESTTREE=""
__E_DOCDESTTREE=""
# phase-helpers.sh:6-14: EAPIs 0-6 (___eapi_has_DESTTREE_INSDESTTREE) keep
# the destination trees in the exported DESTTREE and INSDESTTREE.
if [[ ${EAPI:-0} == [0-6] ]]; then
	export DESTTREE=/usr
	export INSDESTTREE=""
fi
: "${INSOPTIONS:=-m0644}"
: "${EXEOPTIONS:=-m0755}"
: "${LIBOPTIONS:=-m0644}"
: "${DIROPTIONS:=}"
: "${PORTAGE_BIN_GROUP:=0}"
export PORTAGE_DOCOMPRESS_SIZE_LIMIT="${PORTAGE_DOCOMPRESS_SIZE_LIMIT:-128}"
declare -a PORTAGE_DOCOMPRESS=( /usr/share/doc /usr/share/info /usr/share/man )
declare -a PORTAGE_DOCOMPRESS_SKIP=( "/usr/share/doc/${PF}/html" )
declare -a PORTAGE_DOSTRIP=( / )
declare -a PORTAGE_DOSTRIP_SKIP=()

__diverge_env_has_word() {
	local needle=$1 value=${2:-} word
	local -a words=()
	read -r -a words <<< "${value}"
	for word in "${words[@]}"; do [[ ${word} == "${needle}" ]] && return 0; done
	return 1
}
__diverge_record_exit() {
	[[ -z ${PORTAGE_EBUILD_EXIT_FILE:-} ]] || : > "${PORTAGE_EBUILD_EXIT_FILE}"
}
__diverge_death_hooks() {
	local hook marker=${DIVERGE_DEATH_HOOK_FILE:-${PORTAGE_BUILDDIR}/.die_hooks}
	local -a hooks=()
	[[ -f ${marker} && ! -L ${marker} && -s ${marker} ]] || return 0
	: > "${marker}" || return 0
	read -r -a hooks <<< "${EBUILD_DEATH_HOOKS:-}"
	for hook in "${hooks[@]}"; do
		declare -F "${hook}" >/dev/null && "${hook}" >&2
	done
	return 0
}
# isolated-functions.sh's __dump_trace: the frames after __qa_call (the
# ebuild's own calls), each as "<file>, line <n>:  Called <function> <args>".
# The call stack die reports: bash's FUNCNAME, BASH_SOURCE, BASH_LINENO,
# BASH_ARGC and BASH_ARGV as die sees them (index 0 is die), into die's local
# __df, __ds, __dl, __dc and __dv. Inside an install QA check the frames above
# the check's `source` are misc-functions.sh's, as Portage runs the checks:
# its main loop runs `${x}` for each of its arguments (MISC_FUNCTIONS_ARGS,
# the _post_phase_cmds "install_qa_check install_symlink_html_docs
# install_hooks", misc-functions.sh:16, :756-758), and install_qa_check
# sources the check at :129. extdebug (isolated-functions.sh:34) keeps the
# script's arguments as the main frame's BASH_ARGV, last one first.
__diverge_die_frames() {
	local n s=-1 count=0
	__df=( "${FUNCNAME[@]:1}" )
	__ds=( "${BASH_SOURCE[@]:1}" )
	__dl=( "${BASH_LINENO[@]:1}" )
	__dc=( "${BASH_ARGC[@]:1}" )
	__dv=( "${BASH_ARGV[@]}" )
	[[ ${__DIVERGE_POST_PHASE:-} == install && -n ${__DIVERGE_QA_CHECK_DIR:-} ]] || return 0
	for (( n = 0; n < ${#__df[@]}; n++ )); do
		if [[ ${__df[n]} == source && ${__ds[n]} == "${__DIVERGE_QA_CHECK_DIR}"/* ]]; then
			s=${n}
			break
		fi
	done
	(( s >= 0 )) || return 0
	for (( n = 0; n <= s; n++ )); do
		(( count += ${__dc[n]:-0} ))
	done
	__df=( "${__df[@]:0:s+1}" install_qa_check main )
	__ds=( "${__ds[@]:0:s+1}" misc-functions.sh misc-functions.sh )
	__dl=( "${__dl[@]:0:s}" 129 757 0 )
	__dc=( "${__dc[@]:0:s+1}" 0 3 )
	__dv=( "${__dv[@]:0:count}" install_hooks install_symlink_html_docs install_qa_check )
}
# It reads the frames die collected (__diverge_die_frames) with its own frame
# and three arguments on top, as bash's arrays show them inside __dump_trace.
__dump_trace() {
	local strip=${1:-1} filespacing=$2 linespacing=$3
	local sourcefile funcname lineno n p j args newarg
	local -a FUNCNAME_=( "${FUNCNAME[0]}" "${__df[@]}" )
	local -a BASH_SOURCE_=( "${BASH_SOURCE[0]}" "${__ds[@]}" )
	local -a BASH_LINENO_=( "${BASH_LINENO[0]}" "${__dl[@]}" )
	local -a BASH_ARGC_=() BASH_ARGV_=()
	if (( ${#__dc[@]} )); then
		BASH_ARGC_=( 3 "${__dc[@]}" )
		BASH_ARGV_=( "$3" "$2" "$1" "${__dv[@]}" )
	fi

	(( n = ${#FUNCNAME_[@]} - 1 ))
	(( p = ${#BASH_ARGV_[@]} ))
	while (( n > 0 )) ; do
		[[ "${FUNCNAME_[${n}]}" == "__qa_call" ]] && break
		(( p -= ${BASH_ARGC_[${n}]:-0} ))
		(( n-- ))
	done
	if (( n == 0 )) ; then
		(( n = ${#FUNCNAME_[@]} - 1 ))
		(( p = ${#BASH_ARGV_[@]} ))
	fi

	eerror "Call stack:"
	while (( n > strip )) ; do
		funcname=${FUNCNAME_[${n} - 1]}
		sourcefile=${BASH_SOURCE_[${n}]##*/}
		lineno=${BASH_LINENO_[${n} - 1]}
		# Display function arguments
		args=
		if [[ ${#BASH_ARGV_[@]} -gt 0 ]]; then
			for (( j = 1 ; j <= ${BASH_ARGC_[${n} - 1]:-0} ; ++j )); do
				newarg=${BASH_ARGV_[$(( p - j - 1 ))]}
				args="${args:+${args} }'${newarg}'"
			done
			(( p -= ${BASH_ARGC_[${n} - 1]:-0} ))
		fi
		eerror "  $(printf "%${filespacing}s" "${sourcefile}"), line $(printf "%${linespacing}s" "${lineno}"):  Called ${funcname}${args:+ ${args}}"
		(( n-- ))
	done
}
# isolated-functions.sh's die: the ERROR banner, the call stack and the
# snippet of the calling line when the main script is ebuild.sh, the support
# request, the die hooks, then where the build log, the environment and the
# working directory are.
die() {
	local retval=$?
	if (( ${EAPI:-0} >= 6 )) && [[ ${1:-} == -n ]]; then
		shift
		if [[ ${PORTAGE_NONFATAL:-0} == 1 ]]; then
			(( $# == 0 )) || printf '%s\n' "$*" >&2
			return "$(( retval ? retval : 1 ))"
		fi
	fi
	set +x
	local IFS=$' \t\n'
	set +e
	local n filespacing=0 linespacing=0 sourcefile lineno main_index
	local -a __df __ds __dl __dc __dv
	__diverge_die_frames
	(( n = ${#__df[@]} - 1 ))
	while (( n > 0 )) ; do
		[[ "${__df[${n}]}" == "__qa_call" ]] && break
		(( n-- ))
	done
	(( n == 0 )) && (( n = ${#__df[@]} - 1 ))
	while (( n > 0 )); do
		sourcefile=${__ds[${n}]} sourcefile=${sourcefile##*/}
		lineno=${__dl[${n}]}
		((filespacing < ${#sourcefile})) && filespacing=${#sourcefile}
		((linespacing < ${#lineno}))     && linespacing=${#lineno}
		(( n-- ))
	done
	local phase_str=
	[[ -n ${EBUILD_PHASE:-} ]] && phase_str=" (${EBUILD_PHASE} phase)"
	eerror "ERROR: ${CATEGORY:-}/${PF:-}::${PORTAGE_REPO_NAME:-} failed${phase_str}:"
	eerror "  ${*:-(no error message)}"
	eerror
	(( main_index = ${#__ds[@]} - 1 ))
	if [[ ${__ds[main_index]##*/} == @(ebuild|misc-functions).sh ]]; then
		__dump_trace 2 "${filespacing}" "${linespacing}"
		eerror "  $(printf "%${filespacing}s" "${__ds[1]##*/}"), line $(printf "%${linespacing}s" "${__dl[0]}"):  Called die"
		eerror "The specific snippet of code:"
		# The line that called die, with the lines continued into it.
		sed -n \
			-e "${__dl[0]}{H;g;p;q}" \
			-e '/\\$/H' \
			-e '/[^\]$/{s:^.*$::;h}' \
			"${__ds[1]}" \
			| sed -e '1d' -e 's:^:RETAIN-LEADING-SPACE:' \
			| while read -r n ; do eerror "  ${n#RETAIN-LEADING-SPACE}" ; done
		eerror
	fi
	eerror "If you need support, post the output of \`${__DIVERGE_PROGRAM} --info '=${CATEGORY:-}/${PF:-}::${PORTAGE_REPO_NAME:-}'\`,"
	eerror "the complete build log and the output of \`${__DIVERGE_PROGRAM} -pqv '=${CATEGORY:-}/${PF:-}::${PORTAGE_REPO_NAME:-}'\`."
	__diverge_death_hooks
	if [[ -n ${PORTAGE_LOG_FILE:-} ]] ; then
		eerror "The complete build log is located at '${PORTAGE_LOG_FILE}'."
		if [[ ${PORTAGE_LOG_FILE} != ${T:-}/* ]] && \
			! __diverge_env_has_word fail-clean "${FEATURES:-}" ; then
			# Display path to symlink in ${T}, as requested in bug #412865.
			local log_ext=log
			[[ ${PORTAGE_LOG_FILE} != *.log ]] && log_ext+=.${PORTAGE_LOG_FILE##*.}
			eerror "For convenience, a symlink to the build log is located at '${T:-}/build.${log_ext}'."
		fi
	fi
	if [[ -f ${T:-}/environment ]]; then
		eerror "The ebuild environment file is located at '${T}/environment'."
	elif [[ -n ${T:-} && -d ${T} ]]; then
		{
			set
			export
		} > "${T}/die.env"
		eerror "The ebuild environment file is located at '${T}/die.env'."
	fi
	eerror "Working directory: '$(pwd)'"
	[[ -n ${S:-} ]] && eerror "S: '${S}'"
	__diverge_record_exit
	if [[ -n ${EBUILD_MASTER_PID:-} && ${BASHPID} != "${EBUILD_MASTER_PID}" ]]; then
		kill -s SIGTERM "${EBUILD_MASTER_PID}" 2>/dev/null
	fi
	exit "$(( retval ? retval : 1 ))"
}
nonfatal() {
	(( ${EAPI:-0} >= 4 )) || die "nonfatal() not supported in EAPI ${EAPI:-0}"
	(( $# > 0 )) || die "nonfatal(): missing argument"
	PORTAGE_NONFATAL=1 "$@"
}

if (( ${EAPI:-0} >= 7 )); then
	__ver_parse_range() {
		local range=${1} max=${2}
		[[ ${range} == [0-9]* ]] || die "${FUNCNAME}: range must start with a number"
		start=${range%-*}
		[[ ${range} == *-* ]] && end=${range#*-} || end=${start}
		if [[ ${end} ]]; then
			[[ ${start} -le ${end} ]] || die "${FUNCNAME}: end of range must be >= start"
			[[ ${end} -le ${max} ]] || end=${max}
		else
			end=${max}
		fi
	}

	__ver_split() {
		local v=${1} s c LC_ALL=C
		comp=()
		while [[ ${v} ]]; do
			s=${v%%[a-zA-Z0-9]*}
			v=${v:${#s}}
			[[ ${v} == [0-9]* ]] && c=${v%%[^0-9]*} || c=${v%%[^a-zA-Z]*}
			v=${v:${#c}}
			comp+=( "${s}" "${c}" )
		done
	}

	ver_cut() {
		local range=${1} v=${2:-${PV}} start end
		local -a comp
		__ver_split "${v}"
		local max=$((${#comp[@]}/2))
		__ver_parse_range "${range}" "${max}"
		local IFS=
		if [[ ${start} -gt 0 ]]; then start=$(( start*2 - 1 )); fi
		echo "${comp[*]:start:end*2-start}"
	}

	ver_rs() {
		local v start end i
		(( ${#} & 1 )) && v=${@: -1} || v=${PV}
		local -a comp
		__ver_split "${v}"
		local max=$((${#comp[@]}/2 - 1))
		while [[ ${#} -ge 2 ]]; do
			__ver_parse_range "${1}" "${max}"
			for (( i = start*2; i <= end*2; i+=2 )); do
				[[ ${i} -eq 0 && -z ${comp[i]} ]] && continue
				comp[i]=${2}
			done
			shift 2
		done
		local IFS=
		echo "${comp[*]}"
	}

	__ver_compare_int() {
		local a=$1 b=$2 d=$(( ${#1}-${#2} ))
		if [[ ${d} -gt 0 ]]; then
			printf -v b "%0${d}d%s" 0 "${b}"
		elif [[ ${d} -lt 0 ]]; then
			printf -v a "%0$(( -d ))d%s" 0 "${a}"
		fi
		[[ ${a} > ${b} ]] && return 3
		[[ ${a} == "${b}" ]]
	}

	__ver_compare() {
		local va=${1} vb=${2} a an al as ar b bn bl bs br re LC_ALL=C
		re="^([0-9]+(\.[0-9]+)*)([a-z]?)((_(alpha|beta|pre|rc|p)[0-9]*)*)(-r[0-9]+)?$"
		[[ ${va} =~ ${re} ]] || die "${FUNCNAME}: invalid version: ${va}"
		an=${BASH_REMATCH[1]}; al=${BASH_REMATCH[3]}; as=${BASH_REMATCH[4]}; ar=${BASH_REMATCH[7]}
		[[ ${vb} =~ ${re} ]] || die "${FUNCNAME}: invalid version: ${vb}"
		bn=${BASH_REMATCH[1]}; bl=${BASH_REMATCH[3]}; bs=${BASH_REMATCH[4]}; br=${BASH_REMATCH[7]}

		__ver_compare_int "${an%%.*}" "${bn%%.*}" || return
		while [[ ${an} == *.* && ${bn} == *.* ]]; do
			an=${an#*.}; bn=${bn#*.}; a=${an%%.*}; b=${bn%%.*}
			if [[ ${a} == 0* || ${b} == 0* ]]; then
				[[ ${a} =~ 0+$ ]] && a=${a%"${BASH_REMATCH[0]}"}
				[[ ${b} =~ 0+$ ]] && b=${b%"${BASH_REMATCH[0]}"}
				[[ ${a} > ${b} ]] && return 3
				[[ ${a} < ${b} ]] && return 1
			else
				__ver_compare_int "${a}" "${b}" || return
			fi
		done
		[[ ${an} == *.* ]] && return 3
		[[ ${bn} == *.* ]] && return 1

		[[ ${al} > ${bl} ]] && return 3
		[[ ${al} < ${bl} ]] && return 1

		as=${as#_}${as:+_}; bs=${bs#_}${bs:+_}
		while [[ -n ${as} && -n ${bs} ]]; do
			a=${as%%_*}; b=${bs%%_*}
			if [[ ${a%%[0-9]*} == "${b%%[0-9]*}" ]]; then
				__ver_compare_int "${a##*[a-z]}" "${b##*[a-z]}" || return
			else
				[[ ${a%%[0-9]*} == p ]] && return 3
				[[ ${b%%[0-9]*} == p ]] && return 1
				[[ ${a} > ${b} ]] && return 3 || return 1
			fi
			as=${as#*_}; bs=${bs#*_}
		done
		if [[ -n ${as} ]]; then
			[[ ${as} == p[_0-9]* ]] && return 3 || return 1
		elif [[ -n ${bs} ]]; then
			[[ ${bs} == p[_0-9]* ]] && return 1 || return 3
		fi

		__ver_compare_int "${ar#-r}" "${br#-r}" || return
		return 2
	}

	ver_test() {
		local va op vb
		if [[ $# -eq 3 ]]; then va=${1}; shift; else va=${PVR}; fi
		[[ $# -eq 2 ]] || die "${FUNCNAME}: bad number of arguments"
		op=${1}; vb=${2}
		case ${op} in -eq|-ne|-lt|-le|-gt|-ge) ;; *) die "${FUNCNAME}: invalid operator: ${op}" ;; esac
		__ver_compare "${va}" "${vb}"
		test $? "${op}" 2
	}
fi

declare -i ECLASS_DEPTH=0
EXPORT_FUNCTIONS() {
	[[ -n ${ECLASS:-} ]] || die "EXPORT_FUNCTIONS without a defined ECLASS"
	__DIVERGE_EXPORTS+=" $*"
}
inherit() {
	local -x ECLASS
	local eclass location repo function var e_var b_var
	local B_IUSE B_REQUIRED_USE B_DEPEND B_RDEPEND B_PDEPEND B_BDEPEND B_IDEPEND
	local B_PROPERTIES B_RESTRICT
	local __DIVERGE_EXPORTS=
	ECLASS_DEPTH=$((ECLASS_DEPTH + 1))
	while (( $# )); do
		eclass="$1"
		[[ ${eclass} =~ ^[A-Za-z0-9+_.-]+$ ]] || die "invalid eclass name: ${eclass}"
		ECLASS="${eclass}"
		location=
		for repo in "${PORTAGE_ECLASS_LOCATIONS[@]}"; do
			if [[ -f ${repo}/eclass/${eclass}.eclass ]]; then
				location="${repo}/eclass/${eclass}.eclass"
				break
			fi
		done
		[[ -n ${location} ]] || die "${eclass}.eclass could not be found by inherit()"
		# ebuild.sh:284-315: outside the install QA checks, the metadata
		# variables the ebuild (or an outer eclass) set so far are backed up
		# and unset, so the eclass's own assignments can be collected into
		# E_* (:319-331) and the backed-up values restored (:333-369).
		if [[ -z ${_IN_INSTALL_QA_CHECK} ]]; then
			set -f
			unset B_IUSE B_REQUIRED_USE B_DEPEND B_RDEPEND B_PDEPEND
			unset B_BDEPEND B_IDEPEND B_PROPERTIES B_RESTRICT
			for var in IUSE REQUIRED_USE DEPEND RDEPEND PDEPEND BDEPEND IDEPEND; do
				[[ -v ${var} ]] && printf -v "B_${var}" '%s' "${!var}"
			done
			unset IUSE REQUIRED_USE DEPEND RDEPEND PDEPEND BDEPEND IDEPEND
			# ___eapi_has_accumulated_PROPERTIES/RESTRICT (eapi.sh:21-22).
			if [[ ${EAPI-0} != [0-7] ]]; then
				[[ -v PROPERTIES ]] && B_PROPERTIES=${PROPERTIES}
				[[ -v RESTRICT ]] && B_RESTRICT=${RESTRICT}
				unset PROPERTIES RESTRICT
			fi
			set +f
		fi
		__DIVERGE_EXPORTS=
		__qa_source "${location}" || die "died sourcing ${location} in inherit()"
		if [[ -z ${_IN_INSTALL_QA_CHECK} ]]; then
			set -f
			for var in IUSE REQUIRED_USE DEPEND RDEPEND PDEPEND BDEPEND IDEPEND; do
				e_var=E_${var}
				b_var=B_${var}
				[[ -v ${var} ]] && printf -v "${e_var}" '%s' "${!e_var}${!e_var:+ }${!var}"
				if [[ -v ${b_var} ]]; then
					printf -v "${var}" '%s' "${!b_var}"
				else
					unset "${var}"
				fi
			done
			if [[ ${EAPI-0} != [0-7] ]]; then
				for var in PROPERTIES RESTRICT; do
					e_var=E_${var}
					b_var=B_${var}
					[[ -v ${var} ]] && printf -v "${e_var}" '%s' "${!e_var}${!e_var:+ }${!var}"
					if [[ -v ${b_var} ]]; then
						printf -v "${var}" '%s' "${!b_var}"
					else
						unset "${var}"
					fi
				done
			fi
			set +f
			for function in ${__DIVERGE_EXPORTS}; do
				declare -F "${ECLASS}_${function}" >/dev/null || \
					die "EXPORT_FUNCTIONS: ${ECLASS}_${function} is not defined"
				eval "${function}() { ${ECLASS}_${function} \"\$@\"; }"
			done
			# ebuild.sh:384-389: INHERITED and, for a direct inherit,
			# PORTAGE_EXPLICIT_INHERIT are exported with a space before each
			# eclass.
			if ! contains_word "${eclass}" "${INHERITED}"; then
				export INHERITED+=" ${eclass}"
			fi
			if [[ ${ECLASS_DEPTH} -eq 1 ]]; then
				export PORTAGE_EXPLICIT_INHERIT+=" ${eclass}"
			fi
		fi
		shift
	done
	ECLASS_DEPTH=$((ECLASS_DEPTH - 1))
}

# phase-helpers.sh:39-85: in EAPIs 0-6 into and insinto set DESTTREE and
# INSDESTTREE too.
into() {
	if [ "$1" = "/" ]; then __E_DESTTREE=""; else __E_DESTTREE="$1"; fi
	if [[ ${EAPI:-0} == [0-6] ]]; then export DESTTREE=${__E_DESTTREE}; fi
}
insinto() {
	if [ "$1" = "/" ]; then __E_INSDESTTREE=""; else __E_INSDESTTREE="$1"; fi
	if [[ ${EAPI:-0} == [0-6] ]]; then export INSDESTTREE=${__E_INSDESTTREE}; fi
}
# ebuild-helpers/dobin, dosbin, dolib, domo (:16-22) and doins (:21-27): in
# EAPIs 0-6 the tree is DESTTREE or INSDESTTREE ("backwards
# compatibility"), later ones die when the ebuild set either. The helpers
# are programs, so they see the variable only when it is exported. The
# callers hold their own local copy of the __E_ variable.
__diverge_compat_tree() {
	local var=$1 value=
	[[ ${!var@a} == *x* ]] && value=${!var}
	if [[ ${EAPI:-0} == [0-6] ]]; then
		printf -v "__E_${var}" '%s' "${value}"
	elif [[ -n ${value} ]]; then
		die "${FUNCNAME[1]}: \${${var}} has been banned for EAPI '${EAPI}'; use 'into' instead"
	fi
}
exeinto() { if [ "$1" = "/" ]; then __E_EXEDESTTREE=""; else __E_EXEDESTTREE="$1"; fi; }
docinto() { if [ "$1" = "/" ]; then __E_DOCDESTTREE=""; else __E_DOCDESTTREE="/${1#/}"; fi; }

dodir() { mkdir -p $DIROPTIONS "${__DIVERGE_ED}/${1#/}" || die "dodir $1"; while [ $# -gt 1 ]; do shift; mkdir -p $DIROPTIONS "${__DIVERGE_ED}/${1#/}" || die "dodir $1"; done; }
# Portage bin/ebuild-helpers/keepdir: the marker is .keep_<category>_<PN>-<SLOT>.
keepdir() { local d; for d in "$@"; do dodir "$d"; : >> "${__DIVERGE_ED}/${d#/}/.keep_${CATEGORY}_${PN}-${SLOT%/*}" || die "keepdir $d"; done; }

dobin() { local f __E_DESTTREE=${__E_DESTTREE}; __diverge_compat_tree DESTTREE; dodir "${__E_DESTTREE}/bin"; for f in "$@"; do install -m0755 "$f" "${__DIVERGE_ED}/${__E_DESTTREE#/}/bin/" || die "dobin $f"; done; }
dosbin() { local f __E_DESTTREE=${__E_DESTTREE}; __diverge_compat_tree DESTTREE; dodir "${__E_DESTTREE}/sbin"; for f in "$@"; do install -m0755 "$f" "${__DIVERGE_ED}/${__E_DESTTREE#/}/sbin/" || die "dosbin $f"; done; }
doexe() { local f; dodir "${__E_EXEDESTTREE}"; for f in "$@"; do install $EXEOPTIONS "$f" "${__DIVERGE_ED}/${__E_EXEDESTTREE#/}/" || die "doexe $f"; done; }
doins() {
	local recur= f __E_INSDESTTREE=${__E_INSDESTTREE}
	__diverge_compat_tree INSDESTTREE
	if [ "$1" = "-r" ]; then recur=1; shift; fi
	dodir "${__E_INSDESTTREE}"
	for f in "$@"; do
		if [ -d "$f" ] && [ -n "$recur" ]; then
			cp -R "$f" "${__DIVERGE_ED}/${__E_INSDESTTREE#/}/" || die "doins -r $f"
		else
			install $INSOPTIONS "$f" "${__DIVERGE_ED}/${__E_INSDESTTREE#/}/" || die "doins $f"
		fi
	done
}
dolib() { local f __E_DESTTREE=${__E_DESTTREE}; __diverge_compat_tree DESTTREE; dodir "${__E_DESTTREE}/lib"; for f in "$@"; do install $LIBOPTIONS "$f" "${__DIVERGE_ED}/${__E_DESTTREE#/}/lib/" || die "dolib $f"; done; }
dolib_so() { dolib "$@"; }
dolib_a() { dolib "$@"; }
# Portage bin/ebuild-helpers/dosym; -r (EAPI 8) makes the target relative.
dosym() {
	local relative=
	if [[ ${1:-} == -r ]]; then
		(( ${EAPI:-0} >= 8 )) || die "dosym: -r is not supported in EAPI ${EAPI:-0}"
		relative=1
		shift
	fi
	(( $# == 2 )) || die "dosym: two arguments needed"
	local tgt=$1 lnk=$2
	[[ ${lnk} == */ ]] && die "dosym: dosym target omits basename: '${lnk}'"
	if [[ -n ${relative} ]]; then
		[[ ${tgt} == /* ]] || die "dosym: -r specified but no absolute target path: '${tgt}'"
		local comp linkdir=$(dirname "/${lnk#/}")
		tgt=$(realpath -m -s --relative-to="${linkdir}" "${tgt}") || die "dosym -r ${1}"
	fi
	dodir "$(dirname "/${lnk#/}")"
	ln -snf -- "${tgt}" "${__DIVERGE_ED}/${lnk#/}" || die "dosym ${tgt} ${lnk}"
}
dodoc() {
	local recursive= file destination=${__DIVERGE_ED}/usr/share/doc/${PF:-pkg}${__E_DOCDESTTREE}
	[[ ${1:-} != -r ]] || { recursive=1; shift; }
	mkdir -p "${destination}" || die "dodoc: could not create destination"
	for file in "$@"; do
		if [[ -d ${file} && -n ${recursive} ]]; then
			cp -R -- "${file}" "${destination}/" || die "dodoc -r ${file}"
		elif [[ -f ${file} ]]; then
			install -m0644 -- "${file}" "${destination}/" || die "dodoc ${file}"
		else
			die "dodoc: ${file} does not exist or requires -r"
		fi
	done
}
# Portage bin/ebuild-helpers/doman: the section comes from the suffix
# (foo.1 -> man1), a language from foo.<ll>.1 (EAPI 2 and later) or -i18n=.
doman() {
	(( $# >= 1 )) || die "doman: at least one argument needed"
	local x i18n= suffix realname name mandir ret=0
	for x in "$@"; do
		if [[ ${x:0:6} == -i18n= ]]; then i18n=${x:6}/; continue; fi
		[[ ${x:0:6} == .keep_ ]] && continue
		suffix=${x##*.}
		if [[ ${suffix} == @(Z|gz|bz2) ]]; then
			realname=${x%.*}
			suffix=${realname##*.}
		fi
		if { [[ ${EAPI:-0} == [23] ]] || [[ -z ${i18n} ]]; } && [[ ${EAPI:-0} != [01] ]] \
			&& [[ ${x} =~ (.*)\.([a-z][a-z](_[A-Z][A-Z])?)\.(.*) ]]; then
			name=${BASH_REMATCH[1]##*/}.${BASH_REMATCH[4]}
			mandir=${BASH_REMATCH[2]}/man${suffix:0:1}
		else
			name=${x##*/}
			mandir=${i18n#/}man${suffix:0:1}
		fi
		if [[ ${mandir} == *man[0-9n] ]]; then
			if [[ -s ${x} ]]; then
				install -d "${__DIVERGE_ED}/usr/share/man/${mandir}" && \
					install -m0644 "${x}" "${__DIVERGE_ED}/usr/share/man/${mandir}/${name}" || ret=1
			elif [[ ! -e ${x} ]]; then
				echo "!!! doman: ${x} does not exist" 1>&2
				ret=1
			fi
		else
			echo "doman: '${x}' is probably not a man page; skipping" 1>&2
			ret=1
		fi
	done
	(( ret == 0 )) || die "doman failed"
}
# The new* helpers (Portage bin/ebuild-helpers/newins): copy the source, or
# read stdin when it is "-" (EAPI 5 and later), into a fresh directory under
# T with the new name, then install it with the matching do* helper.
__diverge_new() {
	local helper=$1 src=$2 name=$3 tmpdir ret
	shift 3
	if [[ -z ${T:-} || -z ${name} ]]; then
		die "${helper}: Need two arguments, old file and new file"
	fi
	tmpdir=$(mktemp -d -- "${T}/${helper}.XXXXXX") || die "${helper} failed"
	if [[ ${src} == - ]] && (( ${EAPI:-0} >= 5 )); then
		if [[ -t 0 ]]; then
			rm -rf -- "${tmpdir}"
			die "!!! ${helper}: Input is from a terminal"
		fi
		cat > "${tmpdir}/${name}"
		ret=$?
	else
		if [[ ! -e ${src} ]]; then
			rm -rf -- "${tmpdir}"
			die "!!! ${helper}: ${src} does not exist"
		fi
		local cp_args=-f
		if [[ ${helper} == newins ]] && (( ${EAPI:-0} >= 4 )); then cp_args+=" -P"; fi
		cp ${cp_args} "${src}" "${tmpdir}/${name}"
		ret=$?
	fi
	if (( ret == 0 )); then
		"do${helper#new}" "${tmpdir}/${name}"
		ret=$?
	fi
	rm -rf -- "${tmpdir}"
	(( ret == 0 )) || die "${helper} failed"
}
newbin() { __diverge_new newbin "$@"; }
newsbin() { __diverge_new newsbin "$@"; }
newins() { __diverge_new newins "$@"; }
newexe() { __diverge_new newexe "$@"; }
newdoc() { __diverge_new newdoc "$@"; }
newman() { __diverge_new newman "$@"; }
newconfd() { __diverge_new newconfd "$@"; }
newenvd() { __diverge_new newenvd "$@"; }
newinitd() { __diverge_new newinitd "$@"; }
newheader() { __diverge_new newheader "$@"; }
newlib.a() { __diverge_new newlib.a "$@"; }
newlib.so() { __diverge_new newlib.so "$@"; }
dolib.a() { dolib_a "$@"; }
dolib.so() { dolib_so "$@"; }
# doconfd/doenvd/doheader (doins into a fixed tree) and doinitd (doexe): they
# respect INSOPTIONS/EXEOPTIONS only up to EAPI 7 (Portage bin/ebuild-helpers).
__diverge_fixed_doins() {
	local tree=$1
	shift
	(( $# >= 1 )) || die "${FUNCNAME[1]}: at least one argument needed"
	(
		__E_INSDESTTREE=${tree}
		# doconfd, doenvd, doheader (:12-15): EAPIs 0-6 export INSDESTTREE.
		if [[ ${EAPI:-0} == [0-6] ]]; then export INSDESTTREE=${tree}; fi
		if (( ${EAPI:-0} >= 8 )); then INSOPTIONS=-m0644; DIROPTIONS=; fi
		doins "$@"
	)
}
doconfd() { __diverge_fixed_doins /etc/conf.d/ "$@"; }
doenvd() { __diverge_fixed_doins /etc/env.d/ "$@"; }
doheader() {
	(( ${EAPI:-0} >= 5 )) || die "doheader is not supported in EAPI ${EAPI:-0}"
	__diverge_fixed_doins /usr/include/ "$@"
}
doinitd() {
	(( $# >= 1 )) || die "doinitd: at least one argument needed"
	(
		__E_EXEDESTTREE=/etc/init.d/
		if (( ${EAPI:-0} >= 8 )); then EXEOPTIONS=-m0755; DIROPTIONS=; fi
		doexe "$@"
	)
}
doinfo() {
	(( $# >= 1 )) || die "doinfo: at least one argument needed"
	install -d "${__DIVERGE_ED}/usr/share/info" || die "doinfo: failed to install ${__DIVERGE_ED}/usr/share/info"
	install -m0644 "$@" "${__DIVERGE_ED}/usr/share/info" || die "doinfo failed"
}
domo() {
	(( ${EAPI:-0} <= 8 )) || die "'domo' has been banned for EAPI '${EAPI}'"
	(( $# >= 1 )) || die "domo: at least one argument needed"
	local __E_DESTTREE=${__E_DESTTREE} x dir ret=0
	__diverge_compat_tree DESTTREE
	# ebuild-helpers/domo:30-33: from EAPI 7 on (no
	# ___eapi_domo_respects_into, eapi.sh:63) the tree is always /usr.
	local tree=${__E_DESTTREE}
	[[ ${EAPI:-0} == [0-6] ]] || tree=/usr
	for x in "$@"; do
		if [[ -e ${x} ]]; then
			dir="${__DIVERGE_ED}/${tree#/}/share/locale/$(basename "${x%.*}")/LC_MESSAGES"
			install -d "${dir}" && install -m0644 "${x}" "${dir}/${MOPREFIX:-${PN}}.mo" || ret=1
		else
			echo "!!! domo: ${x} does not exist" 1>&2
			ret=1
		fi
	done
	(( ret == 0 )) || die "domo failed"
}
fperms() { local mode="$1" f; shift; for f in "$@"; do chmod "$mode" "${__DIVERGE_ED}/${f#/}" || die "fperms $f"; done; }
fowners() {
	local owner=$1 file
	shift
	for file in "$@"; do chown "${owner}" "${__DIVERGE_ED}/${file#/}" || return; done
}
einstalldocs() (
	(( ${EAPI:-0} >= 6 )) || die "einstalldocs() not supported in EAPI ${EAPI:-0}"
	local file
	if ! declare -p DOCS &>/dev/null; then
		for file in README* ChangeLog AUTHORS NEWS TODO CHANGES THANKS BUGS FAQ CREDITS CHANGELOG; do
			[[ -f ${file} && -s ${file} ]] && { docinto /; dodoc "${file}"; }
		done
	elif [[ ${DOCS@a} == *a* ]]; then
		(( ${#DOCS[@]} == 0 )) || { docinto /; dodoc -r "${DOCS[@]}"; }
	elif [[ -n ${DOCS:-} ]]; then
		docinto /; dodoc -r ${DOCS}
	fi
	if [[ ${HTML_DOCS@a} == *a* ]]; then
		(( ${#HTML_DOCS[@]} == 0 )) || { docinto html; dodoc -r "${HTML_DOCS[@]}"; }
	elif [[ -n ${HTML_DOCS:-} ]]; then
		docinto html; dodoc -r ${HTML_DOCS}
	fi
)
docompress() {
	(( ${EAPI:-0} >= 4 )) || die "docompress() not supported in EAPI ${EAPI:-0}"
	local path target=PORTAGE_DOCOMPRESS
	[[ ${1:-} != -x ]] || { target=PORTAGE_DOCOMPRESS_SKIP; shift; }
	for path in "$@"; do
		path=/${path#/}; path=${path%/}
		if [[ ${target} == PORTAGE_DOCOMPRESS ]]; then
			PORTAGE_DOCOMPRESS+=( "${path}" )
		else
			PORTAGE_DOCOMPRESS_SKIP+=( "${path}" )
		fi
	done
}
dostrip() {
	(( ${EAPI:-0} >= 7 )) || die "dostrip() not supported in EAPI ${EAPI:-0}"
	local path target=PORTAGE_DOSTRIP
	[[ ${1:-} != -x ]] || { target=PORTAGE_DOSTRIP_SKIP; shift; }
	for path in "$@"; do
		path=/${path#/}; path=${path%/}
		if [[ ${target} == PORTAGE_DOSTRIP ]]; then
			PORTAGE_DOSTRIP+=( "${path}" )
		else
			PORTAGE_DOSTRIP_SKIP+=( "${path}" )
		fi
	done
}
__diverge_unprivileged_owner() {
	local command_name=$1 output status
	shift
	output=$(command "${command_name}" "$@" 2>&1)
	status=$?
	if (( status != 0 )); then
		output=${output//${D:-__unset__}/'${D}'}
		ewarn "${command_name} failure ignored with unprivileged user:\n    ${command_name} $*\n    ${output}"
	fi
	return 0
}
# Functions the driver defines after the helper library that are its own,
# not the ebuild's: a saved environment leaves them out.
declare -A ___diverge_private_functions=()
__diverge_enable_unprivileged_ownership() {
	if (( EUID != 0 )) && __diverge_env_has_word unprivileged "${FEATURES:-}" \
		&& ! __diverge_env_has_word fakeroot "${FEATURES:-}"; then
		chown() { __diverge_unprivileged_owner chown "$@"; }
		chgrp() { __diverge_unprivileged_owner chgrp "$@"; }
		___diverge_private_functions[chown]=1
		___diverge_private_functions[chgrp]=1
	fi
}
# __save_ebuild_env (save-ebuild-env.sh): with --exclude-init-phases the
# variables of :19-46 are unset first; then every variable (the session
# filters the dump with __filter_readonly_variables and drops what :47-176
# unsets) and every function but the helper library's (the ones :178-...
# unsets), the default* ones and the driver's own.
__diverge_save_ebuild_env() (
	if [[ ${1:-} == --exclude-init-phases ]]; then
		unset -v MAKEFLAGS PORTAGE_DOCOMPRESS PORTAGE_DOCOMPRESS_SIZE_LIMIT \
			PORTAGE_DOCOMPRESS_SKIP PORTAGE_DOSTRIP PORTAGE_DOSTRIP_SKIP S \
			__E_DESTTREE __E_DOCDESTTREE __E_EXEDESTTREE __E_INSDESTTREE
		if [[ -n ${PYTHONPATH} &&
			${PYTHONPATH%%:*} -ef ${PORTAGE_PYM_PATH} ]] ; then
			if [[ ${PYTHONPATH} == *:* ]] ; then
				export PYTHONPATH=${PYTHONPATH#*:}
			else
				unset -v PYTHONPATH
			fi
		fi
		unset MAKEOPTS NINJAOPTS
	fi
	declare -p
	local ___diverge_name
	while IFS=$' \t\n' read -r _ _ ___diverge_name; do
		[[ -n ${___diverge_name} ]] || continue
		[[ -n ${___diverge_helper_functions[${___diverge_name}]} \
			|| -n ${___diverge_private_functions[${___diverge_name}]} \
			|| ${___diverge_name} == default || ${___diverge_name} == default_* \
			|| ${___diverge_name} == __diverge_* ]] \
			|| declare -f "${___diverge_name}"
	done < <(declare -F)
)
__elog_base() {
	local kind=$1 line log
	shift
	# A post phase (misc-functions.sh) runs without EBUILD_PHASE and logs to
	# ${T}/logging/other (isolated-functions.sh:250).
	[[ -n ${T:-} && ( -n ${EBUILD_PHASE:-} || -n ${__DIVERGE_POST_PHASE:-} ) ]] || return 0
	[[ ! -L ${T}/logging ]] || die "ebuild message log directory is a symlink"
	mkdir -p "${T}/logging" || die "could not create ebuild message log"
	log=${T}/logging/${EBUILD_PHASE:-other}
	[[ ! -L ${log} && ! -d ${log} ]] || die "unsafe ebuild message log path"
	# isolated-functions.sh __elog_base: `IFS=$'\n'; for line in $* ; do`,
	# so word splitting drops empty lines (a bare `eerror` logs nothing).
	local IFS=$'\n'
	for line in $*; do
		printf '%s %s\n' "${kind}" "${line}" >> "${log}" || \
			die "could not write ebuild message log"
	done
}
elog() { __elog_base LOG "$*"; printf ' * %s\n' "$*" >&2; }
einfo() { __elog_base INFO "$*"; printf ' * %s\n' "$*" >&2; }
ewarn() { __elog_base WARN "$*"; printf ' * %s\n' "$*" >&2; }
eerror() { __elog_base ERROR "$*"; printf ' * %s\n' "$*" >&2; }
# isolated-functions.sh:254-262: each line of the message gets its own " * ".
eqawarn() {
	__elog_base QA "$*"
	echo -e "$@" | while read -r ; do
		echo " * ${REPLY}"
	done >&2
	return 0
}
declare -i __EBEGIN_EEND_COUNT=0
ebegin() {
	__EBEGIN_EEND_COUNT=$((__EBEGIN_EEND_COUNT + 1))
	einfo "$* ..."
}
eend() {
	(( $# > 0 )) || die "eend: missing status"
	local status=$1
	shift
	__EBEGIN_EEND_COUNT=$((__EBEGIN_EEND_COUNT - 1))
	if (( __EBEGIN_EEND_COUNT < 0 )); then
		__EBEGIN_EEND_COUNT=0
		eqawarn "QA Notice: eend called without preceding ebegin in ${FUNCNAME[1]}"
	fi
	(( status == 0 )) || eerror "${*:-command failed}"
	return "${status}"
}
__qa_source() {
	local old_bashopts=${BASHOPTS} old_ifs=${IFS} status had_errexit=
	[[ $- != *e* ]] || had_errexit=1
	set +e
	source "$@"
	status=$?
	if [[ -n ${had_errexit} ]]; then set -e; else set +e; fi
	[[ ${BASHOPTS} == "${old_bashopts}" ]] || \
		eqawarn "QA Notice: Global shell options changed and were not restored while sourcing '$*'"
	[[ ${IFS} == "${old_ifs}" ]] || \
		eqawarn "QA Notice: Global IFS changed and was not restored while sourcing '$*'"
	return "${status}"
}
__qa_call() {
	local old_bashopts=${BASHOPTS} old_ifs=${IFS} status had_errexit=
	[[ $- != *e* ]] || had_errexit=1
	set +e
	"$@"
	status=$?
	if [[ -n ${had_errexit} ]]; then set -e; else set +e; fi
	[[ ${BASHOPTS} == "${old_bashopts}" ]] || \
		eqawarn "QA Notice: Global shell options changed and were not restored while calling '$*'"
	[[ ${IFS} == "${old_ifs}" ]] || \
		eqawarn "QA Notice: Global IFS changed and was not restored while calling $*"
	return "${status}"
}
__diverge_phase_call() {
	local phase=$1
	declare -F "${phase}" >/dev/null || return 0
	__qa_call "${phase}"
	local status=$?
	if (( __EBEGIN_EEND_COUNT > 0 )); then
		eqawarn "QA Notice: ebegin called without eend in ${phase}"
		__EBEGIN_EEND_COUNT=0
	fi
	return "${status}"
}
# isolated-functions.sh's __vecho: progress lines, silenced by --quiet.
__vecho() {
	[[ ${PORTAGE_QUIET:-} == 1 ]] || echo "$@" >&2
}
# phase-functions.sh's __dyn_<phase>: the pre_ hook, the phase's opening
# line, the phase, its closing line, then the post_ hook.
# phase-functions.sh:600-626, as written: __dyn_install adds QA_PREBUILT to
# the QA_* lists (as regular expressions for the ones that take them)
# before pre_src_install.
__diverge_install_qa_prebuilt() {
	if [[ -n ${QA_PREBUILT} ]] ; then
		# These ones support fnmatch patterns
		QA_EXECSTACK+=" ${QA_PREBUILT}"
		QA_TEXTRELS+=" ${QA_PREBUILT}"
		QA_WX_LOAD+=" ${QA_PREBUILT}"

		# These ones support regular expressions, so translate
		# fnmatch patterns to regular expressions
		for x in QA_DT_NEEDED QA_FLAGS_IGNORED QA_PRESTRIPPED \
			QA_SONAME QA_SONAME_NO_SYMLINK; do
			if [[ ${!x@a} == *a* ]]; then
				eval "${x}=(\"\${${x}[@]}\" ${QA_PREBUILT//\*/.*})"
			else
				eval "${x}+=\" ${QA_PREBUILT//\*/.*}\""
			fi
		done

		unset x
	fi

	# This needs to be exported since prepstrip is a separate shell script.
	[[ -n ${QA_PRESTRIPPED} ]] && export QA_PRESTRIPPED
	eval "[[ -n \${QA_PRESTRIPPED_${ARCH/-/_}} ]] && \
		export QA_PRESTRIPPED_${ARCH/-/_}"
}
# The phase functions' own status is not the phase's: __ebuild_phase
# (phase-functions.sh:261-268) ends with its ebegin/eend check, so it drops
# __qa_call's status, the __dyn_* functions never test it, and ebuild.sh runs
# `__ebuild_main ${EBUILD_SH_ARGS}; exit 0` (ebuild.sh:850-851). Only die
# (or a helper that dies) fails a phase.
__diverge_phase_with_hooks() {
	local ___diverge_phase=$1  # ___* stays out of a saved environment
	[[ ${___diverge_phase} != src_install ]] || __diverge_install_qa_prebuilt
	__diverge_phase_call "pre_${___diverge_phase}"
	case ${___diverge_phase} in
		src_unpack) __vecho ">>> Unpacking source..." ;;
		src_prepare) __vecho ">>> Preparing source in ${PWD} ..." ;;
		src_configure) __vecho ">>> Configuring source in ${PWD} ..." ;;
		src_compile) __vecho ">>> Compiling source in ${PWD} ..." ;;
		src_test) __vecho ">>> Test phase: ${CATEGORY}/${PF}" ;;
		src_install)
			__vecho
			__vecho ">>> Install ${CATEGORY}/${PF} into ${D}"
			;;
	esac
	__diverge_phase_call "${___diverge_phase}"
	case ${___diverge_phase} in
		src_unpack) __vecho ">>> Source unpacked in ${WORKDIR}" ;;
		src_prepare) __vecho ">>> Source prepared." ;;
		src_configure) __vecho ">>> Source configured." ;;
		src_compile) __vecho ">>> Source compiled." ;;
		src_test) __vecho ">>> Completed testing ${CATEGORY}/${PF}" ;;
		src_install)
			__vecho ">>> Completed installing ${CATEGORY}/${PF} into ${D}"
			__vecho
			;;
	esac
	__diverge_phase_call "post_${___diverge_phase}"
	# phase-functions.sh:673-729: __dyn_install records the sizes of
	# WORKDIR and D after post_src_install.
	if [[ ${___diverge_phase} == src_install ]]; then
		__diverge_install_sizes && __diverge_install_build_info
		return
	fi
	return 0
}
# phase-functions.sh:731-784, as written: __dyn_install stores these
# variables in build-info for the binary package and the vdb, with the
# saved environment (environment.bz2).
__diverge_install_build_info() {
	mkdir -p -- "${PORTAGE_BUILDDIR}"/build-info || die "could not create build-info"
	# As written, in the function's own scope: `local f x` and the later
	# `unset f` leave `declare -- f` and x in the saved environment, as
	# they do in Portage's. The driver returns to its directory afterwards.
	local ___diverge_pwd=${PWD}
	cd "${PORTAGE_BUILDDIR}"/build-info || die
	set -f
	local f x

	IFS=$' \t\n\r'
	for f in CATEGORY DEFINED_PHASES FEATURES INHERITED IUSE \
		PF PKGUSE SLOT KEYWORDS HOMEPAGE DESCRIPTION \
		ASFLAGS CBUILD CC CFLAGS CHOST CTARGET CXX \
		CXXFLAGS EXTRA_ECONF EXTRA_EINSTALL EXTRA_MAKE \
		LDFLAGS LIBCFLAGS LIBCXXFLAGS QA_CONFIGURE_OPTIONS \
		QA_DESKTOP_FILE QA_PREBUILT PROVIDES_EXCLUDE REQUIRES_EXCLUDE \
		PKG_INSTALL_MASK; do

		# Collapse whitespace into single spaces.
		# shellcheck disable=SC2086
		printf -v x '%s ' ${!f}
		x=${x% }
		[[ -n ${x} ]] && echo "${x}" > ${f}
	done
	# whitespace preserved
	for f in QA_AM_MAINTAINER_MODE ; do
		[[ -n ${!f} ]] && echo "${!f}" > ${f}
	done
	echo "${USE}"       > USE
	echo "${EAPI:-0}"   > EAPI

	# Save EPREFIX, since it makes it easy to use chpathtool to
	# adjust the content of a binary package so that it will
	# work in a different EPREFIX from the one is was built for.
	# (___eapi_has_prefix_variables: every EAPI but 0, 1 and 2.)
	if [[ ${EAPI:-0} != [012] && -n ${EPREFIX} ]]; then
		echo "${EPREFIX}" > EPREFIX
	fi

	set +f

	# local variables can leak into the saved environment.
	unset f

	# phase-functions.sh:766-772: __save_ebuild_env --exclude-init-phases;
	# the session filters the dump (__filter_readonly_variables
	# --filter-path --filter-sandbox --allow-extra-vars) and bzip2s it.
	__diverge_save_ebuild_env --exclude-init-phases \
		> "${PORTAGE_BUILDDIR}"/build-info/.environment.raw || die "__save_ebuild_env failed"

	cp "${EBUILD}" "${PF}.ebuild"
	[[ -n "${PORTAGE_REPO_NAME}" ]]  && echo "${PORTAGE_REPO_NAME}" > repository
	[[ -n ${PORTAGE_REPO_REVISIONS} ]] && echo "${PORTAGE_REPO_REVISIONS}" > REPO_REVISIONS
	if contains_word nostrip "${FEATURES} ${PORTAGE_RESTRICT}" || contains_word strip "${PORTAGE_RESTRICT}"; then
		: >> DEBUGBUILD
	fi
	cd "${___diverge_pwd}" || die
}
# phase-functions.sh:676-729, as written.
__diverge_install_sizes() {
	(
		hash du 2>/dev/null || exit 0
		local nsz isz
		nsz=$(du -ks "${WORKDIR}")
		isz=$(du -ks "${D}")
		nsz=${nsz%%[[:blank:]]*}
		isz=${isz%%[[:blank:]]*}
		padl() {
			local s1=$1
			local s2=$2
			local width=${#s1}
			[[ ${#s2} -gt ${width} ]] && width=${#s2}
			printf "%*s" ${width} "${s1}"
		}
		human() {
			local s1=$1
			local units=( KiB MiB GiB TiB )
			s1=$((s1 * 10))
			while [[ ${s1} -gt 10240 && ${#units[@]} -gt 1 ]] ; do
				s1=$((s1 / 1024 ))
				units=( ${units[@]:1} )
			done
			local r=${s1: -1}
			s1=$((s1 / 10))
			printf "%s.%s %s" "${s1}" "${r}" "${units[0]}"
		}
		size() {
			local s1=$1
			local s2=$2
			local out="$(padl "${s1}" "${s2}") KiB"
			if [[ ${s1} -gt 1024 ]] ; then
				s1=$(human ${s1})
				if [[ ${s2} -gt 1024 ]] ; then
					s2=$(human ${s2})
					s1=$(padl "${s1}" "${s2}")
				fi
				out+=" (${s1})"
			fi
			echo "${out}"
		}
		einfo "Final size of build directory: $(size "${nsz}" "${isz}")"
		einfo "Final size of installed tree:  $(size "${isz}" "${nsz}")"
	)
	__vecho
}
__diverge_install_qa_hooks() {
	local repo directory hook name existing duplicate index minimum
	local LC_ALL=C
	local -a names=() paths=()
	for repo in "${PORTAGE_ECLASS_LOCATIONS[@]}"; do
		directory=${repo%/}/metadata/install-qa-check.d
		[[ -d ${directory} ]] || continue
		for hook in "${directory}"/*; do
			[[ -f ${hook} ]] || continue
			name=${hook##*/}
			duplicate=
			for existing in "${names[@]}"; do
				[[ ${existing} != "${name}" ]] || { duplicate=1; break; }
			done
			[[ -n ${duplicate} ]] || { names+=( "${name}" ); paths+=( "${hook}" ); }
		done
	done
	while (( ${#names[@]} )); do
		minimum=0
		for index in "${!names[@]}"; do
			[[ ${names[index]} > "${names[minimum]}" ]] || minimum=${index}
		done
		name=${names[minimum]}
		hook=${paths[minimum]}
		(
			_IN_INSTALL_QA_CHECK=1
			__qa_source "${hook}"
		) || die "Post-install QA check ${name} failed to run"
		unset 'names[minimum]' 'paths[minimum]'
		names=( "${names[@]}" ); paths=( "${paths[@]}" )
	done
}
# install_qa_check (misc-functions.sh:77-131) sources each check file from a
# subshell, with `EPREFIX= ED=${D}` for EAPIs without prefix variables
# (:79-81); the port bundles the checks it runs as Portage's own files in
# install-qa-check.d next to this driver (src/executor/install-qa-check.d).
# isolated-functions.sh:34 runs every phase with `shopt -s extdebug`, so die's
# call stack carries the frames' arguments; the port turns it on for the
# check's own frames.
__diverge_source_install_qa_check() {
	local name=$1
	(
		# bin/eapi.sh ___eapi_has_prefix_variables: every EAPI but 0, 1, 2.
		if [[ ${EAPI-0} =~ ^(0|1|2)$ ]]; then
			EPREFIX= ED=${D}
		fi
		_IN_INSTALL_QA_CHECK=1
		set +e
		shopt -s extdebug
		source "${__DIVERGE_QA_CHECK_DIR}/${name}" || eerror "Post-install QA check ${name} failed to run"
	)
}
__diverge_builtin_install_qa() {
	local directory file
	if [[ -d ${D%/}${D} ]]; then
		eqawarn "QA Notice: files installed in \${D}/\${D}"
		die "Aborting due to QA concerns: files installed in \${D}/\${D}"
	fi
	# install_qa_check sorts the check names (misc-functions.sh:115-131), so
	# 05prefix runs right after 05double-D.
	__diverge_source_install_qa_check 05prefix
	for directory in etc/app-defaults usr/man usr/info usr/X11R6 usr/doc usr/locale; do
		[[ ! -d ${__DIVERGE_ED}/${directory} ]] || \
			eqawarn "QA Notice: deprecated directories: /${directory}"
	done
	for directory in var/cache var/lock var/run var/tmp run; do
		[[ -d ${__DIVERGE_ED}/${directory} && ! -L ${__DIVERGE_ED}/${directory} ]] || continue
		if [[ -n $(find "${__DIVERGE_ED}/${directory}" -mindepth 1 -print -quit) ]]; then
			eqawarn "QA Notice: /${directory} contains paths that should be created at runtime"
		fi
	done
	while IFS= read -r -d '' file; do
		eqawarn "QA Notice: world writable file: /${file#"${__DIVERGE_ED}/"}"
	done < <(find "${__DIVERGE_ED}" -type f -perm -0002 -print0)
	while IFS= read -r -d '' file; do
		eqawarn "QA Notice: setid and world writable file: /${file#"${__DIVERGE_ED}/"}"
		die "Unsafe setid and world writable file found in \${D}"
	done < <(find "${__DIVERGE_ED}" -type f \( -perm -2002 -o -perm -4002 \) -print0)
	if (( ${EAPI:-0} >= 8 )) || __diverge_env_has_word strict-keepdir "${FEATURES:-}"; then
		find "${__DIVERGE_ED}" -depth -mindepth 1 -type d -empty -delete || \
			die "failed to remove empty install directories"
	else
		while IFS= read -r -d '' directory; do
			eqawarn "QA Notice: empty directory installed to /var: /${directory#"${__DIVERGE_ED}/"}"
		done < <(find "${__DIVERGE_ED}/var" -depth -mindepth 1 -type d -empty -print0 2>/dev/null)
	fi
}
__diverge_path_selected() {
	local path=$1 selected
	shift
	for selected in "$@"; do
		selected=/${selected#/}; selected=${selected%/}
		[[ ${path} == "${selected}" || ${path} == "${selected}"/* ]] && return 0
	done
	return 1
}
__diverge_fix_compressed_symlinks() {
	local suffix=$1 iteration=0 changed link target compressed
	while (( iteration++ < 100 )); do
		changed=
		while IFS= read -r -d '' link; do
			[[ ${link} != *"${suffix}" ]] || continue
			target=$(readlink -- "${link}") || die "could not read symlink ${link}"
			if [[ ${target} == /* ]]; then
				compressed=${__DIVERGE_ED}${target}${suffix}
			else
				compressed=${link%/*}/${target}${suffix}
			fi
			[[ -f ${compressed} ]] || continue
			rm -f -- "${link}" && ln -snf -- "${target}${suffix}" "${link}${suffix}" || \
				die "could not repair compressed symlink ${link}"
			changed=1
		done < <(find "${__DIVERGE_ED}" -type l -print0)
		[[ -n ${changed} ]] || return 0
	done
	die "too many levels of compressed symlink indirection"
}
__diverge_compress_image() {
	[[ -n ${PORTAGE_COMPRESS:-} ]] || return 0
	local file relative size compressor_name suffix info_suffix compressed
	local -a compressor=()
	read -r -a compressor <<< "${PORTAGE_COMPRESS}"
	(( ${#compressor[@]} > 0 )) || return 0
	compressor_name=${compressor[0]##*/}
	command -v -- "${compressor[0]}" >/dev/null || \
		die "PORTAGE_COMPRESS command is unavailable: ${compressor[0]}"
	case ${compressor_name} in
		gzip) suffix=.gz ;;
		bzip2) suffix=.bz2 ;;
		xz) suffix=.xz ;;
		zstd) suffix=.zst ;;
		*) die "unsupported PORTAGE_COMPRESS command: ${compressor_name}" ;;
	esac
	for info_suffix in '' .info; do
		for compressed in '' .Z .gz .bz2 .lzma .lz .xz .zst; do
			rm -f -- "${__DIVERGE_ED}/usr/share/info/dir${info_suffix}${compressed}" || \
				die "could not remove generated info index"
		done
	done
	while IFS= read -r -d '' file; do
		relative=/${file#"${__DIVERGE_ED}/"}
		__diverge_path_selected "${relative}" "${PORTAGE_DOCOMPRESS[@]}" || continue
		! __diverge_path_selected "${relative}" "${PORTAGE_DOCOMPRESS_SKIP[@]}" || continue
		case ${file} in *.gz|*.bz2|*.xz|*.lz|*.lzma|*.zst|*.zip) continue ;; esac
		size=$(stat -c %s -- "${file}") || die "could not stat ${relative} for compression"
		(( size > PORTAGE_DOCOMPRESS_SIZE_LIMIT )) || continue
		case ${compressor_name} in
			gzip) "${compressor[@]}" -n -f -- "${file}" ;;
			bzip2|xz) "${compressor[@]}" -f -- "${file}" ;;
			zstd) "${compressor[@]}" -q -f --rm -- "${file}" ;;
			*) return 1 ;;
		esac || die "failed to compress ${relative}"
	done < <(find "${__DIVERGE_ED}" -type f -print0)
	__diverge_fix_compressed_symlinks "${suffix}"
}
__diverge_strip_image() {
	# bin/estrip, for the files dostrip selects (EAPI 7, --queue/--ignore/
	# --dequeue) or every one (--prepallstrip, with STRIP_MASK).
	if __diverge_env_has_word nostrip "${FEATURES:-}" \
		|| __diverge_env_has_word strip "${PORTAGE_RESTRICT:-}"; then
		mkdir -p "${PORTAGE_BUILDDIR}/build-info" || die "could not create build-info"
		: > "${PORTAGE_BUILDDIR}/build-info/DEBUGBUILD" || die "could not record DEBUGBUILD"
		return 0
	fi
	local file relative description debug split= banner=1 bin key was_writable glob masked
	local safe_flags def_flags
	local -A name_of=()
	local -a strip_flags=() safe_strip_flags=()
	# estrip:470-476: the ${CHOST}-prefixed tools when they exist.
	for bin in objcopy ranlib readelf strip "${CHOST:+${CHOST}-}"{objcopy,ranlib,readelf,strip}; do
		key=${bin#"${CHOST}-"}
		if [[ -z ${name_of[${key}]} ]] || hash "${bin}" 2>/dev/null; then
			name_of[${key}]=${bin}
		fi
	done
	# estrip:496-513.
	case $("${name_of[strip]}" --version 2>/dev/null) in
		*elfutils*)
			safe_flags=
			def_flags=--remove-comment
			;;
		*GNU*)
			safe_flags="--strip-unneeded -N __gentoo_check_ldflags__"
			def_flags="-R .comment -R .GCC.command.line -R .note.gnu.gold-version"
			;;
	esac
	read -rd '' -a strip_flags <<< "${PORTAGE_STRIP_FLAGS-${safe_flags} ${def_flags}}" || :
	read -rd '' -a safe_strip_flags <<< "${safe_flags}" || :
	if __diverge_env_has_word splitdebug "${FEATURES:-}" \
		&& ! __diverge_env_has_word splitdebug "${PORTAGE_RESTRICT:-}"; then
		split=1
	fi
	while IFS= read -r -d '' file; do
		relative=/${file#"${__DIVERGE_ED}/"}
		case ${relative} in /usr/lib/debug/*|/usr/src/debug/*) continue ;; esac
		if (( EAPI >= 7 )); then
			__diverge_path_selected "${relative}" "${PORTAGE_DOSTRIP[@]}" || continue
			! __diverge_path_selected "${relative}" "${PORTAGE_DOSTRIP_SKIP[@]}" || continue
		else
			# estrip:618-631: STRIP_MASK globs skip a file.
			masked=
			while IFS= read -r -d '' glob; do
				# shellcheck disable=2053
				[[ ${relative} == ${glob} ]] && { masked=1; break; }
			done < <(set -f; printf '%s\0' ${STRIP_MASK:-})
			[[ -z ${masked} ]] || continue
		fi
		description=$(file -S "${file}" 2>/dev/null) || continue
		# estrip:341-370 queues the ELF files install_qa_check's scanelf
		# listed in build-info/NEEDED (every ELF object, stripped or not) and
		# every *.a.
		case ${description} in
			*"current ar archive"*) [[ ${file} == *.a ]] || continue ;;
			*ELF*) ;;
			*) continue ;;
		esac
		if [[ -n ${banner} ]]; then
			__vecho "strip: ${name_of[strip]} ${strip_flags[*]}"
			banner=
		fi
		was_writable=1
		if [[ ! -w ${file} ]]; then
			was_writable=
			chmod u+w "${file}"
		fi
		# estrip:656-663.
		if [[ ${description} == *"current ar archive"* ]]; then
			__vecho "   ${relative}"
			if [[ -z ${split} ]]; then
				"${name_of[strip]}" -g "${file}" && "${name_of[ranlib]}" "${file}"
			fi
		elif [[ ${description} == *SB\ @(?(pie )executable|shared object)* \
			|| ${description} == *"SB relocatable"* ]]; then
			__vecho "   ${relative}"
			local -a flags=( "${strip_flags[@]}" ) this_split=${split}
			if [[ ${description} == *"SB relocatable"* ]]; then
				flags=( "${safe_strip_flags[@]}" )
				[[ ${file} == *.ko ]] || this_split=
			fi
			if [[ -n ${this_split} ]]; then
				debug=${__DIVERGE_ED}/usr/lib/debug${relative}.debug
				mkdir -p "${debug%/*}" || die "could not create splitdebug directory"
				local -a keep_debug=( --only-keep-debug )
				__diverge_env_has_word compressdebug "${FEATURES:-}" && \
					keep_debug+=( --compress-debug-sections )
				"${name_of[objcopy]}" "${keep_debug[@]}" "${file}" "${debug}" || \
					die "failed to save debug information for ${relative}"
				chmod a-x,o-w "${debug}"
			fi
			"${name_of[strip]}" "${flags[@]}" "${file}"
			if [[ -n ${this_split} ]]; then
				"${name_of[objcopy]}" --add-gnu-debuglink="${debug}" "${file}"
			fi
		fi
		[[ -n ${was_writable} ]] || chmod u-w "${file}"
	done < <(find "${__DIVERGE_ED}" -type f -print0 | LC_ALL=C sort -z)
}
# EbuildPhase._ebuild_exit (EbuildPhase.py:442-461) runs a phase's
# _post_phase_cmds (doebuild.py:2458-2459; for install: install_qa_check,
# install_symlink_html_docs, install_hooks) as misc-functions.sh through
# MiscFunctionsProcess, which leaves EBUILD_PHASE unset (MiscFunctionsProcess.py:
# 51-53), and install_qa_check enters ${D} (misc-functions.sh:83). The port runs
# them here, with the phase's name in ${DIVERGE_POST_PHASE_FILE} until they
# succeed, so a failure is reported as _post_phase_exit's.
__diverge_post_phase() {
	local __DIVERGE_POST_PHASE=$1 EBUILD_PHASE cwd=${PWD}
	unset EBUILD_PHASE
	shift
	if [[ -n ${DIVERGE_POST_PHASE_FILE:-} ]]; then
		printf '%s\n' "${__DIVERGE_POST_PHASE}" > "${DIVERGE_POST_PHASE_FILE}" || \
			die "could not record the post phase"
	fi
	# misc-functions.sh:50-75.
	if [[ $(readlink -f /../ 2>/dev/null) == / ]]; then
		canonicalize() {
			readlink -f -- "$@"
		}
	else
		# replacement for "readlink -f" or "realpath"
		canonicalize() {
			local f=$1 b n=10 wd=$(pwd)
			while (( n-- > 0 )); do
				while [[ ${f: -1} = / && ${#f} -gt 1 ]]; do
					f=${f%/}
				done
				b=${f##*/}
				cd "${f%"${b}"}" 2>/dev/null || break
				if [[ ! -L ${b} ]]; then
					f=$(pwd -P)
					echo "${f%/}/${b}"
					cd "${wd}"
					return 0
				fi
				f=$(readlink "${b}")
			done
			cd "${wd}"
			return 1
		}
	fi
	cd "${D}" || die "cd failed"
	"$@"
	unset -f canonicalize
	cd "${cwd}" || die "cd failed"
	if [[ -n ${DIVERGE_POST_PHASE_FILE:-} ]]; then
		: > "${DIVERGE_POST_PHASE_FILE}" || die "could not record the post phase"
	fi
}
# install_qa_check's NEEDED records (misc-functions.sh:160-252), as written:
# scanelf's view of every ELF object in ${D} goes to build-info/NEEDED and
# NEEDED.ELF.2 (arch;obj;soname;rpath;needed), regardless of
# RESTRICT=binchecks. It runs after the binpkg-docompress compression and
# before the binpkg-dostrip stripping (:149-153, :254-267). The die
# messages name misc-functions.sh, the script install_qa_check runs in
# (${0##*/} there).
__diverge_install_needed() {
	type -P scanelf > /dev/null || return 0
	local scanelf_output l arch obj soname rpath needed x f desc
	# Save NEEDED information after removing self-contained providers
	rm -f "${PORTAGE_BUILDDIR}"/build-info/NEEDED{,.ELF.2}
	# We don't use scanelf -q, since that would omit libraries like
	# musl's /usr/lib/libc.so which do not have any DT_NEEDED or
	# DT_SONAME settings. Since we don't use scanelf -q, we have to
	# handle the special rpath value "  -  " below.
	scanelf_output=$(scanelf -yRBF '%a;%p;%S;%r;%n' "${D%/}/")
	case $? in
		0)
			# Proceed
			;;
		159)
			# Unknown syscall
			eerror "Failed to run scanelf (unknown syscall)"
			if [[ -z ${PORTAGE_NO_SCANELF_CHECK} ]]; then
				# Abort only if the special recovery variable isn't set
				eerror "Please upgrade pax-utils with:"
				eerror " PORTAGE_NO_SCANELF_CHECK=1 emerge -v1 app-misc/pax-utils"
				eerror "Aborting to avoid corrupting metadata"
				die "misc-functions.sh: Failed to run scanelf! Update pax-utils?"
			fi
			;;
		*)
			# Failed in another way
			eerror "Failed to run scanelf (returned: $?)!"
			if [[ -z ${PORTAGE_NO_SCANELF_CHECK} ]]; then
				# Abort only if the special recovery variable isn't set
				eerror "Please report this bug at https://bugs.gentoo.org/!"
				eerror "It may be possible to re-emerge pax-utils with:"
				eerror " PORTAGE_NO_SCANELF_CHECK=1 emerge -v1 app-misc/pax-utils"
				eerror "Aborting to avoid corrupting metadata"
				die "misc-functions.sh: Failed to run scanelf!"
			fi
			;;
	esac
	if [[ -n ${scanelf_output} ]]; then
		local -a no_soname
		local -A shared_object
		# Find which objects lacking a DT_SONAME are shared libraries.
		while IFS=';' read -r _ obj soname _; do
			[[ -z ${soname} ]] && no_soname+=( "${D%/}/${obj}" )
		done <<< "${scanelf_output}"
		if (( ${#no_soname[@]} )); then
			while IFS= read -r -d '' f && IFS= read -r desc; do
				[[ ${desc} == *"SB shared object"* ]] && shared_object[${f}]=1
			done < <(printf '%s\n' "${no_soname[@]}" | file -S -r -0 -f -)
		fi
		while IFS= read -r l; do
			arch=${l%%;*}; l=${l#*;}
			obj="/${l%%;*}"; l=${l#*;}
			soname=${l%%;*}; l=${l#*;}
			rpath=${l%%;*}; l=${l#*;}; [[ "${rpath}" = "  -  " ]] && rpath=""
			needed=${l%%;*}; l=${l#*;}
			# Infer implicit soname from basename (bug 715162).
			if [[ -z ${soname} && ${shared_object[${D%/}${obj}]} ]]; then
				soname=${obj##*/}
			fi
			echo "${obj} ${needed}"	>> "${PORTAGE_BUILDDIR}"/build-info/NEEDED
			echo "${arch#EM_};${obj};${soname};${rpath};${needed}" >> "${PORTAGE_BUILDDIR}"/build-info/NEEDED.ELF.2
		done <<< ${scanelf_output}
	fi
	[[ -n "${QA_SONAME_NO_SYMLINK}" ]] && \
		echo "${QA_SONAME_NO_SYMLINK}" > \
		"${PORTAGE_BUILDDIR}"/build-info/QA_SONAME_NO_SYMLINK
	if [[ -s ${PORTAGE_BUILDDIR}/build-info/NEEDED.ELF.2 ]]; then
		if grep -qs '<stabilize-allarches/>' "${EBUILD%/*}/metadata.xml"; then
			eqawarn "QA Notice: <stabilize-allarches/> found on package installing ELF files"
		fi
		if contains_word binchecks "${PORTAGE_RESTRICT}"; then
			eqawarn "QA Notice: RESTRICT=binchecks prevented checks on these ELF files:"
			eqawarn "$(while read -r x; do x=${x#*;} ; x=${x%%;*} ; echo "${x#${EPREFIX}}" ; done < "${PORTAGE_BUILDDIR}"/build-info/NEEDED.ELF.2)"
		fi
	fi
	return 0
}
__diverge_install_postprocess() {
	if [[ -e ${PORTAGE_BUILDDIR}/.instprepped ]]; then
		einfo "${PF} is already instprepped; skipping"
		return 0
	fi
	# misc-functions.sh install_qa_check: an image without ${ED} (nothing
	# installed under the prefix) gets an empty one.
	[[ ! -d ${__DIVERGE_ED} && -d ${D} ]] && dodir /
	__diverge_builtin_install_qa
	__diverge_install_qa_hooks
	__diverge_env_has_word binpkg-docompress "${FEATURES:-}" && __diverge_compress_image
	__diverge_install_needed
	__diverge_env_has_word binpkg-dostrip "${FEATURES:-}" && __diverge_strip_image
	__diverge_env_has_word binpkg-docompress "${FEATURES:-}" || __diverge_compress_image
	__diverge_env_has_word binpkg-dostrip "${FEATURES:-}" || __diverge_strip_image
	: > "${PORTAGE_BUILDDIR}/.instprepped" || die "could not record instprep completion"
}
__diverge_depend() {
	local key
	mkdir -p "${PORTAGE_BUILDDIR}/build-info" || die "could not create build-info"
	# ebuild.sh:794-813: each value goes through `$(echo ${!f})` under
	# set -f, which drops the separator ebuild.sh:716-722 leaves when an E_*
	# value is empty.
	set -f
	for key in BDEPEND DEPEND IDEPEND RDEPEND PDEPEND SLOT SRC_URI LICENSE KEYWORDS IUSE \
		RESTRICT PROPERTIES REQUIRED_USE INHERITED; do
		printf '%s\n' "$(echo ${!key-})" > "${PORTAGE_BUILDDIR}/build-info/${key}" || \
			die "could not write dependency metadata ${key}"
	done
	set +f
}
__diverge_fetch() {
	local file missing=
	for file in ${A:-}; do
		[[ ${file} != */* && ${file} != . && ${file} != .. ]] || \
			die "invalid distfile name in A: ${file}"
		[[ -f ${DISTDIR%/}/${file} ]] || { missing=1; break; }
	done
	if [[ -n ${missing} ]]; then
		__diverge_phase_call pkg_nofetch
		return 1
	fi
}
__diverge_package() {
	[[ -d ${D%/} ]] || die "install image is unavailable for package phase"
	__diverge_install_postprocess
	: > "${PORTAGE_BUILDDIR}/.packaged" || die "could not record package completion"
}
__diverge_should_run_test() {
	if __diverge_env_has_word test "${PORTAGE_RESTRICT:-}" \
		&& ! __diverge_env_has_word all "${ALLOW_TEST:-}" \
		&& ! { __diverge_env_has_word test_network "${PORTAGE_PROPERTIES:-}" \
			&& __diverge_env_has_word network "${ALLOW_TEST:-}"; } \
		&& ! { __diverge_env_has_word test_privileged "${PORTAGE_PROPERTIES:-}" \
			&& __diverge_env_has_word privileged "${ALLOW_TEST:-}"; }; then
		einfo "Skipping make test/check due to ebuild restriction."
		__vecho ">>> Test phase [disabled because of RESTRICT=test]: ${CATEGORY}/${PF}"
		return 1
	fi
	if [[ ${EBUILD_FORCE_TEST:-0} != 1 ]] \
		&& ! __diverge_env_has_word test "${FEATURES:-}"; then
		__vecho ">>> Test phase [not enabled]: ${CATEGORY}/${PF}"
		return 1
	fi
	return 0
}
has() { local n="$1" x; shift; for x in "$@"; do [ "$x" = "$n" ] && return 0; done; return 1; }
use() {
	local invert=0 flag="$1" enabled=1 x
	if [[ ${flag} == !* ]]; then flag=${flag:1}; invert=1; fi
	# phase-helpers.sh:256-282: outside the depend phase a flag must be in
	# IUSE_EFFECTIVE (config.setcpv's ___in_portage_iuse), strictly from
	# EAPI 5 on. Before EAPI 5 Portage matches its implicit-IUSE regex
	# (PORTAGE_IUSE) and only warns; this port has no such regex, so it
	# leaves those EAPIs unchecked.
	if [[ ${EBUILD_PHASE:-depend} != depend && -n ${IUSE_EFFECTIVE+set} ]] \
		&& [[ " ${IUSE_EFFECTIVE} " != *" ${flag} "* ]]; then
		die "USE Flag '${flag}' not in IUSE for ${CATEGORY}/${PF}"
	fi
	for x in ${USE}; do
		if [[ ${x} == "${flag}" ]]; then enabled=0; break; fi
	done
	(( enabled == invert ))
}
usev() {
	local nargs=1
	(( EAPI >= 8 )) && nargs=2
	(( $# > nargs )) && die "usev takes at most ${nargs} arguments"
	if use "$1"; then
		echo "${2:-${1#!}}"
		return 0
	fi
	return 1
}
if (( EAPI >= 5 )); then
	usex() {
		if use "$1"; then echo "${2-yes}$4"; else echo "${3-no}$5"; fi
		return 0
	}
fi
# isolated-functions.sh:668-671.
contains_word() {
	local IFS
	[[ $1 == +([![:space:]]) && " ${*:2} " == *[[:space:]]"$1"[[:space:]]* ]]
}
# isolated-functions.sh:633-662: eclass debug output goes to
# ${T}/eclass-debug.log (and ECLASS_DEBUG_OUTPUT).
debug-print() {
	[[ ${EBUILD_PHASE} = depend || ! -d ${T} || ${#} -eq 0 ]] && return 0
	if [[ ${ECLASS_DEBUG_OUTPUT} == on ]]; then
		printf 'debug: %s\n' "${@}" >&2
	elif [[ -n ${ECLASS_DEBUG_OUTPUT} ]]; then
		printf 'debug: %s\n' "${@}" >> "${ECLASS_DEBUG_OUTPUT}"
	fi
	if [[ -w ${T} ]]; then
		printf '%s\n' "${@}" >> "${T}/eclass-debug.log"
		chgrp "${PORTAGE_GRPNAME:-portage}" "${T}/eclass-debug.log"
		chmod g+w "${T}/eclass-debug.log"
	fi
}
debug-print-function() {
	debug-print "${1}: entering function, parameters: ${*:2}"
}
debug-print-section() {
	debug-print "now in section ${*}"
}
# phase-helpers.sh:288-330.
use_with() {
	if [[ -z "${1}" ]]; then
		echo "!!! use_with() called without a parameter." >&2
		echo "!!! use_with <USEFLAG> [<flagname> [value]]" >&2
		return 1
	fi
	local UW_SUFFIX
	if (( EAPI >= 4 )); then UW_SUFFIX=${3+=$3}; else UW_SUFFIX=${3:+=$3}; fi
	local UWORD=${2:-$1}
	if use ${1}; then
		echo "--with-${UWORD}${UW_SUFFIX}"
	else
		echo "--without-${UWORD}"
	fi
	return 0
}
use_enable() {
	if [[ -z "${1}" ]]; then
		echo "!!! use_enable() called without a parameter." >&2
		echo "!!! use_enable <USEFLAG> [<flagname> [value]]" >&2
		return 1
	fi
	local UE_SUFFIX
	if (( EAPI >= 4 )); then UE_SUFFIX=${3+=$3}; else UE_SUFFIX=${3:+=$3}; fi
	local UWORD=${2:-$1}
	if use ${1}; then
		echo "--enable-${UWORD}${UE_SUFFIX}"
	else
		echo "--disable-${UWORD}"
	fi
	return 0
}
# phase-helpers.sh:126-162.
insopts() {
	local IFS
	if has -s "$@"; then die "Never call insopts() with -s"; else export INSOPTIONS=$*; fi
}
diropts() {
	local IFS
	export DIROPTIONS=$*
}
exeopts() {
	local IFS
	if has -s "$@"; then die "Never call exeopts() with -s"; else export EXEOPTIONS=$*; fi
}
libopts() {
	local IFS
	if (( EAPI >= 7 )); then
		die "'${FUNCNAME}' has been banned for EAPI '${EAPI}'"
	elif has -s "$@"; then
		die "Never call libopts() with -s"
	else
		export LIBOPTIONS=$*
	fi
}
# phase-helpers.sh:965-974 (___eapi_has_get_libdir: EAPI 6 on).
if (( EAPI >= 6 )); then
	get_libdir() {
		local libdir_var="LIBDIR_${ABI}"
		local libdir="lib"
		[[ -n ${ABI} && -n ${!libdir_var} ]] && libdir=${!libdir_var}
		echo "${libdir}"
	}
	# phase-helpers.sh:1225-1236.
	in_iuse() {
		if [[ ! $1 ]]; then
			printf >&2 '!!! %s\n' \
				"in_iuse() called without a parameter." \
				"in_iuse <USEFLAG>"
			die "in_iuse() called without a parameter"
		fi
		contains_word "$1" "${IUSE_EFFECTIVE}"
	}
fi
if (( EAPI >= 9 )); then
	# phase-helpers.sh:1238-1253.
	pipestatus() {
		local status=( "${PIPESTATUS[@]}" )
		local s ret=0 verbose=""
		[[ ${1} == -v ]] && { verbose=1; shift; }
		[[ $# -ne 0 ]] && die "usage: pipestatus [-v]"
		for s in "${status[@]}"; do
			[[ ${s} -ne 0 ]] && ret=${s}
		done
		[[ ${verbose} ]] && echo "${status[@]}"
		return "${ret}"
	}
else
	# phase-helpers.sh:31-37 (___eapi_has_assert: EAPI 0 to 8).
	assert() {
		local x pipestatus=( "${PIPESTATUS[@]}" )
		for x in "${pipestatus[@]}"; do
			[[ ${x} -eq 0 ]] || die "$@"
		done
	}
fi
# phase-helpers.sh:853-959: has_version and best_version ask the emerge
# process (the ebuild IPC daemon's QueryCommand) through the FIFOs in
# ${PORTAGE_BUILDDIR}/.ipc.
___diverge_best_version_and_has_version_common() {
	local atom root root_arg ipc=${PORTAGE_BUILDDIR}/.ipc code stdout stderr
	case $1 in
		--host-root|-r|-d|-b)
			root_arg=$1
			shift ;;
	esac
	atom=$1
	shift
	[[ $# -gt 0 ]] && die "${FUNCNAME[1]}: unused argument(s): $*"
	case ${root_arg} in
		"") if (( EAPI >= 3 )); then
				root=${ROOT%/}/${EPREFIX#/}
			else
				root=${ROOT}
			fi ;;
		--host-root)
			if (( EAPI != 5 && EAPI != 6 )); then
				die "${FUNCNAME[1]}: option ${root_arg} is not supported with EAPI ${EAPI}"
			fi
			root=/${PORTAGE_OVERRIDE_EPREFIX#/} ;;
		-r|-d|-b)
			if (( EAPI < 7 )); then
				die "${FUNCNAME[1]}: option ${root_arg} is not supported with EAPI ${EAPI}"
			fi
			case ${root_arg} in
				-r) root=${ROOT%/}/${EPREFIX#/} ;;
				-d) root=${ESYSROOT:-/} ;;
				-b) root=/${PORTAGE_OVERRIDE_EPREFIX#/} ;;
			esac ;;
	esac
	[[ -p ${ipc}/in && -p ${ipc}/out ]] || \
		die "${FUNCNAME[1]}: no package database to query"
	printf '%s\0' "${FUNCNAME[1]}" "${root}" "${atom}" > "${ipc}/in" || \
		die "${FUNCNAME[1]}: could not send the query"
	{ IFS= read -r -d '' code; IFS= read -r -d '' stdout; IFS= read -r -d '' stderr; } \
		< "${ipc}/out"
	[[ -n ${stdout} ]] && printf '%s' "${stdout}"
	[[ -n ${stderr} ]] && printf '%s' "${stderr}" >&2
	case ${code} in
		0|1) return "${code}" ;;
		2) die "${FUNCNAME[1]}: invalid atom: ${atom}" ;;
		*) die "${FUNCNAME[1]}: unexpected ebuild-ipc exit code: ${code}" ;;
	esac
}
has_version() {
	___diverge_best_version_and_has_version_common "$@"
}
best_version() {
	___diverge_best_version_and_has_version_common "$@"
}
emake() { "${MAKE:-make}" ${MAKEOPTS} "$@"; }
unpack() {
	(( $# > 0 )) || die "unpack: too few arguments"
	[[ ${PWD} == "${WORKDIR}" || ${PWD} == "${WORKDIR}"/* ]] || \
		die "unpack: destination is outside WORKDIR"
	command -v tar >/dev/null 2>&1 || die "unpack: tar is unavailable"
	local f archive suffix entries verbose entry component prefix
	local -a components=()
	for f in "$@"; do
		# phase-helpers.sh's unpack names each archive as it starts on it.
		__vecho ">>> Unpacking '${f}' to ${PWD}"
		case ${f} in
			./*) archive=${f} ;;
			*/*)
				if (( EAPI >= 6 )); then
					archive=${f}
					[[ -z ${DISTDIR:-} || ${f} != "${DISTDIR%/}"/* ]] || \
						eqawarn "QA Notice: unpack called with redundant DISTDIR in path"
				elif [[ -n ${DISTDIR:-} && ${f} == "${DISTDIR%/}"/* ]]; then
					die "unpack: paths cannot begin with DISTDIR in EAPI ${EAPI}"
				elif [[ ${f} == /* ]]; then
					die "unpack: absolute paths are unavailable in EAPI ${EAPI}"
				else
					die "unpack: relative paths must begin with ./ in EAPI ${EAPI}"
				fi
				;;
			*) [[ -n ${DISTDIR:-} ]] || die "unpack: DISTDIR is unset"
				archive=${DISTDIR%/}/${f} ;;
		esac
		[[ -f ${archive} && -s ${archive} ]] || \
			die "unpack: ${f} does not exist or is not a non-empty regular file"
		suffix=${f}
		(( EAPI < 6 )) || suffix=${suffix,,}
		case ${suffix} in
			*.tar|*.tar.gz|*.tgz|*.tar.bz2|*.tbz2) ;;
			*.tar.xz|*.txz) (( EAPI >= 6 )) || continue ;;
			*) continue ;;
		esac
		entries=$(LC_ALL=C tar --list --file "${archive}") || die "unpack: invalid archive ${f}"
		while IFS= read -r entry; do
			[[ -n ${entry} ]] || continue
			entry=${entry#./}
			case /${entry}/ in
				/*/../*|/*/..//*|//*) die "unpack: unsafe archive path ${entry}" ;;
			esac
			[[ ${entry} != /* && ${entry} != .. && ${entry} != ../* && ${entry} != */.. ]] || \
				die "unpack: unsafe archive path ${entry}"
			IFS=/ read -r -a components <<< "${entry}"
			prefix=
			for component in "${components[@]}"; do
				[[ -n ${component} && ${component} != . ]] || continue
				prefix=${prefix:+${prefix}/}${component}
				[[ ! -L ${prefix} ]] || die "unpack: archive path traverses symlink ${prefix}"
			done
		done <<< "${entries}"
		verbose=$(LC_ALL=C tar --list --verbose --file "${archive}") || die "unpack: invalid archive ${f}"
		while IFS= read -r entry; do
			case ${entry:0:1} in
				l|h) die "unpack: archive links are not supported safely" ;;
			esac
		done <<< "${verbose}"
		tar --extract --file "${archive}" --no-same-owner --no-same-permissions || \
			die "unpack: failure unpacking ${f}"
	done
}
__eapply_patch() {
	local patch_file=$1 output
	shift
	[[ -f ${patch_file} && -s ${patch_file} ]] || die "eapply: invalid patch ${patch_file}"
	command -v patch >/dev/null 2>&1 || die "eapply: patch is unavailable"
	if ! output=$(LC_ALL=C patch -p1 -f -g0 --no-backup-if-mismatch "$@" < "${patch_file}" 2>&1); then
		printf '%s\n' "${output}" >&2
		die "eapply: patch failed: ${patch_file}"
	fi
}
eapply() {
	(( EAPI >= 6 )) || die "eapply is unavailable in EAPI ${EAPI}"
	local LC_COLLATE=C arg path f count
	local -a options=() operands=()
	while (( $# )); do
		arg=$1
		shift
		if [[ ${arg} == -- ]]; then
			operands+=( "$@" )
			break
		elif [[ ${arg} == -* ]]; then
			(( ${#operands[@]} == 0 )) || die "eapply: options must precede operands"
			options+=( "${arg}" )
		else
			operands+=( "${arg}" )
		fi
	done
	(( ${#operands[@]} > 0 )) || die "eapply: no operands were specified"
	for path in "${operands[@]}"; do
		if [[ -d ${path} ]]; then
			count=0
			for f in "${path}"/*; do
				[[ -e ${f} ]] || continue
				case ${f} in
					*.diff|*.patch) __eapply_patch "${f}" "${options[@]}"; count=$((count + 1)) ;;
				esac
			done
			(( count > 0 )) || die "eapply: no patch files in ${path}"
		else
			__eapply_patch "${path}" "${options[@]}"
		fi
	done
}
eapply_user() {
	(( EAPI >= 6 )) || die "eapply_user is unavailable in EAPI ${EAPI}"
	[[ ${EBUILD_PHASE:-} == prepare ]] || die "eapply_user called outside src_prepare"
	local tag=${T}/.portage_user_patches_applied
	[[ ! -L ${tag} && ! -d ${tag} ]] || die "eapply_user: unsafe applied marker"
	[[ ! -f ${tag} ]] || return 0
	: >> "${tag}" || die "eapply_user: cannot create applied marker"
	local configroot=${PORTAGE_CONFIGROOT:-${PORTAGE_BUILDDIR}/configroot}
	local basedir=${configroot%/}/etc/portage/patches
	local slot=${SLOT%%/*} d f name
	[[ -n ${slot} ]] || slot=0
	local -a dirs=(
		"${basedir}/${CATEGORY}/${PN}" "${basedir}/${CATEGORY}/${PN}:${slot}"
		"${basedir}/${CATEGORY}/${P}" "${basedir}/${CATEGORY}/${P}:${slot}"
		"${basedir}/${CATEGORY}/${P}-${PR}" "${basedir}/${CATEGORY}/${P}-${PR}:${slot}"
	)
	local -A patch_by=()
	for d in "${dirs[@]}"; do
		[[ ! -e ${d} && ! -L ${d} ]] && continue
		[[ -d ${d} && -r ${d} && -x ${d} ]] || die "eapply_user: unreadable patch directory ${d}"
		for f in "${d}"/*; do
			[[ -e ${f} || -L ${f} ]] || continue
			case ${f} in
				*.diff|*.patch)
					name=${f##*/}
					if [[ -f ${f} && -s ${f} ]]; then patch_by[${name}]=${f}; else unset 'patch_by['"${name}"']'; fi
					;;
			esac
		done
	done
	local -a names=()
	if (( ${#patch_by[@]} )); then
		mapfile -t names < <(printf '%s\n' "${!patch_by[@]}" | LC_ALL=C sort)
		for name in "${names[@]}"; do eapply -- "${patch_by[${name}]}"; done
	fi
}
econf() {
	# phase-helpers.sh:545 sets ECONF_SOURCE itself, so a saved environment
	# keeps it.
	: ${ECONF_SOURCE:=.}
	local source=${ECONF_SOURCE} prefix=${EPREFIX:-} conf_help arg
	[[ -e ${source}/configure ]] || die "econf: no configure script found"
	[[ -f ${source}/configure && -x ${source}/configure ]] || \
		die "econf: configure is not an executable regular file"
	conf_help=$("${source}/configure" --help 2>/dev/null || true)
	local -a args=( "--prefix=${prefix}/usr" ) optional=() extra=()
	[[ -z ${CBUILD:-} ]] || args+=( "--build=${CBUILD}" )
	args+=( "--host=${CHOST:-}" )
	[[ -z ${CTARGET:-} ]] || args+=( "--target=${CTARGET}" )
	args+=(
		"--mandir=${prefix}/usr/share/man"
		"--infodir=${prefix}/usr/share/info"
		"--datadir=${prefix}/usr/share"
		"--sysconfdir=${prefix}/etc"
		"--localstatedir=${prefix}/var/lib"
	)
	if (( EAPI >= 8 )) && [[ ${conf_help} == *--datarootdir* ]]; then
		optional+=( "--datarootdir=${prefix}/usr/share" )
	fi
	if (( EAPI >= 4 )) && [[ ${conf_help} == *--disable-dependency-tracking* ]]; then
		optional+=( --disable-dependency-tracking )
	fi
	if (( EAPI >= 5 )) && [[ ${conf_help} == *--disable-silent-rules* ]]; then
		optional+=( --disable-silent-rules )
	fi
	if (( EAPI >= 8 )) && [[ ${conf_help} == *--enable-shared* && ${conf_help} == *--enable-static* ]]; then
		optional+=( --disable-static )
	fi
	if (( EAPI >= 6 )); then
		[[ ${conf_help} != *--docdir* ]] || optional+=( "--docdir=${prefix}/usr/share/doc/${PF}" )
		[[ ${conf_help} != *--htmldir* ]] || optional+=( "--htmldir=${prefix}/usr/share/doc/${PF}/html" )
	fi
	if (( EAPI >= 7 )) && [[ ${conf_help} == *--with-sysroot* ]]; then
		optional+=( "--with-sysroot=${ESYSROOT:-/}" )
	fi
	local libdir= libdir_var= supplied_libdir= conf_prefix=${prefix}/usr
	if [[ -n ${ABI:-} && ${ABI} =~ ^[A-Za-z0-9_]+$ ]]; then
		libdir_var=LIBDIR_${ABI}
		libdir=${!libdir_var:-}
	fi
	for arg in "$@"; do
		case ${arg} in
			--libdir=*) supplied_libdir=1 ;;
			--exec-prefix=*|--prefix=*) conf_prefix=${arg#*=} ;;
		esac
	done
	if [[ -n ${libdir} && -z ${supplied_libdir} ]]; then
		conf_prefix=/${conf_prefix#/}
		libdir=/${libdir#/}
		optional+=( "--libdir=${conf_prefix%/}${libdir}" )
	fi
	if declare -p EXTRA_ECONF >/dev/null 2>&1; then
		if [[ ${EXTRA_ECONF@a} == *a* ]]; then
			extra+=( "${EXTRA_ECONF[@]}" )
		elif [[ -n ${EXTRA_ECONF} ]]; then
			read -r -a extra <<< "${EXTRA_ECONF}"
		fi
	fi
	args+=( "${optional[@]}" "$@" "${extra[@]}" )
	"${source}/configure" "${args[@]}" || die "econf failed"
}
__eapi0_src_unpack() {
	[[ -z ${A:-} ]] || unpack ${A}
}
__eapi0_pkg_nofetch() {
	[[ -z ${A:-} ]] && return 0
	elog "The following files cannot be fetched for ${PN}:"
	local file
	for file in ${A}; do elog "   ${file}"; done
}
__eapi2_src_configure() {
	[[ ! -x ${ECONF_SOURCE:-.}/configure ]] || econf
}
__eapi2_src_compile() {
	if [[ -f Makefile || -f GNUmakefile || -f makefile ]]; then
		emake || die "emake failed"
	fi
}
__eapi0_src_compile() {
	[[ ! -x ./configure ]] || econf
	__eapi2_src_compile
}
__eapi1_src_compile() {
	__eapi2_src_configure
	__eapi2_src_compile
}
__eapi0_src_test() {
	if emake check -n &>/dev/null; then
		emake check || die "make check failed"
	elif emake test -n &>/dev/null; then
		emake test || die "make test failed"
	fi
}
__eapi2_src_prepare() { :; }
__eapi6_src_prepare() {
	if [[ ${PATCHES@a} == *a* ]]; then
		(( ${#PATCHES[@]} == 0 )) || eapply "${PATCHES[@]}"
	elif [[ -n ${PATCHES:-} ]]; then
		eapply ${PATCHES}
	fi
	eapply_user
}
__eapi8_src_prepare() {
	if [[ ${PATCHES@a} == *a* ]]; then
		(( ${#PATCHES[@]} == 0 )) || eapply -- "${PATCHES[@]}"
	elif [[ -n ${PATCHES:-} ]]; then
		eapply -- ${PATCHES}
	fi
	eapply_user
}
__diverge_install_docs() {
	if ! declare -p DOCS &>/dev/null; then
		local doc
		for doc in README* ChangeLog AUTHORS NEWS TODO CHANGES THANKS BUGS FAQ CREDITS CHANGELOG; do
			[[ -s ${doc} ]] && dodoc "${doc}"
		done
	elif [[ ${DOCS@a} == *a* ]]; then
		(( ${#DOCS[@]} == 0 )) || dodoc "${DOCS[@]}"
	elif [[ -n ${DOCS} ]]; then
		dodoc ${DOCS}
	fi
	return 0
}
__eapi4_src_install() {
	if [[ -f Makefile || -f GNUmakefile || -f makefile ]]; then
		emake DESTDIR="${D}" install || die "emake install failed"
	fi
	__diverge_install_docs
}
__eapi6_src_install() {
	if [[ -f Makefile || -f GNUmakefile || -f makefile ]]; then
		emake DESTDIR="${D}" install || die "emake install failed"
	fi
	einstalldocs
}
__diverge_phase_funcs() {
	# phase-functions.sh __ebuild_phase_funcs (:916-1018), called after the
	# ebuild or the saved environment is sourced: default_* for this phase,
	# and the EAPI's default phase functions where none is declared.
	local eapi="$1" phase
	__DIVERGE_PHASE_FUNC="$2"
	for phase in src_compile pkg_config src_configure pkg_info src_install pkg_nofetch \
		pkg_postinst pkg_postrm pkg_preinst src_prepare pkg_prerm pkg_pretend pkg_setup \
		src_test src_unpack; do
		eval "default_${phase}() { die \"default_${phase}() is not supported in EAPI ${eapi} in phase ${__DIVERGE_PHASE_FUNC}\"; }"
	done
	default() { "default_${__DIVERGE_PHASE_FUNC}"; }
	case "${eapi}" in
		0|1)
			for phase in pkg_nofetch src_unpack src_test; do
				declare -F "${phase}" >/dev/null || eval "${phase}() { __eapi0_${phase}; }"
			done
			if ! declare -F src_compile >/dev/null; then
				if [[ ${eapi} == 0 ]]; then
					src_compile() { __eapi0_src_compile; }
				else
					src_compile() { __eapi1_src_compile; }
				fi
			fi
			;;
		*)
			[[ ${__DIVERGE_PHASE_FUNC} == pkg_nofetch ]] && default_pkg_nofetch() { __eapi0_pkg_nofetch; }
			[[ ${__DIVERGE_PHASE_FUNC} == src_unpack ]] && default_src_unpack() { __eapi0_src_unpack; }
			[[ ${__DIVERGE_PHASE_FUNC} == src_test ]] && default_src_test() { __eapi0_src_test; }
			[[ ${__DIVERGE_PHASE_FUNC} == src_prepare ]] && default_src_prepare() { __eapi2_src_prepare; }
			[[ ${__DIVERGE_PHASE_FUNC} == src_configure ]] && default_src_configure() { __eapi2_src_configure; }
			[[ ${__DIVERGE_PHASE_FUNC} == src_compile ]] && default_src_compile() { __eapi2_src_compile; }
			declare -F pkg_nofetch >/dev/null || pkg_nofetch() { default; }
			declare -F src_unpack >/dev/null || src_unpack() { default; }
			declare -F src_prepare >/dev/null || src_prepare() { default; }
			declare -F src_configure >/dev/null || src_configure() { default; }
			declare -F src_compile >/dev/null || src_compile() { default; }
			declare -F src_test >/dev/null || src_test() { default; }
			if [[ ${eapi} != [23] ]]; then
				[[ ${__DIVERGE_PHASE_FUNC} == src_install ]] && default_src_install() { __eapi4_src_install; }
				declare -F src_install >/dev/null || src_install() { default; }
			fi
			if [[ ${eapi} != [2-5] ]]; then
				[[ ${__DIVERGE_PHASE_FUNC} == src_prepare ]] && default_src_prepare() { __eapi6_src_prepare; }
				[[ ${__DIVERGE_PHASE_FUNC} == src_install ]] && default_src_install() { __eapi6_src_install; }
				declare -F src_prepare >/dev/null || src_prepare() { default; }
			fi
			if [[ ${eapi} != [2-7] ]]; then
				[[ ${__DIVERGE_PHASE_FUNC} == src_prepare ]] && default_src_prepare() { __eapi8_src_prepare; }
			fi
			;;
	esac
	return 0
}
"#;

/// A [`PhaseSpawner`] that runs a real ebuild's phase function with the bundled
/// install helpers sourced. The ebuild path comes from the phase environment's
/// `EBUILD` variable.
#[derive(Debug, Clone)]
pub struct EbuildSpawner {
    /// Extra base environment variables (e.g. `PATH`).
    base_env: BTreeMap<String, String>,
    eclass_locations: Vec<PathBuf>,
    process_control: Option<ProcessGroupControl>,
    /// Answers the phases' has_version and best_version.
    #[cfg(unix)]
    queries: Option<std::sync::Arc<dyn super::phase_query::PhaseQueries>>,
}

#[cfg(unix)]
#[derive(Debug)]
struct FdPipe {
    child_fd: RawFd,
    source: OwnedFd,
}

#[cfg(not(unix))]
#[derive(Debug)]
struct FdPipe;

#[derive(Debug, Clone, Copy)]
struct IsolationRequest {
    network: bool,
    network_proxy: bool,
    pid: bool,
    ipc: bool,
}

#[derive(Debug, Clone, Copy)]
struct PrivilegeDrop {
    uid: u32,
    gid: u32,
}

#[derive(Debug, Clone, Copy)]
struct ExecutionRequest {
    isolation: Option<IsolationRequest>,
    privilege: Option<PrivilegeDrop>,
    fakeroot: bool,
}

#[derive(Debug)]
struct FakerootWrapper {
    executable: PathBuf,
    state_file: Option<PathBuf>,
}

impl ExecutionRequest {
    fn from_env(phase: Phase, env: &BTreeMap<String, String>) -> Result<Self, String> {
        let mut requested = false;
        let mut network = false;
        let mut network_proxy = false;
        let mut pid = false;
        let mut ipc = false;
        let mut userpriv = false;
        let mut fakeroot = false;
        for feature in env
            .get("FEATURES")
            .into_iter()
            .flat_map(|features| features.split_whitespace())
        {
            match feature {
                "sandbox" | "mount-sandbox" | "usersandbox" => requested = true,
                "network-sandbox" => {
                    requested = true;
                    network = true;
                }
                "network-sandbox-proxy" => network_proxy = true,
                "pid-sandbox" => {
                    requested = true;
                    pid = true;
                }
                "ipc-sandbox" => {
                    requested = true;
                    ipc = true;
                }
                "userpriv" => userpriv = true,
                "unprivileged" => {}
                "fakeroot" => fakeroot = true,
                "sesandbox" => {
                    return Err(format!(
                        "requested ebuild isolation capability '{feature}' is unavailable: no safe runcon policy is configured"
                    ));
                }
                _ => {}
            }
        }

        let privilege = if userpriv
            && phase_uses_userpriv(phase)
            && !env_has_token(env, "PORTAGE_RESTRICT", "userpriv")
        {
            PrivilegeDrop::from_env(env)?
        } else {
            None
        };
        #[cfg(unix)]
        let fakeroot = fakeroot
            && matches!(phase, Phase::SrcInstall | Phase::InstPrep | Phase::Package)
            && effective_ids().0 != 0;
        #[cfg(not(unix))]
        let fakeroot =
            if fakeroot && matches!(phase, Phase::SrcInstall | Phase::InstPrep | Phase::Package) {
                return Err("FEATURES=fakeroot requires Unix process support".to_string());
            } else {
                false
            };

        Ok(Self {
            isolation: requested.then_some(IsolationRequest {
                network: network && !phase_has_unrestricted_network(phase, env),
                network_proxy,
                pid,
                ipc,
            }),
            privilege,
            fakeroot,
        })
    }
}

impl PrivilegeDrop {
    fn from_env(env: &BTreeMap<String, String>) -> Result<Option<Self>, String> {
        let uid = parse_numeric_id(env, "PORTAGE_BUILD_UID")?;
        let gid = parse_numeric_id(env, "PORTAGE_BUILD_GID")?;
        #[cfg(not(unix))]
        return Err(format!(
            "FEATURES=userpriv cannot switch to uid {uid} gid {gid} on this platform"
        ));
        #[cfg(unix)]
        {
            let (current_uid, current_gid) = effective_ids();
            if uid == current_uid && gid == current_gid && current_uid != 0 {
                return Ok(None);
            }
            if current_uid != 0 {
                return Err(format!(
                    "FEATURES=userpriv cannot change uid {current_uid} gid {current_gid} to uid {uid} gid {gid} without root privileges"
                ));
            }
            Ok(Some(Self { uid, gid }))
        }
    }
}

fn parse_numeric_id(env: &BTreeMap<String, String>, key: &str) -> Result<u32, String> {
    let value = env
        .get(key)
        .ok_or_else(|| format!("FEATURES=userpriv requires numeric {key}"))?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "FEATURES=userpriv requires numeric {key}, got {value:?}"
        ));
    }
    value
        .parse()
        .map_err(|_| format!("FEATURES=userpriv {key} is outside the supported uid/gid range"))
}

#[cfg(unix)]
fn effective_ids() -> (u32, u32) {
    unsafe extern "C" {
        fn geteuid() -> u32;
        fn getegid() -> u32;
    }

    // SAFETY: geteuid/getegid have no arguments and no failure mode.
    unsafe { (geteuid(), getegid()) }
}

#[cfg(unix)]
fn configure_privilege_drop(command: &mut Command, privilege: Option<PrivilegeDrop>) {
    if let Some(privilege) = privilege {
        // CommandExt clears supplementary groups before applying gid and uid.
        command.gid(privilege.gid).uid(privilege.uid);
    }
}

#[cfg(not(unix))]
fn configure_privilege_drop(_command: &mut Command, _privilege: Option<PrivilegeDrop>) {}

#[cfg(unix)]
fn grant_proxy_access(
    proxy: &Socks5ProxyManager,
    privilege: Option<PrivilegeDrop>,
) -> io::Result<()> {
    let Some(privilege) = privilege else {
        return Ok(());
    };
    let socket_dir = proxy
        .socket_path()
        .parent()
        .ok_or_else(|| io::Error::other("SOCKS5 proxy socket has no parent"))?;
    std::os::unix::fs::chown(socket_dir, Some(privilege.uid), Some(privilege.gid))?;
    std::os::unix::fs::chown(
        proxy.socket_path(),
        Some(privilege.uid),
        Some(privilege.gid),
    )
}

#[cfg(not(unix))]
fn grant_proxy_access(
    _proxy: &Socks5ProxyManager,
    privilege: Option<PrivilegeDrop>,
) -> io::Result<()> {
    if privilege.is_some() {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "SOCKS5 proxy privilege transfer requires Unix",
        ))
    } else {
        Ok(())
    }
}

fn phase_uses_userpriv(phase: Phase) -> bool {
    matches!(
        phase,
        Phase::Depend
            | Phase::SrcUnpack
            | Phase::SrcPrepare
            | Phase::SrcConfigure
            | Phase::SrcCompile
            | Phase::SrcTest
    )
}

/// doebuild._prepare_workdir's choice of the build log (PORTAGE_LOG_FILE),
/// with what it creates on the way: PORT_LOGDIR (ensure_dirs, mode 02770
/// when new), `${PORTAGE_BUILDDIR}/.logid`, the split-log subdirectory
/// (_ensure_log_subdirs) and the `${T}/build.log` symlink to a log kept in
/// PORT_LOGDIR (bug #412865). See [`build_log_location`] for the rule.
pub fn prepare_build_log_file(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    build_log_location(env, true)
}

/// The build log a package's phases wrote, looked up from its phase
/// environment by the same rule without creating anything, as
/// Scheduler._locate_failure_log reads the failed package's
/// PORTAGE_LOG_FILE after the build.
pub fn build_log_file(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    build_log_location(env, false)
}

/// doebuild._prepare_workdir:
///
/// ```python
/// compress_log_ext = ""
/// if "compress-build-logs" in mysettings.features:
///     compress_log_ext = ".gz"
/// logdir_subdir_ok = False
/// if "PORT_LOGDIR" in mysettings and os.access(mysettings["PORT_LOGDIR"], os.W_OK):
///     logdir = normalize_path(mysettings["PORT_LOGDIR"])
///     logid_path = os.path.join(mysettings["PORTAGE_BUILDDIR"], ".logid")
///     if not os.path.exists(logid_path):
///         open(_unicode_encode(logid_path), "w").close()
///     logid_time = time.strftime("%Y%m%d-%H%M%S", time.gmtime(os.stat(logid_path).st_mtime))
///     if "split-log" in mysettings.features:
///         log_subdir = os.path.join(logdir, "build", mysettings["CATEGORY"])
///         mysettings["PORTAGE_LOG_FILE"] = os.path.join(
///             log_subdir, f"{mysettings['PF']}:{logid_time}.log{compress_log_ext}")
///     else:
///         log_subdir = logdir
///         mysettings["PORTAGE_LOG_FILE"] = os.path.join(
///             logdir, f"{mysettings['CATEGORY']}:{mysettings['PF']}:{logid_time}.log{compress_log_ext}")
///     if log_subdir is logdir:
///         logdir_subdir_ok = True
///     else:
///         _ensure_log_subdirs(logdir, log_subdir) ...
///         if os.access(log_subdir, os.W_OK):
///             logdir_subdir_ok = True
/// tmpdir_log_path = os.path.join(mysettings["T"], f"build.log{compress_log_ext}")
/// if not logdir_subdir_ok:
///     mysettings["PORTAGE_LOG_FILE"] = tmpdir_log_path
/// else:
///     # Create a symlink from tmpdir_log_path to PORTAGE_LOG_FILE, as
///     # requested in bug #412865.
/// ```
///
/// An empty PORT_LOGDIR is dropped first (`if not mysettings.get("PORT_LOGDIR")`).
/// A PORTAGE_LOG_FILE the caller already set is the outcome of that choice
/// (the executor's callers and tests pass it), kept with the compression
/// suffix.
fn build_log_location(env: &BTreeMap<String, String>, create: bool) -> Option<PathBuf> {
    let compress_ext = if env_has_token(env, "FEATURES", "compress-build-logs") {
        ".gz"
    } else {
        ""
    };
    if let Some(explicit) = env.get("PORTAGE_LOG_FILE").filter(|path| !path.is_empty()) {
        let mut path = PathBuf::from(explicit);
        if !compress_ext.is_empty() && path.extension() != Some(OsStr::new("gz")) {
            path.as_mut_os_string().push(compress_ext);
        }
        return Some(path);
    }
    let tmpdir_log_path = Path::new(env.get("T")?).join(format!("build.log{compress_ext}"));
    let Some(logdir) = env
        .get("PORT_LOGDIR")
        .filter(|logdir| !logdir.is_empty())
        .map(PathBuf::from)
    else {
        return Some(tmpdir_log_path);
    };
    if create && !logdir.exists() && std::fs::create_dir_all(&logdir).is_ok() {
        use std::os::unix::fs::PermissionsExt;
        // apply_secpass_permissions(..., mode=0o2770) on a new PORT_LOGDIR;
        // a failure is only reported, never fatal.
        if let Err(error) =
            std::fs::set_permissions(&logdir, std::fs::Permissions::from_mode(0o2770))
        {
            eprintln!("!!! {}: {error}", logdir.display());
        }
    }
    if !crate::util::writable_by_this_process(&logdir) {
        return Some(tmpdir_log_path);
    }
    let logid_path = Path::new(env.get("PORTAGE_BUILDDIR")?).join(".logid");
    if create && !logid_path.exists() && File::create(&logid_path).is_err() {
        return Some(tmpdir_log_path);
    }
    let Some(logid_mtime) = std::fs::metadata(&logid_path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
    else {
        return Some(tmpdir_log_path);
    };
    let logid_time = gmtime_stamp(logid_mtime.as_secs());
    let (category, pf) = (env.get("CATEGORY")?, env.get("PF")?);
    let (log_subdir, log_file) = if env_has_token(env, "FEATURES", "split-log") {
        let log_subdir = logdir.join("build").join(category);
        let log_file = log_subdir.join(format!("{pf}:{logid_time}.log{compress_ext}"));
        (log_subdir, log_file)
    } else {
        let log_file = logdir.join(format!("{category}:{pf}:{logid_time}.log{compress_ext}"));
        (logdir.clone(), log_file)
    };
    if log_subdir != logdir {
        if create && std::fs::create_dir_all(&log_subdir).is_err() {
            return Some(tmpdir_log_path);
        }
        if !crate::util::writable_by_this_process(&log_subdir) {
            return Some(tmpdir_log_path);
        }
    }
    if create && std::fs::read_link(&tmpdir_log_path).ok().as_deref() != Some(log_file.as_path()) {
        // os.unlink(tmpdir_log_path) (OSError ignored), then os.symlink.
        if let Err(error) = std::fs::remove_file(&tmpdir_log_path)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("!!! {}: {error}", tmpdir_log_path.display());
        }
        if let Err(error) = std::os::unix::fs::symlink(&log_file, &tmpdir_log_path) {
            eprintln!("!!! {}: {error}", tmpdir_log_path.display());
        }
    }
    Some(log_file)
}

/// `time.strftime("%Y%m%d-%H%M%S", time.gmtime(seconds))`.
fn gmtime_stamp(seconds: u64) -> String {
    let days = seconds / 86_400;
    let rest = seconds % 86_400;
    // Days since 1970-01-01 to a proleptic Gregorian civil date.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

fn env_has_token(env: &BTreeMap<String, String>, key: &str, expected: &str) -> bool {
    env.get(key)
        .is_some_and(|value| value.split_whitespace().any(|token| token == expected))
}

fn phase_has_unrestricted_network(phase: Phase, env: &BTreeMap<String, String>) -> bool {
    matches!(
        phase,
        Phase::Fetch
            | Phase::PkgPretend
            | Phase::PkgSetup
            | Phase::PkgNofetch
            | Phase::PkgPreinst
            | Phase::PkgPostinst
            | Phase::PkgPrerm
            | Phase::PkgPostrm
            | Phase::PkgConfig
            | Phase::PkgInfo
    ) || (phase == Phase::SrcUnpack && env_has_token(env, "PORTAGE_PROPERTIES", "live"))
        || (phase == Phase::SrcTest && env_has_token(env, "PORTAGE_PROPERTIES", "test_network"))
        || env_has_token(env, "PORTAGE_RESTRICT", "network-sandbox")
}

#[cfg(unix)]
fn prepare_fd_pipes<'fd>(
    fd_pipes: impl IntoIterator<Item = (RawFd, BorrowedFd<'fd>)>,
) -> Result<Vec<FdPipe>, String> {
    let mut mappings = BTreeMap::new();
    for (child_fd, source) in fd_pipes {
        if child_fd < 0 {
            return Err(format!("invalid child file descriptor {child_fd}"));
        }
        if mappings.insert(child_fd, source.as_raw_fd()).is_some() {
            return Err(format!("duplicate child file descriptor {child_fd}"));
        }
    }
    let minimum = mappings
        .last_key_value()
        .map_or(3, |(&child_fd, _)| child_fd.saturating_add(1).max(3));

    mappings
        .into_iter()
        .map(|(child_fd, source)| {
            duplicate_fd(source, minimum).map(|source| FdPipe { child_fd, source })
        })
        .collect()
}

#[cfg(unix)]
fn duplicate_fd(source: RawFd, minimum: RawFd) -> Result<OwnedFd, String> {
    const F_DUPFD: i32 = 0;
    const F_SETFD: i32 = 2;
    const FD_CLOEXEC: i32 = 1;

    unsafe extern "C" {
        #[link_name = "fcntl"]
        fn libc_fcntl(fd: i32, command: i32, ...) -> i32;
    }

    // SAFETY: `source` comes from BorrowedFd, and F_DUPFD returns a new owned fd.
    let duplicated = unsafe { libc_fcntl(source, F_DUPFD, minimum) };
    if duplicated < 0 {
        return Err(format!(
            "could not duplicate fd {source}: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: ownership of the successful F_DUPFD result transfers here.
    let owned = unsafe { OwnedFd::from_raw_fd(duplicated) };
    // SAFETY: the owned descriptor is valid; CLOEXEC closes only this temporary
    // copy after pre_exec has duplicated it to the requested child descriptor.
    if unsafe { libc_fcntl(owned.as_raw_fd(), F_SETFD, FD_CLOEXEC) } < 0 {
        return Err(format!(
            "could not mark duplicated fd close-on-exec: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(owned)
}

#[cfg(unix)]
fn configure_fd_pipes(command: &mut Command, fd_pipes: Vec<FdPipe>) {
    unsafe extern "C" {
        #[link_name = "dup2"]
        fn libc_dup2(source: i32, destination: i32) -> i32;
    }

    // SAFETY: the closure calls only dup2 and constructs an io::Error from
    // errno. Sources are owned by the closure and destinations were validated.
    unsafe {
        command.pre_exec(move || {
            for pipe in &fd_pipes {
                if libc_dup2(pipe.source.as_raw_fd(), pipe.child_fd) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

impl Default for EbuildSpawner {
    fn default() -> Self {
        Self::new()
    }
}

impl EbuildSpawner {
    pub fn new() -> Self {
        Self {
            base_env: super::phase::minimal_base_env(),
            eclass_locations: Vec::new(),
            process_control: None,
            #[cfg(unix)]
            queries: None,
        }
    }

    /// Answers the phases' has_version and best_version from `queries`.
    #[cfg(unix)]
    pub fn with_queries(
        mut self,
        queries: std::sync::Arc<dyn super::phase_query::PhaseQueries>,
    ) -> Self {
        self.queries = Some(queries);
        self
    }

    /// Adds repository roots searched by `inherit` in the supplied order.
    pub fn with_eclass_locations<I, P>(mut self, locations: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.eclass_locations = locations.into_iter().map(Into::into).collect();
        self
    }

    /// Adds or overrides one trusted base environment variable.
    pub fn with_base_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.base_env.insert(key.into(), value.into());
        self
    }

    /// Uses the scheduler-owned process-group slot for phase commands.
    pub fn with_process_control(mut self, control: ProcessGroupControl) -> Self {
        self.process_control = Some(control);
        self
    }

    /// Runs one phase with explicit parent-to-child file descriptor mappings.
    /// Each tuple is `(child_fd, parent_fd)`; values are duplicated directly in
    /// the child before exec and are never interpolated into shell source.
    #[cfg(unix)]
    pub fn run_phase_with_fd_pipes<'fd>(
        &mut self,
        phase: Phase,
        env: &BTreeMap<String, String>,
        fd_pipes: impl IntoIterator<Item = (RawFd, BorrowedFd<'fd>)>,
    ) -> PhaseOutcome {
        match prepare_fd_pipes(fd_pipes) {
            Ok(fd_pipes) => self.run_phase_inner(phase, env, fd_pipes),
            Err(error) => PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(error),
            },
        }
    }

    /// The ebuild file path for a phase environment (`EBUILD`).
    fn ebuild_path(env: &BTreeMap<String, String>) -> Option<PathBuf> {
        let path = env.get("EBUILD").map(PathBuf::from)?;
        if path.is_dir() {
            return env.get("PF").map(|pf| path.join(format!("{pf}.ebuild")));
        }
        Some(path)
    }

    fn create_phase_dirs(phase: Phase, env: &BTreeMap<String, String>) -> Result<PathBuf, String> {
        let create_image = (phase == Phase::SrcInstall).then_some("D");
        // prepare_build_dirs.py:102 creates HOME with PKG_LOGDIR and T.
        for key in ["PORTAGE_BUILDDIR", "WORKDIR", "T", "HOME"]
            .into_iter()
            .chain(create_image)
        {
            let path = env
                .get(key)
                .map(PathBuf::from)
                .ok_or_else(|| format!("no {key} in phase environment"))?;
            std::fs::create_dir_all(&path)
                .map_err(|error| format!("could not create {key}={}: {error}", path.display()))?;
        }
        let build_dir = std::fs::canonicalize(
            env.get("PORTAGE_BUILDDIR")
                .ok_or_else(|| "no PORTAGE_BUILDDIR in phase environment".to_string())?,
        )
        .map_err(|error| format!("could not resolve PORTAGE_BUILDDIR: {error}"))?;
        if build_dir == Path::new("/") {
            return Err("refusing to use / as PORTAGE_BUILDDIR".to_string());
        }
        // EbuildPhase._async_start for every phase with a build dir
        // (EbuildPhase.py:161-175). It also ensures PORTAGE_BUILDDIR/empty,
        // where ebuild.sh starts and which _post_phase_emptydir_cleanup
        // removes.
        if !matches!(phase, Phase::Clean | Phase::Depend) {
            // A phase that really runs (its `.<phase>ed` file is absent)
            // first drops stale elog messages from a previous run
            // (EbuildPhase.py:164-174).
            let name = phase
                .func_name()
                .trim_start_matches("pkg_")
                .trim_start_matches("src_");
            let completed = build_dir.join(format!(".{}ed", name.trim_end_matches('e')));
            if !completed.exists()
                && let Some(temp) = env.get("T")
            {
                let _ = std::fs::remove_file(Path::new(temp).join("logging").join(name));
            }
            let empty = build_dir.join("empty");
            std::fs::create_dir_all(&empty)
                .map_err(|error| format!("could not create {}: {error}", empty.display()))?;
        }
        let validate_image =
            matches!(phase, Phase::SrcInstall | Phase::InstPrep | Phase::Package).then_some("D");
        for key in ["WORKDIR", "T"].into_iter().chain(validate_image) {
            let path = std::fs::canonicalize(
                env.get(key)
                    .ok_or_else(|| format!("no {key} in phase environment"))?,
            )
            .map_err(|error| format!("could not resolve {key}: {error}"))?;
            if !path.starts_with(&build_dir) {
                return Err(format!(
                    "{key}={} escapes PORTAGE_BUILDDIR={}",
                    path.display(),
                    build_dir.display()
                ));
            }
        }
        Ok(build_dir)
    }

    fn prepare_exit_file(
        env: &BTreeMap<String, String>,
        build_dir: &Path,
        privilege: Option<PrivilegeDrop>,
    ) -> Result<PathBuf, String> {
        let path = env
            .get("PORTAGE_EBUILD_EXIT_FILE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| build_dir.join(".exit_status"));
        let path = if path.is_absolute() {
            path
        } else {
            build_dir.join(path)
        };
        let parent = path
            .parent()
            .ok_or_else(|| "PORTAGE_EBUILD_EXIT_FILE has no parent".to_string())?;
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "could not create ebuild exit-status directory {}: {error}",
                parent.display()
            )
        })?;
        let parent = std::fs::canonicalize(parent)
            .map_err(|error| format!("could not resolve ebuild exit-status directory: {error}"))?;
        if !parent.starts_with(build_dir) {
            return Err(format!(
                "PORTAGE_EBUILD_EXIT_FILE={} escapes PORTAGE_BUILDDIR={}",
                path.display(),
                build_dir.display()
            ));
        }
        Self::initialize_control_file(&path, privilege, "ebuild exit-status")?;
        Ok(path)
    }

    /// Writes the phase driver to `<PORTAGE_BUILDDIR>/.diverge/ebuild.sh`
    /// (world-readable, so a userpriv phase can read it) and returns its path.
    fn write_driver_script(build_dir: &Path, script: &str) -> Result<PathBuf, String> {
        let directory = build_dir.join(".diverge");
        match std::fs::symlink_metadata(&directory) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(format!(
                    "phase driver directory is not a directory: {}",
                    directory.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir(&directory).map_err(|error| {
                    format!(
                        "could not create phase driver directory {}: {error}",
                        directory.display()
                    )
                })?;
            }
            Err(error) => {
                return Err(format!(
                    "could not inspect phase driver directory {}: {error}",
                    directory.display()
                ));
            }
        }
        let path = directory.join("ebuild.sh");
        Self::remove_control_file(&path, "phase driver")?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| {
                format!("could not create phase driver {}: {error}", path.display())
            })?;
        file.write_all(script.as_bytes())
            .map_err(|error| format!("could not write phase driver {}: {error}", path.display()))?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for (target, mode) in [(&directory, 0o755), (&path, 0o644)] {
                std::fs::set_permissions(target, std::fs::Permissions::from_mode(mode)).map_err(
                    |error| format!("could not set permissions on {}: {error}", target.display()),
                )?;
            }
        }
        Self::write_install_qa_checks(&directory)?;
        Ok(path)
    }

    /// Writes [`INSTALL_QA_CHECKS`] to `<driver directory>/install-qa-check.d`
    /// (world-readable), where the driver's install_qa_check sources them.
    fn write_install_qa_checks(driver_directory: &Path) -> Result<(), String> {
        let directory = driver_directory.join("install-qa-check.d");
        match std::fs::symlink_metadata(&directory) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(format!(
                    "install QA check directory is not a directory: {}",
                    directory.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir(&directory).map_err(|error| {
                    format!(
                        "could not create install QA check directory {}: {error}",
                        directory.display()
                    )
                })?;
            }
            Err(error) => {
                return Err(format!(
                    "could not inspect install QA check directory {}: {error}",
                    directory.display()
                ));
            }
        }
        for (name, text) in INSTALL_QA_CHECKS {
            let path = directory.join(name);
            Self::remove_control_file(&path, "install QA check")?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|error| {
                    format!(
                        "could not create install QA check {}: {error}",
                        path.display()
                    )
                })?;
            file.write_all(text.as_bytes()).map_err(|error| {
                format!(
                    "could not write install QA check {}: {error}",
                    path.display()
                )
            })?;
            drop(file);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).map_err(
                    |error| format!("could not set permissions on {}: {error}", path.display()),
                )?;
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).map_err(
                |error| {
                    format!(
                        "could not set permissions on {}: {error}",
                        directory.display()
                    )
                },
            )?;
        }
        Ok(())
    }

    /// Creates the empty `<PORTAGE_BUILDDIR>/.diverge_post_phase` file. The
    /// driver writes a phase's name into it while that phase's post-phase
    /// commands run and empties it when they succeed, so after a failed phase
    /// it names the post phase that failed (see [`failed_post_phase`]).
    fn prepare_post_phase_file(
        build_dir: &Path,
        privilege: Option<PrivilegeDrop>,
    ) -> Result<PathBuf, String> {
        let path = build_dir.join(POST_PHASE_FILE);
        Self::initialize_control_file(&path, privilege, "post-phase")?;
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .map_err(|error| {
                format!(
                    "could not reset post-phase file {}: {error}",
                    path.display()
                )
            })?;
        Ok(path)
    }

    fn prepare_death_hook_file(
        build_dir: &Path,
        privilege: Option<PrivilegeDrop>,
    ) -> Result<PathBuf, String> {
        let path = build_dir.join(".die_hooks");
        Self::initialize_control_file(&path, privilege, "ebuild death-hook")?;
        Ok(path)
    }

    fn initialize_control_file(
        path: &Path,
        privilege: Option<PrivilegeDrop>,
        label: &str,
    ) -> Result<(), String> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => {
                return Err(format!("{label} path is a directory: {}", path.display()));
            }
            Ok(_) => std::fs::remove_file(path).map_err(|error| {
                format!("could not reset {label} file {}: {error}", path.display())
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not inspect {label} file {}: {error}",
                    path.display()
                ));
            }
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| {
                format!("could not create {label} file {}: {error}", path.display())
            })?;
        file.write_all(b"pending").map_err(|error| {
            format!(
                "could not initialize {label} file {}: {error}",
                path.display()
            )
        })?;
        drop(file);
        #[cfg(unix)]
        if let Some(privilege) = privilege {
            std::os::unix::fs::chown(path, Some(privilege.uid), Some(privilege.gid)).map_err(
                |error| {
                    format!(
                        "could not grant userpriv access to {label} file {}: {error}",
                        path.display()
                    )
                },
            )?;
        }
        #[cfg(not(unix))]
        let _ = privilege;
        Ok(())
    }

    fn remove_control_file(path: &Path, label: &str) -> Result<(), String> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "could not remove {label} {}: {error}",
                path.display()
            )),
        }
    }

    fn effective_path<'a>(&'a self, env: &'a BTreeMap<String, String>) -> &'a str {
        env.get("PATH")
            .or_else(|| self.base_env.get("PATH"))
            .map(String::as_str)
            .unwrap_or_default()
    }

    fn phase_working_dir(phase: Phase, env: &BTreeMap<String, String>) -> PathBuf {
        if phase == Phase::SrcUnpack {
            return env.get("WORKDIR").map_or_else(PathBuf::new, PathBuf::from);
        }
        if matches!(
            phase,
            Phase::SrcPrepare
                | Phase::SrcConfigure
                | Phase::SrcCompile
                | Phase::SrcTest
                | Phase::SrcInstall
        ) && env
            .get("S")
            .is_some_and(|source| Path::new(source).is_dir())
        {
            return PathBuf::from(&env["S"]);
        }
        env.get("WORKDIR").map_or_else(PathBuf::new, PathBuf::from)
    }

    fn find_executable(command: &str, path: &str, cwd: &Path) -> Option<PathBuf> {
        let is_executable = |candidate: &Path| {
            let Ok(metadata) = std::fs::metadata(candidate) else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                metadata.is_file()
            }
        };
        if command.contains('/') {
            let candidate = PathBuf::from(command);
            let candidate = if candidate.is_absolute() {
                candidate
            } else {
                cwd.join(candidate)
            };
            return is_executable(&candidate).then_some(candidate);
        }
        std::env::split_paths(path).find_map(|directory| {
            let candidate = if directory.is_absolute() {
                directory.join(command)
            } else {
                cwd.join(directory).join(command)
            };
            is_executable(&candidate).then_some(candidate)
        })
    }

    fn require_tool(
        label: &str,
        value: &str,
        path: &str,
        cwd: &Path,
        phase: Phase,
    ) -> Result<PathBuf, String> {
        let argv = shell_words::split(value)
            .map_err(|error| format!("invalid {label} command {value:?}: {error}"))?;
        let command = argv
            .first()
            .ok_or_else(|| format!("empty {label} command for {}", phase.func_name()))?;
        Self::find_executable(command, path, cwd).ok_or_else(|| {
            format!(
                "required tool {label}={value:?} for {} is unavailable",
                phase.func_name()
            )
        })
    }

    /// Checks that the phase's fixed tools exist before spawning it. The
    /// toolchain itself (CC, CXX, AR, LD, MAKE, STRIP) is left to the ebuild,
    /// its eclasses and the helpers, which pick it from ${CHOST} and the
    /// environment as Portage's do (toolchain-funcs.eclass, estrip's
    /// name_of): config.environ() sets none of them.
    fn validate_toolchain(
        &self,
        phase: Phase,
        env: &BTreeMap<String, String>,
    ) -> Result<PathBuf, String> {
        let path = self.effective_path(env).to_string();
        let cwd = Self::phase_working_dir(phase, env);
        let bash = Self::require_tool("bash", "bash", &path, &cwd, phase)?;
        match phase {
            Phase::SrcInstall => {
                for tool in [
                    "install", "mkdir", "cp", "ln", "rm", "chmod", "find", "stat", "readlink",
                ] {
                    Self::require_tool(tool, tool, &path, &cwd, phase)?;
                }
            }
            Phase::Depend => {
                Self::require_tool("mkdir", "mkdir", &path, &cwd, phase)?;
            }
            Phase::InstPrep | Phase::Package => {
                for tool in ["mkdir", "ln", "rm", "find", "stat", "readlink"] {
                    Self::require_tool(tool, tool, &path, &cwd, phase)?;
                }
            }
            _ => {}
        }
        if matches!(phase, Phase::SrcInstall | Phase::InstPrep | Phase::Package)
            && env
                .get("PORTAGE_COMPRESS")
                .is_some_and(|value| !value.is_empty())
        {
            Self::require_tool(
                "PORTAGE_COMPRESS",
                &env["PORTAGE_COMPRESS"],
                &path,
                &cwd,
                phase,
            )?;
        }
        if env_has_token(env, "FEATURES", "compress-build-logs")
            || env
                .get("PORTAGE_LOG_FILE")
                .is_some_and(|log| Path::new(log).extension() == Some(OsStr::new("gz")))
        {
            Self::require_tool("gzip", "gzip", &path, &cwd, phase)?;
        }
        Ok(bash)
    }

    #[cfg(unix)]
    fn prepare_fakeroot(
        &self,
        phase: Phase,
        env: &BTreeMap<String, String>,
    ) -> Result<FakerootWrapper, String> {
        let path = self.effective_path(env);
        let cwd = Self::phase_working_dir(phase, env);
        let executable = Self::require_tool("fakeroot", "fakeroot", path, &cwd, phase)?;
        let mut probe_env = self.base_env.clone();
        probe_env.extend(env.clone());
        let probe = crate::runtime::block_on(
            SpawnCommand::new(&executable)
                .arg("--help")
                .env_clear()
                .envs(&probe_env)
                .env("LC_ALL", "C")
                .communicate(&[], StderrMode::Merged, FAKEROOT_PROBE_TIMEOUT),
        )
        .map_err(|error| format!("could not validate fakeroot: {error}"))?;
        if !probe.status.success() {
            let detail = String::from_utf8_lossy(
                &probe.stdout[..probe.stdout.len().min(MAX_BASH_SYNTAX_DIAGNOSTIC_BYTES)],
            );
            return Err(format!(
                "fakeroot --help failed with status {}: {}",
                probe
                    .status
                    .return_code()
                    .map_or_else(|| "unknown".to_string(), |code| code.to_string()),
                detail.trim()
            ));
        }
        let help = String::from_utf8_lossy(&probe.stdout);
        let state_file = (help.contains("-i file") && help.contains("-s file"))
            .then(|| Self::prepare_fakeroot_state(env))
            .transpose()?;
        Ok(FakerootWrapper {
            executable,
            state_file,
        })
    }

    #[cfg(not(unix))]
    fn prepare_fakeroot(
        &self,
        _phase: Phase,
        _env: &BTreeMap<String, String>,
    ) -> Result<FakerootWrapper, String> {
        Err("FEATURES=fakeroot requires Unix process support".to_string())
    }

    #[cfg(unix)]
    fn prepare_fakeroot_state(env: &BTreeMap<String, String>) -> Result<PathBuf, String> {
        let supplied_temp = env
            .get("T")
            .map(PathBuf::from)
            .ok_or_else(|| "no T in phase environment".to_string())?;
        let temp_dir = std::fs::canonicalize(&supplied_temp)
            .map_err(|error| format!("could not resolve T for fakeroot state: {error}"))?;
        let state_file = temp_dir.join("fakeroot.state");
        match std::fs::symlink_metadata(&state_file) {
            Ok(metadata)
                if metadata.file_type().is_file()
                    && metadata.nlink() == 1
                    && metadata.uid() == effective_ids().0
                    && metadata.mode() & 0o077 == 0 => {}
            Ok(_) => {
                return Err(format!(
                    "fakeroot state is not a private regular file: {}",
                    state_file.display()
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&state_file)
                    .map_err(|error| {
                        format!(
                            "could not create fakeroot state {}: {error}",
                            state_file.display()
                        )
                    })?;
            }
            Err(error) => {
                return Err(format!(
                    "could not inspect fakeroot state {}: {error}",
                    state_file.display()
                ));
            }
        }
        let state_file = std::fs::canonicalize(&state_file)
            .map_err(|error| format!("could not resolve fakeroot state: {error}"))?;
        if state_file.parent() != Some(temp_dir.as_path()) {
            return Err("fakeroot state escapes T".to_string());
        }
        Ok(state_file)
    }

    fn phase_program(bash: &Path, fakeroot: Option<&FakerootWrapper>) -> (PathBuf, Vec<OsString>) {
        let Some(fakeroot) = fakeroot else {
            return (bash.to_path_buf(), Vec::new());
        };
        let mut args = Vec::new();
        if let Some(state_file) = &fakeroot.state_file {
            args.push(OsString::from("-s"));
            args.push(state_file.as_os_str().to_owned());
            args.push(OsString::from("-i"));
            args.push(state_file.as_os_str().to_owned());
        }
        args.push(OsString::from("--"));
        args.push(bash.as_os_str().to_owned());
        (fakeroot.executable.clone(), args)
    }

    fn prepare_saved_environment(
        &self,
        phase: Phase,
        env: &BTreeMap<String, String>,
        ebuild: &Path,
    ) -> Result<(), String> {
        // The removal and config phases of an installed package, and every
        // phase of a binary package (Binpkg._unpack_metadata's
        // BinpkgEnvExtractor, Binpkg.py:448-455; doebuild's
        // _prepare_env_file, doebuild.py:1296-1299), start from the saved
        // environment.bz2 beside EBUILD.
        let binary = env.get("EMERGE_FROM").is_some_and(|from| from == "binary");
        if !binary && !matches!(phase, Phase::PkgConfig | Phase::PkgPrerm | Phase::PkgPostrm) {
            return Ok(());
        }
        let temp_dir = env
            .get("T")
            .map(PathBuf::from)
            .ok_or_else(|| "no T in phase environment".to_string())?;
        let environment = temp_dir.join("environment");
        // doebuild's _prepare_env_file keeps an existing ${T}/environment
        // (doebuild.py:1753-1775), but EbuildPhase extracts the saved one for
        // prerm whatever T holds (EbuildPhase.py:257-266): a replaced
        // instance's removal runs from its own environment.bz2.
        match std::fs::symlink_metadata(&environment) {
            Ok(metadata) if metadata.file_type().is_file() && phase == Phase::PkgPrerm => {}
            Ok(metadata) if metadata.file_type().is_file() => return Ok(()),
            Ok(_) => {
                return Err(format!(
                    "installed environment is not a regular file: {}",
                    environment.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not inspect installed environment {}: {error}",
                    environment.display()
                ));
            }
        }

        let saved = ebuild
            .parent()
            .ok_or_else(|| format!("EBUILD has no parent: {}", ebuild.display()))?
            .join("environment.bz2");
        match std::fs::symlink_metadata(&saved) {
            Ok(metadata) if metadata.file_type().is_file() => {}
            Ok(_) => {
                return Err(format!(
                    "saved installed environment is not a regular file: {}",
                    saved.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(format!(
                    "could not inspect saved installed environment {}: {error}",
                    saved.display()
                ));
            }
        }

        if phase == Phase::PkgPrerm {
            match std::fs::remove_file(&environment) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "could not replace {}: {error}",
                        environment.display()
                    ));
                }
            }
        }
        let path = self.effective_path(env);
        let cwd = Self::phase_working_dir(phase, env);
        let bzip2 = Self::require_tool("bzip2", "bzip2", path, &cwd, phase)?;
        let raw_environment = temp_dir.join("environment.raw");
        let output_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&raw_environment)
            .map_err(|error| {
                format!(
                    "could not create raw installed environment {}: {error}",
                    raw_environment.display()
                )
            })?;
        let mut bzip2 = Command::new(bzip2);
        bzip2
            .args(["-dc", "--"])
            .arg(&saved)
            .env_clear()
            .envs(&self.base_env)
            .stdin(Stdio::null())
            .stdout(Stdio::from(output_file))
            .stderr(Stdio::piped());
        let output = crate::runtime::block_on(super::spawn::configured_output(bzip2));
        match output {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                let _ = std::fs::remove_file(&raw_environment);
                return Err(format!(
                    "could not extract {}: {}",
                    saved.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            Err(error) => {
                let _ = std::fs::remove_file(&raw_environment);
                return Err(format!(
                    "could not run bzip2 for {}: {error}",
                    saved.display()
                ));
            }
        }

        Self::filter_saved_environment(
            env,
            SavedEnvironmentFilter::Preprocess,
            &raw_environment,
            &environment,
        )
        .map_err(|error| {
            format!(
                "could not filter installed environment {}: {error}",
                saved.display()
            )
        })
    }

    /// Filters a raw `declare -p`/`declare -f` dump into a sourceable
    /// environment file (the phase's own variables, the readonly and the
    /// shell's special ones dropped) and removes the dump.
    fn filter_saved_environment(
        env: &BTreeMap<String, String>,
        filter: SavedEnvironmentFilter,
        raw_environment: &Path,
        environment: &Path,
    ) -> io::Result<()> {
        let eapi = env.get("EAPI").and_then(|eapi| eapi_number(eapi));
        let binary = env.get("EMERGE_FROM").is_some_and(|from| from == "binary");
        let filters = saved_environment_filters(eapi, filter, binary);
        let filtered = (|| -> io::Result<()> {
            let input = BufReader::new(File::open(raw_environment)?);
            let output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(environment)?;
            filter_bash_environment(&filters, input, output)
        })();
        let _ = std::fs::remove_file(raw_environment);
        if filtered.is_err() {
            let _ = std::fs::remove_file(environment);
        }
        filtered
    }

    /// phase-functions.sh's __ebuild_main: after a phase it saves the
    /// environment to `${T}/environment` through
    /// __filter_readonly_variables. The driver leaves the dump in
    /// `${T}/.environment.raw`.
    fn save_phase_environment(&self, env: &BTreeMap<String, String>) -> Result<(), String> {
        let Some(temp_dir) = env.get("T").map(PathBuf::from) else {
            return Ok(());
        };
        let raw_environment = temp_dir.join(".environment.raw");
        if !raw_environment.is_file() {
            return Ok(());
        }
        let environment = temp_dir.join("environment");
        Self::remove_control_file(&environment, "saved environment")?;
        Self::filter_saved_environment(
            env,
            SavedEnvironmentFilter::AfterPhase,
            &raw_environment,
            &environment,
        )
        .map_err(|error| {
            format!(
                "could not save the phase environment {}: {error}",
                environment.display()
            )
        })
    }

    fn isolated_command(
        &self,
        phase: Phase,
        isolation: IsolationRequest,
        env: &BTreeMap<String, String>,
        build_dir: &Path,
        program: &Path,
        program_args: &[OsString],
    ) -> Result<Command, String> {
        let path = self.base_env.get("PATH").map_or("", String::as_str);
        let bwrap = Self::find_executable("bwrap", path, Path::new("/")).ok_or_else(|| {
            "requested ebuild isolation backend 'bwrap' is unavailable".to_string()
        })?;
        let mut command = Command::new(bwrap);
        // __ebuild_main runs these phases with SANDBOX_ON=0 (phase-
        // functions.sh:1079-1083, 1167-1171): they may write anywhere the
        // user can, ROOT included (pkg_postinst updating caches). Every other
        // phase sees the filesystem read-only but for its build directory.
        let outside_sandbox = matches!(
            phase,
            Phase::PkgPrerm
                | Phase::PkgPostrm
                | Phase::PkgPreinst
                | Phase::PkgPostinst
                | Phase::PkgConfig
                | Phase::PkgInfo
                | Phase::PkgPretend
                | Phase::PkgSetup
        );
        command.args([
            "--die-with-parent",
            "--new-session",
            "--unshare-user",
            "--disable-userns",
            "--cap-drop",
            "ALL",
        ]);
        command
            .arg(if outside_sandbox {
                "--bind"
            } else {
                "--ro-bind"
            })
            .args(["/", "/"]);
        // bwrap applies mounts in order and a later one covers an earlier one:
        // ROOT (read-only) first, then the build directory, which can live
        // under it (a prefix's EPREFIX/var/tmp/portage), writable on top.
        if !outside_sandbox
            && let Some(root) = env.get("ROOT")
            && let Ok(root) = std::fs::canonicalize(root)
            && root != Path::new("/")
        {
            command.arg("--ro-bind").arg(&root).arg(&root);
        }
        command.arg("--bind").arg(build_dir).arg(build_dir);
        command.args(["--dev", "/dev", "--proc", "/proc"]);
        if isolation.network {
            command.arg("--unshare-net").arg("--unshare-uts");
        }
        if isolation.pid {
            command.arg("--unshare-pid");
        }
        if isolation.ipc {
            command.arg("--unshare-ipc");
        }
        command.arg("--").arg(program).args(program_args);
        Ok(command)
    }

    fn configure_build_log_path(env: &mut BTreeMap<String, String>) {
        if let Some(path) = prepare_build_log_file(env) {
            env.insert(
                "PORTAGE_LOG_FILE".to_string(),
                path.to_string_lossy().into_owned(),
            );
        }
    }

    fn filter_log(&self, env: &BTreeMap<String, String>, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let Some(filter) = env
            .get("PORTAGE_LOG_FILTER_FILE_CMD")
            .filter(|filter| !filter.is_empty())
        else {
            return Ok(bytes.to_vec());
        };
        let argv = shell_words::split(filter)
            .map_err(|error| format!("invalid PORTAGE_LOG_FILTER_FILE_CMD {filter:?}: {error}"))?;
        let Some(command) = argv.first() else {
            return Ok(bytes.to_vec());
        };
        let path = self.effective_path(env);
        let cwd = env.get("T").map_or_else(PathBuf::new, PathBuf::from);
        let Some(executable) = Self::find_executable(command, path, &cwd) else {
            return Ok(bytes.to_vec());
        };
        let mut child_env = self.base_env.clone();
        child_env.extend(env.clone());
        match crate::runtime::block_on(
            SpawnCommand::new(executable)
                .args(&argv[1..])
                .env_clear()
                .envs(&child_env)
                .communicate(bytes, StderrMode::Merged, LOG_HELPER_TIMEOUT),
        ) {
            Ok(output) => Ok(output.stdout),
            Err(_) => Ok(bytes.to_vec()),
        }
    }

    fn gzip_log(&self, env: &BTreeMap<String, String>, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let path = self.effective_path(env);
        let cwd = env.get("T").map_or_else(PathBuf::new, PathBuf::from);
        let gzip = Self::find_executable("gzip", path, &cwd)
            .ok_or_else(|| "compress-build-logs requires gzip".to_string())?;
        let mut child_env = self.base_env.clone();
        child_env.extend(env.clone());
        let output = crate::runtime::block_on(
            SpawnCommand::new(gzip)
                .args(["-n", "-c"])
                .env_clear()
                .envs(&child_env)
                .communicate(bytes, StderrMode::Merged, LOG_HELPER_TIMEOUT),
        )
        .map_err(|error| format!("could not compress build log: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "gzip failed while compressing build log with status {:?}",
                output.status.return_code()
            ));
        }
        Ok(output.stdout)
    }

    fn log_bytes(
        &self,
        env: &BTreeMap<String, String>,
        path: &Path,
        bytes: &[u8],
        append: bool,
    ) -> Result<(), String> {
        let bytes = if path.extension() == Some(OsStr::new("gz")) {
            self.gzip_log(env, bytes)?
        } else {
            bytes.to_vec()
        };
        let mut options = OpenOptions::new();
        options.write(true).create(true);
        if append {
            options.append(true);
        } else {
            options.truncate(true);
        }
        let mut file = options
            .open(path)
            .map_err(|error| format!("could not open build log {}: {error}", path.display()))?;
        file.write_all(&bytes)
            .map_err(|error| format!("could not write build log {}: {error}", path.display()))
    }

    fn write_phase_logs(
        &self,
        env: &BTreeMap<String, String>,
        func: &str,
        output: &Output,
    ) -> Result<(PathBuf, PathBuf), String> {
        let temp_dir = env
            .get("T")
            .map(PathBuf::from)
            .ok_or_else(|| "no T in phase environment".to_string())?;
        std::fs::create_dir_all(&temp_dir)
            .map_err(|error| format!("could not create phase log directory: {error}"))?;
        let log = temp_dir.join(format!("{func}.log"));
        match std::fs::symlink_metadata(&log) {
            Ok(metadata) if metadata.is_dir() => {
                return Err(format!("phase log path is a directory: {}", log.display()));
            }
            Ok(_) => std::fs::remove_file(&log)
                .map_err(|error| format!("could not replace phase log: {error}"))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not inspect phase log: {error}")),
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&log)
            .map_err(|error| format!("could not create phase log: {error}"))?;
        file.write_all(&output.stdout)
            .and_then(|()| file.write_all(&output.stderr))
            .map_err(|error| format!("could not write phase log: {error}"))?;

        let build_log = env
            .get("PORTAGE_LOG_FILE")
            .filter(|path| !path.is_empty())
            .map_or_else(|| log.clone(), PathBuf::from);
        let mut raw = output.stdout.clone();
        raw.extend_from_slice(&output.stderr);
        let filtered = self.filter_log(env, &raw)?;
        if build_log == log {
            if filtered != raw {
                self.log_bytes(env, &build_log, &filtered, false)?;
            }
        } else {
            let parent = build_log
                .parent()
                .ok_or_else(|| "PORTAGE_LOG_FILE has no parent".to_string())?;
            std::fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "could not create build log directory {}: {error}",
                    parent.display()
                )
            })?;
            match std::fs::metadata(&build_log) {
                Ok(metadata) if !metadata.is_file() => {
                    return Err(format!(
                        "build log is not a regular file: {}",
                        build_log.display()
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "could not inspect build log {}: {error}",
                        build_log.display()
                    ));
                }
            }
            self.log_bytes(env, &build_log, &filtered, true)?;
        }
        Ok((log, build_log))
    }

    /// EbuildPhase._async_start for the nofetch, pretend and setup phases
    /// (EbuildPhase.py:177-219): the header einfo lines, written to the log
    /// only, "Package" with the slot, "Repository" when there is one, the
    /// package's USE (sorted, as PORTAGE_USE is) and the enabled FEATURES of
    /// _features_display (:117-139), in that tuple's order. For setup the log
    /// starts over with it, as the clean phase before setup removes the old
    /// one; the other phases append.
    fn write_setup_header(
        &self,
        env: &BTreeMap<String, String>,
        starts_log: bool,
    ) -> Result<(), String> {
        const FEATURES_DISPLAY: [&str; 21] = [
            "ccache",
            "compressdebug",
            "dedupdebug",
            "distcc",
            "fakeroot",
            "installsources",
            "keeptemp",
            "keepwork",
            "network-sandbox",
            "network-sandbox-proxy",
            "nostrip",
            "packdebug",
            "preserve-libs",
            "sandbox",
            "selinux",
            "sesandbox",
            "splitdebug",
            "suidctl",
            "test",
            "userpriv",
            "usersandbox",
        ];
        let Some(log) = env
            .get("PORTAGE_LOG_FILE")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
        else {
            return Ok(());
        };
        let value = |key: &str| env.get(key).map_or("", String::as_str);
        let mut header = format!(
            " * Package:    {}/{}:{}\n",
            value("CATEGORY"),
            value("PF"),
            value("SLOT")
        );
        if !value("PORTAGE_REPO_NAME").is_empty() {
            header.push_str(&format!(" * Repository: {}\n", value("PORTAGE_REPO_NAME")));
        }
        let mut use_flags: Vec<&str> = value("USE").split_whitespace().collect();
        use_flags.sort_unstable();
        header.push_str(&format!(" * USE:        {}\n", use_flags.join(" ")));
        let features: Vec<&str> = value("FEATURES").split_whitespace().collect();
        let relevant: Vec<&str> = FEATURES_DISPLAY
            .into_iter()
            .filter(|feature| features.contains(feature))
            .collect();
        if !relevant.is_empty() {
            header.push_str(&format!(" * FEATURES:   {}\n", relevant.join(" ")));
        }
        if let Some(parent) = log.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "could not create build log directory {}: {error}",
                    parent.display()
                )
            })?;
        }
        let header = self.filter_log(env, header.as_bytes())?;
        self.log_bytes(env, &log, &header, !starts_log)
    }

    fn append_build_log(
        &self,
        env: &BTreeMap<String, String>,
        log: &Path,
        message: &str,
    ) -> Result<(), String> {
        let message = format!("{message}\n");
        let message = self.filter_log(env, message.as_bytes())?;
        self.log_bytes(env, log, &message, true)
    }

    fn preserve_fail_clean_log(
        env: &BTreeMap<String, String>,
        log: &Path,
    ) -> Result<PathBuf, String> {
        let temp_dir = env
            .get("T")
            .map(PathBuf::from)
            .ok_or_else(|| "no T in phase environment".to_string())?;
        if !log.starts_with(&temp_dir) {
            return Ok(log.to_path_buf());
        }
        let target = env
            .get("PORTAGE_BUILDDIR")
            .map(PathBuf::from)
            .ok_or_else(|| "no PORTAGE_BUILDDIR in phase environment".to_string())?
            .join(if log.extension() == Some(OsStr::new("gz")) {
                "build.log.gz"
            } else {
                "build.log"
            });
        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(format!(
                    "fail-clean build log is not a regular file: {}",
                    target.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not inspect fail-clean build log {}: {error}",
                    target.display()
                ));
            }
        }
        let mut source = File::open(log)
            .map_err(|error| format!("could not read build log {}: {error}", log.display()))?;
        let mut destination = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&target)
            .map_err(|error| {
                format!(
                    "could not preserve fail-clean build log {}: {error}",
                    target.display()
                )
            })?;
        io::copy(&mut source, &mut destination).map_err(|error| {
            format!(
                "could not copy fail-clean build log to {}: {error}",
                target.display()
            )
        })?;
        Ok(target)
    }

    fn write_build_marker(env: &BTreeMap<String, String>, marker: &str) -> Result<(), String> {
        let build_dir = env
            .get("PORTAGE_BUILDDIR")
            .map(PathBuf::from)
            .ok_or_else(|| "no PORTAGE_BUILDDIR in phase environment".to_string())?;
        let path = build_dir.join(marker);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(format!(
                    "phase marker is not a regular file: {}",
                    path.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not inspect phase marker {}: {error}",
                    path.display()
                ));
            }
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map(|_| ())
            .map_err(|error| format!("could not write phase marker {}: {error}", path.display()))
    }

    fn test_runs(env: &BTreeMap<String, String>) -> bool {
        if env_has_token(env, "PORTAGE_RESTRICT", "test")
            && !env_has_token(env, "ALLOW_TEST", "all")
            && !(env_has_token(env, "PORTAGE_PROPERTIES", "test_network")
                && env_has_token(env, "ALLOW_TEST", "network"))
            && !(env_has_token(env, "PORTAGE_PROPERTIES", "test_privileged")
                && env_has_token(env, "ALLOW_TEST", "privileged"))
        {
            return false;
        }
        env.get("EBUILD_FORCE_TEST")
            .is_some_and(|value| value == "1")
            || env_has_token(env, "FEATURES", "test")
    }

    fn mark_phase_complete(phase: Phase, env: &BTreeMap<String, String>) -> Result<(), String> {
        let marker = match phase {
            Phase::PkgPretend => Some(".pretended"),
            Phase::PkgSetup => Some(".setuped"),
            Phase::SrcUnpack => Some(".unpacked"),
            Phase::SrcPrepare => Some(".prepared"),
            Phase::SrcConfigure => Some(".configured"),
            Phase::SrcCompile => Some(".compiled"),
            Phase::SrcTest if Self::test_runs(env) => Some(".tested"),
            Phase::SrcInstall => Some(".installed"),
            Phase::InstPrep => Some(".instprepped"),
            Phase::Package => Some(".packaged"),
            _ => None,
        };
        marker.map_or(Ok(()), |marker| Self::write_build_marker(env, marker))
    }

    fn mark_tested(env: &BTreeMap<String, String>) -> Result<(), String> {
        Self::write_build_marker(env, ".tested")
    }

    fn fail_clean(env: &BTreeMap<String, String>) -> Result<(), String> {
        let features = env.get("FEATURES").map_or("", String::as_str);
        let has = |feature: &str| features.split_whitespace().any(|item| item == feature);
        let remove_dir = |key: &str| -> Result<(), String> {
            let Some(path) = env.get(key).map(PathBuf::from) else {
                return Ok(());
            };
            match std::fs::remove_dir_all(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!(
                    "fail-clean could not remove {key}={}: {error}",
                    path.display()
                )),
            }
        };

        remove_dir("D")?;
        if !has("keepwork") {
            remove_dir("WORKDIR")?;
        }
        if !has("keeptemp") && !has("keepwork") {
            remove_dir("T")?;
        }
        if let Some(build_dir) = env.get("PORTAGE_BUILDDIR").map(PathBuf::from) {
            for marker in [
                ".pretended",
                ".setuped",
                ".unpacked",
                ".prepared",
                ".configured",
                ".compiled",
                ".tested",
                ".installed",
                ".instprepped",
                ".packaged",
                ".die_hooks",
            ] {
                match std::fs::remove_file(build_dir.join(marker)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!("fail-clean could not remove {marker}: {error}"));
                    }
                }
            }
        }
        Ok(())
    }

    fn clean_phase(env: &BTreeMap<String, String>) -> Result<(), String> {
        let build_dir = env
            .get("PORTAGE_BUILDDIR")
            .map(PathBuf::from)
            .ok_or_else(|| "no PORTAGE_BUILDDIR in phase environment".to_string())?;
        let build_dir = match std::fs::canonicalize(&build_dir) {
            Ok(path) if path != Path::new("/") => path,
            Ok(_) => return Err("refusing to clean PORTAGE_BUILDDIR=/".to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("could not resolve PORTAGE_BUILDDIR: {error}")),
        };
        for key in ["WORKDIR", "T", "D"] {
            let Some(path) = env.get(key).map(PathBuf::from) else {
                continue;
            };
            match std::fs::canonicalize(&path) {
                Ok(path) if path.starts_with(&build_dir) => {}
                Ok(path) => {
                    return Err(format!(
                        "refusing to clean {key}={} outside PORTAGE_BUILDDIR={}",
                        path.display(),
                        build_dir.display()
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("could not resolve {key}: {error}")),
            }
        }

        let features = env.get("FEATURES").map_or("", String::as_str);
        let keepwork = features.split_whitespace().any(|item| item == "keepwork");
        let keeptemp = features.split_whitespace().any(|item| item == "keeptemp");
        let remove_dir = |path: &Path| -> Result<(), String> {
            match std::fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("could not clean {}: {error}", path.display())),
            }
        };
        if let Some(image) = env.get("D").map(PathBuf::from) {
            remove_dir(&image)?;
        }
        for name in ["homedir", "empty"] {
            remove_dir(&build_dir.join(name))?;
        }
        match std::fs::remove_file(build_dir.join(".installed")) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not clean .installed: {error}")),
        }
        if !keeptemp
            && !keepwork
            && let Some(temp) = env.get("T").map(PathBuf::from)
        {
            remove_dir(&temp)?;
        }
        if !keepwork {
            if let Some(work) = env.get("WORKDIR").map(PathBuf::from) {
                remove_dir(&work)?;
            }
            remove_dir(&build_dir.join("build-info"))?;
            remove_dir(&build_dir.join(".ipc"))?;
            match std::fs::remove_file(build_dir.join("files")) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("could not clean files: {error}")),
            }
            for marker in [
                ".ebuild_changed",
                ".logid",
                ".pretended",
                ".setuped",
                ".unpacked",
                ".prepared",
                ".configured",
                ".compiled",
                ".tested",
                ".packaged",
                ".instprepped",
                ".die_hooks",
                ".exit_status",
            ] {
                match std::fs::remove_file(build_dir.join(marker)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(format!("could not clean {marker}: {error}")),
                }
            }
        }
        Ok(())
    }
}

impl PhaseSpawner for EbuildSpawner {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        self.run_phase_inner(phase, env, Vec::new())
    }
}

impl EbuildSpawner {
    fn run_phase_inner(
        &mut self,
        phase: Phase,
        env: &BTreeMap<String, String>,
        fd_pipes: Vec<FdPipe>,
    ) -> PhaseOutcome {
        let func = phase.func_name();
        let eapi = env.get("EAPI").map(String::as_str).unwrap_or("0");
        if eapi_number(eapi).is_none() {
            return PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(format!("unsupported EAPI {eapi}")),
            };
        }
        if !phase.available_in(eapi) {
            return PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(format!("phase {func} is not available in EAPI {eapi}")),
            };
        }
        if phase == Phase::Clean {
            return match Self::clean_phase(env) {
                Ok(()) => PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: true,
                    message: None,
                },
                Err(error) => PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(error),
                },
            };
        }
        let execution = match ExecutionRequest::from_env(phase, env) {
            Ok(execution) => execution,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(error),
                };
            }
        };
        let isolation = execution.isolation;
        if isolation.is_none()
            && std::env::var_os("DIVERGE_ALLOW_UNSANDBOXED_EBUILD").as_deref()
                != Some(std::ffi::OsStr::new("1"))
        {
            return PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(
                    "refusing to run unsandboxed ebuild phase (set DIVERGE_ALLOW_UNSANDBOXED_EBUILD=1 to override)"
                        .to_string(),
                ),
            };
        }
        let Some(ebuild) = Self::ebuild_path(env) else {
            return PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some("no EBUILD in phase environment".to_string()),
            };
        };
        if !ebuild.is_file() {
            return PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(format!(
                    "EBUILD is not a readable file: {}",
                    ebuild.display()
                )),
            };
        }
        let mut phase_env = env.clone();
        phase_env.insert("EBUILD".to_string(), ebuild.to_string_lossy().into_owned());
        let build_dir = match Self::create_phase_dirs(phase, &phase_env) {
            Ok(build_dir) => build_dir,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(error),
                };
            }
        };
        Self::configure_build_log_path(&mut phase_env);
        if matches!(
            phase,
            Phase::PkgNofetch | Phase::PkgPretend | Phase::PkgSetup
        ) && let Err(error) = self.write_setup_header(&phase_env, phase == Phase::PkgSetup)
        {
            return PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(error),
            };
        }
        let exit_file = match Self::prepare_exit_file(&phase_env, &build_dir, execution.privilege) {
            Ok(path) => path,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(error),
                };
            }
        };
        phase_env.insert(
            "PORTAGE_EBUILD_EXIT_FILE".to_string(),
            exit_file.to_string_lossy().into_owned(),
        );
        let death_hook_file = match Self::prepare_death_hook_file(&build_dir, execution.privilege) {
            Ok(path) => path,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(error),
                };
            }
        };
        phase_env.insert(
            "DIVERGE_DEATH_HOOK_FILE".to_string(),
            death_hook_file.to_string_lossy().into_owned(),
        );
        let post_phase_file = match Self::prepare_post_phase_file(&build_dir, execution.privilege) {
            Ok(path) => path,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(error),
                };
            }
        };
        phase_env.insert(
            "DIVERGE_POST_PHASE_FILE".to_string(),
            post_phase_file.to_string_lossy().into_owned(),
        );
        let fakeroot = if execution.fakeroot {
            match self.prepare_fakeroot(phase, &phase_env) {
                Ok(fakeroot) => Some(fakeroot),
                Err(error) => {
                    return PhaseOutcome {
                        exit_code: None,
                        phase,
                        success: false,
                        message: Some(error),
                    };
                }
            }
        } else {
            None
        };
        let bash = match self.validate_toolchain(phase, &phase_env) {
            Ok(bash) => bash,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(error),
                };
            }
        };
        if let Err(error) = self.prepare_saved_environment(phase, &phase_env, &ebuild) {
            return PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(error),
            };
        }
        phase_env.remove("PORTAGE_SOCKS5_PROXY");
        phase_env.remove("DISTCC_SOCKS_PROXY");
        let network_proxy = if isolation
            .is_some_and(|isolation| isolation.network && isolation.network_proxy)
        {
            let temp_dir = PathBuf::from(&phase_env["T"]);
            match Socks5ProxyManager::start(&temp_dir) {
                Ok(proxy) => {
                    if let Err(error) = grant_proxy_access(&proxy, execution.privilege) {
                        return PhaseOutcome {
                            exit_code: None,
                            phase,
                            success: false,
                            message: Some(format!(
                                "could not grant userpriv access to network-sandbox SOCKS5 proxy: {error}"
                            )),
                        };
                    }
                    let Some(socket_path) = proxy.socket_path().to_str() else {
                        return PhaseOutcome {
                            exit_code: None,
                            phase,
                            success: false,
                            message: Some(format!(
                                "network-sandbox SOCKS5 proxy path is not valid UTF-8: {}",
                                proxy.socket_path().display()
                            )),
                        };
                    };
                    phase_env.insert("PORTAGE_SOCKS5_PROXY".to_string(), socket_path.to_string());
                    phase_env.insert("DISTCC_SOCKS_PROXY".to_string(), socket_path.to_string());
                    Some(proxy)
                }
                Err(error) => {
                    return PhaseOutcome {
                        exit_code: None,
                        phase,
                        success: false,
                        message: Some(format!(
                            "could not start network-sandbox SOCKS5 proxy under T={}: {error}",
                            temp_dir.display()
                        )),
                    };
                }
            }
        } else {
            None
        };

        // The helper source and driver are trusted constants. Ebuild and eclass
        // paths remain separate argv/environment values.
        let script = [
            "set -e\n",
            EBUILD_HELPERS,
            r#"
PORTAGE_ECLASS_LOCATIONS=("${@:2}")
declare -A ___diverge_helper_functions=()
while IFS=$' \t\n' read -r _ _ ___diverge_name; do
	___diverge_helper_functions[${___diverge_name}]=1
done < <(declare -F)
__DIVERGE_RUNNING_PHASE=$1
# The bundled install QA checks live next to this driver.
__DIVERGE_QA_CHECK_DIR=${BASH_SOURCE[0]%/*}
[[ ${__DIVERGE_QA_CHECK_DIR} == /* ]] || __DIVERGE_QA_CHECK_DIR=${PWD}/${__DIVERGE_QA_CHECK_DIR}
__DIVERGE_QA_CHECK_DIR+=/install-qa-check.d
# The install helpers write under ${ED} (doebuild.py:557-561), which is
# ${D} before EAPI 3 (bin/ebuild-helpers: ED=${D} without prefix support).
__DIVERGE_ED=${ED-${D}}
__DIVERGE_ED=${__DIVERGE_ED%/}
# ebuild.sh:190-193: temporary files go in ${T}.
if [[ -w ${T} ]]; then
	export TEMP=${T} TMP=${T} TMPDIR=${T}
fi
# isolated-functions.sh:25-32, which __save_ebuild_env keeps in the saved
# environment (save-ebuild-env.sh does not unset it): defined after the
# helper library so the driver's environment dump keeps it too.
__pipestatus() {
	local status=( "${PIPESTATUS[@]}" ) s ret=0
	for s in "${status[@]}"; do
		[[ ${s} -ne 0 ]] && ret=${s}
	done
	return "${ret}"
}
# ebuild.sh:502-566, as written: the QA interceptors.
if [[ ${EBUILD_PHASE} == depend ]] ; then
	QA_INTERCEPTORS="awk bash cc egrep equery fgrep g++
		gawk gcc grep javac java-config nawk perl
		pkg-config python python-config sed"
elif [[ ${EBUILD_PHASE} == clean* ]] ; then
	unset QA_INTERCEPTORS
else
	QA_INTERCEPTORS="autoconf automake aclocal libtoolize"
fi
if [[ -n ${QA_INTERCEPTORS} ]] ; then
	# shellcheck disable=SC2086
	for BIN in ${QA_INTERCEPTORS}; do
		BIN_PATH=
		PATH_REST=${PATH}:
		while [[ -n ${PATH_REST} ]]; do
			PATH_DIR=${PATH_REST%%:*}
			PATH_REST=${PATH_REST#*:}
			if [[ -f ${PATH_DIR:-.}/${BIN} && -x ${PATH_DIR:-.}/${BIN} ]]; then
				BIN_PATH=${PATH_DIR:-.}/${BIN}
				break
			fi
		done
		if [[ -z ${BIN_PATH} ]]; then
			BODY="echo \"*** missing command: ${BIN}\" >&2; return 127"
		else
			BODY="${BIN_PATH} \"\$@\"; return \$?"
		fi
		if [[ ${EBUILD_PHASE} == depend ]] ; then
			FUNC_SRC="${BIN} () {
				if [[ \${ECLASS_DEPTH} -gt 0 ]]; then
					eqawarn \"QA Notice: '${BIN}' called in global scope: eclass \${ECLASS}\"
				else
					eqawarn \"QA Notice: '${BIN}' called in global scope: \${CATEGORY}/\${PF}\"
				fi
			${BODY}
			}"
		elif [[ ${BIN} == @(autoconf|automake|aclocal|libtoolize) ]]; then
			FUNC_SRC="${BIN} () {
				case \${FUNCNAME[1]} in
					eautoreconf           |\\
					eaclocal              |\\
					_elibtoolize          |\\
					eautoheader           |\\
					eautoconf             |\\
					eautomake             |\\
					autotools_run_tool    |\\
					autotools_check_macro |\\
					autotools_get_subdirs |\\
					autotools_get_auxdir  )
					;;
				*)
					eqawarn \"QA Notice: '${BIN}' called by \${FUNCNAME[1]}: \${CATEGORY}/\${PF}\"
					eqawarn \"Use autotools.eclass instead of calling '${BIN}' directly.\"
				esac
			${BODY}
			}"
		else
			FUNC_SRC="${BIN} () {
				eqawarn \"QA Notice: '${BIN}' called by \${FUNCNAME[1]}: \${CATEGORY}/\${PF}\"
			${BODY}
			}"
		fi
		eval "${FUNC_SRC}" || echo "error creating QA interceptor ${BIN}" >&2
	done
	unset BIN_PATH BIN BODY FUNC_SRC PATH_DIR PATH_REST
fi
export EBUILD_MASTER_PID=${BASHPID}
trap 'exit 1' SIGTERM
__diverge_on_exit() {
	local status=$?
	trap - EXIT
	set +e
	if (( status != 0 )) && ! { [[ ${__DIVERGE_RUNNING_PHASE} == src_test ]] \
		&& __diverge_env_has_word test-fail-continue "${FEATURES:-}"; }; then
		__diverge_death_hooks
	fi
	exit "${status}"
}
# ebuild.sh:204-213: start in the empty build-dir subdirectory (EAPI 8
# requires an empty directory), so ${PWD} is sane.
if [[ -d ${PORTAGE_BUILDDIR}/empty ]]; then
	cd "${PORTAGE_BUILDDIR}/empty" || die
fi
trap __diverge_on_exit EXIT
__diverge_enable_unprivileged_ownership
# ebuild.sh:577-592, 627-629: every phase but depend (and clean, which
# the spawner runs itself) continues from the environment the previous
# phase saved, unless the ebuild changed or FEATURES has noauto. The fetch
# check is no ebuild.sh phase in Portage (doebuild fetches in Python), so it
# reads the ebuild itself, like depend.
if [[ $1 != @(depend|fetch) && -f ${T}/environment && ! -f ${PORTAGE_BUILDDIR}/.ebuild_changed ]] \
	&& ! __diverge_env_has_word noauto "${FEATURES:-}"; then
	___diverge_saved_bashopts=${BASHOPTS}
	___diverge_saved_ifs=${IFS}
	# ebuild.sh:585-618, as written: the colon-separated SANDBOX_* variables
	# are cumulative across the saved environment.
	for x in SANDBOX_DENY SANDBOX_READ SANDBOX_PREDICT SANDBOX_WRITE ; do
		export PORTAGE_${x}="${!x}"
	done
	PORTAGE_SANDBOX_ON=${SANDBOX_ON}
	export SANDBOX_ON=1

	builtin source "${T}/environment" || die "error sourcing environment"

	export SANDBOX_ON=0
	declare -A seen
	for x in SANDBOX_DENY SANDBOX_PREDICT SANDBOX_READ SANDBOX_WRITE; do
		{
			export "${x}="
			seen=()
			i=0
			while IFS= read -rd : path; do
				if [[ ${path} && ! ${seen[$path]} ]]; then
					(( i++ > 0 )) && eval "${x}+=:"
					eval "${x}+=${path@Q}"
					seen[$path]=1
				fi
			done
		} < <(y="PORTAGE_${x}"; printf '%s:%s:' "${!y}" "${!x}")
		unset "PORTAGE_${x}"
	done

	unset path seen i x
	export SANDBOX_ON=${PORTAGE_SANDBOX_ON}
	unset PORTAGE_SANDBOX_ON
	[[ ${BASHOPTS} == "${___diverge_saved_bashopts}" ]] || \
		eqawarn "QA Notice: saved environment changed global shell options"
	[[ ${IFS} == "${___diverge_saved_ifs}" ]] || \
		eqawarn "QA Notice: saved environment changed global IFS"
	unset ___diverge_saved_bashopts ___diverge_saved_ifs
	[[ -n ${EAPI} ]] || EAPI=0
fi
# ebuild.sh:627-629: the ebuild itself is sourced for setup and depend,
# without a saved environment, after the ebuild changed, or with
# FEATURES=noauto.
if [[ $1 == pkg_setup || $1 == depend || ! -f ${T}/environment \
	|| -f ${PORTAGE_BUILDDIR}/.ebuild_changed \
	|| " ${FEATURES:-} " == *" noauto "* ]]; then
	# ebuild.sh:644-690, as written (the failglob of EAPIs that enable it
	# in global scope aside): the metadata variables are unset before the
	# ebuild and its eclasses set them, and pre_source_sandbox is defined
	# (and run for depend).
	unset EAPI DEPEND RDEPEND PDEPEND BDEPEND PROPERTIES RESTRICT
	unset INHERITED IUSE REQUIRED_USE ECLASS E_IUSE E_REQUIRED_USE
	unset E_DEPEND E_RDEPEND E_PDEPEND E_BDEPEND E_IDEPEND E_PROPERTIES
	unset E_RESTRICT PROVIDES_EXCLUDE REQUIRES_EXCLUDE
	unset PORTAGE_EXPLICIT_INHERIT
	pre_source_sandbox() {
		export SANDBOX_ON=1
		# DENY seems to take priority over READ+WRITE so
		# don't use it.
		#export SANDBOX_DENY="/"
		export SANDBOX_PREDICT=""
		export SANDBOX_READ="${EBUILD}:${BASH_SOURCE[1]}:${SANDBOX_LOG}"
		export SANDBOX_WRITE="${SANDBOX_LOG}:/dev/null"
		[[ ${PORTAGE_DEBUG} != 1 ]] || export SANDBOX_DEBUG=1

		# We need inherit to work
		local repo_location
		for repo_location in "${PORTAGE_ECLASS_LOCATIONS[@]}"; do
			local potential_location="${repo_location}/eclass"
			if [[ -d ${potential_location} ]]; then
				SANDBOX_READ+=":${potential_location}"
			fi
		done

		# Give a nicer error message in case someone is confused
		adddeny() { die "External commands disallowed while sourcing ebuild: ${FUNCNAME}" ; }
		addpredict() { die "External commands disallowed while sourcing ebuild: ${FUNCNAME}" ; }
		addread() { die "External commands disallowed while sourcing ebuild: ${FUNCNAME}" ; }
		addwrite() { die "External commands disallowed while sourcing ebuild: ${FUNCNAME}" ; }

		# Disallow any tampering
		readonly SANDBOX_{ALLOW,ACTIVE,DENY,DEBUG,ON,PREDICT,READ,WRITE}
	}
	[[ ${EBUILD_PHASE} = depend ]] && pre_source_sandbox
	__qa_source "$EBUILD" || die "failed to source ${EBUILD}"
	# ebuild.sh:706-737: EAPI's default, the RDEPEND fallback, the eclasses'
	# metadata the driver's inherit collected into E_* (ebuild.sh:716-729;
	# the += leaves an unset variable set to "", so every one of them is
	# defined after sourcing), and outside depend PROPERTIES and RESTRICT
	# from the package's (USE-reduced) PORTAGE_PROPERTIES and
	# PORTAGE_RESTRICT.
	[[ -v EAPI ]] || EAPI=0
	export EAPI
	if [[ ${EAPI} == [0-3] ]]; then
		# ___eapi_has_RDEPEND_DEPEND_fallback (eapi.sh:19)
		export RDEPEND=${RDEPEND-${DEPEND}}
	fi
	IUSE+="${IUSE:+ }${E_IUSE}"
	DEPEND+="${DEPEND:+ }${E_DEPEND}"
	RDEPEND+="${RDEPEND:+ }${E_RDEPEND}"
	PDEPEND+="${PDEPEND:+ }${E_PDEPEND}"
	BDEPEND+="${BDEPEND:+ }${E_BDEPEND}"
	IDEPEND+="${IDEPEND:+ }${E_IDEPEND}"
	REQUIRED_USE+="${REQUIRED_USE:+ }${E_REQUIRED_USE}"
	# ___eapi_has_accumulated_PROPERTIES/RESTRICT (eapi.sh:21-22).
	if [[ ${EAPI} != [0-7] ]]; then
		PROPERTIES+=${PROPERTIES:+ }${E_PROPERTIES}
		RESTRICT+=${RESTRICT:+ }${E_RESTRICT}
	fi
	# ebuild.sh:732-733, as written: E_IDEPEND is not in the list.
	unset ECLASS E_IUSE E_REQUIRED_USE E_DEPEND E_RDEPEND E_PDEPEND
	unset E_BDEPEND E_PROPERTIES E_RESTRICT __INHERITED_QA_CACHE
	if [[ "${EBUILD_PHASE}" != "depend" ]] ; then
		PROPERTIES=${PORTAGE_PROPERTIES}
		RESTRICT=${PORTAGE_RESTRICT}
		[[ -e ${PORTAGE_BUILDDIR}/.ebuild_changed ]] && rm "${PORTAGE_BUILDDIR}/.ebuild_changed"
	fi
	# Not ported: ebuild.sh:739-781, which recompute DEFINED_PHASES from the
	# phase functions (the session passes the package's metadata value, which
	# the depend phase computed the same way, without the leading space) and
	# add the FEATURES=distcc and ccache sandbox paths (the driver runs no
	# sandbox).
fi
# ebuild.sh:819-841: outside depend, the package's metadata (phase-
# functions.sh:11-15 portage_readonly_metadata), the prefix variables, BROOT
# and USE are readonly for the phase. portage_readonly_vars are left
# writable: the driver runs the post-phase commands in this process
# (Portage's MiscFunctionsProcess is a new one), which unsets EBUILD_PHASE;
# __filter_readonly_variables drops them from a saved environment anyway.
if [[ $1 != @(depend|fetch) ]]; then
	declare -r BDEPEND DEFINED_PHASES DESCRIPTION DEPEND EAPI HOMEPAGE INHERITED \
		IDEPEND IUSE KEYWORDS LICENSE PDEPEND REQUIRED_USE REPOSITORY RESTRICT \
		RDEPEND SRC_URI SLOT
	if [[ ${EAPI} != [0-2] ]]; then
		declare -r ED EPREFIX EROOT
	fi
	if [[ ${EAPI} != [0-6] ]]; then
		declare -r BROOT
	fi
	declare -r USE
fi
# __ebuild_main (phase-functions.sh) calls __ebuild_phase_funcs once the
# saved environment or the ebuild is sourced.
__diverge_phase_funcs "$EAPI" "$1"
# phase-functions.sh __has_phase_defined_up_to (:428-436): whether
# DEFINED_PHASES names a src phase up to and including $1.
__diverge_has_phase_defined_up_to() {
	local phase
	for phase in unpack prepare configure compile test install; do
		[[ " ${DEFINED_PHASES:-} " == *" ${phase} "* ]] && return 0
		[[ ${phase} == "$1" ]] && return 1
	done
	return 1
}
# EbuildExecuter._can_skip_source_phases (EbuildExecuter.py:32-65): with
# nothing to unpack, no ebuild-defined unpack..test phase, no PATCHES and
# neither FEATURES=noauto nor PROPERTIES=live, unpack and src_prepare..
# src_test are not run at all (_setup_exit goes straight to install).
# DEFINED_PHASES comes from the package metadata (config.setcpv); without it
# every phase runs.
__diverge_can_skip_source_phases() {
	[[ -n ${DEFINED_PHASES+set} ]] || return 1
	[[ " ${FEATURES:-} " == *" noauto "* ]] && return 1
	[[ " ${PROPERTIES:-} " == *" live "* ]] && return 1
	[[ -n ${A//[[:space:]]/} ]] && return 1
	local phase
	for phase in unpack prepare configure compile test; do
		[[ " ${DEFINED_PHASES} " == *" ${phase} "* ]] && return 1
	done
	[[ -e ${PORTAGE_BUILDDIR}/.src_patches ]] && return 1
	return 0
}
case "$1" in
	src_unpack|src_prepare|src_configure|src_compile|src_test)
		if __diverge_can_skip_source_phases; then
			__diverge_record_exit
			exit 0
		fi ;;
esac
case "$1" in
	src_unpack)
		# __ebuild_main enters PORTAGE_BUILDDIR before every src phase
		# (phase-functions.sh:1118-1119), then __dyn_unpack enters WORKDIR.
		[[ -d ${PORTAGE_BUILDDIR} ]] && cd "${PORTAGE_BUILDDIR}"
		cd "$WORKDIR" || die "could not enter WORKDIR" ;;
	# __dyn_prepare/configure/compile/test/install (phase-functions.sh:446-454,
	# 482-490, 514-522, 548-556, 640-648): ${S}, else ${WORKDIR} for EAPI 0-3
	# (___eapi_has_S_WORKDIR_fallback) or when nothing is unpacked and no src
	# phase up to this one is defined; otherwise die.
	src_*)
		[[ -d ${PORTAGE_BUILDDIR} ]] && cd "${PORTAGE_BUILDDIR}"
		if [[ -d $S ]]; then
			cd "$S"
		elif [[ ${EAPI:-0} == [0-3] ]]; then
			cd "$WORKDIR"
		elif [[ -z ${A} ]] && ! __diverge_has_phase_defined_up_to "${1#src_}"; then
			cd "$WORKDIR"
		else
			die "The source directory '${S}' doesn't exist"
		fi || die "could not enter source directory" ;;
esac
if [[ $1 == src_test ]] && ! __diverge_should_run_test; then
	__diverge_record_exit
	exit 0
fi
set +e
case "$1" in
	depend) __diverge_depend ;;
	fetch) __diverge_fetch ;;
	instprep) __diverge_install_postprocess ;;
	package) __diverge_package ;;
	*) __diverge_phase_with_hooks "$1" ;;
esac
___diverge_phase_status=$?
set -e
if (( ___diverge_phase_status != 0 )); then
	__diverge_record_exit
	exit "${___diverge_phase_status}"
fi
# __ebuild_main (phase-functions.sh:1091-1101): after prerm, postrm,
# preinst, postinst, config or info, PORTAGE_UPDATE_ENV names an
# environment.bz2 to update so installation phases can pass variables to
# uninstallation phases. The driver dumps the environment as
# `__save_ebuild_env --exclude-init-phases`; the session filters and bzip2s
# it into PORTAGE_UPDATE_ENV.
if [[ $1 == pkg_@(prerm|postrm|preinst|postinst|config|info) && -n ${PORTAGE_UPDATE_ENV} ]]; then
	__diverge_save_ebuild_env --exclude-init-phases > "${T}/.update_environment.raw" \
		|| die "__save_ebuild_env failed"
fi
# __ebuild_main (phase-functions.sh:1185-1190): pkg_setup records that
# PATCHES is set, so the source phases are not skipped.
if [[ $1 == pkg_setup && -n ${PATCHES} ]]; then
	: > "${PORTAGE_BUILDDIR}/.src_patches"
fi
if [[ $1 == src_prepare ]] && (( EAPI >= 6 )) \
	&& [[ ! -f ${T}/.portage_user_patches_applied ]]; then
	die "eapply_user (or default) must be called in src_prepare"
fi
if [[ $1 == src_install ]]; then
	# _post_src_install_uid_fix (doebuild.py:2856-3041) runs when the
	# install phase ends, before its post-phase commands strip and compress
	# the image: build-info/SIZE is the size of every regular file in ${D},
	# each inode counted once (:2983-2999, 3032-3041).
	find "${D}" -type f -printf '%i %s\n' \
		| awk '!seen[$1]++ { size += $2 } END { printf "%.0f\n", size }' \
		> "${PORTAGE_BUILDDIR}"/build-info/SIZE || die "could not record SIZE"
	__diverge_post_phase install __diverge_install_postprocess
fi
# phase-functions.sh's __ebuild_main saves the environment after each phase
# but clean, help, info and nofetch; the spawner filters this dump into
# ${T}/environment (__filter_readonly_variables), which die names. The
# depend phase exits before __ebuild_main (ebuild.sh), and fetch is no
# ebuild.sh phase, so neither saves one.
case $1 in
	depend|fetch|pkg_info|pkg_nofetch) ;;
	*) __diverge_save_ebuild_env > "${T}/.environment.raw" 2>/dev/null || : ;;
esac
__diverge_record_exit
"#,
        ]
        .concat();
        // die's support request names the program, as Portage's does.
        let script = format!("__DIVERGE_PROGRAM={}\n{script}", crate::cli::program_name());
        // Bash runs the driver as a file named ebuild.sh, as Portage runs
        // bin/ebuild.sh: die prints its call stack only when the main
        // script is ebuild.sh, and the frames name the file.
        let driver = match Self::write_driver_script(&build_dir, &script) {
            Ok(driver) => driver,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(error),
                };
            }
        };
        let (program, program_args) = Self::phase_program(&bash, fakeroot.as_ref());
        let mut command = match isolation {
            Some(isolation) => {
                match self.isolated_command(
                    phase,
                    isolation,
                    &phase_env,
                    &build_dir,
                    &program,
                    &program_args,
                ) {
                    Ok(command) => command,
                    Err(error) => {
                        return PhaseOutcome {
                            exit_code: None,
                            phase,
                            success: false,
                            message: Some(error),
                        };
                    }
                }
            }
            None => {
                let mut command = Command::new(&program);
                command.args(&program_args);
                command
            }
        };
        command
            .arg("--norc")
            .arg(&driver) // $0
            .arg(func) // $1 = phase function name
            .args(&self.eclass_locations)
            .env_clear()
            .envs(&self.base_env)
            .envs(&phase_env);
        configure_privilege_drop(&mut command, execution.privilege);
        #[cfg(unix)]
        configure_fd_pipes(&mut command, fd_pipes);
        #[cfg(not(unix))]
        let _ = fd_pipes;
        let capture_path = PathBuf::from(&phase_env["T"]).join(format!(".{func}.output"));
        match std::fs::symlink_metadata(&capture_path) {
            Ok(metadata) if metadata.is_dir() => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(format!(
                        "phase output path is a directory: {}",
                        capture_path.display()
                    )),
                };
            }
            Ok(_) => {
                if let Err(error) = std::fs::remove_file(&capture_path) {
                    return PhaseOutcome {
                        exit_code: None,
                        phase,
                        success: false,
                        message: Some(format!("could not reset phase output: {error}")),
                    };
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(format!("could not inspect phase output: {error}")),
                };
            }
        }
        let mut capture = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&capture_path)
        {
            Ok(file) => file,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(format!("could not create phase output: {error}")),
                };
            }
        };
        let stdout = match capture.try_clone() {
            Ok(file) => file,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(format!("could not duplicate phase output: {error}")),
                };
            }
        };
        let stderr = match capture.try_clone() {
            Ok(file) => file,
            Err(error) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(format!("could not duplicate phase output: {error}")),
                };
            }
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        #[cfg(unix)]
        let query_server = match self.queries.clone().map(|queries| {
            super::phase_query::QueryServer::start(
                &build_dir,
                execution
                    .privilege
                    .map(|privilege| (privilege.uid, privilege.gid)),
                queries,
            )
        }) {
            Some(Err(error)) => {
                return PhaseOutcome {
                    exit_code: None,
                    phase,
                    success: false,
                    message: Some(format!("could not start the ebuild query FIFOs: {error}")),
                };
            }
            server => server.and_then(Result::ok),
        };
        let local_process_control = ProcessGroupControl::default();
        let process_control = self
            .process_control
            .as_ref()
            .unwrap_or(&local_process_control);
        let waited = crate::runtime::block_on(async {
            process_control
                .spawn_command(command)?
                .wait_with_output()
                .await
        });
        drop(network_proxy);
        #[cfg(unix)]
        drop(query_server);
        let output = waited.and_then(|output| {
            capture.rewind()?;
            let mut combined = Vec::new();
            capture.read_to_end(&mut combined)?;
            Ok(Output {
                status: output.status,
                stdout: combined,
                stderr: Vec::new(),
            })
        });
        drop(capture);
        let _ = std::fs::remove_file(&capture_path);
        // _post_phase_emptydir_cleanup (doebuild.py:2501-2503).
        let _ = std::fs::remove_dir_all(build_dir.join("empty"));

        match output {
            Ok(out) => {
                let (_phase_log, mut build_log) =
                    match self.write_phase_logs(&phase_env, func, &out) {
                        Ok(logs) => logs,
                        Err(error) => {
                            return PhaseOutcome {
                                exit_code: None,
                                phase,
                                success: false,
                                message: Some(format!("phase {func} log error: {error}")),
                            };
                        }
                    };
                let completed = std::fs::metadata(&exit_file)
                    .is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0);
                if out.status.success() && completed {
                    if let Err(error) = self.save_phase_environment(&phase_env) {
                        return PhaseOutcome {
                            exit_code: None,
                            phase,
                            success: false,
                            message: Some(error),
                        };
                    }
                    if let Err(error) = Self::mark_phase_complete(phase, &phase_env) {
                        return PhaseOutcome {
                            exit_code: None,
                            phase,
                            success: false,
                            message: Some(error),
                        };
                    }
                    if let Err(error) =
                        Self::remove_control_file(&death_hook_file, "ebuild death-hook file")
                    {
                        return PhaseOutcome {
                            exit_code: None,
                            phase,
                            success: false,
                            message: Some(error),
                        };
                    }
                    return PhaseOutcome {
                        exit_code: None,
                        phase,
                        success: true,
                        message: None,
                    };
                }
                if phase == Phase::SrcTest
                    && completed
                    && env_has_token(&phase_env, "FEATURES", "test-fail-continue")
                {
                    if let Err(error) = Self::mark_tested(&phase_env) {
                        return PhaseOutcome {
                            exit_code: None,
                            phase,
                            success: false,
                            message: Some(error),
                        };
                    }
                    let message = format!(
                        "test phase failed but FEATURES=test-fail-continue is enabled (log: {})",
                        build_log.display()
                    );
                    let _ = self.append_build_log(&phase_env, &build_log, &message);
                    let _ = Self::remove_control_file(&death_hook_file, "ebuild death-hook file");
                    return PhaseOutcome {
                        exit_code: None,
                        phase,
                        success: true,
                        message: Some(message),
                    };
                }
                let fail_clean = env_has_token(&phase_env, "FEATURES", "fail-clean")
                    && !env_has_token(&phase_env, "FEATURES", "noclean");
                let mut fail_clean_log_error = None;
                if fail_clean {
                    match Self::preserve_fail_clean_log(&phase_env, &build_log) {
                        Ok(path) => build_log = path,
                        Err(error) => fail_clean_log_error = Some(error),
                    }
                }
                let status = out.status.code().map_or_else(
                    || "terminated by signal".to_string(),
                    |code| format!("status {code}"),
                );
                let stderr = String::from_utf8_lossy(&out.stderr);
                let stdout = String::from_utf8_lossy(&out.stdout);
                let detail = if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    stderr.trim()
                };
                let package = format!(
                    "{}/{}",
                    phase_env.get("CATEGORY").map_or("unknown", String::as_str),
                    phase_env.get("PF").map_or("unknown", String::as_str)
                );
                let phase_name = phase_env.get("EBUILD_PHASE").map_or(func, String::as_str);
                let reason = if completed {
                    format!("phase {func} failed with {status}: {detail}")
                } else {
                    format!("phase {func} exited unexpectedly with {status}: {detail}")
                };
                let mut summary = format!(
                    "ERROR: {package} failed ({phase_name} phase): {reason}. The complete build log is located at '{}'.",
                    build_log.display()
                );
                if let Some(error) = fail_clean_log_error {
                    summary.push_str(&format!(" fail-clean skipped: {error}"));
                } else if fail_clean && let Err(error) = Self::fail_clean(&phase_env) {
                    summary.push_str(&format!(" fail-clean error: {error}"));
                }
                PhaseOutcome {
                    exit_code: out.status.code(),
                    phase,
                    success: false,
                    message: Some(summary),
                }
            }
            Err(err) => PhaseOutcome {
                exit_code: None,
                phase,
                success: false,
                message: Some(format!("failed to spawn bash for {func}: {err}")),
            },
        }
    }
}
