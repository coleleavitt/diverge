//! A failed depend phase: the ebuild stays listed, masked as "corruption",
//! and the failure prints the way Portage's depend phase prints it.
//!
//! Portage: `portdbapi.async_aux_get` (`portage/dbapi/porttree.py`) runs the
//! metadata phase for an ebuild without a valid cache; when it fails, the
//! ebuild joins `_broken_ebuilds` and `aux_get` raises `PortageKeyError`, so
//! the depgraph skips it (`_iter_match_pkgs_atom`) and `get_mask_info`
//! (`_emerge/depgraph.py`) masks it as "corruption". The depend phase prints
//! bash's own messages and `die`'s report (`bin/isolated-functions.sh`,
//! `bin/ebuild.sh` inherit's EXPORT_FUNCTIONS check) each time it runs:
//! once per frozen config in FakeVartree's dynamic-deps preload for an
//! installed package's ebuild, and on the first `aux_get`.
//!
//! The expected texts are emerge's own output on this tree with two
//! exceptions: the `ebuild.sh` line numbers of the call stack are written as
//! `N` (one test pins them), and the trees install no Portage, so the
//! working directory is the sandbox's `/tmp` where emerge prints its
//! `PORTAGE_PYM_PATH` (one test installs one).

#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::process::Command;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn sandbox_supported() -> bool {
    let Some(bwrap) = ["/usr/bin/bwrap", "/bin/bwrap"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
    else {
        return false;
    };
    Path::new("/usr/bin/bash").is_file()
        && Command::new(bwrap)
            .args([
                "--unshare-user",
                "--uid",
                "65534",
                "--gid",
                "65534",
                "--disable-userns",
                "--assert-userns-disabled",
                "--unshare-pid",
                "--unshare-net",
                "--ro-bind",
                "/",
                "/",
                "--",
                "/usr/bin/true",
            ])
            .output()
            .is_ok_and(|output| output.status.success())
}

/// A tree whose app-misc/broken-1 dies in its depend phase: first.eclass
/// makes SHARED_USE readonly, so second.eclass's assignment fails, bash
/// discards the rest of its guarded block, and inherit's EXPORT_FUNCTIONS
/// check finds no second_src_compile. app-misc/dies-1 dies in an eclass's
/// global scope. `broken_installed` adds app-misc/broken-1 to the vdb.
fn tree(broken_installed: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\nPORTAGE_TMPDIR=\"{}\"\n",
            root.join("var/tmp").display()
        ),
    );
    let repo = root.join("var/repositories/test_repo");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[test_repo]\nlocation = {}\n", repo.display()),
    );
    write(&repo.join("profiles/repo_name"), "test_repo\n");
    write(
        &repo.join("eclass/first.eclass"),
        "if [[ -z ${_FIRST_ECLASS} ]]; then\n_FIRST_ECLASS=1\nreadonly SHARED_USE=\"a\"\nfi\n",
    );
    write(
        &repo.join("eclass/second.eclass"),
        "if [[ -z ${_SECOND_ECLASS} ]]; then\n_SECOND_ECLASS=1\nSHARED_USE=\"b\"\nsecond_src_compile() { :; }\nfi\n\nEXPORT_FUNCTIONS src_compile\n",
    );
    write(
        &repo.join("eclass/dying.eclass"),
        "# A global-scope check.\n[[ -n ${FOO} ]] || \\\n\tdie \"FOO must be set\"\n",
    );
    let plain = "EAPI=\"8\"\nKEYWORDS=\"x86\"\nDEPEND=\"\"\nSLOT=\"0\"\nIUSE=\"\"\n";
    write(
        &repo.join("app-misc/broken/broken-1.ebuild"),
        "EAPI=\"8\"\ninherit first second\nKEYWORDS=\"x86\"\nSLOT=\"0\"\n",
    );
    write(&repo.join("app-misc/broken/broken-2.ebuild"), plain);
    write(&repo.join("app-misc/other/other-1.ebuild"), plain);
    write(
        &repo.join("app-misc/dies/dies-1.ebuild"),
        "EAPI=\"8\"\ninherit dying\nKEYWORDS=\"x86\"\nSLOT=\"0\"\n",
    );
    if broken_installed {
        let vdb = root.join("var/db/pkg/app-misc/broken-1");
        write(&vdb.join("SLOT"), "0\n");
        write(&vdb.join("EAPI"), "8\n");
        write(&vdb.join("KEYWORDS"), "x86\n");
        write(&vdb.join("repository"), "test_repo\n");
    }
    dir
}

