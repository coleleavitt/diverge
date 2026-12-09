//! Extended integration tests porting observable CLI-parsing and config-protect
//! behavior from Portage upstream test_actions.py and test_config_protect.py.
//!
//! Reference:
//! - research/portage/lib/portage/tests/emerge/test_actions.py
//! - research/portage/lib/portage/tests/emerge/test_config_protect.py

use diverge::cli::{CliError, EmergeAction, EmergeRequest, YesNo};
use diverge::executor::config_protect::ConfigProtect;

// ============================================================================
// CLI Parsing: Extended flag clusters, action selections, and option forms
// ============================================================================

/// Tests more complex bundled short-flag clusters.
/// Derives from test_actions.py patterns for multi-flag emerge invocations.
#[test]
fn complex_bundled_short_flags() {
    // -pvuD1: pretend, verbose, update, deep, oneshot
    let request = EmergeRequest::parse(["-pvuD1", "dev-libs/A"]).unwrap();
    assert!(request.options.pretend);
    assert!(request.options.verbose);
    assert!(request.options.update);
    assert!(request.options.deep);
    assert!(request.options.oneshot);
    assert_eq!(request.action, EmergeAction::Merge);

    // -pq: pretend, quiet
    let request = EmergeRequest::parse(["-pq", "dev-libs/A"]).unwrap();
    assert!(request.options.pretend);
    assert_eq!(request.options.quiet, YesNo::Yes);
}

/// Tests that multiple boolean flags compose correctly.
#[test]
fn multiple_boolean_flags() {
    // --pretend --verbose --update --nodeps --usepkg --noreplace
    let request = EmergeRequest::parse([
        "--pretend",
        "--verbose",
        "--update",
        "--nodeps",
        "--usepkg",
        "--noreplace",
        "dev-libs/A",
    ])
    .unwrap();
    assert!(request.options.pretend);
    assert!(request.options.verbose);
    assert!(request.options.update);
    assert!(request.options.nodeps);
    assert!(request.options.usepkg);
    assert!(request.options.noreplace);
}

/// Tests action selection via short flags (e.g. -c, -C, -s, -P).
#[test]
fn short_action_flags_prune_clean_info() {
    // -P is --prune (action)
    let request = EmergeRequest::parse(["-P", "dev-libs/A"]).unwrap();
    assert_eq!(request.action, EmergeAction::Prune);

    // Info is --info (no targets unless sets provided)
    let request = EmergeRequest::parse(["--info"]).unwrap();
    assert_eq!(request.action, EmergeAction::Info);

    // Multiple package targets for unmerge
    let request = EmergeRequest::parse(["-C", "dev-libs/A", "dev-libs/B"]).unwrap();
    assert_eq!(request.action, EmergeAction::Unmerge);
    assert_eq!(request.targets.len(), 2);
}

/// Tests --opt=value forms for yes/no and integer options.
/// Ported from test_actions.py option parsing patterns.
#[test]
fn equals_form_yes_no_options() {
    // Portage's optional choice family accepts exactly True/y/n.
    let request =
        EmergeRequest::parse(["--ask=y", "--quiet=n", "--autounmask=True", "dev-libs/A"]).unwrap();
    assert_eq!(request.options.ask, YesNo::Yes);
    assert_eq!(request.options.quiet, YesNo::No);
    assert_eq!(request.options.autounmask, YesNo::Yes);

    let request = EmergeRequest::parse(["--getbinpkg=n", "dev-libs/A"]).unwrap();
    assert_eq!(request.options.getbinpkg, YesNo::No);
}

/// Tests --opt=value forms for integer options.
#[test]
fn equals_form_integer_options() {
    // --jobs=4
    let request = EmergeRequest::parse(["--jobs=4", "dev-libs/A"]).unwrap();
    assert_eq!(request.options.jobs, Some(4));

    // --load-average=8
    let request = EmergeRequest::parse(["--load-average=8", "dev-libs/A"]).unwrap();
    assert_eq!(request.options.load_average, Some(8));

    // Both together
    let request = EmergeRequest::parse(["--jobs=16", "--load-average=12", "dev-libs/A"]).unwrap();
    assert_eq!(request.options.jobs, Some(16));
    assert_eq!(request.options.load_average, Some(12));
}

/// Tests that invalid integer values are properly rejected.
#[test]
fn invalid_integer_option_values() {
    assert!(matches!(
        EmergeRequest::parse(["--jobs=abc", "dev-libs/A"]),
        Err(CliError::InvalidOptionValue {
            option: ref o,
            value: ref v
        }) if o == "--jobs" && v == "abc"
    ));

    let empty = EmergeRequest::parse(["--load-average=", "dev-libs/A"]).unwrap();
    assert!(empty.options.load_average_requested);
    assert_eq!(empty.options.load_average_limit, None);

    assert!(matches!(
        EmergeRequest::parse(["--load-average=0", "dev-libs/A"]),
        Err(CliError::InvalidOptionValue {
            option: ref o,
            value: ref v
        }) if o == "--load-average" && v == "0"
    ));
}

