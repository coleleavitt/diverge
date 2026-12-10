//! theseus port adapter: diverge's side of the shadow-parity harness.
//!
//! Reads one case per line (JSON) on stdin and writes one JSON line per case,
//! in the same step/piece format as `theseus/legacy/portage_adapter.py`:
//!
//! ```text
//! {"steps":[{"step":"<name>","pieces":[{"label":"<name>","text":"<exact>"}]}]}
//! ```
//!
//! A `resolve` case is written to disk by Portage's own ResolverPlayground
//! (the adapter's `--materialize` mode), so diverge loads exactly the files
//! Portage resolved: `Session::load` reads make.conf, the profile, repos.conf,
//! the repository and the vdb, `EmergeRequest::parse` reads the arguments, and
//! `Session::resolve` builds the plan. This file only projects diverge's
//! answers into text; the behavior under test lives in `src/`.
//!
//! An `emerge` case runs diverge's binary as a process on the same tree (this
//! executable in `--emerge` mode, which does what `src/main.rs` does), with
//! the environment Portage's emerge gets, and reports stdout, the exit code
//! and stderr.
#![forbid(unsafe_code)]

use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use diverge::atom::{AtomParseOptions, Blocker};
use diverge::cli::{EmergeAction, EmergeRequest};
use diverge::session::Session;
use serde_json::{Value, json};

const LEGACY_ADAPTER: &str = "theseus/legacy/portage_adapter.py";

fn piece(label: &str, text: impl Into<String>) -> Value {
    json!({ "label": label, "text": text.into() })
}

fn step(name: &str, pieces: Vec<Value>) -> Value {
    json!({ "step": name, "pieces": pieces })
}

fn text_field<'a>(case: &'a Value, key: &str) -> Result<&'a str, String> {
    case.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("case has no string field {key:?}"))
}

fn run_vercmp(case: &Value) -> Result<Vec<Value>, String> {
    let a = text_field(case, "a")?;
    let b = text_field(case, "b")?;
    // Portage's vercmp answers None when either side is not a version.
    let sign = match diverge::version::vercmp_checked(a, b) {
        None => "None",
        Some(std::cmp::Ordering::Less) => "-1",
        Some(std::cmp::Ordering::Equal) => "0",
        Some(std::cmp::Ordering::Greater) => "1",
    };
    Ok(vec![step("vercmp", vec![piece("sign", sign)])])
}

fn run_atom(case: &Value) -> Result<Vec<Value>, String> {
    let input = text_field(case, "atom")?;
    let options = AtomParseOptions {
        allow_wildcard: false,
        allow_repo: true,
    };
    let Ok(atom) = diverge::atom::Atom::parse_with_options(input, options) else {
        return Ok(vec![step("atom", vec![piece("valid", "false")])]);
    };
    let blocker = match atom.blocker {
        Some(Blocker::Strong) => "!!",
        Some(Blocker::Weak) => "!",
        None => "",
    };
    let pieces = vec![
        piece("valid", "true"),
        piece("str", atom.to_string()),
        piece("cp", atom.cp()),
        piece("cpv", atom.cpv()),
        piece(
            "operator",
            atom.operator.map(|op| op.as_portage_str()).unwrap_or(""),
        ),
        piece("version", atom.portage_version().unwrap_or_default()),
        piece("slot", atom.slot().unwrap_or("")),
        piece("sub_slot", atom.sub_slot().unwrap_or("")),
        piece("slot_operator", atom.slot_operator().unwrap_or("")),
        piece("repo", atom.repo.clone().unwrap_or_default()),
        piece("blocker", blocker),
        piece("use", atom.use_deps.clone().unwrap_or_default()),
    ];
    Ok(vec![step("atom", pieces)])
}

