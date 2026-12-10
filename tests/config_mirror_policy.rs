//! Focused configuration and mirror-policy parity.
//!
//! References:
//! - `research/portage/lib/portage/package/ebuild/config.py`
//! - `research/portage/lib/portage/repository/config.py`
//! - `research/portage/lib/portage/package/ebuild/fetch.py`
//! - `research/portage/lib/portage/tests/ebuild/test_config.py`
//! - `research/portage/lib/portage/tests/ebuild/test_fetch.py`

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use diverge::config::{
    ConfigLoadError,
    ForcedRepositoryOption,
    MirrorPolicy,
    PackageEnvironment,
    PortageConfig,
    RepositoryConfigSet,
    VariableConfig,
};
use diverge::repository::{MIRROR_LAYOUT_CACHE_TTL_SECS, MirrorLayoutCache, MirrorLayoutConfig};

fn write(path: &Path, content: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn repository(root: &Path, name: &str, layout: &str) -> PathBuf {
    let path = root.join("repos").join(name);
    write(&path.join("profiles/repo_name"), format!("{name}\n"));
    write(&path.join("metadata/layout.conf"), layout);
    path
}

#[test]
fn rooted_snapshot_stacks_portage_configuration_in_source_order() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let gentoo = repository(root, "gentoo", "masters =\n");
    let tools = repository(root, "tools", "masters =\n");
    let overlay = repository(
        root,
        "overlay",
        "masters = gentoo\nprofile-formats = profile-bashrcs\n",
    );
    let implicit = repository(root, "implicit", "thin-manifests = true\n");
    let base = overlay.join("profiles/base");
    let leaf = overlay.join("profiles/leaf");

    write(
        &root.join("usr/share/portage/config/make.globals"),
        "FEATURES=global\nUSE=global\nCHOST=global\nARCH=global\n",
    );
    write(
        &base.join("make.defaults"),
        concat!(
            "FEATURES=profile\n",
            "USE=profile\n",
            "CHOST=profile\n",
            "ARCH=profile\n",
            "PROFILE_ONLY_VARIABLES=ARCH\n",
            "USE_EXPAND=PYTHON_TARGETS\n",
            "PYTHON_TARGETS=python3_11\n",
        ),
    );
    write(
        &leaf.join("make.defaults"),
        "USE=\"-global leaf\"\nPYTHON_TARGETS=\"-python3_11 python3_12\"\n",
    );
    write(
        &root.join("etc/portage/make.conf/00-main"),
        "FEATURES=user\nUSE=user\nCHOST=\"${CHOST}-user\"\nARCH=user\n",
    );

    write(
        &root.join("etc/portage/repos.conf"),
        format!(
            concat!(
                "[DEFAULT]\n",
                "main-repo = gentoo\n",
                "\n[gentoo]\n",
                "location = %(PORTAGE_CONFIGROOT)s/repos/gentoo\n",
                "\n[tools]\n",
                "location = {}\n",
                "\n[implicit]\n",
                "location = {}\n",
                "priority = 10\n",
                "\n[overlay]\n",
                "location = {}\n",
                "masters =\n",
                "priority = 20\n",
                "eclass-overrides = tools\n",
            ),
            tools.display(),
            implicit.display(),
            overlay.display(),
        ),
    );

    write(
        &root.join("etc/portage/mirrors/00-base"),
        "project https://old.example https://shared.example\n",
    );
    write(
        &root.join("etc/portage/mirrors/10-local"),
        "project -https://old.example https://local.example\n",
    );
    write(
        &gentoo.join("profiles/thirdpartymirrors"),
        "project https://gentoo.example\n",
    );
    write(
        &overlay.join("profiles/thirdpartymirrors"),
        "project https://overlay.example\n",
    );

    write(
        &root.join("etc/portage/package.env"),
        "*/* base\napp-misc/demo extra\n",
    );
    write(
        &root.join("etc/portage/env/base"),
        "FEATURES=base\nCFLAGS=-O2\n",
    );
    write(
        &root.join("etc/portage/env/extra"),
        "FEATURES=\"-base extra\"\nCFLAGS=\"${CFLAGS} -pipe\"\n",
    );
    write(&root.join("etc/portage/bashrc"), "echo global\n");
    write(&base.join("profile.bashrc"), "echo profile\n");
    write(&leaf.join("package.bashrc"), "app-misc/demo common\n");
    write(&leaf.join("bashrc/common"), "echo package\n");

    let config = PortageConfig::load(root, [&base, &leaf]).unwrap();

    assert_eq!(config.variables.get("CHOST"), Some("profile-user"));
    assert_eq!(config.variables.get("ARCH"), Some("profile"));
    assert_eq!(
        config.variables.tokens("FEATURES"),
        ["global", "profile", "user"]
    );
    assert_eq!(config.variables.tokens("USE"), ["profile", "leaf", "user"]);
    assert_eq!(config.variables.tokens("PYTHON_TARGETS"), ["python3_12"]);

    let gentoo_config = config.repositories.get("gentoo").unwrap();
    assert_eq!(gentoo_config.priority, Some(-1000));
    let overlay_config = config.repositories.get("overlay").unwrap();
    assert!(overlay_config.masters_explicit);
    assert!(overlay_config.masters.is_empty());
    assert_eq!(overlay_config.eclass_order, ["overlay", "tools"]);
    let implicit_config = config.repositories.get("implicit").unwrap();
    assert_eq!(implicit_config.masters, ["gentoo"]);
    assert_eq!(implicit_config.eclass_order, ["gentoo", "implicit"]);

    assert_eq!(
        config.mirrors.custom["project"],
        ["https://shared.example", "https://local.example"]
    );
    assert_eq!(
        config.mirrors.third_party["project"],
        ["https://overlay.example", "https://gentoo.example"]
    );
    assert_eq!(
        config.mirrors.named("project").collect::<Vec<_>>(),
        [
            "https://shared.example",
            "https://local.example",
            "https://overlay.example",
            "https://gentoo.example",
        ]
    );

    assert_eq!(config.package_environment.rules.len(), 2);
    let settings = config
        .package_environment
        .settings(["base", "extra"], &BTreeMap::new())
        .unwrap();
    assert_eq!(settings["FEATURES"], "base -base extra");
    assert_eq!(settings["CFLAGS"], "-O2 -pipe");
    assert!(config.bashrc.global.is_some());
    assert_eq!(config.bashrc.profile.len(), 1);
    assert_eq!(config.bashrc.package.len(), 1);
    assert!(config.bashrc.package[0].files[0].ends_with("bashrc/common"));
}

