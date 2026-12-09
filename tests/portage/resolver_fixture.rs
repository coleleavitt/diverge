//! Shared fixture builders for resolver/depgraph parity tests.
//!
//! These construct an in-memory [`PackageDb`] the way upstream's
//! ResolverPlayground builds `fakedbapi` stores: a cpv plus metadata with a
//! default SLOT/KEYWORDS and a set of dependency strings.
//!
//! Included via `#[path]` into multiple test files; not every file uses every
//! helper, so individual unused helpers are allowed.

use diverge::dbapi::{PackageDb, PackageMetadata};

/// Builds package metadata with SLOT=0, KEYWORDS=x86, EAPI=7 and the given
/// dependency variables (e.g. `[("RDEPEND", "dev-libs/B")]`).
#[allow(dead_code)]
pub fn pkg(deps: &[(&str, &str)]) -> PackageMetadata {
    let mut meta = PackageMetadata {
        slot: Some("0".to_string()),
        sub_slot: None,
        repo: Some("test_repo".to_string()),
        eapi: Some("7".to_string()),
        iuse: Vec::new(),
        use_enabled: Vec::new(),
        keywords: vec!["x86".to_string()],
        deps: Default::default(),
    };
    for (k, v) in deps {
        meta.deps.insert((*k).to_string(), (*v).to_string());
    }
    meta
}

/// Builds metadata with an explicit SLOT (and optional sub-slot via `slot/sub`).
#[allow(dead_code)]
pub fn pkg_slot(slot: &str, deps: &[(&str, &str)]) -> PackageMetadata {
    let mut meta = pkg(deps);
    match slot.split_once('/') {
        Some((s, sub)) => {
            meta.slot = Some(s.to_string());
            meta.sub_slot = Some(sub.to_string());
        }
        None => meta.slot = Some(slot.to_string()),
    }
    meta
}

/// Builds a [`PackageDb`] from `(cpv, metadata)` entries.
#[allow(dead_code)]
pub fn db(entries: &[(&str, PackageMetadata)]) -> PackageDb {
    let mut db = PackageDb::new();
    for (cpv, meta) in entries {
        db.insert(*cpv, meta.clone());
    }
    db
}

/// Resolves `args` (emerge arguments, options included) the way upstream's
/// `ResolverPlayground.run_TestCase` does: through emerge's whole depgraph
/// run, `_backtrack_depgraph` and its `Backtracker` included
/// (`Session::resolve`), with `world` as the @selected set, ARCH and
/// ACCEPT_KEYWORDS x86.
#[allow(dead_code)]
pub fn playground_resolve(
    available: PackageDb,
    installed: PackageDb,
    world: &[&str],
    args: &[&str],
) -> diverge::depgraph::ResolveOutcome {
    let root = tempfile::tempdir().unwrap();
    let world_file = root.path().join("var/lib/portage/world");
    std::fs::create_dir_all(world_file.parent().unwrap()).unwrap();
    std::fs::write(
        &world_file,
        world
            .iter()
            .map(|atom| format!("{atom}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let session = diverge::session::Session {
        config_root: root.path().to_path_buf(),
        eroot: root.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: std::collections::HashMap::from([
            ("ARCH".to_string(), "x86".to_string()),
            ("ACCEPT_KEYWORDS".to_string(), "x86".to_string()),
        ]),
        available,
        installed,
        profile: None,
        repos: Vec::new(),
    };
    let request = diverge::cli::EmergeRequest::parse(args.iter().copied()).unwrap();
    session.resolve(&request)
}
