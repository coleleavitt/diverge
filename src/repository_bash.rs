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

/// A backstop only: the CPU-time limit (`__dv_limit -t` in the driver) is
/// what bounds a depend phase, so a loaded machine gets the same answer as
/// an idle one. Portage has no limit at all.
const WALL_TIMEOUT: Duration = Duration::from_secs(60);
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

/// One depend-phase run. Every root is mounted read-only at its own path, so
/// bash's own messages and the `die` report name the real files, as Portage's
/// do.
pub(crate) struct BashRequest<'a> {
    /// The eclass roots, searched from the last to the first.
    pub(crate) roots: &'a [PathBuf],
    pub(crate) portdir_root: usize,
    /// The canonical ebuild path, inside one of `roots`.
    pub(crate) ebuild_path: &'a Path,
    pub(crate) category: &'a str,
    pub(crate) package: &'a str,
    pub(crate) version: &'a str,
    pub(crate) eapi: &'a str,
    /// `PORTAGE_REPO_NAME`, which the `die` report names.
    pub(crate) repo_name: &'a str,
    /// doebuild_environment's `PORTAGE_BUILDDIR`, from which `WORKDIR`, `T`,
    /// `D` and `S` derive; it is only named, never created.
    pub(crate) builddir: &'a Path,
    /// `PORTAGE_PYM_PATH` of the installed Portage, when there is one.
    pub(crate) portage_pym_path: Option<&'a Path>,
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
    let mountable = |path: &Path| {
        let mut components = path.components();
        components.next() == Some(std::path::Component::RootDir)
            && components.clone().next().is_some()
            && components.all(|component| matches!(component, std::path::Component::Normal(_)))
    };
    if request.roots.is_empty()
        || request.portdir_root >= request.roots.len()
        || !request.roots.iter().all(|root| mountable(root))
        || !request
            .roots
            .iter()
            .any(|root| request.ebuild_path.starts_with(root))
    {
        return Err(metadata_error(
            request.ebuild_path,
            "invalid sandbox repository mapping",
        ));
    }

    let bwrap = required_executable(&["bwrap"], request.ebuild_path)?;
    let bash = required_executable(&["bash"], request.ebuild_path)?;
    let script = TempScript::create(request.ebuild_path)?;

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
        OsString::from("--ro-bind"),
        bash.into_os_string(),
        OsString::from("/bin/bash"),
        OsString::from("--ro-bind"),
        script.path().as_os_str().to_owned(),
        OsString::from("/run/ebuild.sh"),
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
    for root in request.roots {
        args.extend([
            OsString::from("--ro-bind"),
            root.as_os_str().to_owned(),
            root.as_os_str().to_owned(),
        ]);
    }
    // ebuild.sh:204-213 "Ensure that ${PWD} is sane": `cd
    // "${PORTAGE_BUILDDIR}/empty"` when that is a directory, else `cd
    // "${PORTAGE_PYM_PATH}"`, the directory a `die` report names as its
    // "Working directory". Without an installed Portage there is no such
    // directory to name, and the driver stays in its private /tmp.
    let empty = request.builddir.join("empty");
    let working_directory = if empty.is_dir() {
        Some(empty)
    } else {
        request.portage_pym_path.map(Path::to_path_buf)
    }
    .filter(|directory| mountable(directory) && directory.is_dir());
    if let Some(directory) = &working_directory {
        args.extend([
            OsString::from("--ro-bind"),
            directory.as_os_str().to_owned(),
            directory.as_os_str().to_owned(),
        ]);
    }
    let mut environment: Vec<(OsString, OsString)> = [
        ("HOME", "/tmp"),
        ("LC_ALL", "C"),
        ("PATH", "/tools:/bin"),
        ("SHELL", "/bin/bash"),
        ("TEMP", "/tmp"),
        ("TMP", "/tmp"),
        ("TMPDIR", "/tmp"),
        ("USER", "nobody"),
        ("LOGNAME", "nobody"),
        ("CATEGORY", request.category),
        ("PN", request.package),
        ("PVR", request.version),
        ("PORTAGE_REPO_NAME", request.repo_name),
        ("__dv_expected_eapi", request.eapi),
    ]
    .into_iter()
    .map(|(key, value)| (OsString::from(key), OsString::from(value)))
    .collect();
    environment.extend([
        (OsString::from("EBUILD"), request.ebuild_path.into()),
        (OsString::from("PORTAGE_BUILDDIR"), request.builddir.into()),
        (
            OsString::from("__dv_portdir"),
            request.roots[request.portdir_root].clone().into(),
        ),
        (
            OsString::from("__dv_root_count"),
            request.roots.len().to_string().into(),
        ),
    ]);
    for (index, root) in request.roots.iter().enumerate() {
        environment.push((format!("__dv_root_{index}").into(), root.clone().into()));
    }
    for (key, value) in environment {
        args.extend([OsString::from("--setenv"), key, value]);
    }
    args.extend([
        OsString::from("--hostname"),
        OsString::from("diverge-metadata"),
        OsString::from("--chdir"),
        working_directory.map_or_else(|| OsString::from("/tmp"), PathBuf::into_os_string),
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
        OsString::from("/run/ebuild.sh"),
        OsString::from("depend"),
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
        return Err(RepositoryError::DependPhase {
            path: request.ebuild_path.to_path_buf(),
            output: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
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
                        .and_then(|mut file| file.write_all(bash_driver().as_bytes()));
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

/// The depend-phase driver: [`DRIVER_TEMPLATE`] with each `#@line N`
/// marker replaced by the blank lines that put the line after it on line N.
fn bash_driver() -> &'static str {
    static DRIVER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DRIVER.get_or_init(|| layout_driver(DRIVER_TEMPLATE))
}

/// Pads `template` at its `#@line N` markers. A marker the text before it
/// has already passed adds nothing (the layout test catches that).
fn layout_driver(template: &str) -> String {
    let mut script = String::with_capacity(template.len() + 1024);
    let mut line = 1usize;
    for text in template.lines() {
        if let Some(target) = text
            .strip_prefix(LINE_MARKER)
            .and_then(|target| target.parse::<usize>().ok())
        {
            while line < target {
                script.push('\n');
                line += 1;
            }
            continue;
        }
        script.push_str(text);
        script.push('\n');
        line += 1;
    }
    script
}

const LINE_MARKER: &str = "#@line ";

/// A `die` call stack names the line of each call site in the ebuild.sh
/// frames (isolated-functions.sh `__dump_trace`, `BASH_LINENO`), so the
/// driver keeps those call sites on Portage's bin/ebuild.sh lines (Portage
/// 3.0.83, identical to the installed /usr/lib/portage/python3.13/ebuild.sh):
/// `__qa_source() {` at 127, so its `source "$@"` is at 130; inherit's
/// "could not be found" `die` at 282, its `__qa_source "${location}"` at
/// 317 and its EXPORT_FUNCTIONS `declare -F ... || \` / `die` at 377-378;
/// `EXPORT_FUNCTIONS() {` at 402, its `die` at 404; and the ebuild's
/// `source "${EBUILD}"` at 693.
const DRIVER_TEMPLATE: &str = r#"#!/bin/bash
# diverge's depend phase: the part of Portage's bin/ebuild.sh and
# bin/isolated-functions.sh that sources an ebuild for its metadata, laid
# out so that the call sites a `die` call stack names sit on bin/ebuild.sh's
# own lines. A failure reports like Portage's `die`.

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
__dv_limit -t 30
__dv_limit -u 32
__dv_limit -v 262144
unset -f __dv_limit

umask 077
shopt -s expand_aliases extglob extdebug
FUNCNEST=64

# The request arrives in the environment, as Portage passes it to ebuild.sh;
# the only argument is the phase.
declare -a __dv_roots=()
for (( __dv_index=0; __dv_index<__dv_root_count; __dv_index++ )); do
    __dv_var=__dv_root_${__dv_index}
    __dv_roots+=("${!__dv_var}")
    unset "${__dv_var}"
done
unset __dv_index __dv_var __dv_root_count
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
# doebuild_environment's build directories: named, never created here.
WORKDIR=${PORTAGE_BUILDDIR}/work
T=${PORTAGE_BUILDDIR}/temp
D=${PORTAGE_BUILDDIR}/image/
ED=${D}
S=${WORKDIR}/${P}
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
    PORTDIR=${__dv_portdir}
    ECLASSDIR=${PORTDIR}/eclass
else
    ROOT=
    BROOT=
    SYSROOT=
fi
unset __dv_portdir
if (( __dv_eapi_number >= 3 )); then
    EPREFIX=
    EROOT=${ROOT}
fi

readonly EBUILD CATEGORY PN PVR PV PR P PF FILESDIR EBUILD_PHASE MERGE_TYPE
readonly T WORKDIR D ED

export EBUILD_MASTER_PID=${BASHPID}
trap 'exit 1' SIGTERM

__dv_die() {
    printf '%s\n' "${*:-metadata evaluation failed}" >&2
    exit 125
}

# isolated-functions.sh: __dump_trace, die and the elog functions.
__dump_trace() {
	local strip=${1:-1} filespacing=$2 linespacing=$3
	local sourcefile funcname lineno n p

	(( n = ${#FUNCNAME[@]} - 1 ))
	(( p = ${#BASH_ARGV[@]} ))
	while (( n > 0 )) ; do
		[[ "${FUNCNAME[${n}]}" == "__qa_call" ]] && break
		(( p -= ${BASH_ARGC[${n}]} ))
		(( n-- ))
	done
	if (( n == 0 )) ; then
		(( n = ${#FUNCNAME[@]} - 1 ))
		(( p = ${#BASH_ARGV[@]} ))
	fi

	eerror "Call stack:"
	while (( n > ${strip} )) ; do
		funcname=${FUNCNAME[${n} - 1]}
		sourcefile=$(basename "${BASH_SOURCE[${n}]}")
		lineno=${BASH_LINENO[${n} - 1]}
		# Display function arguments
		args=
		if [[ ${#BASH_ARGV[@]} -gt 0 ]]; then
			for (( j = 1 ; j <= ${BASH_ARGC[${n} - 1]} ; ++j )); do
				newarg=${BASH_ARGV[$(( p - j - 1 ))]}
				args="${args:+${args} }'${newarg}'"
			done
			(( p -= ${BASH_ARGC[${n} - 1]} ))
		fi
		eerror "  $(printf "%${filespacing}s" "${sourcefile}"), line $(printf "%${linespacing}s" "${lineno}"):  Called ${funcname}${args:+ ${args}}"
		(( n-- ))
	done
}

#@line 127
__qa_source() {
	local bashopts="${BASHOPTS:?}" OLDIFS="${IFS}"
	local retval
	builtin source "$@"
	retval=$?
	set +e
	[[ "${BASHOPTS}" != "${bashopts}" ]] &&
		eqawarn "QA Notice: Global shell options changed and were not restored while sourcing '$*'"
	[[ "${IFS}" != "${OLDIFS}" ]] &&
		eqawarn "QA Notice: Global IFS changed and was not restored while sourcing '$*'"
	return ${retval}
}

die() {
	local retval=$?

	set +x # tracing only produces useless noise here
	local IFS=$' \t\n'

	if (( __dv_eapi_number >= 6 )) && [[ $1 == -n ]]; then
		shift
	fi

	set +e
	local n filespacing=0 linespacing=0
	# setup spacing to make output easier to read
	(( n = ${#FUNCNAME[@]} - 1 ))
	while (( n > 0 )) ; do
		[[ "${FUNCNAME[${n}]}" == "__qa_call" ]] && break
		(( n-- ))
	done
	(( n == 0 )) && (( n = ${#FUNCNAME[@]} - 1 ))
	while (( n > 0 )); do
		sourcefile=${BASH_SOURCE[${n}]} sourcefile=${sourcefile##*/}
		lineno=${BASH_LINENO[${n}]}
		((filespacing < ${#sourcefile})) && filespacing=${#sourcefile}
		((linespacing < ${#lineno}))     && linespacing=${#lineno}
		(( n-- ))
	done

	local phase_str=
	[[ -n ${EBUILD_PHASE} ]] && phase_str=" (${EBUILD_PHASE} phase)"
	eerror "ERROR: ${CATEGORY}/${PF}::${PORTAGE_REPO_NAME} failed${phase_str}:"
	eerror "  ${*:-(no error message)}"
	eerror
	local main_index
	(( main_index = ${#BASH_SOURCE[@]} - 1 ))
	if [[ ${BASH_SOURCE[main_index]##*/} == @(ebuild|misc-functions).sh ]]; then
	__dump_trace 2 "${filespacing}" "${linespacing}"
	eerror "  $(printf "%${filespacing}s" "${BASH_SOURCE[1]##*/}"), line $(printf "%${linespacing}s" "${BASH_LINENO[0]}"):  Called die"
	eerror "The specific snippet of code:"
	local -a sed_args=(
		-n -e "${BASH_LINENO[0]}{H;g;p;q}"
		-e '/\\$/H'
		-e '/[^\]$/{s:^.*$::;h}'
	)
	sed "${sed_args[@]}" "${BASH_SOURCE[1]}" \
	| sed -e '1d' -e 's:^:RETAIN-LEADING-SPACE:' \
	| while read -r n; do
		eerror "  ${n#RETAIN-LEADING-SPACE}"
	done
	eerror
	fi
	eerror "If you need support, post the output of \`emerge --info '=${CATEGORY}/${PF}::${PORTAGE_REPO_NAME}'\`,"
	eerror "the complete build log and the output of \`emerge -pqv '=${CATEGORY}/${PF}::${PORTAGE_REPO_NAME}'\`."

	if [[ -f "${T}/environment" ]]; then
		eerror "The ebuild environment file is located at '${T}/environment'."
	elif [[ -d "${T}" ]]; then
		{
			set
			export
		} > "${T}/die.env"
		eerror "The ebuild environment file is located at '${T}/die.env'."
	fi
	eerror "Working directory: '$(pwd)'"
	[[ -n ${S} ]] && eerror "S: '${S}'"

	# subshell die support
	if [[ -n ${EBUILD_MASTER_PID} && ${BASHPID} != "${EBUILD_MASTER_PID}" ]] ; then
		kill -s SIGTERM "${EBUILD_MASTER_PID}"
	fi
	exit "$(( retval ? retval : 1 ))"
}

assert() { (( $1 == 0 )) || __dv_die "${2:-assertion failed}"; }
debug-print() { :; }
debug-print-function() { :; }

__elog_base() {
	local messagetype=$1
	shift

	if [[ ${EBUILD_PHASE} == depend && -z ${__PORTAGE_ELOG_BANNER_OUTPUT} ]]; then
		# in depend phase, we want to output a banner indicating which
		# package emitted the message
		printf >&2 '\nMessages for package %s%s%s:\n' \
			"${PORTAGE_COLOR_INFO}" "${CATEGORY}/${PF}::${PORTAGE_REPO_NAME}" "${PORTAGE_COLOR_NORMAL}"
		__PORTAGE_ELOG_BANNER_OUTPUT=1
	fi
	return 1
}

eqawarn() {
	__elog_base QA "$*"
	echo -e "$@" | while read -r ; do
		echo " ${PORTAGE_COLOR_QAWARN}*${PORTAGE_COLOR_NORMAL} ${REPLY}"
	done >&2
	return 0
}

elog() {
	__elog_base LOG "$*"
	echo -e "$@" | while read -r ; do
		echo " ${PORTAGE_COLOR_LOG}*${PORTAGE_COLOR_NORMAL} ${REPLY}"
	done >&2
	return 0
}

einfo() {
	__elog_base INFO "$*"
	echo -e "$@" | while read -r ; do
		echo " ${PORTAGE_COLOR_INFO}*${PORTAGE_COLOR_NORMAL} ${REPLY}"
	done >&2
	return 0
}

# ebuild.sh: inherit, EXPORT_FUNCTIONS and __qa_source (above).
#@line 260
inherit() {
	local location x size index probe active key value
	local -A saved=() saved_set=()
	local -a incremental=(IUSE REQUIRED_USE DEPEND RDEPEND PDEPEND BDEPEND IDEPEND)
	(( __dv_eapi_number >= 8 )) && incremental+=(PROPERTIES RESTRICT)
	local -x ECLASS
	local __dv_export_functions
	while [[ "${1}" ]]; do
		location=""
		ECLASS="${1}"
		__dv_export_functions=
		[[ ${ECLASS} =~ ^[[:alnum:]][[:alnum:]_+.-]*$ ]] || __dv_die "invalid eclass name: ${ECLASS}"
		(( ECLASS_DEPTH < 64 )) || __dv_die 'eclass inheritance depth exceeds 64'
		for active in "${__dv_active[@]}"; do
			[[ ${active} == "${ECLASS}" ]] && __dv_die "cyclic eclass inheritance: ${ECLASS}"
		done
		for (( index=${#__dv_roots[@]}-1; index>=0; index-- )); do
			if [[ -f ${__dv_roots[index]}/eclass/${1}.eclass ]]; then
				location=${__dv_roots[index]}/eclass/${1}.eclass
				break
			fi
		done
#@line 282
		[[ -z ${location} ]] && die "${1}.eclass could not be found by inherit()"
		probe=
		IFS= read -r -N 4194305 probe < "${location}" || :
		size=${#probe}
		probe=
		(( size <= 4194304 )) || __dv_die "eclass exceeds 4194304-byte limit: ${ECLASS}"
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

		(( ECLASS_DEPTH++ ))
		__dv_active+=("${ECLASS}")
#@line 317
		__qa_source "${location}" || die "died sourcing ${location} in inherit()"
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

		if [[ -n ${__dv_export_functions} ]] ; then
			for x in ${__dv_export_functions} ; do
				debug-print "EXPORT_FUNCTIONS: ${x} -> ${ECLASS}_${x}"
#@line 377
					declare -F "${ECLASS}_${x}" >/dev/null || \
						die "EXPORT_FUNCTIONS: ${ECLASS}_${x} is not defined"
				eval "$x() { ${ECLASS}_${x} \"\$@\" ; }" > /dev/null
			done
		fi
		__dv_append_unique __dv_inherited "${ECLASS}"
		# ebuild.sh inherit: an eclass is in INHERITED as soon as it is
		# sourced, so a later eclass of the chain can test for it.
		contains_word "${ECLASS}" "${INHERITED-}" || INHERITED+=" ${ECLASS}"
		(( ECLASS_DEPTH == 0 )) && __dv_append_unique __dv_explicit "${ECLASS}"

		shift
	done
	return 0
}

ewarn() {
	__elog_base WARN "$*"
	echo -e "$@" | while read -r ; do
		echo " ${PORTAGE_COLOR_WARN}*${PORTAGE_COLOR_NORMAL} ${RC_INDENTATION}${REPLY}"
	done >&2
	return 0
}

# ebuild.sh: EXPORT_FUNCTIONS.
#@line 402
EXPORT_FUNCTIONS() {
	if [[ -z "${ECLASS}" ]]; then
		die "EXPORT_FUNCTIONS without a defined ECLASS"
	fi
	local phase
	for phase; do
		[[ ${phase} =~ ^[a-zA-Z_][a-zA-Z0-9_]*$ ]] || __dv_die "invalid exported phase: ${phase}"
		__dv_export_functions+=" ${phase}"
	done
}

eerror() {
	__elog_base ERROR "$*"
	echo -e "$@" | while read -r ; do
		echo " ${PORTAGE_COLOR_ERR}*${PORTAGE_COLOR_NORMAL} ${RC_INDENTATION}${REPLY}"
	done >&2
	return 0
}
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
# isolated-functions.sh sources bin/version-functions.sh (ver_cut, ver_rs,
# ver_test) when eapi.sh's ___eapi_has_version_functions holds: EAPI is not
# a single digit 0-6. The functions below are that file's, verbatim.
# eapi.sh's test, on the EAPI read from the ebuild's header.
___eapi_has_ver_replacing() { [[ ${1-${__dv_expected_eapi}} != [0-8] ]]; }
if [[ ${__dv_expected_eapi} != [0-6] ]]; then
__ver_parse_range() {
	local range=${1}
	local max=${2}

	[[ ${range} == [0-9]* ]] \
		|| die "${FUNCNAME}: range must start with a number"
	start=${range%-*}
	[[ ${range} == *-* ]] && end=${range#*-} || end=${start}
	if [[ ${end} ]]; then
		[[ ${start} -le ${end} ]] \
			|| die "${FUNCNAME}: end of range must be >= start"
		[[ ${end} -le ${max} ]] || end=${max}
	else
		end=${max}
	fi
}

__ver_split() {
	local v=${1} LC_ALL=C

	comp=()

	# get separators and components
	local s c
	while [[ ${v} ]]; do
		# cut the separator
		s=${v%%[a-zA-Z0-9]*}
		v=${v:${#s}}
		# cut the next component; it can be either digits or letters
		[[ ${v} == [0-9]* ]] && c=${v%%[^0-9]*} || c=${v%%[^a-zA-Z]*}
		v=${v:${#c}}

		comp+=( "${s}" "${c}" )
	done
}

ver_cut() {
	local range=${1}
	local v=${2:-${PV}}
	local start end
	local -a comp

	__ver_split "${v}"
	local max=$((${#comp[@]}/2))
	__ver_parse_range "${range}" "${max}"

	local IFS=
	if [[ ${start} -gt 0 ]]; then
		start=$(( start*2 - 1 ))
	fi
	echo "${comp[*]:start:end*2-start}"
}

ver_rs() {
	local v
	(( ${#} & 1 )) && v=${@: -1} || v=${PV}
	local start end i
	local -a comp

	__ver_split "${v}"
	local max=$((${#comp[@]}/2 - 1))

	while [[ ${#} -ge 2 ]]; do
		__ver_parse_range "${1}" "${max}"
		for (( i = start*2; i <= end*2; i+=2 )); do
			[[ ${i} -eq 0 && -z ${comp[i]} ]] && continue
			comp[i]=${2}
		done
		shift 2
	done

	local IFS=
	echo "${comp[*]}"
}

__ver_compare_int() {
	local a=$1 b=$2 d=$(( ${#1}-${#2} ))

	# Zero-pad to equal length if necessary.
	if [[ ${d} -gt 0 ]]; then
		printf -v b "%0${d}d%s" 0 "${b}"
	elif [[ ${d} -lt 0 ]]; then
		printf -v a "%0$(( -d ))d%s" 0 "${a}"
	fi

	[[ ${a} > ${b} ]] && return 3
	[[ ${a} == "${b}" ]]
}

__ver_compare() {
	local va=${1} vb=${2} a an al as ar b bn bl bs br re LC_ALL=C

	re="^([0-9]+(\.[0-9]+)*)([a-z]?)((_(alpha|beta|pre|rc|p)[0-9]*)*)(-r[0-9]+)?$"

	[[ ${va} =~ ${re} ]] || die "${FUNCNAME}: invalid version: ${va}"
	an=${BASH_REMATCH[1]}
	al=${BASH_REMATCH[3]}
	as=${BASH_REMATCH[4]}
	ar=${BASH_REMATCH[7]}

	[[ ${vb} =~ ${re} ]] || die "${FUNCNAME}: invalid version: ${vb}"
	bn=${BASH_REMATCH[1]}
	bl=${BASH_REMATCH[3]}
	bs=${BASH_REMATCH[4]}
	br=${BASH_REMATCH[7]}

	# Compare numeric components (PMS algorithm 3.2)
	# First component
	__ver_compare_int "${an%%.*}" "${bn%%.*}" || return

	while [[ ${an} == *.* && ${bn} == *.* ]]; do
		# Other components (PMS algorithm 3.3)
		an=${an#*.}
		bn=${bn#*.}
		a=${an%%.*}
		b=${bn%%.*}
		if [[ ${a} == 0* || ${b} == 0* ]]; then
			# Remove any trailing zeros
			[[ ${a} =~ 0+$ ]] && a=${a%"${BASH_REMATCH[0]}"}
			[[ ${b} =~ 0+$ ]] && b=${b%"${BASH_REMATCH[0]}"}
			[[ ${a} > ${b} ]] && return 3
			[[ ${a} < ${b} ]] && return 1
		else
			__ver_compare_int "${a}" "${b}" || return
		fi
	done
	[[ ${an} == *.* ]] && return 3
	[[ ${bn} == *.* ]] && return 1

	# Compare letter components (PMS algorithm 3.4)
	[[ ${al} > ${bl} ]] && return 3
	[[ ${al} < ${bl} ]] && return 1

	# Compare suffixes (PMS algorithm 3.5)
	as=${as#_}${as:+_}
	bs=${bs#_}${bs:+_}
	while [[ -n ${as} && -n ${bs} ]]; do
		# Compare each suffix (PMS algorithm 3.6)
		a=${as%%_*}
		b=${bs%%_*}
		if [[ ${a%%[0-9]*} == "${b%%[0-9]*}" ]]; then
			__ver_compare_int "${a##*[a-z]}" "${b##*[a-z]}" || return
		else
			# Check for p first
			[[ ${a%%[0-9]*} == p ]] && return 3
			[[ ${b%%[0-9]*} == p ]] && return 1
			# Hack: Use that alpha < beta < pre < rc alphabetically
			[[ ${a} > ${b} ]] && return 3 || return 1
		fi
		as=${as#*_}
		bs=${bs#*_}
	done
	if [[ -n ${as} ]]; then
		[[ ${as} == p[_0-9]* ]] && return 3 || return 1
	elif [[ -n ${bs} ]]; then
		[[ ${bs} == p[_0-9]* ]] && return 1 || return 3
	fi

	# Compare revision components (PMS algorithm 3.7)
	__ver_compare_int "${ar#-r}" "${br#-r}" || return

	return 2
}

ver_test() {
	local va op vb

	if [[ $# -eq 3 ]]; then
		va=${1}
		shift
	else
		va=${PVR}
	fi

	[[ $# -eq 2 ]] || die "${FUNCNAME}: bad number of arguments"

	op=${1}
	vb=${2}

	case ${op} in
		-eq|-ne|-lt|-le|-gt|-ge) ;;
		*) die "${FUNCNAME}: invalid operator: ${op}" ;;
	esac

	__ver_compare "${va}" "${vb}"
	test $? "${op}" 2
}

if ___eapi_has_ver_replacing; then
	ver_replacing() {
		case ${EBUILD_PHASE} in
			pretend|setup|preinst|postinst) ;;
			*)
				die "ver_replacing is meaningless in the ${EBUILD_PHASE} phase"
				;;
		esac

		[[ $# -eq 2 ]] || die "Usage: ver_replacing <op> <ver>"

		local v
		for v in ${REPLACING_VERSIONS}; do
			ver_test "${v}" "$@" && return 0
		done
		return 1
	}
fi
fi
unset EAPI DEPEND RDEPEND PDEPEND BDEPEND IDEPEND PROPERTIES RESTRICT
unset INHERITED IUSE REQUIRED_USE ECLASS
#@line 693
source "${EBUILD}" >&2 || die "error sourcing ebuild"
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A depend-phase `die` call stack names the ebuild.sh line of each call
    /// site (isolated-functions.sh `__dump_trace`/`die`: `BASH_LINENO`), so
    /// the driver's call sites are on Portage's bin/ebuild.sh lines:
    /// `__qa_source() {` (ebuild.sh:127) and its `source "$@"` (:130),
    /// inherit's "could not be found" die (:282), its `__qa_source
    /// "${location}"` (:317), its EXPORT_FUNCTIONS check (:377-378),
    /// `EXPORT_FUNCTIONS() {` and its die (:402, :404), and `source
    /// "${EBUILD}"` (:693).
    #[test]
    fn die_call_sites_sit_on_portage_ebuild_sh_lines() {
        let driver = bash_driver();
        let lines: Vec<&str> = driver.lines().collect();
        for (line, text) in [
            (127, "__qa_source() {"),
            (130, "\tbuiltin source \"$@\""),
            (
                282,
                "\t\t[[ -z ${location} ]] && die \"${1}.eclass could not be found by inherit()\"",
            ),
            (
                317,
                "\t\t__qa_source \"${location}\" || die \"died sourcing ${location} in inherit()\"",
            ),
            (
                377,
                "\t\t\t\t\tdeclare -F \"${ECLASS}_${x}\" >/dev/null || \\",
            ),
            (
                378,
                "\t\t\t\t\t\tdie \"EXPORT_FUNCTIONS: ${ECLASS}_${x} is not defined\"",
            ),
            (402, "EXPORT_FUNCTIONS() {"),
            (404, "\t\tdie \"EXPORT_FUNCTIONS without a defined ECLASS\""),
            (
                693,
                "source \"${EBUILD}\" >&2 || die \"error sourcing ebuild\"",
            ),
        ] {
            assert_eq!(lines[line - 1], text, "driver line {line}");
        }
        assert!(!driver.contains(LINE_MARKER));
    }

    #[test]
    fn layout_pads_to_each_marker() {
        assert_eq!(layout_driver("a\n#@line 4\nb\n"), "a\n\n\nb\n");
        // A marker already passed adds nothing.
        assert_eq!(layout_driver("a\nb\n#@line 1\nc\n"), "a\nb\nc\n");
    }
}
