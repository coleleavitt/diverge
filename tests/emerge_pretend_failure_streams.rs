//! The stdout/stderr split of a failed `emerge --pretend` resolution.
//!
//! Portage (`_emerge/actions.py` `action_build`, `_emerge/depgraph.py`
//! `_spinner_start`/`_spinner_stop`/`_backtrack_depgraph`) prints the
//! "These are the packages that would be merged" header, the spinner's
//! "... done!" and the resolution timing with its backtrack count on stdout
//! before `display_problems` reports the failure on stderr. Each unsatisfied
//! dependency of a selected package masks that parent and reruns, counting one
//! backtrack (the "missing dependency" cases of
//! `portage/tests/resolver/test_backtracking.py`), unless the atom without its
//! USE deps still selects a package (`_add_dep`: "Do not backtrack if only USE
//! have to be changed").

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn base(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("var/db/repos/gentoo/profiles/repo_name"),
        "gentoo\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[gentoo]\nlocation = {}\n",
            root.join("var/db/repos/gentoo").display()
        ),
    );
}

fn add_ebuild(root: &Path, cat_pkg_ver: &str, rdepend: &str) {
    let (cp, ver) = cat_pkg_ver.rsplit_once('-').unwrap();
    let pkg = cp.rsplit_once('/').unwrap().1;
    write(
        &root
            .join("var/db/repos/gentoo")
            .join(cp)
            .join(format!("{pkg}-{ver}.ebuild")),
        &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"{rdepend}\"\n"),
    );
}

/// Replaces the measured time in "took <n> s" with "?".
fn normalize_timing(stdout: &str) -> String {
    let Some(start) = stdout.find("took ") else {
        return stdout.to_string();
    };
    let rest = &stdout[start + 5..];
    let end = rest.find(" s ").unwrap();
    format!("{}took ?{}", &stdout[..start], &rest[end..])
}

fn streams(root: &Path, args: &[&str]) -> (String, String) {
    let session = Session::load(root, root).unwrap();
    let (stdout, stderr) =
        session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    (normalize_timing(&stdout), stderr)
}

const HEADER: &str = "\nThese are the packages that would be merged, in order:\n\n";

#[test]
fn failed_pretend_prints_the_preamble_and_reports_problems_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "app-misc/middle");
    add_ebuild(dir.path(), "app-misc/middle-1", "app-misc/missing");

    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 2/20).\n\n"
        )
    );
    assert!(
        stderr.contains("emerge: there are no ebuilds to satisfy \"app-misc/missing\"."),
        "{stderr}"
    );

    let (stdout, _) = streams(dir.path(), &["-p", "--backtrack=1", "app-misc/top"]);
    assert!(stdout.ends_with("(backtrack: 1/1).\n\n"), "{stdout}");

    let (stdout, _) = streams(dir.path(), &["-p", "--nodeps", "app-misc/nothing"]);
    assert_eq!(stdout, HEADER);

    let (stdout, stderr) = streams(dir.path(), &["-pq", "app-misc/nothing"]);
    assert_eq!(stdout, "");
    assert!(stderr.contains("no ebuilds to satisfy"), "{stderr}");
}

#[test]
fn a_missing_argument_does_not_backtrack() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "");

    let (stdout, _) = streams(dir.path(), &["-pt", "app-misc/nothing"]);
    assert_eq!(
        stdout,
        "\nThese are the packages that would be merged, in reverse order:\n\n\
         Calculating dependencies ... done!\n\
         Dependency resolution took ? s (backtrack: 0/20).\n\n"
    );
}

#[test]
fn a_dependency_failing_only_on_use_deps_does_not_backtrack() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "app-misc/middle");
    add_ebuild(
        dir.path(),
        "app-misc/middle-1",
        "|| ( app-misc/lib:0[foo] app-misc/lib:2[foo] )",
    );
    // app-misc/lib-1 exists but has no IUSE foo, so only a USE change could
    // satisfy the dependency: Portage records no "missing dependency".
    add_ebuild(dir.path(), "app-misc/lib-1", "");

    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 0/20).\n\n"
        )
    );
    // `_show_unsatisfied_dep`'s show_missing_use branch, then the parents.
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds built with USE flags to satisfy \"app-misc/lib:0[foo]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - app-misc/lib-1::gentoo (Missing IUSE: foo)\n\
         (dependency required by \"app-misc/middle-1::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/top-1::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/top\" [argument])\n"
    );
}