/// One run of broken-1's depend phase.
const BROKEN_REPORT: &str = r#"{root}/var/repositories/test_repo/eclass/second.eclass: line 3: SHARED_USE: readonly variable

Messages for package app-misc/broken-1::test_repo:
 * ERROR: app-misc/broken-1::test_repo failed (depend phase):
 *   EXPORT_FUNCTIONS: second_src_compile is not defined
 * 
 * Call stack:
 *         ebuild.sh, line N:  Called source '{root}/var/repositories/test_repo/app-misc/broken/broken-1.ebuild'
 *   broken-1.ebuild, line   2:  Called inherit 'first' 'second'
 *         ebuild.sh, line N:  Called die
 * The specific snippet of code:
 *   					declare -F "${ECLASS}_${x}" >/dev/null || \
 *   						die "EXPORT_FUNCTIONS: ${ECLASS}_${x} is not defined"
 * 
 * If you need support, post the output of `emerge --info '=app-misc/broken-1::test_repo'`,
 * the complete build log and the output of `emerge -pqv '=app-misc/broken-1::test_repo'`.
 * Working directory: '/tmp'
 * S: '{root}/var/tmp/portage/app-misc/broken-1/work/broken-1'
"#;

const DIES_REPORT: &str = r#"
Messages for package app-misc/dies-1::test_repo:
 * ERROR: app-misc/dies-1::test_repo failed (depend phase):
 *   FOO must be set
 * 
 * Call stack:
 *       ebuild.sh, line N:  Called source '{root}/var/repositories/test_repo/app-misc/dies/dies-1.ebuild'
 *   dies-1.ebuild, line   2:  Called inherit 'dying'
 *       ebuild.sh, line N:  Called __qa_source '{root}/var/repositories/test_repo/eclass/dying.eclass'
 *       ebuild.sh, line N:  Called source '{root}/var/repositories/test_repo/eclass/dying.eclass'
 *    dying.eclass, line   3:  Called die
 * The specific snippet of code:
 *   [[ -n ${FOO} ]] || \
 *   	die "FOO must be set"
 * 
 * If you need support, post the output of `emerge --info '=app-misc/dies-1::test_repo'`,
 * the complete build log and the output of `emerge -pqv '=app-misc/dies-1::test_repo'`.
 * Working directory: '/tmp'
 * S: '{root}/var/tmp/portage/app-misc/dies-1/work/dies-1'
"#;

fn masked(atom: &str, cpv: &str) -> String {
    format!(
        "\n!!! All ebuilds that could satisfy \"{atom}\" have been masked.\n\
         !!! One of the following masked packages is required to complete your request:\n\
         - {cpv}::test_repo (masked by: corruption)\n\
         \n\
         For more information, see the MASKED PACKAGES section in the emerge\n\
         man page or refer to the Gentoo Handbook.\n\n"
    )
}

/// `emerge <args>`'s stderr on `tree`, with the root written as `{root}`
/// and the call stack's `ebuild.sh` line numbers as `N`.
fn stderr(dir: &tempfile::TempDir, args: &[&str]) -> String {
    let root = dir.path().canonicalize().unwrap();
    let session = Session::load(&root, &root).unwrap();
    let (_, stderr) = session.pretend_streams(&EmergeRequest::parse(args.iter().copied()).unwrap());
    normalize(&root, &stderr)
}

/// [`stderr`] for any action, through the dispatcher emerge's run_action
/// stands for.
fn dispatched_stderr(dir: &tempfile::TempDir, args: &[&str]) -> String {
    let root = dir.path().canonicalize().unwrap();
    let session = Session::load(&root, &root).unwrap();
    let (_, stderr, _) =
        session.dispatch_streams_status(&EmergeRequest::parse(args.iter().copied()).unwrap());
    normalize(&root, &stderr)
}

