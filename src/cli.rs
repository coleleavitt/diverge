//! emerge-compatible command-line request parsing.
//!
//! This grows the toy parser into the full emerge surface: the action set,
//! boolean options, the `y/n`-valued options (`--ask`, `--quiet`, ...), the
//! integer-valued options (`--jobs`, `--deep`), the short-option map and
//! bundled short flags (`-pv`), and `--opt=value` forms — mirroring
//! `research/portage/lib/_emerge/main.py` (`actions`, `options`,
//! `shortmapping`, `argument_options`).
//!
//! Parsing is split from execution: this module produces a typed
//! [`EmergeRequest`]; the actions layer (and resolver/executor) consume it.

use crate::atom::{Atom, AtomParseOptions, DEPENDENCY_ATOM_OPTIONS};

/// The top-level emerge action. Exactly one action is in effect per request;
/// the default is [`EmergeAction::Merge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmergeAction {
    Merge,
    Deselect,
    Sync,
    Metadata,
    Search,
    Info,
    Depclean,
    Unmerge,
    Prune,
    Clean,
    RageClean,
    Config,
    ListSets,
    CheckNews,
    Regen,
    Version,
    Help,
    Moo,
}

impl EmergeAction {
    /// True when this action operates on a package list (and therefore
    /// validates/keeps atom targets).
    /// Whether the action checks its arguments itself instead of through
    /// this target check. `action_uninstall` validates the unmerge arguments
    /// after set expansion with `ignore_missing_eq` ("For backward compat,
    /// leading '=' is not required"), and expands `cat/pkg` wildcards; a
    /// prior `is_valid_package_atom` check would reject both, which the
    /// legacy accepts (`-pC cat/pkg-1` and `-pC */pkg` unmerge). Session's
    /// unmerge path reports invalid ones in action_uninstall's words.
    fn validates_own_targets(self) -> bool {
        matches!(self, Self::Unmerge)
    }

    fn takes_targets(self) -> bool {
        matches!(
            self,
            Self::Merge
                | Self::Deselect
                | Self::Depclean
                | Self::Unmerge
                | Self::Prune
                | Self::Clean
                | Self::RageClean
                | Self::Config
        )
    }

    /// True when this action accepts free-form (non-atom) terms, like search.
    fn takes_free_terms(self) -> bool {
        matches!(self, Self::Search | Self::Sync)
    }
}

/// A tri-state y/n option that may be unset, defaulting per emerge semantics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum YesNo {
    #[default]
    Unset,
    Yes,
    No,
}

impl YesNo {
    fn parse_y_or_n(value: &str) -> Option<Self> {
        match value {
            "y" => Some(Self::Yes),
            "n" => Some(Self::No),
            _ => None,
        }
    }

    fn parse_true_y_or_n(value: &str) -> Option<Self> {
        match value {
            "True" | "y" => Some(Self::Yes),
            "n" => Some(Self::No),
            _ => None,
        }
    }

    pub fn is_yes(self) -> bool {
        matches!(self, Self::Yes)
    }
}

/// The normalized `--root-deps` mode from Portage's `True|rdeps` choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootDeps {
    All,
    Runtime,
}

/// Valid names from Portage's `_SUBMODULE_PATH_MAP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncSubmodule {
    Glsa,
    News,
    Profiles,
}

/// The full set of parsed emerge options.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EmergeOptions {
    // Boolean flags.
    pub alphabetical: bool,
    pub ask_enter_invalid: bool,
    pub noreplace: bool,
    pub update: bool,
    pub update_if_installed: bool,
    pub deep: bool,
    pub newuse: bool,
    pub changed_use: bool,
    pub oneshot: bool,
    pub onlydeps: bool,
    pub nodeps: bool,
    pub emptytree: bool,
    pub usepkg: bool,
    pub usepkgonly: bool,
    pub buildpkg: bool,
    pub buildpkgonly: bool,
    pub fetchonly: bool,
    pub pretend: bool,
    pub verbose: bool,
    pub columns: bool,
    pub tree: bool,
    pub resume: bool,
    pub skipfirst: bool,
    pub debug: bool,
    pub digest: bool,
    pub selective: bool,
    pub complete_graph: bool,
    pub keep_going: bool,
    pub ignore_default_opts: bool,
    pub newrepo: bool,
    pub nobindeps: bool,
    pub noconfmem: bool,
    pub nospinner: bool,
    pub fetch_all_uri: bool,
    pub quiet_repo_display: bool,
    pub quiet_unmerge_warn: bool,
    pub searchdesc: bool,
    pub unordered_display: bool,
    pub verbose_conflicts: bool,
    // y/n-valued options.
    pub alert: YesNo,
    pub ask: YesNo,
    pub binpkg_changed_deps: YesNo,
    pub binpkg_respect_use: YesNo,
    pub buildpkg_value: YesNo,
    pub changed_deps: YesNo,
    pub changed_deps_report: YesNo,
    pub changed_slot: YesNo,
    pub complete_graph_value: YesNo,
    pub complete_graph_if_new_use: YesNo,
    pub complete_graph_if_new_ver: YesNo,
    pub depclean_lib_check: YesNo,
    pub deselect: YesNo,
    pub dynamic_deps: YesNo,
    pub fail_clean: YesNo,
    pub fuzzy_search: YesNo,
    pub ignore_built_slot_operator_deps: YesNo,
    pub ignore_soname_deps: YesNo,
    pub ignore_world: YesNo,
    pub implicit_system_deps: YesNo,
    pub keep_going_value: YesNo,
    pub misspell_suggestions: YesNo,
    pub onlydeps_with_ideps: YesNo,
    pub onlydeps_with_rdeps: YesNo,
    pub package_moves: YesNo,
    pub quickpkg_direct: YesNo,
    pub quiet: YesNo,
    pub quiet_build: YesNo,
    pub quiet_fail: YesNo,
    pub read_news: YesNo,
    pub regex_search_auto: YesNo,
    pub search_index: YesNo,
    pub select: YesNo,
    pub selective_value: YesNo,
    pub autounmask: YesNo,
    pub autounmask_backtrack: YesNo,
    pub autounmask_continue: YesNo,
    pub autounmask_only: YesNo,
    pub autounmask_license: YesNo,
    pub autounmask_unrestricted_atoms: YesNo,
    pub autounmask_use: YesNo,
    pub autounmask_keep_keywords: YesNo,
    pub autounmask_keep_masks: YesNo,
    pub autounmask_write: YesNo,
    /// Internal state, not a command-line option: set by the merge action once
    /// `--autounmask-continue` has written the keyword changes, so the
    /// resolution that follows sees them (actions.py action_build re-runs the
    /// depgraph with the changed config). backtrack_depgraph itself never
    /// applies autounmask changes.
    pub autounmask_continue_applied: bool,
    pub getbinpkg: YesNo,
    pub getbinpkgonly: YesNo,
    pub usepkg_value: YesNo,
    pub usepkgonly_value: YesNo,
    pub use_ebuild_visibility: YesNo,
    pub usepkg_exclude_live: YesNo,
    pub verbose_value: YesNo,
    pub verbose_missing_ebuilds: YesNo,
    pub verbose_slot_rebuilds: YesNo,
    pub rebuild_if_new_slot: YesNo,
    pub rebuild_if_new_rev: YesNo,
    pub rebuild_if_new_ver: YesNo,
    pub rebuild_if_unbuilt: YesNo,
    pub rebuilt_binaries: YesNo,
    pub with_bdeps: YesNo,
    pub with_bdeps_auto: YesNo,
    pub with_test_deps: YesNo,
    /// `--reinstall changed-use` (the only documented value).
    pub reinstall: Option<String>,
    /// `--color < y | n >`: force colored output on/off (default: auto).
    pub color: YesNo,
    // integer-valued options.
    pub backtrack: Option<u64>,
    pub deep_depth: Option<u64>,
    pub jobs: Option<i64>,
    pub jobs_auto: YesNo,
    pub jobs_tmpdir_require_free_gb: Option<i64>,
    pub load_average: Option<u32>,
    pub load_average_limit: Option<f64>,
    pub load_average_requested: bool,
    pub rebuilt_binaries_timestamp: Option<u64>,
    pub search_similarity: Option<f64>,
    // Required string-valued environment and package-format overrides.
    pub accept_properties: Option<String>,
    pub accept_restrict: Option<String>,
    pub config_root: Option<String>,
    pub prefix: Option<String>,
    pub pkg_format: Option<String>,
    pub quickpkg_direct_root: Option<String>,
    pub root: Option<String>,
    pub root_deps: Option<RootDeps>,
    pub sysroot: Option<String>,
    // Repeatable package-list controls (`argparse` action="append").
    pub buildpkg_exclude: Vec<String>,
    pub exclude: Vec<String>,
    pub getbinpkg_exclude: Vec<String>,
    pub getbinpkg_include: Vec<String>,
    pub reinstall_atoms: Vec<String>,
    pub rebuild_exclude: Vec<String>,
    pub rebuild_ignore: Vec<String>,
    pub sync_submodule: Vec<SyncSubmodule>,
    pub usepkg_exclude: Vec<String>,
    pub usepkg_include: Vec<String>,
    pub useoldpkg_atoms: Vec<String>,
}

/// A fully parsed emerge invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct EmergeRequest {
    pub action: EmergeAction,
    pub options: EmergeOptions,
    /// Validated atom targets (for actions that take atoms).
    pub targets: Vec<Atom>,
    /// The raw target strings as given on the command line.
    pub raw_targets: Vec<String>,
    /// Package set names referenced as `@name` targets (e.g. `@world`).
    pub sets: Vec<String>,
    /// Original free arguments, preserving order and `@set` spelling.
    pub raw_args: Vec<String>,
}

