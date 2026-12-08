//! Options Portage 3.0.83 added to `lib/_emerge/main.py`:
//! `--status`, `--binpkg-respect-user-patches`, `--circular-deps-report` and
//! `--merge-wait-scope` (argparse `choices`, `insert_optional_args`'s
//! `default_arg_opts`, and parse_opts' value normalization).

use diverge::cli::{
    CircularDepsReport,
    CliError,
    EmergeAction,
    EmergeRequest,
    MergeWaitScope,
    YesNo,
};

fn error_text(args: &[&str]) -> String {
    EmergeRequest::parse(args.iter().copied())
        .unwrap_err()
        .to_string()
}

// main.py: "status" is in `actions`; emerge_main answers it before
// run_action, so positional arguments are ignored.
#[test]
fn status_is_an_action_that_ignores_targets() {
    let request = EmergeRequest::parse(["--status", "not-an-atom!"]).unwrap();
    assert_eq!(request.action, EmergeAction::Status);
    assert!(matches!(
        EmergeRequest::parse(["--status", "--sync"]),
        Err(CliError::MultipleActions { .. })
    ));
}

// main.py: "--binpkg-respect-user-patches" has choices true_y_or_n and is in
// default_arg_opts with y_or_n; parse_opts stores "y" for True/y.
#[test]
fn binpkg_respect_user_patches_takes_an_optional_y_or_n() {
    let bare = EmergeRequest::parse(["--binpkg-respect-user-patches", "cat/pkg"]).unwrap();
    assert_eq!(bare.options.binpkg_respect_user_patches, YesNo::Yes);
    assert_eq!(bare.raw_targets, ["cat/pkg"]);
    let no = EmergeRequest::parse(["--binpkg-respect-user-patches", "n"]).unwrap();
    assert_eq!(no.options.binpkg_respect_user_patches, YesNo::No);
    let unset = EmergeRequest::parse(["cat/pkg"]).unwrap();
    assert_eq!(unset.options.binpkg_respect_user_patches, YesNo::Unset);
    assert_eq!(
        error_text(&["--binpkg-respect-user-patches=maybe"]),
        "argument --binpkg-respect-user-patches: invalid choice: 'maybe' (choose from 'True', 'y', 'n')"
    );
}

// main.py: "--circular-deps-report" has choices ("True", "text", "json");
// default_arg_opts takes only "text" or "json" as its separate value and
// inserts "True" otherwise, which means the default (text) format.
#[test]
fn circular_deps_report_takes_an_optional_format() {
    let bare = EmergeRequest::parse(["--circular-deps-report", "cat/pkg"]).unwrap();
    assert_eq!(
        bare.options.circular_deps_report,
        Some(CircularDepsReport::Text)
    );
    assert_eq!(bare.raw_targets, ["cat/pkg"]);
    let json = EmergeRequest::parse(["--circular-deps-report", "json"]).unwrap();
    assert_eq!(
        json.options.circular_deps_report,
        Some(CircularDepsReport::Json)
    );
    let explicit_true = EmergeRequest::parse(["--circular-deps-report=True"]).unwrap();
    assert_eq!(
        explicit_true.options.circular_deps_report,
        Some(CircularDepsReport::Text)
    );
    assert_eq!(
        error_text(&["--circular-deps-report=xml"]),
        "argument --circular-deps-report: invalid choice: 'xml' (choose from 'True', 'text', 'json')"
    );
}

// main.py: "--merge-wait-scope" has choices ("deep", "system", "toolchain",
// "none") and a required value.
#[test]
fn merge_wait_scope_requires_one_of_its_choices() {
    for (value, scope) in [
        ("deep", MergeWaitScope::Deep),
        ("system", MergeWaitScope::System),
        ("toolchain", MergeWaitScope::Toolchain),
        ("none", MergeWaitScope::None),
    ] {
        let request = EmergeRequest::parse(["--merge-wait-scope", value]).unwrap();
        assert_eq!(request.options.merge_wait_scope, Some(scope));
    }
    assert_eq!(
        error_text(&["--merge-wait-scope", "all"]),
        "argument --merge-wait-scope: invalid choice: 'all' (choose from 'deep', 'system', 'toolchain', 'none')"
    );
    assert_eq!(
        error_text(&["--merge-wait-scope", "--pretend"]),
        "argument --merge-wait-scope: expected one argument"
    );
}

// argparse's _check_value runs on an empty value too: `--merge-wait-scope=`
// is an invalid choice '', not a missing argument.
#[test]
fn empty_value_of_a_choices_option_is_an_invalid_choice() {
    assert_eq!(
        error_text(&["--merge-wait-scope="]),
        "argument --merge-wait-scope: invalid choice: '' (choose from 'deep', 'system', 'toolchain', 'none')"
    );
    assert_eq!(
        error_text(&["--color="]),
        "argument --color: invalid choice: '' (choose from 'y', 'n')"
    );
    assert!(EmergeRequest::parse(["--root="]).is_ok());
}