fn normalize(root: &Path, stderr: &str) -> String {
    let stderr = stderr.replace(&root.display().to_string(), "{root}");
    let mut normalized = String::new();
    let mut rest = stderr.as_str();
    while let Some(at) = rest.find("ebuild.sh, line ") {
        let (head, tail) = rest.split_at(at + "ebuild.sh, line ".len());
        normalized.push_str(head);
        let digits = tail.trim_start().find(':').unwrap();
        normalized.push('N');
        rest = &tail.trim_start()[digits..];
    }
    normalized.push_str(rest);
    normalized
}

// The argument's aux_get: FakeVartree's `apply_dynamic_deps` runs the installed
// package's depend phase, then `_iter_match_pkgs_atom`'s aux_get runs it
// again, and `get_mask_info` lists it as "corruption" without a third run
// (`_broken_ebuilds`).
#[test]
fn an_installed_corrupt_argument_reports_twice_and_is_masked_as_corruption() {
    if !sandbox_supported() {
        return;
    }
    let dir = tree(true);
    assert_eq!(
        stderr(&dir, &["-p", "=app-misc/broken-1"]),
        format!(
            "{BROKEN_REPORT}{BROKEN_REPORT}{}",
            masked("=app-misc/broken-1", "app-misc/broken-1")
        )
    );
}

// `_load_vdb` skips FakeVartree's `apply_dynamic_deps` under --nodeps, so only the
// argument's aux_get runs the depend phase.
#[test]
fn nodeps_skips_the_dynamic_deps_preload() {
    if !sandbox_supported() {
        return;
    }
    let dir = tree(true);
    assert_eq!(
        stderr(&dir, &["-p", "--nodeps", "=app-misc/broken-1"]),
        format!(
            "{BROKEN_REPORT}{}",
            masked("=app-misc/broken-1", "app-misc/broken-1")
        )
    );
}

// Nothing aux_gets broken-1 when it is neither installed nor matched.
#[test]
fn an_unvisited_corrupt_ebuild_prints_nothing() {
    if !sandbox_supported() {
        return;
    }
    let dir = tree(false);
    assert_eq!(stderr(&dir, &["-p", "app-misc/other"]), "");
    // Installed, only FakeVartree's `apply_dynamic_deps` runs it.
    let dir = tree(true);
    assert_eq!(stderr(&dir, &["-p", "app-misc/other"]), BROKEN_REPORT);
}

// broken-2 is selected, so _iter_match_pkgs_atom stops before broken-1;
// Display's check_system_world (create_world_atom's `portdb.match`) reads
// broken-1.
#[test]
fn a_corrupt_lower_version_is_skipped_for_the_next_match() {
    if !sandbox_supported() {
        return;
    }
    let dir = tree(true);
    assert_eq!(
        stderr(&dir, &["-p", "app-misc/broken"]),
        format!("{BROKEN_REPORT}{BROKEN_REPORT}")
    );
}

// `>=app-misc/broken-2` does not match broken-1, but Display's
// check_system_world calls create_world_atom for the argument's package,
// whose `portdb.match(Atom(cp))` aux_gets every version; --oneshot skips it.
#[test]
fn the_world_atom_check_of_the_merge_list_reads_every_version() {
    if !sandbox_supported() {
        return;
    }
    let dir = tree(true);
    assert_eq!(
        stderr(&dir, &["-p", ">=app-misc/broken-2"]),
        format!("{BROKEN_REPORT}{BROKEN_REPORT}")
    );
    let dir = tree(true);
    assert_eq!(
        stderr(&dir, &["-p", "--oneshot", ">=app-misc/broken-2"]),
        BROKEN_REPORT
    );
}

// actions.py `_calc_depclean` builds its remove-mode depgraph and calls
// `resolver._load_vdb()` right after the set checks, so its
// FakeVartree's `apply_dynamic_deps` runs the installed package's depend phase once,
// with or without arguments (measured on the host: a depclean of an
// installed package prints one report, a bare depclean one report before
// the unresolved-deps one).
#[test]
fn depclean_runs_the_dynamic_deps_preload_once() {
    if !sandbox_supported() {
        return;
    }
    let dir = tree(true);
    write(
        &dir.path().join("var/lib/portage/world"),
        "app-misc/broken\n",
    );
    assert_eq!(
        dispatched_stderr(&dir, &["--pretend", "--depclean", "app-misc/broken"]),
        format!("!!! You have no system list.\n{BROKEN_REPORT}")
    );
    assert_eq!(
        dispatched_stderr(&dir, &["--pretend", "--depclean"]),
        format!("!!! You have no system list.\n{BROKEN_REPORT}")
    );
}