/// A structured CLI parse error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    MissingSearchTerm,
    UnexpectedTarget {
        action: EmergeAction,
        target: String,
    },
    UnknownOption(String),
    AmbiguousOption {
        option: String,
        candidates: Vec<String>,
    },
    MissingOptionValue {
        option: String,
    },
    InvalidDefaultOptions(String),
    InvalidTarget {
        target: String,
        reason: String,
    },
    InvalidOptionValue {
        option: String,
        value: String,
    },
    MultipleActions {
        first: EmergeAction,
        second: EmergeAction,
    },
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingSearchTerm => f.write_str("argument --search/-s: expected a term"),
            Self::UnexpectedTarget { action, target } => {
                write!(f, "unexpected argument {target:?} for {action:?}")
            }
            Self::UnknownOption(option) => write!(f, "unrecognized arguments: {option}"),
            Self::AmbiguousOption { option, candidates } => write!(
                f,
                "ambiguous option: {option} could match {}",
                candidates.join(", ")
            ),
            Self::MissingOptionValue { option } => {
                write!(f, "argument {option}: expected one argument")
            }
            Self::InvalidDefaultOptions(error) => {
                write!(f, "invalid EMERGE_DEFAULT_OPTS: {error}")
            }
            Self::InvalidTarget { target, reason } => {
                write!(f, "invalid package atom {target:?}: {reason}")
            }
            Self::InvalidOptionValue { option, value } if value.is_empty() => {
                write!(f, "argument {option}: expected one argument")
            }
            Self::InvalidOptionValue { option, value } => match usage_choices(option) {
                // argparse's _check_value: "argument <option strings>: invalid
                // choice: <repr> (choose from <repr>, ...)".
                Some(choices) => write!(
                    f,
                    "argument {}: invalid choice: {} (choose from {})",
                    argument_label(option),
                    python_str_repr(value),
                    choices.map(python_str_repr).collect::<Vec<_>>().join(", ")
                ),
                // Checks `_emerge.main.parse_opts` makes after argparse, each
                // reported through parser.error with a trailing newline.
                None => match option.as_str() {
                    "--search-similarity" => {
                        let reason = if parse_float(value).is_some() {
                            "not between 0 and 100"
                        } else {
                            "not a number"
                        };
                        writeln!(f, "Invalid {option} parameter ({reason}): '{value}'")
                    }
                    "--backtrack"
                    | "--deep"
                    | "--jobs"
                    | "--jobs-tmpdir-require-free-gb"
                    | "--load-average"
                    | "--rebuilt-binaries-timestamp" => {
                        writeln!(f, "Invalid {option} parameter: '{value}'")
                    }
                    // An atom-list option's value is its rejected atoms, joined
                    // by ",", as `_find_bad_atoms` reports them.
                    "--buildpkg-exclude" => {
                        writeln!(f, "Invalid Atom(s) in {option} parameter: '{value}'")
                    }
                    _ if STRICT_ATOM_LIST_OPTIONS.contains(&option.as_str()) => writeln!(
                        f,
                        "Invalid Atom(s) in {option} parameter: '{value}' (only package names and slot atoms (with wildcards) allowed)"
                    ),
                    // argparse's store_true actions reject `--flag=value`.
                    _ if action_for(option).is_some() || is_switch(option) => write!(
                        f,
                        "argument {}: ignored explicit argument {}",
                        argument_label(option),
                        python_str_repr(value)
                    ),
                    _ => write!(f, "invalid value {value:?} for {option}"),
                },
            },
            Self::MultipleActions { first, second } => {
                write!(f, "multiple actions requested: {first:?} and {second:?}")
            }
        }
    }
}

impl std::error::Error for CliError {}

impl CliError {
    /// The stderr text emerge writes for this error, when it rejects the
    /// command after parsing its options. `actions.run_action` checks every
    /// target with `is_valid_package_atom(x, allow_repo=True)` and, for one
    /// that is neither a set nor a valid atom, writes two `!!!` lines with
    /// `writemsg_level` and returns 1.
    pub fn portage_stderr(&self) -> Option<String> {
        match self {
            Self::InvalidTarget { target, .. } => Some(format!(
                "!!! '{target}' is not a valid package atom.\n!!! Please check {}(5) for full details.\n",
                INVALID_ATOM_MAN_PAGE
            )),
            _ => None,
        }
    }

    /// Whether upstream reports this error through `argparse.ArgumentParser.error`
    /// (unknown or ambiguous options, a missing or rejected option value),
    /// which prints the usage plus `emerge: error: <message>` to stderr and
    /// exits with status 2. Errors Portage raises itself after parsing (multiple
    /// actions, invalid atoms, missing search terms) are not argparse errors.
    pub fn is_usage_error(&self) -> bool {
        matches!(
            self,
            Self::UnknownOption(_)
                | Self::AmbiguousOption { .. }
                | Self::MissingOptionValue { .. }
                | Self::InvalidOptionValue { .. }
        )
    }
}

/// The man page `run_action` points to for atom syntax.
const INVALID_ATOM_MAN_PAGE: &str = "ebuild";

/// Long option strings registered by Portage's `argparse.ArgumentParser`, in
/// registration order. Exact matches win; otherwise argparse accepts only a
/// unique prefix and reports every matching registered spelling.
const LONG_OPTIONS: &[&str] = &[
    "--clean",
    "--check-news",
    "--config",
    "--depclean",
    "--help",
    "--info",
    "--list-sets",
    "--metadata",
    "--moo",
    "--prune",
    "--rage-clean",
    "--regen",
    "--search",
    "--sync",
    "--unmerge",
    "--version",
    "--alphabetical",
    "--ask-enter-invalid",
    "--buildpkgonly",
    "--changed-use",
    "--columns",
    "--debug",
    "--digest",
    "--emptytree",
    "--verbose-conflicts",
    "--fetchonly",
    "--fetch-all-uri",
    "--ignore-default-opts",
    "--noconfmem",
    "--newrepo",
    "--newuse",
    "--nobindeps",
    "--nodeps",
    "--noreplace",
    "--nospinner",
    "--oneshot",
    "--onlydeps",
    "--pretend",
    "--quiet-repo-display",
    "--quiet-unmerge-warn",
    "--resume",
    "--searchdesc",
    "--skipfirst",
    "--tree",
    "--unordered-display",
    "--update",
    "--update-if-installed",
    "--cols",
    "--skip-first",
    "--alert",
    "--ask",
    "--autounmask",
    "--autounmask-backtrack",
    "--autounmask-continue",
    "--autounmask-only",
    "--autounmask-license",
    "--autounmask-unrestricted-atoms",
    "--autounmask-use",
    "--autounmask-keep-keywords",
    "--autounmask-keep-masks",
    "--autounmask-write",
    "--accept-properties",
    "--accept-restrict",
    "--backtrack",
    "--binpkg-changed-deps",
    "--buildpkg",
    "--buildpkg-exclude",
    "--changed-deps",
    "--changed-deps-report",
    "--changed-slot",
    "--config-root",
    "--color",
    "--complete-graph",
    "--complete-graph-if-new-use",
    "--complete-graph-if-new-ver",
    "--deep",
    "--depclean-lib-check",
    "--deselect",
    "--dynamic-deps",
    "--exclude",
    "--fail-clean",
    "--fuzzy-search",
    "--ignore-built-slot-operator-deps",
    "--ignore-soname-deps",
    "--ignore-world",
    "--implicit-system-deps",
    "--jobs",
    "--jobs-tmpdir-require-free-gb",
    "--keep-going",
    "--load-average",
    "--misspell-suggestions",
    "--with-bdeps",
    "--with-bdeps-auto",
    "--reinstall",
    "--reinstall-atoms",
    "--binpkg-respect-use",
    "--getbinpkg",
    "--getbinpkgonly",
    "--getbinpkg-exclude",
    "--getbinpkg-include",
    "--usepkg-exclude",
    "--usepkg-include",
    "--onlydeps-with-ideps",
    "--onlydeps-with-rdeps",
    "--rebuild-exclude",
    "--rebuild-ignore",
    "--package-moves",
    "--prefix",
    "--pkg-format",
    "--quickpkg-direct",
    "--quickpkg-direct-root",
    "--quiet",
    "--quiet-build",
    "--quiet-fail",
    "--read-news",
    "--rebuild-if-new-slot",
    "--rebuild-if-new-rev",
    "--rebuild-if-new-ver",
    "--rebuild-if-unbuilt",
    "--rebuilt-binaries",
    "--rebuilt-binaries-timestamp",
    "--regex-search-auto",
    "--root",
    "--root-deps",
    "--search-index",
    "--search-similarity",
    "--select",
    "--selective",
    "--sync-submodule",
    "--sysroot",
    "--use-ebuild-visibility",
    "--useoldpkg-atoms",
    "--usepkg",
    "--usepkgonly",
    "--usepkg-exclude-live",
    "--verbose",
    "--verbose-missing-ebuilds",
    "--verbose-slot-rebuilds",
    "--with-test-deps",
];

