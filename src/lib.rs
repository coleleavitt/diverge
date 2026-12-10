pub mod atom;
pub mod binrepo;
pub mod cli;
pub mod color;
pub mod config;
pub mod dbapi;
pub mod dep;
pub mod depgraph;
pub mod digraph;
pub mod dynlibs;
pub mod env_update;
pub mod executor;
pub mod file_copy;
pub mod gpkg;
pub mod manifest;
pub mod matching;
pub mod news;
mod parallel;
pub mod preserved_libs;
pub mod profile;
mod pyregex;
pub mod pyset;
pub mod quickpkg;
pub mod repository;
mod repository_bash;
pub mod resolver;
pub mod runtime;
pub mod runtime_baseline;
mod search;
pub mod session;
mod session_binpkg;
mod session_binpkg_archive;
mod session_build_info;
mod session_depclean;
mod session_depend_phase;
mod session_fetch;
mod session_phase_env;
mod session_repo_revisions;
mod session_resume;
mod session_slot_conflict;
mod session_targets;
mod session_unmerge;
pub mod sets;
mod sets_conf;
pub mod slot_conflict;
pub mod socks5;
pub mod status;
pub mod sync;
pub mod tbz2;
pub mod update;
pub mod util;
pub mod vardb;
pub mod version;
pub mod xattr;
pub mod xpak;

use std::path::PathBuf;

/// Top-level dispatch error.
#[derive(Debug)]
pub enum RunError {
    Cli(cli::CliError),
    Session(session::SessionError),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cli(e) => write!(f, "{e:?}"),
            Self::Session(e) => write!(f, "{e}"),
        }
    }
}

impl RunError {
    /// The process exit status for this error: `2` for argparse usage errors
    /// (`ArgumentParser.error` calls `sys.exit(2)`), `1` otherwise.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Cli(e) if e.is_usage_error() => 2,
            _ => 1,
        }
    }

    /// The text written to stderr for this error. Argparse usage errors use
    /// argparse's `usage: ...` / `<prog>: error: <message>` shape.
    // The usage line lists emerge's options in argparse registration order;
    // the action options come from a frozenset, whose order is fixed by the
    // PYTHONHASHSEED=0 the harness sets.
    pub fn stderr_text(&self) -> String {
        match self {
            Self::Cli(e) if e.is_usage_error() => {
                // argparse's print_usage, then "<prog>: error: <message>".
                let prog = cli::program_name();
                let indent = "usage: ".len() + prog.len() + 1;
                let parts = cli::usage_parts(indent);
                format!("usage: {prog} {parts}\n{prog}: error: {e}\n")
            }
            Self::Cli(e) => match e.emerge_stderr() {
                Some(text) => text,
                None => format!("diverge: {self}\n"),
            },
            _ => format!("diverge: {self}\n"),
        }
    }
}

/// Parses an emerge-style argument list into a request (no execution).
pub fn parse<I, S>(args: I) -> Result<cli::EmergeRequest, cli::CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    cli::EmergeRequest::parse(args)
}

/// Parses and runs an emerge request end-to-end against a config root, printing
/// to stdout and returning the process exit code (0 on success).
///
/// Matches emerge's top-level behavior:
/// - **no arguments** -> print the usage banner and exit `1`;
/// - **`--help`/`-h`** -> print the usage banner and exit `0`;
/// - otherwise load the config root and dispatch the action.
///
/// The roots default to the host `/` but honor `PORTAGE_CONFIGROOT` and `ROOT`
/// from the environment so tests (and prefix installs) can point at an isolated
/// tree. Non-pretend merges execute through the session/executor pipeline, while
/// mutating actions are still gated against the host root unless explicitly
/// overridden.
pub fn run<I, S>(args: I) -> Result<i32, RunError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let argv: Vec<String> = args.into_iter().map(Into::into).collect();
    binrepo::in_emerge_run(|| run_argv(argv))
}