#[test]
fn invalid_reinstall_option_value_is_rejected() {
    assert!(matches!(
        EmergeRequest::parse(["--reinstall=always", "dev-libs/A"]),
        Err(CliError::InvalidOptionValue {
            option: ref o,
            value: ref v
        }) if o == "--reinstall" && v == "always"
    ));
}

/// Tests --columns (and --cols alias) flag.
#[test]
fn columns_flag_variants() {
    let request = EmergeRequest::parse(["--columns", "dev-libs/A"]).unwrap();
    assert!(request.options.columns);

    let request = EmergeRequest::parse(["--cols", "dev-libs/A"]).unwrap();
    assert!(request.options.columns);

    // Upstream reserves -w for --select; --columns has no short form.
    let request = EmergeRequest::parse(["-w", "dev-libs/A"]).unwrap();
    assert_eq!(request.options.select, YesNo::Yes);
    assert!(!request.options.columns);
}

/// Tests --skipfirst flag (including --skip-first variant).
#[test]
fn skipfirst_flag_variants() {
    let request = EmergeRequest::parse(["--skipfirst", "dev-libs/A"]).unwrap();
    assert!(request.options.skipfirst);

    let request = EmergeRequest::parse(["--skip-first", "dev-libs/A"]).unwrap();
    assert!(request.options.skipfirst);
}

/// Tests all short action flags map to their correct actions.
#[test]
fn all_short_action_mappings() {
    // -c => --depclean
    assert_eq!(
        EmergeRequest::parse(["-c"]).unwrap().action,
        EmergeAction::Depclean
    );
    // -C => --unmerge
    assert_eq!(
        EmergeRequest::parse(["-C", "dev-libs/A"]).unwrap().action,
        EmergeAction::Unmerge
    );
    // -s => --search
    assert_eq!(
        EmergeRequest::parse(["-s", "term"]).unwrap().action,
        EmergeAction::Search
    );
    // -P => --prune
    assert_eq!(
        EmergeRequest::parse(["-P", "dev-libs/A"]).unwrap().action,
        EmergeAction::Prune
    );
    // -h => --help
    assert_eq!(
        EmergeRequest::parse(["-h"]).unwrap().action,
        EmergeAction::Help
    );
    // -V => --version
    assert_eq!(
        EmergeRequest::parse(["-V"]).unwrap().action,
        EmergeAction::Version
    );
}

/// Tests buildpkg / buildpkgonly flags.
#[test]
fn buildpkg_variants() {
    // -b => --buildpkg
    let request = EmergeRequest::parse(["-b", "dev-libs/A"]).unwrap();
    assert!(request.options.buildpkg);

    // -B => --buildpkgonly
    let request = EmergeRequest::parse(["-B", "dev-libs/A"]).unwrap();
    assert!(request.options.buildpkgonly);

    // --buildpkg vs --buildpkgonly are distinct
    let request = EmergeRequest::parse(["--buildpkg", "dev-libs/A"]).unwrap();
    assert!(request.options.buildpkg);
    assert!(!request.options.buildpkgonly);

    let request = EmergeRequest::parse(["--buildpkgonly", "dev-libs/A"]).unwrap();
    assert!(request.options.buildpkgonly);
}

/// Tests fetch/use binary package short flags (-g, -G, -k, -K).
#[test]
fn usepkg_short_flags() {
    // -g/-G control remote binary fetching; run_action makes --getbinpkg
    // imply --usepkg and --getbinpkgonly imply --getbinpkg and --usepkgonly
    // (actions.py:3985-3996).
    let request = EmergeRequest::parse(["-g", "dev-libs/A"]).unwrap();
    assert_eq!(request.options.getbinpkg, YesNo::Yes);
    assert!(request.options.usepkg);
    assert!(!request.options.usepkgonly);

    let request = EmergeRequest::parse(["-G", "dev-libs/A"]).unwrap();
    assert_eq!(request.options.getbinpkgonly, YesNo::Yes);
    assert_eq!(request.options.getbinpkg, YesNo::Yes);
    assert!(request.options.usepkgonly);
    assert!(request.options.usepkg);

    // -k/-K control local binary package selection.
    let request = EmergeRequest::parse(["-k", "dev-libs/A"]).unwrap();
    assert!(request.options.usepkg);

    let request = EmergeRequest::parse(["-K", "dev-libs/A"]).unwrap();
    assert!(request.options.usepkgonly);
    assert!(request.options.usepkg);
}

/// Tests remaining boolean flags: emptytree, fetchonly, debug, tree, resume.
#[test]
fn additional_boolean_flags() {
    let request = EmergeRequest::parse([
        "--emptytree",
        "--fetchonly",
        "--debug",
        "--tree",
        "--resume",
        "dev-libs/A",
    ])
    .unwrap();
    assert!(request.options.emptytree);
    assert!(request.options.fetchonly);
    assert!(request.options.debug);
    assert!(request.options.tree);
    assert!(request.options.resume);
}