/// The optional actions of the argparse parser built by Portage's
/// `_emerge.main.parse_opts`, in `parser._actions` order: the `actions`
/// frozenset (iterated in CPython's order under PYTHONHASHSEED=0), the
/// `options` list, `shortmapping`, `longopt_aliases` and
/// `argument_options`. Each entry is the first option string and the
/// metavar argparse shows after it (empty for store_true flags).
const USAGE_ACTIONS: &[(&str, &str)] = &[
    ("--config", ""),
    ("--list-sets", ""),
    ("--regen", ""),
    ("--moo", ""),
    ("--depclean", ""),
    ("--rage-clean", ""),
    ("--help", ""),
    ("--metadata", ""),
    ("--version", ""),
    ("--unmerge", ""),
    ("--check-news", ""),
    ("--clean", ""),
    ("--sync", ""),
    ("--search", ""),
    ("--prune", ""),
    ("--info", ""),
    ("--alphabetical", ""),
    ("--ask-enter-invalid", ""),
    ("--buildpkgonly", ""),
    ("--changed-use", ""),
    ("--columns", ""),
    ("--debug", ""),
    ("--digest", ""),
    ("--emptytree", ""),
    ("--verbose-conflicts", ""),
    ("--fetchonly", ""),
    ("--fetch-all-uri", ""),
    ("--ignore-default-opts", ""),
    ("--noconfmem", ""),
    ("--newrepo", ""),
    ("--newuse", ""),
    ("--nobindeps", ""),
    ("--nodeps", ""),
    ("--noreplace", ""),
    ("--nospinner", ""),
    ("--oneshot", ""),
    ("--onlydeps", ""),
    ("--pretend", ""),
    ("--quiet-repo-display", ""),
    ("--quiet-unmerge-warn", ""),
    ("--resume", ""),
    ("--searchdesc", ""),
    ("--skipfirst", ""),
    ("--tree", ""),
    ("--unordered-display", ""),
    ("--update", ""),
    ("--update-if-installed", ""),
    ("-1", ""),
    ("-B", ""),
    ("-c", ""),
    ("-C", ""),
    ("-d", ""),
    ("-e", ""),
    ("-f", ""),
    ("-F", ""),
    ("-h", ""),
    ("-n", ""),
    ("-N", ""),
    ("-o", ""),
    ("-O", ""),
    ("-p", ""),
    ("-P", ""),
    ("-r", ""),
    ("-s", ""),
    ("-S", ""),
    ("-t", ""),
    ("-u", ""),
    ("-U", ""),
    ("-V", ""),
    ("--cols", ""),
    ("--skip-first", ""),
    ("--alert", "{True,y,n}"),
    ("--ask", "{True,y,n}"),
    ("--autounmask", "{True,y,n}"),
    ("--autounmask-backtrack", "{y,n}"),
    ("--autounmask-continue", "{True,y,n}"),
    ("--autounmask-only", "{True,y,n}"),
    ("--autounmask-license", "{y,n}"),
    ("--autounmask-unrestricted-atoms", "{True,y,n}"),
    ("--autounmask-use", "{y,n}"),
    ("--autounmask-keep-keywords", "{True,y,n}"),
    ("--autounmask-keep-masks", "{True,y,n}"),
    ("--autounmask-write", "{True,y,n}"),
    ("--accept-properties", "ACCEPT_PROPERTIES"),
    ("--accept-restrict", "ACCEPT_RESTRICT"),
    ("--backtrack", "BACKTRACK"),
    ("--binpkg-changed-deps", "{True,y,n}"),
    ("--buildpkg", "{True,y,n}"),
    ("--buildpkg-exclude", "BUILDPKG_EXCLUDE"),
    ("--changed-deps", "{True,y,n}"),
    ("--changed-deps-report", "{True,y,n}"),
    ("--changed-slot", "{True,y,n}"),
    ("--config-root", "CONFIG_ROOT"),
    ("--color", "{y,n}"),
    ("--complete-graph", "{True,y,n}"),
    ("--complete-graph-if-new-use", "{y,n}"),
    ("--complete-graph-if-new-ver", "{y,n}"),
    ("--deep", "DEEP"),
    ("--depclean-lib-check", "{True,y,n}"),
    ("--deselect", "{True,y,n}"),
    ("--dynamic-deps", "{y,n}"),
    ("--exclude", "EXCLUDE"),
    ("--fail-clean", "{True,y,n}"),
    ("--fuzzy-search", "{True,y,n}"),
    ("--ignore-built-slot-operator-deps", "{y,n}"),
    ("--ignore-soname-deps", "{y,n}"),
    ("--ignore-world", "{True,y,n}"),
    ("--implicit-system-deps", "{y,n}"),
    ("--jobs", "JOBS"),
    (
        "--jobs-tmpdir-require-free-gb",
        "JOBS_TMPDIR_REQUIRE_FREE_GB",
    ),
    ("--keep-going", "{True,y,n}"),
    ("--load-average", "LOAD_AVERAGE"),
    ("--misspell-suggestions", "{y,n}"),
    ("--with-bdeps", "{y,n}"),
    ("--with-bdeps-auto", "{y,n}"),
    ("--reinstall", "{changed-use}"),
    ("--reinstall-atoms", "REINSTALL_ATOMS"),
    ("--binpkg-respect-use", "{True,y,n}"),
    ("--getbinpkg", "{True,y,n}"),
    ("--getbinpkgonly", "{True,y,n}"),
    ("--getbinpkg-exclude", "GETBINPKG_EXCLUDE"),
    ("--getbinpkg-include", "GETBINPKG_INCLUDE"),
    ("--usepkg-exclude", "USEPKG_EXCLUDE"),
    ("--usepkg-include", "USEPKG_INCLUDE"),
    ("--onlydeps-with-ideps", "{True,y,n}"),
    ("--onlydeps-with-rdeps", "{True,y,n}"),
    ("--rebuild-exclude", "REBUILD_EXCLUDE"),
    ("--rebuild-ignore", "REBUILD_IGNORE"),
    ("--package-moves", "{True,y,n}"),
    ("--prefix", "PREFIX"),
    ("--pkg-format", "PKG_FORMAT"),
    ("--quickpkg-direct", "{y,n}"),
    ("--quickpkg-direct-root", "QUICKPKG_DIRECT_ROOT"),
    ("--quiet", "{True,y,n}"),
    ("--quiet-build", "{True,y,n}"),
    ("--quiet-fail", "{True,y,n}"),
    ("--read-news", "{True,y,n}"),
    ("--rebuild-if-new-slot", "{True,y,n}"),
    ("--rebuild-if-new-rev", "{True,y,n}"),
    ("--rebuild-if-new-ver", "{True,y,n}"),
    ("--rebuild-if-unbuilt", "{True,y,n}"),
    ("--rebuilt-binaries", "{True,y,n}"),
    ("--rebuilt-binaries-timestamp", "REBUILT_BINARIES_TIMESTAMP"),
    ("--regex-search-auto", "{y,n}"),
    ("--root", "ROOT"),
    ("--root-deps", "{True,rdeps}"),
    ("--search-index", "{y,n}"),
    ("--search-similarity", "SEARCH_SIMILARITY"),
    ("--select", "{True,y,n}"),
    ("--selective", "{True,y,n}"),
    ("--sync-submodule", "{glsa,news,profiles}"),
    ("--sysroot", "SYSROOT"),
    ("--use-ebuild-visibility", "{True,y,n}"),
    ("--useoldpkg-atoms", "USEOLDPKG_ATOMS"),
    ("--usepkg", "{True,y,n}"),
    ("--usepkgonly", "{True,y,n}"),
    ("--usepkg-exclude-live", "{True,y,n}"),
    ("--verbose", "{True,y,n}"),
    ("--verbose-missing-ebuilds", "{True,y,n}"),
    ("--verbose-slot-rebuilds", "{True,y,n}"),
    ("--with-test-deps", "{True,y,n}"),
];

/// argparse's usage text width: `COLUMNS` is unset and stderr is not a
/// terminal, so `shutil.get_terminal_size()` falls back to 80 columns, minus 2.
const USAGE_TEXT_WIDTH: usize = 78;

/// The option and positional parts of the usage line argparse prints for
/// emerge's parser, wrapped the way `HelpFormatter._format_usage` wraps a
/// usage that does not fit on one line. `indent` is the width of
/// `usage: <prog> `; the first line continues right after it, the following
/// lines are indented by it, and the positional part starts on its own line.
pub fn usage_parts(indent: usize) -> String {
    let pad = " ".repeat(indent);
    let options = USAGE_ACTIONS.iter().map(|(option, metavar)| {
        if metavar.is_empty() {
            format!("[{option}]")
        } else {
            format!("[{option} {metavar}]")
        }
    });
    let mut lines = wrap_usage(options, indent);
    lines.extend(wrap_usage(
        std::iter::once("[positional_args ...]".to_string()),
        indent,
    ));
    lines.join(&format!("\n{pad}"))
}

/// The `choices` of an argparse option, read back from its `{a,b}` metavar.
fn usage_choices(option: &str) -> Option<impl Iterator<Item = &'static str>> {
    let (_, metavar) = USAGE_ACTIONS.iter().find(|(name, _)| *name == option)?;
    let choices = metavar.strip_prefix('{')?.strip_suffix('}')?;
    Some(choices.split(','))
}

/// Python's `repr()` of a str: single quotes unless the text contains a
/// single quote and no double quote; backslashes and the chosen quote escaped.
fn python_str_repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn wrap_usage(parts: impl Iterator<Item = String>, indent: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line: Vec<String> = Vec::new();
    let mut line_len = indent - 1;
    for part in parts {
        if line_len + 1 + part.len() > USAGE_TEXT_WIDTH && !line.is_empty() {
            lines.push(line.join(" "));
            line.clear();
            line_len = indent - 1;
        }
        line_len += part.len() + 1;
        line.push(part);
    }
    if !line.is_empty() {
        lines.push(line.join(" "));
    }
    lines
}

#[derive(Debug, Clone, Copy)]
struct ResolvedLongOption {
    name: &'static str,
    exact: bool,
}

fn resolve_long_option(name: &str, argument: &str) -> Result<ResolvedLongOption, CliError> {
    if let Some(name) = LONG_OPTIONS
        .iter()
        .copied()
        .find(|candidate| *candidate == name)
    {
        return Ok(ResolvedLongOption { name, exact: true });
    }
    if name.len() <= 2 {
        return Err(CliError::UnknownOption(argument.to_string()));
    }

    let candidates: Vec<_> = LONG_OPTIONS
        .iter()
        .copied()
        .filter(|candidate| candidate.starts_with(name))
        .collect();
    match candidates.as_slice() {
        [name] => Ok(ResolvedLongOption { name, exact: false }),
        [] => Err(CliError::UnknownOption(argument.to_string())),
        _ => Err(CliError::AmbiguousOption {
            option: argument.to_string(),
            candidates: candidates.into_iter().map(str::to_string).collect(),
        }),
    }
}