// isolated-functions.sh `die` from an eclass's global scope: the call stack
// goes through inherit, __qa_source and source, and the snippet is the
// eclass's continued `|| die` lines.
#[test]
fn a_die_in_an_eclass_reports_its_call_stack_and_snippet() {
    if !sandbox_supported() {
        return;
    }
    let dir = tree(false);
    assert_eq!(
        stderr(&dir, &["-p", "--nodeps", "=app-misc/dies-1"]),
        format!(
            "{DIES_REPORT}{}",
            masked("=app-misc/dies-1", "app-misc/dies-1")
        )
    );
}

// ebuild.sh's `die` call stack names the line of each ebuild.sh call site,
// `source "${EBUILD}"` (ebuild.sh:693), inherit's `__qa_source
// "${location}"` (:317) and __qa_source's `source "$@"` (:130), and the
// report's working directory is where ebuild.sh cds before it sources the
// ebuild: `cd "${PORTAGE_PYM_PATH}"` (ebuild.sh:204-213), the installed
// Portage's `PORTAGE_PYM_PATH` (const.py:102). Here sys-apps/portage is
// installed in the root, run by python-exec with python3.13.
#[test]
fn a_die_report_names_ebuild_sh_lines_and_the_portage_pym_path() {
    if !sandbox_supported() {
        return;
    }
    let dir = tree(false);
    let root = dir.path().canonicalize().unwrap();
    let site_packages = root.join("usr/lib/python3.13/site-packages");
    fs::create_dir_all(site_packages.join("portage")).unwrap();
    write(
        &root.join("var/db/pkg/sys-apps/portage-3.0.83/CONTENTS"),
        &format!(
            "obj {root}/usr/lib/python-exec/python3.13/emerge 0 1\n\
             obj {root}/usr/lib/python3.13/site-packages/portage/__init__.py 0 1\n",
            root = root.display()
        ),
    );
    write(&root.join("var/db/pkg/sys-apps/portage-3.0.83/SLOT"), "0\n");
    write(
        &root.join("etc/python-exec/python-exec.conf"),
        "python3.13\n",
    );
    let session = Session::load(&root, &root).unwrap();
    let (_, stderr) = session
        .pretend_streams(&EmergeRequest::parse(["-p", "--nodeps", "=app-misc/dies-1"]).unwrap());
    let expected = DIES_REPORT
        .replacen("ebuild.sh, line N:", "ebuild.sh, line 693:", 1)
        .replacen("ebuild.sh, line N:", "ebuild.sh, line 317:", 1)
        .replacen("ebuild.sh, line N:", "ebuild.sh, line 130:", 1)
        .replace(
            "Working directory: '/tmp'",
            &format!("Working directory: '{}'", site_packages.display()),
        )
        .replace("{root}", &root.display().to_string());
    assert_eq!(
        stderr,
        format!(
            "{expected}{}",
            masked("=app-misc/dies-1", "app-misc/dies-1")
        )
    );
}