/// Tests newuse / changed-use flags.
#[test]
fn use_tracking_flags() {
    // -N => --newuse
    let request = EmergeRequest::parse(["-N", "dev-libs/A"]).unwrap();
    assert!(request.options.newuse);

    // -U => --changed-use
    let request = EmergeRequest::parse(["-U", "dev-libs/A"]).unwrap();
    assert!(request.options.changed_use);

    // --newuse and --changed-use are distinct
    let request = EmergeRequest::parse(["--newuse", "dev-libs/A"]).unwrap();
    assert!(request.options.newuse);
    assert!(!request.options.changed_use);

    let request = EmergeRequest::parse(["--changed-use", "dev-libs/A"]).unwrap();
    assert!(request.options.changed_use);
    assert!(!request.options.newuse);
}

/// Tests onlydeps (single package dependency mode).
#[test]
fn onlydeps_option() {
    let request = EmergeRequest::parse(["--onlydeps", "dev-libs/A"]).unwrap();
    assert!(request.options.onlydeps);

    // -o => --onlydeps
    let request = EmergeRequest::parse(["-o", "dev-libs/A"]).unwrap();
    assert!(request.options.onlydeps);
}

/// Tests --nodeps (skip dependencies).
#[test]
fn nodeps_option() {
    let request = EmergeRequest::parse(["--nodeps", "dev-libs/A"]).unwrap();
    assert!(request.options.nodeps);

    // -O => --nodeps
    let request = EmergeRequest::parse(["-O", "dev-libs/A"]).unwrap();
    assert!(request.options.nodeps);
}

/// Tests multiple packages with mixed short and long options.
#[test]
fn mixed_flags_with_multiple_packages() {
    let request = EmergeRequest::parse([
        "-pv",
        "--update",
        "--jobs=2",
        "dev-libs/A",
        "=dev-libs/B-1.5",
        "sys-apps/C",
    ])
    .unwrap();
    assert!(request.options.pretend);
    assert!(request.options.verbose);
    assert!(request.options.update);
    assert_eq!(request.options.jobs, Some(2));
    assert_eq!(request.targets.len(), 3);
    assert_eq!(request.targets[0].cp(), "dev-libs/A");
    assert_eq!(request.targets[1].cpv(), "dev-libs/B-1.5");
    assert_eq!(request.targets[2].cp(), "sys-apps/C");
}

/// Tests package set targets with various actions.
#[test]
fn package_sets_with_actions() {
    // Merge with @world
    let request = EmergeRequest::parse(["-uD", "@world"]).unwrap();
    assert_eq!(request.action, EmergeAction::Merge);
    assert_eq!(request.sets, vec!["world"]);
    assert!(request.targets.is_empty());

    // Unmerge with @system
    let request = EmergeRequest::parse(["--unmerge", "@system"]).unwrap();
    assert_eq!(request.action, EmergeAction::Unmerge);
    assert_eq!(request.sets, vec!["system"]);

    // Config with @preserved-rebuild
    let request = EmergeRequest::parse(["--config", "@preserved-rebuild"]).unwrap();
    assert_eq!(request.action, EmergeAction::Config);
    assert_eq!(request.sets, vec!["preserved-rebuild"]);
}

/// Tests multiple package sets in one invocation.
#[test]
fn multiple_package_sets() {
    let request = EmergeRequest::parse(["@world", "@system"]).unwrap();
    assert_eq!(request.sets.len(), 2);
    assert_eq!(request.sets[0], "world");
    assert_eq!(request.sets[1], "system");
    assert!(request.targets.is_empty());
}

/// Tests mixed atoms and sets.
#[test]
fn mixed_atoms_and_sets() {
    let request = EmergeRequest::parse(["dev-libs/A", "@world", "sys-apps/B"]).unwrap();
    assert_eq!(request.targets.len(), 2);
    assert_eq!(request.sets.len(), 1);
    assert_eq!(request.sets[0], "world");
}

// ============================================================================
// CONFIG_PROTECT: Extended isprotected and protect_filename scenarios
// ============================================================================

/// Tests CONFIG_PROTECT with deeply nested directories.
/// Relates to test_config_protect.py path handling.
#[test]
fn config_protect_nested_paths() {
    let cp = ConfigProtect::new(&["/etc/app/config"], &[]);
    assert!(cp.is_protected("/etc/app/config/main.conf"));
    assert!(cp.is_protected("/etc/app/config/subdir/settings.conf"));
    assert!(!cp.is_protected("/etc/app/other.conf"));
    assert!(!cp.is_protected("/etc/other/file.conf"));
}

/// Tests CONFIG_PROTECT with multiple protect entries.
#[test]
fn config_protect_multiple_entries() {
    let cp = ConfigProtect::new(&["/etc", "/opt/app/conf"], &[]);
    assert!(cp.is_protected("/etc/app.conf"));
    assert!(cp.is_protected("/opt/app/conf/settings.conf"));
    assert!(!cp.is_protected("/usr/local/config"));
}

