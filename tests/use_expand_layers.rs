//! USE stacking for USE_EXPAND variables and /etc/portage/package.use, as
//! Portage's config.regenerate and UseManager do it.
//!
//! - UseManager._parse_user_files_to_extatomdict: in package.use a token
//!   ending in `:` names a USE_EXPAND variable whose prefix goes in front of
//!   the following flags until the end of the line.
//! - UseManager.extract_global_USE_changes: the `*/*` entries of package.use
//!   join make.conf's USE (the conf layer), not the per-package USE.
//! - config.regenerate: each layer applies its USE tokens and then its
//!   USE_EXPAND variables, which are not incremental there, so a variable a
//!   layer sets replaces its prefix group; `-prefix_*` removes a group.
//!
//! The probe ebuild pulls one package per enabled GFX flag, so the merge
//! list shows which flags are on.

use std::fs;
use std::path::Path;

use diverge::session::Session;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn ebuild(repo: &Path, cpv: &str, extra: &str) {
    let (cp, version) = cpv.rsplit_once('-').unwrap();
    let name = cp.split('/').nth(1).unwrap();
    let metadata = format!("EAPI=8\nSLOT=0\nKEYWORDS=amd64\n{extra}");
    write(
        &repo.join(format!("{cp}/{name}-{version}.ebuild")),
        &metadata,
    );
    write(&repo.join(format!("metadata/md5-cache/{cpv}")), &metadata);
}

/// Loads a session whose make.conf sets `make_conf` and whose package.use
/// (and profile make.defaults) hold the given text, then returns the
/// probe packages the merge list pulls in.
fn pulled(make_conf: &str, package_use: Option<&str>, make_defaults: Option<&str>) -> Vec<String> {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    ebuild(
        &repo,
        "dev-util/gfxtop-1",
        "IUSE=gfx_ati gfx_nv\nRDEPEND=gfx_ati? ( dev-util/atiprobe ) gfx_nv? ( dev-util/nvprobe )\n",
    );
    ebuild(&repo, "dev-util/atiprobe-1", "");
    ebuild(&repo, "dev-util/nvprobe-1", "");
    write(
        &root.path().join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.path().join("etc/portage/make.conf"),
        &format!("ARCH=amd64\nACCEPT_KEYWORDS=amd64\n{make_conf}"),
    );
    fs::create_dir_all(root.path().join("etc/portage/make.profile")).unwrap();
    if let Some(text) = make_defaults {
        write(
            &root.path().join("etc/portage/make.profile/make.defaults"),
            text,
        );
    }
    if let Some(text) = package_use {
        write(&root.path().join("etc/portage/package.use"), text);
    }
    let session = Session::load(root.path(), root.path()).unwrap();
    let request = diverge::parse(["--pretend", "dev-util/gfxtop"]).unwrap();
    let outcome = session.resolve(&request);
    assert!(outcome.is_success(), "{:?}", outcome.error);
    let mut probes: Vec<String> = outcome
        .mergelist
        .iter()
        .filter(|cpv| cpv.contains("probe"))
        .cloned()
        .collect();
    probes.sort();
    probes
}

const GFX_ATI: &str = "USE_EXPAND=\"GFX\"\nGFX=\"ati\"\n";

#[test]
fn package_use_expand_prefix_applies_to_the_following_flags() {
    // _parse_user_files_to_extatomdict: `GFX:` turns `nv -ati` into
    // `gfx_nv -gfx_ati`.
    assert_eq!(
        pulled(GFX_ATI, Some("dev-util/gfxtop GFX: nv -ati\n"), None),
        ["dev-util/nvprobe-1"]
    );
}

#[test]
fn package_use_expand_prefix_ends_with_its_line() {
    // grabdict_package(newlines=1) marks each line's end and the prefix
    // resets there, so the second line's `-ati` stays a plain flag.
    assert_eq!(
        pulled(
            GFX_ATI,
            Some("dev-util/gfxtop GFX: nv\ndev-util/gfxtop -ati\n"),
            None
        ),
        ["dev-util/atiprobe-1", "dev-util/nvprobe-1"]
    );
}

#[test]
fn package_use_prefix_wildcard_removes_the_whole_group() {
    // config.regenerate: `-gfx_*` (x[-2:] == "_*") removes every gfx_ flag,
    // as `GFX: -* nv` does after the prefix is applied.
    assert_eq!(
        pulled(GFX_ATI, Some("dev-util/gfxtop -gfx_* gfx_nv\n"), None),
        ["dev-util/nvprobe-1"]
    );
    assert_eq!(
        pulled(GFX_ATI, Some("dev-util/gfxtop GFX: -* nv\n"), None),
        ["dev-util/nvprobe-1"]
    );
}

#[test]
fn global_package_use_entries_stack_in_the_make_conf_layer() {
    // extract_global_USE_changes appends the `*/*` tokens to make.conf's
    // USE; make.conf's own GFX then replaces the gfx_ group of that layer.
    assert_eq!(
        pulled(GFX_ATI, Some("*/* GFX: nv -ati\n"), None),
        ["dev-util/atiprobe-1"]
    );
    // Without a GFX variable in make.conf the tokens stay.
    assert_eq!(
        pulled("USE_EXPAND=\"GFX\"\n", Some("*/* GFX: nv\n"), None),
        ["dev-util/nvprobe-1"]
    );
}

#[test]
fn make_conf_use_expand_variable_replaces_its_group_in_the_same_layer() {
    // config.regenerate applies a layer's USE before its USE_EXPAND
    // variables, and is_not_incremental clears the group first.
    assert_eq!(
        pulled(&format!("USE=\"gfx_nv\"\n{GFX_ATI}"), None, None),
        ["dev-util/atiprobe-1"]
    );
}

#[test]
fn make_conf_use_expand_variable_replaces_the_profile_value() {
    // The conf layer's GFX is not added to the defaults layer's: it replaces
    // the gfx_ flags the profile's make.defaults enabled.
    assert_eq!(
        pulled(
            "GFX=\"ati\"\n",
            None,
            Some("USE_EXPAND=\"GFX\"\nGFX=\"nv\"\n")
        ),
        ["dev-util/atiprobe-1"]
    );
    // A profile value make.conf leaves alone stays.
    assert_eq!(
        pulled("", None, Some("USE_EXPAND=\"GFX\"\nGFX=\"nv\"\n")),
        ["dev-util/nvprobe-1"]
    );
}
