//! Complete file-level ports of the remaining upstream package-set tests.
//!
//! References:
//! - `research/portage/lib/portage/tests/sets/base/test_variable_set.py`
//! - `research/portage/lib/portage/tests/sets/base/test_wildcard_package_set.py`
//! - `research/portage/lib/portage/tests/sets/files/test_config_file_set.py`
//! - `research/portage/lib/portage/tests/sets/shell/test_shell.py`

use std::collections::BTreeSet;

use diverge::atom::Atom;
use diverge::dbapi::PackageDb;
use diverge::depgraph::{ResolveParams, Resolver};
use diverge::sets::{CommandOutputSet, ConfigFileSet, SetError, VariableSet, WildcardPackageSet};

use crate::resolver_fixture::{db, pkg};

fn atom(value: &str) -> Atom {
    Atom::parse(value).unwrap()
}

fn atom_strings(atoms: &[Atom]) -> BTreeSet<String> {
    atoms.iter().map(ToString::to_string).collect()
}

fn resolve_set(set: &VariableSet, available: &PackageDb, installed: &PackageDb) -> Vec<String> {
    let targets: Vec<String> = set.atoms().iter().map(ToString::to_string).collect();
    let target_refs: Vec<&str> = targets.iter().map(String::as_str).collect();
    let outcome =
        Resolver::new(available, installed, ResolveParams::default()).resolve(&target_refs);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    outcome.mergelist
}

#[test]
fn variable_set_selects_reverse_dependencies_and_refreshes_metadata() {
    let mut available = db(&[
        ("dev-lang/go-1", pkg(&[])),
        ("dev-go/go-pkg-1", pkg(&[("BDEPEND", "dev-lang/go")])),
        (
            "www-client/firefox-1",
            pkg(&[("BDEPEND", "|| ( dev-lang/rust dev-lang/rust-bin )")]),
        ),
        (
            "dev-lang/rust-1",
            pkg(&[("BDEPEND", "|| ( dev-lang/rust dev-lang/rust-bin )")]),
        ),
        (
            "dev-lang/rust-bin-1",
            pkg(&[("BDEPEND", "|| ( dev-lang/rust-bin dev-lang/rust )")]),
        ),
    ]);
    let installed = available.clone();

    let mut golang = VariableSet::dependencies(
        "BDEPEND",
        vec![atom("dev-lang/go")],
        vec![],
        vec![atom("dev-lang/go"), atom("dev-lang/go-bootstrap")],
    )
    .unwrap();
    golang.refresh(&installed, &available).unwrap();
    assert_eq!(
        resolve_set(&golang, &available, &installed),
        ["dev-go/go-pkg-1"]
    );

    let rust_includes = vec![atom("dev-lang/rust"), atom("dev-lang/rust-bin")];
    let mut rust = VariableSet::dependencies(
        "BDEPEND",
        rust_includes.clone(),
        vec![],
        rust_includes.clone(),
    )
    .unwrap();
    rust.refresh(&installed, &available).unwrap();
    assert_eq!(
        resolve_set(&rust, &available, &installed),
        ["www-client/firefox-1"]
    );

    let mut rust_with_rustc =
        VariableSet::dependencies("BDEPEND", rust_includes, vec![], vec![]).unwrap();
    rust_with_rustc.refresh(&installed, &available).unwrap();
    assert_eq!(
        resolve_set(&rust_with_rustc, &available, &installed)
            .into_iter()
            .collect::<BTreeSet<_>>(),
        [
            "dev-lang/rust-1".to_string(),
            "dev-lang/rust-bin-1".to_string(),
            "www-client/firefox-1".to_string(),
        ]
        .into_iter()
        .collect()
    );

    available.insert("www-client/firefox-1", pkg(&[("BDEPEND", "dev-lang/go")]));
    rust.refresh(&installed, &available).unwrap();
    assert!(rust.atoms().is_empty());

    let mut live_metadata = pkg(&[("PROPERTIES", "live")]);
    live_metadata.slot = Some("0".to_string());
    available.insert("dev-go/go-pkg-1", live_metadata);
    let mut live = VariableSet::values("PROPERTIES", vec!["live".to_string()], vec![]).unwrap();
    live.refresh(&installed, &available).unwrap();
    assert_eq!(
        atom_strings(live.atoms()),
        ["dev-go/go-pkg:0".to_string()].into_iter().collect()
    );
}