/// Tests CONFIG_PROTECT_MASK precedence: longer mask wins.
#[test]
fn config_protect_mask_longer_wins() {
    let cp = ConfigProtect::new(&["/etc"], &["/etc/app", "/etc/app/cache"]);
    // /etc/app is masked.
    assert!(!cp.is_protected("/etc/app/config.conf"));
    // But /etc/app/cache is even more specifically masked.
    assert!(!cp.is_protected("/etc/app/cache/data.db"));
    // Anything else under /etc is still protected.
    assert!(cp.is_protected("/etc/other.conf"));
}

/// Tests CONFIG_PROTECT with path normalization (leading slashes).
#[test]
fn config_protect_path_normalization() {
    // Entries provided without leading slashes should be normalized.
    let cp = ConfigProtect::new(&["etc", "/opt/app"], &[]);
    assert!(cp.is_protected("/etc/passwd.conf"));
    assert!(cp.is_protected("/opt/app/settings"));
}

/// Tests boundary checking: /etc/foobaz is under /etc but not under /etc/foo.
/// Reference: test_config_protect.py ConfigProtect path boundary checks.
#[test]
fn config_protect_path_boundary() {
    let cp = ConfigProtect::new(&["/etc"], &["/etc/foo"]);
    // /etc/bar is protected
    assert!(cp.is_protected("/etc/bar.conf"));
    // /etc/foo is masked (not protected)
    assert!(!cp.is_protected("/etc/foo/bar.conf"));
    // /etc/foobaz is protected by /etc (not masked by /etc/foo, boundary check).
    assert!(cp.is_protected("/etc/foobaz"));
}

/// Tests protect_filename with no existing destination.
#[test]
fn protect_filename_no_existing_dest() {
    // When dest does not exist, return the plain basename.
    let result = ConfigProtect::protect_filename("app.conf", &[], false);
    assert_eq!(result, "app.conf");
}

/// Tests protect_filename with existing dest, building a sequence.
#[test]
fn protect_filename_sequence_building() {
    // First protected version.
    let result = ConfigProtect::protect_filename("app.conf", &["app.conf".to_string()], true);
    assert_eq!(result, "._cfg0000_app.conf");

    // Existing ._cfg0000_; next should be 0001.
    let siblings = vec!["app.conf".to_string(), "._cfg0000_app.conf".to_string()];
    let result = ConfigProtect::protect_filename("app.conf", &siblings, true);
    assert_eq!(result, "._cfg0001_app.conf");

    // Sequence continues: 0000, 0001, 0002.
    let siblings = vec![
        "app.conf".to_string(),
        "._cfg0000_app.conf".to_string(),
        "._cfg0001_app.conf".to_string(),
    ];
    let result = ConfigProtect::protect_filename("app.conf", &siblings, true);
    assert_eq!(result, "._cfg0002_app.conf");
}

/// Tests protect_filename skips unrelated ._cfg files.
#[test]
fn protect_filename_skips_unrelated_cfg() {
    // ._cfg0000_other.conf is not related to app.conf
    let siblings = vec!["app.conf".to_string(), "._cfg0000_other.conf".to_string()];
    let result = ConfigProtect::protect_filename("app.conf", &siblings, true);
    // Should still be 0000 because the other file is for a different basename.
    assert_eq!(result, "._cfg0000_app.conf");
}

/// Tests protect_filename with gaps in the sequence.
#[test]
fn protect_filename_with_gaps() {
    // If 0001 exists but 0000 doesn't (unusual but possible), next is 0002.
    let siblings = vec![
        "app.conf".to_string(),
        "._cfg0001_app.conf".to_string(),
        "._cfg0003_app.conf".to_string(),
    ];
    let result = ConfigProtect::protect_filename("app.conf", &siblings, true);
    // Counter should increment from the highest found.
    assert_eq!(result, "._cfg0004_app.conf");
}

/// Tests protect_filename with malformed ._cfg entries.
#[test]
fn protect_filename_ignores_malformed_cfg() {
    let siblings = vec![
        "app.conf".to_string(),
        "._cfgABCD_app.conf".to_string(),   // Non-numeric
        "._cfg00_app.conf".to_string(),     // Too short (< 4 digits)
        "._cfg0000".to_string(),            // Missing underscore and basename
        "._cfg0000_other.conf".to_string(), // Wrong basename
    ];
    let result = ConfigProtect::protect_filename("app.conf", &siblings, true);
    // Should be 0000 since no valid ._cfgNNNN_app.conf was found.
    assert_eq!(result, "._cfg0000_app.conf");
}

/// Tests protect_filename with large counter numbers.
#[test]
fn protect_filename_large_counter() {
    let siblings = vec![
        "app.conf".to_string(),
        "._cfg9998_app.conf".to_string(),
        "._cfg9999_app.conf".to_string(),
    ];
    let result = ConfigProtect::protect_filename("app.conf", &siblings, true);
    // Counter increments: 9999 + 1 = 10000, formatted as 5 digits.
    assert_eq!(result, "._cfg10000_app.conf");
}

