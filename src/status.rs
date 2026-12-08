//! `emerge --status`: read the status snapshots running emerge processes
//! publish with FEATURES="observability" and render them.
//!
//! Reference: `lib/_emerge/_observability.py` (`read_snapshots`,
//! `missing_feature_hint`, `format_snapshots`) and the `status` branch of
//! `_emerge.main.emerge_main`, Portage 3.0.83. Only the reading side is
//! ported; diverge's scheduler does not publish snapshots.

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value};

/// `status_dir(portage.const.EPREFIX)`: `PORTAGE_RUN_PATH`. The constant
/// EPREFIX is the one Portage was installed with (empty outside a prefix
/// install), not `PORTAGE_OVERRIDE_EPREFIX`.
pub const STATUS_DIR: &str = "/run/portage";

/// `NOT_ENABLED_HINT`.
pub const NOT_ENABLED_HINT: &str = "Nothing to report. Note that emerge only publishes status when it is \
started with FEATURES=\"observability\"; see make.conf(5).\n";

/// `_SOCKET_TIMEOUT`: how long to wait for one emerge to answer on its socket.
const SOCKET_TIMEOUT: Duration = Duration::from_millis(500);

/// A snapshot object as an emerge published it.
pub type Snapshot = Map<String, Value>;

/// `read_snapshots`: every live emerge's snapshot under `dir`, ordered by pid.
/// Each emerge's socket is tried first; its status file is the fallback.
pub fn read_snapshots(dir: &Path) -> Vec<Snapshot> {
    let mut by_pid = std::collections::BTreeMap::new();
    for path in status_paths(dir, ".sock") {
        if let Some(snapshot) = read_socket_snapshot(&path)
            && let Some(pid) = live_pid(&snapshot, &path)
        {
            by_pid.insert(pid, snapshot);
        }
    }
    for path in status_paths(dir, ".json") {
        if status_path_pid(&path).is_some_and(|pid| by_pid.contains_key(&pid)) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(Value::Object(snapshot)) = serde_json::from_str(&text)
            && let Some(pid) = live_pid(&snapshot, &path)
        {
            by_pid.insert(pid, snapshot);
        }
    }
    by_pid.into_values().collect()
}

/// `missing_feature_hint` as `emerge --status` calls it: the hint whenever
/// nothing was read. It looks FEATURES up in `portage.settings`, but
/// `bin/emerge` runs `portage._disable_legacy_globals()` first, which deletes
/// that global, so it always sees no FEATURES at all.
pub fn missing_feature_hint(snapshots: &[Snapshot]) -> Option<&'static str> {
    snapshots.is_empty().then_some(NOT_ENABLED_HINT)
}

/// `format_snapshots`: the human-readable table.
pub fn format_snapshots(snapshots: &[Snapshot]) -> String {
    if snapshots.is_empty() {
        return "No emerge processes are currently running.\n".to_string();
    }
    let mut lines = Vec::new();
    for snapshot in snapshots {
        let empty = Map::new();
        let jobs = snapshot
            .get("jobs")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let job = |key: &str| jobs.get(key).map_or_else(|| "0".to_string(), py_str);
        lines.push(format!(
            "emerge[{}]: {} running, {}/{} done, {} failed",
            snapshot
                .get("emerge_pid")
                .map_or_else(|| "?".to_string(), py_str),
            job("running"),
            job("completed"),
            job("total"),
            job("failed"),
        ));
        let tasks = snapshot.get("tasks").and_then(Value::as_array);
        for task in tasks.into_iter().flatten().filter_map(Value::as_object) {
            let elapsed = match task.get("elapsed").and_then(Value::as_f64) {
                Some(elapsed) => format!("{}s", (elapsed.trunc() as i64).max(0)),
                None => "-".to_string(),
            };
            let phase = [task.get("phase"), task.get("kind")]
                .into_iter()
                .flatten()
                .find(|value| py_truthy(value))
                .map_or_else(|| "-".to_string(), py_str);
            let cpv = task.get("cpv").map_or_else(|| "?".to_string(), py_str);
            let mut line = format!("  {cpv:<45} {phase:<10} {elapsed:>7}");
            let rendered = format_resources(
                task.get("resources").and_then(Value::as_object),
                task.get("build_elapsed").and_then(Value::as_f64),
            );
            if !rendered.is_empty() {
                line.push_str(&format!("  [{rendered}]"));
            }
            lines.push(line);
        }
    }
    lines.join("\n") + "\n"
}