#[test]
fn third_party_mirror_names_accept_dots_used_by_the_gentoo_repository() {
    let root = tempfile::tempdir().unwrap();
    let gentoo = repository(root.path(), "gentoo", "masters =\n");
    write(
        &gentoo.join("profiles/thirdpartymirrors"),
        "sourceforge.jp https://osdn.dl.sourceforge.jp\n",
    );
    write(
        &root.path().join("etc/portage/repos.conf"),
        format!(
            "[DEFAULT]\nmain-repo = gentoo\n[gentoo]\nlocation = {}\n",
            gentoo.display()
        ),
    );

    let repositories = RepositoryConfigSet::load(
        root.path(),
        &VariableConfig::load(root.path(), &[]).unwrap(),
    )
    .unwrap();
    let mirrors = MirrorPolicy::load(root.path(), &repositories).unwrap();

    assert_eq!(
        mirrors.third_party["sourceforge.jp"],
        ["https://osdn.dl.sourceforge.jp"]
    );
}

#[test]
fn mirror_layout_selects_content_filename_and_flat_layouts() {
    let config = MirrorLayoutConfig::parse(concat!(
        "[structure]\n",
        "0 = content-hash SHA512 8:8\n",
        "1 = filename-hash SHA1 8\n",
        "2 = flat\n",
    ))
    .unwrap();
    let filename = "archive.tar.xz";
    let filename_digest = diverge::manifest::checksum_str(filename.as_bytes(), "SHA1").unwrap();

    assert_eq!(
        config.path_for(filename, &BTreeMap::new()).unwrap(),
        PathBuf::from(&filename_digest[..2]).join(filename)
    );

    let content_digest = "a".repeat(128);
    let digests = BTreeMap::from([("SHA512".to_string(), content_digest.clone())]);
    assert_eq!(
        config.path_for(filename, &digests).unwrap(),
        PathBuf::from("aa").join("aa").join(content_digest)
    );

    assert!(MirrorLayoutConfig::parse("[structure]\n0=filename-hash SHA1 3\n").is_err());
}

