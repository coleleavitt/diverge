//! Focused parity tests for Portage profile `soname.provided` stacking.
//!
//! References:
//! - `research/portage/lib/portage/package/ebuild/config.py` (`soname_provided`)
//! - `research/portage/lib/portage/util/__init__.py` (`grabdict`, `stack_dictlist`)

use std::collections::BTreeSet;
use std::path::Path;

use diverge::dep::SonameAtom;
use diverge::depgraph::ResolveParams;
use diverge::profile::StackedProfile;

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("fixture parent")).expect("create fixture");
    std::fs::write(path, content).expect("write fixture");
}

fn capabilities(profile: &StackedProfile) -> BTreeSet<SonameAtom> {
    ResolveParams::default()
        .with_soname_provided(profile.soname_provided())
        .expect("stacked profile rows are valid")
        .soname_provided
}

#[test]
fn loads_recursive_rows_and_ignores_comments_and_malformed_rows() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profile = temp.path().join("profile");
    write(
        &profile.join("soname.provided/10-base"),
        "# full-line comment\n\
         x86_64 libc.so.6 libremoved.so # inline comment\n\
         missing-values\n",
    );
    write(
        &profile.join("soname.provided/20-local"),
        "x86_64 -libremoved.so ld-linux-x86-64.so.2\n\
         x86_32 ld-linux.so.2\n",
    );

    let profile = StackedProfile::from_dir(profile).expect("load profile");

    assert_eq!(
        capabilities(&profile),
        BTreeSet::from([
            SonameAtom::new("x86_32", "ld-linux.so.2"),
            SonameAtom::new("x86_64", "ld-linux-x86-64.so.2"),
            SonameAtom::new("x86_64", "libc.so.6"),
        ])
    );
}

#[test]
fn parent_order_controls_removals_and_repository_roots_do_not_leak() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let master = root.join("master/profiles/base");
    let mixin = root.join("overlay/profiles/mixin");
    let leaf = root.join("overlay/profiles/leaf");

    write(
        &master.join("soname.provided"),
        "x86_64 libkeep.so libmaster.so\nx86_32 ld-linux.so.2\n",
    );
    write(
        &mixin.join("soname.provided"),
        "x86_64 -libmaster.so libmixin.so\nx86_32 -*\n",
    );
    write(
        &root.join("overlay/profiles/soname.provided"),
        "x86_64 must-not-leak.so\n",
    );
    write(
        &leaf.join("parent"),
        "../../../master/profiles/base\n../mixin\n",
    );
    write(
        &leaf.join("soname.provided"),
        "x86_64 -libmixin.so libleaf.so\nx86_32 ld-custom.so\n",
    );

    let profile = StackedProfile::from_dir(leaf).expect("load stacked profile");

    assert_eq!(
        capabilities(&profile),
        BTreeSet::from([
            SonameAtom::new("x86_32", "ld-custom.so"),
            SonameAtom::new("x86_64", "libkeep.so"),
            SonameAtom::new("x86_64", "libleaf.so"),
        ])
    );
}
