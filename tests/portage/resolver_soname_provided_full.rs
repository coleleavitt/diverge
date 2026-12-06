//! Full observable port of
//! `research/portage/lib/portage/tests/resolver/soname/test_soname_provided.py`.

use diverge::depgraph::{ResolveParams, Resolver};

use crate::resolver_fixture::{db, pkg};

fn params(entry: &str) -> ResolveParams {
    ResolveParams::default()
        .with_soname_provided([entry])
        .expect("valid soname.provided entry")
        .with_soname_deps(true)
}

#[test]
fn profile_soname_allows_binary_update_without_selecting_a_provider() {
    let available = db(&[
        ("app-misc/A-1", pkg(&[("PROVIDES", "x86_32: libA.so.1")])),
        (
            "app-misc/B-0",
            pkg(&[
                ("DEPEND", "app-misc/A"),
                ("RDEPEND", "app-misc/A"),
                ("REQUIRES", "x86_32: libA.so.1"),
            ]),
        ),
        (
            "app-misc/B-1",
            pkg(&[
                ("DEPEND", "app-misc/A"),
                ("RDEPEND", "app-misc/A"),
                ("REQUIRES", "x86_32: libA.so.2"),
            ]),
        ),
    ]);
    let installed = db(&[
        ("app-misc/A-1", pkg(&[("PROVIDES", "x86_32: libA.so.1")])),
        (
            "app-misc/B-0",
            pkg(&[
                ("DEPEND", "app-misc/A"),
                ("RDEPEND", "app-misc/A"),
                ("REQUIRES", "x86_32: libA.so.1"),
            ]),
        ),
    ]);

    let outcome = Resolver::new(
        &available,
        &installed,
        params("x86_32 libA.so.2").with_update(true).with_deep(true),
    )
    .resolve(&["app-misc/B"]);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/B-1"]);
}

#[test]
fn complete_graph_treats_profile_soname_as_still_available() {
    let available = db(&[("app-misc/A-2", pkg(&[("PROVIDES", "x86_32: libA.so.2")]))]);
    let installed = db(&[
        ("app-misc/A-1", pkg(&[("PROVIDES", "x86_32: libA.so.1")])),
        ("app-misc/B-1", pkg(&[("REQUIRES", "x86_32: libA.so.1")])),
    ]);

    let outcome = Resolver::new(
        &available,
        &installed,
        params("x86_32 libA.so.1").with_complete_graph(true),
    )
    .resolve(&["app-misc/A"]);

    assert_eq!(outcome.error, None);
    assert_eq!(outcome.mergelist, ["app-misc/A-2"]);
}

#[test]
fn malformed_profile_soname_entries_fail_closed() {
    for entry in [
        "",
        "x86_32",
        "x86_32: libA.so.2",
        "x86_32 libA.so.2 x86_64: libc.so.6",
        "x86_32 -libA.so.2",
    ] {
        assert!(
            ResolveParams::default()
                .with_soname_provided([entry])
                .is_err(),
            "accepted malformed entry {entry:?}"
        );
    }
}