/// Portage's name for an action (`parse_opts`'s first value); a merge is no action.
fn action_name(action: EmergeAction) -> &'static str {
    match action {
        EmergeAction::Merge => "",
        EmergeAction::Deselect => "deselect",
        EmergeAction::Sync => "sync",
        EmergeAction::Metadata => "metadata",
        EmergeAction::Search => "search",
        EmergeAction::Info => "info",
        EmergeAction::Depclean => "depclean",
        EmergeAction::Unmerge => "unmerge",
        EmergeAction::Prune => "prune",
        EmergeAction::Clean => "clean",
        EmergeAction::RageClean => "rage-clean",
        EmergeAction::Config => "config",
        EmergeAction::ListSets => "list-sets",
        EmergeAction::CheckNews => "check-news",
        EmergeAction::Regen => "regen",
        EmergeAction::Version => "version",
        EmergeAction::Help => "help",
        EmergeAction::Moo => "moo",
        EmergeAction::Status => "status",
    }
}

/// The long-lived `--materialize` process: a case in, an EPREFIX out.
struct Materializer {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Materializer {
    fn start() -> Result<Self, String> {
        let mut child = Command::new("python3")
            .arg(LEGACY_ADAPTER)
            .arg("--materialize")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start {LEGACY_ADAPTER}: {e}"))?;
        let stdin = child.stdin.take().ok_or("materializer has no stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("materializer has no stdout")?);
        Ok(Self {
            _child: child,
            stdin,
            stdout,
        })
    }

    /// `case` is the case line as theseus sent it: re-serializing a parsed
    /// `Value` would sort its keys, and ResolverPlayground writes an
    /// ebuild's variables in the case's key order (the vdb compares the
    /// ebuild file).
    fn materialize(&mut self, case: &str) -> Result<Materialized, String> {
        writeln!(self.stdin, "{}", case.trim()).map_err(|e| e.to_string())?;
        self.stdin.flush().map_err(|e| e.to_string())?;
        let mut line = String::new();
        self.stdout
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        let answer: Value = serde_json::from_str(&line)
            .map_err(|e| format!("materializer answered {line:?}: {e}"))?;
        if let Some(crash) = answer.get("crash").and_then(Value::as_str) {
            return Err(format!("materialize: {crash}"));
        }
        let eprefix = answer
            .get("eprefix")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or_else(|| format!("materializer answered {line:?}"))?;
        let env = answer
            .get("env")
            .and_then(Value::as_object)
            .map(|vars| {
                vars.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        // The host snapshot is shared: it is kept after the case.
        let keep = answer.get("keep").and_then(Value::as_bool).unwrap_or(false);
        // A merge case runs inside the sandbox command the legacy uses.
        let wrap = answer
            .get("wrap")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Materialized {
            eprefix,
            env,
            keep,
            wrap,
        })
    }

    /// The steps of a merge the port ran in `eprefix`: the legacy adapter reads
    /// the tree and normalizes the output exactly as for its own merge.
    fn merge_state(
        &mut self,
        eprefix: &Path,
        code: &str,
        stdout: &str,
        stderr: &str,
        config_state: bool,
    ) -> Result<Vec<Value>, String> {
        self.read_state(&json!({
            "kind": "merge-state",
            "eprefix": eprefix.to_string_lossy(),
            "code": code,
            "stdout": stdout,
            "stderr": stderr,
            "config_state": config_state,
        }))
    }

    /// The config step of a command the port ran in `eprefix`: the legacy
    /// adapter reads the tree's etc/portage exactly as for its own run.
    fn config_state(&mut self, eprefix: &Path) -> Result<Vec<Value>, String> {
        self.read_state(&json!({
            "kind": "config-state",
            "eprefix": eprefix.to_string_lossy(),
        }))
    }

    /// Asks the legacy adapter to read a tree the port left.
    fn read_state(&mut self, request: &Value) -> Result<Vec<Value>, String> {
        writeln!(self.stdin, "{request}").map_err(|e| e.to_string())?;
        self.stdin.flush().map_err(|e| e.to_string())?;
        let mut line = String::new();
        self.stdout
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        let answer: Value = serde_json::from_str(&line)
            .map_err(|e| format!("tree state answered {line:?}: {e}"))?;
        if let Some(crash) = answer.get("crash").and_then(Value::as_str) {
            return Err(format!("tree state: {crash}"));
        }
        answer
            .get("steps")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| format!("tree state answered {line:?}"))
    }
}

/// A case written to disk, and the environment an emerge process gets for it.
struct Materialized {
    eprefix: PathBuf,
    env: Vec<(String, String)>,
    keep: bool,
    /// The sandbox command (bubblewrap) a merge runs under, if any.
    wrap: Vec<String>,
}

/// Removes a materialized tree when the case is done, whatever happened.
struct Tree(PathBuf);

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// ResolverPlayground's `_mergelist_str` for one merge list entry
/// (ResolverPlayground.py:1338-1362): a binary package merge is
/// `[binary]` (`[binary,remote]` from a binhost), with `-<build id>`.
fn mergelist_str(
    entry: &str,
    sources: &std::collections::HashMap<String, diverge::depgraph::ResolvedPackageSource>,
) -> String {
    match sources.get(entry) {
        Some(diverge::depgraph::ResolvedPackageSource::Binary {
            build_id, remote, ..
        }) => {
            let desc = if *remote { "binary,remote" } else { "binary" };
            let build_id = build_id.map(|id| format!("-{id}")).unwrap_or_default();
            format!("[{desc}]{entry}{build_id}")
        }
        _ => entry.to_string(),
    }
}

fn lines(items: &[String]) -> String {
    items.join("\n")
}

fn run_resolve(
    case: &Value,
    raw_case: &str,
    materializer: &mut Materializer,
) -> Result<Vec<Value>, String> {
    let args: Vec<String> = case
        .get("args")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let tree = Tree(materializer.materialize(raw_case)?.eprefix);
    let root: &Path = &tree.0;

    let request = EmergeRequest::parse(args.iter().map(String::as_str))
        .map_err(|e| format!("EmergeRequest::parse: {e:?}"))?;
    let mut steps = vec![step(
        "request",
        vec![
            piece("action", action_name(request.action)),
            piece("atoms", lines(&request.raw_args)),
        ],
    )];

    let session = Session::load(root, root).map_err(|e| format!("Session::load: {e}"))?;
    let state = session.resolve_with_autounmask_state(&request);
    let (outcome, has_mergelist) = (&state.outcome, state.has_mergelist);
    let success = outcome.error.is_none();
    steps.push(step(
        "resolve",
        vec![piece("success", if success { "true" } else { "false" })],
    ));
    // Portage has no merge list when the graph could not be serialized.
    let mergelist = if !success && outcome.mergelist.is_empty() && !has_mergelist {
        "None".to_string()
    } else {
        lines(
            &outcome
                .mergelist
                .iter()
                .map(|entry| mergelist_str(entry, &state.merge_sources))
                .collect::<Vec<_>>(),
        )
    };
    steps.push(step("mergelist", vec![piece("mergelist", mergelist)]));
    let mut unstable = outcome.unstable_keywords.clone();
    unstable.sort();
    let mut p_mask = outcome.p_mask_changes.clone();
    p_mask.sort();
    steps.push(step(
        "autounmask",
        vec![
            piece("unstable_keywords", lines(&unstable)),
            piece("use_changes", use_change_lines(&state.use_changes)),
            piece("p_mask_changes", lines(&p_mask)),
        ],
    ));
    Ok(steps)
}

/// The `use_changes` piece as theseus/legacy/portage_adapter.py writes it:
/// one line per cpv in sorted order, the cpv then each flag in sorted order,
/// prefixed with `-` when autounmask disables it.
fn use_change_lines(changes: &diverge::depgraph::UseChanges) -> String {
    changes
        .iter()
        .map(|(cpv, flags)| {
            let mut line = cpv.clone();
            for (flag, on) in flags {
                line.push(' ');
                if !on {
                    line.push('-');
                }
                line.push_str(flag);
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Writes `took <seconds> s` as `took ? s`, as the legacy adapter does:
/// wall-clock timings are not behavior.
fn mask_timings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("took ") {
        let (head, tail) = rest.split_at(at + "took ".len());
        out.push_str(head);
        let digits = tail
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(tail.len());
        let number = &tail[..digits];
        let valid = !number.is_empty()
            && number.starts_with(|c: char| c.is_ascii_digit())
            && number.matches('.').count() <= 1
            && !number.ends_with('.');
        if valid && tail[digits..].starts_with(" s") {
            out.push('?');
            rest = &tail[digits..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Writes the line numbers of `ebuild.sh` and `environment` call-stack
/// frames and the ` * Working directory: '...'` value of a depend-phase die
/// report as `?`, as the legacy adapter does: they locate the legacy's own
/// installation (its bin/ebuild.sh, PORTAGE_PYM_PATH, and the
/// installation-specific variables and functions of its saved
/// environment), which diverge's driver cannot share.
fn mask_legacy_install(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, end) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        if body.starts_with(" * Working directory: '") && body.ends_with('\'') {
            out.push_str(" * Working directory: '?'");
        } else if let Some((at, marker)) = ["ebuild.sh, line ", "environment, line "]
            .into_iter()
            .find_map(|marker| body.find(marker).map(|at| (at, marker)))
        {
            let after = &body[at + marker.len()..];
            let spaces = after.len() - after.trim_start_matches(' ').len();
            let digits = after[spaces..]
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(after.len() - spaces);
            if digits > 0 && after[spaces + digits..].starts_with(':') {
                out.push_str(&body[..at + marker.len() + spaces]);
                out.push('?');
                out.push_str(&after[spaces + digits..]);
            } else {
                out.push_str(body);
            }
        } else {
            out.push_str(body);
        }
        out.push_str(end);
    }
    out
}

fn case_args(case: &Value) -> Vec<String> {
    case.get("args")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// diverge's binary as a user runs it, on the case's tree: this executable
/// re-run in `--emerge` mode, which is `src/main.rs` exactly.
fn run_emerge(
    case: &Value,
    raw_case: &str,
    materializer: &mut Materializer,
) -> Result<Vec<Value>, String> {
    let tree = materializer.materialize(raw_case)?;
    let _cleanup = (!tree.keep).then(|| Tree(tree.eprefix.clone()));
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    // A "config_state" case runs inside the sandbox the legacy uses (only
    // the tree is writable), as a merge does.
    let mut argv: Vec<std::ffi::OsString> = tree.wrap.iter().map(Into::into).collect();
    argv.push(exe.into_os_string());
    argv.push("--emerge".into());
    argv.extend(case_args(case).into_iter().map(Into::into));
    let output = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(&tree.eprefix)
        .env_clear()
        .envs(tree.env.iter().map(|(k, v)| (k, v)))
        // An instrumented build (the coverage loop) keeps the child's counts.
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("spawn diverge: {e}"))?;
    let prefix = tree.eprefix.to_string_lossy().into_owned();
    let normalize = |bytes: &[u8]| {
        mask_legacy_install(&mask_timings(
            &String::from_utf8_lossy(bytes).replace(&prefix, "${EPREFIX}"),
        ))
    };
    // A signal death has no code; Python reports it as -signal.
    let code = output.status.code().map_or_else(
        || {
            use std::os::unix::process::ExitStatusExt;
            format!("-{}", output.status.signal().unwrap_or(0))
        },
        |code| code.to_string(),
    );
    let mut steps = vec![
        step("stdout", vec![piece("stdout", normalize(&output.stdout))]),
        step("exit", vec![piece("code", code)]),
        step("stderr", vec![piece("stderr", normalize(&output.stderr))]),
    ];
    if case.get("config_state").and_then(Value::as_bool) == Some(true) {
        steps.extend(materializer.config_state(&tree.eprefix)?);
    }
    Ok(steps)
}

/// diverge merging for real (no --pretend) into the case's tree, inside the
/// same sandbox as the legacy; the result is read back by the legacy adapter.
fn run_merge(
    case: &Value,
    raw_case: &str,
    materializer: &mut Materializer,
) -> Result<Vec<Value>, String> {
    let tree = materializer.materialize(raw_case)?;
    let _cleanup = Tree(tree.eprefix.clone());
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let emerge = |args: Vec<String>| {
        let mut argv: Vec<std::ffi::OsString> = tree.wrap.iter().map(Into::into).collect();
        argv.push(exe.clone().into_os_string());
        argv.push("--emerge".into());
        argv.extend(args.into_iter().map(Into::into));
        Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&tree.eprefix)
            .env_clear()
            .envs(tree.env.iter().map(|(k, v)| (k, v)))
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("spawn diverge: {e}"))
    };
    // The commands that set the tree up (a failed merge that --resume
    // continues): run first, in order, their output and exit code dropped.
    let before = case.get("before").and_then(Value::as_array);
    for args in before.into_iter().flatten().filter_map(Value::as_array) {
        emerge(
            args.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect(),
        )?;
    }
    let output = emerge(case_args(case))?;
    let code = output.status.code().map_or_else(
        || {
            use std::os::unix::process::ExitStatusExt;
            format!("-{}", output.status.signal().unwrap_or(0))
        },
        |code| code.to_string(),
    );
    materializer.merge_state(
        &tree.eprefix,
        &code,
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
        case.get("config_state").and_then(Value::as_bool) == Some(true),
    )
}

fn answer(line: &str, materializer: &mut Option<Materializer>) -> Value {
    let result = serde_json::from_str::<Value>(line)
        .map_err(|e| format!("case is not JSON: {e}"))
        .and_then(|case| match case.get("kind").and_then(Value::as_str) {
            Some("vercmp") => run_vercmp(&case),
            Some("atom") => run_atom(&case),
            // "host": an emerge command on the copy of this machine (theseus/host_snapshot.sh).
            Some(kind @ ("resolve" | "emerge" | "host" | "merge")) => {
                if materializer.is_none() {
                    *materializer = Some(Materializer::start()?);
                }
                let m = materializer.as_mut().ok_or("no materializer")?;
                let r = match kind {
                    "resolve" => run_resolve(&case, line, m),
                    "merge" => run_merge(&case, line, m),
                    _ => run_emerge(&case, line, m),
                };
                if r.is_err() {
                    // A broken pipe or a stuck child is not carried into the next case.
                    *materializer = None;
                }
                r
            }
            other => Err(format!("unknown case kind {other:?}")),
        });
    match result {
        Ok(steps) => json!({ "steps": steps }),
        Err(crash) => json!({ "crash": crash }),
    }
}

/// `--emerge <args>`: what `src/main.rs` does, for `run_emerge`.
fn emerge_main(args: Vec<String>) -> ! {
    let runtime = match diverge::runtime::build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("diverge: cannot start the async runtime: {error}");
            std::process::exit(1);
        }
    };
    let _entered = runtime.enter();
    runtime.spawn(exit_when_orphaned());
    match diverge::run(args) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprint!("{}", error.stderr_text());
            std::process::exit(error.exit_code());
        }
    }
}

/// Ends this `--emerge` child once the adapter that spawned it is gone. The
/// harness kills the adapter when a case runs past its timeout; the child
/// would otherwise keep resolving, reparented to init.
async fn exit_when_orphaned() {
    let parent = std::os::unix::process::parent_id();
    let mut ticks = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        ticks.tick().await;
        if std::os::unix::process::parent_id() != parent {
            std::process::exit(137);
        }
    }
}

fn main() -> io::Result<()> {
    let mut argv = std::env::args().skip(1);
    if argv.next().as_deref() == Some("--emerge") {
        emerge_main(argv.collect());
    }
    let stdin = io::stdin();
    let mut out = BufWriter::new(io::stdout().lock());
    let mut materializer = None;
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let value = answer(&line, &mut materializer);
        writeln!(out, "{value}")?;
        out.flush()?;
    }
    Ok(())
}