/// [`run`] for the collected arguments, inside one emerge run.
fn run_argv(argv: Vec<String>) -> Result<i32, RunError> {
    search::set_locale_from_environment();
    // emerge_main's first, silent parse_opts pass: only the options that
    // locate the config matter here. The search-term and target checks belong
    // to run_action/action_search, after the second pass below.
    let command_line = cli::EmergeRequest::parse_emerge_preliminary(argv.iter().cloned())
        .map_err(RunError::Cli)?;

    // Resolve the `--color y|n` policy (else auto) into a single colorize flag.
    let color_mode = match command_line.options.color {
        cli::YesNo::Yes => color::ColorMode::Always,
        cli::YesNo::No => color::ColorMode::Never,
        cli::YesNo::Unset => color::ColorMode::Auto,
    };
    let colored = color::should_colorize(color_mode);

    // `--help`/`-h` prints usage and exits 0, without loading any config.
    if command_line.action == cli::EmergeAction::Help {
        print!("{}", cli::usage_banner(colored));
        return Ok(0);
    }

    let (config_root, eroot, eprefix) = session_roots(
        command_line.options.config_root.as_deref(),
        command_line.options.root.as_deref(),
        |name| std::env::var_os(name),
    );

    // `--status` is answered from the first pass too, without the config.
    if command_line.action == cli::EmergeAction::Status {
        let snapshots = status::read_snapshots(std::path::Path::new(status::STATUS_DIR));
        if let Some(hint) = status::missing_feature_hint(&snapshots) {
            eprint!("{hint}");
            return Ok(1);
        }
        print!("{}", status::format_snapshots(&snapshots));
        return Ok(0);
    }

    // Configured defaults cannot redirect the session selected by explicit argv.
    let session =
        session::Session::load_with_depcachedir(
            &config_root,
            &eroot,
            std::env::var_os("PORTAGE_DEPCACHEDIR")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
        )
        .map_err(RunError::Session)?
        .with_eprefix(eprefix)
        .with_calling_environment(std::env::vars_os().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        }));
    let default_opts = session
        .variables
        .get("EMERGE_DEFAULT_OPTS")
        .map_or("", String::as_str);
    // The second parse_opts, then run_action's checks (EmergeRequest::
    // run_action_checks): --pkg-format, action_search's missing search
    // terms, then the targets.
    let mut request = match cli::EmergeRequest::parse_with_default_opts(argv, default_opts) {
        Ok(request) => request,
        Err(cli::CliError::MissingSearchTerm) => return Ok(missing_search_terms()),
        Err(error) => return cli_failure(error),
    };
    if session
        .configured_tokens("FEATURES")
        .iter()
        .any(|feature| feature == "getbinpkg")
    {
        request.apply_getbinpkg_feature();
    }

    let color_mode = match request.options.color {
        cli::YesNo::Yes => color::ColorMode::Always,
        cli::YesNo::No => color::ColorMode::Never,
        cli::YesNo::Unset => color::ColorMode::Auto,
    };
    let colored = color::should_colorize(color_mode);
    if request.action == cli::EmergeAction::Help {
        print!("{}", cli::usage_banner(colored));
        return Ok(0);
    }
    // run_action's early checks (--resume arguments, set expansion,
    // --tree/--columns, --emptytree/--noreplace, --ask without a terminal,
    // actions.py:4129-4198) come before the usage it prints for an empty
    // merge (:4222-4228).
    if let Some((output, problems, status)) = session.run_action_prechecks(&request) {
        print!("{output}");
        eprint!("{problems}");
        return Ok(status);
    }
    if request.action == cli::EmergeAction::Merge
        && request.raw_args.is_empty()
        && !request.options.resume
        && !request.options.skipfirst
    {
        print!("{}", cli::usage_banner(colored));
        return Ok(1);
    }

    let resolution_failed = || {
        request.action == cli::EmergeAction::Merge
            && !request.options.resume
            && session.resolve(&request).error.is_some()
    };
    // The resolution only matters when dispatch leaves the status to the
    // caller. A --pretend dispatch changes nothing on disk, so it can be
    // resolved afterwards, only then; a real merge is resolved before it
    // changes the tree.
    let resolved_first = (!request.options.pretend).then(resolution_failed);
    let (output, problems, status) = session.dispatch_checked_streams_status(&request);
    print!("{output}");
    eprint!("{problems}");
    if let Some(status) = status {
        return Ok(status);
    }
    let dispatch_failed = output
        .lines()
        .chain(problems.lines())
        .any(|line| line.starts_with("!!!"));
    let resolution_failed = resolved_first.unwrap_or_else(resolution_failed);
    Ok(i32::from(resolution_failed || dispatch_failed))
}