#[test]
fn a_use_only_failure_keeps_the_newest_parent_instead_of_trying_an_older_one() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "app-misc/missing");
    add_ebuild(dir.path(), "app-misc/top-2", "app-misc/lib[foo]");
    add_ebuild(dir.path(), "app-misc/lib-1", "");

    // `_add_dep` records no "missing dependency" for top-2's app-misc/lib[foo]
    // (app-misc/lib selects a package), so Portage never masks top-2 to try
    // top-1: it reports top-2's dependency after zero backtracks.
    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/top"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 0/20).\n\n"
        )
    );
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds built with USE flags to satisfy \"app-misc/lib[foo]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - app-misc/lib-1::gentoo (Missing IUSE: foo)\n\
         (dependency required by \"app-misc/top-2::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/top\" [argument])\n"
    );
}

#[test]
fn an_unsatisfied_dependency_names_its_parents_and_the_argument_as_typed() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "app-misc/missing");

    // Portage reports the first run's problem even after backtracking, and
    // names the argument as typed (`AtomArg`), not its expansion.
    let (_, stderr) = streams(dir.path(), &["-p", "top"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds to satisfy \"app-misc/missing\".\n\
         (dependency required by \"app-misc/top-1::gentoo\" [ebuild])\n\
         (dependency required by \"top\" [argument])\n"
    );
}

/// Portage's Backtracker._feedback_missing_dep masks only the parent whose
/// dependency is missing (runtime_pkg_mask "missing dependency"), never a
/// package selected beside it, so after top-2 is masked the sibling argument
/// keeps its newest version (the "missing dependency" cases of
/// portage/tests/resolver/test_backtracking.py).
#[test]
fn a_missing_dependency_masks_its_parent_not_a_sibling_dependency() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/top-1", "");
    add_ebuild(
        dir.path(),
        "app-misc/top-2",
        "alpha/omega >=app-misc/absent-2",
    );
    add_ebuild(dir.path(), "app-misc/absent-1", "");
    add_ebuild(dir.path(), "alpha/omega-1", "");
    add_ebuild(dir.path(), "alpha/omega-2", "");

    let (stdout, _) = streams(dir.path(), &["-p", "app-misc/top", "alpha/omega"]);
    let top = stdout.find("app-misc/top-1").expect(&stdout);
    let omega = stdout.find("alpha/omega-2").expect(&stdout);
    assert!(top < omega, "{stdout}");
    assert!(!stdout.contains("alpha/omega-1"), "{stdout}");
    assert!(!stdout.contains("app-misc/top-2"), "{stdout}");
}

#[test]
fn every_parent_version_missing_a_dependency_reports_the_first_run() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-util/tool-1", "sys-libs/old-gone");
    add_ebuild(dir.path(), "dev-util/tool-2", "sys-libs/new-gone");

    // Each run masks the version whose dependency is missing
    // (_feedback_missing_dep, a non-terminal step). When the last run fails
    // too, Backtracker.get_best_run has no terminal attempt and reruns the
    // root parameters, so the newest version's dependency is reported.
    let (_, stderr) = streams(dir.path(), &["-p", "dev-util/tool"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds to satisfy \"sys-libs/new-gone\".\n\
         (dependency required by \"dev-util/tool-2::gentoo\" [ebuild])\n\
         (dependency required by \"dev-util/tool\" [argument])\n"
    );
}

#[test]
fn every_any_of_choice_missing_a_dependency_reports_the_first_run() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "dev-util/tool-1",
        "|| ( dev-libs/first dev-libs/second )",
    );
    add_ebuild(dir.path(), "dev-libs/first-1", "sys-libs/first-gone");
    add_ebuild(dir.path(), "dev-libs/second-1", "sys-libs/second-gone");

    // Masking the first choice's package for its missing dependency lets the
    // next run take the second choice; that run fails as well, so the root
    // run's problem (the first choice's dependency) is displayed.
    let (_, stderr) = streams(dir.path(), &["-p", "dev-util/tool"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds to satisfy \"sys-libs/first-gone\".\n\
         (dependency required by \"dev-libs/first-1::gentoo\" [ebuild])\n\
         (dependency required by \"dev-util/tool-1::gentoo\" [ebuild])\n\
         (dependency required by \"dev-util/tool\" [argument])\n"
    );
}

