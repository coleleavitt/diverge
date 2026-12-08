//! Repository metadata is read on demand.
//!
//! Portage's portdbapi lists a repository's cpvs from the ebuild file names
//! (`cp_list`) and reads an ebuild's metadata only when `aux_get` asks for
//! it (`portage/dbapi/porttree.py`), so `--pretend --nodeps <atom>` touches
//! the metadata of that atom's package alone, even in an overlay that ships
//! no metadata/md5-cache. diverge keeps that shape: an unvisited package's
//! metadata is never evaluated, and whole-tree views still see every ebuild.

use std::fs;
use std::path::Path;

use diverge::cli::EmergeRequest;
use diverge::session::Session;

fn write(path: &Path, c: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, c).unwrap();
}

fn tree(root: &Path) {
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(&root.join("var/db/repos/main/profiles/repo_name"), "main\n");
    write(
        &root.join("etc/portage/repos.conf"),
        &format!(
            "[main]\nlocation = {}\n",
            root.join("var/db/repos/main").display()
        ),
    );
    for (cpv, rdepend) in [
        ("sys-apps/alpha-1", "sys-libs/beta"),
        ("sys-apps/alpha-2", "sys-libs/beta"),
        ("sys-libs/beta-1", ""),
        ("sys-libs/gamma-3", ""),
        ("media-gfx/delta-0.5", "sys-libs/gamma"),
    ] {
        let (cp, ver) = cpv.rsplit_once('-').unwrap();
        let pkg = cp.rsplit_once('/').unwrap().1;
        write(
            &root
                .join("var/db/repos/main")
                .join(cp)
                .join(format!("{pkg}-{ver}.ebuild")),
            &format!("EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"{rdepend}\"\n"),
        );
    }
}

/// `cp_list` (portdbapi.cp_list) reads one package's versions; the
/// resolver's slot-conflict feedback uses it instead of the whole tree.
#[test]
fn cp_list_reads_only_that_package() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());
    let session = Session::load(dir.path(), dir.path()).unwrap();
    assert_eq!(
        session.available.cp_list("sys-apps/alpha"),
        ["sys-apps/alpha-1", "sys-apps/alpha-2"]
    );
    assert!(session.available.cp_list("sys-apps/missing").is_empty());
    for cpv in ["sys-libs/beta-1", "sys-libs/gamma-3", "media-gfx/delta-0.5"] {
        assert!(session.available.is_pending(cpv), "{cpv} read by cp_list");
    }
}

#[test]
fn pretend_nodeps_reads_only_the_argument_package() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());
    let session = Session::load(dir.path(), dir.path()).unwrap();
    for cpv in ["sys-apps/alpha-2", "sys-libs/beta-1", "sys-libs/gamma-3"] {
        assert!(session.available.is_pending(cpv), "{cpv} loaded at startup");
    }

    let (stdout, stderr) = session.pretend_streams(
        &EmergeRequest::parse(["--pretend", "--nodeps", "sys-apps/alpha"]).unwrap(),
    );
    assert!(stdout.contains("sys-apps/alpha-2"), "{stdout}{stderr}");
    assert!(!session.available.is_pending("sys-apps/alpha-2"));
    for cpv in ["sys-libs/beta-1", "sys-libs/gamma-3", "media-gfx/delta-0.5"] {
        assert!(session.available.is_pending(cpv), "{cpv} read by --nodeps");
    }

    // A dependency walk reads what it visits; whole-tree views read the rest.
    let (stdout, _) =
        session.pretend_streams(&EmergeRequest::parse(["--pretend", "sys-apps/alpha"]).unwrap());
    assert!(stdout.contains("sys-libs/beta-1"), "{stdout}");
    assert!(session.available.is_pending("sys-libs/gamma-3"));
    assert_eq!(session.available.len(), 5);
    assert!(!session.available.is_pending("sys-libs/gamma-3"));
}

