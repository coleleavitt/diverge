//! Eclass-aware metadata regeneration parity.
//!
//! References:
//! - `research/portage/lib/portage/tests/dbapi/test_auxdb.py`
//! - `research/portage/lib/portage/tests/dbapi/test_portdb_cache.py`
//! - `research/portage/lib/portage/cache/flat_hash.py`
//! - `research/portage/lib/portage/cache/template.py`
//! - `research/portage/lib/portage/eclass_cache.py`
//! - `research/portage/lib/portage/repository/config.py`

use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use diverge::manifest::checksum_str;
use diverge::repository::{Repository, regen_md5_cache};

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, body).expect("write fixture");
}

fn cache_fields(path: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(path)
        .expect("read cache")
        .lines()
        .map(|line| {
            let (key, value) = line.split_once('=').expect("KEY=value cache line");
            (key.to_string(), value.to_string())
        })
        .collect()
}

fn fixture_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(&root.join("profiles/repo_name"), "test_repo\n");
    write(
        &root.join("eclass/bar.eclass"),
        r#"
DEPEND="dev-libs/bar"
BDEPEND="dev-build/bar"
LICENSE="BSD-2"
bar_src_prepare() { :; }
EXPORT_FUNCTIONS src_prepare
"#,
    );
    write(
        &root.join("eclass/foo.eclass"),
        r#"
inherit bar
IUSE="+feature"
DEPEND="dev-libs/foo"
RDEPEND="${DEPEND}"
"#,
    );
    write(
        &root.join("app-misc/demo/demo-1.ebuild"),
        r#"EAPI=8
inherit \
    "foo" # continuation, quoting, and comment are intentional
SLOT=0
KEYWORDS="amd64"
DEPEND="dev-libs/direct"
RDEPEND="dev-libs/runtime"
"#,
    );
    dir
}

#[test]
fn regen_resolves_nested_eclasses_and_writes_portage_provenance() {
    let dir = fixture_repo();
    assert_eq!(regen_md5_cache(dir.path()).expect("regen"), 1);

    let entry = dir.path().join("metadata/md5-cache/app-misc/demo-1");
    let fields = cache_fields(&entry);
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/direct dev-libs/bar dev-libs/foo")
    );
    assert_eq!(
        fields.get("RDEPEND").map(String::as_str),
        Some("dev-libs/runtime dev-libs/foo")
    );
    assert_eq!(
        fields.get("BDEPEND").map(String::as_str),
        Some("dev-build/bar")
    );
    assert_eq!(fields.get("LICENSE").map(String::as_str), Some("BSD-2"));
    assert_eq!(fields.get("IUSE").map(String::as_str), Some("+feature"));
    assert_eq!(
        fields.get("DEFINED_PHASES").map(String::as_str),
        Some("prepare")
    );
    assert_eq!(fields.get("INHERIT").map(String::as_str), Some("foo"));

    let ebuild = fs::read(dir.path().join("app-misc/demo/demo-1.ebuild")).unwrap();
    assert_eq!(
        fields.get("_md5_").map(String::as_str),
        checksum_str(&ebuild, "MD5").as_deref()
    );
    let provenance = fields.get("_eclasses_").expect("eclass provenance");
    for name in ["bar", "foo"] {
        let bytes = fs::read(dir.path().join(format!("eclass/{name}.eclass"))).unwrap();
        let md5 = checksum_str(&bytes, "MD5").unwrap();
        assert!(
            provenance
                .split('\t')
                .collect::<Vec<_>>()
                .windows(2)
                .any(|pair| pair == [name, md5.as_str()]),
            "missing {name} provenance in {provenance:?}"
        );
    }

    let repo = Repository::load(dir.path()).expect("load generated cache");
    assert_eq!(
        repo.db.aux_get("app-misc/demo-1", "INHERITED").as_deref(),
        Some("bar foo")
    );
    assert_eq!(
        repo.db
            .aux_get("app-misc/demo-1", "DEFINED_PHASES")
            .as_deref(),
        Some("prepare")
    );
}

#[test]
fn function_parser_ignores_parameter_expansion_braces() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/helper.eclass"),
        r#"