fn argument_label(option: &str) -> &str {
    match option {
        "--alert" => "--alert/-A",
        "--ask" => "--ask/-a",
        "--buildpkg" => "--buildpkg/-b",
        "--deep" => "--deep/-D",
        "--deselect" => "--deselect/-W",
        "--exclude" => "--exclude/-X",
        "--getbinpkg" => "--getbinpkg/-g",
        "--getbinpkgonly" => "--getbinpkgonly/-G",
        "--jobs" => "--jobs/-j",
        "--load-average" => "--load-average/-l",
        "--quiet" => "--quiet/-q",
        "--select" => "--select/-w",
        "--usepkg" => "--usepkg/-k",
        "--usepkgonly" => "--usepkgonly/-K",
        "--verbose" => "--verbose/-v",
        _ => option,
    }
}

fn decimal_integer(value: &str) -> Option<(bool, String)> {
    let value = value.trim();
    let (negative, digits) = match value.as_bytes().first() {
        Some(b'+') => (false, &value[1..]),
        Some(b'-') => (true, &value[1..]),
        _ => (false, value),
    };
    if digits.is_empty() {
        return None;
    }

    let bytes = digits.as_bytes();
    if bytes.iter().enumerate().any(|(index, byte)| match byte {
        b'0'..=b'9' => false,
        b'_' => {
            index == 0
                || index + 1 == bytes.len()
                || !bytes[index - 1].is_ascii_digit()
                || !bytes[index + 1].is_ascii_digit()
        }
        _ => true,
    }) {
        return None;
    }

    Some((negative, digits.replace('_', "")))
}

fn parse_nonnegative_integer(value: &str) -> Option<u64> {
    let (negative, digits) = decimal_integer(value)?;
    // ponytail: Portage integers are arbitrary precision; saturation keeps the
    // existing execution-facing type without adding a bigint dependency.
    let magnitude = digits.bytes().fold(0_u64, |number, digit| {
        number
            .saturating_mul(10)
            .saturating_add(u64::from(digit - b'0'))
    });
    (!negative || magnitude == 0).then_some(magnitude)
}

fn parse_signed_integer(value: &str) -> Option<i64> {
    let (negative, digits) = decimal_integer(value)?;
    let limit = if negative {
        i64::MAX as u64 + 1
    } else {
        i64::MAX as u64
    };
    let magnitude = digits.bytes().fold(0_u64, |number, digit| {
        number
            .saturating_mul(10)
            .saturating_add(u64::from(digit - b'0'))
            .min(limit)
    });
    Some(if negative {
        if magnitude == limit {
            i64::MIN
        } else {
            -(magnitude as i64)
        }
    } else {
        magnitude as i64
    })
}

fn parse_float(value: &str) -> Option<f64> {
    let value = value.trim();
    let bytes = value.as_bytes();
    if bytes.iter().enumerate().any(|(index, byte)| {
        *byte == b'_'
            && (index == 0
                || index + 1 == bytes.len()
                || !bytes[index - 1].is_ascii_digit()
                || !bytes[index + 1].is_ascii_digit())
    }) {
        return None;
    }
    let normalized = value.replace('_', "");
    match normalized.to_ascii_lowercase().as_str() {
        "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
        "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
        "nan" | "+nan" | "-nan" => Some(f64::NAN),
        _ => normalized.parse().ok(),
    }
}

fn split_default_opts(input: &str) -> Result<Vec<String>, CliError> {
    let invalid = |message: &str| CliError::InvalidDefaultOptions(message.to_string());
    let mut args = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = None;
    let mut chars = input.chars();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    word.push(ch);
                }
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => {
                    let next = chars
                        .next()
                        .ok_or_else(|| invalid("No escaped character"))?;
                    if !matches!(next, '\\' | '"') {
                        word.push('\\');
                    }
                    word.push(next);
                }
                _ => word.push(ch),
            },
            Some(_) => unreachable!(),
            None => match ch {
                ' ' | '\t' | '\r' | '\n' => {
                    if started {
                        args.push(std::mem::take(&mut word));
                        started = false;
                    }
                }
                '\'' | '"' => {
                    quote = Some(ch);
                    started = true;
                }
                '\\' => {
                    word.push(
                        chars
                            .next()
                            .ok_or_else(|| invalid("No escaped character"))?,
                    );
                    started = true;
                }
                _ => {
                    word.push(ch);
                    started = true;
                }
            },
        }
    }

    if quote.is_some() {
        return Err(invalid("No closing quotation"));
    }
    if started {
        args.push(word);
    }
    Ok(args)
}

/// Resolves a short flag cluster character to its long option name.
pub(crate) fn short_to_long(flag: char) -> Option<&'static str> {
    Some(match flag {
        '1' => "--oneshot",
        'A' => "--alert",
        'B' => "--buildpkgonly",
        'b' => "--buildpkg",
        'c' => "--depclean",
        'C' => "--unmerge",
        'd' => "--debug",
        'e' => "--emptytree",
        'f' => "--fetchonly",
        'F' => "--fetch-all-uri",
        'g' => "--getbinpkg",
        'G' => "--getbinpkgonly",
        'h' => "--help",
        'j' => "--jobs",
        'k' => "--usepkg",
        'K' => "--usepkgonly",
        'l' => "--load-average",
        'n' => "--noreplace",
        'N' => "--newuse",
        'o' => "--onlydeps",
        'O' => "--nodeps",
        'p' => "--pretend",
        'P' => "--prune",
        'q' => "--quiet",
        'r' => "--resume",
        's' => "--search",
        'S' => "--searchdesc",
        't' => "--tree",
        'u' => "--update",
        'U' => "--changed-use",
        'a' => "--ask",
        'v' => "--verbose",
        'V' => "--version",
        'D' => "--deep",
        'W' => "--deselect",
        'w' => "--select",
        'X' => "--exclude",
        _ => return None,
    })
}

struct Parser {
    actions: Vec<EmergeAction>,
    options: EmergeOptions,
    raw_targets: Vec<String>,
    sets: Vec<String>,
    raw_args: Vec<String>,
}

impl Parser {
    fn new() -> Self {
        Self {
            actions: Vec::new(),
            options: EmergeOptions {
                regex_search_auto: YesNo::Yes,
                ..EmergeOptions::default()
            },
            raw_targets: Vec::new(),
            sets: Vec::new(),
            raw_args: Vec::new(),
        }
    }

    fn set_action(&mut self, action: EmergeAction) {
        if !self.actions.contains(&action) {
            self.actions.push(action);
        }
    }

    fn push_positional(&mut self, arg: String) {
        self.raw_args.push(arg.clone());
        if let Some(set) = arg.strip_prefix('@') {
            self.sets.push(set.to_string());
        } else {
            self.raw_targets.push(arg);
        }
    }