/// `format_resources`: cgroup counters as "Label: value" pairs.
fn format_resources(resources: Option<&Snapshot>, build_elapsed: Option<f64>) -> String {
    const FIELDS: [(&str, &str); 8] = [
        ("cpu_usec", "CPU"),
        ("mem_current", "Mem"),
        ("mem_peak", "MaxMem"),
        ("mem_swap_current", "Swap"),
        ("mem_swap_peak", "MaxSwap"),
        ("mem_zswap_current", "ZSwap"),
        ("io_read_bytes", "I/O R"),
        ("io_write_bytes", "I/O W"),
    ];
    let Some(resources) = resources else {
        return String::new();
    };
    FIELDS
        .iter()
        .filter_map(|(key, label)| {
            let value = resources.get(*key)?.as_f64()?;
            let rendered = if *key == "cpu_usec" {
                format_cpu(value, build_elapsed)
            } else {
                bytes_to_human(value)
            };
            Some(format!("{label}: {rendered}"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `_format_cpu`: CPU seconds, with the build's average parallelism when its
/// duration is known and positive.
fn format_cpu(cpu_usec: f64, build_elapsed: Option<f64>) -> String {
    let cpu_s = cpu_usec / 1e6;
    match build_elapsed.filter(|elapsed| *elapsed > 0.0) {
        Some(elapsed) => format!("{cpu_s:.2}s ({:.2}x)", cpu_s / elapsed),
        None => format!("{cpu_s:.2}s"),
    }
}

/// `portage.util.human_readable.bytes_to_human` with two decimal places.
fn bytes_to_human(mut size: f64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut unit = UNITS[0];
    for candidate in UNITS {
        unit = candidate;
        if size < 1024.0 || candidate == "PiB" {
            break;
        }
        size /= 1024.0;
    }
    format!("{size:.2} {unit}")
}

/// The `emerge-*<suffix>` entries of `dir` (`glob.glob`).
fn status_paths(dir: &Path, suffix: &str) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.len() >= "emerge-".len() + suffix.len()
                && name.starts_with("emerge-")
                && name.ends_with(suffix)
        })
        .map(|entry| entry.path())
        .collect()
}

/// `_read_socket_snapshot`: the first line an emerge's socket sends, parsed.
fn read_socket_snapshot(path: &Path) -> Option<Snapshot> {
    let stream = UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(SOCKET_TIMEOUT)).ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    match serde_json::from_str(&line).ok()? {
        Value::Object(snapshot) => Some(snapshot),
        _ => None,
    }
}

/// `_status_path_pid`: the pid in an `emerge-<pid>.{json,sock}` name.
fn status_path_pid(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let stem = name.rsplit_once('.').map_or("", |(stem, _)| stem);
    let (prefix, pid) = stem.split_once('-')?;
    (prefix == "emerge" && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        .then(|| pid.parse().ok())
        .flatten()
}

/// `_snapshot_is_live`: the snapshot's pid when it names the path it was
/// published under and that process still exists.
fn live_pid(snapshot: &Snapshot, path: &Path) -> Option<u64> {
    let pid = snapshot
        .get("emerge_pid")?
        .as_u64()
        .filter(|pid| *pid > 0)?;
    (Some(pid) == status_path_pid(path) && pid_alive(pid)).then_some(pid)
}

/// `_pid_alive`: only "no such process" means dead.
fn pid_alive(pid: u64) -> bool {
    use std::os::raw::c_int;

    unsafe extern "C" {
        fn kill(pid: c_int, signal: c_int) -> c_int;
    }
    let Ok(pid) = c_int::try_from(pid) else {
        return false;
    };
    // SAFETY: signal zero only checks that the process exists.
    if unsafe { kill(pid, 0) } == 0 {
        return true;
    }
    const ESRCH: i32 = 3;
    std::io::Error::last_os_error().raw_os_error() != Some(ESRCH)
}

/// Python's `str()` of a JSON value.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

/// Python truthiness of a JSON value.
fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn snapshot(value: Value) -> Snapshot {
        match value {
            Value::Object(map) => map,
            _ => unreachable!("test snapshots are objects"),
        }
    }

    // _observability.format_snapshots / format_resources / bytes_to_human.
    #[test]
    fn formats_snapshot_table() {
        let snapshots = [snapshot(json!({
            "emerge_pid": 42,
            "jobs": {"running": 2, "completed": 1, "total": 5, "failed": 0},
            "tasks": [
                {"cpv": "dev-libs/foo-1", "phase": "compile", "kind": "build",
                 "elapsed": 12.9, "build_elapsed": 10.0,
                 "resources": {"cpu_usec": 20_000_000, "mem_peak": 1_572_864,
                               "io_write_bytes": 0}},
                {"cpv": "app-misc/bar-2", "phase": null, "kind": "merge", "elapsed": null}
            ]
        }))];
        assert_eq!(
            format_snapshots(&snapshots),
            "emerge[42]: 2 running, 1/5 done, 0 failed\n\
             \x20 dev-libs/foo-1                                compile        12s  \
             [CPU: 20.00s (2.00x), MaxMem: 1.50 MiB, I/O W: 0.00 B]\n\
             \x20 app-misc/bar-2                                merge            -\n"
        );
        assert_eq!(
            format_snapshots(&[]),
            "No emerge processes are currently running.\n"
        );
    }

    // _observability.missing_feature_hint, with the empty FEATURES bin/emerge
    // leaves it.
    #[test]
    fn hint_only_without_snapshots() {
        assert_eq!(missing_feature_hint(&[]), Some(NOT_ENABLED_HINT));
        assert_eq!(missing_feature_hint(&[snapshot(json!({}))]), None);
    }

    // _observability.read_snapshots: the status-file fallback and the
    // liveness check (pid must match the file name and be running).
    #[test]
    fn reads_live_status_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let own = std::process::id();
        std::fs::write(
            dir.path().join(format!("emerge-{own}.json")),
            format!("{{\"type\": \"snapshot\", \"emerge_pid\": {own}}}\n"),
        )
        .unwrap();
        // Published under another pid's name.
        std::fs::write(
            dir.path().join("emerge-1.json"),
            format!("{{\"emerge_pid\": {own}}}"),
        )
        .unwrap();
        std::fs::write(dir.path().join("emerge-x.json"), "not json").unwrap();
        let snapshots = read_snapshots(dir.path());
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0]["emerge_pid"], json!(own));
        assert!(read_snapshots(&dir.path().join("missing")).is_empty());
    }

    // _observability.read_snapshots: an emerge's socket answers before its
    // status file is read.
    #[test]
    fn prefers_the_socket_snapshot() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let own = std::process::id();
        let listener =
            std::os::unix::net::UnixListener::bind(dir.path().join(format!("emerge-{own}.sock")))
                .unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            writeln!(conn, "{{\"emerge_pid\": {own}, \"from\": \"socket\"}}").unwrap();
        });
        std::fs::write(
            dir.path().join(format!("emerge-{own}.json")),
            format!("{{\"emerge_pid\": {own}, \"from\": \"file\"}}"),
        )
        .unwrap();
        let snapshots = read_snapshots(dir.path());
        server.join().unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0]["from"], json!("socket"));
    }
}
