//! Sandboxed real-Bash evaluator for repository metadata.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::executor::spawn::{SpawnCommand, StderrMode};
use crate::repository::RepositoryError;

const WALL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROTOCOL_BYTES: usize = 4 * 1024 * 1024;
const MAX_VALUE_BYTES: usize = 1024 * 1024;
const PROTOCOL_HEADER: &[u8] = b"DIVERGE-METADATA-1\0";
const METADATA_KEYS: &[&str] = &[
    "DEPEND",
    "RDEPEND",
    "SLOT",
    "SRC_URI",
    "RESTRICT",
    "HOMEPAGE",
    "LICENSE",
    "DESCRIPTION",
    "KEYWORDS",
    "IUSE",
    "REQUIRED_USE",
    "PDEPEND",
    "BDEPEND",
    "EAPI",
    "PROPERTIES",
    "DEFINED_PHASES",
    "IDEPEND",
    "INHERIT",
    "INHERITED",
];

const ALLOWED_TOOLS: &[(&str, &[&str])] = &[
    ("awk", &["gawk", "awk"]),
    ("gawk", &["gawk", "awk"]),
    ("nawk", &["gawk", "awk"]),
    ("basename", &["basename"]),
    ("cat", &["cat"]),
    ("cut", &["cut"]),
    ("dirname", &["dirname"]),
    ("expr", &["expr"]),
    ("grep", &["grep"]),
    ("egrep", &["grep"]),
    ("fgrep", &["grep"]),
    ("head", &["head"]),
    ("readlink", &["readlink"]),
    ("sed", &["gsed", "sed"]),
    ("sort", &["sort"]),
    ("tail", &["tail"]),
    ("tr", &["tr"]),
    ("wc", &["wc"]),
];

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) struct BashMetadata {
    pub(crate) vars: BTreeMap<String, String>,
}

pub(crate) struct BashRequest<'a> {
    pub(crate) roots: &'a [PathBuf],
    pub(crate) current_root: usize,
    pub(crate) portdir_root: usize,
    pub(crate) ebuild_relative: &'a Path,
    pub(crate) ebuild_path: &'a Path,
    pub(crate) category: &'a str,
    pub(crate) package: &'a str,
    pub(crate) version: &'a str,
    pub(crate) eapi: &'a str,
}

/// Runs the ebuild's global scope in the sandbox; the wait for the sandboxed
/// Bash is async.
pub(crate) async fn evaluate(request: BashRequest<'_>) -> Result<BashMetadata, RepositoryError> {
    evaluate_platform(request).await
}

#[cfg(not(target_os = "linux"))]
async fn evaluate_platform(request: BashRequest<'_>) -> Result<BashMetadata, RepositoryError> {
    Err(metadata_error(
        request.ebuild_path,
        "sandboxed Bash metadata evaluation requires Linux bubblewrap",
    ))
}

