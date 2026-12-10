//! Real-Bash parity for Portage's standalone ebuild bin helpers.
//!
//! References:
//! - `research/portage/lib/portage/tests/bin/test_filter_bash_env.py`
//! - `research/portage/lib/portage/tests/bin/test_ver_funcs.py`

#![cfg(unix)]

use std::io::Cursor;
use std::path::Path;
use std::process::{Command, Output};

use diverge::executor::ebuild_sh::{EBUILD_HELPERS, EbuildSpawner, filter_bash_environment};
use diverge::executor::phase::{BuildDirs, Phase, PhaseContext, PhaseSpawner};

fn run_helpers(eapi: &str, body: &str) -> Output {
    let script = format!("EAPI={eapi}\n{EBUILD_HELPERS}\n{body}");
    Command::new("bash")
        .args(["--norc", "-c"])
        .arg(script)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .expect("run bash")
}

fn assert_output_cases(cases: &[(&str, &str)]) {
    let body = cases
        .iter()
        .map(|(command, _)| format!("{command}\n"))
        .collect::<String>();
    let output = run_helpers("7", &body);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let actual: Vec<&str> = stdout.split_terminator('\n').collect();
    let expected: Vec<&str> = cases.iter().map(|(_, expected)| *expected).collect();
    assert_eq!(actual, expected);
}

fn assert_status_cases(cases: &[(&str, &str)]) {
    let body = cases
        .iter()
        .map(|(command, _)| format!("{command}; printf '%s\\n' \"$?\"\n"))
        .collect::<String>();
    let output = run_helpers("7", &body);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let actual: Vec<&str> = stdout.split_terminator('\n').collect();
    let expected: Vec<&str> = cases.iter().map(|(_, expected)| *expected).collect();
    assert_eq!(actual, expected);
}

#[test]
fn filter_bash_environment_matches_upstream_and_remains_sourceable() {
    let input = br###"declare -ir BASHPID="28997"
declare -rx A="portage-2.3.24.tar.bz2"
declare -- DESKTOP_DATABASE_DIR="/usr/share/applications"
declare PDEPEND="
        !build? (
                >=net-misc/rsync-2.6.4
                userland_GNU? ( >=sys-apps/coreutils-6.4 )
        ) "
declare RDEPEND="
        >=app-arch/tar-1.27
        dev-lang/python-exec:2"
declare -x PF="portage-2.3.24"
declare -a PYTHON_COMPAT=([0]="pypy" [1]="python3_4" [2]="python3_5" [3]="python3_6" [4]="python2_7")
declare -- _EPATCH_ECLASS="1"
declare -- _EUTILS_ECLASS="1"
declare -- f
get_libdir ()
{
    local libdir_var="LIBDIR_${ABI}";
    local libdir="lib";
    [[ -n ${ABI} && -n ${!libdir_var} ]] && libdir=${!libdir_var};
    echo "${libdir}"
}
make_wrapper ()
{
    cat  <<-EOF
export ${var}="\${${var}}:${EPREFIX}${libdir}"
EOF
}
use_if_iuse ()
{
    in_iuse $1 || return 1;
    use $1
}
"###;
    let expected = br###"declare -x A="portage-2.3.24.tar.bz2"
declare -- DESKTOP_DATABASE_DIR="/usr/share/applications"
declare PDEPEND="
        !build? (
                >=net-misc/rsync-2.6.4
                userland_GNU? ( >=sys-apps/coreutils-6.4 )
        ) "
declare -x PF="portage-2.3.24"
declare -a PYTHON_COMPAT=([0]="pypy" [1]="python3_4" [2]="python3_5" [3]="python3_6" [4]="python2_7")
declare -- _EUTILS_ECLASS="1"
declare -- f
get_libdir ()
{
    local libdir_var="LIBDIR_${ABI}";
    local libdir="lib";
    [[ -n ${ABI} && -n ${!libdir_var} ]] && libdir=${!libdir_var};
    echo "${libdir}"
}
make_wrapper ()
{
    cat  <<-EOF
export ${var}="\${${var}}:${EPREFIX}${libdir}"
EOF
}
use_if_iuse ()
{
    in_iuse $1 || return 1;
    use $1
}
"###;
    let mut filtered = Vec::new();
    filter_bash_environment(
        &["RDEPEND", "BASH.*", "_EPATCH_ECLASS"],
        Cursor::new(input),
        &mut filtered,
    )
    .unwrap();
    assert_eq!(filtered, expected);

    let directory = tempfile::tempdir().unwrap();
    let environment = directory.path().join("environment");
    std::fs::write(&environment, &filtered).unwrap();
    let output = Command::new("bash")
        .args([
            "--norc",
            "-c",
            r#"source "$1"; printf '%s|%s|%s\n' "$A" "$PF" "$(type -t make_wrapper)""#,
            "filter-test",
        ])
        .arg(&environment)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "portage-2.3.24.tar.bz2|portage-2.3.24|function\n"
    );
}