#[test]
fn a_deeper_missing_dependency_after_backtracking_reports_the_first_run() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-util/tool-1", "dev-libs/helper");
    add_ebuild(dir.path(), "dev-util/tool-2", "sys-libs/new-gone");
    add_ebuild(dir.path(), "dev-libs/helper-1", "sys-libs/deep-gone");

    // The older version fails one level deeper; Portage still shows the
    // root run's shorter chain.
    let (_, stderr) = streams(dir.path(), &["-p", "dev-util/tool"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds to satisfy \"sys-libs/new-gone\".\n\
         (dependency required by \"dev-util/tool-2::gentoo\" [ebuild])\n\
         (dependency required by \"dev-util/tool\" [argument])\n"
    );
}

#[test]
fn a_slot_conflict_settled_in_the_root_run_shows_the_core_run_failure() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-misc/root-1", "app-misc/wide app-misc/pin");
    add_ebuild(dir.path(), "app-misc/pin-1", "=app-misc/core-1");
    add_ebuild(dir.path(), "app-misc/wide-1", "app-misc/core");
    add_ebuild(dir.path(), "app-misc/core-1", "app-misc/lost");
    add_ebuild(dir.path(), "app-misc/core-2", "");

    // The root run pulls core-2 for wide and meets pin's =core-1: a slot
    // conflict that core-1 alone satisfies, so the core-1 run's missing
    // dependency is what Portage shows (measured with local_check), not a
    // slot conflict report. The root run records no missing dependency of
    // its own here, so the port has no root failure to fall back to and
    // shows the core-1 run. (_feedback_slot_conflict nodes are non-terminal
    // for Backtracker.get_best_run; see the tests below.)
    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/root"]);
    assert!(stdout.starts_with(HEADER), "{stdout}");
    let (_, report) = stderr.split_once(": there are no ebuilds").unwrap();
    assert_eq!(
        report,
        " to satisfy \"app-misc/lost\".\n\
         (dependency required by \"app-misc/core-1::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/pin-1::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/root-1::gentoo\" [ebuild])\n\
         (dependency required by \"app-misc/root\" [argument])\n"
    );
}

#[test]
fn a_root_run_failing_on_a_blocker_keeps_that_failure() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(
        dir.path(),
        "app-misc/host-1",
        "app-misc/guest app-misc/rival",
    );
    add_ebuild(dir.path(), "app-misc/guest-1", "");
    add_ebuild(dir.path(), "app-misc/rival-1", "");
    add_ebuild(dir.path(), "app-misc/rival-2", "!!app-misc/guest");

    // _backtrack_depgraph: the root run fails on an unsolvable blocker, which
    // records no backtrack info, so there is no first missing-dependency run
    // to show and no older rival is tried: the blocker itself is reported
    // after zero backtracks. display_problems' _show_unsatisfied_blockers
    // shows the merge list _serialize_tasks cached, the unsatisfied blocker
    // last (depgraph.py:10644-10650, resolver/output.py:573-591), then the
    // conflict packages on stderr (measured with local_check).
    let (stdout, stderr) = streams(dir.path(), &["-p", "app-misc/host"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 0/20).\n\n\
             [ebuild  N     ] app-misc/guest-1 \n\
             [ebuild  N     ] app-misc/rival-2 \n\
             [ebuild  N     ] app-misc/host-1 \n\
             [blocks B      ] app-misc/guest (\"app-misc/guest\" is hard blocking app-misc/rival-2)\n"
        )
    );
    assert!(
        stderr.starts_with(
            "\n * Error: The above package list contains packages which cannot be\n \
             * installed at the same time on the same system.\n\n  \
             (app-misc/guest-1:0/0::gentoo, ebuild scheduled for merge) pulled in by\n"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("no ebuilds to satisfy"), "{stderr}");
}