/// A tree for the order of the depend phases: each `die`ing ebuild is laid
/// out like ResolverPlayground's (five variable lines, then the die), and
/// app-misc/slotty-1 (SLOT 1, corrupt) is installed, so every command
/// starts with its preload report. over_repo has the higher priority.
fn walk_tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\nPORTAGE_TMPDIR=\"{}\"\n",
            root.join("var/tmp").display()
        ),
    );
    let repo = root.join("var/repositories/test_repo");
    let over = root.join("var/repositories/over_repo");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[test_repo]\nlocation = {}\n\n[over_repo]\nlocation = {}\npriority = 1\n",
            repo.display(),
            over.display()
        ),
    );
    write(&repo.join("profiles/repo_name"), "test_repo\n");
    write(&over.join("profiles/repo_name"), "over_repo\n");
    let ebuild = |slot: &str, extra: &str| {
        format!("EAPI=\"8\"\nDEPEND=\"\"\nSLOT=\"{slot}\"\nKEYWORDS=\"x86\"\nIUSE=\"\"\n{extra}")
    };
    let broken = ebuild("0", "die \"this ebuild is broken\"\n");
    let plain = ebuild("0", "");
    let ebuilds = [
        (&repo, "walker/walker-1", broken.clone()),
        (&repo, "walker/walker-2", plain.clone()),
        (&repo, "walker/walker-3", broken.clone()),
        (&repo, "slotty/slotty-1", ebuild("1", "die \"this ebuild is broken\"\n")),
        (&repo, "slotty/slotty-2", ebuild("2", "")),
        (&repo, "user/user-1", ebuild("0", "RDEPEND=\"app-misc/slotty:2\"\n")),
        (&repo, "requse/requse-1", broken.clone()),
        (
            &repo,
            "requse/requse-2",
            "EAPI=\"8\"\nIUSE=\"a b\"\nREQUIRED_USE=\"^^ ( a b )\"\nDEPEND=\"\"\nSLOT=\"0\"\nKEYWORDS=\"x86\"\n"
                .to_string(),
        ),
        (&repo, "needreq/needreq-1", ebuild("0", "RDEPEND=\"app-misc/requse\"\n")),
        (&repo, "dualed/dualed-1", plain.clone()),
        (&over, "dualed/dualed-1", broken.clone()),
        (&repo, "dualtwo/dualtwo-1", broken.clone()),
        (&over, "dualtwo/dualtwo-1", plain.clone()),
        (&repo, "bt/bt-1", plain.clone()),
        (&repo, "bt/bt-2", ebuild("0", "RDEPEND=\"app-misc/missing\"\n")),
    ];
    for (tree, path, content) in ebuilds {
        write(&tree.join(format!("app-misc/{path}.ebuild")), &content);
    }
    let vdb = root.join("var/db/pkg/app-misc/slotty-1");
    write(&vdb.join("SLOT"), "1\n");
    write(&vdb.join("EAPI"), "8\n");
    write(&vdb.join("KEYWORDS"), "x86\n");
    write(&vdb.join("repository"), "test_repo\n");
    dir
}

/// One run of the depend phase of `app-misc/<pf>` (a six-letter package
/// name, so the call stack's columns line up) in `repo`.
fn die_report(pf: &str, repo: &str) -> String {
    let pn = &pf[..pf.rfind('-').unwrap()];
    format!(
        r#"
Messages for package app-misc/{pf}::{repo}:
 * ERROR: app-misc/{pf}::{repo} failed (depend phase):
 *   this ebuild is broken
 * 
 * Call stack:
 *         ebuild.sh, line N:  Called source '{{root}}/var/repositories/{repo}/app-misc/{pn}/{pf}.ebuild'
 *   {pf}.ebuild, line   6:  Called die
 * The specific snippet of code:
 *   die "this ebuild is broken"
 * 
 * If you need support, post the output of `emerge --info '=app-misc/{pf}::{repo}'`,
 * the complete build log and the output of `emerge -pqv '=app-misc/{pf}::{repo}'`.
 * Working directory: '/tmp'
 * S: '{{root}}/var/tmp/portage/app-misc/{pf}/work/{pf}'
"#
    )
}

fn reports(pfs: &[(&str, &str)]) -> String {
    pfs.iter().map(|(pf, repo)| die_report(pf, repo)).collect()
}

const PRELOAD: (&str, &str) = ("slotty-1", "test_repo");

// The expected order of each case below is emerge's own on this tree (a
// theseus "emerge" case with the same ebuilds, FEATURES=-strict so the
// missing Manifests do not stop the depend phases).

