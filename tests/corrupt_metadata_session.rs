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
//! once per depgraph run in `_dynamic_deps_preload` for an installed
//! package's ebuild, and on the first `aux_get`.
//!
//! The expected texts are emerge's own output on this tree with two
//! exceptions diverge cannot reproduce: the `ebuild.sh` line numbers of the
//! call stack (Portage's script, not diverge's driver) are written as `N`,
//! and the working directory is the sandbox's `/tmp` where emerge prints
//! its `PORTAGE_PYM_PATH`.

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

// The argument's aux_get: `_dynamic_deps_preload` runs the installed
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

// `_load_vdb` skips `_dynamic_deps_preload` under --nodeps, so only the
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
    // Installed, only `_dynamic_deps_preload` runs it.
    let dir = tree(true);
    assert_eq!(stderr(&dir, &["-p", "app-misc/other"]), BROKEN_REPORT);
}

// broken-2 is selected; _iter_match_pkgs_atom aux_gets broken-1 too, since
// `app-misc/broken` matches its version.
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
// `_dynamic_deps_preload` runs the installed package's depend phase once,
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