    /// Applies one normalized long option (`name`) with an optional `=value`.
    fn apply_long(&mut self, name: &str, value: Option<&str>) -> Result<(), CliError> {
        if let Some(value) = value
            && (action_for(name).is_some() || is_switch(name))
        {
            return Err(CliError::InvalidOptionValue {
                option: name.to_string(),
                value: value.to_string(),
            });
        }

        // Action options first.
        if let Some(action) = action_for(name) {
            self.set_action(action);
            return Ok(());
        }

        let integer = |value: Option<&str>| -> Result<Option<u64>, CliError> {
            match value {
                None => Ok(None),
                Some(v) => parse_nonnegative_integer(v).map(Some).ok_or_else(|| {
                    CliError::InvalidOptionValue {
                        option: name.to_string(),
                        value: v.to_string(),
                    }
                }),
            }
        };
        let upstream_yes_no = |value: Option<&str>| -> Result<YesNo, CliError> {
            match value {
                None => Ok(YesNo::Yes),
                Some(v) => {
                    YesNo::parse_true_y_or_n(v).ok_or_else(|| CliError::InvalidOptionValue {
                        option: name.to_string(),
                        value: v.to_string(),
                    })
                }
            }
        };
        let required_yes_no = |value: Option<&str>| -> Result<YesNo, CliError> {
            let value = value.ok_or_else(|| CliError::InvalidOptionValue {
                option: name.to_string(),
                value: String::new(),
            })?;
            YesNo::parse_y_or_n(value).ok_or_else(|| CliError::InvalidOptionValue {
                option: name.to_string(),
                value: value.to_string(),
            })
        };
        let required_string = |value: Option<&str>| -> Result<String, CliError> {
            value
                .map(str::to_string)
                .ok_or_else(|| CliError::InvalidOptionValue {
                    option: name.to_string(),
                    value: String::new(),
                })
        };
        let required_u64 = |value: Option<&str>| -> Result<u64, CliError> {
            let value = value.ok_or_else(|| CliError::InvalidOptionValue {
                option: name.to_string(),
                value: String::new(),
            })?;
            parse_nonnegative_integer(value).ok_or_else(|| CliError::InvalidOptionValue {
                option: name.to_string(),
                value: value.to_string(),
            })
        };

        let opt = &mut self.options;
        match name {
            "--alphabetical" => opt.alphabetical = true,
            "--ask-enter-invalid" => opt.ask_enter_invalid = true,
            "--noreplace" => opt.noreplace = true,
            "--update" => opt.update = true,
            "--update-if-installed" => opt.update_if_installed = true,
            "--deep" => {
                opt.deep = true;
                opt.deep_depth = match value {
                    None | Some("True") => None,
                    Some(_) => integer(value)?,
                };
            }
            "--newuse" => opt.newuse = true,
            "--changed-use" => opt.changed_use = true,
            "--oneshot" => opt.oneshot = true,
            "--onlydeps" => opt.onlydeps = true,
            "--nodeps" => opt.nodeps = true,
            "--emptytree" => opt.emptytree = true,
            "--usepkg" => {
                let parsed = upstream_yes_no(value)?;
                opt.usepkg_value = parsed;
                opt.usepkg = parsed.is_yes();
            }
            "--usepkgonly" => {
                let parsed = upstream_yes_no(value)?;
                opt.usepkgonly_value = parsed;
                opt.usepkgonly = parsed.is_yes();
                if parsed.is_yes() {
                    opt.usepkg = true;
                }
            }
            "--buildpkg" => {
                let parsed = upstream_yes_no(value)?;
                opt.buildpkg_value = parsed;
                opt.buildpkg = parsed.is_yes();
            }
            "--buildpkgonly" => opt.buildpkgonly = true,
            "--fetchonly" => opt.fetchonly = true,
            "--pretend" => opt.pretend = true,
            "--verbose" => {
                let parsed = upstream_yes_no(value)?;
                opt.verbose_value = parsed;
                opt.verbose = parsed.is_yes();
            }
            "--columns" | "--cols" => opt.columns = true,
            "--tree" => opt.tree = true,
            "--resume" => opt.resume = true,
            "--skipfirst" | "--skip-first" => opt.skipfirst = true,
            "--debug" => opt.debug = true,
            "--digest" => opt.digest = true,
            "--complete-graph" => {
                let parsed = upstream_yes_no(value)?;
                opt.complete_graph_value = parsed;
                opt.complete_graph = parsed.is_yes();
            }
            "--keep-going" => {
                let parsed = upstream_yes_no(value)?;
                opt.keep_going_value = parsed;
                opt.keep_going = parsed.is_yes();
            }
            "--ignore-default-opts" => opt.ignore_default_opts = true,
            "--newrepo" => opt.newrepo = true,
            "--nobindeps" => opt.nobindeps = true,
            "--noconfmem" => opt.noconfmem = true,
            "--nospinner" => opt.nospinner = true,
            "--fetch-all-uri" => opt.fetch_all_uri = true,
            "--quiet-repo-display" => opt.quiet_repo_display = true,
            "--quiet-unmerge-warn" => opt.quiet_unmerge_warn = true,
            "--unordered-display" => opt.unordered_display = true,
            "--verbose-conflicts" => opt.verbose_conflicts = true,
            // --searchdesc implies the search action (emerge: searchdesc -> search).
            "--searchdesc" => {
                opt.searchdesc = true;
                self.set_action(EmergeAction::Search);
                return Ok(());
            }
            "--reinstall" => {
                let reinstall = value.unwrap_or("changed-use");
                if reinstall != "changed-use" {
                    return Err(CliError::InvalidOptionValue {
                        option: name.to_string(),
                        value: reinstall.to_string(),
                    });
                }
                opt.reinstall = Some(reinstall.to_string());
            }
            "--alert" => opt.alert = upstream_yes_no(value)?,
            "--ask" => opt.ask = upstream_yes_no(value)?,
            "--quiet" => opt.quiet = upstream_yes_no(value)?,
            "--quiet-build" => opt.quiet_build = upstream_yes_no(value)?,
            "--autounmask" => opt.autounmask = upstream_yes_no(value)?,
            "--autounmask-backtrack" => opt.autounmask_backtrack = required_yes_no(value)?,
            "--autounmask-continue" => opt.autounmask_continue = upstream_yes_no(value)?,
            "--autounmask-only" => opt.autounmask_only = upstream_yes_no(value)?,
            "--autounmask-license" => opt.autounmask_license = required_yes_no(value)?,
            "--autounmask-unrestricted-atoms" => {
                opt.autounmask_unrestricted_atoms = upstream_yes_no(value)?
            }
            "--autounmask-use" => opt.autounmask_use = required_yes_no(value)?,
            "--autounmask-keep-keywords" => opt.autounmask_keep_keywords = upstream_yes_no(value)?,
            "--autounmask-keep-masks" => opt.autounmask_keep_masks = upstream_yes_no(value)?,
            "--autounmask-write" => opt.autounmask_write = upstream_yes_no(value)?,
            "--accept-properties" => opt.accept_properties = Some(required_string(value)?),
            "--accept-restrict" => opt.accept_restrict = Some(required_string(value)?),
            "--backtrack" => {
                opt.backtrack =
                    Some(integer(value)?.ok_or_else(|| CliError::InvalidOptionValue {
                        option: name.to_string(),
                        value: String::new(),
                    })?)
            }
            "--binpkg-changed-deps" => opt.binpkg_changed_deps = upstream_yes_no(value)?,
            "--binpkg-respect-use" => opt.binpkg_respect_use = upstream_yes_no(value)?,
            "--buildpkg-exclude" => opt
                .buildpkg_exclude
                .push(atom_list_value(name, value, true)?),
            "--changed-deps" => opt.changed_deps = upstream_yes_no(value)?,
            "--changed-deps-report" => opt.changed_deps_report = upstream_yes_no(value)?,
            "--changed-slot" => opt.changed_slot = upstream_yes_no(value)?,
            "--complete-graph-if-new-use" => {
                opt.complete_graph_if_new_use = required_yes_no(value)?
            }
            "--complete-graph-if-new-ver" => {
                opt.complete_graph_if_new_ver = required_yes_no(value)?
            }
            "--depclean-lib-check" => opt.depclean_lib_check = upstream_yes_no(value)?,
            "--deselect" => opt.deselect = upstream_yes_no(value)?,
            "--dynamic-deps" => opt.dynamic_deps = required_yes_no(value)?,
            "--exclude" => opt.exclude.push(atom_list_value(name, value, false)?),
            "--fail-clean" => opt.fail_clean = upstream_yes_no(value)?,
            "--fuzzy-search" => opt.fuzzy_search = upstream_yes_no(value)?,
            "--getbinpkg" => opt.getbinpkg = upstream_yes_no(value)?,
            "--getbinpkgonly" => opt.getbinpkgonly = upstream_yes_no(value)?,
            "--getbinpkg-exclude" => opt
                .getbinpkg_exclude
                .push(atom_list_value(name, value, false)?),
            "--getbinpkg-include" => opt
                .getbinpkg_include
                .push(atom_list_value(name, value, false)?),
            "--ignore-built-slot-operator-deps" => {
                opt.ignore_built_slot_operator_deps = required_yes_no(value)?
            }
            "--ignore-soname-deps" => opt.ignore_soname_deps = required_yes_no(value)?,
            "--ignore-world" => opt.ignore_world = upstream_yes_no(value)?,
            "--implicit-system-deps" => opt.implicit_system_deps = required_yes_no(value)?,
            "--onlydeps-with-ideps" => opt.onlydeps_with_ideps = upstream_yes_no(value)?,
            "--onlydeps-with-rdeps" => opt.onlydeps_with_rdeps = upstream_yes_no(value)?,
            "--misspell-suggestions" => opt.misspell_suggestions = required_yes_no(value)?,
            "--package-moves" => opt.package_moves = upstream_yes_no(value)?,
            "--quickpkg-direct" => opt.quickpkg_direct = required_yes_no(value)?,
            "--quiet-fail" => opt.quiet_fail = upstream_yes_no(value)?,
            "--read-news" => opt.read_news = upstream_yes_no(value)?,
            "--regex-search-auto" => opt.regex_search_auto = required_yes_no(value)?,
            "--search-index" => opt.search_index = required_yes_no(value)?,
            "--select" => {
                let parsed = upstream_yes_no(value)?;
                opt.select = parsed;
                opt.oneshot = parsed == YesNo::No;
            }
            "--selective" => {
                let parsed = upstream_yes_no(value)?;
                opt.selective_value = parsed;
                opt.selective = parsed.is_yes();
            }
            "--config-root" => opt.config_root = Some(required_string(value)?),
            "--prefix" => opt.prefix = Some(required_string(value)?),
            "--pkg-format" => opt.pkg_format = Some(required_string(value)?),
            "--quickpkg-direct-root" => opt.quickpkg_direct_root = Some(required_string(value)?),
            "--root" => opt.root = Some(required_string(value)?),
            "--root-deps" => {
                opt.root_deps = Some(match value {
                    None | Some("True") => RootDeps::All,
                    Some("rdeps") => RootDeps::Runtime,
                    Some(value) => {
                        return Err(CliError::InvalidOptionValue {
                            option: name.to_string(),
                            value: value.to_string(),
                        });
                    }
                });
            }
            "--sysroot" => opt.sysroot = Some(required_string(value)?),
            "--sync-submodule" => {
                let value = required_string(value)?;
                opt.sync_submodule.push(match value.as_str() {
                    "glsa" => SyncSubmodule::Glsa,
                    "news" => SyncSubmodule::News,
                    "profiles" => SyncSubmodule::Profiles,
                    _ => {
                        return Err(CliError::InvalidOptionValue {
                            option: name.to_string(),
                            value,
                        });
                    }
                });
            }
            "--reinstall-atoms" => opt
                .reinstall_atoms
                .push(atom_list_value(name, value, false)?),
            "--rebuild-exclude" => opt
                .rebuild_exclude
                .push(atom_list_value(name, value, false)?),
            "--rebuild-ignore" => opt
                .rebuild_ignore
                .push(atom_list_value(name, value, false)?),
            "--rebuild-if-new-slot" => opt.rebuild_if_new_slot = upstream_yes_no(value)?,
            "--rebuild-if-new-rev" => opt.rebuild_if_new_rev = upstream_yes_no(value)?,
            "--rebuild-if-new-ver" => opt.rebuild_if_new_ver = upstream_yes_no(value)?,
            "--rebuild-if-unbuilt" => opt.rebuild_if_unbuilt = upstream_yes_no(value)?,
            "--rebuilt-binaries" => opt.rebuilt_binaries = upstream_yes_no(value)?,
            "--rebuilt-binaries-timestamp" => match value {
                Some("") => opt.rebuilt_binaries_timestamp = None,
                _ => opt.rebuilt_binaries_timestamp = Some(required_u64(value)?),
            },
            "--usepkg-exclude" => opt
                .usepkg_exclude
                .push(atom_list_value(name, value, false)?),
            "--usepkg-include" => opt
                .usepkg_include
                .push(atom_list_value(name, value, false)?),
            "--use-ebuild-visibility" => opt.use_ebuild_visibility = upstream_yes_no(value)?,
            "--usepkg-exclude-live" => opt.usepkg_exclude_live = upstream_yes_no(value)?,
            "--useoldpkg-atoms" => opt
                .useoldpkg_atoms
                .push(atom_list_value(name, value, false)?),
            "--verbose-missing-ebuilds" => opt.verbose_missing_ebuilds = upstream_yes_no(value)?,
            "--verbose-slot-rebuilds" => opt.verbose_slot_rebuilds = upstream_yes_no(value)?,
            "--with-bdeps" => opt.with_bdeps = required_yes_no(value)?,
            "--with-bdeps-auto" => opt.with_bdeps_auto = required_yes_no(value)?,
            "--with-test-deps" => opt.with_test_deps = upstream_yes_no(value)?,
            "--color" => opt.color = required_yes_no(value)?,
            "--jobs" => match value {
                None | Some("True") | Some("y") => {
                    opt.jobs = None;
                    opt.jobs_auto = YesNo::Yes;
                }
                Some("n") => {
                    opt.jobs = None;
                    opt.jobs_auto = YesNo::No;
                }
                Some(value) => {
                    let mut jobs = parse_signed_integer(value).ok_or_else(|| {
                        CliError::InvalidOptionValue {
                            option: name.to_string(),
                            value: value.to_string(),
                        }
                    })?;
                    if jobs == 0 {
                        jobs = std::thread::available_parallelism()
                            .map(|count| count.get())
                            .unwrap_or(1)
                            .try_into()
                            .unwrap_or(i64::MAX);
                    }
                    opt.jobs = Some(jobs);
                    opt.jobs_auto = YesNo::Unset;
                }
            },
            "--jobs-tmpdir-require-free-gb" => match value {
                Some("") => opt.jobs_tmpdir_require_free_gb = None,
                Some(value) => {
                    opt.jobs_tmpdir_require_free_gb =
                        Some(parse_signed_integer(value).ok_or_else(|| {
                            CliError::InvalidOptionValue {
                                option: name.to_string(),
                                value: value.to_string(),
                            }
                        })?)
                }
                None => {
                    return Err(CliError::InvalidOptionValue {
                        option: name.to_string(),
                        value: String::new(),
                    });
                }
            },
            "--load-average" => {
                opt.load_average_requested = true;
                match value {
                    None | Some("True" | "") => {
                        opt.load_average = None;
                        opt.load_average_limit = None;
                    }
                    Some(value) => {
                        let parsed =
                            parse_float(value).ok_or_else(|| CliError::InvalidOptionValue {
                                option: name.to_string(),
                                value: value.to_string(),
                            })?;
                        if parsed <= 0.0 {
                            return Err(CliError::InvalidOptionValue {
                                option: name.to_string(),
                                value: value.to_string(),
                            });
                        }
                        opt.load_average_limit = Some(parsed);
                        // Existing callers only inspect presence; retain exact
                        // fractional values in `load_average_limit`.
                        opt.load_average = Some(value.parse().unwrap_or(1));
                    }
                }
            }
            "--search-similarity" => {
                let value = required_string(value)?;
                if value.is_empty() {
                    opt.search_similarity = None;
                    return Ok(());
                }
                let parsed = parse_float(&value).ok_or_else(|| CliError::InvalidOptionValue {
                    option: name.to_string(),
                    value: value.clone(),
                })?;
                if parsed < 0.0 || parsed > 100.0 {
                    return Err(CliError::InvalidOptionValue {
                        option: name.to_string(),
                        value,
                    });
                }
                opt.search_similarity = Some(parsed);
            }
            _ => return Err(CliError::UnknownOption(name.to_string())),
        }
        Ok(())
    }

