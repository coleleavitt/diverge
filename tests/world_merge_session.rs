//! Common `emerge -avuDN @world --with-bdeps=y` resolution behavior.
//!
//! Reference: `research/portage/lib/_emerge/actions.py::action_build` and
//! `research/portage/lib/portage/_sets/base.py::WorldSet`.

#[cfg(target_os = "linux")]
use std::io::Write;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::{Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::Session;

fn metadata(deps: &[(&str, &str)]) -> PackageMetadata {
    PackageMetadata {
        slot: Some("0".into()),
        eapi: Some("8".into()),
        keywords: vec!["amd64".into()],
        deps: deps
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect(),
        ..Default::default()
    }
}

#[test]
fn world_update_expands_selected_packages_and_build_dependencies() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("var/lib/portage")).expect("world parent");
    std::fs::write(root.join("var/lib/portage/world"), "app-misc/leaf\n").expect("world");

    let mut available = PackageDb::new();
    available.insert(
        "app-misc/leaf-2",
        metadata(&[("BDEPEND", "dev-build/tool")]),
    );
    available.insert("dev-build/tool-1", metadata(&[]));
    let mut installed = PackageDb::new();
    installed.insert("app-misc/leaf-1", metadata(&[]));

    let session = Session {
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
    };
    let request = EmergeRequest::parse(["-avuDN", "@world", "--with-bdeps=y"]).expect("request");

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(
        outcome.mergelist,
        vec!["dev-build/tool-1", "app-misc/leaf-2"]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn exact_world_update_cluster_fetches_and_mutates_only_after_confirmation() {
    let root = tempfile::tempdir().expect("temp root");
    world_acceptance_fixture(root.path());

    let declined = run_world_update(root.path(), b"n\n");

    assert!(declined.contains("dev-build/tool-1"), "{declined}");
    assert!(declined.contains("app-misc/leaf-2"), "{declined}");
    // resolver/output.py Display at verbosity 3: the flag is new to IUSE
    // and enabled (`_create_use_string`: "%*"), and verbose_size reports
    // the distfile's Manifest size rounded up to KiB.
    assert!(declined.contains("USE=\"feature%*\""), "{declined}");
    assert!(
        declined.contains(
            "[ebuild     U  ] app-misc/leaf-2::gentoo [1::gentoo] USE=\"feature%*\" 1 KiB"
        ),
        "{declined}"
    );
    assert!(
        declined.contains("Total: 2 packages (1 upgrade, 1 new), Size of downloads: 1 KiB"),
        "{declined}"
    );
    assert!(declined.contains("Would you like to merge"), "{declined}");
    assert!(declined.contains("Quitting"), "{declined}");
    assert!(root.path().join("var/db/pkg/app-misc/leaf-1").is_dir());
    assert!(!root.path().join("var/db/pkg/app-misc/leaf-2").exists());
    assert!(!root.path().join("var/db/pkg/dev-build/tool-1").exists());
    assert!(!root.path().join("var/cache/distfiles/leaf.src").exists());

    let confirmed = run_world_update(root.path(), b"y\n");

    // The Scheduler's progress lines (Portage's "Emerging"/"Completed").
    assert!(
        confirmed.contains(">>> Completed (1 of 2) dev-build/tool-1::"),
        "{confirmed}"
    );
    assert!(
        confirmed.contains(">>> Completed (2 of 2) app-misc/leaf-2::"),
        "{confirmed}"
    );
    assert!(!root.path().join("var/db/pkg/app-misc/leaf-1").exists());
    assert!(root.path().join("var/db/pkg/app-misc/leaf-2").is_dir());
    assert!(root.path().join("var/db/pkg/dev-build/tool-1").is_dir());
    assert_eq!(
        std::fs::read(root.path().join("var/cache/distfiles/leaf.src")).unwrap(),
        b"acceptance source\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("var/lib/portage/world")).unwrap(),
        "app-misc/leaf\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn ask_enter_invalid_reprompts_on_an_empty_response() {
    let root = tempfile::tempdir().expect("temp root");
    world_acceptance_fixture(root.path());

    let output = run_world_update_command(
        root.path(),
        b"\nn\n",
        "-avuDN @world --with-bdeps=y --ask-enter-invalid",
    );

    assert!(output.contains("response '' not understood"), "{output}");
    assert!(output.contains("Quitting"), "{output}");
    assert!(root.path().join("var/db/pkg/app-misc/leaf-1").is_dir());
    assert!(!root.path().join("var/db/pkg/app-misc/leaf-2").exists());
    assert!(!root.path().join("var/cache/distfiles/leaf.src").exists());
}

#[cfg(target_os = "linux")]
fn run_world_update(root: &Path, answer: &[u8]) -> String {
    run_world_update_command(root, answer, "-avuDN @world --with-bdeps=y")
}

#[cfg(target_os = "linux")]
fn run_world_update_command(root: &Path, answer: &[u8], arguments: &str) -> String {
    let command = format!(
        "{} {arguments}",
        shell_words::quote(env!("CARGO_BIN_EXE_diverge")),
    );
    let transcript = root.join("emerge-ask.typescript");
    let mut child = Command::new("/usr/bin/script")
        .arg("-qefc")
        .arg(&command)
        .arg(&transcript)
        .env("PORTAGE_CONFIGROOT", root)
        .env("ROOT", root)
        .env("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn emerge under a pseudo-terminal");
    wait_for_prompt(&mut child, &transcript);
    child
        .stdin
        .take()
        .expect("script stdin")
        .write_all(answer)
        .expect("answer emerge prompt");
    let output = child.wait_with_output().expect("wait for emerge");
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[cfg(target_os = "linux")]
fn wait_for_prompt(child: &mut std::process::Child, transcript: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if std::fs::read_to_string(transcript)
            .is_ok_and(|output| output.contains("Would you like to merge"))
        {
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("emerge exited before prompting: {status}");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = child.kill();
    panic!("timed out waiting for emerge confirmation prompt");
}

#[cfg(target_os = "linux")]
fn world_acceptance_fixture(root: &Path) {
    let repo = root.join("var/db/repos/gentoo");
    let source = root.join("upstream/leaf.src");
    let payload = b"acceptance source\n";
    write_fixture(&source, payload);
    write_fixture(&repo.join("profiles/repo_name"), b"gentoo\n");
    write_fixture(
        &repo.join("dev-build/tool/tool-1.ebuild"),
        br#"EAPI=8
SLOT=0
KEYWORDS=amd64
src_install() {
    mkdir -p "${D}/usr/share/world-acceptance"
    printf 'tool\n' > "${D}/usr/share/world-acceptance/tool"
}
"#,
    );
    write_fixture(
        &repo.join("metadata/md5-cache/dev-build/tool-1"),
        b"EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    let src_uri = format!("file://{}", source.display());
    write_fixture(
        &repo.join("app-misc/leaf/leaf-2.ebuild"),
        format!(
            r#"EAPI=8
SLOT=0
KEYWORDS=amd64
IUSE=feature
SRC_URI="{src_uri}"
BDEPEND="dev-build/tool"
S="${{WORKDIR}}"
src_unpack() {{ :; }}
src_install() {{
    mkdir -p "${{D}}/usr/share/world-acceptance"
    printf 'leaf\n' > "${{D}}/usr/share/world-acceptance/leaf"
}}
"#
        ),
    );
    write_fixture(
        &repo.join("metadata/md5-cache/app-misc/leaf-2"),
        format!(
            "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nIUSE=feature\nSRC_URI={src_uri}\nBDEPEND=dev-build/tool\n"
        ),
    );
    write_fixture(
        &repo.join("app-misc/leaf/Manifest"),
        format!(
            "DIST leaf.src {} SHA512 {}\n",
            payload.len(),
            diverge::manifest::checksum_str(payload, "SHA512").unwrap()
        ),
    );
    write_fixture(
        &root.join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write_fixture(
        &root.join("etc/portage/make.conf"),
        b"ARCH=amd64\nACCEPT_KEYWORDS=amd64\nUSE=feature\nDISTDIR=/var/cache/distfiles\n",
    );
    write_fixture(&root.join("var/lib/portage/world"), b"app-misc/leaf\n");
    let mut installed = metadata(&[]);
    installed.repo = Some("gentoo".to_string());
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        "app-misc/leaf-1",
        &installed,
        &[],
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
fn write_fixture(path: &Path, contents: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

#[test]
fn merge_expands_user_defined_package_sets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("etc/portage/sets")).expect("sets dir");
    std::fs::write(
        root.join("etc/portage/sets/desktop"),
        "# local desktop packages\napp-editors/editor\n",
    )
    .expect("set");

    let mut available = PackageDb::new();
    available.insert("app-editors/editor-1", metadata(&[]));
    let session = Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };
    let request = EmergeRequest::parse(["--pretend", "@desktop"]).expect("request");

    let outcome = session.resolve(&request);

    assert!(outcome.is_success(), "{:?}", outcome.error);
    assert_eq!(outcome.mergelist, vec!["app-editors/editor-1"]);
}

struct SuccessfulSpawner;

impl PhaseSpawner for SuccessfulSpawner {
    fn run_phase(
        &mut self,
        phase: Phase,
        _env: &std::collections::BTreeMap<String, String>,
    ) -> PhaseOutcome {
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

#[test]
fn world_merge_does_not_add_dependencies_to_selected_world() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("var/lib/portage")).expect("world parent");
    std::fs::write(root.join("var/lib/portage/world"), "app-misc/leaf\n").expect("world");

    let mut available = PackageDb::new();
    available.insert(
        "app-misc/leaf-2",
        metadata(&[("BDEPEND", "dev-build/tool")]),
    );
    available.insert("dev-build/tool-1", metadata(&[]));
    let mut installed = PackageDb::new();
    installed.insert("app-misc/leaf-1", metadata(&[]));
    for cpv in ["dev-build/tool-1", "app-misc/leaf-2"] {
        let image = root.join("images").join(cpv);
        std::fs::create_dir_all(&image).expect("image");
        std::fs::write(image.join(cpv.replace('/', "-")), cpv).expect("image file");
    }
    let session = Session {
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
    };
    let request = EmergeRequest::parse(["-vuDN", "@world", "--with-bdeps=y"]).expect("request");
    let mut spawner = SuccessfulSpawner;

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            Some(root.join("images").join(cpv))
        })
        .expect("merge");

    assert_eq!(report.merged, vec!["dev-build/tool-1", "app-misc/leaf-2"]);
    assert_eq!(session.world_atoms(), vec!["app-misc/leaf"]);
}

struct InstalledDependencySpawner {
    root: std::path::PathBuf,
}

impl PhaseSpawner for InstalledDependencySpawner {
    fn run_phase(
        &mut self,
        phase: Phase,
        env: &std::collections::BTreeMap<String, String>,
    ) -> PhaseOutcome {
        let target_needs_dependency = phase == Phase::SrcCompile
            && env.get("CATEGORY").map(String::as_str) == Some("app-misc")
            && !self.root.join("var/db/pkg/dev-build/tool-1").is_dir();
        PhaseOutcome {
            exit_code: None,
            phase,
            success: !target_needs_dependency,
            message: target_needs_dependency.then(|| "build dependency is not installed".into()),
        }
    }
}

#[test]
fn dependency_is_merged_before_dependent_build_phases_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let mut available = PackageDb::new();
    available.insert(
        "app-misc/leaf-1",
        metadata(&[("BDEPEND", "dev-build/tool")]),
    );
    available.insert("dev-build/tool-1", metadata(&[]));
    for cpv in ["dev-build/tool-1", "app-misc/leaf-1"] {
        let image = root.join("images").join(cpv);
        std::fs::create_dir_all(&image).expect("image");
        std::fs::write(image.join(cpv.replace('/', "-")), cpv).expect("image file");
    }
    let session = Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: [("ARCH".to_string(), "amd64".to_string())]
            .into_iter()
            .collect(),
        available,
        installed: PackageDb::new(),
        profile: None,
        repos: Vec::new(),
    };
    let request = EmergeRequest::parse(["app-misc/leaf"]).expect("request");
    let mut spawner = InstalledDependencySpawner {
        root: root.to_path_buf(),
    };

    let report = session
        .merge_action(&request, &mut spawner, |cpv| {
            Some(root.join("images").join(cpv))
        })
        .expect("merge");

    assert_eq!(report.merged, vec!["dev-build/tool-1", "app-misc/leaf-1"]);
    assert_eq!(session.world_atoms(), vec!["app-misc/leaf"]);
}