#[test]
fn executable_package_env_syntax_fails_closed() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("not-run");
    write(
        &temp.path().join("etc/portage/package.env"),
        "app-misc/demo evil\n",
    );
    write(
        &temp.path().join("etc/portage/env/evil"),
        format!("VALUE=$(touch {})\n", marker.display()),
    );

    let error = PackageEnvironment::load(temp.path()).unwrap_err();
    assert!(matches!(error, ConfigLoadError::UnsupportedSyntax { .. }));
    assert!(!marker.exists());
}

#[cfg(unix)]
#[test]
fn mirror_symlink_must_stay_inside_config_root() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("mirrors"), "project https://outside\n");
    fs::create_dir_all(temp.path().join("etc/portage")).unwrap();
    symlink(
        outside.path().join("mirrors"),
        temp.path().join("etc/portage/mirrors"),
    )
    .unwrap();

    let error = MirrorPolicy::load(temp.path(), &RepositoryConfigSet::default()).unwrap_err();
    assert!(matches!(error, ConfigLoadError::UnsafePath { .. }));

    fs::remove_file(temp.path().join("etc/portage/mirrors")).unwrap();
    symlink(
        outside.path().join("missing"),
        temp.path().join("etc/portage/mirrors"),
    )
    .unwrap();
    let error = MirrorPolicy::load(temp.path(), &RepositoryConfigSet::default()).unwrap_err();
    assert!(matches!(error, ConfigLoadError::InvalidFile { .. }));
}

#[test]
fn profile_inputs_must_stay_inside_config_root() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let profile = outside.path().join("profile");
    write(&profile.join("make.defaults"), "ARCH=amd64\n");

    let error = VariableConfig::load(root.path(), &[profile]).unwrap_err();
    assert!(matches!(error, ConfigLoadError::UnsafePath { .. }));
}

#[test]
fn oversized_make_conf_is_rejected_before_parsing() {
    let temp = tempfile::tempdir().unwrap();
    write(
        &temp.path().join("etc/portage/make.conf"),
        vec![b'x'; 1024 * 1024 + 1],
    );

    let error = VariableConfig::load(temp.path(), &[]).unwrap_err();
    assert!(matches!(error, ConfigLoadError::TooLarge { .. }));
}

#[test]
fn profile_env_and_literal_sources_follow_portage_precedence() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let profile = repository(root, "overlay", "masters =\n").join("profiles/base");

    write(
        &root.join("etc/profile.env"),
        "source profile.d/base\nROOT=ignored\nARCH=env\nFEATURES=env\n",
    );
    write(&root.join("etc/profile.d/base"), "FOO=env\n");
    write(
        &root.join("usr/share/portage/config/make.globals"),
        "source fragments/global\nFEATURES=global\nSEEN_ROOT=\"${ROOT}\"\n",
    );
    write(
        &root.join("usr/share/portage/config/fragments/global"),
        "FOO=\"${FOO}-global\"\n",
    );
    write(
        &profile.join("make.defaults"),
        concat!(
            "source parts/defaults\n",
            "FEATURES=profile\n",
            "ARCH=profile\n",
            "PROFILE_ONLY_VARIABLES=ARCH\n",
        ),
    );
    write(&profile.join("parts/defaults"), "FOO=\"${FOO}-profile\"\n");
    write(
        &root.join("etc/portage/make.conf"),
        "source conf.d/common\nFEATURES=user\nARCH=user\n",
    );
    write(
        &root.join("etc/portage/conf.d/common"),
        "FOO=\"${FOO}-user\"\n",
    );

    let variables = VariableConfig::load(root, &[profile]).unwrap();
    assert_eq!(variables.get("FOO"), Some("env-global-profile-user"));
    assert_eq!(
        variables.tokens("FEATURES"),
        ["env", "global", "profile", "user"]
    );
    assert_eq!(variables.get("ARCH"), Some("profile"));
    // config.py:463 expands ${ROOT} to settings["ROOT"], which ends with a
    // slash (LocationsManager.py:383-386).
    assert_eq!(
        variables.get("SEEN_ROOT"),
        Some(format!("{}/", root.to_string_lossy()).as_str())
    );
    assert_eq!(variables.get("ROOT"), None);
}

