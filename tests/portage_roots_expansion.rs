//! ROOT is not EROOT. Portage's LocationsManager keeps settings["ROOT"]
//! (the target root, "/" by default) apart from settings["EROOT"] (ROOT
//! with EPREFIX appended), each with a trailing slash
//! (portage/package/ebuild/_config/LocationsManager.py:80-99, :381-411).
//! The harness runs emerge with PORTAGE_OVERRIDE_EPREFIX=<tree>, so ROOT is
//! "/" there while EROOT is "<tree>/". Both make.conf's expand map
//! (config.py:457-464) and binrepos.conf's interpolation defaults
//! (binrepo/config.py:103-109) use these values.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use diverge::binrepo::load_binrepos_with_roots;
use diverge::config::{PortageRoots, VariableConfig};

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// The roots emerge has under PORTAGE_OVERRIDE_EPREFIX=<tree>: the config
/// root is EPREFIX (LocationsManager.py:77-78) and ROOT is "/".
fn prefixed(tree: &Path) -> PortageRoots {
    PortageRoots {
        config_root: tree.to_path_buf(),
        target_root: PathBuf::from("/"),
        eprefix: tree.to_string_lossy().into_owned(),
    }
}

#[test]
fn prefixed_roots_keep_root_apart_from_eroot() {
    let roots = prefixed(Path::new("/tmp/tree"));
    assert_eq!(roots.root(), "/");
    assert_eq!(roots.eroot(), "/tmp/tree/");
    assert_eq!(roots.config_root(), "/tmp/tree/");
    assert_eq!(roots.broot(), "/tmp/tree");
    assert_eq!(roots.sysroot(), "/");
    // LocationsManager.py:406-407: SYSROOT == ROOT == "/".
    assert_eq!(roots.esysroot(), "/tmp/tree/");
}

#[test]
fn a_separate_root_without_eprefix_is_both_root_and_eroot() {
    let roots = PortageRoots::rooted(Path::new("/mnt/target"));
    assert_eq!(roots.root(), "/mnt/target/");
    assert_eq!(roots.eroot(), "/mnt/target/");
    assert_eq!(roots.config_root(), "/mnt/target/");
    assert_eq!(roots.broot(), "");
    // LocationsManager.py:408-409: SYSROOT "/" differs from ROOT, so
    // ESYSROOT is BROOT + "/".
    assert_eq!(roots.esysroot(), "/");
}

#[test]
fn make_conf_expands_root_variables_with_settings_values() {
    let tree = tempfile::tempdir().unwrap();
    let root = tree.path();
    write(
        &root.join("etc/portage/make.conf"),
        concat!(
            "V_ROOT=\"${ROOT}\"\n",
            "V_EROOT=\"${EROOT}\"\n",
            "V_BROOT=\"${BROOT}\"\n",
            "V_SYSROOT=\"${SYSROOT}\"\n",
            "V_ESYSROOT=\"${ESYSROOT}\"\n",
            "V_CONFIGROOT=\"${PORTAGE_CONFIGROOT}\"\n",
        ),
    );
    let variables = VariableConfig::load_with_roots(&prefixed(root), &[]).unwrap();
    let tree_path = root.to_string_lossy();
    assert_eq!(variables.get("V_ROOT"), Some("/"));
    assert_eq!(
        variables.get("V_EROOT"),
        Some(format!("{tree_path}/").as_str())
    );
    assert_eq!(variables.get("V_BROOT"), Some(tree_path.as_ref()));
    assert_eq!(variables.get("V_SYSROOT"), Some("/"));
    assert_eq!(
        variables.get("V_ESYSROOT"),
        Some(format!("{tree_path}/").as_str())
    );
    assert_eq!(
        variables.get("V_CONFIGROOT"),
        Some(format!("{tree_path}/").as_str())
    );
}

#[test]
fn binrepos_conf_interpolates_root_and_eroot_with_settings_values() {
    let tree = tempfile::tempdir().unwrap();
    let root = tree.path();
    write(
        &root.join("etc/portage/binrepos.conf"),
        concat!(
            "[eroot]\nsync-uri = file://%(EROOT)spkgdir\n\n",
            "[root]\nsync-uri = file://%(ROOT)sbinhost\n\n",
            "[configroot]\nsync-uri = file://%(PORTAGE_CONFIGROOT)setc-binhost\n",
        ),
    );
    let repos = load_binrepos_with_roots(&prefixed(root), root, &HashMap::new()).unwrap();
    let uri = |name: &str| {
        repos
            .iter()
            .find(|repo| repo.name == name)
            .map(|repo| repo.sync_uri.clone())
            .unwrap()
    };
    let tree_path = root.to_string_lossy();
    assert_eq!(uri("eroot"), format!("file://{tree_path}/pkgdir"));
    assert_eq!(uri("root"), "file:///binhost");
    assert_eq!(uri("configroot"), format!("file://{tree_path}/etc-binhost"));
}