#[cfg(target_os = "linux")]
async fn evaluate_platform(request: BashRequest<'_>) -> Result<BashMetadata, RepositoryError> {
    if request.roots.is_empty()
        || request.current_root >= request.roots.len()
        || request.portdir_root >= request.roots.len()
        || request.ebuild_relative.is_absolute()
        || request
            .ebuild_relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(metadata_error(
            request.ebuild_path,
            "invalid sandbox repository mapping",
        ));
    }

    let bwrap = required_executable(&["bwrap"], request.ebuild_path)?;
    let bash = required_executable(&["bash"], request.ebuild_path)?;
    let script = TempScript::create(request.ebuild_path)?;
    let sandbox_ebuild =
        PathBuf::from(format!("/repos/{}", request.current_root)).join(request.ebuild_relative);

    let mut args = vec![
        OsString::from("--die-with-parent"),
        OsString::from("--new-session"),
        OsString::from("--unshare-user"),
        OsString::from("--uid"),
        OsString::from("65534"),
        OsString::from("--gid"),
        OsString::from("65534"),
        OsString::from("--disable-userns"),
        OsString::from("--assert-userns-disabled"),
        OsString::from("--unshare-pid"),
        OsString::from("--unshare-net"),
        OsString::from("--unshare-ipc"),
        OsString::from("--unshare-uts"),
        OsString::from("--unshare-cgroup-try"),
        OsString::from("--cap-drop"),
        OsString::from("ALL"),
        OsString::from("--clearenv"),
        OsString::from("--size"),
        OsString::from("16777216"),
        OsString::from("--tmpfs"),
        OsString::from("/tmp"),
        OsString::from("--chmod"),
        OsString::from("1777"),
        OsString::from("/tmp"),
        OsString::from("--proc"),
        OsString::from("/proc"),
        OsString::from("--dev"),
        OsString::from("/dev"),
        OsString::from("--dir"),
        OsString::from("/run"),
        OsString::from("--dir"),
        OsString::from("/tools"),
        OsString::from("--dir"),
        OsString::from("/repos"),
        OsString::from("--ro-bind"),
        bash.into_os_string(),
        OsString::from("/bin/bash"),
        OsString::from("--ro-bind"),
        script.path().as_os_str().to_owned(),
        OsString::from("/run/diverge-metadata.sh"),
    ];

    for destination in ["/lib", "/lib64", "/usr/lib", "/usr/lib64"] {
        let source = Path::new(destination);
        if let Ok(source) = source.canonicalize()
            && source.is_dir()
        {
            args.extend([
                OsString::from("--ro-bind"),
                source.into_os_string(),
                OsString::from(destination),
            ]);
        }
    }
    for (name, candidates) in ALLOWED_TOOLS {
        if let Some(tool) = find_executable(candidates) {
            args.extend([
                OsString::from("--ro-bind"),
                tool.into_os_string(),
                OsString::from(format!("/tools/{name}")),
            ]);
        }
    }
    for (index, root) in request.roots.iter().enumerate() {
        args.extend([
            OsString::from("--ro-bind"),
            root.as_os_str().to_owned(),
            OsString::from(format!("/repos/{index}")),
        ]);
    }
    for (key, value) in [
        ("HOME", "/tmp"),
        ("LC_ALL", "C"),
        ("PATH", "/tools:/bin"),
        ("SHELL", "/bin/bash"),
        ("TEMP", "/tmp"),
        ("TMP", "/tmp"),
        ("TMPDIR", "/tmp"),
        ("USER", "nobody"),
        ("LOGNAME", "nobody"),
    ] {
        args.extend([
            OsString::from("--setenv"),
            OsString::from(key),
            OsString::from(value),
        ]);
    }
    args.extend([
        OsString::from("--hostname"),
        OsString::from("diverge-metadata"),
        OsString::from("--chdir"),
        OsString::from("/tmp"),
        OsString::from("--remount-ro"),
        OsString::from("/proc"),
        OsString::from("--remount-ro"),
        OsString::from("/dev"),
        OsString::from("--remount-ro"),
        OsString::from("/"),
        OsString::from("--"),
        OsString::from("/bin/bash"),
        OsString::from("--noprofile"),
        OsString::from("--norc"),
        OsString::from("/run/diverge-metadata.sh"),
        sandbox_ebuild.into_os_string(),
        OsString::from(request.category),
        OsString::from(request.package),
        OsString::from(request.version),
        OsString::from(request.eapi),
        OsString::from(request.roots.len().to_string()),
        OsString::from(request.portdir_root.to_string()),
    ]);

    let output = SpawnCommand::new(bwrap)
        .args(args)
        .env_clear()
        .communicate(&[], StderrMode::Separate, WALL_TIMEOUT)
        .await
        .map_err(|error| {
            let message = if error.kind() == io::ErrorKind::TimedOut {
                format!(
                    "sandboxed Bash metadata evaluation exceeded {} seconds",
                    WALL_TIMEOUT.as_secs()
                )
            } else {
                format!("could not run sandboxed Bash metadata evaluator: {error}")
            };
            metadata_error(request.ebuild_path, message)
        })?;
    if !output.status.success() {
        let diagnostics = String::from_utf8_lossy(&output.stderr);
        let diagnostics = diagnostics.trim();
        return Err(metadata_error(
            request.ebuild_path,
            if diagnostics.is_empty() {
                format!(
                    "sandboxed Bash metadata evaluator exited with status {:?}",
                    output.status.return_code()
                )
            } else {
                format!("sandboxed Bash metadata evaluator failed: {diagnostics}")
            },
        ));
    }
    if output.stdout.len() > MAX_PROTOCOL_BYTES {
        return Err(metadata_error(
            request.ebuild_path,
            format!("sandboxed Bash metadata protocol exceeds {MAX_PROTOCOL_BYTES}-byte limit"),
        ));
    }
    let vars = decode_protocol(&output.stdout, request.ebuild_path)?;
    if vars.get("EAPI").map(String::as_str) != Some(request.eapi) {
        return Err(metadata_error(
            request.ebuild_path,
            "sandboxed Bash metadata returned an unexpected EAPI",
        ));
    }
    Ok(BashMetadata { vars })
}