#[test]
fn wildcard_set_normalizes_bare_names_and_rejects_set_references() {
    let normal = WildcardPackageSet::from_strings(["dev-libs/A", ">=dev-libs/A-1"]).unwrap();
    assert_eq!(
        atom_strings(normal.atoms()),
        ["dev-libs/A".to_string(), ">=dev-libs/A-1".to_string()]
            .into_iter()
            .collect()
    );

    let wildcard = WildcardPackageSet::from_strings(["dev-libs/*", "*/B"]).unwrap();
    assert_eq!(
        atom_strings(wildcard.atoms()),
        ["dev-libs/*".to_string(), "*/B".to_string()]
            .into_iter()
            .collect()
    );

    assert!(matches!(
        WildcardPackageSet::from_strings(["@world", "@installed", "@system"]),
        Err(SetError::Atom(_))
    ));

    let ambiguous = WildcardPackageSet::from_strings(["A", "B", "C"]).unwrap();
    assert_eq!(
        atom_strings(ambiguous.atoms()),
        ["*/A".to_string(), "*/B".to_string(), "*/C".to_string()]
            .into_iter()
            .collect()
    );

    let typed =
        WildcardPackageSet::from_atoms([atom("dev-libs/A"), atom(">=dev-libs/A-1")]).unwrap();
    assert_eq!(atom_strings(typed.atoms()), atom_strings(normal.atoms()));
}

#[test]
fn config_file_set_uses_keys_and_replaces_atoms_on_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("package.use");
    std::fs::write(&path, "sys-apps/portage abc def\nvirtual/portage\n").unwrap();

    let mut set = ConfigFileSet::new(&path);
    set.refresh().unwrap();
    assert_eq!(
        atom_strings(set.atoms()),
        [
            "sys-apps/portage".to_string(),
            "virtual/portage".to_string(),
        ]
        .into_iter()
        .collect()
    );

    std::fs::write(
        &path,
        "# changed\ndev-libs/A enabled\n@world ignored\nnot-an-atom ignored\n",
    )
    .unwrap();
    set.refresh().unwrap();
    assert_eq!(
        atom_strings(set.atoms()),
        ["dev-libs/A".to_string()].into_iter().collect()
    );

    std::fs::remove_file(&path).unwrap();
    set.refresh().unwrap();
    assert!(set.atoms().is_empty());
}

#[test]
fn command_output_set_reloads_successful_output_and_keeps_state_on_failure() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("command-output");
    std::fs::write(&path, "sys-apps/portage\nvirtual/portage\n").unwrap();

    let mut set = CommandOutputSet::new("cat", [path.as_os_str()]);
    set.refresh().unwrap();
    assert_eq!(
        atom_strings(set.atoms()),
        [
            "sys-apps/portage".to_string(),
            "virtual/portage".to_string(),
        ]
        .into_iter()
        .collect()
    );

    std::fs::write(&path, "dev-libs/A\n@world\n").unwrap();
    set.refresh().unwrap();
    assert_eq!(
        atom_strings(set.atoms()),
        ["dev-libs/A".to_string()].into_iter().collect()
    );

    std::fs::remove_file(&path).unwrap();
    assert!(matches!(set.refresh(), Err(SetError::CommandFailed(_))));
    assert_eq!(
        atom_strings(set.atoms()),
        ["dev-libs/A".to_string()].into_iter().collect()
    );
}
