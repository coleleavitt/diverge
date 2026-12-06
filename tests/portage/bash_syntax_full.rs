//! Bounded Bash syntax parity derived from
//! `research/portage/lib/portage/tests/lint/test_bash_syntax.py`.

#![cfg(unix)]

use std::fs::File;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use diverge::executor::ebuild_sh::{
    BashSyntaxError,
    MAX_BASH_SYNTAX_DIAGNOSTIC_BYTES,
    MAX_BASH_SYNTAX_SOURCE_BYTES,
    validate_bash_syntax,
};

const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

fn bash() -> PathBuf {
    ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .expect("bash is required for Portage parity tests")
}

fn executable(path: &Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn ebuild_eclass_and_helper_bash_constructs_are_valid() {
    let root = tempfile::tempdir().unwrap();
    let cases = [
        (
            "pkg.ebuild",
            r#"EAPI=8
src_compile() {
	local -a flags=( -O2 -pipe )
	[[ ${PV} == [0-9]* ]] && emake "CFLAGS=${flags[*]}"
}
"#,
        ),
        (
            "example.eclass",
            r#"EXPORT_FUNCTIONS src_prepare
example_src_prepare() {
	local item
	for item in "${PATCHES[@]}"; do
		[[ -f ${item} ]] || die "missing patch: ${item}"
	done
}
"#,
        ),
        (
            "helper.sh",
            r#"#!/usr/bin/env bash
set -o pipefail
case ${1-} in
	start|stop) printf '%s\n' "$1" ;;
	*) exit 2 ;;
esac
"#,
        ),
    ];

    for (name, source) in cases {
        std::fs::write(root.path().join(name), source).unwrap();
        validate_bash_syntax(bash(), root.path(), name, CHECK_TIMEOUT).unwrap();
    }
}

#[test]
fn malformed_sources_return_bash_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let cases = [
        ("missing-fi.ebuild", "if [[ -n ${PV} ]]; then\n\techo ok\n"),
        ("array.eclass", "values=( one two\n"),
        ("case-helper", "case ${1-} in\nstart) : ;;\n"),
    ];

    for (name, source) in cases {
        std::fs::write(root.path().join(name), source).unwrap();
        let error = validate_bash_syntax(bash(), root.path(), name, CHECK_TIMEOUT).unwrap_err();
        match error {
            BashSyntaxError::InvalidSyntax {
                path,
                status,
                diagnostics,
            } => {
                assert_eq!(path.file_name().unwrap(), name);
                assert!(status.is_some_and(|status| status != 0));
                assert!(
                    diagnostics.contains(name)
                        && (diagnostics.contains("syntax") || diagnostics.contains("unexpected")),
                    "{diagnostics}"
                );
            }
            error => panic!("unexpected error for {name}: {error}"),
        }
    }
}

#[test]
fn argv_is_fixed_and_a_hostile_source_name_is_not_evaluated() {
    let root = tempfile::tempdir().unwrap();
    let fake_bash = root.path().join("fake-bash");
    executable(
        &fake_bash,
        "#!/bin/sh\n: > \"${0}.args\"\nfor arg do printf '%s\\n' \"$arg\" >> \"${0}.args\"; done\n",
    );
    let source_name = "pkg;touch injected;$(touch injected-2).ebuild";
    let source = root.path().join(source_name);
    std::fs::write(&source, "src_compile() { :; }\n").unwrap();

    validate_bash_syntax(&fake_bash, root.path(), source_name, CHECK_TIMEOUT).unwrap();

    let canonical_source = std::fs::canonicalize(&source).unwrap();
    let arguments = std::fs::read_to_string(format!("{}.args", fake_bash.display())).unwrap();
    assert_eq!(
        arguments.lines().collect::<Vec<_>>(),
        [
            "--noprofile",
            "--norc",
            "-n",
            "--",
            canonical_source.to_str().unwrap(),
        ]
    );
    assert!(!root.path().join("injected").exists());
    assert!(!root.path().join("injected-2").exists());
}

