//! End-to-end Session coverage for typed config, mirrors, and news handoffs.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::manifest::checksum_str;
use diverge::session::Session;

struct EnvironmentSpawner {
    package_env_seen: bool,
}

impl PhaseSpawner for EnvironmentSpawner {
    fn run_phase(&mut self, phase: Phase, environment: &BTreeMap<String, String>) -> PhaseOutcome {
        if environment.get("CATEGORY").map(String::as_str) == Some("app-misc")
            && environment.get("PF").map(String::as_str) == Some("demo-1")
            && environment.get("CUSTOM_FLAG").map(String::as_str) == Some("global:profile:user")
        {
            self.package_env_seen = true;
        }
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

#[test]
fn session_applies_typed_config_mirrors_package_env_bashrc_and_news() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("var/db/repos/gentoo");
    let profile = repo.join("profiles/default/linux/amd64");
    let distdir = root.join("var/cache/distfiles");
    let mirror = root.join("mirror");
    let marker = root.join("bashrc-ran");
    let payload = b"mirror payload\n";

    write(&repo.join("profiles/repo_name"), b"gentoo\n");
    write(
        &repo.join("metadata/layout.conf"),
        b"masters =\nprofile-formats = profile-bashrcs\n",
    );
    write(
        &profile.join("make.defaults"),
        b"ARCH=amd64\nPROFILE_VALUE=profile\n",
    );
    write(
        &profile.join("profile.bashrc"),
        format!("touch -- {}\n", marker.display()),
    );
    write(&profile.join("package.bashrc"), b"app-misc/demo demo\n");
    write(
        &profile.join("bashrc/demo"),
        format!("touch -- {}\n", marker.display()),
    );

    let ebuild = concat!(
        "EAPI=8\n",
        "SLOT=0\n",
        "KEYWORDS=amd64\n",
        "SRC_URI=\"mirror://project/demo.tar\"\n",
    );
    write(&repo.join("app-misc/demo/demo-1.ebuild"), ebuild);
    write(
        &repo.join("metadata/md5-cache/app-misc/demo-1"),
        ebuild.replace('"', ""),
    );
    write(
        &repo.join("app-misc/demo/Manifest"),
        format!(
            "DIST demo.tar {} SHA512 {}\n",
            payload.len(),
            checksum_str(payload, "SHA512").unwrap()
        ),
    );

    write(&mirror.join("demo.tar"), payload);
    write(
        &distdir.join("layout.conf"),
        b"[structure]\n0 = filename-hash SHA1 8\n",
    );

    let news = concat!(
        "Title: Session handoff\n",
        "Author: Diverge <dev@example.invalid>\n",
        "Content-Type: text/plain\n",
        "Posted: 2026-07-10\n",
        "Revision: 1\n",
        "News-Item-Format: 2.0\n",
        "Display-If-Keyword: amd64\n",
        "Display-If-Profile: default/linux/amd64\n",
        "\n",
        "Typed Session news.\n",
    );
    write(
        &repo.join("metadata/news/2026-07-session/2026-07-session.en.txt"),
        news,
    );

    write(
        &root.join("usr/share/portage/config/make.globals"),
        b"GLOBAL_VALUE=global\n",
    );
    write(
        &root.join("etc/portage/make.conf"),
        b"USER_VALUE=user\nFEATURES=news\nDISTDIR=/var/cache/distfiles\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/mirrors"),
        format!("project file://{}\n", mirror.display()),
    );
    write(
        &root.join("etc/portage/package.env"),
        b"app-misc/demo custom\n",
    );
    write(
        &root.join("etc/portage/env/custom"),
        b"CUSTOM_FLAG=\"${GLOBAL_VALUE}:${PROFILE_VALUE}:${USER_VALUE}\"\n",
    );
    write(
        &root.join("etc/portage/bashrc"),
        format!("touch -- {}\n", marker.display()),
    );
    fs::create_dir_all(root.join("etc/portage")).unwrap();
    symlink(&profile, root.join("etc/portage/make.profile")).unwrap();

    let session = Session::load(root, root).unwrap();
    assert_eq!(
        session.selected_bashrcs("app-misc/demo-1").unwrap(),
        [
            root.join("etc/portage/bashrc"),
            profile.join("profile.bashrc"),
            profile.join("bashrc/demo"),
        ]
    );
    assert!(!marker.exists());

    let check_news = session.dispatch(&diverge::parse(["--check-news"]).unwrap());
    assert!(
        check_news.contains("1 news items need reading for repository 'gentoo'"),
        "{check_news}"
    );
    assert_eq!(
        fs::read_to_string(root.join("var/lib/gentoo/news/news-gentoo.unread")).unwrap(),
        "2026-07-session\n"
    );

    let fetch = session.dispatch(&diverge::parse(["--fetchonly", "app-misc/demo"]).unwrap());
    assert!(fetch.contains(">>> Fetched app-misc/demo-1."), "{fetch}");
    assert!(
        fetch.contains("1 news items need reading for repository 'gentoo'"),
        "{fetch}"
    );
    assert_eq!(fs::read(distdir.join("demo.tar")).unwrap(), payload);

    let image = root.join("image");
    write(&image.join("usr/bin/demo"), b"demo\n");
    let mut spawner = EnvironmentSpawner {
        package_env_seen: false,
    };
    let report = session
        .merge_action(
            &diverge::parse(["app-misc/demo"]).unwrap(),
            &mut spawner,
            |_| Some(image.clone()),
        )
        .unwrap();
    assert_eq!(report.merged, ["app-misc/demo-1"]);
    assert!(spawner.package_env_seen);
    assert!(
        !marker.exists(),
        "Session must select, but never source, bashrc files"
    );
}

fn write(path: &Path, content: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}
