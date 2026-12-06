//! Complete port of
//! `research/portage/lib/portage/tests/resolver/test_use_dep_defaults.py`.

use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::depgraph::{ResolveParams, Resolver};

fn package(eapi: &str, dependency: &str) -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".into()),
        eapi: Some(eapi.into()),
        keywords: vec!["x86".into()],
        deps: if dependency.is_empty() {
            Default::default()
        } else {
            [
                ("DEPEND".to_string(), dependency.to_string()),
                ("RDEPEND".to_string(), dependency.to_string()),
            ]
            .into_iter()
            .collect()
        },
        ..PackageMetadata::default()
    }
}

#[test]
fn missing_iuse_defaults_select_the_expected_provider() {
    let mut available = PackageDb::new();
    available.insert("dev-libs/A-1", package("2", "dev-libs/B[foo]"));
    available.insert("dev-libs/A-2", package("4", "dev-libs/B[foo(+)]"));
    available.insert("dev-libs/A-3", package("4", "dev-libs/B[foo(-)]"));
    available.insert(
        "dev-libs/B-1",
        PackageMetadata {
            slot: Some("0".into()),
            eapi: Some("1".into()),
            keywords: vec!["x86".into()],
            iuse: vec!["foo".into()],
            use_enabled: vec!["foo".into()],
            ..PackageMetadata::default()
        },
    );
    available.insert("dev-libs/B-2", package("0", ""));
    let installed = PackageDb::new();
    let resolver = Resolver::new(&available, &installed, ResolveParams::default());

    for (form, target, expected) in [
        ("[foo]", "=dev-libs/A-1", ["dev-libs/B-1", "dev-libs/A-1"]),
        (
            "[foo(+)]",
            "=dev-libs/A-2",
            ["dev-libs/B-2", "dev-libs/A-2"],
        ),
        (
            "[foo(-)]",
            "=dev-libs/A-3",
            ["dev-libs/B-1", "dev-libs/A-3"],
        ),
    ] {
        let outcome = resolver.resolve(&[target]);
        assert!(outcome.is_success(), "{form}: {:?}", outcome.error);
        assert_eq!(outcome.mergelist, expected, "{form}");
    }
}