#[test]
fn filter_fails_closed_and_sanitizes_values_and_readonly_flags() {
    let input = b"declare -rx KEEP=\"a\x01b\"\ndeclare -- 9BAD=\"drop\"\n";
    let mut filtered = Vec::new();
    filter_bash_environment(&["DROP.*"], Cursor::new(input), &mut filtered).unwrap();
    assert_eq!(filtered, b"declare -x KEEP=\"ab\"\n");

    let error =
        filter_bash_environment(&["UNSUPPORTED.+"], Cursor::new(b""), Vec::new()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn saved_lifecycle_environment_cannot_replace_phase_variables() {
    unsafe { std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1") };
    let directory = tempfile::tempdir().unwrap();
    let package = directory.path().join("var/db/pkg/app-misc/pkg-1");
    std::fs::create_dir_all(&package).unwrap();
    let ebuild = package.join("pkg-1.ebuild");
    std::fs::write(&ebuild, "pkg_config() { return 99; }\n").unwrap();
    let saved = package.join("environment");
    std::fs::write(
        &saved,
        concat!(
            "declare -rx T=\"/tmp/diverge-filter-escape\"\n",
            "declare -rx CATEGORY=\"wrong-category\"\n",
            "declare -rx PF=\"wrong-pf\"\n",
            "declare -rx OPTIND=\"99\"\n",
            "declare -rx SAVED_VALUE=\"preserved\"\n",
            "pkg_config ()\n",
            "{\n",
            "  printf '%s|%s|%s|%s\\n' \"${CATEGORY}\" \"${PF}\" \"${SAVED_VALUE}\" \"${OPTIND}\" > \"${T}/filtered\"\n",
            "}\n",
        ),
    )
    .unwrap();
    let compressed = Command::new("bzip2")
        .args(["-c", "--"])
        .arg(&saved)
        .output()
        .expect("run bzip2");
    assert!(compressed.status.success());
    std::fs::write(package.join("environment.bz2"), compressed.stdout).unwrap();

    let context = phase_context(&package, &directory.path().join("build"));
    let outcome =
        EbuildSpawner::new().run_phase(Phase::PkgConfig, &context.environment(Phase::PkgConfig));
    assert!(outcome.success, "{:?}", outcome.message);
    assert_eq!(
        std::fs::read_to_string(context.dirs.temp_dir.join("filtered")).unwrap(),
        "app-misc|pkg-1|preserved|1\n"
    );
    assert!(!context.dirs.temp_dir.join("environment.raw").exists());
}

fn phase_context(ebuild: &Path, build: &Path) -> PhaseContext {
    PhaseContext {
        ebuild: ebuild.to_path_buf(),
        cpv: "app-misc/pkg-1".to_string(),
        eapi: "8".to_string(),
        root: build.join("root"),
        eprefix: String::new(),
        dirs: BuildDirs::new(build, ebuild),
        use_flags: Vec::new(),
    }
}

#[test]
fn version_cut_and_separator_replacement_match_eapi7() {
    assert_output_cases(&[
        ("ver_cut 1 1.2.3", "1"),
        ("ver_cut 1-1 1.2.3", "1"),
        ("ver_cut 1-2 1.2.3", "1.2"),
        ("ver_cut 2- 1.2.3", "2.3"),
        ("ver_cut 1- 1.2.3", "1.2.3"),
        ("ver_cut 3-4 1.2.3b_alpha4", "3b"),
        ("ver_cut 5 1.2.3b_alpha4", "alpha"),
        ("ver_cut 1-2 .1.2.3", "1.2"),
        ("ver_cut 0-2 .1.2.3", ".1.2"),
        ("ver_cut 2-3 1.2.3.", "2.3"),
        ("ver_cut 2- 1.2.3.", "2.3."),
        ("ver_cut 2-4 1.2.3.", "2.3."),
        ("ver_cut 0-2 1.2.3", "1.2"),
        ("ver_cut 2-5 1.2.3", "2.3"),
        ("ver_cut 4 1.2.3", ""),
        ("ver_cut 0 1.2.3", ""),
        ("ver_cut 4- 1.2.3", ""),
        ("ver_rs 1 - 1.2.3", "1-2.3"),
        ("ver_rs 2 - 1.2.3", "1.2-3"),
        ("ver_rs 1-2 - 1.2.3.4", "1-2-3.4"),
        ("ver_rs 2- - 1.2.3.4", "1.2-3-4"),
        ("ver_rs 2 . 1.2-3", "1.2.3"),
        ("ver_rs 3 . 1.2.3a", "1.2.3.a"),
        ("ver_rs 2-3 - 1.2_alpha4", "1.2-alpha-4"),
        (r#"ver_rs 3 - 2 "" 1.2.3b_alpha4"#, "1.23-b_alpha4"),
        ("ver_rs 3-5 _ 4-6 - a1b2c3d4e5", "a1b_2-c-3-d4e5"),
        ("ver_rs 1 - .1.2.3", ".1-2.3"),
        ("ver_rs 0 - .1.2.3", "-1.2.3"),
        ("ver_rs 0 - 1.2.3", "1.2.3"),
        ("ver_rs 3 . 1.2.3", "1.2.3"),
        ("ver_rs 3- . 1.2.3", "1.2.3"),
        ("ver_rs 3-5 . 1.2.3", "1.2.3"),
    ]);
}

#[test]
fn version_comparison_matches_pms_edge_cases() {
    assert_status_cases(&[
        ("ver_test 6.0 -gt 5.0", "0"),
        ("ver_test 5.0 -gt 5", "0"),
        ("ver_test 1.0-r1 -gt 1.0-r0", "0"),
        ("ver_test 999999999999999999 -gt 999999999999999998", "0"),
        ("ver_test 1.0.0 -gt 1.0", "0"),
        ("ver_test 1.0.0 -gt 1.0b", "0"),
        ("ver_test 1b -gt 1", "0"),
        ("ver_test 1b_p1 -gt 1_p1", "0"),
        ("ver_test 1.1b -gt 1.1", "0"),
        ("ver_test 12.2.5 -gt 12.2b", "0"),
        ("ver_test 4.0 -lt 5.0", "0"),
        ("ver_test 5 -lt 5.0", "0"),
        ("ver_test 1.0_pre2 -lt 1.0_p2", "0"),
        ("ver_test 1.0_alpha2 -lt 1.0_p2", "0"),
        ("ver_test 1.0_alpha1 -lt 1.0_beta1", "0"),
        ("ver_test 1.0_beta3 -lt 1.0_rc3", "0"),
        (
            "ver_test 1.001000000000000001 -lt 1.001000000000000002",
            "0",
        ),
        ("ver_test 1.00100000000 -lt 1.001000000000000001", "0"),
        ("ver_test 999999999999999998 -lt 999999999999999999", "0"),
        ("ver_test 1.01 -lt 1.1", "0"),
        ("ver_test 1.0-r0 -lt 1.0-r1", "0"),
        ("ver_test 1.0 -lt 1.0-r1", "0"),
        ("ver_test 1.0 -lt 1.0.0", "0"),
        ("ver_test 1.0b -lt 1.0.0", "0"),
        ("ver_test 1_p1 -lt 1b_p1", "0"),
        ("ver_test 1 -lt 1b", "0"),
        ("ver_test 1.1 -lt 1.1b", "0"),
        ("ver_test 12.2b -lt 12.2.5", "0"),
        ("ver_test 4.0 -eq 4.0", "0"),
        ("ver_test 1.0 -eq 1.0", "0"),
        ("ver_test 1.0-r0 -eq 1.0", "0"),
        ("ver_test 1.0 -eq 1.0-r0", "0"),
        ("ver_test 1.0-r0 -eq 1.0-r0", "0"),
        ("ver_test 1.0-r1 -eq 1.0-r1", "0"),
        ("ver_test 1 -eq 2", "1"),
        ("ver_test 1.0_alpha -eq 1.0_pre", "1"),
        ("ver_test 1.0_beta -eq 1.0_alpha", "1"),
        ("ver_test 1 -eq 0.0", "1"),
        ("ver_test 1.0-r0 -eq 1.0-r1", "1"),
        ("ver_test 1.0-r1 -eq 1.0-r0", "1"),
        ("ver_test 1.0 -eq 1.0-r1", "1"),
        ("ver_test 1.0-r1 -eq 1.0", "1"),
        ("ver_test 1.0 -eq 1.0.0", "1"),
        ("ver_test 1_p1 -eq 1b_p1", "1"),
        ("ver_test 1b -eq 1", "1"),
        ("ver_test 1.1b -eq 1.1", "1"),
        ("ver_test 12.2b -eq 12.2", "1"),
        ("ver_test 1.0_alpha -gt 1_alpha", "0"),
        ("ver_test 1.0_alpha -gt 1", "0"),
        ("ver_test 1.0_alpha -lt 1.0", "0"),
        ("ver_test 1.2.0.0_alpha7-r4 -gt 1.2_alpha7-r4", "0"),
        ("ver_test 0001 -eq 1", "0"),
        ("ver_test 01 -eq 001", "0"),
        ("ver_test 0001.1 -eq 1.1", "0"),
        ("ver_test 01.01 -eq 1.01", "0"),
        ("ver_test 1.010 -eq 1.01", "0"),
        ("ver_test 1.00 -eq 1.0", "0"),
        ("ver_test 1.0100 -eq 1.010", "0"),
        ("ver_test 1-r00 -eq 1-r0", "0"),
        ("ver_test 0_rc99 -lt 0", "0"),
        ("ver_test 011 -eq 11", "0"),
        ("ver_test 019 -eq 19", "0"),
        ("ver_test 1.2 -eq 001.2", "0"),
        ("ver_test 1.2 -gt 1.02", "0"),
        ("ver_test 1.2a -lt 1.2b", "0"),
        ("ver_test 1.2_pre1 -gt 1.2_pre1_beta2", "0"),
        ("ver_test 1.2_pre1 -lt 1.2_pre1_p2", "0"),
        ("ver_test 1.00 -lt 1.0.0", "0"),
        ("ver_test 1.010 -eq 1.01", "0"),
        ("ver_test 1.01 -lt 1.1", "0"),
        ("ver_test 1.2_pre08-r09 -eq 1.2_pre8-r9", "0"),
        ("ver_test 0 -lt 576460752303423488", "0"),
        ("ver_test 0 -lt 9223372036854775808", "0"),
        ("ver_test 1 -ne 2", "0"),
        ("ver_test 1 -le 1", "0"),
        ("ver_test 2 -ge 1", "0"),
    ]);
}

#[test]
fn version_helpers_reject_invalid_ranges_operators_and_versions() {
    for command in [
        "ver_cut foo 1.2.3",
        "ver_rs -3 _ a1b2c3d4e5",
        "ver_rs 5-3 _ a1b2c3d4e5",
        "ver_test 1",
        "ver_test 1 -lt 2 3",
        "ver_test -lt 1 2",
        r#"ver_test 1 "<" 2"#,
        "ver_test 1 lt 2",
        "ver_test 1 -foo 2",
        r#"ver_test "" -ne 1"#,
        "ver_test 1. -ne 1",
        "ver_test 1ab -ne 1",
        "ver_test b -ne 1",
        "ver_test 1-r1_pre -ne 1",
        "ver_test 1-pre1 -ne 1",
        "ver_test 1_foo -ne 1",
        "ver_test 1_pre1.1 -ne 1",
        "ver_test 1-r1.0 -ne 1",
        "ver_test cvs.9999 -ne 9999",
    ] {
        let output = run_helpers("7", command);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{command}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn version_helpers_are_eapi7_gated_and_use_pv_pvr_defaults() {
    let unavailable = run_helpers(
        "6",
        "declare -F ver_cut >/dev/null 2>&1; printf '%s\\n' \"$?\"",
    );
    assert_eq!(unavailable.stdout, b"1\n");

    let defaults = run_helpers(
        "7",
        "PV=1.2.3; PVR=2.0-r1; ver_cut 2-; ver_rs 1 -; ver_test -eq 2.0-r1; printf '%s\\n' \"$?\"",
    );
    assert!(defaults.status.success());
    assert_eq!(defaults.stdout, b"2.3\n1-2.3\n0\n");
}

/// phase-helpers.sh:6-14 and :39-85: EAPIs 0-6 (eapi.sh
/// ___eapi_has_DESTTREE_INSDESTTREE) export DESTTREE and INSDESTTREE, which
/// into/insinto keep in step and the helper programs read back
/// (ebuild-helpers/dobin:16-22, doins:21-27); later EAPIs die when an
/// ebuild exports either. domo follows into only in EAPIs 0-6
/// (ebuild-helpers/domo:30-33, ___eapi_domo_respects_into).
#[test]
fn destination_trees_follow_the_eapi() {
    let image = tempfile::tempdir().unwrap();
    let run = |eapi: &str, body: &str| {
        let output = run_helpers(
            eapi,
            &format!(
                "PN=tool\n__DIVERGE_ED={}\ncd {}\necho x > b\necho m > a.mo\n{body}",
                image.path().join(eapi).display(),
                image.path().display()
            ),
        );
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    };
    let installed = |eapi: &str, path: &str| image.path().join(eapi).join(path).is_file();

    let (ok, stdout) = run(
        "6",
        "printf '%s|%s\\n' \"${DESTTREE}\" \"${INSDESTTREE-unset}\"\n\
         into /opt; insinto /etc\nprintf '%s|%s\\n' \"${DESTTREE}\" \"${INSDESTTREE}\"\n\
         dobin b; domo a.mo\nDESTTREE=/usr/local; dosbin b\nINSDESTTREE=/var; doins b",
    );
    assert!(ok);
    assert_eq!(stdout, "/usr|\n/opt|/etc\n");
    assert!(installed("6", "opt/bin/b"));
    assert!(installed("6", "opt/share/locale/a/LC_MESSAGES/tool.mo"));
    assert!(installed("6", "usr/local/sbin/b"));
    assert!(installed("6", "var/b"));

    let (ok, stdout) = run(
        "8",
        "printf '%s\\n' \"${DESTTREE-unset}\"\ninto /opt\ndomo a.mo\nDESTTREE=/x; dobin b",
    );
    assert!(ok);
    assert_eq!(stdout, "unset\n");
    assert!(installed("8", "usr/share/locale/a/LC_MESSAGES/tool.mo"));
    assert!(installed("8", "opt/bin/b"));
    let (ok, _) = run("8", "export DESTTREE=/x; dobin b");
    assert!(!ok);
}