// depgraph._iter_match_pkgs_atom yields the reversed cp_list lazily, and
// _wrapped_select_pkg_highest_available_imp breaks out at the first package
// it can use: walker-3 is read before walker-2 is picked, walker-1 never.
// Display's check_system_world (create_world_atom's
// `portdb.match(Atom(cp))`, a "match-visible" xmatch over the ascending
// cp_list) reads walker-1 unless --oneshot.
#[test]
fn package_selection_reads_the_versions_above_its_pick() {
    if !sandbox_supported() {
        return;
    }
    let dir = walk_tree();
    assert_eq!(
        stderr(&dir, &["-p", "--oneshot", "app-misc/walker"]),
        reports(&[PRELOAD, ("walker-3", "test_repo")])
    );
    assert_eq!(
        stderr(&dir, &["-p", "app-misc/walker"]),
        reports(&[
            PRELOAD,
            ("walker-3", "test_repo"),
            ("walker-1", "test_repo")
        ])
    );
    // `=app-misc/walker-2` matches neither, so only the world atom check
    // reads them, in ascending order.
    assert_eq!(
        stderr(&dir, &["-p", "=app-misc/walker-2"]),
        reports(&[
            PRELOAD,
            ("walker-1", "test_repo"),
            ("walker-3", "test_repo")
        ])
    );
}

// portdbapi.cp_list lists each repository's ebuild of a cpv, ascending by
// (version, repository priority): the higher-priority over_repo copy comes
// first in the reversed walk and is read even though test_repo's copy is
// usable; a corrupt lower-priority copy is never reached.
#[test]
fn package_selection_reads_a_higher_priority_corrupt_copy() {
    if !sandbox_supported() {
        return;
    }
    let dir = walk_tree();
    assert_eq!(
        stderr(&dir, &["-p", "--oneshot", "app-misc/dualed"]),
        reports(&[PRELOAD, ("dualed-1", "over_repo")])
    );
    assert_eq!(
        stderr(&dir, &["-p", "--oneshot", "app-misc/dualtwo"]),
        reports(&[PRELOAD])
    );
}

// _iter_match_pkgs_atom's USE=multislot fallback: no installed package
// matches `app-misc/slotty:2`, so it asks the porttree for the SLOT of the
// installed slotty-1 (`portdb._pkg_str(cpv, None)`), whose first aux_get
// runs the depend phase the preload ran already. With slotty-2 already in
// the graph (existing_node) the selection never gets to the installed
// packages.
#[test]
fn a_slot_atom_reads_the_ebuild_of_an_installed_other_slot() {
    if !sandbox_supported() {
        return;
    }
    let dir = walk_tree();
    assert_eq!(
        stderr(&dir, &["-p", "--oneshot", "app-misc/user"]),
        reports(&[PRELOAD, PRELOAD])
    );
    assert_eq!(
        stderr(
            &dir,
            &["-p", "--oneshot", "=app-misc/slotty-2", "app-misc/user"]
        ),
        reports(&[PRELOAD])
    );
}

// FakeVartree.apply_dynamic_deps runs once per frozen config: bt-2's
// missing dependency backtracks once (backtrack: 1/20), and the second
// depgraph skips the packages already applied (dynamic_deps_applied).
#[test]
fn backtracking_does_not_repeat_the_dynamic_deps_preload() {
    if !sandbox_supported() {
        return;
    }
    let dir = walk_tree();
    assert_eq!(
        stderr(&dir, &["-p", "--oneshot", "app-misc/bt"]),
        format!(
            "{}\n!!! The following update has been skipped due to unsatisfied dependencies:\n\n\
             app-misc/bt:0 for {{root}}/\n\n  \
             selected: (app-misc/bt-1:0/0::test_repo, ebuild scheduled for merge)\n  \
             skipped: (app-misc/bt-2:0/0::test_repo, ebuild scheduled for merge) (see unsatisfied dependency below)\n\n\
             emerge: there are no ebuilds to satisfy \"app-misc/missing\".\n\
             (dependency required by \"app-misc/bt-2::test_repo\" [ebuild])\n\n",
            reports(&[PRELOAD])
        )
    );
}

const REQUSE_UNMET: &str = "\n!!! The ebuild selected to satisfy \"app-misc/requse\" has unmet requirements.\n\
- app-misc/requse-2::test_repo USE=\"-a -b\"\n\
\n  The following REQUIRED_USE flag constraints are unsatisfied:\n    exactly-one-of ( a b )\n\n";