    /// Applies Portage's optional-value preprocessing for one short cluster.
    fn apply_short_cluster<I: Iterator<Item = String>>(
        &mut self,
        cluster: &str,
        argv: &mut std::iter::Peekable<I>,
    ) -> Result<(), CliError> {
        let mut pending = cluster.to_string();
        while !pending.is_empty() {
            let valued = [
                ('D', ValueKind::Integer),
                ('j', ValueKind::Integer),
                ('l', ValueKind::Float),
            ]
            .into_iter()
            .find(|(flag, _)| pending.contains(*flag));
            let optional_yes_no = ['a', 'A', 'b', 'g', 'G', 'k', 'K', 'q', 'v', 'w', 'W']
                .into_iter()
                .find(|flag| pending.contains(*flag));

            if let Some((flag, kind)) =
                valued.or_else(|| optional_yes_no.map(|flag| (flag, ValueKind::UpstreamYesNo)))
            {
                let long = short_to_long(flag).expect("valued short option has a long name");
                if pending.len() == 1 {
                    let value = next_value(argv, kind);
                    self.apply_long(long, value.as_deref())?;
                    break;
                }

                let position = pending.find(flag).expect("matched flag is present");
                let suffix = &pending[position + 1..];
                if position == 0 && optional_yes_no.is_none() && plausible_value(kind, suffix) {
                    self.apply_long(long, Some(suffix))?;
                    break;
                }

                self.apply_long(long, None)?;
                if position == 0 {
                    pending = suffix.to_string();
                } else {
                    pending.retain(|candidate| candidate != flag);
                }
                continue;
            }

            for (index, flag) in pending.char_indices() {
                let long = short_to_long(flag)
                    .ok_or_else(|| CliError::UnknownOption(format!("-{}", &pending[index..])))?;
                if flag == 'X' {
                    let value_start = index + flag.len_utf8();
                    let value = if value_start < pending.len() {
                        Some(pending[value_start..].to_string())
                    } else {
                        match argv.peek() {
                            Some(next) if !next.starts_with('-') => argv.next(),
                            _ => None,
                        }
                    };
                    self.apply_long(long, value.as_deref())?;
                    return Ok(());
                }
                self.apply_long(long, None)?;
            }
            break;
        }
        Ok(())
    }
}

/// The program name argparse reports as `prog` (the basename of
/// `sys.argv[0]`), as the help banner spells it before its first colon.
pub fn program_name() -> String {
    let banner = usage_banner(false);
    banner.split(':').next().unwrap_or_default().to_string()
}

/// Renders emerge's usage/help banner, colorized exactly like upstream's
/// `_emerge.help.emerge_help()`: `emerge:`/`Usage:`/`Options:`/`Actions:` in
/// bold, the `emerge` command and value placeholders in turquoise, and option
/// names in green. Color is applied via [`crate::color`], so on a non-TTY (or
/// `--color n`/`NOCOLOR`) the output is the plain banner byte-for-byte.
///
/// Reference: `research/portage/lib/_emerge/help.py`.
pub fn usage_banner(colored: bool) -> String {
    use crate::color::{bold, green, turquoise};
    let b = |t: &str| bold(colored, t);
    let g = |t: &str| green(colored, t);
    let t = |s: &str| turquoise(colored, s);
    let em = || t("emerge");
    let mut out = String::new();

    out.push_str(&format!(
        "{} command-line interface to the Portage system\n",
        b("emerge:")
    ));
    out.push_str(&format!("{}\n", b("Usage:")));
    out.push_str(&format!(
        "   {} [ {} ] [ {} ] [ {} | {} | {} | {} | {} ] [ ... ]\n",
        em(),
        g("options"),
        g("action"),
        t("ebuild"),
        t("tbz2"),
        t("file"),
        t("@set"),
        t("atom"),
    ));
    out.push_str(&format!(
        "   {} [ {} ] [ {} ] < {} | {} >\n",
        em(),
        g("options"),
        g("action"),
        t("@system"),
        t("@world"),
    ));
    out.push_str(&format!(
        "   {} < {} | {} | {} >\n",
        em(),
        t("--sync"),
        t("--metadata"),
        t("--info"),
    ));
    out.push_str(&format!(
        "   {} {} [ {} | {} | {} ]\n",
        em(),
        t("--resume"),
        g("--pretend"),
        g("--ask"),
        g("--skipfirst"),
    ));
    out.push_str(&format!("   {} {}\n", em(), t("--help")));
    out.push_str(&format!(
        "{} {}[{}]\n",
        b("Options:"),
        g("-"),
        g("abBcCdDefgGhjkKlnNoOpPqrsStuUvVwW"),
    ));
    out.push_str(&format!(
        "          [ {} < {} | {} >            ] [ {}    ]\n",
        g("--color"),
        t("y"),
        t("n"),
        g("--columns"),
    ));
    out.push_str(&format!(
        "          [ {}             ] [ {}       ]\n",
        g("--complete-graph"),
        g("--deep"),
    ));
    out.push_str(&format!(
        "          [ {} {} ] [ {} ] [ {} {}            ]\n",
        g("--jobs"),
        t("JOBS"),
        g("--keep-going"),
        g("--load-average"),
        t("LOAD"),
    ));
    out.push_str(&format!(
        "          [ {}   ] [ {}     ] [ {}  ] [ {}   ]\n",
        g("--newrepo"),
        g("--newuse"),
        g("--noconfmem"),
        g("--nospinner"),
    ));
    out.push_str(&format!(
        "          [ {}   ] [ {}   ] [ {} [ {} | {} ]        ]\n",
        g("--oneshot"),
        g("--onlydeps"),
        g("--quiet-build"),
        t("y"),
        t("n"),
    ));
    out.push_str(&format!(
        "          [ {}{}      ] [ {} < {} | {} >         ]\n",
        g("--reinstall "),
        t("changed-use"),
        g("--with-bdeps"),
        t("y"),
        t("n"),
    ));
    out.push_str(&format!(
        "{}  [ {} | {} | {} | {} | {}        ]\n",
        b("Actions:"),
        g("--depclean"),
        g("--list-sets"),
        g("--search"),
        g("--sync"),
        g("--version"),
    ));
    out.push('\n');
    out.push_str("   For more help consult the man page.\n");
    out
}