#[test]
fn literal_sources_reject_cycles_nonliteral_paths_and_excessive_depth() {
    let cycle = tempfile::tempdir().unwrap();
    write(
        &cycle.path().join("etc/portage/make.conf"),
        "source /etc/portage/make.conf\n",
    );
    let error = VariableConfig::load(cycle.path(), &[]).unwrap_err();
    assert!(matches!(error, ConfigLoadError::InvalidFile { .. }));

    let nonliteral = tempfile::tempdir().unwrap();
    write(
        &nonliteral.path().join("etc/portage/make.conf"),
        "source \"${ROOT}/etc/make.conf\"\n",
    );
    let error = VariableConfig::load(nonliteral.path(), &[]).unwrap_err();
    assert!(matches!(error, ConfigLoadError::UnsupportedSyntax { .. }));

    let deep = tempfile::tempdir().unwrap();
    write(
        &deep.path().join("etc/portage/make.conf"),
        "source sources/0\n",
    );
    for index in 0..18 {
        let content = if index == 17 {
            "VALUE=done\n".to_string()
        } else {
            format!("source {}\n", index + 1)
        };
        write(
            &deep
                .path()
                .join("etc/portage/sources")
                .join(index.to_string()),
            content,
        );
    }
    let error = VariableConfig::load(deep.path(), &[]).unwrap_err();
    assert!(matches!(error, ConfigLoadError::InvalidFile { .. }));
}

#[test]
fn sourced_files_share_the_rooted_size_limit() {
    let temp = tempfile::tempdir().unwrap();
    write(
        &temp.path().join("etc/portage/make.conf"),
        "source too-large\n",
    );
    write(
        &temp.path().join("etc/portage/too-large"),
        vec![b'x'; 1024 * 1024 + 1],
    );

    let error = VariableConfig::load(temp.path(), &[]).unwrap_err();
    assert!(matches!(error, ConfigLoadError::TooLarge { .. }));
}

#[test]
fn repos_conf_multiline_alias_force_and_sync_metadata_are_typed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = repository(root, "demo", "masters =\naliases = old keep drop\n");
    write(
        &root.join("etc/portage/repos.conf/00-base"),
        format!(
            concat!(
                "[DEFAULT]\n",
                "force = aliases masters\n",
                "\n[demo]\n",
                "location = {}\n",
                "sync-type = git\n",
                "sync-uri =\n",
                "    https://example.invalid/demo.git\n",
                "sync-extra-opts =\n",
                "    --one\n",
                "    --two\n",
            ),
            repo.display(),
        ),
    );
    write(
        &root.join("etc/portage/repos.conf/10-local"),
        concat!(
            "[demo]\n",
            "aliases =\n",
            "    -old\n",
            "    -drop\n",
            "    current\n",
            "auto-sync = no\n",
        ),
    );

    let repositories = RepositoryConfigSet::load(root, &VariableConfig::default()).unwrap();
    let demo = repositories.get("demo").unwrap();
    assert_eq!(demo.aliases, ["keep", "current"]);
    assert_eq!(
        demo.force,
        [
            ForcedRepositoryOption::Aliases,
            ForcedRepositoryOption::Masters,
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(demo.sync.sync_type.as_deref(), Some("git"));
    assert_eq!(
        demo.sync.sync_uri.as_deref(),
        Some("https://example.invalid/demo.git")
    );
    assert!(!demo.sync.auto_sync);
    assert_eq!(
        demo.sync.options["sync-extra-opts"]
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["--one", "--two"]
    );
    assert_eq!(repositories.canonical_name("current"), Some("demo"));
    assert_eq!(
        repositories.get("keep").map(|repo| repo.name.as_str()),
        Some("demo")
    );
    assert!(repositories.get("old").is_none());
}

#[test]
fn invalid_force_and_incomplete_sync_configuration_fail_closed() {
    let force = tempfile::tempdir().unwrap();
    let repo = repository(force.path(), "demo", "masters =\n");
    write(
        &force.path().join("etc/portage/repos.conf"),
        format!("[demo]\nlocation = {}\nforce = location\n", repo.display()),
    );
    assert!(matches!(
        RepositoryConfigSet::load(force.path(), &VariableConfig::default()),
        Err(ConfigLoadError::InvalidValue { .. })
    ));

    let sync = tempfile::tempdir().unwrap();
    let repo = repository(sync.path(), "demo", "masters =\n");
    write(
        &sync.path().join("etc/portage/repos.conf"),
        format!(
            "[demo]\nlocation = {}\nsync-uri = https://example.invalid/repo\n",
            repo.display()
        ),
    );
    assert!(matches!(
        RepositoryConfigSet::load(sync.path(), &VariableConfig::default()),
        Err(ConfigLoadError::InvalidValue { .. })
    ));
}

#[test]
fn package_env_filters_portage_internal_profile_and_package_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let profile = repository(root, "overlay", "masters =\n").join("profiles/base");
    write(
        &profile.join("make.defaults"),
        "PROFILE_ONLY_VARIABLES=ARCH\nARCH=amd64\n",
    );
    write(
        &root.join("etc/portage/package.env"),
        "app-misc/demo selected\n",
    );
    write(
        &root.join("etc/portage/env/selected"),
        concat!(
            "source shared\n",
            "CATEGORY=evil\n",
            "BDEPEND=evil\n",
            "CONFIG_PROTECT=/evil\n",
            "ARCH=evil\n",
            "CALLER_ONLY=evil\n",
            "USE=custom\n",
            "CUSTOM=\"${CATEGORY}-ok\"\n",
        ),
    );
    write(&root.join("etc/portage/env/shared"), "SHARED=yes\n");

    let variables = VariableConfig::load(root, &[profile]).unwrap();
    let package_env = PackageEnvironment::load_with_variables(root, &variables).unwrap();
    let protected = ["CALLER_ONLY".to_string()].into_iter().collect();
    let settings = package_env
        .settings_with_protected(["selected"], &BTreeMap::new(), &protected)
        .unwrap();

    for name in [
        "CATEGORY",
        "BDEPEND",
        "CONFIG_PROTECT",
        "ARCH",
        "CALLER_ONLY",
    ] {
        assert!(!settings.contains_key(name), "{name} must remain protected");
    }
    assert_eq!(settings["SHARED"], "yes");
    assert_eq!(settings["USE"], "custom");
    assert_eq!(settings["CUSTOM"], "evil-ok");
    assert!(package_env.protected_variables().contains("CATEGORY"));
    assert!(package_env.protected_variables().contains("ARCH"));
}

