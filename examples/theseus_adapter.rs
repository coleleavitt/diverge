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
    let sign = if !diverge::version::is_version(a) || !diverge::version::is_version(b) {
        "None"
    } else {
        match diverge::version::vercmp(a, b) {
            std::cmp::Ordering::Less => "-1",
            std::cmp::Ordering::Equal => "0",
            std::cmp::Ordering::Greater => "1",
        }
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
        piece("version", atom.version.clone().unwrap_or_default()),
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

    fn materialize(&mut self, case: &Value) -> Result<PathBuf, String> {
        writeln!(self.stdin, "{case}").map_err(|e| e.to_string())?;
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
        answer
            .get("eprefix")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or_else(|| format!("materializer answered {line:?}"))
    }
}

/// Removes a materialized tree when the case is done, whatever happened.
struct Tree(PathBuf);

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn lines(items: &[String]) -> String {
    items.join("\n")
}

fn run_resolve(case: &Value, materializer: &mut Materializer) -> Result<Vec<Value>, String> {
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
    let tree = Tree(materializer.materialize(case)?);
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
    let outcome = session.resolve(&request);
    let success = outcome.error.is_none();
    steps.push(step(
        "resolve",
        vec![piece("success", if success { "true" } else { "false" })],
    ));
    // Portage has no merge list when the graph could not be serialized.
    let mergelist = if !success && outcome.mergelist.is_empty() {
        "None".to_string()
    } else {
        lines(&outcome.mergelist)
    };
    steps.push(step("mergelist", vec![piece("mergelist", mergelist)]));
    let mut unstable = outcome.unstable_keywords.clone();
    unstable.sort();
    steps.push(step(
        "autounmask",
        vec![
            piece("unstable_keywords", lines(&unstable)),
            piece("use_changes", ""),
            piece("p_mask_changes", ""),
        ],
    ));
    Ok(steps)
}

fn answer(line: &str, materializer: &mut Option<Materializer>) -> Value {
    let result = serde_json::from_str::<Value>(line)
        .map_err(|e| format!("case is not JSON: {e}"))
        .and_then(|case| match case.get("kind").and_then(Value::as_str) {
            Some("vercmp") => run_vercmp(&case),
            Some("atom") => run_atom(&case),
            Some("resolve") => {
                if materializer.is_none() {
                    *materializer = Some(Materializer::start()?);
                }
                let m = materializer.as_mut().ok_or("no materializer")?;
                let r = run_resolve(&case, m);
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

fn main() -> io::Result<()> {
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