/// The kind of value an option's separate-argument form accepts. Used to decide
/// whether the *next* argument is the option's (optional) value or a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueKind {
    /// A `y`/`n`-style word (`--color y`, `--ask y`).
    YesNo,
    /// Upstream's exact `True|y|n` choice set.
    UpstreamYesNo,
    /// A non-negative integer (`--jobs 8`).
    Integer,
    /// A non-negative integer, `y`, or `n`.
    Jobs,
    /// A non-negative floating-point number.
    Float,
    /// An arbitrary required string.
    Text,
    /// A non-negative 64-bit integer.
    Unsigned,
    /// Bare/`True` for all root dependencies, or `rdeps` for runtime deps.
    RootDeps,
    /// One of the names in Portage's `_SUBMODULE_PATH_MAP`.
    SyncSubmodule,
    Reinstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueSpec {
    Optional(ValueKind),
    Required(ValueKind),
}

/// The kind and arity of a long option's value.
fn value_spec(name: &str) -> Option<ValueSpec> {
    match name {
        "--ask" | "--quiet" | "--autounmask" | "--getbinpkg" => {
            Some(ValueSpec::Optional(ValueKind::YesNo))
        }
        "--color" => Some(ValueSpec::Required(ValueKind::YesNo)),
        "--autounmask-continue"
        | "--autounmask-only"
        | "--autounmask-unrestricted-atoms"
        | "--autounmask-keep-keywords"
        | "--autounmask-keep-masks"
        | "--autounmask-write" => Some(ValueSpec::Optional(ValueKind::UpstreamYesNo)),
        "--autounmask-backtrack" | "--autounmask-license" | "--autounmask-use" => {
            Some(ValueSpec::Required(ValueKind::UpstreamYesNo))
        }
        "--binpkg-changed-deps"
        | "--alert"
        | "--binpkg-respect-use"
        | "--buildpkg"
        | "--changed-deps"
        | "--changed-deps-report"
        | "--changed-slot"
        | "--complete-graph"
        | "--depclean-lib-check"
        | "--deselect"
        | "--fail-clean"
        | "--fuzzy-search"
        | "--getbinpkgonly"
        | "--ignore-world"
        | "--keep-going"
        | "--onlydeps-with-ideps"
        | "--onlydeps-with-rdeps"
        | "--package-moves"
        | "--quiet-build"
        | "--quiet-fail"
        | "--read-news"
        | "--rebuild-if-new-slot"
        | "--rebuild-if-new-rev"
        | "--rebuild-if-new-ver"
        | "--rebuild-if-unbuilt"
        | "--rebuilt-binaries"
        | "--select"
        | "--selective"
        | "--usepkg"
        | "--usepkgonly"
        | "--use-ebuild-visibility"
        | "--usepkg-exclude-live"
        | "--verbose"
        | "--verbose-missing-ebuilds"
        | "--verbose-slot-rebuilds"
        | "--with-test-deps" => Some(ValueSpec::Optional(ValueKind::UpstreamYesNo)),
        "--complete-graph-if-new-use"
        | "--complete-graph-if-new-ver"
        | "--dynamic-deps"
        | "--ignore-built-slot-operator-deps"
        | "--ignore-soname-deps"
        | "--implicit-system-deps"
        | "--misspell-suggestions"
        | "--quickpkg-direct"
        | "--regex-search-auto"
        | "--search-index"
        | "--with-bdeps"
        | "--with-bdeps-auto" => Some(ValueSpec::Required(ValueKind::UpstreamYesNo)),
        "--root-deps" => Some(ValueSpec::Optional(ValueKind::RootDeps)),
        "--accept-properties"
        | "--accept-restrict"
        | "--config-root"
        | "--prefix"
        | "--pkg-format"
        | "--quickpkg-direct-root"
        | "--root"
        | "--sysroot" => Some(ValueSpec::Required(ValueKind::Text)),
        "--sync-submodule" => Some(ValueSpec::Required(ValueKind::SyncSubmodule)),
        "--buildpkg-exclude"
        | "--exclude"
        | "--getbinpkg-exclude"
        | "--getbinpkg-include"
        | "--reinstall-atoms"
        | "--rebuild-exclude"
        | "--rebuild-ignore"
        | "--usepkg-exclude"
        | "--usepkg-include"
        | "--useoldpkg-atoms" => Some(ValueSpec::Required(ValueKind::Text)),
        "--rebuilt-binaries-timestamp" => Some(ValueSpec::Required(ValueKind::Unsigned)),
        "--deep" | "--jobs-tmpdir-require-free-gb" => Some(ValueSpec::Optional(ValueKind::Integer)),
        "--jobs" => Some(ValueSpec::Optional(ValueKind::Jobs)),
        "--load-average" => Some(ValueSpec::Optional(ValueKind::Float)),
        "--backtrack" => Some(ValueSpec::Required(ValueKind::Integer)),
        "--search-similarity" => Some(ValueSpec::Required(ValueKind::Float)),
        "--reinstall" => Some(ValueSpec::Required(ValueKind::Reinstall)),
        _ => None,
    }
}

fn is_switch(name: &str) -> bool {
    matches!(
        name,
        "--alphabetical"
            | "--ask-enter-invalid"
            | "--buildpkgonly"
            | "--changed-use"
            | "--columns"
            | "--cols"
            | "--debug"
            | "--digest"
            | "--emptytree"
            | "--verbose-conflicts"
            | "--fetchonly"
            | "--fetch-all-uri"
            | "--ignore-default-opts"
            | "--noconfmem"
            | "--newrepo"
            | "--newuse"
            | "--nobindeps"
            | "--nodeps"
            | "--noreplace"
            | "--nospinner"
            | "--oneshot"
            | "--onlydeps"
            | "--pretend"
            | "--quiet-repo-display"
            | "--quiet-unmerge-warn"
            | "--resume"
            | "--searchdesc"
            | "--skipfirst"
            | "--skip-first"
            | "--tree"
            | "--unordered-display"
            | "--update"
            | "--update-if-installed"
    )
}

/// Atom-list options `_emerge/main.py` checks with `_find_bad_atoms` and
/// `less_strict=False` (only package names and slot atoms, with wildcards).
const STRICT_ATOM_LIST_OPTIONS: &[&str] = &[
    "--exclude",
    "--getbinpkg-exclude",
    "--getbinpkg-include",
    "--reinstall-atoms",
    "--rebuild-exclude",
    "--rebuild-ignore",
    "--usepkg-exclude",
    "--usepkg-include",
    "--useoldpkg-atoms",
];

fn atom_list_value(
    option: &str,
    value: Option<&str>,
    less_strict: bool,
) -> Result<String, CliError> {
    let value = value.ok_or_else(|| CliError::InvalidOptionValue {
        option: option.to_string(),
        value: String::new(),
    })?;

    let bad_atoms: Vec<String> = value
        .split_whitespace()
        .filter(|token| !is_valid_atom_list_token(token, less_strict))
        .map(str::to_string)
        .collect();
    if !bad_atoms.is_empty() {
        return Err(CliError::InvalidOptionValue {
            option: option.to_string(),
            value: bad_atoms.join(","),
        });
    }

    Ok(value.to_string())
}

/// One token of an atom-list option, checked like Portage's
/// `_emerge.main._find_bad_atoms`.
fn is_valid_atom_list_token(token: &str, less_strict: bool) -> bool {
    let atom_text = if token
        .split(':')
        .next()
        .is_some_and(|part| part.contains('/'))
    {
        token.to_string()
    } else if let Some((index, _)) = token
        .char_indices()
        .find(|(_, ch)| *ch == '*' || ch.is_ascii_alphanumeric() || *ch == '_')
    {
        format!("{}dummy-category/{}", &token[..index], &token[index..])
    } else {
        return false;
    };

    let options = AtomParseOptions {
        allow_wildcard: true,
        allow_repo: less_strict,
    };
    let Ok(atom) = Atom::parse_with_options(&atom_text, options).or_else(|error| {
        let mut wildcard_atom = String::with_capacity(atom_text.len() + 1);
        let mut follows_hyphen = false;
        for ch in atom_text.chars() {
            if follows_hyphen && (ch.is_ascii_digit() || ch == '*') {
                wildcard_atom.push('x');
            }
            wildcard_atom.push(ch);
            follows_hyphen = ch == '-';
        }
        if wildcard_atom != atom_text && atom_text.contains('*') {
            Atom::parse_with_options(&wildcard_atom, options)
        } else {
            Err(error)
        }
    }) else {
        return false;
    };
    atom.blocker.is_none() && atom.use_deps.is_none() && (less_strict || atom.operator.is_none())
}

/// Pops the next argument as the option's value, but only when it plausibly is
/// one (a y/n word, or an integer). Anything else — an atom, `@set`, or another
/// option — is left in place, matching emerge's *optional*-value semantics
/// (e.g. `--ask --pretend` and `--jobs dev-libs/A` leave the value unset).
fn next_value<I: Iterator<Item = String>>(
    argv: &mut std::iter::Peekable<I>,
    kind: ValueKind,
) -> Option<String> {
    let plausible = argv.peek().is_some_and(|next| plausible_value(kind, next));
    if plausible { argv.next() } else { None }
}

fn plausible_value(kind: ValueKind, value: &str) -> bool {
    match kind {
        ValueKind::YesNo | ValueKind::UpstreamYesNo => YesNo::parse_y_or_n(value).is_some(),
        ValueKind::Integer => parse_nonnegative_integer(value).is_some(),
        ValueKind::Jobs => matches!(value, "y" | "n") || parse_nonnegative_integer(value).is_some(),
        ValueKind::Float => parse_float(value).is_some_and(|value| value >= 0.0),
        ValueKind::Text => true,
        ValueKind::Unsigned => parse_nonnegative_integer(value).is_some(),
        ValueKind::RootDeps => value == "rdeps",
        ValueKind::SyncSubmodule => matches!(value, "glsa" | "news" | "profiles"),
        ValueKind::Reinstall => value == "changed-use",
    }
}