#[test]
fn remote_mirror_layout_cache_round_trips_and_expires_daily() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("var/cache/edb")).unwrap();
    let cache_path = Path::new("var/cache/edb/mirror-layouts.json");
    let mirror = "https://mirror.example";
    let fetched_at = 1_000_000;
    let layout =
        MirrorLayoutConfig::parse("[structure]\n0 = filename-hash SHA1 8:16\n1 = flat\n").unwrap();
    let mut cache = MirrorLayoutCache::default();
    cache.insert(mirror, fetched_at, layout.clone()).unwrap();
    let written = cache.save(root, cache_path).unwrap();
    assert!(written.starts_with(root));

    let loaded = MirrorLayoutCache::load(root, cache_path).unwrap();
    assert_eq!(loaded.get(mirror).unwrap().layout, layout);
    assert!(
        loaded
            .fresh_layout(mirror, fetched_at + MIRROR_LAYOUT_CACHE_TTL_SECS)
            .is_some()
    );
    assert!(
        loaded
            .fresh_layout(mirror, fetched_at + MIRROR_LAYOUT_CACHE_TTL_SECS + 1)
            .is_none()
    );

    let document: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join(cache_path)).unwrap()).unwrap();
    assert_eq!(document[mirror][0], fetched_at);
    assert_eq!(document[mirror][1][0][0], "filename-hash");

    write(
        &root.join(cache_path),
        format!("{{\"{mirror}\":[{fetched_at}.75,[[\"flat\"]]]}}"),
    );
    assert_eq!(
        MirrorLayoutCache::load(root, cache_path)
            .unwrap()
            .get(mirror)
            .unwrap()
            .fetched_at,
        fetched_at
    );
}

#[cfg(unix)]
#[test]
fn mirror_layout_cache_path_must_stay_inside_root() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("var/cache")).unwrap();
    write(&outside.path().join("cache.json"), "{}\n");
    symlink(
        outside.path().join("cache.json"),
        root.path().join("var/cache/layouts.json"),
    )
    .unwrap();

    assert!(matches!(
        MirrorLayoutCache::load(root.path(), "var/cache/layouts.json"),
        Err(ConfigLoadError::UnsafePath { .. })
    ));
}