#[test]
fn paths_must_be_root_contained_regular_and_bounded() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let valid = root.path().join("valid.ebuild");
    let external = outside.path().join("outside.ebuild");
    std::fs::write(&valid, ":\n").unwrap();
    std::fs::write(&external, ":\n").unwrap();

    let error = validate_bash_syntax(bash(), root.path(), &external, CHECK_TIMEOUT).unwrap_err();
    assert!(matches!(
        error,
        BashSyntaxError::InvalidPath {
            reason: "source escapes the validation root",
            ..
        }
    ));

    symlink(&valid, root.path().join("source-link")).unwrap();
    let error =
        validate_bash_syntax(bash(), root.path(), "source-link", CHECK_TIMEOUT).unwrap_err();
    assert!(matches!(
        error,
        BashSyntaxError::InvalidPath {
            reason: "source is not a regular file",
            ..
        }
    ));

    symlink(outside.path(), root.path().join("parent-link")).unwrap();
    let error = validate_bash_syntax(
        bash(),
        root.path(),
        "parent-link/outside.ebuild",
        CHECK_TIMEOUT,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        BashSyntaxError::InvalidPath {
            reason: "source escapes the validation root",
            ..
        }
    ));

    std::fs::create_dir(root.path().join("directory")).unwrap();
    let error = validate_bash_syntax(bash(), root.path(), "directory", CHECK_TIMEOUT).unwrap_err();
    assert!(matches!(error, BashSyntaxError::InvalidPath { .. }));

    let oversized = root.path().join("oversized.ebuild");
    File::create(&oversized)
        .unwrap()
        .set_len(MAX_BASH_SYNTAX_SOURCE_BYTES + 1)
        .unwrap();
    let error =
        validate_bash_syntax(bash(), root.path(), "oversized.ebuild", CHECK_TIMEOUT).unwrap_err();
    assert!(matches!(error, BashSyntaxError::SourceTooLarge { .. }));

    assert!(matches!(
        validate_bash_syntax(bash(), &valid, &valid, CHECK_TIMEOUT).unwrap_err(),
        BashSyntaxError::InvalidPath {
            reason: "validation root is not a directory",
            ..
        }
    ));
    assert!(matches!(
        validate_bash_syntax(bash(), root.path(), &valid, Duration::ZERO).unwrap_err(),
        BashSyntaxError::InvalidTimeout
    ));
}

#[test]
fn timeout_kills_the_validator_and_diagnostics_are_truncated() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source.ebuild");
    std::fs::write(&source, ":\n").unwrap();

    let sleeping_bash = root.path().join("sleeping-bash");
    executable(&sleeping_bash, "#!/bin/sh\n/bin/sleep 10\n");
    let started = Instant::now();
    let error = validate_bash_syntax(
        &sleeping_bash,
        root.path(),
        "source.ebuild",
        Duration::from_millis(30),
    )
    .unwrap_err();
    assert!(matches!(error, BashSyntaxError::TimedOut { .. }));
    // Well under the fake bash's 10 s sleep: the validator killed it. Loose
    // enough for a loaded machine.
    assert!(started.elapsed() < Duration::from_secs(8));

    let noisy_bash = root.path().join("noisy-bash");
    executable(&noisy_bash, "#!/bin/sh\nprintf '%070000d' 0 >&2\nexit 2\n");
    let error =
        validate_bash_syntax(&noisy_bash, root.path(), "source.ebuild", CHECK_TIMEOUT).unwrap_err();
    match error {
        BashSyntaxError::InvalidSyntax { diagnostics, .. } => {
            assert!(diagnostics.ends_with("[diagnostics truncated at 65536 bytes]"));
            assert!(diagnostics.len() <= MAX_BASH_SYNTAX_DIAGNOSTIC_BYTES + 64);
        }
        error => panic!("unexpected noisy validator error: {error}"),
    }
}