helper() {
    local directive subdname
    subdname=${directive/*%\(}
    subdname=${subdname/\)*}
}
IUSE="helper"
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit helper\nSLOT=0\nKEYWORDS=amd64\n",
    );

    let repository = Repository::load(dir.path()).expect("load repository");

    assert_eq!(
        repository.db.aux_get("app-misc/demo-1", "IUSE").as_deref(),
        Some("helper")
    );
}

#[test]
fn condition_evaluator_supports_lists_of_test_commands() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        r#"EAPI=8
icon=demo.png
if [[ -n ${icon} && ${icon} != /* ]] && [[ ${icon} == *.png || ${icon} == *.svg ]]; then
    IUSE=matched
fi
SLOT=0
KEYWORDS=amd64
"#,
    );

    let repository = Repository::load(dir.path()).expect("load repository");

    assert_eq!(
        repository.db.aux_get("app-misc/demo-1", "IUSE").as_deref(),
        Some("matched")
    );
}

#[test]
fn command_lists_continue_after_a_trailing_boolean_operator() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        r#"EAPI=8
[[ ${EAPI} == 9 ]] &&
    IUSE=wrong
[[ ${EAPI} == 8 ]] &&
    IUSE=matched
SLOT=0
KEYWORDS=amd64
"#,
    );

    let repository = Repository::load(dir.path()).expect("load repository");

    assert_eq!(
        repository.db.aux_get("app-misc/demo-1", "IUSE").as_deref(),
        Some("matched")
    );
}

#[test]
fn bounded_evaluator_exposes_its_bash_version() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        r#"EAPI=8
if [[ ${BASH_VERSINFO[0]} -ge 5 ]]; then
    IUSE=bash5
else
    IUSE=legacy
fi
SLOT=0
KEYWORDS=amd64
"#,
    );

    let repository = Repository::load(dir.path()).expect("load repository");

    assert_eq!(
        repository.db.aux_get("app-misc/demo-1", "IUSE").as_deref(),
        Some("bash5")
    );
}

#[test]
fn metadata_diagnostic_helpers_are_side_effect_free() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/helper.eclass"),
        r#"
set_globals()
{
    debug-print-function ${FUNCNAME} "$@"
    einfo "metadata"
    IUSE=helper
}
set_globals
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit helper\nSLOT=0\nKEYWORDS=amd64\n",
    );

    let repository = Repository::load(dir.path()).expect("load repository");

    assert_eq!(
        repository.db.aux_get("app-misc/demo-1", "IUSE").as_deref(),
        Some("helper")
    );
}

#[test]
fn negative_array_indices_are_relative_to_the_maximum_index() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        r#"EAPI=8
slots=( 18 19 20 )
latest=${slots[-1]}
unset 'slots[-1]'
IUSE="llvm_slot_${latest} fallback_slot_${slots[-1]}"
SLOT=0
KEYWORDS=amd64
"#,
    );

    let repository = Repository::load(dir.path()).expect("load repository");

    assert_eq!(
        repository.db.aux_get("app-misc/demo-1", "IUSE").as_deref(),
        Some("llvm_slot_20 fallback_slot_19")
    );
}

#[test]
fn local_array_assignments_expand_and_restore_function_scope() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        r#"EAPI=8
stable=( 18 19 )
collect_slots() {
    local slots=( "${stable[@]}" 20 )
    local joined=${slots[*]}
    IUSE=${joined// /,}
}
collect_slots
SLOT=0
KEYWORDS=amd64
"#,
    );

    let repository = Repository::load(dir.path()).expect("load repository");

    assert_eq!(
        repository.db.aux_get("app-misc/demo-1", "IUSE").as_deref(),
        Some("18,19,20")
    );
}

#[test]
fn changed_eclass_invalidates_loaded_metadata_and_regen_rewrites_cache() {
    let dir = fixture_repo();
    regen_md5_cache(dir.path()).expect("first regen");
    let entry = dir.path().join("metadata/md5-cache/app-misc/demo-1");
    let before = fs::read_to_string(&entry).unwrap();

    let bar = dir.path().join("eclass/bar.eclass");
    write(
        &bar,
        r#"
DEPEND="dev-libs/bar-v2"
BDEPEND="dev-build/bar"
LICENSE="BSD-2"
bar_src_prepare() { :; }
EXPORT_FUNCTIONS src_prepare
"#,
    );

    let loaded = Repository::load(dir.path()).expect("stale cache fallback");
    let depend = loaded
        .db
        .aux_get("app-misc/demo-1", "DEPEND")
        .expect("DEPEND");
    assert!(depend.contains("dev-libs/bar-v2"), "{depend}");
    assert!(!depend.split_whitespace().any(|atom| atom == "dev-libs/bar"));

    regen_md5_cache(dir.path()).expect("second regen");
    let after = fs::read_to_string(&entry).unwrap();
    assert_ne!(before, after);
    let fields = cache_fields(&entry);
    let bar_md5 = checksum_str(&fs::read(bar).unwrap(), "MD5").unwrap();
    assert!(
        fields
            .get("_eclasses_")
            .unwrap()
            .split('\t')
            .collect::<Vec<_>>()
            .windows(2)
            .any(|pair| pair == ["bar", bar_md5.as_str()])
    );
}

#[test]
fn inherit_cannot_escape_the_repository_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit ../../outside\n",
    );

    let error = regen_md5_cache(dir.path()).expect_err("unsafe inherit rejected");
    assert!(
        format!("{error}").contains("invalid eclass name"),
        "{error}"
    );
    assert!(!dir.path().join("metadata/md5-cache").exists());
}

#[test]
fn configured_eclass_overrides_follow_master_child_override_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let master = dir.path().join("master");
    let overlay = dir.path().join("overlay");
    let override_a = dir.path().join("override-a");
    let override_b = dir.path().join("override-b");
    write(&master.join("profiles/repo_name"), "master\n");
    write(&overlay.join("profiles/repo_name"), "overlay\n");
    write(&override_a.join("profiles/repo_name"), "override-a\n");
    write(&override_b.join("profiles/repo_name"), "override-b\n");
    write(
        &overlay.join("metadata/layout.conf"),
        "masters = master\neclass-overrides = override-a override-b\n",
    );
    write(
        &master.join("eclass/master-only.eclass"),
        "DEPEND='dev-libs/from-master'\n",
    );
    write(
        &master.join("eclass/child-wins.eclass"),
        "DEPEND='dev-libs/master-copy'\n",
    );
    write(
        &overlay.join("eclass/child-wins.eclass"),
        "DEPEND='dev-libs/overlay-copy'\n",
    );
    write(
        &master.join("eclass/shared.eclass"),
        "DEPEND='dev-libs/master-shared'\n",
    );
    write(
        &overlay.join("eclass/shared.eclass"),
        "DEPEND='dev-libs/overlay-shared'\n",
    );
    write(
        &override_a.join("eclass/shared.eclass"),
        "DEPEND='dev-libs/override-a'\n",
    );
    write(
        &override_b.join("eclass/shared.eclass"),
        "DEPEND='dev-libs/override-b'\n",
    );
    write(
        &overlay.join("app-misc/demo/demo-1.ebuild"),
        r#"EAPI=6
inherit master-only child-wins shared
DESCRIPTION="${PORTDIR}|${ECLASSDIR}"
"#,
    );

    regen_md5_cache(&overlay).expect("regen overlay");
    let fields = cache_fields(&overlay.join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/from-master dev-libs/overlay-copy dev-libs/override-b")
    );
    assert_eq!(
        fields.get("DESCRIPTION").map(String::as_str),
        Some(format!("{}|{}/eclass", master.display(), master.display()).as_str())
    );
    let provenance = fields.get("_eclasses_").expect("eclass provenance");
    let override_md5 = checksum_str(
        &fs::read(override_b.join("eclass/shared.eclass")).unwrap(),
        "MD5",
    )
    .unwrap();
    assert!(provenance.contains(&format!("shared\t{override_md5}")));
}

#[test]
fn eapi_controls_visible_variables_metadata_keys_and_valid_phases() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/gated.eclass"),
        r#"DESCRIPTION="${PORTDIR+portdir} ${ECLASSDIR+eclassdir} ${BROOT+broot} ${SYSROOT+sysroot}"
BDEPEND="dev-build/tool"
IDEPEND="app-admin/runtime-tool"
REQUIRED_USE="feature"
gated_src_prepare() { :; }
gated_pkg_pretend() { :; }
EXPORT_FUNCTIONS src_prepare pkg_pretend
"#,
    );
    for (version, eapi) in [("1", "1"), ("4", "4"), ("6", "6"), ("7", "7"), ("8", "8")] {
        write(
            &dir.path()
                .join(format!("app-misc/demo/demo-{version}.ebuild")),
            &format!("EAPI={eapi}\ninherit gated\nSLOT=0\n"),
        );
    }

    regen_md5_cache(dir.path()).expect("regen");
    let cache = |version: &str| {
        cache_fields(
            &dir.path()
                .join(format!("metadata/md5-cache/app-misc/demo-{version}")),
        )
    };

    let eapi1 = cache("1");
    assert_eq!(
        eapi1.get("DESCRIPTION").map(String::as_str),
        Some("portdir eclassdir")
    );
    assert_eq!(eapi1.get("DEFINED_PHASES").map(String::as_str), Some("-"));
    assert!(!eapi1.contains_key("BDEPEND"));
    assert!(!eapi1.contains_key("IDEPEND"));
    assert!(!eapi1.contains_key("REQUIRED_USE"));

    assert_eq!(
        cache("4").get("DEFINED_PHASES").map(String::as_str),
        Some("prepare pretend")
    );
    assert_eq!(
        cache("6").get("DESCRIPTION").map(String::as_str),
        Some("portdir eclassdir")
    );
    assert_eq!(
        cache("7").get("DESCRIPTION").map(String::as_str),
        Some("broot sysroot")
    );
    assert!(cache("7").contains_key("BDEPEND"));
    assert!(!cache("7").contains_key("IDEPEND"));
    assert!(cache("8").contains_key("IDEPEND"));
}

#[test]
fn export_functions_is_deferred_but_requires_the_prefixed_implementation() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/good.eclass"),
        "EXPORT_FUNCTIONS src_prepare\ngood_src_prepare() { :; }\n",
    );
    write(
        &dir.path().join("app-misc/good/good-1.ebuild"),
        "EAPI=8\ninherit good\n",
    );
    regen_md5_cache(dir.path()).expect("deferred export is valid");
    assert_eq!(
        cache_fields(&dir.path().join("metadata/md5-cache/app-misc/good-1"))
            .get("DEFINED_PHASES")
            .map(String::as_str),
        Some("prepare")
    );

    write(
        &dir.path().join("eclass/bad.eclass"),
        "EXPORT_FUNCTIONS src_compile\n",
    );
    write(
        &dir.path().join("app-misc/bad/bad-1.ebuild"),
        "EAPI=8\ninherit bad\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("missing export target rejected");
    assert!(
        format!("{error}").contains("bad_src_compile is not defined"),
        "{error}"
    );
}

#[test]
fn quoted_assignments_and_incremental_eclass_metadata_follow_shell_rules() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/quoted.eclass"),
        r#"DEPEND='dev-libs/first'
DEPEND+=" dev-libs/${PN}"
DESCRIPTION='literal ${PN} $(not-run) ${PN^^}'
HOMEPAGE="https://example.invalid/${PN}"
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        r#"EAPI=8
BASE='dev-libs/direct'
inherit quoted
DEPEND="${BASE}"
LICENSE='BSD-2'
LICENSE+=" MIT"
"#,
    );

    regen_md5_cache(dir.path()).expect("regen");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/direct dev-libs/first dev-libs/demo")
    );
    assert_eq!(
        fields.get("DESCRIPTION").map(String::as_str),
        Some("literal ${PN} $(not-run) ${PN^^}")
    );
    assert_eq!(
        fields.get("HOMEPAGE").map(String::as_str),
        Some("https://example.invalid/demo")
    );
    assert_eq!(fields.get("LICENSE").map(String::as_str), Some("BSD-2 MIT"));
}

#[test]
fn global_if_elif_else_and_case_select_metadata_without_running_commands() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/conditional.eclass"),
        r#"if [[ -z ${_CONDITIONAL_ECLASS} ]]; then
_CONDITIONAL_ECLASS=1
case ${EAPI} in
    8|9) ;;
    *) die "${ECLASS}: unsupported EAPI ${EAPI}" ;;
esac
if [[ ${PN} == demo-* && -z ${FALLBACK} ]]; then
    DESCRIPTION=if
elif [[ -n ${FALLBACK} ]]; then
    DESCRIPTION=elif
else
    DESCRIPTION=else
fi
case ${PV} in
    1.[0-9])
        DEPEND=dev-libs/one
        ;;
    2.*) DEPEND=dev-libs/two ;;
    *) DEPEND=dev-libs/other ;;
esac
if false; then
    touch "${FILESDIR}/must-not-exist"
fi
fi
"#,
    );
    for (package, version, before_inherit) in [
        ("demo-main", "1.2", ""),
        ("fallback", "2.4", "FALLBACK=1\n"),
        ("plain", "3", ""),
    ] {
        write(
            &dir.path()
                .join(format!("app-misc/{package}/{package}-{version}.ebuild")),
            &format!("EAPI=8\n{before_inherit}inherit conditional conditional\n"),
        );
    }

    regen_md5_cache(dir.path()).expect("regen conditional metadata");
    for (package, version, description, depend) in [
        ("demo-main", "1.2", "if", "dev-libs/one"),
        ("fallback", "2.4", "elif", "dev-libs/two"),
        ("plain", "3", "else", "dev-libs/other"),
    ] {
        let fields = cache_fields(
            &dir.path()
                .join(format!("metadata/md5-cache/app-misc/{package}-{version}")),
        );
        assert_eq!(
            fields.get("DESCRIPTION").map(String::as_str),
            Some(description)
        );
        assert_eq!(fields.get("DEPEND").map(String::as_str), Some(depend));
    }
    assert!(
        !dir.path()
            .join("app-misc/demo-main/files/must-not-exist")
            .exists()
    );
}

#[test]
fn common_scalar_parameter_trims_replacements_and_slices_are_evaluated() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/scalars.eclass"),
        r#"CORE=${PN#libretro-}
CORE=${CORE%-core}
ALL=${PN//-/_}
FIRST=${PN/libretro-/}
PREFIX=${PN/#libretro-/lr-}
SUFFIX=${PN/%-core/-engine}
MAJOR=${PV%%.*}
REST=${PV#*.}
LAST=${PV##*.}
SLICE=${PVR:0:3}
DESCRIPTION="${CORE}|${ALL}|${FIRST}|${PREFIX}|${SUFFIX}|${MAJOR}|${REST}|${LAST}|${SLICE}"
"#,
    );
    write(
        &dir.path()
            .join("app-misc/libretro-demo-core/libretro-demo-core-1.2.3.ebuild"),
        "EAPI=8\ninherit scalars\n",
    );

    regen_md5_cache(dir.path()).expect("regen scalar expansions");
    assert_eq!(
        cache_fields(
            &dir.path()
                .join("metadata/md5-cache/app-misc/libretro-demo-core-1.2.3")
        )
        .get("DESCRIPTION")
        .map(String::as_str),
        Some("demo|libretro_demo_core|demo-core|lr-demo-core|libretro-demo-engine|1|2.3|3|1.2")
    );
}

#[test]
fn for_loops_and_indexed_arrays_accumulate_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/array-loop.eclass"),
        r#"PARTS=( alpha "beta-gamma" )
PARTS+=( delta )
PARTS[3]=epsilon
for part in "${PARTS[@]}"; do
    IUSE+=" feature_${part}"
    DEPEND+=" dev-libs/${part}"
done
unset part
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit array-loop\n",
    );

    regen_md5_cache(dir.path()).expect("regen array loop metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("IUSE").map(String::as_str),
        Some("feature_alpha feature_beta-gamma feature_delta feature_epsilon")
    );
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/alpha dev-libs/beta-gamma dev-libs/delta dev-libs/epsilon")
    );
}

#[test]
fn while_loops_arithmetic_and_array_indices_accumulate_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/while-loop.eclass"),
        r#"PARTS=( zero one two )
i=0
total=0
while (( i < ${#PARTS[@]} )); do
    DEPEND+=" dev-libs/${PARTS[i]}"
    (( total += i ))
    (( i++ ))
done
SLOT=$((total + i))
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit while-loop\n",
    );

    regen_md5_cache(dir.path()).expect("regen arithmetic loop metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/zero dev-libs/one dev-libs/two")
    );
    assert_eq!(fields.get("SLOT").map(String::as_str), Some("6"));
}

#[test]
fn loop_break_and_continue_apply_to_the_innermost_loop() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/loop-control.eclass"),
        r#"for outer in first second; do
    for item in keep skip stop after; do
        case ${item} in
            skip) continue ;;
            stop) break ;;
        esac
        DEPEND+=" dev-libs/${outer}-${item}"
    done
done
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit loop-control\n",
    );

    regen_md5_cache(dir.path()).expect("regen loop control metadata");
    assert_eq!(
        cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"))
            .get("DEPEND")
            .map(String::as_str),
        Some("dev-libs/first-keep dev-libs/second-keep")
    );
}

#[test]
fn case_fallthrough_operators_follow_bash_clause_semantics() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/fallthrough.eclass"),
        r#"case ${PV} in
    1.*) LICENSE=MIT ;&
    never-matches) LICENSE+=" BSD-2" ;;
    *) LICENSE=bad ;;
esac
case ${PN} in
    demo) DESCRIPTION=first ;;&
    d*) DESCRIPTION+="-second" ;;
    *) DESCRIPTION=bad ;;
esac
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.2.ebuild"),
        "EAPI=8\ninherit fallthrough\n",
    );

    regen_md5_cache(dir.path()).expect("regen case fallthrough metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1.2"));
    assert_eq!(fields.get("LICENSE").map(String::as_str), Some("MIT BSD-2"));
    assert_eq!(
        fields.get("DESCRIPTION").map(String::as_str),
        Some("first-second")
    );
}

#[test]
fn indirect_and_default_parameter_expansions_select_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/indirect.eclass"),
        r#"HOMEPAGE=https://example.invalid/
metadata_key=HOMEPAGE
DESCRIPTION=${!metadata_key:-missing}
metadata_key=DOES_NOT_EXIST
SRC_URI=${!metadata_key-https://fallback.invalid/source.tar.xz}
META_ONE=one
META_TWO=two
LICENSE="${!META_*}"
: "${DEFAULT_DEP:=dev-libs/default}"
DEPEND=${DEFAULT_DEP}
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit indirect\n",
    );

    regen_md5_cache(dir.path()).expect("regen indirect metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("DESCRIPTION").map(String::as_str),
        Some("https://example.invalid/")
    );
    assert_eq!(
        fields.get("SRC_URI").map(String::as_str),
        Some("https://fallback.invalid/source.tar.xz")
    );
    assert_eq!(
        fields.get("LICENSE").map(String::as_str),
        Some("META_ONE META_TWO")
    );
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/default")
    );
}

#[test]
fn sourced_helpers_share_array_loop_and_arithmetic_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/sourced-loop.eclass"),
        "helper=helpers/metadata.sh\nsource ${helper}\n",
    );
    write(
        &dir.path().join("eclass/helpers/metadata.sh"),
        r#"DEPS=( alpha beta )
for dep in "${DEPS[@]}"; do
    BDEPEND+=" dev-build/${dep}"
done
count=0
while (( count < 2 )); do
    (( count += 1 ))
done
SLOT=${count}
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit sourced-loop\n",
    );

    regen_md5_cache(dir.path()).expect("regen sourced loop metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("BDEPEND").map(String::as_str),
        Some("dev-build/alpha dev-build/beta")
    );
    assert_eq!(fields.get("SLOT").map(String::as_str), Some("2"));
    assert!(
        fields
            .get("_sources_")
            .is_some_and(|sources| sources.contains("test_repo:helpers/metadata.sh\t"))
    );
}

#[test]
fn repository_local_helpers_are_sourced_and_part_of_cache_provenance() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/sourced.eclass"),
        ". helpers/base.sh\n",
    );
    write(
        &dir.path().join("eclass/helpers/base.sh"),
        "DEPEND=dev-libs/${PN#source-}\nsource nested.sh\n",
    );
    let nested = dir.path().join("eclass/helpers/nested.sh");
    write(
        &nested,
        "case ${PV} in\n1.*) HOMEPAGE=https://one.invalid/ ;;\n*) HOMEPAGE=https://other.invalid/ ;;\nesac\n",
    );
    write(
        &dir.path()
            .join("app-misc/source-demo/source-demo-1.2.ebuild"),
        "EAPI=8\ninherit sourced\n",
    );

    regen_md5_cache(dir.path()).expect("regen sourced metadata");
    let entry = dir
        .path()
        .join("metadata/md5-cache/app-misc/source-demo-1.2");
    let fields = cache_fields(&entry);
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/demo")
    );
    assert_eq!(
        fields.get("HOMEPAGE").map(String::as_str),
        Some("https://one.invalid/")
    );
    let sources = fields.get("_sources_").expect("helper provenance");
    assert!(sources.contains("test_repo:helpers/base.sh\t"), "{sources}");
    assert!(
        sources.contains("test_repo:helpers/nested.sh\t"),
        "{sources}"
    );

    write(
        &nested,
        "case ${PV} in\n1.*) HOMEPAGE=https://changed.invalid/ ;;\n*) HOMEPAGE=https://other.invalid/ ;;\nesac\n",
    );
    let repo = Repository::load(dir.path()).expect("changed helper invalidates cache");
    assert_eq!(
        repo.db
            .aux_get("app-misc/source-demo-1.2", "HOMEPAGE")
            .as_deref(),
        Some("https://changed.invalid/")
    );
}

#[test]
fn helper_source_paths_cycles_and_depth_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/cycle.eclass"),
        "source helpers/a.sh\n",
    );
    write(&dir.path().join("eclass/helpers/a.sh"), "source b.sh\n");
    write(&dir.path().join("eclass/helpers/b.sh"), "source a.sh\n");
    write(
        &dir.path().join("app-misc/cycle/cycle-1.ebuild"),
        "EAPI=8\ninherit cycle\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("helper cycle rejected");
    assert!(
        format!("{error}").contains("cyclic helper source"),
        "{error}"
    );

    fs::remove_dir_all(dir.path().join("app-misc/cycle")).unwrap();
    write(
        &dir.path().join("eclass/escape.eclass"),
        "source ../outside.sh\n",
    );
    write(&dir.path().join("outside.sh"), "DEPEND=dev-libs/unsafe\n");
    write(
        &dir.path().join("app-misc/escape/escape-1.ebuild"),
        "EAPI=8\ninherit escape\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("source escape rejected");
    assert!(
        format!("{error}").contains("outside an eclass directory"),
        "{error}"
    );

    fs::remove_dir_all(dir.path().join("app-misc/escape")).unwrap();
    write(
        &dir.path().join("eclass/deep-source.eclass"),
        "source helpers/depth0.sh\n",
    );
    for depth in 0..=64 {
        let body = if depth == 64 {
            "DEPEND=dev-libs/end\n".to_string()
        } else {
            format!("source depth{}.sh\n", depth + 1)
        };
        write(
            &dir.path().join(format!("eclass/helpers/depth{depth}.sh")),
            &body,
        );
    }
    write(
        &dir.path().join("app-misc/deep/deep-1.ebuild"),
        "EAPI=8\ninherit deep-source\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("deep source rejected");
    assert!(
        format!("{error}").contains("source depth exceeds 64"),
        "{error}"
    );
}

#[test]
fn eclass_mtime_change_invalidates_an_otherwise_matching_cache_entry() {
    let dir = fixture_repo();
    regen_md5_cache(dir.path()).expect("regen");
    let entry = dir.path().join("metadata/md5-cache/app-misc/demo-1");
    let stale = fs::read_to_string(&entry).unwrap().replace(
        "DEPEND=dev-libs/direct dev-libs/bar dev-libs/foo",
        "DEPEND=stale/cache",
    );
    fs::write(&entry, stale).expect("poison cache body");

    let eclass = dir.path().join("eclass/bar.eclass");
    File::options()
        .write(true)
        .open(&eclass)
        .unwrap()
        .set_times(FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(2)))
        .expect("touch eclass mtime");

    let loaded = Repository::load(dir.path()).expect("stale cache fallback");
    assert_eq!(
        loaded.db.aux_get("app-misc/demo-1", "DEPEND").as_deref(),
        Some("dev-libs/direct dev-libs/bar dev-libs/foo")
    );
}

#[test]
fn inheritance_cycles_report_the_full_chain() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(&dir.path().join("eclass/a.eclass"), "inherit b\n");
    write(&dir.path().join("eclass/b.eclass"), "inherit c\n");
    write(&dir.path().join("eclass/c.eclass"), "inherit a\n");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit a\n",
    );

    let error = regen_md5_cache(dir.path()).expect_err("cycle rejected");
    assert!(format!("{error}").contains("a -> b -> c -> a"), "{error}");
}

#[test]
fn unsupported_global_shell_constructs_fail_closed_without_execution() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\nDEPEND=\"$(printf dev-libs/unsafe)\"\n",
    );

    let error = regen_md5_cache(dir.path()).expect_err("substitution rejected");
    assert!(
        format!("{error}").contains("command substitution"),
        "{error}"
    );

    let marker = dir.path().join("must-not-exist");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        &format!(
            "EAPI=8\nif touch {}; then\nDEPEND=dev-libs/unsafe\nfi\n",
            marker.display()
        ),
    );
    let error = regen_md5_cache(dir.path()).expect_err("external condition rejected");
    assert!(
        format!("{error}").contains("unsupported condition command 'touch'"),
        "{error}"
    );
    assert!(!marker.exists());

    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\nDEPEND=dev-libs/unsafe printf ignored\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("scoped command rejected");
    assert!(
        format!("{error}").contains("command-scoped assignments"),
        "{error}"
    );
}

#[test]
fn unsupported_loop_forms_and_commands_fail_closed_without_execution() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let ebuild = dir.path().join("app-misc/demo/demo-1.ebuild");
    write(
        &ebuild,
        "EAPI=8\nfor ((i=0; i<2; i++)); do\nDEPEND+=dev-libs/unsafe\ndone\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("C-style loop rejected");
    assert!(
        format!("{error}").contains("only 'for name in words' loops are supported"),
        "{error}"
    );

    let marker = dir.path().join("must-not-exist");
    write(
        &ebuild,
        &format!(
            "EAPI=8\nfor item in one; do\ntouch {}\ndone\n",
            marker.display()
        ),
    );
    let error = regen_md5_cache(dir.path()).expect_err("loop command rejected");
    assert!(
        format!("{error}").contains("unsupported global shell statement 'touch"),
        "{error}"
    );
    assert!(!marker.exists());

    write(
        &ebuild,
        &format!("EAPI=8\nPARTS=( \"$(touch {})\" )\n", marker.display()),
    );
    let error = regen_md5_cache(dir.path()).expect_err("array substitution rejected");
    assert!(
        format!("{error}").contains("command substitution"),
        "{error}"
    );
    assert!(!marker.exists());

    write(
        &ebuild,
        &format!("EAPI=8\nPARTS=( <(touch {}) )\n", marker.display()),
    );
    let error = regen_md5_cache(dir.path()).expect_err("process substitution rejected");
    assert!(
        format!("{error}").contains("process substitution"),
        "{error}"
    );
    assert!(!marker.exists());

    write(&ebuild, "EAPI=8\neval 'DEPEND=dev-libs/unsafe'\n");
    let error = regen_md5_cache(dir.path()).expect_err("eval rejected");
    assert!(
        format!("{error}").contains("unsupported global shell statement 'eval"),
        "{error}"
    );

    write(
        &ebuild,
        "EAPI=8\nPARTS=( one two )\nDESCRIPTION=prefix${PARTS[@]}\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("embedded array expansion rejected");
    assert!(
        format!("{error}").contains("embedded array expansion is unsupported"),
        "{error}"
    );

    write(
        &ebuild,
        "EAPI=8\nPARTS=( one two )\nDESCRIPTION=${PARTS[@]:1}\n",
    );
    regen_md5_cache(dir.path()).expect("array-wide slice supported");
    assert_eq!(
        cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"))
            .get("DESCRIPTION")
            .map(String::as_str),
        Some("two")
    );
}

#[test]
fn top_level_command_lists_and_safe_redirects_follow_shell_status() {
    // Gentoo postgres.eclass probes declarations via &>/dev/null; apache-2.eclass
    // and php-ext-source-r3.eclass use top-level conditional assignment lists.
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/command-list.eclass"),
        r#"[[ ${PN} == demo ]] && DEPEND=dev-libs/matched
[[ -n ${DOES_NOT_EXIST} ]] && BDEPEND=bad || BDEPEND=dev-build/fallback
declare -p DEPEND &>/dev/null && RDEPEND=${DEPEND}
false && die skipped
true || die skipped
: > helpers/capture.tmp
"#,
    );
    fs::create_dir_all(dir.path().join("eclass/helpers")).unwrap();
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit command-list\n",
    );

    regen_md5_cache(dir.path()).expect("regen command-list metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/matched")
    );
    assert_eq!(
        fields.get("BDEPEND").map(String::as_str),
        Some("dev-build/fallback")
    );
    assert_eq!(
        fields.get("RDEPEND").map(String::as_str),
        Some("dev-libs/matched")
    );
}

#[test]
fn command_lists_redirects_and_subshell_neighbors_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let ebuild = dir.path().join("app-misc/demo/demo-1.ebuild");
    let marker = dir.path().join("must-not-exist");
    write(
        &ebuild,
        &format!("EAPI=8\nfalse && touch {}\n", marker.display()),
    );
    let error = regen_md5_cache(dir.path()).expect_err("skipped external command rejected");
    assert!(
        format!("{error}").contains("unsupported global shell statement 'touch"),
        "{error}"
    );
    assert!(!marker.exists());

    write(&ebuild, "EAPI=8\n: > ../../../outside\n");
    let error = regen_md5_cache(dir.path()).expect_err("outside redirect rejected");
    assert!(
        format!("{error}").contains("outside the repository root"),
        "{error}"
    );

    write(&ebuild, "EAPI=8\ntrue | false\n");
    let error = regen_md5_cache(dir.path()).expect_err("pipeline rejected");
    assert!(
        format!("{error}").contains("pipelines are unsupported"),
        "{error}"
    );

    write(&ebuild, "EAPI=8\n: < /dev/null\n");
    let error = regen_md5_cache(dir.path()).expect_err("input redirect rejected");
    assert!(
        format!("{error}").contains("unsupported redirection syntax"),
        "{error}"
    );

    write(&ebuild, "EAPI=8\n( DEPEND=dev-libs/unsafe )\n");
    let error = regen_md5_cache(dir.path()).expect_err("subshell rejected");
    assert!(
        format!("{error}").contains("unsupported global shell statement"),
        "{error}"
    );

    let command_list = std::iter::repeat_n("true", 4097)
        .collect::<Vec<_>>()
        .join(" && ");
    write(&ebuild, &format!("EAPI=8\n{command_list}\n"));
    let error = regen_md5_cache(dir.path()).expect_err("command-list clauses bounded");
    assert!(format!("{error}").contains("4096-clause limit"), "{error}");
}

#[test]
fn sourced_helper_arguments_scope_positional_and_special_parameters() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/arguments.eclass"),
        "source helpers/arguments.sh alpha 'beta-gamma'\n",
    );
    write(
        &dir.path().join("eclass/helpers/arguments.sh"),
        r#"SLOT=$#
DEPEND="dev-libs/${1} dev-libs/${2:-missing}"
for argument in "$@"; do
    IUSE+=" arg_${argument}"
done
for trailing in "${@:2}"; do
    BDEPEND+=" dev-build/${trailing}"
done
false || :
false || chain_status=$?
DESCRIPTION="${10:-fallback}|${chain_status}|$?"
source nested.sh
"#,
    );
    write(
        &dir.path().join("eclass/helpers/nested.sh"),
        "RDEPEND=dev-libs/${1}-${2}\n",
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit arguments\n",
    );

    regen_md5_cache(dir.path()).expect("regen sourced positional metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(fields.get("SLOT").map(String::as_str), Some("2"));
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/alpha dev-libs/beta-gamma")
    );
    assert_eq!(
        fields.get("IUSE").map(String::as_str),
        Some("arg_alpha arg_beta-gamma")
    );
    assert_eq!(
        fields.get("BDEPEND").map(String::as_str),
        Some("dev-build/beta-gamma")
    );
    assert_eq!(
        fields.get("DESCRIPTION").map(String::as_str),
        Some("fallback|1|0")
    );
    assert_eq!(
        fields.get("RDEPEND").map(String::as_str),
        Some("dev-libs/alpha-beta-gamma")
    );
}

#[test]
fn sourced_shell_functions_are_bounded_and_scope_locals_and_arguments() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/functions.eclass"),
        "source helpers/functions.sh\n",
    );
    write(
        &dir.path().join("eclass/helpers/functions.sh"),
        r#"nested_metadata() {
    BDEPEND="dev-build/$1"
}
add_metadata() {
    local local_value=$1
    for dep in "$@"; do
        DEPEND+=" dev-libs/${dep}"
    done
    DESCRIPTION="${local_value}|$#|${@:2}"
    nested_metadata "$2"
    shift
    IDEPEND="dev-build/$1"
    return 0
    DEPEND+=dev-libs/unreachable
}
local_value=outer
add_metadata alpha beta
LICENSE=${local_value}
unset -f add_metadata nested_metadata
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit functions\n",
    );

    regen_md5_cache(dir.path()).expect("regen sourced function metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/alpha dev-libs/beta")
    );
    assert_eq!(
        fields.get("BDEPEND").map(String::as_str),
        Some("dev-build/beta")
    );
    assert_eq!(
        fields.get("DESCRIPTION").map(String::as_str),
        Some("alpha|2|beta")
    );
    assert_eq!(
        fields.get("IDEPEND").map(String::as_str),
        Some("dev-build/beta")
    );
    assert_eq!(fields.get("LICENSE").map(String::as_str), Some("outer"));
}

#[test]
fn shell_function_cycles_and_external_commands_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let ebuild = dir.path().join("app-misc/demo/demo-1.ebuild");
    write(&ebuild, "EAPI=8\na() {\nb\n}\nb() {\na\n}\na\n");
    let error = regen_md5_cache(dir.path()).expect_err("function cycle rejected");
    assert!(
        format!("{error}").contains("cyclic shell function call: a -> b -> a"),
        "{error}"
    );

    let marker = dir.path().join("must-not-exist");
    write(
        &ebuild,
        &format!(
            "EAPI=8\nunsafe_helper() {{\ntouch {}\n}}\nunsafe_helper\n",
            marker.display()
        ),
    );
    let error = regen_md5_cache(dir.path()).expect_err("function external command rejected");
    assert!(
        format!("{error}").contains("unsupported global shell statement 'touch"),
        "{error}"
    );
    assert!(!marker.exists());

    let mut deep = String::from("EAPI=8\n");
    for depth in 0..=64 {
        deep.push_str(&format!("f{depth}() {{\n"));
        if depth == 64 {
            deep.push_str(":\n");
        } else {
            deep.push_str(&format!("f{}\n", depth + 1));
        }
        deep.push_str("}\n");
    }
    deep.push_str("f0\n");
    write(&ebuild, &deep);
    let error = regen_md5_cache(dir.path()).expect_err("function depth bounded");
    assert!(
        format!("{error}").contains("shell function call depth exceeds 64"),
        "{error}"
    );
}

#[test]
fn associative_arrays_support_common_eclass_metadata_maps() {
    // Gentoo kde.org.eclass and rust.eclass define top-level associative maps.
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/associative.eclass"),
        r#"declare -A -g MAP=(
    [app-misc]=dev-libs/demo
    [dev-util]=dev-libs/tool
)
MAP[extra-key]=dev-libs/extra
MAP["quoted-key"]=dev-libs/quoted
: "${SELECTED:=${MAP[${CATEGORY}]:-dev-libs/fallback}}"
DEPEND=${SELECTED}
RDEPEND=${MAP["quoted-key"]}
DESCRIPTION=${MAP@a}
IUSE="map_size_${#MAP[@]}"
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit associative\n",
    );

    regen_md5_cache(dir.path()).expect("regen associative metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/demo")
    );
    assert_eq!(
        fields.get("RDEPEND").map(String::as_str),
        Some("dev-libs/quoted")
    );
    assert_eq!(fields.get("DESCRIPTION").map(String::as_str), Some("A"));
    assert_eq!(fields.get("IUSE").map(String::as_str), Some("map_size_4"));
}

#[test]
fn an_ebuild_without_slot_records_none() {
    // Portage's depend phase gives no default SLOT: the cache entry has no
    // SLOT line and Package marks the package SLOT.invalid. The resolver's
    // view still defaults the slot to 0 (PackageMetadata::slot).
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\nKEYWORDS=amd64\n",
    );
    regen_md5_cache(dir.path()).expect("regen");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(fields.get("SLOT"), None);
    let repo = Repository::load(dir.path()).expect("load");
    let metadata = repo.db.metadata("app-misc/demo-1").expect("metadata");
    assert_eq!(metadata.slot.as_deref(), Some("0"));
}

#[test]
fn inherited_lists_each_eclass_once_it_is_sourced() {
    // ebuild.sh inherit appends each eclass to INHERITED after sourcing it;
    // dlang's dub.eclass dies unless `has dlang-single ${INHERITED}`.
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(&dir.path().join("eclass/first.eclass"), "IUSE=first\n");
    write(
        &dir.path().join("eclass/second.eclass"),
        "if has first ${INHERITED}; then\n\tIUSE=seen-first\nfi\nif has second ${INHERITED}; then\n\tIUSE+=\" seen-self\"\nfi\n",
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit first second\n",
    );
    regen_md5_cache(dir.path()).expect("regen");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("IUSE").map(String::as_str),
        Some("first seen-first")
    );
}

#[test]
fn one_local_command_may_assign_several_arrays() {
    // llvm-r1.eclass: `local stable=() unstable=()`.
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let ebuild = dir.path().join("app-misc/demo/demo-1.ebuild");
    write(
        &ebuild,
        "EAPI=8\nset_globals() {\n\tlocal stable=() unstable=( \"b c\" ) x=1\n\tstable+=( a )\n\tIUSE=\"${stable[*]} ${unstable[*]} x${x}\"\n}\nset_globals\n",
    );
    regen_md5_cache(dir.path()).expect("regen");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(fields.get("IUSE").map(String::as_str), Some("a b c x1"));

    // A literal that closes before the end of the assignment is never read
    // as more elements.
    write(
        &ebuild,
        "EAPI=8\nFIRST=( a ) SECOND=( b )\nIUSE=${FIRST[*]}\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("two literals in one assignment");
    assert!(
        format!("{error}").contains("invalid indexed array assignment"),
        "{error}"
    );
}

#[test]
fn partly_quoted_patterns_are_left_to_bash() {
    // bash matches `"9999"*` as the literal 9999 followed by a pattern
    // (guru net-analyzer/ipv4-heatmap-9999); the bounded evaluator treats a
    // word as all pattern or all literal, so it refuses the mix.
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let ebuild = dir.path().join("app-misc/demo/demo-9999.ebuild");
    write(
        &ebuild,
        "EAPI=8\nif [[ \"${PV}\" == \"9999\"* ]]; then\n\tPROPERTIES=live\nfi\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("partly quoted pattern");
    assert!(
        format!("{error}").contains("partly quoted patterns are unsupported"),
        "{error}"
    );

    for condition in [r#"[[ ${PV} == 9999* ]]"#, r#"[[ "${PV}" == "9999" ]]"#] {
        write(
            &ebuild,
            &format!("EAPI=8\nif {condition}; then\n\tPROPERTIES=live\nfi\n"),
        );
        regen_md5_cache(dir.path()).expect(condition);
        let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-9999"));
        assert_eq!(fields.get("PROPERTIES").map(String::as_str), Some("live"));
    }
}

#[test]
fn listing_an_associative_array_is_left_to_bash() {
    // Bash lists an associative array in its hash table's order (rhvoice and
    // azahar in ::guru build IUSE and LICENSE that way); the bounded
    // evaluator refuses every listing of more than one element.
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let ebuild = dir.path().join("app-misc/demo/demo-1.ebuild");
    for listing in [
        "for key in \"${!MAP[@]}\"; do\n\tIUSE+=\" ${key}\"\ndone",
        "for value in \"${MAP[@]}\"; do\n\tIUSE+=\" ${value}\"\ndone",
        r#"IUSE="${!MAP[*]}""#,
        r#"IUSE="${MAP[*]}""#,
        r#"IUSE="${MAP[@]/#/x}""#,
    ] {
        write(
            &ebuild,
            &format!("EAPI=8\ndeclare -A MAP=( [en]=a [ru]=b )\n{listing}\n"),
        );
        let error = regen_md5_cache(dir.path()).expect_err(listing);
        assert!(
            format!("{error}").contains("listing an associative array is unsupported"),
            "{listing}: {error}"
        );
    }

    // One element has a single order.
    write(
        &ebuild,
        "EAPI=8\ndeclare -A MAP=( [en]=a )\nIUSE=\"${!MAP[*]}\"\nRESTRICT=\"${MAP[*]}\"\n",
    );
    regen_md5_cache(dir.path()).expect("one-element listing");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(fields.get("IUSE").map(String::as_str), Some("en"));
    assert_eq!(fields.get("RESTRICT").map(String::as_str), Some("a"));
}

#[test]
fn case_attribute_and_array_wide_transforms_accumulate_metadata() {
    // Gentoo nginx.eclass uses ${array[*]#+}; LLVM eclasses use array prefix/suffix transforms.
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/transforms.eclass"),
        r#"PARTS=( +http +stream )
REQUIRED_USE="|| ( ${PARTS[*]#+} )"
DEPEND="${PARTS[@]/#/dev-libs/}"
DESCRIPTION="${PN^^}|${PN,,}|${PN^}|${PN@Q}"
LICENSE=${PARTS@a}
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit transforms\n",
    );

    regen_md5_cache(dir.path()).expect("regen transformed metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("REQUIRED_USE").map(String::as_str),
        Some("|| ( http stream )")
    );
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/+http dev-libs/+stream")
    );
    assert_eq!(
        fields.get("DESCRIPTION").map(String::as_str),
        Some("DEMO|demo|Demo|demo")
    );
    assert_eq!(fields.get("LICENSE").map(String::as_str), Some("a"));
}

#[test]
fn brace_and_repository_local_pathname_expansion_are_bounded() {
    // Gentoo linux-mod-r1.eclass uses nested brace expansion for tool names.
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(&dir.path().join("eclass/helpers/a.dep"), "a\n");
    write(&dir.path().join("eclass/helpers/b.dep"), "b\n");
    write(
        &dir.path().join("eclass/expansion.eclass"),
        r#"for dep in dev-libs/{one,two}; do
    DEPEND+=" ${dep}"
done
for file in helpers/*.dep; do
    SRC_URI+=" ${file}"
done
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit expansion\n",
    );

    regen_md5_cache(dir.path()).expect("regen brace and pathname metadata");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    assert_eq!(
        fields.get("DEPEND").map(String::as_str),
        Some("dev-libs/one dev-libs/two")
    );
    assert_eq!(
        fields.get("SRC_URI").map(String::as_str),
        Some("helpers/a.dep helpers/b.dep")
    );

    let outside = tempfile::tempdir().expect("outside tempdir");
    write(&outside.path().join("outside.dep"), "outside\n");
    std::os::unix::fs::symlink(outside.path(), dir.path().join("eclass/helpers/escape")).unwrap();
    write(
        &dir.path().join("eclass/expansion.eclass"),
        "for file in helpers/escape/*.dep; do\nDEPEND+=bad\ndone\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("symlink pathname escape rejected");
    assert!(
        format!("{error}").contains("pathname expansion escaped the repository root"),
        "{error}"
    );
    fs::remove_file(dir.path().join("eclass/helpers/escape")).unwrap();

    write(
        &dir.path().join("eclass/expansion.eclass"),
        "for file in ../../*; do\nDEPEND+=bad\ndone\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("outside pathname rejected");
    assert!(
        format!("{error}").contains("repository-local normal components"),
        "{error}"
    );

    write(
        &dir.path().join("eclass/expansion.eclass"),
        "for value in {1..5000}; do\n:\ndone\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("brace expansion bounded");
    assert!(format!("{error}").contains("4096-word limit"), "{error}");
}

#[test]
fn arithmetic_bitwise_power_conditional_and_short_circuit_are_bounded() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let ebuild = dir.path().join("app-misc/demo/demo-1.ebuild");
    write(
        &ebuild,
        r#"EAPI=8
a=3
(( a <<= 2 ))
(( a |= 1 ))
(( a ^= 4 ))
(( a &= 15 ))
(( a >>= 1 ))
b=$((2 ** 5 + (~0 & 7)))
c=$((0 && (1 / 0)))
d=$((1 || (1 / 0)))
e=$((0 ? (1 / 0) : 7))
f=$((x=1, x+=2, x))
SLOT=$((a + b + c + d + e + f))
"#,
    );
    regen_md5_cache(dir.path()).expect("regen extended arithmetic");
    assert_eq!(
        cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"))
            .get("SLOT")
            .map(String::as_str),
        Some("54")
    );

    write(&ebuild, "EAPI=8\nSLOT=$((1 << 127))\n");
    let error = regen_md5_cache(dir.path()).expect_err("shift overflow rejected");
    assert!(
        format!("{error}").contains("invalid arithmetic shift"),
        "{error}"
    );

    write(&ebuild, "EAPI=8\nSLOT=$((2 ** 127))\n");
    let error = regen_md5_cache(dir.path()).expect_err("power overflow rejected");
    assert!(
        format!("{error}").contains("arithmetic overflow"),
        "{error}"
    );
}

#[test]
fn loop_iterations_are_bounded() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let ebuild = dir.path().join("app-misc/demo/demo-1.ebuild");
    write(&ebuild, "EAPI=8\nwhile true; do\n:\ndone\n");

    let error = regen_md5_cache(dir.path()).expect_err("unbounded loop rejected");
    assert!(
        format!("{error}").contains("loop exceeds 4096-iteration limit"),
        "{error}"
    );

    write(
        &ebuild,
        &format!(
            "EAPI=8\n{}:\n{}",
            "for item in one; do\n".repeat(65),
            "done\n".repeat(65)
        ),
    );
    let error = regen_md5_cache(dir.path()).expect_err("deep loop nesting rejected");
    assert!(
        format!("{error}").contains("loop nesting exceeds 64"),
        "{error}"
    );
}

#[test]
fn repeated_loop_statements_share_a_global_execution_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let words = (0..1024)
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    write(
        &dir.path().join("eclass/statement-budget.eclass"),
        &format!("for outer in {words}; do\nfor inner in {words}; do\n:\ndone\ndone\n"),
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit statement-budget\n",
    );

    let error = regen_md5_cache(dir.path()).expect_err("execution budget enforced");
    assert!(
        format!("{error}").contains("1048576-executed-statement limit"),
        "{error}"
    );
}

#[test]
fn array_and_arithmetic_bounds_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    let ebuild = dir.path().join("app-misc/demo/demo-1.ebuild");
    write(&ebuild, "EAPI=8\nPARTS[65536]=unsafe\n");
    let error = regen_md5_cache(dir.path()).expect_err("large array index rejected");
    assert!(
        format!("{error}").contains("array index exceeds 65535"),
        "{error}"
    );

    let key = "k".repeat(4097);
    write(
        &ebuild,
        &format!("EAPI=8\ndeclare -A MAP=( [{key}]=unsafe )\n"),
    );
    let error = regen_md5_cache(dir.path()).expect_err("associative key bound enforced");
    assert!(
        format!("{error}").contains("associative array key exceeds 4096-byte limit"),
        "{error}"
    );

    write(
        &ebuild,
        &format!(
            "EAPI=8\nBIG={}\nPARTS=( \"${{BIG}}\" \"${{BIG}}\" )\n",
            "x".repeat(600 * 1024)
        ),
    );
    let error = regen_md5_cache(dir.path()).expect_err("array byte budget enforced");
    assert!(format!("{error}").contains("1048576-byte limit"), "{error}");

    write(
        &ebuild,
        "EAPI=8\nSLOT=$((170141183460469231731687303715884105727 + 1))\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("integer overflow rejected");
    assert!(
        format!("{error}").contains("arithmetic overflow"),
        "{error}"
    );

    let expression = std::iter::repeat_n("1", 4098).collect::<Vec<_>>().join("+");
    write(&ebuild, &format!("EAPI=8\nSLOT=$(({expression}))\n"));
    let error = regen_md5_cache(dir.path()).expect_err("operation budget enforced");
    assert!(
        format!("{error}").contains("4096-operation limit"),
        "{error}"
    );
}

#[test]
fn metadata_sources_and_inheritance_depth_are_bounded() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("app-misc/large/large-1.ebuild"),
        &format!("EAPI=8\n# {}\n", "x".repeat(4 * 1024 * 1024)),
    );
    let error = regen_md5_cache(dir.path()).expect_err("oversized input rejected");
    assert!(format!("{error}").contains("4194304-byte limit"), "{error}");

    fs::remove_dir_all(dir.path().join("app-misc/large")).unwrap();
    for depth in 0..=64 {
        let next = if depth == 64 {
            "DEPEND=dev-libs/end\n".to_string()
        } else {
            format!("inherit depth{}\n", depth + 1)
        };
        write(
            &dir.path().join(format!("eclass/depth{depth}.eclass")),
            &next,
        );
    }
    write(
        &dir.path().join("app-misc/deep/deep-1.ebuild"),
        "EAPI=8\ninherit depth0\n",
    );
    let error = regen_md5_cache(dir.path()).expect_err("deep inheritance rejected");
    assert!(
        format!("{error}").contains("inheritance depth exceeds 64"),
        "{error}"
    );

    fs::remove_dir_all(dir.path().join("app-misc/deep")).unwrap();
    let nested = format!(
        "EAPI=8\n{}DEPEND=dev-libs/end\n{}",
        "if true; then\n".repeat(65),
        "fi\n".repeat(65)
    );
    write(&dir.path().join("app-misc/nested/nested-1.ebuild"), &nested);
    let error = regen_md5_cache(dir.path()).expect_err("deep conditional rejected");
    assert!(
        format!("{error}").contains("conditional nesting exceeds 64"),
        "{error}"
    );
}

#[test]
fn static_subset_matches_the_local_portage_metadata_oracle() {
    let portage_lib = Path::new(env!("CARGO_MANIFEST_DIR")).join("research/portage/lib");
    if !portage_lib.join("portage/__init__.py").exists() {
        return;
    }
    let script = r#"
import json, sys
try:
    from portage.tests.resolver.ResolverPlayground import ResolverPlayground
except Exception:
    raise SystemExit(77)
p = ResolverPlayground(
    ebuilds={"app-misc/demo-1": {
        "EAPI": "8",
        "MISC_CONTENT": "inherit outer\nDEPEND='dev-libs/direct'\nDESCRIPTION='literal ${PN}'",
    }},
    eclasses={
        "inner": ("DEPEND='dev-libs/inner'",),
        "outer": (
            "inherit inner",
            "DEPEND='dev-libs/outer'",
            "parts=( one two )",
            "for part in \"${parts[@]}\"; do",
            "DEPEND+=\" dev-libs/${part}\"",
            "done",
            "i=0",
            "while (( i < 2 )); do",
            "(( i++ ))",
            "done",
            "SLOT=$((i + 1))",
            "HOMEPAGE=https://example.invalid/",
            "metadata_key=HOMEPAGE",
            "LICENSE=${!metadata_key:-missing}",
            "case ${PN} in",
            "demo) KEYWORDS=first ;&",
            "never) KEYWORDS+=' second' ;;",
            "esac",
            "EXPORT_FUNCTIONS src_prepare",
            "outer_src_prepare() { :; }",
        ),
    },
)
try:
    db = p.trees[p.eroot]["porttree"].dbapi
    keys = ["DEPEND", "DESCRIPTION", "DEFINED_PHASES", "HOMEPAGE", "INHERITED", "KEYWORDS", "LICENSE", "SLOT"]
    print(json.dumps(dict(zip(keys, db.aux_get("app-misc/demo-1", keys))), sort_keys=True))
finally:
    p.cleanup()
"#;
    let output = match Command::new("python3")
        .args(["-c", script])
        .env("PYTHONPATH", &portage_lib)
        .env(
            "PORTAGE_GNUPGHOME",
            portage_lib.join("portage/tests/.gnupg"),
        )
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env_remove("LLVM_PROFILE_FILE")
        .output()
    {
        Ok(output) => output,
        Err(_) => return,
    };
    if output.status.code() == Some(77) {
        return;
    }
    assert!(
        output.status.success(),
        "Portage oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let upstream: BTreeMap<String, String> =
        serde_json::from_slice(&output.stdout).expect("oracle JSON");

    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("profiles/repo_name"), "test_repo\n");
    write(
        &dir.path().join("eclass/inner.eclass"),
        "DEPEND='dev-libs/inner'\n",
    );
    write(
        &dir.path().join("eclass/outer.eclass"),
        r#"inherit inner
DEPEND='dev-libs/outer'
parts=( one two )
for part in "${parts[@]}"; do
DEPEND+=" dev-libs/${part}"
done
i=0
while (( i < 2 )); do
(( i++ ))
done
SLOT=$((i + 1))
HOMEPAGE=https://example.invalid/
metadata_key=HOMEPAGE
LICENSE=${!metadata_key:-missing}
case ${PN} in
demo) KEYWORDS=first ;&
never) KEYWORDS+=' second' ;;
esac
EXPORT_FUNCTIONS src_prepare
outer_src_prepare() { :; }
"#,
    );
    write(
        &dir.path().join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit outer\nDEPEND='dev-libs/direct'\nDESCRIPTION='literal ${PN}'\n",
    );
    regen_md5_cache(dir.path()).expect("regen");
    let fields = cache_fields(&dir.path().join("metadata/md5-cache/app-misc/demo-1"));
    let actual = [
        "DEPEND",
        "DESCRIPTION",
        "DEFINED_PHASES",
        "HOMEPAGE",
        "KEYWORDS",
        "LICENSE",
        "SLOT",
    ]
    .into_iter()
    .map(|key| {
        (
            key.to_string(),
            fields.get(key).cloned().unwrap_or_default(),
        )
    })
    .chain([("INHERITED".to_string(), "inner outer".to_string())])
    .collect::<BTreeMap<_, _>>();
    assert_eq!(actual, upstream);
}

/// RepoConfigLoader resolves `masters` names through the configured
/// repositories (portage/repository/config.py:1244-1261), wherever they live,
/// and drops a name that is not configured. An overlay under /var/db/repos
/// whose master is configured elsewhere inherits the master's eclasses.
#[test]
fn configured_masters_resolve_outside_the_overlays_parent_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let master = root.join("var/repositories/main");
    write(&master.join("profiles/repo_name"), "main\n");
    write(
        &master.join("eclass/lib.eclass"),
        "DEPEND=\"dev-libs/from-eclass\"\n",
    );
    let overlay = root.join("var/db/repos/overlay");
    write(&overlay.join("profiles/repo_name"), "overlay\n");
    write(
        &overlay.join("metadata/layout.conf"),
        "masters = main gone\n",
    );
    write(
        &overlay.join("app-misc/demo/demo-1.ebuild"),
        "EAPI=8\ninherit lib\nSLOT=0\nKEYWORDS=\"x86\"\n",
    );
    let configured = BTreeMap::from([
        ("main".to_string(), master.clone()),
        ("overlay".to_string(), overlay.clone()),
    ]);

    let loaded = Repository::load_best_effort(
        &overlay,
        diverge::dbapi::RootRole::Running,
        0,
        &root.join("var/tmp"),
        None,
        Some(configured),
    )
    .expect("load");

    let metadata = loaded
        .db
        .metadata("app-misc/demo-1")
        .expect("demo-1 metadata");
    assert_eq!(metadata.raw("DEPEND"), Some("dev-libs/from-eclass"));

    // Without the configuration the masters are looked up among the
    // overlay's siblings, where there is none.
    let standalone = Repository::load_best_effort(
        &overlay,
        diverge::dbapi::RootRole::Running,
        0,
        &root.join("var/tmp"),
        None,
        None,
    )
    .expect("load");
    assert!(standalone.db.metadata("app-misc/demo-1").is_none());
}
