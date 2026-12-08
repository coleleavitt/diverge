//! Sandboxed real-Bash repository metadata evaluation.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use diverge::repository::{MetadataBackend, Repository, regen_md5_cache_with_backend};

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn repository(ebuild: &str, eclasses: &[(&str, &str)]) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    write(&root.path().join("profiles/repo_name"), "sandbox-test\n");
    write(&root.path().join("app-misc/demo/demo-1.ebuild"), ebuild);
    for (name, source) in eclasses {
        write(
            &root.path().join("eclass").join(format!("{name}.eclass")),
            source,
        );
    }
    root
}

fn cache_fields(root: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(root.join("metadata/md5-cache/app-misc/demo-1"))
        .unwrap()
        .lines()
        .map(|line| {
            let (key, value) = line.split_once('=').unwrap();
            (key.to_string(), value.to_string())
        })
        .collect()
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

#[test]
fn real_bash_records_no_slot_for_an_ebuild_without_one() {
    if !sandbox_supported() {
        return;
    }
    let root = repository("EAPI=8\nKEYWORDS=amd64\n", &[]);
    regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap();
    assert_eq!(cache_fields(root.path()).get("SLOT"), None);
}

#[test]
fn real_bash_lists_associative_arrays_in_hash_order() {
    // The bounded evaluator leaves these listings to Bash, whose order
    // (here ru before en) is what Portage's depend phase records.
    if !sandbox_supported() {
        return;
    }
    let root = repository(
        "EAPI=8\ndeclare -A VOICES=( [en]=a [ru]=b )\nIUSE=\"${!VOICES[@]}\"\nLICENSE=\"${VOICES[*]}\"\n",
        &[],
    );
    regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap();
    let fields = cache_fields(root.path());
    assert_eq!(fields["IUSE"], "ru en");
    assert_eq!(fields["LICENSE"], "b a");
}

#[test]
fn real_bash_lists_each_eclass_in_inherited_once_it_is_sourced() {
    if !sandbox_supported() {
        return;
    }
    let root = repository(
        "EAPI=8\ninherit first second\n",
        &[
            ("first", "IUSE=first\n"),
            (
                "second",
                "has first ${INHERITED} || die 'first is not inherited'\nif has second ${INHERITED}; then IUSE=too-early; fi\n",
            ),
        ],
    );
    regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap();
    let fields = cache_fields(root.path());
    assert_eq!(fields["IUSE"], "first");
    assert_eq!(fields["INHERIT"], "first second");
}

#[test]
fn real_bash_matches_partly_quoted_patterns() {
    if !sandbox_supported() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    write(&root.path().join("profiles/repo_name"), "sandbox-test\n");
    write(
        &root.path().join("app-misc/demo/demo-9999.ebuild"),
        "EAPI=8\nif [[ \"${PV}\" == \"9999\"* ]]; then PROPERTIES=live; fi\nif [[ ${PV} == \"99*\" ]]; then RESTRICT=never; fi\n",
    );
    regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap();
    let cache =
        fs::read_to_string(root.path().join("metadata/md5-cache/app-misc/demo-9999")).unwrap();
    assert!(cache.contains("PROPERTIES=live\n"), "{cache}");
    assert!(!cache.contains("RESTRICT="), "{cache}");
}

#[test]
fn real_bash_handles_full_global_eclass_syntax() {
    if !sandbox_supported() {
        return;
    }
    let eclass = r#"
inherit nested
complex_src_prepare() { :; }
EXPORT_FUNCTIONS src_prepare

pipeline_value=$(printf '%s' pipeline | tr '[:lower:]' '[:upper:]')
subshell_value=$( ( printf '%s' subshell ) )
heredoc_value=$(cat <<'EOF'
heredoc value
EOF
)
DESCRIPTION="${pipeline_value} ${subshell_value} ${heredoc_value}"
DEPEND=$(printf '%s\n' 'dev-libs/lib-one' | sed 's/lib-one/lib-two/')
RDEPEND=${DEPEND}
"#;
    let nested = "IUSE='nested-feature'\n";
    let root = repository(
        r#"EAPI=8
inherit complex
printf 'global output is not protocol data\n'
SLOT=2/3
KEYWORDS="~amd64"
RDEPEND="${DEPEND} app-misc/runtime"
HOMEPAGE=$'https://one.invalid/\nhttps://two.invalid/?q=a=b'
src_compile() { :; }
"#,
        &[("complex", eclass), ("nested", nested)],
    );

    assert!(
        regen_md5_cache_with_backend(root.path(), MetadataBackend::Bounded).is_err(),
        "the bounded evaluator must remain a distinct shell subset"
    );
    assert_eq!(
        regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap(),
        1
    );

    let fields = cache_fields(root.path());
    assert_eq!(
        fields.get("DESCRIPTION").map(String::as_str),
        Some("PIPELINE subshell heredoc value")
    );
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/lib-two")
    );
    assert_eq!(
        fields.get("RDEPEND").map(String::as_str),
        Some("app-misc/runtime dev-libs/lib-two")
    );
    assert_eq!(
        fields.get("HOMEPAGE").map(String::as_str),
        Some("https://one.invalid/ https://two.invalid/?q=a=b")
    );
    assert_eq!(
        fields.get("DEFINED_PHASES").map(String::as_str),
        Some("compile prepare")
    );
    assert_eq!(fields.get("INHERIT").map(String::as_str), Some("complex"));
    assert!(
        fields
            .get("_eclasses_")
            .is_some_and(|value| { value.contains("complex\t") && value.contains("nested\t") })
    );
    assert_eq!(
        fields.get("IUSE").map(String::as_str),
        Some("nested-feature")
    );

    fs::remove_dir_all(root.path().join("metadata/md5-cache")).unwrap();
    let loaded =
        Repository::load_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap();
    assert_eq!(
        loaded
            .db
            .metadata("app-misc/demo-1")
            .and_then(|metadata| metadata.raw("DEPEND")),
        Some("dev-libs/lib-two")
    );
}