fn required_executable(names: &[&str], ebuild_path: &Path) -> Result<PathBuf, RepositoryError> {
    find_executable(names).ok_or_else(|| {
        metadata_error(
            ebuild_path,
            format!(
                "sandboxed Bash metadata requires {} in /usr/bin or /bin",
                names.join(" or ")
            ),
        )
    })
}

fn find_executable(names: &[&str]) -> Option<PathBuf> {
    for directory in ["/usr/bin", "/bin"] {
        for name in names {
            let Ok(path) = Path::new(directory).join(name).canonicalize() else {
                continue;
            };
            let Ok(metadata) = path.metadata() else {
                continue;
            };
            if metadata.is_file() && executable(&metadata) {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(unix)]
fn executable(metadata: &std::fs::Metadata) -> bool {
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_metadata: &std::fs::Metadata) -> bool {
    false
}

fn decode_protocol(
    encoded: &[u8],
    ebuild_path: &Path,
) -> Result<BTreeMap<String, String>, RepositoryError> {
    if !encoded.starts_with(PROTOCOL_HEADER) {
        return Err(metadata_error(
            ebuild_path,
            "invalid sandboxed Bash metadata protocol header",
        ));
    }
    let mut position = PROTOCOL_HEADER.len();
    let mut vars = BTreeMap::new();
    loop {
        let key = nul_field(encoded, &mut position, 64, ebuild_path)?;
        if key.is_empty() {
            break;
        }
        let key = std::str::from_utf8(key).map_err(|_| {
            metadata_error(
                ebuild_path,
                "sandboxed Bash metadata returned a non-UTF-8 key",
            )
        })?;
        if !METADATA_KEYS.contains(&key) {
            return Err(metadata_error(
                ebuild_path,
                format!("sandboxed Bash metadata returned disallowed key '{key}'"),
            ));
        }
        let length = nul_field(encoded, &mut position, 20, ebuild_path)?;
        let length = std::str::from_utf8(length)
            .ok()
            .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|value| value.parse::<usize>().ok())
            .ok_or_else(|| {
                metadata_error(
                    ebuild_path,
                    "sandboxed Bash metadata returned an invalid value length",
                )
            })?;
        if length > MAX_VALUE_BYTES {
            return Err(metadata_error(
                ebuild_path,
                format!(
                    "sandboxed Bash metadata value '{key}' exceeds {MAX_VALUE_BYTES}-byte limit"
                ),
            ));
        }
        let end = position.checked_add(length).ok_or_else(|| {
            metadata_error(ebuild_path, "sandboxed Bash metadata value length overflow")
        })?;
        let value = encoded.get(position..end).ok_or_else(|| {
            metadata_error(ebuild_path, "truncated sandboxed Bash metadata value")
        })?;
        position = end;
        let value = std::str::from_utf8(value).map_err(|_| {
            metadata_error(
                ebuild_path,
                format!("sandboxed Bash metadata value '{key}' is not UTF-8"),
            )
        })?;
        if vars.insert(key.to_string(), value.to_string()).is_some() {
            return Err(metadata_error(
                ebuild_path,
                format!("sandboxed Bash metadata returned duplicate key '{key}'"),
            ));
        }
    }
    if position != encoded.len() || vars.len() != METADATA_KEYS.len() {
        return Err(metadata_error(
            ebuild_path,
            "incomplete sandboxed Bash metadata protocol",
        ));
    }
    Ok(vars)
}

fn nul_field<'a>(
    encoded: &'a [u8],
    position: &mut usize,
    maximum: usize,
    ebuild_path: &Path,
) -> Result<&'a [u8], RepositoryError> {
    let tail = encoded
        .get(*position..)
        .ok_or_else(|| metadata_error(ebuild_path, "truncated sandboxed Bash metadata protocol"))?;
    let length = tail.iter().position(|byte| *byte == 0).ok_or_else(|| {
        metadata_error(
            ebuild_path,
            "unterminated sandboxed Bash metadata protocol field",
        )
    })?;
    if length > maximum {
        return Err(metadata_error(
            ebuild_path,
            "sandboxed Bash metadata protocol field is too large",
        ));
    }
    let field = &tail[..length];
    *position += length + 1;
    Ok(field)
}

