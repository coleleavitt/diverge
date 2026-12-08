//! The bulk paths of `PackageDb` give the db that re-inserting every entry
//! gives.
//!
//! `map_metadata` copies the indexes, and `merge_owned` moves a db into an
//! empty one, only when inserting the entries one by one (`insert_entry`)
//! would rebuild the same indexes. A db whose legacy `insert` kept a
//! replaced cpv's old position still goes through the re-insert, so its
//! iteration order and contents are the re-inserted ones. Session loads and resolves build these dbs for the
//! whole tree on every run (the scale check: `emerge --pretend <pkg>` on a
//! real host).

use std::sync::Arc;

use diverge::dbapi::{
    CorruptMetadata,
    DbKind,
    LazyCandidate,
    MetadataEdit,
    PackageCandidate,
    PackageDb,
    PackageIdentity,
    PackageMetadata,
    RootRole,
};

fn metadata(slot: &str, repo: &str) -> PackageMetadata {
    let mut metadata = PackageMetadata {
        slot: Some(slot.to_string()),
        repo: Some(repo.to_string()),
        ..PackageMetadata::default()
    };
    metadata
        .deps
        .insert("IDEPEND".to_string(), "x11-misc/psi".to_string());
    metadata
}

fn lazy(cpv: &str, repo: &str, readable: bool) -> LazyCandidate {
    let identity = PackageIdentity::new(cpv, repo, RootRole::Running, DbKind::Ebuild);
    let loaded = identity.clone();
    let repo = repo.to_string();
    LazyCandidate::new(identity, 0, move || {
        readable
            .then(|| PackageCandidate::new(loaded.clone(), metadata("0", &repo), 0))
            .ok_or_else(|| Arc::new(CorruptMetadata::default()))
    })
}

fn repository(repo: &str, cpvs: &[&str]) -> PackageDb {
    let mut db = PackageDb::new();
    for cpv in cpvs {
        db.insert_lazy(lazy(cpv, repo, true));
    }
    db
}

fn strip_idepend() -> MetadataEdit {
    Arc::new(|metadata: &PackageMetadata| {
        let mut edited = metadata.clone();
        edited.deps.remove("IDEPEND")?;
        Some(edited)
    })
}

/// What a query sees: insertion order, sorted cpvs, a package's matches and
/// every candidate with its repository.
type View = (
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<(String, Option<String>)>,
);

fn view(db: &PackageDb) -> View {
    (
        db.iter().map(|(cpv, _)| cpv.to_string()).collect(),
        db.cpv_all(),
        db.match_str("sys-libs/beta").unwrap(),
        db.candidates()
            .map(|candidate| {
                (
                    candidate.identity.cpv.clone(),
                    candidate.identity.repository.clone(),
                )
            })
            .collect(),
    )
}

#[test]
fn map_metadata_keeps_the_insertion_order_and_maps_every_entry() {
    let db = repository(
        "main",
        &["sys-libs/beta-2", "sys-apps/alpha-1", "sys-libs/beta-1"],
    );
    // One entry already loaded: it is mapped as a ready candidate.
    assert!(db.metadata("sys-apps/alpha-1").is_some());
    let mapped = db.map_metadata(strip_idepend());
    assert!(mapped.is_pending("sys-libs/beta-2"));
    assert_eq!(
        view(&mapped).0,
        ["sys-libs/beta-2", "sys-apps/alpha-1", "sys-libs/beta-1"]
    );
    assert_eq!(view(&mapped), view(&db));
    for cpv in ["sys-apps/alpha-1", "sys-libs/beta-1"] {
        assert_eq!(mapped.metadata(cpv).unwrap().raw("IDEPEND"), None);
        assert_eq!(
            db.metadata(cpv).unwrap().raw("IDEPEND"),
            Some("x11-misc/psi")
        );
    }
}

