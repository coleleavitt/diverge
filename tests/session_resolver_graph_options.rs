use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::ResolveFailure;
use diverge::session::Session;

#[test]
fn session_wires_soname_and_complete_graph_options() {
    let root = tempfile::tempdir().unwrap();
    let session = Session {
        config_root: root.path().to_path_buf(),
        eroot: root.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available: PackageDb::new(),
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };

    let enabled = diverge::parse([
        "--ignore-soname-deps=n",
        "--complete-graph",
        "app-misc/example",
    ])
    .unwrap();
    let params = session.resolve_params(&enabled);
    assert!(params.soname_deps);
    assert!(params.complete_graph);

    let defaults = diverge::parse(["app-misc/example"]).unwrap();
    let params = session.resolve_params(&defaults);
    assert!(!params.soname_deps);
    assert!(!params.complete_graph);
}

/// Portage's create_depgraph_params sets "complete" for --complete-graph,
/// --rebuild-if-new-rev, --rebuild-if-new-ver and --rebuild-if-unbuilt (each
/// only for =y), and --nodeps pops it again.
#[test]
fn session_rebuild_if_options_imply_complete_graph() {
    let root = tempfile::tempdir().unwrap();
    let session = Session {
        config_root: root.path().to_path_buf(),
        eroot: root.path().to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available: PackageDb::new(),
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };
    let complete = |args: &[&str]| {
        let mut argv = args.to_vec();
        argv.push("app-misc/example");
        session
            .resolve_params(&diverge::parse(argv).unwrap())
            .complete_graph
    };

    assert!(complete(&["--rebuild-if-new-rev=y"]));
    assert!(complete(&["--rebuild-if-new-ver=y"]));
    assert!(complete(&["--rebuild-if-unbuilt=y"]));
    assert!(!complete(&["--rebuild-if-new-rev=n"]));
    assert!(!complete(&["--rebuild-if-unbuilt=n"]));
    assert!(!complete(&["--complete-graph", "--nodeps"]));
    assert!(!complete(&["--rebuild-if-new-ver=y", "--nodeps"]));
}

/// The installed world package app-misc/a needs <app-misc/b-2, so with the
/// "complete" param that --rebuild-if-new-rev=y implies the update to b-2 is
/// skipped and b-1 is reinstalled, as Portage's _complete_graph does.
#[test]
fn session_rebuild_if_new_rev_keeps_reverse_dependency() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("app-misc/b-1", package(&[]));
    available.insert("app-misc/b-2", package(&[]));
    available.insert("app-misc/a-1", package(&[("RDEPEND", "<app-misc/b-2")]));
    let mut installed = PackageDb::new();
    installed.insert("app-misc/b-1", package(&[]));
    installed.insert("app-misc/a-1", package(&[("RDEPEND", "<app-misc/b-2")]));
    let session = session(root.path(), available, installed);

    let request = diverge::parse(["--rebuild-if-new-rev=y", "app-misc/b"]).unwrap();

    let outcome = session.resolve(&request);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/b-1"]);
}

#[test]
fn session_soname_option_selects_a_provider_before_the_consumer() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert(
        "dev-libs/provider-1",
        package(&[("PROVIDES", "x86_64: libprovider.so.1")]),
    );
    available.insert(
        "app-misc/consumer-1",
        package(&[("REQUIRES", "x86_64: libprovider.so.1")]),
    );
    let session = session(root.path(), available, PackageDb::new());
    let request = diverge::parse(["--ignore-soname-deps=n", "app-misc/consumer"]).unwrap();

    let outcome = session.resolve(&request);

    assert_eq!(
        outcome.mergelist,
        ["dev-libs/provider-1", "app-misc/consumer-1"]
    );
    assert_eq!(outcome.error, None);
}

#[test]
fn session_complete_graph_rejects_reverse_dependency_breakage() {
    let root = tempfile::tempdir().unwrap();
    let mut available = PackageDb::new();
    available.insert("sys-libs/x-3", package(&[]));
    let mut installed = PackageDb::new();
    installed.insert("sys-libs/x-1", package(&[]));
    installed.insert(
        "sys-apps/consumer-1",
        package(&[("RDEPEND", "<sys-libs/x-2")]),
    );
    let session = session(root.path(), available, installed);
    let request = diverge::parse(["--complete-graph", ">=sys-libs/x-3"]).unwrap();

    let outcome = session.resolve(&request);

    assert_eq!(
        outcome.error,
        Some(ResolveFailure::CompleteGraphBreakage {
            dependent: "sys-apps/consumer-1".to_string(),
            dependency: "<sys-libs/x-2".to_string(),
        })
    );
}

fn session(root: &std::path::Path, available: PackageDb, installed: PackageDb) -> Session {
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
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

fn package(values: &[(&str, &str)]) -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".to_string()),
        eapi: Some("8".to_string()),
        keywords: vec!["amd64".to_string()],
        deps: values
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect(),
        ..PackageMetadata::default()
    }
}