fn metadata_error(path: &Path, message: impl Into<String>) -> RepositoryError {
    RepositoryError::Metadata {
        path: path.to_path_buf(),
        line: 0,
        message: message.into(),
    }
}

struct TempScript {
    directory: PathBuf,
    path: PathBuf,
}

impl TempScript {
    fn create(ebuild_path: &Path) -> Result<Self, RepositoryError> {
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let directory = base.join(format!(
                "diverge-metadata-{}-{sequence}",
                std::process::id()
            ));
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            match builder.create(&directory) {
                Ok(()) => {
                    let path = directory.join("metadata.sh");
                    let mut options = OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    options.mode(0o600);
                    let result = options
                        .open(&path)
                        .and_then(|mut file| file.write_all(BASH_DRIVER.as_bytes()));
                    if let Err(error) = result {
                        let _ = std::fs::remove_dir_all(&directory);
                        return Err(RepositoryError::Io(format!("{}: {error}", path.display())));
                    }
                    return Ok(Self { directory, path });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(RepositoryError::Io(format!(
                        "{}: {error}",
                        directory.display()
                    )));
                }
            }
        }
        Err(metadata_error(
            ebuild_path,
            "could not allocate a private metadata driver directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempScript {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

const BASH_DRIVER: &str = r#"#!/bin/bash

__dv_limit() {
    ulimit -S "$1" "$2" && ulimit -H "$1" "$2" || {
        printf 'could not apply metadata resource limit %s=%s\n' "$1" "$2" >&2
        exit 125
    }
}
__dv_limit -c 0
__dv_limit -f 4096
__dv_limit -n 64
__dv_limit -s 8192
__dv_limit -t 2
__dv_limit -u 32
__dv_limit -v 262144
unset -f __dv_limit

umask 077
shopt -s expand_aliases extglob
FUNCNEST=64

EBUILD=$1
CATEGORY=$2
PN=$3
PVR=$4
__dv_expected_eapi=$5
__dv_root_count=$6
__dv_portdir_root=$7
PV=${PVR}
PR=r0
if [[ ${PVR} =~ ^(.+)-r([0-9]+)$ ]]; then
    PV=${BASH_REMATCH[1]}
    PR=r${BASH_REMATCH[2]}
fi
P=${PN}-${PV}
PF=${PN}-${PVR}
FILESDIR=${EBUILD%/*}/files
EBUILD_PHASE=depend
MERGE_TYPE=source
T=/tmp
WORKDIR=/tmp
D=/tmp
ED=/tmp
S=/tmp
USE=

case ${__dv_expected_eapi} in
    0|1|2|3|4|5|6|7|8|9) __dv_eapi_number=${__dv_expected_eapi} ;;
    9-pre1) __dv_eapi_number=9 ;;
    3_pre1|3_pre2) __dv_eapi_number=3 ;;
    4_pre1) __dv_eapi_number=4 ;;
    5_pre1|5_pre2) __dv_eapi_number=5 ;;
    6_pre1) __dv_eapi_number=6 ;;
    7_pre1) __dv_eapi_number=7 ;;
    *) printf 'unsupported EAPI: %s\n' "${__dv_expected_eapi}" >&2; exit 125 ;;
esac

if (( __dv_eapi_number <= 6 )); then
    ROOT=/
    PORTDIR=/repos/${__dv_portdir_root}
    ECLASSDIR=${PORTDIR}/eclass
else
    ROOT=
    BROOT=
    SYSROOT=
fi
if (( __dv_eapi_number >= 3 )); then
    EPREFIX=
    EROOT=${ROOT}
fi

readonly EBUILD CATEGORY PN PVR PV PR P PF FILESDIR EBUILD_PHASE MERGE_TYPE
readonly T WORKDIR D ED

__dv_die() {
    printf '%s\n' "${*:-metadata evaluation failed}" >&2
    exit 125
}
die() { __dv_die "$@"; }
assert() { (( $1 == 0 )) || __dv_die "${2:-assertion failed}"; }
debug-print() { :; }
debug-print-function() { :; }
einfo() { :; }
elog() { :; }
ewarn() { :; }
eerror() { printf '%s\n' "$*" >&2; }
eqawarn() { :; }

has() {
    local needle=$1 item
    shift || return 1
    for item; do [[ ${item} == "${needle}" ]] && return 0; done
    return 1
}
hasv() { has "$@" && printf '%s\n' "$1"; }
contains_word() {
    local needle=$1 item
    for item in $2; do [[ ${item} == "${needle}" ]] && return 0; done
    return 1
}
use() {
    local flag=$1 invert=0
    if [[ ${flag} == !* ]]; then flag=${flag#!}; invert=1; fi
    if contains_word "${flag}" "${USE}"; then
        (( invert == 0 ))
    else
        (( invert == 1 ))
    fi
}
usev() { use "$1" && printf '%s\n' "${2:-${1#!}}"; }
usex() { use "$1" && printf '%s%s\n' "${2-yes}" "$4" || printf '%s%s\n' "${3-no}" "$5"; }
use_with() { use "$1" && printf '%s\n' "--with-${2:-$1}${3:+=$3}" || printf '%s\n' "--without-${2:-$1}"; }
use_enable() { use "$1" && printf '%s\n' "--enable-${2:-$1}${3:+=$3}" || printf '%s\n' "--disable-${2:-$1}"; }

__dv_forbidden() {
    printf "metadata phase forbids external effect '%s'\n" "$1" >&2
    return 127
}
emake() { __dv_forbidden emake; }
econf() { __dv_forbidden econf; }
einstall() { __dv_forbidden einstall; }
dobin() { __dv_forbidden dobin; }
doexe() { __dv_forbidden doexe; }
dodir() { __dv_forbidden dodir; }
insinto() { __dv_forbidden insinto; }
exeinto() { __dv_forbidden exeinto; }
docinto() { __dv_forbidden docinto; }
cc() { __dv_forbidden cc; }
gcc() { __dv_forbidden gcc; }
eval 'g++ () { __dv_forbidden g++; }'
python() { __dv_forbidden python; }
perl() { __dv_forbidden perl; }
pkg-config() { __dv_forbidden pkg-config; }

declare -a __dv_inherited=()
declare -a __dv_explicit=()
declare -a __dv_active=()
declare -A __dv_accum=()
declare -i ECLASS_DEPTH=0
declare -i __dv_source_count=0
declare -i __dv_source_bytes=0

__dv_append_unique() {
    local array_name=$1 value=$2 item
    local -n array=${array_name}
    for item in "${array[@]}"; do [[ ${item} == "${value}" ]] && return 0; done
    array+=("${value}")
}

EXPORT_FUNCTIONS() {
    [[ -n ${ECLASS-} ]] || __dv_die 'EXPORT_FUNCTIONS without ECLASS'
    local phase
    for phase; do
        [[ ${phase} =~ ^[a-zA-Z_][a-zA-Z0-9_]*$ ]] || __dv_die "invalid exported phase: ${phase}"
        __dv_export_functions+=" ${phase}"
    done
}

inherit() {
    local requested name location active key value phase size index probe
    local -A saved=() saved_set=()
    local -a incremental=(IUSE REQUIRED_USE DEPEND RDEPEND PDEPEND BDEPEND IDEPEND)
    (( __dv_eapi_number >= 8 )) && incremental+=(PROPERTIES RESTRICT)
    for requested; do
        name=${requested}
        [[ ${name} =~ ^[[:alnum:]][[:alnum:]_+.-]*$ ]] || __dv_die "invalid eclass name: ${name}"
        (( ECLASS_DEPTH < 64 )) || __dv_die 'eclass inheritance depth exceeds 64'
        for active in "${__dv_active[@]}"; do
            [[ ${active} == "${name}" ]] && __dv_die "cyclic eclass inheritance: ${name}"
        done
        location=
        for (( index=__dv_root_count-1; index>=0; index-- )); do
            if [[ -f /repos/${index}/eclass/${name}.eclass ]]; then
                location=/repos/${index}/eclass/${name}.eclass
                break
            fi
        done
        [[ -n ${location} ]] || __dv_die "missing eclass: ${name}"
        probe=
        IFS= read -r -N 4194305 probe < "${location}" || :
        size=${#probe}
        probe=
        (( size <= 4194304 )) || __dv_die "eclass exceeds 4194304-byte limit: ${name}"
        (( ++__dv_source_count <= 1024 )) || __dv_die 'eclass source count exceeds 1024'
        (( __dv_source_bytes += size, __dv_source_bytes <= 67108864 )) || __dv_die 'eclass source bytes exceed 67108864'

        saved=()
        saved_set=()
        for key in "${incremental[@]}"; do
            if [[ -v ${key} ]]; then
                saved_set[${key}]=1
                saved[${key}]=${!key}
            fi
            unset "${key}"
        done

        local -x ECLASS=${name}
        local __dv_export_functions=
        (( ECLASS_DEPTH++ ))
        __dv_active+=("${name}")
        builtin source "${location}" || __dv_die "failed sourcing eclass: ${name}"
        unset '__dv_active[-1]'
        (( ECLASS_DEPTH-- ))

        for key in "${incremental[@]}"; do
            if [[ -v ${key} ]]; then
                value=${!key}
                [[ -z ${value} ]] || __dv_accum[${key}]+="${__dv_accum[${key}]:+ }${value}"
            fi
            if [[ ${saved_set[${key}]-} ]]; then
                printf -v "${key}" %s "${saved[${key}]}"
            else
                unset "${key}"
            fi
        done

        for phase in ${__dv_export_functions}; do
            declare -F "${name}_${phase}" >/dev/null || __dv_die "missing exported function: ${name}_${phase}"
            eval "${phase}() { ${name}_${phase} \"\$@\"; }"
        done
        __dv_append_unique __dv_inherited "${name}"
        (( ECLASS_DEPTH == 0 )) && __dv_append_unique __dv_explicit "${name}"
    done
    return 0
}

unset EAPI DEPEND RDEPEND PDEPEND BDEPEND IDEPEND PROPERTIES RESTRICT
unset INHERITED IUSE REQUIRED_USE ECLASS
builtin source "${EBUILD}" >&2 || __dv_die 'failed sourcing ebuild'
[[ -v EAPI ]] || EAPI=0
[[ ${EAPI} == "${__dv_expected_eapi}" ]] || __dv_die "EAPI changed during metadata evaluation"

if (( __dv_eapi_number <= 3 )) && [[ ! -v RDEPEND ]]; then
    RDEPEND=${DEPEND-}
fi
for key in IUSE REQUIRED_USE DEPEND RDEPEND PDEPEND BDEPEND IDEPEND; do
    value=${__dv_accum[${key}]-}
    [[ -z ${value} ]] || printf -v "${key}" %s "${!key:+${!key} }${value}"
done
if (( __dv_eapi_number >= 8 )); then
    for key in PROPERTIES RESTRICT; do
        value=${__dv_accum[${key}]-}
        [[ -z ${value} ]] || printf -v "${key}" %s "${!key:+${!key} }${value}"
    done
fi
(( __dv_eapi_number >= 7 )) || unset BDEPEND
(( __dv_eapi_number >= 8 )) || unset IDEPEND
(( __dv_eapi_number >= 4 )) || unset REQUIRED_USE
SLOT=${SLOT:-0}

DEFINED_PHASES=
for phase in src_compile pkg_config src_configure pkg_info src_install pkg_nofetch pkg_postinst pkg_postrm pkg_preinst src_prepare pkg_prerm pkg_pretend pkg_setup src_test src_unpack; do
    case ${phase}:${__dv_eapi_number} in
        src_configure:0|src_configure:1|src_prepare:0|src_prepare:1|pkg_pretend:0|pkg_pretend:1|pkg_pretend:2|pkg_pretend:3) continue ;;
    esac
    if declare -F "${phase}" >/dev/null; then
        phase=${phase#pkg_}
        DEFINED_PHASES+=" ${phase#src_}"
    fi
done
DEFINED_PHASES=${DEFINED_PHASES# }
DEFINED_PHASES=${DEFINED_PHASES:--}
INHERIT=${__dv_explicit[*]}
INHERITED=${__dv_inherited[*]}

__dv_emit() {
    local key=$1 value=${!1-}
    (( ${#value} <= 1048576 )) || __dv_die "metadata value too large: ${key}"
    printf '%s\0%s\0%s' "${key}" "${#value}" "${value}" || exit 125
}
printf 'DIVERGE-METADATA-1\0' || exit 125
for key in DEPEND RDEPEND SLOT SRC_URI RESTRICT HOMEPAGE LICENSE DESCRIPTION KEYWORDS IUSE REQUIRED_USE PDEPEND BDEPEND EAPI PROPERTIES DEFINED_PHASES IDEPEND INHERIT INHERITED; do
    __dv_emit "${key}"
done
printf '\0' || exit 125
"#;