#[test]
fn an_unreadable_lazy_ebuild_is_left_out_like_a_skipped_one() {
    use std::sync::Arc;

    use diverge::dbapi::{
        CorruptMetadata,
        DbKind,
        LazyCandidate,
        PackageCandidate,
        PackageDb,
        PackageIdentity,
        PackageMetadata,
        RootRole,
    };

    let identity = |cpv: &str| PackageIdentity::new(cpv, "main", RootRole::Running, DbKind::Ebuild);
    let mut db = PackageDb::new();
    for (cpv, readable) in [("x11-misc/omega-1", true), ("x11-misc/omega-2", false)] {
        let loaded = identity(cpv);
        db.insert_lazy(LazyCandidate::new(identity(cpv), 0, move || {
            readable
                .then(|| {
                    let mut metadata = PackageMetadata::default();
                    metadata.slot = Some("0".to_string());
                    metadata
                        .deps
                        .insert("IDEPEND".to_string(), "x11-misc/psi".to_string());
                    PackageCandidate::new(loaded.clone(), metadata, 0)
                })
                .ok_or_else(|| Arc::new(CorruptMetadata::default()))
        }));
    }
    let mapped = db.map_metadata(Arc::new(|metadata: &PackageMetadata| {
        let mut edited = metadata.clone();
        edited.deps.remove("IDEPEND")?;
        Some(edited)
    }));
    assert!(mapped.is_pending("x11-misc/omega-1"));
    assert_eq!(
        mapped.match_str("x11-misc/omega").unwrap(),
        ["x11-misc/omega-1"]
    );
    assert_eq!(
        mapped.metadata("x11-misc/omega-1").unwrap().raw("IDEPEND"),
        None
    );
    assert_eq!(
        db.metadata("x11-misc/omega-1").unwrap().raw("IDEPEND"),
        Some("x11-misc/psi")
    );
    assert!(mapped.metadata("x11-misc/omega-2").is_none());
    assert_eq!(db.cpv_all(), ["x11-misc/omega-1"]);
    assert_eq!(db.len(), 1);
}

/// A lazy db of `net-misc/kappa` versions whose loads are counted.
fn counted_db() -> (
    diverge::dbapi::PackageDb,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use diverge::dbapi::{
        DbKind,
        LazyCandidate,
        PackageCandidate,
        PackageDb,
        PackageIdentity,
        PackageMetadata,
        RootRole,
    };

    let loads = Arc::new(AtomicUsize::new(0));
    let identity = |cpv: &str| PackageIdentity::new(cpv, "main", RootRole::Running, DbKind::Ebuild);
    let mut db = PackageDb::new();
    for (cpv, slot) in [
        ("net-misc/kappa-1", "0"),
        ("net-misc/kappa-2", "2"),
        ("net-misc/kappa-3", "2"),
        ("net-misc/lambda-1", "0"),
    ] {
        let loaded = identity(cpv);
        let loads = Arc::clone(&loads);
        db.insert_lazy(LazyCandidate::new(identity(cpv), 0, move || {
            loads.fetch_add(1, Ordering::SeqCst);
            let metadata = PackageMetadata {
                slot: Some(slot.to_string()),
                ..PackageMetadata::default()
            };
            Ok(PackageCandidate::new(loaded.clone(), metadata, 0))
        }));
    }
    (db, loads)
}

// fakedbapi.match semantics (portage/dbapi/virtual.py): testing one cpv
// against an atom gives the answer match() would, reading that cpv alone.
#[test]
fn testing_one_cpv_against_an_atom_reads_only_that_cpv() {
    use std::sync::atomic::Ordering;

    let (db, loads) = counted_db();
    let cases = [
        ("net-misc/kappa-2", "net-misc/kappa:2"),
        ("net-misc/kappa-1", "net-misc/kappa:2"),
        ("net-misc/kappa-3", ">=net-misc/kappa-3"),
        ("net-misc/kappa-2", "=net-misc/kappa-2"),
        ("net-misc/kappa-2", "net-misc/lambda"),
        ("net-misc/kappa-9", "net-misc/kappa"),
    ];
    for (cpv, atom) in cases {
        let parsed = diverge::atom::Atom::parse(atom).unwrap();
        let before = loads.load(Ordering::SeqCst);
        let direct = db.cpv_matches_atom(cpv, &parsed);
        assert!(
            loads.load(Ordering::SeqCst) - before <= 1,
            "{cpv} against {atom} read other versions"
        );
        let (full, _) = counted_db();
        assert_eq!(
            direct,
            full.match_atom(&parsed)
                .iter()
                .any(|matched| matched == cpv),
            "{cpv} against {atom}"
        );
    }
    assert!(db.is_pending("net-misc/lambda-1"));
}