/// Tests protect_filename with dots in the basename.
#[test]
fn protect_filename_basename_with_dots() {
    let siblings = vec![
        "app.conf.local".to_string(),
        "._cfg0000_app.conf.local".to_string(),
    ];
    let result = ConfigProtect::protect_filename("app.conf.local", &siblings, true);
    assert_eq!(result, "._cfg0001_app.conf.local");
}

/// Tests protect_filename with underscores in the basename.
#[test]
fn protect_filename_basename_with_underscores() {
    let siblings = vec![
        "my_app_config.conf".to_string(),
        "._cfg0000_my_app_config.conf".to_string(),
    ];
    let result = ConfigProtect::protect_filename("my_app_config.conf", &siblings, true);
    assert_eq!(result, "._cfg0001_my_app_config.conf");
}

/// Tests protect_filename when dest_exists=false always returns plain name.
#[test]
fn protect_filename_dest_not_exists_always_plain() {
    // Even with many siblings, if dest_exists=false, return plain name.
    let siblings = vec![
        "._cfg0000_app.conf".to_string(),
        "._cfg0001_app.conf".to_string(),
    ];
    let result = ConfigProtect::protect_filename("app.conf", &siblings, false);
    assert_eq!(result, "app.conf");
}

/// Tests CONFIG_PROTECT with empty entries.
#[test]
fn config_protect_empty_entries() {
    // Empty entries should be filtered out.
    let cp = ConfigProtect::new(&["", "/etc", ""], &[]);
    assert!(cp.is_protected("/etc/app.conf"));
}

/// Tests CONFIG_PROTECT_MASK with empty entries.
#[test]
fn config_protect_mask_empty_entries() {
    let cp = ConfigProtect::new(&["/etc"], &["", "/etc/app", ""]);
    assert!(!cp.is_protected("/etc/app/config.conf"));
    assert!(cp.is_protected("/etc/other.conf"));
}

/// Tests complex scenario: multiple protect and mask entries.
#[test]
fn config_protect_complex_scenario() {
    let cp = ConfigProtect::new(
        &["/etc", "/opt/app/etc"],
        &["/etc/app/cache", "/opt/app/etc/temp"],
    );
    // /etc/passwd is protected
    assert!(cp.is_protected("/etc/passwd"));
    // /etc/app/real.conf is protected
    assert!(cp.is_protected("/etc/app/real.conf"));
    // /etc/app/cache/db is masked (not protected)
    assert!(!cp.is_protected("/etc/app/cache/db"));
    // /opt/app/etc/config is protected
    assert!(cp.is_protected("/opt/app/etc/config"));
    // /opt/app/etc/temp/data is masked (not protected)
    assert!(!cp.is_protected("/opt/app/etc/temp/data"));
    // /usr/local/config is not under any protect entry
    assert!(!cp.is_protected("/usr/local/config"));
}

/// argparse's `ArgumentParser.error` exits 2 (upstream `_emerge/main.py`
/// `parse_opts` builds an `argparse.ArgumentParser`); errors Portage raises
/// itself after parsing, like multiple actions, still exit 1.
#[test]
fn argparse_errors_exit_two() {
    for args in [
        &["-pZ", "dev-libs/foo"][..],
        &["-p", "--bogus", "dev-libs/foo"],
        &["-p", "--usepkg-ex=x", "dev-libs/foo"],
        &["-p", "dev-libs/foo", "--exclude"],
        &["-p", "--color=maybe", "dev-libs/foo"],
        &["-p", "--jobs=abc", "dev-libs/foo"],
    ] {
        let error = diverge::run(args.iter().copied()).expect_err("argparse error");
        assert_eq!(error.exit_code(), 2, "{args:?}");
        assert!(error.stderr_text().starts_with("usage: "), "{args:?}");
        assert!(error.stderr_text().contains(": error: "), "{args:?}");
    }
    let error = diverge::run(["-p", "--info", "--version"]).expect_err("multiple actions");
    assert_eq!(error.exit_code(), 1);
}

/// argparse prints the full usage of the parser `_emerge/main.py`
/// `parse_opts` builds (every option in registration order, wrapped at 78
/// columns, positionals on their own line), then `emerge: error: ...`; a
/// rejected choice is reported by argparse's `_check_value`.
#[test]
fn argparse_usage_lists_every_option() {
    let text = diverge::run(["-pZ", "dev-libs/foo"])
        .expect_err("argparse error")
        .stderr_text();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("usage: "), "{text}");
    assert!(
        lines[0].ends_with(" [--config] [--status] [--list-sets] [--regen] [--moo]"),
        "{text}"
    );
    assert_eq!(lines[0].len(), 67);
    assert_eq!(
        lines[lines.len() - 2],
        "              [positional_args ...]"
    );
    assert!(
        lines[lines.len() - 1].ends_with(": error: unrecognized arguments: -Z"),
        "{text}"
    );
    assert!(lines.iter().all(|line| line.len() <= 78), "{text}");
    assert!(text.contains(" [--deep DEEP]\n"), "{text}");
    assert_eq!(text.len(), 4840);

    let text = diverge::run(["-p", "--color=x", "dev-libs/foo"])
        .expect_err("invalid choice")
        .stderr_text();
    assert!(
        text.ends_with(": error: argument --color: invalid choice: 'x' (choose from 'y', 'n')\n"),
        "{text}"
    );
}