#[test]
fn real_bash_allows_ebuilds_to_override_s() {
    if !sandbox_supported() {
        return;
    }
    let root = repository(
        r#"EAPI=8
S="${WORKDIR}/custom-source"
KEYWORDS="~amd64"
SLOT=0
"#,
        &[],
    );

    let loaded =
        Repository::load_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap();
    let metadata = loaded.db.metadata("app-misc/demo-1").unwrap();

    assert_eq!(metadata.keywords, ["~amd64"]);
}

#[test]
fn host_writes_and_loopback_network_are_contained() {
    if !sandbox_supported() {
        return;
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let outside = tempfile::tempdir().unwrap();
    let outside_marker = outside.path().join("host-marker");
    // The repository is mounted read-only at its own path.
    let ebuild = format!(
        r#"EAPI=8
{{ printf escaped > "${{EBUILD%/app-misc/*}}/repository-marker"; }} 2>/dev/null || :
{{ printf escaped > /root-marker; }} 2>/dev/null || :
{{ printf escaped > '{}'; }} 2>/dev/null || :
printf private > /tmp/private-marker
if exec 9<>/dev/tcp/127.0.0.1/{port}; then
    DESCRIPTION=connected
else
    DESCRIPTION=contained
fi
[[ -f /tmp/private-marker ]] || DESCRIPTION=missing-private-tmp
"#,
        outside_marker.display()
    );
    let root = repository(&ebuild, &[]);

    regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap();

    assert_eq!(
        cache_fields(root.path())
            .get("DESCRIPTION")
            .map(String::as_str),
        Some("contained")
    );
    assert!(!root.path().join("repository-marker").exists());
    assert!(!outside_marker.exists());
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
}

#[test]
fn a_depend_phase_longer_than_a_few_seconds_completes() {
    // Portage has no time limit on the depend phase; a large go-module
    // ebuild (inode64 app-admin/filebeat) takes several seconds on a loaded
    // machine and must not be dropped for it.
    if !sandbox_supported() {
        return;
    }
    let root = repository(
        "EAPI=8\nSECONDS=0\nwhile (( SECONDS < 6 )); do :; done\nDESCRIPTION=slow\n",
        &[],
    );
    regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap();
    assert_eq!(cache_fields(root.path())["DESCRIPTION"], "slow");
}

#[test]
fn fork_storm_is_killed_by_the_sandbox_deadline() {
    if !sandbox_supported() {
        return;
    }
    let root = repository(
        r#"EAPI=8
for ((i=0; i<128; i++)); do
    ( while :; do :; done ) &
done
DESCRIPTION=unreachable
"#,
        &[],
    );
    let started = Instant::now();

    let error = regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash)
        .unwrap_err()
        .to_string();

    // 30 s of CPU per process (RLIMIT_CPU), with the 60 s wall-clock
    // backstop for processes that wait instead of computing.
    assert!(started.elapsed() < Duration::from_secs(70), "{error}");
    assert!(
        error.contains("exceeded")
            || error.contains("failed")
            || error.contains("Resource temporarily unavailable"),
        "{error}"
    );
    assert!(
        !root
            .path()
            .join("metadata/md5-cache/app-misc/demo-1")
            .exists()
    );
}

#[test]
fn process_output_and_returned_values_are_bounded() {
    if !sandbox_supported() {
        return;
    }
    let noisy = repository(
        "EAPI=8\nprintf '%17000000s' x\nDESCRIPTION=unreachable\n",
        &[],
    );
    let error = regen_md5_cache_with_backend(noisy.path(), MetadataBackend::SandboxedBash)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("output exceeds") || error.contains("exceeded"),
        "{error}"
    );

    let oversized = repository("EAPI=8\nprintf -v DESCRIPTION '%1100000s' x\n", &[]);
    let error = regen_md5_cache_with_backend(oversized.path(), MetadataBackend::SandboxedBash)
        .unwrap_err()
        .to_string();
    assert!(error.contains("metadata value too large"), "{error}");
}