#[test]
fn preloading_reads_exactly_the_named_packages() {
    use std::sync::atomic::Ordering;

    let (db, loads) = counted_db();
    db.preload(["net-misc/kappa-1", "net-misc/kappa-3", "net-misc/absent-1"]);
    assert_eq!(loads.load(Ordering::SeqCst), 2);
    assert!(!db.is_pending("net-misc/kappa-1"));
    assert!(db.is_pending("net-misc/kappa-2"));
    assert!(!db.is_pending("net-misc/kappa-3"));
    // Loaded entries answer as before and are not read again.
    assert_eq!(
        db.match_str("net-misc/kappa:2").unwrap(),
        ["net-misc/kappa-2", "net-misc/kappa-3"]
    );
    db.preload(["net-misc/kappa-1", "net-misc/kappa-2"]);
    assert_eq!(loads.load(Ordering::SeqCst), 3);
}

// depgraph._validate_blockers matches a blocker against the packages in the
// graph; deciding whether a merged package is blocked reads that package,
// not every version of the blocked package.
#[test]
fn a_blocker_on_a_merge_does_not_read_the_blocked_packages_other_versions() {
    let dir = tempfile::tempdir().unwrap();
    tree(dir.path());
    write(
        &dir.path()
            .join("var/db/repos/main/sys-apps/epsilon/epsilon-1.ebuild"),
        "EAPI=\"7\"\nSLOT=\"0\"\nKEYWORDS=\"amd64\"\nRDEPEND=\"sys-libs/beta !sys-libs/gamma\"\n",
    );
    let session = Session::load(dir.path(), dir.path()).unwrap();
    let (stdout, stderr) =
        session.pretend_streams(&EmergeRequest::parse(["--pretend", "sys-apps/epsilon"]).unwrap());
    assert!(stdout.contains("sys-apps/epsilon-1"), "{stdout}{stderr}");
    assert!(stdout.contains("sys-libs/beta-1"), "{stdout}{stderr}");
    assert!(session.available.is_pending("sys-libs/gamma-3"));
}