/// Option values `_emerge/main.py` `parse_opts` rejects after argparse go
/// through `parser.error` with Portage's own messages (each ending in a
/// newline of its own); store_true flags reject `--flag=value` in argparse.
#[test]
fn parse_opts_value_errors_use_portage_messages() {
    for (args, message) in [
        (
            &["-p", "--jobs=abc", "x/y"][..],
            "Invalid --jobs parameter: 'abc'\n",
        ),
        (
            &["-p", "--load-average=-1", "x/y"],
            "Invalid --load-average parameter: '-1'\n",
        ),
        (
            &["-p", "--search-similarity=200", "x/y"],
            "Invalid --search-similarity parameter (not between 0 and 100): '200'\n",
        ),
        (
            &["-p", "--search-similarity=x", "x/y"],
            "Invalid --search-similarity parameter (not a number): 'x'\n",
        ),
        (
            &["-p", "--exclude=>=a/b-1 =c/d-1 e/f", "x/y"],
            "Invalid Atom(s) in --exclude parameter: '>=a/b-1,=c/d-1' (only package names and slot atoms (with wildcards) allowed)\n",
        ),
        (
            &["-p", "--buildpkg-exclude=!a/b", "x/y"],
            "Invalid Atom(s) in --buildpkg-exclude parameter: '!a/b'\n",
        ),
        (
            &["-p", "--update=x", "x/y"],
            "argument --update: ignored explicit argument 'x'",
        ),
    ] {
        let error = diverge::run(args.iter().copied()).expect_err("usage error");
        assert_eq!(error.exit_code(), 2, "{args:?}");
        let text = error.stderr_text();
        assert!(
            text.ends_with(&format!(": error: {message}\n")),
            "{args:?}: {text}"
        );
    }
}

/// `_emerge/main.py` `parse_opts` walks the `actions` frozenset (iteration
/// order fixed by PYTHONHASHSEED=0, the order argparse lists the action
/// options in its usage) and aborts on the second action set with
/// `multiple_actions(myaction, action_opt)`, exit status 1, whatever order the
/// command line gave them in.
#[test]
fn multiple_actions_use_portage_text_and_frozenset_order() {
    for (args, first, second) in [
        (&["--check-news", "--regen"][..], "regen", "check-news"),
        (&["-pcs", "foo"], "depclean", "search"),
        (&["-pP", "--unmerge", "x/y"], "unmerge", "prune"),
        (&["--version", "--depclean"], "depclean", "version"),
        (&["--rage-clean", "--list-sets"], "list-sets", "rage-clean"),
    ] {
        let error = diverge::run(args.iter().copied()).expect_err("multiple actions");
        assert_eq!(error.exit_code(), 1, "{args:?}");
        assert_eq!(
            error.stderr_text(),
            format!(
                "\n!!! Multiple actions requested... Please choose one only.\n!!! '{first}' or '{second}'\n\n"
            ),
            "{args:?}"
        );
    }
}

/// emerge_main's first parse_opts pass is `silent` (main.py:1267), which skips
/// the integer and atom-list value checks (`if ... not silent`) but still
/// reaches the actions loop (:1184-1190), so `multiple_actions` wins over
/// them; argparse's own errors (wherever they sit on the command line) and
/// the unguarded --search-similarity check (:1121-1134) come before it.
#[test]
fn multiple_actions_wins_over_the_silenced_value_checks() {
    for args in [
        &["--jobs=x", "--depclean", "--search", "y"][..],
        &["--exclude=>=a/b-1", "--depclean", "-s", "y"],
        &["--backtrack=x", "--depclean", "-s", "y"],
    ] {
        let error = diverge::run(args.iter().copied()).expect_err("multiple actions");
        assert_eq!(error.exit_code(), 1, "{args:?}");
        assert!(
            error.stderr_text().contains("!!! 'depclean' or 'search'"),
            "{args:?}"
        );
    }
    for args in [
        &["--color=maybe", "--depclean", "--search", "y"][..],
        &["--search-similarity=x", "--depclean", "-s", "y"],
    ] {
        let error = diverge::run(args.iter().copied()).expect_err("argparse error");
        assert_eq!(error.exit_code(), 2, "{args:?}");
    }
    let text = diverge::run(["--jobs=x", "--color=maybe", "-p", "x/y"])
        .expect_err("argparse error")
        .stderr_text();
    assert!(
        text.ends_with(
            ": error: argument --color: invalid choice: 'maybe' (choose from 'y', 'n')\n"
        ),
        "{text}"
    );
}