#[test]
fn bash_failure_does_not_fall_back_to_the_bounded_evaluator() {
    if !sandbox_supported() {
        return;
    }
    let root = repository(
        "EAPI=8\nDESCRIPTION='bounded can evaluate this'\nfalse\n",
        &[],
    );
    assert_eq!(
        regen_md5_cache_with_backend(root.path(), MetadataBackend::Bounded).unwrap(),
        1
    );
    fs::remove_dir_all(root.path().join("metadata/md5-cache")).unwrap();

    let error = regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash)
        .unwrap_err()
        .to_string();

    // ebuild.sh: `source "${EBUILD}" || die "error sourcing ebuild"`.
    assert!(error.contains("error sourcing ebuild"), "{error}");
    assert!(
        !root
            .path()
            .join("metadata/md5-cache/app-misc/demo-1")
            .exists()
    );
}

// bash refuses to assign a readonly variable ("NAME: readonly variable")
// and discards the rest of the command; the bounded evaluator does not model
// that, so it hands such an ebuild to the Bash backend instead of reading the
// assignment as if it had worked. A readonly variable left alone is fine.
#[test]
fn bounded_evaluator_leaves_readonly_writes_to_bash() {
    let assigned = repository("EAPI=8\nreadonly FLAVOR=a\nFLAVOR=b\nSLOT=0\n", &[]);
    let error = regen_md5_cache_with_backend(assigned.path(), MetadataBackend::Bounded)
        .unwrap_err()
        .to_string();
    assert!(error.contains("readonly variable 'FLAVOR'"), "{error}");

    let kept = repository(
        "EAPI=8\nreadonly FLAVOR=a\nDESCRIPTION=${FLAVOR}\nSLOT=0\n",
        &[],
    );
    assert_eq!(
        regen_md5_cache_with_backend(kept.path(), MetadataBackend::Bounded).unwrap(),
        1
    );
    assert_eq!(
        cache_fields(kept.path())
            .get("DESCRIPTION")
            .map(String::as_str),
        Some("a")
    );
}

// porttree.py async_aux_get: an ebuild whose metadata phase fails is kept as
// a known cpv (aux_get raises PortageKeyError for it), so a best-effort load
// lists it as corrupt with the depend phase's stderr, and no query sees it.
#[test]
fn a_failed_depend_phase_keeps_the_ebuild_as_corrupt() {
    if !sandbox_supported() {
        return;
    }
    let root = repository("EAPI=8\nSLOT=0\ndie \"no metadata here\"\n", &[]);
    let loaded = Repository::load_best_effort(
        root.path(),
        diverge::dbapi::RootRole::Running,
        0,
        Path::new("/var/tmp"),
        None,
        None,
    )
    .unwrap();
    assert!(loaded.db.metadata("app-misc/demo-1").is_none());
    assert!(loaded.db.match_str("app-misc/demo").unwrap().is_empty());
    let (identity, corrupt) = loaded
        .db
        .corrupt_ebuild("app-misc/demo-1", Some("sandbox-test"))
        .unwrap();
    assert_eq!(identity.cpv, "app-misc/demo-1");
    let output = &corrupt.depend_phase_output;
    assert!(
        output.starts_with(
            "\nMessages for package app-misc/demo-1::sandbox-test:\n \
             * ERROR: app-misc/demo-1::sandbox-test failed (depend phase):\n \
             *   no metadata here\n"
        ),
        "{output}"
    );
    assert!(
        output.ends_with(" * S: '/var/tmp/portage/app-misc/demo-1/work/demo-1'\n"),
        "{output}"
    );
}

// isolated-functions.sh sources bin/version-functions.sh for every EAPI that
// eapi.sh's ___eapi_has_version_functions accepts (not 0-6), so ebuilds and
// eclasses can compute SLOT, dependencies and SRC_URI with ver_cut, ver_rs
// and ver_test.
#[test]
fn real_bash_defines_the_eapi7_version_functions() {
    if !sandbox_supported() {
        return;
    }
    let ebuild = r#"EAPI=8
SLOT="$(ver_cut 1-2 8.4.12_p1)"
DESCRIPTION="$(ver_rs 1- - 1.2.3) $(ver_cut 4 1.2.3_alpha4)"
if ver_test 1.90.0 -ge 1.88; then RDEPEND="dev-lang/rust:1.90"; fi
KEYWORDS="amd64"
"#;
    let root = repository(ebuild, &[]);
    regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash).unwrap();
    let fields = cache_fields(root.path());
    assert_eq!(fields["SLOT"], "8.4");
    assert_eq!(fields["DESCRIPTION"], "1-2-3 alpha");
    assert_eq!(fields["RDEPEND"], "dev-lang/rust:1.90");

    // EAPI 6 has no version functions: the call fails, so SLOT stays unset.
    let root = repository("EAPI=6\nSLOT=\"$(ver_cut 1 2.3)\"\nKEYWORDS=amd64\n", &[]);
    let _ = regen_md5_cache_with_backend(root.path(), MetadataBackend::SandboxedBash);
    let entry = fs::read_to_string(root.path().join("metadata/md5-cache/app-misc/demo-1"))
        .unwrap_or_default();
    assert!(!entry.contains("SLOT=2"), "{entry}");
}