/// Maps an action long option to its [`EmergeAction`].
fn action_for(name: &str) -> Option<EmergeAction> {
    Some(match name {
        "--sync" => EmergeAction::Sync,
        "--metadata" => EmergeAction::Metadata,
        "--search" => EmergeAction::Search,
        "--info" => EmergeAction::Info,
        "--depclean" => EmergeAction::Depclean,
        "--unmerge" => EmergeAction::Unmerge,
        "--prune" => EmergeAction::Prune,
        "--clean" => EmergeAction::Clean,
        "--rage-clean" => EmergeAction::RageClean,
        "--config" => EmergeAction::Config,
        "--list-sets" => EmergeAction::ListSets,
        "--check-news" => EmergeAction::CheckNews,
        "--regen" => EmergeAction::Regen,
        "--version" => EmergeAction::Version,
        "--help" => EmergeAction::Help,
        "--moo" => EmergeAction::Moo,
        _ => return None,
    })
}

impl EmergeRequest {
    /// Parses an emerge-style argument list (excluding argv[0]). It rejects a
    /// qualified target that is not a valid atom, since `targets` is built
    /// from those; a name without a category is resolved later, so it is left
    /// to `validate_targets`, which `run` applies after merging
    /// `EMERGE_DEFAULT_OPTS`.
    pub fn parse<I, S>(args: I) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let request = Self::parse_options(args)?;
        if request.action.takes_targets() && !request.action.validates_own_targets() {
            for target in &request.raw_targets {
                if !is_deferred_package_name(target) {
                    check_target(target)?;
                }
            }
        }
        Ok(request)
    }

    /// Parses an argument list the way `_emerge.main.parse_opts` does, without
    /// the target check: emerge checks targets only in `actions.run_action`,
    /// after `EMERGE_DEFAULT_OPTS` is merged and the options are validated.
    /// A target that is not a valid atom is left out of `targets` (it stays in
    /// `raw_targets`); call `validate_targets` before acting on the request.
    pub fn parse_options<I, S>(args: I) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        parse_args(args)?.finish()
    }

    /// Parses command-line arguments with an explicit `EMERGE_DEFAULT_OPTS`
    /// value. Defaults are shell-split and prepended, unless the command line
    /// enables `--ignore-default-opts` (including via an abbreviation). Like
    /// `parse_options`, this leaves the target check to `validate_targets`.
    pub fn parse_with_default_opts<I, S>(args: I, default_opts: &str) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        let command_line = parse_args(args.iter().cloned())?;
        command_line.selected_action()?;
        if command_line.options.ignore_default_opts {
            return command_line.finish();
        }

        let mut merged = split_default_opts(default_opts)?;
        if merged.is_empty() {
            return command_line.finish();
        }
        merged.extend(args);
        parse_args(merged)?.finish()
    }
}

impl Parser {
    fn selected_action(&self) -> Result<EmergeAction, CliError> {
        match self.actions.as_slice() {
            [first, second, ..] => Err(CliError::MultipleActions {
                first: *first,
                second: *second,
            }),
            [action] => Ok(*action),
            [] if self.options.deselect.is_yes() => Ok(EmergeAction::Deselect),
            [] => Ok(EmergeAction::Merge),
        }
    }

    fn finish(mut self) -> Result<EmergeRequest, CliError> {
        normalize_options(&mut self.options);
        let action = self.selected_action()?;
        finish(
            action,
            self.options,
            self.raw_targets,
            self.sets,
            self.raw_args,
        )
    }
}

fn parse_args<I, S>(args: I) -> Result<Parser, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut parser = Parser::new();

    let mut argv = args.into_iter().map(Into::into).peekable();
    let mut options_terminated = false;
    while let Some(arg) = argv.next() {
        if options_terminated {
            parser.push_positional(arg);
        } else if arg == "--" {
            options_terminated = true;
        } else if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((n, v)) => (format!("--{n}"), Some(v.to_string())),
                None => (arg.clone(), None),
            };
            let resolved = resolve_long_option(&name, &arg)?;
            let name = resolved.name;
            let value = if value.is_none() {
                match value_spec(name) {
                    Some(_) if !resolved.exact => match argv.peek() {
                        Some(next) if !next.starts_with('-') || next == "-" => argv.next(),
                        _ => {
                            return Err(CliError::MissingOptionValue {
                                option: argument_label(name).to_string(),
                            });
                        }
                    },
                    Some(ValueSpec::Optional(kind)) => next_value(&mut argv, kind),
                    Some(ValueSpec::Required(_)) => match argv.peek() {
                        Some(next) if !next.starts_with('-') || next == "-" => argv.next(),
                        _ => {
                            return Err(CliError::InvalidOptionValue {
                                option: name.to_string(),
                                value: String::new(),
                            });
                        }
                    },
                    None => None,
                }
            } else {
                value
            };
            parser.apply_long(name, value.as_deref())?;
        } else if arg.starts_with('-') && arg.len() > 1 {
            parser.apply_short_cluster(&arg[1..], &mut argv)?;
        } else {
            parser.push_positional(arg);
        }
    }

    Ok(parser)
}

fn normalize_options(options: &mut EmergeOptions) {
    if options.changed_use {
        options.reinstall = Some("changed-use".to_string());
    }
    match options.select {
        YesNo::Yes => options.oneshot = false,
        YesNo::No => options.oneshot = true,
        YesNo::Unset => {}
    }
    options.usepkgonly = options.usepkgonly_value.is_yes();
    options.usepkg = options.usepkg_value.is_yes() || options.usepkgonly;
    if options.rebuild_if_unbuilt.is_yes() {
        options.rebuild_if_new_rev = YesNo::Unset;
        options.rebuild_if_new_ver = YesNo::Unset;
    } else if options.rebuild_if_new_rev.is_yes() {
        options.rebuild_if_new_ver = YesNo::Unset;
    }
}

fn finish(
    action: EmergeAction,
    options: EmergeOptions,
    raw_targets: Vec<String>,
    sets: Vec<String>,
    raw_args: Vec<String>,
) -> Result<EmergeRequest, CliError> {
    if action == EmergeAction::Search && raw_targets.is_empty() {
        return Err(CliError::MissingSearchTerm);
    }

    // Actions that take neither atoms nor free terms reject stray targets,
    // unless a package set was given (e.g. `--depclean @world`).
    if !action.takes_targets()
        && !action.takes_free_terms()
        && let Some(target) = raw_targets.first()
        && (sets.is_empty() || action == EmergeAction::Info)
    {
        return Err(CliError::UnexpectedTarget {
            action,
            target: target.clone(),
        });
    }

    let targets = if action.takes_targets() {
        // Invalid targets are reported by `validate_targets` alone.
        raw_targets
            .iter()
            .filter_map(|target| parse_target_atom(target).ok().flatten())
            .collect()
    } else {
        Vec::new()
    };

    Ok(EmergeRequest {
        action,
        options,
        targets,
        raw_targets,
        sets,
        raw_args,
    })
}

fn parse_target_atom(target: &str) -> Result<Option<Atom>, CliError> {
    let invalid = |reason: String| CliError::InvalidTarget {
        target: target.to_string(),
        reason,
    };
    if is_deferred_package_name(target) {
        return Ok(None);
    }

    let atom = Atom::parse_with_options(target, DEPENDENCY_ATOM_OPTIONS)
        .map_err(|err| invalid(err.to_string()))?;
    // `is_valid_package_atom` calls `isvalidatom(allow_blockers=False)`.
    if atom.blocker.is_some() {
        return Err(invalid("blocker atoms are not package targets".to_string()));
    }
    Ok(Some(atom))
}

impl EmergeRequest {
    /// `actions.run_action`'s target check, the only place diverge reports an
    /// invalid target. It runs after option parsing, once `EMERGE_DEFAULT_OPTS`
    /// is merged:
    ///
    /// ```python
    /// for x in myfiles:
    ///     if x.startswith(SETPREFIX) or is_valid_package_atom(x, allow_repo=True):
    ///         continue
    ///     if x[:1] == os.sep:
    ///         continue
    ///     try:
    ///         os.lstat(x)
    ///         continue
    ///     except OSError:
    ///         pass
    /// ```
    ///
    /// Sets are already split off into `sets`. A target that starts with
    /// `os.sep`, or that `os.lstat` finds as a path from the working
    /// directory, is skipped and never reported here; both skips are ported.
    ///
    /// `is_valid_package_atom` checks a name without a category through
    /// `insert_category_into_atom(x, "cat")`, which puts `cat/` before the
    /// first word character. Checking a deferred name as `cat/<name>` is the
    /// same thing only because deferred names never start with an operator or
    /// `!` (see `is_deferred_package_name`), so a bare `pkg-1` is still a
    /// versioned atom without an operator. Every other target is checked as
    /// typed with `isvalidatom(allow_blockers=False, allow_repo=True)`.
    pub fn validate_targets(&self) -> Result<(), CliError> {
        if !self.action.takes_targets() || self.action.validates_own_targets() {
            return Ok(());
        }
        for target in &self.raw_targets {
            let Err(error) = check_target(target) else {
                continue;
            };
            if target.starts_with('/') || std::fs::symlink_metadata(target).is_ok() {
                continue;
            }
            return Err(error);
        }
        Ok(())
    }
}

/// `portage.dep.is_valid_package_atom(target, allow_repo=True)`, as
/// `validate_targets` documents it.
fn check_target(target: &str) -> Result<(), CliError> {
    if is_deferred_package_name(target) {
        return Atom::parse_with_options(&format!("cat/{target}"), DEPENDENCY_ATOM_OPTIONS)
            .map(|_| ())
            .map_err(|err| CliError::InvalidTarget {
                target: target.to_string(),
                reason: err.to_string(),
            });
    }
    parse_target_atom(target).map(|_| ())
}

/// A plain package name without a category, resolved later against the
/// databases.
fn is_deferred_package_name(target: &str) -> bool {
    !target.contains('/')
        && !matches!(
            target.as_bytes().first(),
            Some(b'<' | b'>' | b'=' | b'~' | b'!')
        )
        && !target.contains('[')
        && !target.contains(':')
}
