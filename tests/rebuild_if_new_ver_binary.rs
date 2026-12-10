//! `--rebuild-if-new-ver` with binary packages: _rebuild_config._needs_rebuild
//! (research/portage/lib/_emerge/depgraph.py:442-469) returns False for a
//! built dep_pkg ("if dep_pkg.built or dep_root_slot in
//! self.orig_rebuild_list: return False"), so a binary package of a new
//! version is no reason to rebuild the packages that build-depend on it;
//! a new version built from source is.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::Session;

struct Succeed;

impl PhaseSpawner for Succeed {
    fn run_phase(&mut self, phase: Phase, _env: &BTreeMap<String, String>) -> PhaseOutcome {
        PhaseOutcome {
            phase,
            success: true,
            message: None,
            exit_code: Some(0),
        }
    }
}

fn metadata(depend: &str) -> PackageMetadata {
    let mut metadata = PackageMetadata {
        slot: Some("0".to_string()),
        repo: Some("gentoo".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        ..PackageMetadata::default()
    };
    if !depend.is_empty() {
        for key in ["DEPEND", "RDEPEND"] {
            metadata.deps.insert(key.to_string(), depend.to_string());
        }
    }
    metadata
}

fn session(root: &Path, installed: PackageDb) -> Session {
    let mut available = PackageDb::new();
    available.insert("dev-libs/lib-1", metadata(""));
    available.insert("dev-libs/lib-2", metadata(""));
    available.insert("app-misc/app-1", metadata("dev-libs/lib"));
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed,
        profile: None,
        repos: Vec::new(),
    }
}

/// Binary packages of `cpvs` in PKGDIR, built with --buildpkgonly.
fn build_binaries(root: &Path, cpvs: &[&str]) {
    let builder = session(root, PackageDb::new());
    let mut images: HashMap<String, PathBuf> = HashMap::new();
    for cpv in cpvs {
        let image = root.join("images").join(cpv);
        std::fs::create_dir_all(image.join("usr/share")).unwrap();
        std::fs::write(image.join("usr/share").join(cpv.replace('/', "_")), cpv).unwrap();
        images.insert((*cpv).to_string(), image);
    }
    for cpv in cpvs {
        let request = diverge::parse(["--buildpkgonly", "--nodeps", &format!("={cpv}")]).unwrap();
        builder
            .merge_action(&request, &mut Succeed, |selected| {
                images.get(selected).cloned()
            })
            .unwrap();
    }
}

fn resolve_world(binaries: &[&str]) -> Vec<String> {
    let root = tempfile::tempdir().unwrap();
    build_binaries(root.path(), binaries);
    let world = root.path().join("var/lib/portage/world");
    std::fs::create_dir_all(world.parent().unwrap()).unwrap();
    std::fs::write(&world, "app-misc/app\n").unwrap();
    let mut installed = PackageDb::new();
    installed.insert("dev-libs/lib-1", metadata(""));
    installed.insert("app-misc/app-1", metadata("dev-libs/lib"));
    let session = session(root.path(), installed);
    let request = diverge::parse(["-pk", "--rebuild-if-new-ver", "-uD", "@world"]).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    outcome.mergelist
}

#[test]
fn a_binary_package_of_a_new_version_triggers_no_rebuild() {
    assert_eq!(
        resolve_world(&["dev-libs/lib-2", "app-misc/app-1"]),
        ["dev-libs/lib-2"]
    );
}

#[test]
fn a_new_version_built_from_source_rebuilds_its_build_time_parents() {
    let mergelist = resolve_world(&["app-misc/app-1"]);
    assert_eq!(mergelist[0], "dev-libs/lib-2");
    assert!(
        mergelist.contains(&"app-misc/app-1".to_string()),
        "{mergelist:?}"
    );
}