// depgraph _iter_match_pkgs_atom hands aux_get every cpv of the atom's
// package that `match_from_list` accepts on the bare cpv (version and
// repository, never slot or USE); a corrupt one raises there. A cpv the
// atom's repository scope can still read is selected, never reported.
#[test]
fn corrupt_matches_follow_the_bare_cpv_match() {
    use std::sync::Arc;

    use diverge::atom::Atom;
    use diverge::dbapi::{
        CorruptMetadata,
        DbKind,
        LazyCandidate,
        PackageCandidate,
        PackageDb,
        PackageIdentity,
        PackageMetadata,
        RootRole,
    };

    let lazy = |cpv: &str, repo: &str, readable: bool| {
        let identity = PackageIdentity::new(cpv, repo, RootRole::Running, DbKind::Ebuild);
        let loaded = identity.clone();
        let output = format!("{cpv}::{repo} died\n");
        LazyCandidate::new(identity, 0, move || {
            if readable {
                let metadata = PackageMetadata {
                    slot: Some("0".to_string()),
                    ..PackageMetadata::default()
                };
                Ok(PackageCandidate::new(loaded.clone(), metadata, 0))
            } else {
                Err(Arc::new(CorruptMetadata {
                    depend_phase_output: output.clone(),
                }))
            }
        })
    };
    let mut db = PackageDb::new();
    db.insert_lazy(lazy("dev-lang/zeta-1", "main", false));
    db.insert_lazy(lazy("dev-lang/zeta-2", "main", false));
    db.insert_lazy(lazy("dev-lang/zeta-2", "overlay", true));
    db.insert_lazy(lazy("dev-lang/zeta-3", "overlay", false));
    let parse = |atom: &str| {
        Atom::parse_with_options(
            atom,
            diverge::atom::AtomParseOptions {
                allow_wildcard: false,
                allow_repo: true,
            },
        )
        .unwrap()
    };
    let corrupt = |atom: &str| {
        db.corrupt_matches(&parse(atom))
            .into_iter()
            .map(|(identity, _)| {
                format!(
                    "{}::{}",
                    identity.cpv,
                    identity.repository.as_deref().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
    };
    // Highest version first; zeta-2 has a readable overlay copy.
    assert_eq!(
        corrupt("dev-lang/zeta"),
        ["dev-lang/zeta-3::overlay", "dev-lang/zeta-1::main"]
    );
    // The slot and USE deps do not restrict the bare cpv.
    assert_eq!(
        corrupt("dev-lang/zeta:5[foo]"),
        ["dev-lang/zeta-3::overlay", "dev-lang/zeta-1::main"]
    );
    assert_eq!(corrupt(">=dev-lang/zeta-2"), ["dev-lang/zeta-3::overlay"]);
    // The atom's repository does: in main, zeta-2 can only be read corrupt.
    assert_eq!(
        corrupt("dev-lang/zeta::main"),
        ["dev-lang/zeta-2::main", "dev-lang/zeta-1::main"]
    );
    assert_eq!(db.match_str("dev-lang/zeta").unwrap(), ["dev-lang/zeta-2"]);

    // portdbapi._broken_ebuilds: only the first aux_get of a corrupt ebuild
    // runs (and prints) its depend phase.
    let log = db.depend_phase_log();
    for (identity, corrupt) in db.corrupt_matches(&parse("dev-lang/zeta")) {
        log.aux_get(identity, corrupt);
    }
    let mapped = db.map_metadata(Arc::new(|_: &PackageMetadata| None));
    for (identity, corrupt) in mapped.corrupt_matches(&parse("dev-lang/zeta::main")) {
        mapped.depend_phase_log().aux_get(identity, corrupt);
    }
    assert_eq!(
        log.take_output(),
        "dev-lang/zeta-3::overlay died\ndev-lang/zeta-1::main died\ndev-lang/zeta-2::main died\n"
    );
    assert_eq!(log.take_output(), "");
}

/// The first query for a package loads its pending versions concurrently,
/// so cold metadata reads (an md5-cache entry, or the Bash sandbox) overlap.
#[test]
fn a_packages_pending_versions_load_concurrently() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use diverge::dbapi::{
        DbKind,
        LazyCandidate,
        PackageCandidate,
        PackageDb,
        PackageIdentity,
        PackageMetadata,
        RootRole,
    };

    if std::thread::available_parallelism().map_or(1, usize::from) < 2 {
        return;
    }
    let identity = |cpv: &str| PackageIdentity::new(cpv, "main", RootRole::Running, DbKind::Ebuild);
    let started = Arc::new(AtomicUsize::new(0));
    let overlapped = Arc::new(AtomicUsize::new(0));
    let mut db = PackageDb::new();
    for cpv in ["x11-misc/omega-1", "x11-misc/omega-2"] {
        let loaded = identity(cpv);
        let (started, overlapped) = (Arc::clone(&started), Arc::clone(&overlapped));
        db.insert_lazy(LazyCandidate::new(identity(cpv), 0, move || {
            started.fetch_add(1, Ordering::SeqCst);
            // Each load waits for the other to start: loads one after
            // another would each time out instead.
            let deadline = Instant::now() + Duration::from_secs(5);
            while started.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            if started.load(Ordering::SeqCst) == 2 {
                overlapped.fetch_add(1, Ordering::SeqCst);
            }
            let metadata = PackageMetadata {
                slot: Some("0".to_string()),
                ..PackageMetadata::default()
            };
            Ok(PackageCandidate::new(loaded.clone(), metadata, 0))
        }));
    }
    assert_eq!(
        db.match_str("x11-misc/omega").unwrap(),
        ["x11-misc/omega-1", "x11-misc/omega-2"]
    );
    assert_eq!(overlapped.load(Ordering::SeqCst), 2);
}