// _show_unsatisfied_dep first hands every cpv of
// `xmatch("match-all-cpv-only", atom)` to get_mask_info, so requse-1, below
// the requse-2 selection picked, runs its depend phase. For a dependency it
// runs in _apply_parent_use_changes once _create_graph failed; for an
// argument _resolve prints its "Problem resolving" line and returns, and
// display_problems runs it.
#[test]
fn an_unsatisfied_dependency_report_reads_every_version() {
    if !sandbox_supported() {
        return;
    }
    let dir = walk_tree();
    assert_eq!(
        stderr(&dir, &["-p", "--oneshot", "app-misc/needreq"]),
        format!(
            "{}{REQUSE_UNMET}(dependency required by \"app-misc/needreq-1::test_repo\" [ebuild])\n\
             (dependency required by \"app-misc/needreq\" [argument])\n",
            reports(&[PRELOAD, ("requse-1", "test_repo")])
        )
    );
    assert_eq!(
        stderr(&dir, &["-p", "--oneshot", "app-misc/requse"]),
        format!(
            "{}\n\n!!! Problem resolving dependencies for app-misc/requse\n{}{REQUSE_UNMET}",
            reports(&[PRELOAD]),
            reports(&[("requse-1", "test_repo")])
        )
    );
}

/// `_slot_operator_trigger_reinstalls` probes whether consumer-1, built
/// against `app-misc/lib:1/1=`, can use the new slot lib-2
/// (`_slot_operator_update_probe(dep, new_child_slot=True)`). Its reverse
/// dependency check asks `_upgrade_available` of lib-1's other parent,
/// parent-3 (depgraph.py:2546, 2950-2959), which walks
/// `_iter_similar_available(parent-3, app-misc/parent:0)` and finds no higher
/// version: the reversed cp_list walk reads parent-2 and parent-1, so both
/// depend phases run. Checked against emerge 3.0.83 on this tree.
#[test]
fn the_upgrade_check_of_a_slot_operator_probe_reads_the_lower_versions() {
    if !sandbox_supported() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write(
        &root.join("etc/portage/make.conf"),
        &format!(
            "ARCH=\"x86\"\nACCEPT_KEYWORDS=\"x86\"\nPORTAGE_TMPDIR=\"{}\"\n",
            root.join("var/tmp").display()
        ),
    );
    let repo = root.join("var/repositories/test_repo");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[test_repo]\nlocation = {}\n", repo.display()),
    );
    write(&repo.join("profiles/repo_name"), "test_repo\n");
    let ebuild = |slot: &str, extra: &str| {
        format!("EAPI=\"8\"\nDEPEND=\"\"\nSLOT=\"{slot}\"\nKEYWORDS=\"x86\"\nIUSE=\"\"\n{extra}")
    };
    let broken = ebuild("0", "die \"this ebuild is broken\"\n");
    for (path, content) in [
        ("lib/lib-1", ebuild("1", "")),
        ("lib/lib-2", ebuild("2", "")),
        (
            "consumer/consumer-1",
            ebuild("0", "RDEPEND=\"app-misc/lib:=\"\n"),
        ),
        ("parent/parent-1", broken.clone()),
        ("parent/parent-2", broken),
        (
            "parent/parent-3",
            ebuild("0", "RDEPEND=\"app-misc/lib:1\"\n"),
        ),
    ] {
        write(&repo.join(format!("app-misc/{path}.ebuild")), &content);
    }
    for (cpv, slot, rdepend) in [
        ("lib-1", "1", ""),
        ("consumer-1", "0", "app-misc/lib:1/1="),
        ("parent-3", "0", "app-misc/lib:1"),
    ] {
        let vdb = root.join("var/db/pkg/app-misc").join(cpv);
        write(&vdb.join("SLOT"), &format!("{slot}\n"));
        write(&vdb.join("EAPI"), "8\n");
        write(&vdb.join("KEYWORDS"), "x86\n");
        write(&vdb.join("repository"), "test_repo\n");
        write(&vdb.join("RDEPEND"), &format!("{rdepend}\n"));
    }
    write(
        &root.join("var/lib/portage/world"),
        "app-misc/consumer\napp-misc/parent\n",
    );

    assert_eq!(
        stderr(&dir, &["-p", "-uD", "@world"]),
        reports(&[("parent-2", "test_repo"), ("parent-1", "test_repo")])
    );
    // Without --deep the installed packages' dependencies stay out of the
    // graph, so there is no slot-operator dependency to probe.
    assert_eq!(stderr(&dir, &["-p", "-u", "@world"]), "");
}