/// `_emerge/actions.py` `run_action` rejects a --pkg-format outside
/// `portage.const.SUPPORTED_BINPKG_FORMATS` ("tar", "rpm") for every action
/// but --help and --moo (answered earlier in emerge_main), before it looks at
/// the search terms or the atoms; `parse_opts` leaves an empty value unset.
#[test]
fn unsupported_pkg_format_aborts_the_emerge_command() {
    for (args, format) in [
        (&["--pkg-format=gpkg", "--version"][..], "gpkg"),
        (&["--pkg-format=xpak", "-p", "dev-libs/A"], "xpak"),
        (&["--pkg-format=foo", "-p", "=dev-libs/A"], "foo"),
        (&["--pkg-format=foo", "--search"], "foo"),
        (&["--pkg-format=tar,rpm"], "tar,rpm"),
    ] {
        let error = diverge::run(args.iter().copied()).expect_err("pkg-format");
        assert_eq!(error.exit_code(), 1, "{args:?}");
        let text = error.stderr_text();
        assert!(
            text.ends_with(&format!(
                ": --pkg-format is not set correctly. Format '{format}' is not supported.\n"
            )),
            "{args:?}: {text}"
        );
        assert_eq!(text.lines().count(), 1, "{args:?}: {text}");
    }
    for args in [
        &["--pkg-format=tar", "--version"][..],
        &["--pkg-format=rpm", "--version"],
        &["--pkg-format=", "--version"],
        &["--pkg-format=foo", "--help"],
        &["--pkg-format=foo", "--moo"],
    ] {
        assert!(
            EmergeRequest::parse(args.iter().copied()).is_ok(),
            "{args:?}"
        );
    }
    // The request API itself keeps the value for the binary-package writer.
    assert!(EmergeRequest::parse(["--pkg-format=gpkg", "--version"]).is_ok());
}

/// `run_action` checks every argument with `is_valid_package_atom` (a name
/// without a category is checked as insert_category_into_atom(x, "cat")) and
/// prints "!!! '<arg>' is not a valid package atom." plus the ebuild(5) hint,
/// exit status 1; --info arguments are checked too.
#[test]
fn invalid_atom_arguments_use_portage_text() {
    for args in [
        &["-p", "=dev-libs/A"][..],
        &["-p", "dev-libs/A-1"],
        &["-pv", "foo bar"],
        &["-pv", "cat/"],
        &["--info", "=x/y"],
        &["-p", "dev-libs/A", "=x/y", "z/w-1"],
    ] {
        // diverge::run writes this text and returns 1 (cli_failure).
        let error = EmergeRequest::parse(args.iter().copied())
            .and_then(|request| request.validate_targets())
            .expect_err("invalid atom");
        let target = args
            .iter()
            .find(|arg| !arg.starts_with('-') && **arg != "dev-libs/A")
            .unwrap();
        assert_eq!(
            diverge::RunError::Cli(error.clone()).exit_code(),
            1,
            "{args:?}"
        );
        assert_eq!(
            error.portage_stderr().unwrap_or_default(),
            format!(
                "!!! '{target}' is not a valid package atom.\n!!! Please check ebuild(5) for full details.\n"
            ),
            "{args:?}"
        );
    }
}

/// `is_valid_package_atom` (portage/dep/__init__.py) inserts the dummy
/// `cat/` category into any target whose part before a `:` has no `/`
/// (`insert_category_into_atom(x, "cat")`, before the first `[*\w]`), so a
/// category-less atom with an operator, slot, USE or repo dep is valid,
/// while a version without an operator, a blocker or an empty USE dep is
/// not.
#[test]
fn category_less_atom_arguments_follow_is_valid_package_atom() {
    for target in [
        ">=foo-1",
        "<foo-2:0",
        "~foo-1",
        "=foo-1*",
        "foo:0",
        "foo[ssl]",
        "foo::gentoo",
    ] {
        EmergeRequest::parse(["-p", target])
            .and_then(|request| request.validate_targets())
            .unwrap_or_else(|error| panic!("{target}: {error}"));
    }
    for target in ["foo-1", "!foo", "foo[]", ">=foo"] {
        let error = EmergeRequest::parse(["-p", target])
            .and_then(|request| request.validate_targets())
            .expect_err(target);
        assert!(
            matches!(&error, diverge::cli::CliError::InvalidTarget { target: t, .. } if t == target),
            "{target}: {error:?}"
        );
    }
}

/// emerge never reads the arguments of --version, --list-sets, --help, --moo or
/// --check-news, so it neither validates nor rejects them; and --search with no
/// term prints action_search's no-search-terms message to stdout
/// and exits 0.
#[test]
fn ignored_arguments_and_missing_search_terms_are_not_errors() {
    for (args, action) in [
        (&["--version", "foo"][..], EmergeAction::Version),
        (&["--list-sets", "=x/y"], EmergeAction::ListSets),
        (&["--help", "foo"], EmergeAction::Help),
        (&["--moo", "=x/y"], EmergeAction::Moo),
        (&["--check-news", "foo"], EmergeAction::CheckNews),
    ] {
        assert_eq!(
            EmergeRequest::parse(args.iter().copied()).unwrap().action,
            action
        );
    }
    assert_eq!(diverge::run(["--search"]).unwrap(), 0);
    assert_eq!(diverge::run(["-p", "--search"]).unwrap(), 0);
}