#[test]
fn an_older_parent_run_needing_a_use_change_is_shown_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-office/suite-1", "dev-libs/engine[foo]");
    add_ebuild(dir.path(), "app-office/suite-2", "app-office/gone-dep");
    write(
        &dir.path()
            .join("var/db/repos/gentoo/dev-libs/engine/engine-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nIUSE=\"foo\"\n",
    );

    // The root run masks suite-2 for its missing dependency
    // (_feedback_missing_dep). The next run selects suite-1 and records the
    // USE change engine[foo] needs, so need_config_change() stops
    // _backtrack_depgraph and that run is displayed as it is, without
    // Backtracker.get_best_run going back to the root run. Under --quiet
    // display_problems leaves out _show_missed_update, so the root run's
    // missing dependency is not shown at all.
    let (stdout, stderr) = streams(dir.path(), &["-pq", "app-office/suite"]);
    assert!(stdout.contains("app-office/suite-1"), "{stdout}");
    assert!(!stderr.contains("app-office/gone-dep"), "{stderr}");
    assert!(
        stderr.contains(
            "# required by app-office/suite-1::gentoo\n\
             # required by app-office/suite (argument)\n\
             >=dev-libs/engine-1 foo\n"
        ),
        "{stderr}"
    );
    // Without --quiet, the missing dependency appears only in the report of
    // the update the mask skipped (_show_missed_update), before the USE
    // change, and the run keeps its one backtrack; the root run's failure
    // (its chain down to the argument) is still not shown.
    let (stdout, stderr) = streams(dir.path(), &["-p", "app-office/suite"]);
    assert!(stdout.contains("(backtrack: 1/20)"), "{stdout}");
    assert!(
        !stderr.contains("(dependency required by \"app-office/suite\" [argument])"),
        "{stderr}"
    );
    assert!(
        stderr.starts_with(
            "\n!!! The following update has been skipped due to unsatisfied dependencies:\n"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "  skipped: (app-office/suite-2:0/0::gentoo, ebuild scheduled for merge) \
             (see unsatisfied dependency below)\n"
        ),
        "{stderr}"
    );
    assert!(
        stderr.ends_with(
            "# required by app-office/suite-1::gentoo\n\
             # required by app-office/suite (argument)\n\
             >=dev-libs/engine-1 foo\n"
        ),
        "{stderr}"
    );
}

/// Backtracker._feedback_slot_conflict creates non-terminal nodes, like
/// _feedback_missing_dep, so when backtracking runs out on a slot conflict
/// get_best_run reruns the root run and its missing dependency is shown,
/// not the conflict (_emerge/resolver/backtracking.py get_best_run: "as many
/// config changes as possible but no masks").
#[test]
fn a_slot_conflict_after_a_missing_dependency_reports_the_root_run() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-office/suite-2", "app-office/gone-dep");
    add_ebuild(
        dir.path(),
        "app-office/suite-1",
        "=dev-libs/engine-2 dev-libs/shim",
    );
    add_ebuild(dir.path(), "dev-libs/shim-1", "<dev-libs/engine-2");
    add_ebuild(dir.path(), "dev-libs/engine-1", "");
    add_ebuild(dir.path(), "dev-libs/engine-2", "");

    // Run 1 masks suite-2 (missing dependency); run 2 meets the engine slot
    // conflict no version solves, and backtracking stops there.
    let (stdout, stderr) = streams(dir.path(), &["-p", "--backtrack=2", "app-office/suite"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 2/2).\n\n"
        )
    );
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds to satisfy \"app-office/gone-dep\".\n\
         (dependency required by \"app-office/suite-2::gentoo\" [ebuild])\n\
         (dependency required by \"app-office/suite\" [argument])\n"
    );
}

