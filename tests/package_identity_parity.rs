//! Candidate identity coverage derived from Portage's multirepo, target-root,
//! and package-tracker resolver tests. Resolver policy wiring is intentionally
//! outside this layer.

use std::fs;
use std::num::NonZeroU64;
use std::path::Path;

use diverge::atom::{Atom, DEPENDENCY_ATOM_OPTIONS};
use diverge::dbapi::{
    DbKind,
    PackageCandidate,
    PackageDb,
    PackageIdentity,
    PackageMetadata,
    RootRole,
};
use diverge::repository::Repository;

fn metadata(repo: &str, slot: &str, required_use: &str) -> PackageMetadata {
    let mut metadata = PackageMetadata {
        slot: Some(slot.to_string()),
        repo: Some(repo.to_string()),
        ..PackageMetadata::default()
    };
    if !required_use.is_empty() {
        metadata
            .deps
            .insert("REQUIRED_USE".to_string(), required_use.to_string());
    }
    metadata
}

fn identity(repo: &str, root: RootRole, source: DbKind) -> PackageIdentity {
    PackageIdentity::new("dev-libs/D-1", repo, root, source)
}

fn atom(value: &str) -> Atom {
    Atom::parse_with_options(value, DEPENDENCY_ATOM_OPTIONS).unwrap()
}

#[test]
fn multirepo_candidates_keep_equal_cpvs_and_select_configured_priority() {
    // test_multirepo.py keeps D-1 in repo1 and repo2, with repo2 preferred.
    // Its G-1 case also requires the higher-priority rejected candidate to
    // remain visible to resolver policy.
    let mut db = PackageDb::new();
    db.insert_candidate(PackageCandidate::new(
        identity("repo2", RootRole::Running, DbKind::Ebuild),
        metadata("repo2", "0", "^^ ( x y )"),
        20,
    ));
    db.insert_candidate(PackageCandidate::new(
        identity("repo1", RootRole::Running, DbKind::Ebuild),
        metadata("repo1", "0", ""),
        10,
    ));

    assert_eq!(db.len(), 1, "the legacy view remains CPV-only");
    assert_eq!(db.candidate_count(), 2);
    assert_eq!(db.cpv_all(), ["dev-libs/D-1"]);
    assert_eq!(
        db.candidates_for_cpv("dev-libs/D-1")
            .iter()
            .map(|candidate| candidate.identity.repository.as_deref().unwrap())
            .collect::<Vec<_>>(),
        ["repo1", "repo2"]
    );
    assert_eq!(
        db.metadata("dev-libs/D-1").unwrap().repo.as_deref(),
        Some("repo2")
    );
    assert_eq!(
        db.metadata("dev-libs/D-1").unwrap().raw("REQUIRED_USE"),
        Some("^^ ( x y )")
    );
    assert_eq!(db.match_atom(&atom("dev-libs/D")), ["dev-libs/D-1"]);
    assert!(
        db.match_atom(&atom("=dev-libs/D-1::repo1")).is_empty(),
        "legacy matching uses the selected CPV projection"
    );
    assert_eq!(
        db.match_candidates(&atom("=dev-libs/D-1::repo1"))[0]
            .identity
            .repository
            .as_deref(),
        Some("repo1")
    );

    // PackageTracker.add_pkg is idempotent for one exact package object.
    db.insert_candidate(PackageCandidate::new(
        identity("repo1", RootRole::Running, DbKind::Ebuild),
        metadata("repo1", "1", ""),
        10,
    ));
    assert_eq!(db.candidate_count(), 2);
    assert_eq!(
        db.candidate(&identity("repo1", RootRole::Running, DbKind::Ebuild))
            .unwrap()
            .metadata
            .slot
            .as_deref(),
        Some("1")
    );
}

#[test]
fn target_and_running_roots_keep_the_same_cpv_distinct() {
    // test_targetroot.py can schedule the same python CPV for the running root
    // (BDEPEND) and target root independently.
    let mut db = PackageDb::new();
    for root in [RootRole::Running, RootRole::Target] {
        let identity =
            PackageIdentity::new("dev-lang/python-3.2", "test_repo", root, DbKind::Ebuild);
        let mut package = metadata("test_repo", "0", "");
        package
            .deps
            .insert("BDEPEND".to_string(), "~dev-lang/python-3.2".to_string());
        db.insert_candidate(PackageCandidate::new(identity, package, 0));
    }

    assert_eq!(db.len(), 1);
    assert_eq!(db.candidate_count(), 2);
    let matches = db.match_candidates(&atom("dev-lang/python"));
    assert_eq!(
        matches
            .iter()
            .map(|candidate| candidate.identity.root)
            .collect::<Vec<_>>(),
        [RootRole::Running, RootRole::Target]
    );
}

#[test]
fn source_and_build_id_are_part_of_candidate_identity() {
    // test_multirepo.py compares ebuild, binary, and installed origins, while
    // test_package_tracker.py treats equal CPVs from different repos as a CPV
    // conflict rather than one package replacing the other.
    let mut db = PackageDb::new();
    db.insert_candidate(PackageCandidate::new(
        identity("repo1", RootRole::Running, DbKind::Ebuild),
        metadata("repo1", "0", ""),
        10,
    ));
    db.insert_candidate(PackageCandidate::new(
        identity("repo1", RootRole::Running, DbKind::Installed),
        metadata("repo1", "0", ""),
        10,
    ));
    for build_id in [1, 2] {
        db.insert_candidate(PackageCandidate::new(
            identity("repo2", RootRole::Running, DbKind::Binary)
                .with_build_id(NonZeroU64::new(build_id).unwrap()),
            metadata("repo2", "0", ""),
            20,
        ));
    }

    assert_eq!(db.len(), 1);
    assert_eq!(db.candidate_count(), 4);
    assert_eq!(
        db.candidates_for_cpv("dev-libs/D-1")
            .iter()
            .filter_map(|candidate| candidate.identity.build_id.map(NonZeroU64::get))
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(
        db.metadata("dev-libs/D-1").unwrap().repo.as_deref(),
        Some("repo2")
    );
}

#[test]
fn repository_loader_stamps_identity_root_and_priority() {
    let temp = tempfile::tempdir().unwrap();
    let repo1 = temp.path().join("repo1");
    let repo2 = temp.path().join("repo2");
    write_repo(&repo1, "repo1");
    write_repo(&repo2, "repo2");

    let first = Repository::load_for(&repo1, RootRole::Target, 10).unwrap();
    let second = Repository::load_for(&repo2, RootRole::Target, 20).unwrap();
    assert_eq!((first.root_role, first.priority), (RootRole::Target, 10));

    let mut combined = first.db;
    combined.merge_from(&second.db);
    let candidates = combined.candidates_for_cpv("dev-libs/D-1");
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().all(|candidate| {
        candidate.identity.root == RootRole::Target && candidate.identity.source == DbKind::Ebuild
    }));
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.repository_priority)
            .collect::<Vec<_>>(),
        [10, 20]
    );
    assert_eq!(
        combined.metadata("dev-libs/D-1").unwrap().repo.as_deref(),
        Some("repo2")
    );
}

fn write_repo(root: &Path, name: &str) {
    write(&root.join("profiles/repo_name"), &format!("{name}\n"));
    write(
        &root.join("dev-libs/D/D-1.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}