/// `_emerge/main.py` parse_opts: argparse keeps the last value given for an
/// option, and parse_opts checks the stored values in its source order
/// (main.py:878-1119), so an earlier bad value is overridden and the
/// command-line order of two bad options does not matter.
#[test]
fn parse_opts_checks_the_last_stored_value_in_its_own_order() {
    let request = EmergeRequest::parse(["--jobs=abc", "--jobs=3", "-p", "x/y"]).unwrap();
    assert_eq!(request.options.jobs, Some(3));
    assert_eq!(
        EmergeRequest::parse(["--jobs=abc", "--jobs=def", "-p", "x/y"]),
        Err(CliError::InvalidOptionValue {
            option: "--jobs".to_string(),
            value: "def".to_string(),
        })
    );
    // --jobs is checked before --load-average, whatever order they come in.
    for args in [
        ["--load-average=abc", "--jobs=def", "-p", "x/y"],
        ["--jobs=def", "--load-average=abc", "-p", "x/y"],
    ] {
        assert_eq!(
            EmergeRequest::parse(args),
            Err(CliError::InvalidOptionValue {
                option: "--jobs".to_string(),
                value: "def".to_string(),
            }),
            "{args:?}"
        );
    }
    // --getbinpkg-include before --rebuild-exclude; atom-list options are
    // append actions, so every value's bad atoms are reported together.
    for args in [
        [
            "--rebuild-exclude=%a",
            "--getbinpkg-include=%b",
            "--getbinpkg-include=%c x/y",
        ],
        [
            "--getbinpkg-include=%b",
            "--rebuild-exclude=%a",
            "--getbinpkg-include=%c x/y",
        ],
    ] {
        assert_eq!(
            EmergeRequest::parse(args),
            Err(CliError::InvalidOptionValue {
                option: "--getbinpkg-include".to_string(),
                value: "%b,%c".to_string(),
            }),
            "{args:?}"
        );
    }
    // A later valid --search-similarity overrides an invalid one.
    assert!(
        EmergeRequest::parse([
            "--search-similarity=abc",
            "--search-similarity=50",
            "-s",
            "q"
        ])
        .is_ok()
    );
    // argparse stores `--jobs=` as '', which the --jobs check rejects.
    let empty = EmergeRequest::parse(["--jobs=", "-p", "x/y"]).unwrap_err();
    assert_eq!(empty, CliError::EmptyParameter("--jobs".to_string()));
    assert_eq!(empty.to_string(), "Invalid --jobs parameter: ''\n");
    assert!(empty.is_usage_error());
}

/// argparse's parse_args collects every argument it cannot match and reports
/// them together once parsing ends ("unrecognized arguments: A B"), so an
/// error it raises while parsing a later argument wins; parse_opts' own
/// checks (here multiple_actions and --search-similarity) come after it.
#[test]
fn argparse_reports_all_unrecognized_arguments_after_parsing() {
    assert_eq!(
        EmergeRequest::parse(["--frob-one", "-p", "--frob-two", "x/y"]),
        Err(CliError::UnknownOption("--frob-one --frob-two".to_string()))
    );
    assert!(matches!(
        EmergeRequest::parse(["--frob-one", "--color=maybe", "x/y"]),
        Err(CliError::InvalidOptionValue { option, .. }) if option == "--color"
    ));
    assert_eq!(
        EmergeRequest::parse(["--depclean", "--frob-one", "--unmerge"]),
        Err(CliError::UnknownOption("--frob-one".to_string()))
    );
    assert_eq!(
        EmergeRequest::parse(["--search-similarity=abc", "--frob-one", "-s", "q"]),
        Err(CliError::UnknownOption("--frob-one".to_string()))
    );
}

/// emerge_main's first `parse_opts(args, silent=True)` reports argparse's
/// errors, the --search-similarity check and multiple_actions, but none of the
/// value checks or run_action's checks.
#[test]
fn preliminary_parse_is_silent_about_value_and_run_action_checks() {
    for args in [
        &["--jobs=abc", "-p", "x/y"][..],
        &["--pkg-format=zip", "-p", "x/y"],
        &["-p", "foo bar"],
        &["--search"],
    ] {
        assert!(
            EmergeRequest::parse_emerge_preliminary(args.iter().copied()).is_ok(),
            "{args:?}"
        );
    }
    assert!(matches!(
        EmergeRequest::parse_emerge_preliminary(["--depclean", "--unmerge"]),
        Err(CliError::MultipleActions { .. })
    ));
    assert!(matches!(
        EmergeRequest::parse_emerge_preliminary(["--search-similarity=abc", "-s", "q"]),
        Err(CliError::InvalidOptionValue { .. })
    ));
    assert!(matches!(
        EmergeRequest::parse_emerge_preliminary(["--frob-one"]),
        Err(CliError::UnknownOption(_))
    ));
}