/// The same get_best_run rule on the blocker path: the slot conflict is
/// solved by masking the newer engine (a non-terminal mask step), the next
/// run meets an unsolvable blocker, and the root run's missing dependency is
/// what Portage displays, not the blocker.
#[test]
fn a_blocker_after_slot_conflict_steps_reports_the_root_run() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-office/suite-2", "app-office/gone-dep");
    add_ebuild(
        dir.path(),
        "app-office/suite-1",
        "dev-libs/shim dev-libs/engine",
    );
    add_ebuild(dir.path(), "dev-libs/shim-1", "<dev-libs/engine-2");
    add_ebuild(dir.path(), "dev-libs/engine-1", "!!dev-libs/shim");
    add_ebuild(dir.path(), "dev-libs/engine-2", "");

    let (_, stderr) = streams(dir.path(), &["-p", "app-office/suite"]);
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds to satisfy \"app-office/gone-dep\".\n\
         (dependency required by \"app-office/suite-2::gentoo\" [ebuild])\n\
         (dependency required by \"app-office/suite\" [argument])\n"
    );
}

/// depgraph.display_problems calls _show_missed_update before it writes the
/// world set's _missing_args ("Ebuilds for the following packages are either
/// all masked or don't exist"), so the skipped update comes first on stderr,
/// with and without --fetchonly (action_build skips display() for
/// --pretend --fetchonly but still runs display_problems).
#[test]
fn skipped_updates_precede_missing_world_atoms() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "app-office/suite-1", "");
    add_ebuild(dir.path(), "app-office/suite-2", "app-office/gone-dep");
    for cpv in ["app-office/suite-1", "app-misc/orphan-1"] {
        let pkg = dir.path().join("var/db/pkg").join(cpv);
        write(&pkg.join("SLOT"), "0\n");
        write(&pkg.join("EAPI"), "7\n");
        write(&pkg.join("KEYWORDS"), "amd64\n");
        write(&pkg.join("repository"), "gentoo\n");
    }
    write(
        &dir.path().join("var/lib/portage/world"),
        "app-office/suite\napp-misc/orphan\n",
    );

    // The tree is ROOT, so the slot atom gets `f" for {pkg.root}"`
    // (`if pkg.root_config.settings["ROOT"] != "/"`).
    let expected = format!(
        "\n!!! The following update has been skipped due to unsatisfied dependencies:\n\n\
         app-office/suite:0 for {}/\n\n  \
         selected: (app-office/suite-1:0/0::gentoo, installed)\n  \
         skipped: (app-office/suite-2:0/0::gentoo, ebuild scheduled for merge) \
         (see unsatisfied dependency below)\n\n\
         emerge: there are no ebuilds to satisfy \"app-office/gone-dep\".\n\
         (dependency required by \"app-office/suite-2::gentoo\" [ebuild])\n\n\n\
         !!! Problems have been detected with your world file\n\
         !!! Please run emaint --check world\n\n\n\
         !!! Ebuilds for the following packages are either all\n\
         !!! masked or don't exist:\n\
         app-misc/orphan\n",
        dir.path().display()
    );
    for args in [
        &["-puD", "@world"][..],
        &["-puD", "--fetchonly", "@world"][..],
    ] {
        let (_, stderr) = streams(dir.path(), args);
        assert_eq!(stderr, expected, "{args:?}");
    }
}

/// depgraph._resolve pushes every argument's package on _dep_stack in
/// argument order and _create_graph pops it last in, first out, so the last
/// argument's dependencies are added (and fail) first. Here core's
/// resolver/backtracking.py `Backtracker._feedback_slot_conflict`: after qa-2
/// is masked for its missing dependency, qa-1's `=dev-libs/qc-2` and qb's
/// `<dev-libs/qc-2` conflict in dev-libs/qc:0, and the run gets one node per
/// conflicting package (`_slot_confict_backtrack`, highest first, so qc-1 is
/// masked first). Masking qc-1 leaves qb-1 missing, then qa-1;
/// `_check_runtime_pkg_mask` drops that node because qc-1's only conflict
/// parent qa-1 is masked; the qc-2 node leaves qa-1 missing, and the last run
/// has nothing left for the argument: 5 backtracks, root run shown.
#[test]
fn slot_conflict_nodes_count_every_backtrack_run() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/qa-2", "dev-libs/missing");
    add_ebuild(dir.path(), "dev-libs/qa-1", "=dev-libs/qc-2 dev-libs/qb");
    add_ebuild(dir.path(), "dev-libs/qb-1", "<dev-libs/qc-2");
    add_ebuild(dir.path(), "dev-libs/qc-1", "");
    add_ebuild(dir.path(), "dev-libs/qc-2", "");

    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-libs/qa"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 5/20).\n\n"
        )
    );
    assert!(
        stderr.contains(
            "emerge: there are no ebuilds to satisfy \"dev-libs/missing\".\n\
             (dependency required by \"dev-libs/qa-2::gentoo\" [ebuild])\n"
        ),
        "{stderr}"
    );
}

