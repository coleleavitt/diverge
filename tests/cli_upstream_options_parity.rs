//! Parser parity for the long-option tables in
//! `research/portage/lib/_emerge/main.py` (`options`, `argument_options`,
//! `longopt_aliases`, and `insert_optional_args`).

use diverge::cli::{CliError, EmergeAction, EmergeRequest, RootDeps, SyncSubmodule, YesNo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorClass {
    MissingSearchTerm,
    UnexpectedTarget,
    UnknownOption,
    AmbiguousOption,
    MissingOptionValue,
    InvalidTarget,
    InvalidOptionValue,
    MultipleActions,
    UnsupportedPkgFormat,
}

fn error_class(error: &CliError) -> ErrorClass {
    match error {
        CliError::MissingSearchTerm => ErrorClass::MissingSearchTerm,
        CliError::UnexpectedTarget { .. } => ErrorClass::UnexpectedTarget,
        CliError::UnknownOption(_) => ErrorClass::UnknownOption,
        CliError::AmbiguousOption { .. } => ErrorClass::AmbiguousOption,
        CliError::MissingOptionValue { .. } => ErrorClass::MissingOptionValue,
        CliError::InvalidTarget { .. } => ErrorClass::InvalidTarget,
        CliError::InvalidOptionValue { .. } => ErrorClass::InvalidOptionValue,
        // parse_opts rejecting an empty stored value ("Invalid --jobs parameter: ''").
        CliError::EmptyParameter(_) => ErrorClass::InvalidOptionValue,
        // argparse rejecting an empty value for an option with choices.
        CliError::EmptyChoice(_) => ErrorClass::InvalidOptionValue,
        CliError::MultipleActions { .. } => ErrorClass::MultipleActions,
        CliError::UnsupportedPkgFormat(_) => ErrorClass::UnsupportedPkgFormat,
        CliError::InvalidDefaultOptions(_) => unreachable!("tested through the defaults API"),
    }
}

#[test]
fn validates_repeatable_atom_list_values_like_portage() {
    let strict_options = [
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

    for option in strict_options {
        let valid = format!("{option}=pkg pkg*:0 pkg-* cat/pkg-1* cat/pkg:*");
        EmergeRequest::parse([valid]).unwrap();

        for invalid in ["=cat/pkg-1", "cat/pkg::repo", "!cat/pkg", "cat/pkg[foo]"] {
            let argument = format!("{option}={invalid}");
            assert!(matches!(
                EmergeRequest::parse([argument]),
                Err(CliError::InvalidOptionValue { option: parsed, value })
                    if parsed == option && value == invalid
            ));
        }
    }

    EmergeRequest::parse(["--buildpkg-exclude==cat/pkg-1 cat/pkg::repo pkg*:0"]).unwrap();
    for invalid in ["!cat/pkg", "cat/pkg[foo]"] {
        let argument = format!("--buildpkg-exclude={invalid}");
        assert!(matches!(
            EmergeRequest::parse([argument]),
            Err(CliError::InvalidOptionValue { option, value })
                if option == "--buildpkg-exclude" && value == invalid
        ));
    }
}

#[test]
fn deselect_promotes_to_an_action_only_when_enabled_without_an_explicit_action() {
    let request = EmergeRequest::parse(["--deselect", "cat/pkg", "@world"]).unwrap();
    assert_eq!(request.action, EmergeAction::Deselect);
    assert_eq!(request.targets[0].cp(), "cat/pkg");
    assert_eq!(request.sets, ["world"]);

    let request = EmergeRequest::parse(["-W", "cat/pkg"]).unwrap();
    assert_eq!(request.action, EmergeAction::Deselect);

    let request = EmergeRequest::parse(["-W", "n", "cat/pkg"]).unwrap();
    assert_eq!(request.action, EmergeAction::Merge);
    assert_eq!(request.raw_targets, ["cat/pkg"]);

    let request = EmergeRequest::parse(["--deselect=n", "cat/pkg"]).unwrap();
    assert_eq!(request.action, EmergeAction::Merge);

    let request = EmergeRequest::parse(["--unmerge", "--deselect", "cat/pkg"]).unwrap();
    assert_eq!(request.action, EmergeAction::Unmerge);
    assert_eq!(request.options.deselect, YesNo::Yes);
}

#[test]
fn switch_only_long_options_reject_explicit_values() {
    let switches = [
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
    ];
    let actions = [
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
    ];

    for option in switches.into_iter().chain(actions) {
        let argument = format!("{option}=y");
        assert!(matches!(
            EmergeRequest::parse([argument]),
            Err(CliError::InvalidOptionValue { option: parsed, value })
                if parsed == option && value == "y"
        ));
    }
}

#[test]
fn root_options_retain_upstream_spelling_without_cli_path_normalization() {
    let request = EmergeRequest::parse([
        "--root=/target//a/../",
        "--config-root",
        "relative/config/../",
    ])
    .unwrap();
    assert_eq!(request.options.root.as_deref(), Some("/target//a/../"));
    assert_eq!(
        request.options.config_root.as_deref(),
        Some("relative/config/../")
    );

    let empty = EmergeRequest::parse(["--root=", "--config-root="]).unwrap();
    assert_eq!(empty.options.root.as_deref(), Some(""));
    assert_eq!(empty.options.config_root.as_deref(), Some(""));

    for option in ["--root", "--config-root"] {
        assert!(matches!(
            EmergeRequest::parse([option, "--pretend"]),
            Err(CliError::InvalidOptionValue { option: parsed, value })
                if parsed == option && value.is_empty()
        ));
    }
}

#[test]
fn stores_upstream_switches_that_were_missing() {
    let request = EmergeRequest::parse([
        "--alphabetical",
        "--ask-enter-invalid",
        "--digest",
        "--verbose-conflicts",
        "--ignore-default-opts",
        "--nobindeps",
        "--quiet-repo-display",
        "--quiet-unmerge-warn",
        "--unordered-display",
        "--update-if-installed",
    ])
    .unwrap();

    assert!(request.options.alphabetical);
    assert!(request.options.ask_enter_invalid);
    assert!(request.options.digest);
    assert!(request.options.verbose_conflicts);
    assert!(request.options.ignore_default_opts);
    assert!(request.options.nobindeps);
    assert!(request.options.quiet_repo_display);
    assert!(request.options.quiet_unmerge_warn);
    assert!(request.options.unordered_display);
    assert!(request.options.update_if_installed);
}

#[test]
fn parses_and_stores_advanced_autounmask_controls() {
    let request = EmergeRequest::parse([
        "--autounmask-backtrack=y",
        "--autounmask-continue",
        "--autounmask-only=n",
        "--autounmask-license=y",
        "--autounmask-unrestricted-atoms=n",
        "--autounmask-use=y",
        "--autounmask-keep-keywords",
        "--autounmask-keep-masks=n",
        "--autounmask-write=y",
        "dev-libs/A",
    ])
    .unwrap();

    assert_eq!(request.options.autounmask_backtrack, YesNo::Yes);
    assert_eq!(request.options.autounmask_continue, YesNo::Yes);
    assert_eq!(request.options.autounmask_only, YesNo::No);
    assert_eq!(request.options.autounmask_license, YesNo::Yes);
    assert_eq!(request.options.autounmask_unrestricted_atoms, YesNo::No);
    assert_eq!(request.options.autounmask_use, YesNo::Yes);
    assert_eq!(request.options.autounmask_keep_keywords, YesNo::Yes);
    assert_eq!(request.options.autounmask_keep_masks, YesNo::No);
    assert_eq!(request.options.autounmask_write, YesNo::Yes);
    assert_eq!(request.raw_targets, ["dev-libs/A"]);

    assert!(matches!(
        EmergeRequest::parse(["--autounmask-license=maybe", "dev-libs/A"]),
        Err(CliError::InvalidOptionValue { option, value })
            if option == "--autounmask-license" && value == "maybe"
    ));
}

#[test]
fn stores_binary_package_controls_and_repeatable_atom_lists() {
    let request = EmergeRequest::parse([
        "--binpkg-changed-deps=n",
        "--binpkg-respect-use",
        "--buildpkg=n",
        "--buildpkg-exclude=dev-libs/A app-misc/B",
        "--getbinpkgonly",
        "--getbinpkg-exclude=dev-libs/C",
        "--getbinpkg-exclude",
        "app-misc/D",
        "--getbinpkg-include=dev-libs/E",
        "--usepkg=n",
        "--usepkgonly=n",
        "--usepkg-exclude=dev-libs/F",
        "--usepkg-include=dev-libs/G",
        "--usepkg-exclude-live=n",
        "--useoldpkg-atoms=dev-libs/H",
    ])
    .unwrap();

    assert_eq!(request.options.binpkg_changed_deps, YesNo::No);
    assert_eq!(request.options.binpkg_respect_use, YesNo::Yes);
    assert_eq!(request.options.buildpkg_value, YesNo::No);
    assert!(!request.options.buildpkg);
    assert_eq!(request.options.buildpkg_exclude, ["dev-libs/A app-misc/B"]);
    assert_eq!(request.options.getbinpkgonly, YesNo::Yes);
    assert_eq!(
        request.options.getbinpkg_exclude,
        ["dev-libs/C", "app-misc/D"]
    );
    assert_eq!(request.options.getbinpkg_include, ["dev-libs/E"]);
    assert_eq!(request.options.usepkg_value, YesNo::No);
    assert_eq!(request.options.usepkgonly_value, YesNo::No);
    // run_action sets --usepkgonly and --usepkg for --getbinpkgonly whatever
    // --usepkg=n/--usepkgonly=n said (actions.py:3985-3996).
    assert!(request.options.usepkg);
    assert!(request.options.usepkgonly);
    assert_eq!(request.options.usepkg_exclude, ["dev-libs/F"]);
    assert_eq!(request.options.usepkg_include, ["dev-libs/G"]);
    assert_eq!(request.options.usepkg_exclude_live, YesNo::No);
    assert_eq!(request.options.useoldpkg_atoms, ["dev-libs/H"]);
}

#[test]
fn stores_reinstall_and_rebuild_controls() {
    let request = EmergeRequest::parse([
        "--reinstall-atoms=dev-libs/A",
        "--rebuild-exclude=dev-libs/B",
        "--rebuild-ignore=dev-libs/C",
        "--rebuild-if-new-slot=n",
        "--rebuild-if-new-rev=y",
        "--rebuild-if-new-ver=n",
        "--rebuild-if-unbuilt",
        "--rebuilt-binaries=n",
        "--rebuilt-binaries-timestamp=1720000000",
    ])
    .unwrap();

    assert_eq!(request.options.reinstall_atoms, ["dev-libs/A"]);
    assert_eq!(request.options.rebuild_exclude, ["dev-libs/B"]);
    assert_eq!(request.options.rebuild_ignore, ["dev-libs/C"]);
    assert_eq!(request.options.rebuild_if_new_slot, YesNo::No);
    assert_eq!(request.options.rebuild_if_new_rev, YesNo::Unset);
    assert_eq!(request.options.rebuild_if_new_ver, YesNo::Unset);
    assert_eq!(request.options.rebuild_if_unbuilt, YesNo::Yes);
    assert_eq!(request.options.rebuilt_binaries, YesNo::No);
    assert_eq!(
        request.options.rebuilt_binaries_timestamp,
        Some(1_720_000_000)
    );
}

#[test]
fn stores_root_config_and_environment_overrides() {
    let request = EmergeRequest::parse([
        "--accept-properties=-interactive",
        "--accept-restrict=mirror",
        "--config-root=/config",
        "--prefix=/gentoo",
        "--pkg-format=gpkg",
        "--quickpkg-direct-root=/packages",
        "--root=/target",
        "--root-deps=rdeps",
        "--sysroot=/sysroot",
    ])
    .unwrap();

    assert_eq!(
        request.options.accept_properties.as_deref(),
        Some("-interactive")
    );
    assert_eq!(request.options.accept_restrict.as_deref(), Some("mirror"));
    assert_eq!(request.options.config_root.as_deref(), Some("/config"));
    assert_eq!(request.options.prefix.as_deref(), Some("/gentoo"));
    assert_eq!(request.options.pkg_format.as_deref(), Some("gpkg"));
    assert_eq!(
        request.options.quickpkg_direct_root.as_deref(),
        Some("/packages")
    );
    assert_eq!(request.options.root.as_deref(), Some("/target"));
    assert_eq!(request.options.root_deps, Some(RootDeps::Runtime));
    assert_eq!(request.options.sysroot.as_deref(), Some("/sysroot"));

    assert!(matches!(
        EmergeRequest::parse(["--root"]),
        Err(CliError::InvalidOptionValue { option, value })
            if option == "--root" && value.is_empty()
    ));
}

#[test]
fn stores_dependency_graph_policy_choices() {
    let request = EmergeRequest::parse([
        "--changed-deps=n",
        "--changed-deps-report",
        "--changed-slot=y",
        "--complete-graph=n",
        "--complete-graph-if-new-use=y",
        "--complete-graph-if-new-ver=n",
        "--depclean-lib-check",
        "--dynamic-deps=n",
        "--ignore-built-slot-operator-deps=y",
        "--ignore-soname-deps=n",
        "--ignore-world",
        "--implicit-system-deps=y",
        "--onlydeps-with-ideps=n",
        "--onlydeps-with-rdeps=y",
        "--use-ebuild-visibility=n",
        "--with-bdeps=n",
        "--with-bdeps-auto=y",
        "--with-test-deps=n",
    ])
    .unwrap();

    assert_eq!(request.options.changed_deps, YesNo::No);
    assert_eq!(request.options.changed_deps_report, YesNo::Yes);
    assert_eq!(request.options.changed_slot, YesNo::Yes);
    assert_eq!(request.options.complete_graph_value, YesNo::No);
    assert!(!request.options.complete_graph);
    assert_eq!(request.options.complete_graph_if_new_use, YesNo::Yes);
    assert_eq!(request.options.complete_graph_if_new_ver, YesNo::No);
    assert_eq!(request.options.depclean_lib_check, YesNo::Yes);
    assert_eq!(request.options.dynamic_deps, YesNo::No);
    assert_eq!(request.options.ignore_built_slot_operator_deps, YesNo::Yes);
    assert_eq!(request.options.ignore_soname_deps, YesNo::No);
    assert_eq!(request.options.ignore_world, YesNo::Yes);
    assert_eq!(request.options.implicit_system_deps, YesNo::Yes);
    assert_eq!(request.options.onlydeps_with_ideps, YesNo::No);
    assert_eq!(request.options.onlydeps_with_rdeps, YesNo::Yes);
    assert_eq!(request.options.use_ebuild_visibility, YesNo::No);
    assert_eq!(request.options.with_bdeps, YesNo::No);
    assert_eq!(request.options.with_bdeps_auto, YesNo::Yes);
    assert_eq!(request.options.with_test_deps, YesNo::No);
}

#[test]
fn stores_remaining_choice_options_without_discarding_no_values() {
    let request = EmergeRequest::parse([
        "--alert",
        "--deselect=n",
        "--fail-clean",
        "--fuzzy-search=n",
        "--misspell-suggestions=y",
        "--package-moves=n",
        "--quickpkg-direct=y",
        "--quiet-build=n",
        "--quiet-fail",
        "--read-news=n",
        "--regex-search-auto=y",
        "--search-index=n",
        "--select=n",
        "--selective=n",
        "--verbose=n",
        "--verbose-missing-ebuilds",
        "--verbose-slot-rebuilds=n",
    ])
    .unwrap();

    assert_eq!(request.options.alert, YesNo::Yes);
    assert_eq!(request.options.deselect, YesNo::No);
    assert_eq!(request.options.fail_clean, YesNo::Yes);
    assert_eq!(request.options.fuzzy_search, YesNo::No);
    assert_eq!(request.options.misspell_suggestions, YesNo::Yes);
    assert_eq!(request.options.package_moves, YesNo::No);
    assert_eq!(request.options.quickpkg_direct, YesNo::Yes);
    assert_eq!(request.options.quiet_build, YesNo::No);
    assert_eq!(request.options.quiet_fail, YesNo::Yes);
    assert_eq!(request.options.read_news, YesNo::No);
    assert_eq!(request.options.regex_search_auto, YesNo::Yes);
    assert_eq!(request.options.search_index, YesNo::No);
    assert_eq!(request.options.select, YesNo::No);
    assert!(request.options.oneshot);
    assert_eq!(request.options.selective_value, YesNo::No);
    assert!(!request.options.selective);
    assert_eq!(request.options.verbose_value, YesNo::No);
    assert!(!request.options.verbose);
    assert_eq!(request.options.verbose_missing_ebuilds, YesNo::Yes);
    assert_eq!(request.options.verbose_slot_rebuilds, YesNo::No);
}

#[test]
fn stores_excludes_and_validates_sync_submodules() {
    let request = EmergeRequest::parse([
        "--exclude=dev-libs/A",
        "--exclude",
        "app-misc/B",
        "--sync-submodule=glsa",
        "--sync-submodule=news",
        "--sync-submodule=profiles",
    ])
    .unwrap();

    assert_eq!(request.options.exclude, ["dev-libs/A", "app-misc/B"]);
    assert_eq!(
        request.options.sync_submodule,
        [
            SyncSubmodule::Glsa,
            SyncSubmodule::News,
            SyncSubmodule::Profiles,
        ]
    );
    assert!(matches!(
        EmergeRequest::parse(["--sync-submodule=metadata"]),
        Err(CliError::InvalidOptionValue { option, value })
            if option == "--sync-submodule" && value == "metadata"
    ));
}

#[test]
fn parses_numeric_and_scheduler_controls_with_upstream_value_rules() {
    let request = EmergeRequest::parse([
        "--backtrack=7",
        "--deep=3",
        "--jobs=y",
        "--jobs-tmpdir-require-free-gb=8",
        "--keep-going=n",
        "--load-average=2.5",
        "--search-similarity=77.5",
    ])
    .unwrap();

    assert_eq!(request.options.backtrack, Some(7));
    assert!(request.options.deep);
    assert_eq!(request.options.deep_depth, Some(3));
    assert_eq!(request.options.jobs, None);
    assert_eq!(request.options.jobs_auto, YesNo::Yes);
    assert_eq!(request.options.jobs_tmpdir_require_free_gb, Some(8));
    assert_eq!(request.options.keep_going_value, YesNo::No);
    assert!(!request.options.keep_going);
    assert_eq!(request.options.load_average_limit, Some(2.5));
    assert_eq!(request.options.search_similarity, Some(77.5));

    let bare = EmergeRequest::parse(["--deep", "--jobs", "--load-average", "dev-libs/A"]).unwrap();
    assert!(bare.options.deep);
    assert_eq!(bare.options.deep_depth, None);
    assert_eq!(bare.options.jobs_auto, YesNo::Yes);
    assert!(bare.options.load_average_requested);
    assert_eq!(bare.options.load_average_limit, None);
    assert_eq!(bare.raw_targets, ["dev-libs/A"]);

    for (option, value) in [
        ("--backtrack", "-1"),
        ("--deep", "-1"),
        ("--load-average", "0"),
        ("--search-similarity", "100.1"),
    ] {
        let arg = format!("{option}={value}");
        assert!(matches!(
            EmergeRequest::parse([arg]),
            Err(CliError::InvalidOptionValue { .. })
        ));
    }

    assert!(matches!(
        EmergeRequest::parse(["--jobs-tmpdir-require-free-gb"]),
        Err(CliError::InvalidOptionValue { .. })
    ));
}

#[test]
fn accepts_every_upstream_long_option_and_alias() {
    let actions = [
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
    ];
    let switches = [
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
    ];
    let valued = [
        ("--alert", "y"),
        ("--ask", "y"),
        ("--autounmask", "y"),
        ("--autounmask-backtrack", "y"),
        ("--autounmask-continue", "y"),
        ("--autounmask-only", "y"),
        ("--autounmask-license", "y"),
        ("--autounmask-unrestricted-atoms", "y"),
        ("--autounmask-use", "y"),
        ("--autounmask-keep-keywords", "y"),
        ("--autounmask-keep-masks", "y"),
        ("--autounmask-write", "y"),
        ("--accept-properties", "interactive"),
        ("--accept-restrict", "mirror"),
        ("--backtrack", "1"),
        ("--binpkg-changed-deps", "y"),
        ("--buildpkg", "y"),
        ("--buildpkg-exclude", "dev-libs/A"),
        ("--changed-deps", "y"),
        ("--changed-deps-report", "y"),
        ("--changed-slot", "y"),
        ("--config-root", "/config"),
        ("--color", "y"),
        ("--complete-graph", "y"),
        ("--complete-graph-if-new-use", "y"),
        ("--complete-graph-if-new-ver", "y"),
        ("--deep", "1"),
        ("--depclean-lib-check", "y"),
        ("--deselect", "y"),
        ("--dynamic-deps", "y"),
        ("--exclude", "dev-libs/A"),
        ("--fail-clean", "y"),
        ("--fuzzy-search", "y"),
        ("--ignore-built-slot-operator-deps", "y"),
        ("--ignore-soname-deps", "y"),
        ("--ignore-world", "y"),
        ("--implicit-system-deps", "y"),
        ("--jobs", "1"),
        ("--jobs-tmpdir-require-free-gb", "1"),
        ("--keep-going", "y"),
        ("--load-average", "1.5"),
        ("--misspell-suggestions", "y"),
        ("--with-bdeps", "y"),
        ("--with-bdeps-auto", "y"),
        ("--reinstall", "changed-use"),
        ("--reinstall-atoms", "dev-libs/A"),
        ("--binpkg-respect-use", "y"),
        ("--getbinpkg", "y"),
        ("--getbinpkgonly", "y"),
        ("--getbinpkg-exclude", "dev-libs/A"),
        ("--getbinpkg-include", "dev-libs/A"),
        ("--usepkg-exclude", "dev-libs/A"),
        ("--usepkg-include", "dev-libs/A"),
        ("--onlydeps-with-ideps", "y"),
        ("--onlydeps-with-rdeps", "y"),
        ("--rebuild-exclude", "dev-libs/A"),
        ("--rebuild-ignore", "dev-libs/A"),
        ("--package-moves", "y"),
        ("--prefix", "/gentoo"),
        ("--pkg-format", "gpkg"),
        ("--quickpkg-direct", "y"),
        ("--quickpkg-direct-root", "/packages"),
        ("--quiet", "y"),
        ("--quiet-build", "y"),
        ("--quiet-fail", "y"),
        ("--read-news", "y"),
        ("--rebuild-if-new-slot", "y"),
        ("--rebuild-if-new-rev", "y"),
        ("--rebuild-if-new-ver", "y"),
        ("--rebuild-if-unbuilt", "y"),
        ("--rebuilt-binaries", "y"),
        ("--rebuilt-binaries-timestamp", "1"),
        ("--regex-search-auto", "y"),
        ("--root", "/target"),
        ("--root-deps", "rdeps"),
        ("--search-index", "y"),
        ("--search-similarity", "50"),
        ("--select", "y"),
        ("--selective", "y"),
        ("--sync-submodule", "glsa"),
        ("--sysroot", "/sysroot"),
        ("--use-ebuild-visibility", "y"),
        ("--useoldpkg-atoms", "dev-libs/A"),
        ("--usepkg", "y"),
        ("--usepkgonly", "y"),
        ("--usepkg-exclude-live", "y"),
        ("--verbose", "y"),
        ("--verbose-missing-ebuilds", "y"),
        ("--verbose-slot-rebuilds", "y"),
        ("--with-test-deps", "y"),
    ];
    let aliases = ["--cols", "--skip-first"];

    assert_eq!(
        (actions.len(), switches.len(), valued.len(), aliases.len()),
        (16, 31, 90, 2)
    );

    let mut failures = Vec::new();
    for option in actions {
        let result = if option == "--search" {
            EmergeRequest::parse([option, "term"])
        } else {
            EmergeRequest::parse([option])
        };
        if let Err(error) = result {
            failures.push((option.to_string(), error));
        }
    }
    for option in switches {
        let result = if option == "--searchdesc" {
            EmergeRequest::parse([option, "term"])
        } else {
            EmergeRequest::parse([option])
        };
        if let Err(error) = result {
            failures.push((option.to_string(), error));
        }
    }
    for (option, value) in valued {
        let argument = format!("{option}={value}");
        if let Err(error) = EmergeRequest::parse([argument.clone()]) {
            failures.push((argument, error));
        }
    }
    for alias in aliases {
        if let Err(error) = EmergeRequest::parse([alias]) {
            failures.push((alias.to_string(), error));
        }
    }

    assert!(
        failures.is_empty(),
        "upstream long-option failures: {failures:#?}"
    );
}

#[test]
fn parses_attached_short_values_and_separated_optional_values() {
    let request = EmergeRequest::parse(["-D3", "-j4", "-l2.5", "-a", "n", "dev-libs/A"]).unwrap();

    assert!(request.options.deep);
    assert_eq!(request.options.deep_depth, Some(3));
    assert_eq!(request.options.jobs, Some(4));
    assert_eq!(request.options.load_average_limit, Some(2.5));
    assert_eq!(request.options.ask, YesNo::No);

    let clustered = EmergeRequest::parse(["-avuDN", "@world"]).unwrap();
    assert_eq!(clustered.options.ask, YesNo::Yes);
    assert!(clustered.options.verbose);
    assert!(clustered.options.update);
    assert!(clustered.options.deep);
    assert!(clustered.options.newuse);

    let ambiguous = EmergeRequest::parse(["-an", "dev-libs/A"]).unwrap();
    assert_eq!(ambiguous.options.ask, YesNo::Yes);
    assert!(ambiguous.options.noreplace);
}

#[test]
fn short_select_and_deselect_values_match_portage() {
    let select = EmergeRequest::parse(["-w", "n", "dev-libs/A"]).unwrap();
    assert_eq!(select.action, EmergeAction::Merge);
    assert_eq!(select.options.select, YesNo::No);
    assert!(select.options.oneshot);
    assert!(!select.options.columns);

    let deselect = EmergeRequest::parse(["-W", "n", "dev-libs/A"]).unwrap();
    assert_eq!(deselect.action, EmergeAction::Merge);
    assert_eq!(deselect.options.deselect, YesNo::No);

    let fetch = EmergeRequest::parse(["-g", "n", "dev-libs/A"]).unwrap();
    assert_eq!(fetch.options.getbinpkg, YesNo::No);
    assert!(!fetch.options.usepkg);

    // run_action: --getbinpkgonly sets --usepkgonly (actions.py:3988-3989).
    let fetch_only = EmergeRequest::parse(["-G", "dev-libs/A"]).unwrap();
    assert_eq!(fetch_only.options.getbinpkgonly, YesNo::Yes);
    assert!(fetch_only.options.usepkgonly);

    let choices = EmergeRequest::parse([
        "-A",
        "n",
        "-b",
        "n",
        "-k",
        "n",
        "-K",
        "n",
        "-q",
        "n",
        "-v",
        "n",
        "dev-libs/A",
    ])
    .unwrap();
    assert_eq!(choices.options.alert, YesNo::No);
    assert_eq!(choices.options.buildpkg_value, YesNo::No);
    assert_eq!(choices.options.usepkg_value, YesNo::No);
    assert_eq!(choices.options.usepkgonly_value, YesNo::No);
    assert_eq!(choices.options.quiet, YesNo::No);
    assert_eq!(choices.options.verbose_value, YesNo::No);

    let exclude = EmergeRequest::parse(["-X", "dev-libs/B", "dev-libs/A"]).unwrap();
    assert_eq!(exclude.options.exclude, ["dev-libs/B"]);
    assert_eq!(exclude.raw_targets, ["dev-libs/A"]);
}

#[test]
fn double_dash_terminates_option_parsing() {
    // After `--`, `--pretend` is a positional argument, not an option, so
    // run_action checks it with is_valid_package_atom and rejects it as
    // "'--pretend' is not a valid package atom." (as emerge does).
    assert!(matches!(
        EmergeRequest::parse(["--", "--pretend", "-p"]).and_then(|request| request.validate_targets()),
        Err(CliError::InvalidTarget { target, .. }) if target == "--pretend"
    ));
    // As search terms they are kept as given.
    let request = EmergeRequest::parse(["--search", "--", "--pretend", "-p"]).unwrap();
    assert!(!request.options.pretend);
    assert_eq!(request.raw_args, ["--pretend", "-p"]);
    assert_eq!(request.raw_targets, ["--pretend", "-p"]);

    let search = EmergeRequest::parse(["--search", "--", "-needle"]).unwrap();
    assert_eq!(search.action, EmergeAction::Search);
    assert_eq!(search.raw_targets, ["-needle"]);
}

#[test]
fn yes_no_choice_families_use_upstream_token_sets() {
    for value in ["True", "y", "n"] {
        EmergeRequest::parse([format!("--ask={value}"), "dev-libs/A".to_string()]).unwrap();
    }
    for value in ["true", "false", "yes", "no", "Y", "N"] {
        assert_eq!(
            EmergeRequest::parse([format!("--ask={value}")]),
            Err(CliError::InvalidOptionValue {
                option: "--ask".to_string(),
                value: value.to_string(),
            })
        );
    }

    for option in ["--color", "--autounmask-license", "--with-bdeps"] {
        for value in ["y", "n"] {
            EmergeRequest::parse([format!("{option}={value}")]).unwrap();
        }
        for value in ["True", "true", "yes", "no"] {
            assert_eq!(
                EmergeRequest::parse([format!("{option}={value}")]),
                Err(CliError::InvalidOptionValue {
                    option: option.to_string(),
                    value: value.to_string(),
                })
            );
        }
    }

    let separated_true = EmergeRequest::parse(["--ask", "True", "dev-libs/A"]).unwrap();
    assert_eq!(separated_true.options.ask, YesNo::Yes);
    assert_eq!(separated_true.raw_targets, ["True", "dev-libs/A"]);
}

#[test]
fn malformed_short_values_return_stable_structured_errors() {
    assert_eq!(
        EmergeRequest::parse(["-D3x", "dev-libs/A"]),
        Err(CliError::UnknownOption("-3x".to_string()))
    );
    assert_eq!(
        EmergeRequest::parse(["-j4.5", "dev-libs/A"]),
        Err(CliError::UnknownOption("-4.5".to_string()))
    );
    assert_eq!(
        EmergeRequest::parse(["--color"]),
        Err(CliError::InvalidOptionValue {
            option: "--color".to_string(),
            value: String::new(),
        })
    );
}

#[test]
fn unambiguous_long_abbreviations_follow_argparse_resolution() {
    let version = EmergeRequest::parse(["--vers"]).unwrap();
    assert_eq!(version.action, EmergeAction::Version);

    let request = EmergeRequest::parse([
        "--pret",
        "--colo=n",
        "--dee=4294967296",
        "--getbinpkg-e=dev-libs/B",
        "--getbinpkgo=y",
        "--skip-f",
        "dev-libs/A",
    ])
    .unwrap();

    assert!(request.options.pretend);
    assert_eq!(request.options.color, YesNo::No);
    assert!(request.options.deep);
    assert_eq!(request.options.deep_depth, Some(4_294_967_296));
    assert_eq!(request.options.getbinpkg_exclude, ["dev-libs/B"]);
    assert_eq!(request.options.getbinpkgonly, YesNo::Yes);
    assert!(request.options.skipfirst);

    let separated = EmergeRequest::parse(["--colo", "y", "dev-libs/A"]).unwrap();
    assert_eq!(separated.options.color, YesNo::Yes);
}

#[test]
fn ambiguous_and_unknown_long_prefixes_have_stable_structured_errors() {
    let ambiguous = EmergeRequest::parse(["--verb=y"]);
    assert_eq!(
        ambiguous,
        Err(CliError::AmbiguousOption {
            option: "--verb=y".to_string(),
            candidates: vec![
                "--verbose-conflicts".to_string(),
                "--verbose".to_string(),
                "--verbose-missing-ebuilds".to_string(),
                "--verbose-slot-rebuilds".to_string(),
            ],
        })
    );
    assert_eq!(
        ambiguous.unwrap_err().to_string(),
        "ambiguous option: --verb=y could match --verbose-conflicts, --verbose, \
         --verbose-missing-ebuilds, --verbose-slot-rebuilds"
    );

    assert_eq!(
        EmergeRequest::parse(["--skip"]),
        Err(CliError::AmbiguousOption {
            option: "--skip".to_string(),
            candidates: vec!["--skipfirst".to_string(), "--skip-first".to_string()],
        })
    );
    assert_eq!(
        EmergeRequest::parse(["--col"]),
        Err(CliError::AmbiguousOption {
            option: "--col".to_string(),
            candidates: vec![
                "--columns".to_string(),
                "--cols".to_string(),
                "--color".to_string(),
            ],
        })
    );

    let unknown = EmergeRequest::parse(["--getbinpkg-o=y"]).unwrap_err();
    assert_eq!(
        unknown,
        CliError::UnknownOption("--getbinpkg-o=y".to_string())
    );
    assert_eq!(
        unknown.to_string(),
        "unrecognized arguments: --getbinpkg-o=y"
    );
}

#[test]
fn abbreviated_argument_options_do_not_gain_exact_name_defaults() {
    for (argument, option) in [
        ("--dee", "--deep/-D"),
        ("--colo", "--color"),
        ("--getbinpkgo", "--getbinpkgonly/-G"),
    ] {
        let error = EmergeRequest::parse([argument]).unwrap_err();
        assert_eq!(
            error,
            CliError::MissingOptionValue {
                option: option.to_string(),
            }
        );
        assert_eq!(
            error.to_string(),
            format!("argument {option}: expected one argument")
        );
    }

    // An exact required-value option with no value left: argparse's
    // ArgumentError names the action by all its option strings
    // ("/".join(option_strings)), and _emerge/main.py:809-814 registers the
    // shortopt with it, so --exclude reads "--exclude/-X".
    for (args, label) in [
        (&["dev-libs/A", "-X"][..], "--exclude/-X"),
        (&["dev-libs/A", "--exclude"][..], "--exclude/-X"),
        (&["dev-libs/A", "--root"][..], "--root"),
    ] {
        let error = EmergeRequest::parse(args.iter().copied()).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("argument {label}: expected one argument")
        );
    }

    let exact = EmergeRequest::parse(["--deep", "--getbinpkgonly", "dev-libs/A"]).unwrap();
    assert!(exact.options.deep);
    assert_eq!(exact.options.getbinpkgonly, YesNo::Yes);
}

#[test]
fn integer_options_are_not_artificially_limited_to_u32() {
    let above_u32 = i64::from(u32::MAX) + 1;
    let maximum_unsigned = u64::MAX;
    let maximum_signed = i64::MAX;
    let request = EmergeRequest::parse([
        format!("--backtrack={above_u32}"),
        format!("--deep={maximum_unsigned}"),
        format!("--jobs={above_u32}"),
        format!("--jobs-tmpdir-require-free-gb={maximum_signed}"),
        format!("--rebuilt-binaries-timestamp={maximum_unsigned}"),
        "dev-libs/A".to_string(),
    ])
    .unwrap();

    assert_eq!(request.options.backtrack, Some(above_u32 as u64));
    assert_eq!(request.options.deep_depth, Some(maximum_unsigned));
    assert_eq!(request.options.jobs, Some(above_u32));
    assert_eq!(
        request.options.jobs_tmpdir_require_free_gb,
        Some(maximum_signed)
    );
    assert_eq!(
        request.options.rebuilt_binaries_timestamp,
        Some(maximum_unsigned)
    );

    let overflow = "18446744073709551616";
    let saturated = EmergeRequest::parse([
        format!("--backtrack={overflow}"),
        format!("--jobs={overflow}"),
    ])
    .unwrap();
    assert_eq!(saturated.options.backtrack, Some(u64::MAX));
    assert_eq!(saturated.options.jobs, Some(i64::MAX));
}

#[test]
fn upstream_option_class_differential_table() {
    // `main.py`: actions, options, argument_options action/choices variants,
    // aliases, insert_optional_args, and argparse abbreviation/terminator paths.
    let cases: &[(&str, &[&str])] = &[
        ("action", &["--version"]),
        ("switch", &["--pretend"]),
        ("optional choice", &["--ask"]),
        ("required choice", &["--color=y"]),
        ("optional integer", &["--deep"]),
        ("required integer", &["--backtrack=1"]),
        ("optional float", &["--load-average"]),
        ("required float", &["--search-similarity=50.5"]),
        ("stored string", &["--root=/target"]),
        ("appended string", &["--exclude=cat/pkg"]),
        ("choice append", &["--sync-submodule=news"]),
        ("alias", &["--skip-first"]),
        ("short optional value", &["-j4"]),
        ("short required value", &["-Xcat/pkg"]),
        ("unique abbreviation", &["--pret"]),
        ("terminator", &["--", "cat/pkg"]),
        (
            "terminated option as a search term",
            &["--search", "--", "--pretend"],
        ),
    ];

    for (class, args) in cases {
        assert!(
            EmergeRequest::parse(args.iter().copied()).is_ok(),
            "{class}: {args:?}"
        );
    }
}

#[test]
fn upstream_invalid_case_differential_table() {
    let cases: &[(&str, &[&str], ErrorClass)] = &[
        ("unknown long", &["--pretnd"], ErrorClass::UnknownOption),
        ("unknown short", &["-z"], ErrorClass::UnknownOption),
        ("ambiguous long", &["--verb"], ErrorClass::AmbiguousOption),
        (
            "abbreviated value missing",
            &["--colo"],
            ErrorClass::MissingOptionValue,
        ),
        (
            "switch with value",
            &["--pretend=y"],
            ErrorClass::InvalidOptionValue,
        ),
        (
            "invalid choice",
            &["--color=x"],
            ErrorClass::InvalidOptionValue,
        ),
        (
            "negative bounded integer",
            &["--backtrack=-1"],
            ErrorClass::InvalidOptionValue,
        ),
        (
            "invalid choice append",
            &["--sync-submodule=metadata"],
            ErrorClass::InvalidOptionValue,
        ),
        (
            "invalid target",
            &["cat/pkg[broken"],
            ErrorClass::InvalidTarget,
        ),
        (
            "search term missing",
            &["--search"],
            ErrorClass::MissingSearchTerm,
        ),
        (
            "target rejected by action",
            &["--info", "cat/pkg"],
            ErrorClass::UnexpectedTarget,
        ),
        (
            "conflicting actions",
            &["--depclean", "--unmerge"],
            ErrorClass::MultipleActions,
        ),
        (
            "terminated option is a package argument",
            &["--", "--pretend"],
            ErrorClass::InvalidTarget,
        ),
        (
            "syntax error precedes action conflict",
            &["--depclean", "--unmerge", "--wat"],
            ErrorClass::UnknownOption,
        ),
        (
            "value error precedes action conflict",
            &["--depclean", "--unmerge", "--color=x"],
            ErrorClass::InvalidOptionValue,
        ),
    ];

    for (name, args, expected) in cases {
        // run_action's target check (validate_targets) follows the parse.
        let error = EmergeRequest::parse(args.iter().copied())
            .and_then(|request| request.validate_targets())
            .unwrap_err();
        assert_eq!(error_class(&error), *expected, "{name}: {error}");
    }
}

#[test]
fn optional_values_and_short_clusters_follow_insert_optional_args() {
    let cases: &[(&[&str], YesNo, &[&str])] = &[
        (&["--ask", "cat/pkg"], YesNo::Yes, &["cat/pkg"]),
        (&["--ask", "n", "cat/pkg"], YesNo::No, &["cat/pkg"]),
        (
            &["--ask", "True", "cat/pkg"],
            YesNo::Yes,
            &["True", "cat/pkg"],
        ),
        (&["-an", "cat/pkg"], YesNo::Yes, &["cat/pkg"]),
        (&["-pa", "n", "cat/pkg"], YesNo::Yes, &["n", "cat/pkg"]),
    ];
    for (args, ask, targets) in cases {
        let request = EmergeRequest::parse(args.iter().copied()).unwrap();
        assert_eq!(request.options.ask, *ask, "{args:?}");
        assert_eq!(request.raw_targets, *targets, "{args:?}");
    }

    let reordered = EmergeRequest::parse(["-j4D", "cat/pkg"]).unwrap();
    assert!(reordered.options.deep);
    assert_eq!(reordered.options.deep_depth, None);
    assert_eq!(reordered.options.jobs, Some(4));
    assert_eq!(
        EmergeRequest::parse(["-D3x", "cat/pkg"]),
        Err(CliError::UnknownOption("-3x".to_string()))
    );
    assert_eq!(
        EmergeRequest::parse(["-zP"]),
        Err(CliError::UnknownOption("-zP".to_string()))
    );
}

#[test]
fn repeated_scalars_and_post_parse_precedence_match_portage() {
    let request = EmergeRequest::parse([
        "--root=a",
        "--root=b",
        "--color=y",
        "--color=n",
        "--jobs=2",
        "--jobs=3",
        "--exclude=cat/a",
        "--exclude=cat/b",
        "--select=y",
        "--oneshot",
        "--changed-use",
        "--rebuild-if-new-ver=y",
        "--rebuild-if-new-rev=y",
        "--rebuild-if-unbuilt=y",
        "--usepkg=n",
        "--usepkgonly=y",
    ])
    .unwrap();

    assert_eq!(request.options.regex_search_auto, YesNo::Yes);
    assert_eq!(request.options.root.as_deref(), Some("b"));
    assert_eq!(request.options.color, YesNo::No);
    assert_eq!(request.options.jobs, Some(3));
    assert_eq!(request.options.exclude, ["cat/a", "cat/b"]);
    assert!(!request.options.oneshot);
    assert_eq!(request.options.reinstall.as_deref(), Some("changed-use"));
    assert_eq!(request.options.rebuild_if_new_rev, YesNo::Unset);
    assert_eq!(request.options.rebuild_if_new_ver, YesNo::Unset);
    assert!(request.options.usepkgonly);
    assert!(request.options.usepkg);

    let disabled = EmergeRequest::parse(["--usepkgonly=y", "--usepkgonly=n"]).unwrap();
    assert!(!disabled.options.usepkgonly);
    assert!(!disabled.options.usepkg);
}

#[test]
fn numeric_edges_match_python_parsing_and_portage_bounds() {
    let request = EmergeRequest::parse([
        "--backtrack=1_0",
        "--deep=+01",
        "--jobs=-1",
        "--jobs-tmpdir-require-free-gb=-1",
        "--load-average=Infinity",
        "--search-similarity=NaN",
    ])
    .unwrap();
    assert_eq!(request.options.backtrack, Some(10));
    assert_eq!(request.options.deep_depth, Some(1));
    assert_eq!(request.options.jobs, Some(-1));
    assert_eq!(request.options.jobs_tmpdir_require_free_gb, Some(-1));
    assert_eq!(request.options.load_average_limit, Some(f64::INFINITY));
    assert!(request.options.search_similarity.is_some_and(f64::is_nan));

    let empty = EmergeRequest::parse([
        "--jobs-tmpdir-require-free-gb=",
        "--load-average=",
        "--rebuilt-binaries-timestamp=",
        "--search-similarity=",
    ])
    .unwrap();
    assert_eq!(empty.options.jobs_tmpdir_require_free_gb, None);
    assert!(empty.options.load_average_requested);
    assert_eq!(empty.options.load_average_limit, None);
    assert_eq!(empty.options.rebuilt_binaries_timestamp, None);
    assert_eq!(empty.options.search_similarity, None);

    let dash = EmergeRequest::parse(["--root", "-"]).unwrap();
    assert_eq!(dash.options.root.as_deref(), Some("-"));
}

#[test]
fn explicit_default_opts_are_shell_split_prepended_and_overridden() {
    let request = EmergeRequest::parse_with_default_opts(
        [
            "--root=/cli",
            "--jobs=3",
            "--color=n",
            "--exclude=cli/b",
            "--autounmask=n",
            "cat/pkg",
        ],
        r#"--root="/default root" --jobs=2 --color=y --exclude=default/a --verbose --autounmask=y"#,
    )
    .unwrap();

    assert_eq!(request.options.root.as_deref(), Some("/cli"));
    assert_eq!(request.options.jobs, Some(3));
    assert_eq!(request.options.color, YesNo::No);
    assert_eq!(request.options.exclude, ["default/a", "cli/b"]);
    assert!(request.options.verbose);
    assert_eq!(request.options.autounmask, YesNo::No);
    assert_eq!(request.raw_targets, ["cat/pkg"]);

    let positionals = EmergeRequest::parse_with_default_opts(["cli"], "default").unwrap();
    assert_eq!(positionals.raw_args, ["default", "cli"]);

    let shlex = EmergeRequest::parse_with_default_opts(
        std::iter::empty::<&str>(),
        r#"--accept-properties #literal --root="a\$b" --prefix=''"#,
    )
    .unwrap();
    assert_eq!(shlex.options.accept_properties.as_deref(), Some("#literal"));
    assert_eq!(shlex.options.root.as_deref(), Some("a\\$b"));
    assert_eq!(shlex.options.prefix.as_deref(), Some(""));
}

#[test]
fn ignore_default_opts_is_decided_from_the_explicit_command_line() {
    for option in ["--ignore-default-opts", "--ignore-default"] {
        let request =
            EmergeRequest::parse_with_default_opts([option, "cat/pkg"], "'unterminated").unwrap();
        assert!(request.options.ignore_default_opts);
        assert!(!request.options.verbose);
    }

    // A search term, since run_action rejects `--ignore-default-opts` as a
    // package atom once `--` made it a positional argument.
    let after_terminator = EmergeRequest::parse_with_default_opts(
        ["--search", "--", "--ignore-default-opts"],
        "--verbose",
    )
    .unwrap();
    assert!(after_terminator.options.verbose);
    assert!(!after_terminator.options.ignore_default_opts);

    assert_eq!(
        EmergeRequest::parse_with_default_opts(["cat/pkg"], "'unterminated"),
        Err(CliError::InvalidDefaultOptions(
            "No closing quotation".to_string()
        ))
    );
    assert!(matches!(
        EmergeRequest::parse_with_default_opts(["--unmerge", "cat/pkg"], "--depclean"),
        Err(CliError::MultipleActions { .. })
    ));
}