#[test]
fn map_metadata_reinserts_a_db_whose_legacy_insert_kept_an_old_position() {
    // fakedbapi.cpv_inject: replacing a cpv keeps its place in cpv_order,
    // while its entry moves to the end. Re-inserting the entries in order
    // puts it last.
    let mut db = PackageDb::new();
    db.insert("sys-libs/beta-1", metadata("0", "main"));
    db.insert("sys-apps/alpha-1", metadata("0", "main"));
    db.insert("sys-libs/beta-1", metadata("1", "main"));
    assert_eq!(view(&db).0, ["sys-libs/beta-1", "sys-apps/alpha-1"]);
    let mapped = db.map_metadata(strip_idepend());
    assert_eq!(view(&mapped).0, ["sys-apps/alpha-1", "sys-libs/beta-1"]);
    assert_eq!(
        mapped.metadata("sys-libs/beta-1").unwrap().slot.as_deref(),
        Some("1")
    );
}

// A corrupt ebuild (porttree aux_get raises PortageKeyError) stays out of
// every package query after map_metadata, and stays known as corrupt for
// get_mask_info's "corruption" mask.
#[test]
fn map_metadata_keeps_a_loaded_corrupt_entry_out_of_queries() {
    let mut db = PackageDb::new();
    db.insert_lazy(lazy("sys-libs/beta-1", "main", false));
    db.insert_lazy(lazy("sys-libs/beta-2", "main", true));
    assert!(db.metadata("sys-libs/beta-1").is_none());
    let mapped = db.map_metadata(strip_idepend());
    assert_eq!(
        mapped.match_str("sys-libs/beta").unwrap(),
        ["sys-libs/beta-2"]
    );
    assert_eq!(view(&mapped).0, ["sys-libs/beta-2"]);
    assert_eq!(mapped.candidate_count(), 1);
    assert!(
        mapped
            .corrupt_ebuild("sys-libs/beta-1", Some("main"))
            .is_some()
    );
}

#[test]
fn merge_owned_into_an_empty_db_matches_merge_from() {
    let gentoo = repository("gentoo", &["sys-libs/beta-2", "sys-apps/alpha-1"]);
    let overlay = repository("overlay", &["sys-libs/beta-2", "sys-libs/beta-3"]);

    let mut merged = PackageDb::new();
    merged.merge_from(&gentoo);
    merged.merge_from(&overlay);

    let mut owned = PackageDb::new();
    owned.merge_owned(gentoo.clone());
    owned.merge_owned(overlay.clone());

    assert_eq!(view(&owned), view(&merged));
    assert_eq!(
        view(&owned).3,
        [
            ("sys-libs/beta-2".to_string(), Some("gentoo".to_string())),
            ("sys-apps/alpha-1".to_string(), Some("gentoo".to_string())),
            ("sys-libs/beta-2".to_string(), Some("overlay".to_string())),
            ("sys-libs/beta-3".to_string(), Some("overlay".to_string())),
        ]
    );
}

#[test]
fn merge_owned_reinserts_legacy_entries() {
    // Legacy entries go through `insert`, which drops the candidate's
    // repository priority and reorders a replaced cpv; moving the db in
    // whole would keep both.
    let mut legacy = PackageDb::new();
    legacy.insert("sys-libs/beta-1", metadata("0", "main"));
    legacy.insert("sys-apps/alpha-1", metadata("0", "main"));
    legacy.insert("sys-libs/beta-1", metadata("1", "main"));

    let mut merged = PackageDb::new();
    merged.merge_from(&legacy);
    let mut owned = PackageDb::new();
    owned.merge_owned(legacy.clone());

    assert_eq!(view(&owned), view(&merged));
    assert_eq!(view(&owned).0, ["sys-apps/alpha-1", "sys-libs/beta-1"]);
}

#[test]
fn map_metadata_shares_the_candidates_its_edit_leaves_unchanged() {
    let db = repository("main", &["sys-apps/alpha-1", "sys-libs/beta-1"]);
    let originals: Vec<_> = db.shared_candidates().cloned().collect();
    let unchanged = db.map_metadata(Arc::new(|_: &PackageMetadata| None));
    let shared: Vec<_> = unchanged.shared_candidates().collect();
    assert_eq!(shared.len(), 2);
    for (original, shared) in originals.iter().zip(shared) {
        assert!(Arc::ptr_eq(original, shared));
    }
    let edited = db.map_metadata(strip_idepend());
    for (original, edited) in originals.iter().zip(edited.shared_candidates()) {
        assert!(!Arc::ptr_eq(original, edited));
        assert_eq!(edited.metadata.raw("IDEPEND"), None);
        assert_eq!(edited.metadata.repo.as_deref(), Some("main"));
    }
}