/// The same conflict with dev-libs/qb-0 available: the run that masks qa-2
/// fails on the slot conflict (Portage's run does not settle it by other
/// retries), the qc-1 node leaves qb-1 missing, and masking qb-1 succeeds
/// with qb-0: 3 backtracks. qb-1's atom matches only the backtrack-masked
/// qc-1, so `_show_unsatisfied_dep(check_backtrack=True)` lists just the slot
/// under "triggered by backtracking".
#[test]
fn a_run_ending_on_a_slot_conflict_backtracks_through_its_nodes() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "dev-libs/qa-2", "dev-libs/missing");
    add_ebuild(dir.path(), "dev-libs/qa-1", "=dev-libs/qc-2 dev-libs/qb");
    add_ebuild(dir.path(), "dev-libs/qb-1", "<dev-libs/qc-2");
    add_ebuild(dir.path(), "dev-libs/qb-0", "");
    add_ebuild(dir.path(), "dev-libs/qc-1", "");
    add_ebuild(dir.path(), "dev-libs/qc-2", "");

    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-libs/qa"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 3/20).\n\n\
             [ebuild  N     ] dev-libs/qc-2 \n\
             [ebuild  N     ] dev-libs/qb-0 \n\
             [ebuild  N     ] dev-libs/qa-1 \n"
        )
    );
    // The tree is ROOT: `f" for {pkg.root}"` follows the slot atom.
    assert!(
        stderr.contains(&format!(
            "\n!!! The following update(s) have been skipped due to unsatisfied dependencies\n\
             !!! triggered by backtracking:\n\n\
             dev-libs/qb:0 for {}/\n",
            dir.path().display()
        )),
        "{stderr}"
    );
}

/// `dev-libs/ncurses:1` is missing (a "missing dependency" backtrack) and
/// ncurses' `<media-libs/core-3[-static-libs]` fails only on its USE deps
/// (no backtrack, _add_dep): which one is reported depends on the order.
#[test]
fn the_last_argument_s_dependencies_fail_first() {
    let dir = tempfile::tempdir().unwrap();
    base(dir.path());
    add_ebuild(dir.path(), "media-libs/core-1.5", "dev-libs/ncurses:1");
    add_ebuild(
        dir.path(),
        "dev-libs/ncurses-1.5",
        "<media-libs/core-3[-static-libs]",
    );

    let (stdout, stderr) = streams(dir.path(), &["-p", "media-libs/core", "dev-libs/ncurses"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 0/20).\n\n"
        )
    );
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds built with USE flags to satisfy \"<media-libs/core-3[-static-libs]\".\n\
         !!! One of the following packages is required to complete your request:\n\
         - media-libs/core-1.5::gentoo (Missing IUSE: static-libs)\n\
         (dependency required by \"dev-libs/ncurses-1.5::gentoo\" [ebuild])\n\
         (dependency required by \"dev-libs/ncurses\" [argument])\n"
    );

    let (stdout, stderr) = streams(dir.path(), &["-p", "dev-libs/ncurses", "media-libs/core"]);
    assert_eq!(
        stdout,
        format!(
            "{HEADER}Calculating dependencies ... done!\n\
             Dependency resolution took ? s (backtrack: 1/20).\n\n"
        )
    );
    assert_eq!(
        stderr,
        "\nemerge: there are no ebuilds to satisfy \"dev-libs/ncurses:1\".\n\
         (dependency required by \"media-libs/core-1.5::gentoo\" [ebuild])\n\
         (dependency required by \"media-libs/core\" [argument])\n"
    );
}
