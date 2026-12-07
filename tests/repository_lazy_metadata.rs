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
        db.insert_lazy(LazyCandidate::new(identity(cpv), move || {
            readable.then(|| {
                let mut metadata = PackageMetadata::default();
                metadata.slot = Some("0".to_string());
                metadata
                    .deps
                    .insert("IDEPEND".to_string(), "x11-misc/psi".to_string());
                PackageCandidate::new(loaded.clone(), metadata, 0)
            })
        }));
    }
    let mapped = db.map_metadata(Arc::new(|metadata: &mut PackageMetadata| {
        metadata.deps.remove("IDEPEND");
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