/// `emerge --search` without a term: `_emerge.actions.action_search` prints
/// "emerge: no search terms provided." to stdout and returns, so emerge exits 0.
fn missing_search_terms() -> i32 {
    println!("{}: no search terms provided.", cli::program_name());
    0
}

/// Writes the stderr text emerge prints for a rejected command line and
/// returns its exit code 1, or hands back errors emerge reports otherwise.
fn cli_failure(error: cli::CliError) -> Result<i32, RunError> {
    match error.portage_stderr() {
        Some(text) => {
            eprint!("{text}");
            Ok(1)
        }
        None => Err(RunError::Cli(error)),
    }
}

/// The config root and install root (EROOT) a run uses.
///
/// Mirrors Portage's `LocationsManager`: `EPREFIX` comes from
/// `PORTAGE_OVERRIDE_EPREFIX` (empty or `/` means none), the config root is
/// `--config-root`, else `PORTAGE_CONFIGROOT`, else `EPREFIX/`, and EROOT is
/// `--root` (else `ROOT`, else `/`) with `EPREFIX` appended.
fn session_roots(
    config_root: Option<&str>,
    root: Option<&str>,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> (PathBuf, PathBuf, String) {
    let eprefix = env("PORTAGE_OVERRIDE_EPREFIX")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty() && p != std::path::Path::new("/"));
    let config_root = config_root.map(PathBuf::from).unwrap_or_else(|| {
        env("PORTAGE_CONFIGROOT")
            .map(PathBuf::from)
            .or_else(|| eprefix.clone())
            .unwrap_or_else(|| PathBuf::from("/"))
    });
    let root = root
        .map(PathBuf::from)
        .or_else(|| env("ROOT").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/"));
    let eroot = match &eprefix {
        Some(prefix) => root.join(prefix.strip_prefix("/").unwrap_or(prefix)),
        None => root,
    };
    let eprefix = eprefix
        .map(|prefix| prefix.to_string_lossy().trim_end_matches('/').to_string())
        .unwrap_or_default();
    (config_root, eroot, eprefix)
}

#[cfg(test)]
mod session_roots_tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::session_roots;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn defaults_to_the_host_root() {
        let roots = session_roots(None, None, env(&[]));
        assert_eq!(
            roots,
            (PathBuf::from("/"), PathBuf::from("/"), String::new())
        );
    }

    #[test]
    fn override_eprefix_moves_both_roots() {
        // portage/package/ebuild/_config/LocationsManager.py: config_root
        // defaults to EPREFIX + "/", eroot is ROOT + EPREFIX.
        let roots = session_roots(None, None, env(&[("PORTAGE_OVERRIDE_EPREFIX", "/tmp/p")]));
        assert_eq!(
            roots,
            (
                PathBuf::from("/tmp/p"),
                PathBuf::from("/tmp/p"),
                "/tmp/p".to_string()
            )
        );
        let roots = session_roots(
            None,
            None,
            env(&[
                ("PORTAGE_OVERRIDE_EPREFIX", "/tmp/p"),
                ("ROOT", "/mnt/target"),
            ]),
        );
        assert_eq!(
            roots,
            (
                PathBuf::from("/tmp/p"),
                PathBuf::from("/mnt/target/tmp/p"),
                "/tmp/p".to_string()
            )
        );
    }

    #[test]
    fn slash_or_empty_eprefix_is_no_prefix() {
        for prefix in ["/", ""] {
            let roots = session_roots(None, None, env(&[("PORTAGE_OVERRIDE_EPREFIX", prefix)]));
            assert_eq!(
                roots,
                (PathBuf::from("/"), PathBuf::from("/"), String::new())
            );
        }
    }

    #[test]
    fn explicit_roots_win_over_the_environment() {
        let vars = [("PORTAGE_CONFIGROOT", "/cfg"), ("ROOT", "/r")];
        assert_eq!(
            session_roots(Some("/c"), Some("/x"), env(&vars)),
            (PathBuf::from("/c"), PathBuf::from("/x"), String::new())
        );
        assert_eq!(
            session_roots(None, None, env(&vars)),
            (PathBuf::from("/cfg"), PathBuf::from("/r"), String::new())
        );
    }
}
