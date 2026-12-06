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
pub mod executor;
pub mod file_copy;
pub mod gpkg;
pub mod manifest;
pub mod matching;
pub mod news;
pub mod preserved_libs;
pub mod profile;
pub mod quickpkg;
pub mod repository;
mod repository_bash;
pub mod resolver;
pub mod runtime_baseline;
pub mod session;
mod session_binpkg;
mod session_binpkg_archive;
mod session_fetch;
mod session_targets;
pub mod sets;
pub mod socks5;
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
    let command_line = cli::EmergeRequest::parse(argv.iter().cloned()).map_err(RunError::Cli)?;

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

    let config_root = command_line.options.config_root.as_deref().map_or_else(
        || std::env::var_os("PORTAGE_CONFIGROOT").map_or_else(|| PathBuf::from("/"), PathBuf::from),
        PathBuf::from,
    );
    let eroot = command_line.options.root.as_deref().map_or_else(
        || std::env::var_os("ROOT").map_or_else(|| PathBuf::from("/"), PathBuf::from),
        PathBuf::from,
    );

    // Configured defaults cannot redirect the session selected by explicit argv.
    let session = session::Session::load(&config_root, &eroot).map_err(RunError::Session)?;
    let default_opts = session
        .variables
        .get("EMERGE_DEFAULT_OPTS")
        .map_or("", String::as_str);
    let request =
        cli::EmergeRequest::parse_with_default_opts(argv, default_opts).map_err(RunError::Cli)?;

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
    if request.action == cli::EmergeAction::Merge
        && request.raw_args.is_empty()
        && !request.options.resume
        && !request.options.skipfirst
    {
        print!("{}", cli::usage_banner(colored));
        return Ok(1);
    }

    let resolution_failed = request.action == cli::EmergeAction::Merge
        && !request.options.resume
        && session.resolve(&request).error.is_some();
    let output = session.dispatch(&request);
    let dispatch_failed = output.lines().any(|line| line.starts_with("!!!"));
    print!("{output}");
    Ok(i32::from(resolution_failed || dispatch_failed))
}
