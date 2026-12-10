//! Real ebuild-build integration: run an actual ebuild's `src_install` through
//! the bundled `EbuildSpawner` + install helpers, producing a real `$D` image,
//! then merge it into an isolated ROOT. Requires only `bash` + coreutils — no
//! compiler, no host Portage, and never touches the host filesystem.
//!
//! Reference:
//! - `research/portage/bin/phase-helpers.sh` (the install helpers)
//! - `research/portage/lib/portage/tests/bin/test_dobin.py`
//! - `research/portage/lib/portage/tests/bin/test_dodir.py`
//! - `research/portage/lib/portage/tests/bin/test_doins.py`
//! - `research/portage/lib/portage/tests/ebuild/test_doebuild_spawn.py`
//! - `research/portage/lib/portage/tests/ebuild/test_spawn.py`

#![cfg(unix)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use diverge::cli::EmergeRequest;
use diverge::executor::ebuild_sh::EbuildSpawner;
use diverge::executor::phase::{BuildDirs, Phase, PhaseContext, PhaseSpawner, build_phases};
use diverge::session::Session;

use crate::fs_fixture::write;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct UnsafeEbuildEnv;
impl UnsafeEbuildEnv {
    fn set() -> Self {
        unsafe {
            std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1");
        }
        Self
    }
}

/// Runs `func` of `ebuild` against a fresh build dir and returns the image dir.
fn run_phase(
    ebuild: &std::path::Path,
    build: &std::path::Path,
    phase: Phase,
) -> std::path::PathBuf {
    let dirs = BuildDirs::new(build.to_path_buf(), build);
    dirs.create().unwrap();
    let ctx = PhaseContext {
        ebuild: ebuild.to_path_buf(),
        cpv: "app-misc/hello-1".to_string(),
        eapi: "7".to_string(),
        root: build.join("root"),
        eprefix: String::new(),
        dirs: dirs.clone(),
        use_flags: vec![],
    };
    let mut env: BTreeMap<String, String> = ctx.environment(phase);
    // The helpers write under $D; make sure it exists.
    std::fs::create_dir_all(&dirs.image_dir).unwrap();
    env.insert(
        "D".to_string(),
        dirs.image_dir.to_string_lossy().into_owned(),
    );
    let mut spawner = EbuildSpawner::new();
    let outcome = spawner.run_phase(phase, &env);
    assert!(outcome.success, "src_install failed: {:?}", outcome.message);
    dirs.image_dir
}

#[test]
fn phase_environment_derives_portage_package_and_path_variables() {
    let dir = tempfile::tempdir().unwrap();
    let dirs = BuildDirs::new(dir.path().join("build"), dir.path().join("repo/pkg"));
    let root = dir.path().join("root");
    let context = PhaseContext {
        ebuild: dir.path().join("repo/pkg/libfoo-bar-1.2.3_rc1-r2.ebuild"),
        cpv: "dev-libs/libfoo-bar-1.2.3_rc1-r2".to_string(),
        eapi: "8".to_string(),
        root: root.clone(),
        eprefix: String::new(),
        dirs: dirs.clone(),
        use_flags: vec![],
    };

    let env = context.environment(Phase::SrcCompile);

    assert_eq!(env["PN"], "libfoo-bar");
    assert_eq!(env["PV"], "1.2.3_rc1");
    assert_eq!(env["PR"], "r2");
    assert_eq!(env["PVR"], "1.2.3_rc1-r2");
    assert_eq!(env["P"], "libfoo-bar-1.2.3_rc1");
    assert_eq!(
        env["S"],
        dirs.work_dir.join("libfoo-bar-1.2.3_rc1").to_string_lossy()
    );
    assert_eq!(env["ED"], dirs.image_dir.to_string_lossy());
    assert_eq!(env["EROOT"], root.to_string_lossy());
    assert_eq!(env["EPREFIX"], "");
    assert_eq!(env["BROOT"], "");
    assert_eq!(env["SYSROOT"], "");
}

#[test]
fn phase_environment_and_phase_list_follow_eapi_gates() {
    let dir = tempfile::tempdir().unwrap();
    let mut context = PhaseContext {
        ebuild: dir.path().join("repo/pkg/pkg-1.ebuild"),
        cpv: "cat/pkg-1".to_string(),
        eapi: "1".to_string(),
        root: dir.path().join("root"),
        eprefix: String::new(),
        dirs: BuildDirs::new(dir.path().join("build"), dir.path().join("repo/pkg")),
        use_flags: vec![],
    };

    assert!(build_phases("9").contains(&Phase::SrcPrepare));
    let old = context.environment(Phase::SrcCompile);
    for key in [
        "ED",
        "EROOT",
        "EPREFIX",
        "BROOT",
        "SYSROOT",
        "EBUILD_PHASE_FUNC",
    ] {
        assert!(!old.contains_key(key), "EAPI 1 exported {key}");
    }
    assert!(old["D"].ends_with('/'));
    assert!(old["ROOT"].ends_with('/'));

    context.eapi = "6".to_string();
    let prefix = context.environment(Phase::SrcCompile);
    for key in ["ED", "EROOT", "EPREFIX", "EBUILD_PHASE_FUNC"] {
        assert!(prefix.contains_key(key), "EAPI 6 omitted {key}");
    }
    for key in ["BROOT", "SYSROOT"] {
        assert!(!prefix.contains_key(key), "EAPI 6 exported {key}");
    }
    assert!(prefix["ED"].ends_with('/'));

    context.eapi = "7".to_string();
    let current = context.environment(Phase::SrcCompile);
    for key in [
        "ED",
        "EROOT",
        "EPREFIX",
        "BROOT",
        "SYSROOT",
        "EBUILD_PHASE_FUNC",
    ] {
        assert!(current.contains_key(key), "EAPI 7 omitted {key}");
    }
    assert!(!current["D"].ends_with('/'));
    assert!(!current["ROOT"].ends_with('/'));
}

#[test]
fn failed_ebuild_phase_logs_stdout_and_stderr() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let dir = tempfile::tempdir().unwrap();
    let ebuild = dir.path().join("pkg-1.ebuild");
    write(
        &ebuild,
        "src_compile() { printf 'stdout-marker\\n'; printf 'stderr-marker\\n' >&2; die 'compile failed'; }\n",
    );
    let dirs = BuildDirs::new(dir.path().join("build"), dir.path());
    dirs.create().unwrap();
    let context = PhaseContext {
        ebuild,
        cpv: "app-misc/pkg-1".to_string(),
        eapi: "8".to_string(),
        root: dir.path().join("root"),
        eprefix: String::new(),
        dirs: dirs.clone(),
        use_flags: Vec::new(),
    };

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcCompile, &context.environment(Phase::SrcCompile));

    assert!(!outcome.success);
    let log = std::fs::read_to_string(dirs.temp_dir.join("src_compile.log")).unwrap();
    assert!(log.contains("stdout-marker"), "{log}");
    assert!(log.contains("stderr-marker"), "{log}");
}

/// A phase function's own exit status does not fail the phase: Portage's
/// __ebuild_phase (phase-functions.sh:261-268) drops __qa_call's status and
/// ebuild.sh ends with `__ebuild_main ${EBUILD_SH_ARGS}; exit 0`
/// (ebuild.sh:850-851); only die fails a phase.
#[test]
fn a_phase_function_returning_nonzero_does_not_fail_the_phase() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let dir = tempfile::tempdir().unwrap();
    let ebuild = dir.path().join("pkg-1.ebuild");
    write(
        &ebuild,
        "pre_src_compile() { false; }\n\
         src_compile() { printf 'compiled\\n'; return 1; }\n\
         post_src_compile() { [[ -n '' ]] && die never; }\n",
    );
    let dirs = BuildDirs::new(dir.path().join("build"), dir.path());
    dirs.create().unwrap();
    let context = PhaseContext {
        ebuild,
        cpv: "app-misc/pkg-1".to_string(),
        eapi: "8".to_string(),
        root: dir.path().join("root"),
        eprefix: String::new(),
        dirs: dirs.clone(),
        use_flags: Vec::new(),
    };

    let outcome =
        EbuildSpawner::new().run_phase(Phase::SrcCompile, &context.environment(Phase::SrcCompile));

    assert!(outcome.success, "{:?}", outcome.message);
    let log = std::fs::read_to_string(dirs.temp_dir.join("src_compile.log")).unwrap();
    assert!(log.contains("compiled"), "{log}");
}

#[test]
fn ebuild_src_install_populates_image_via_helpers() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let dir = tempfile::tempdir().unwrap();
    // A real ebuild whose src_install uses the bundled install helpers.
    let ebuild = dir.path().join("hello-1.ebuild");
    write(
        &ebuild,
        r#"EAPI=7
SLOT="0"
KEYWORDS="amd64"
src_install() {
    dobin "${T}/hello"
    dodir /var/lib/manual
    insinto /etc
    doins "${T}/hello.conf"
    dosym hello /usr/bin/hi
    keepdir /var/lib/hello
}
"#,
    );
    // Source files the ebuild installs (placed in $T, the temp dir).
    let build = dir.path().join("build");
    let t = build.join("temp");
    write(&t.join("hello"), "#!/bin/sh\necho hi\n");
    write(&t.join("hello.conf"), "greeting=hi\n");

    let image = run_phase(&ebuild, &build, Phase::SrcInstall);

    // The helpers installed everything under $D.
    assert!(image.join("usr/bin/hello").exists(), "dobin");
    assert!(image.join("var/lib/manual").is_dir(), "dodir");
    assert!(image.join("etc/hello.conf").exists(), "doins into /etc");
    assert!(image.join("usr/bin/hi").is_symlink(), "dosym");
    // Portage bin/ebuild-helpers/keepdir: .keep_<CATEGORY>_<PN>-<SLOT>.
    assert!(
        image.join("var/lib/hello/.keep_app-misc_hello-0").exists(),
        "keepdir"
    );
    assert_eq!(
        std::fs::read_to_string(image.join("etc/hello.conf")).unwrap(),
        "greeting=hi\n"
    );
}

#[test]
fn merge_with_ebuild_spawner_builds() {
    let _env_lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _unsafe_ebuild = UnsafeEbuildEnv::set();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    // A repo ebuild that installs a binary from $T during src_install.
    write(
        &repo.join("app-misc/hello/hello-1.ebuild"),
        r#"EAPI=7
SLOT="0"
KEYWORDS="amd64"
src_install() {
    dodir /usr/bin
    printf '#!/bin/sh\necho hi\n' > "${D}/usr/bin/hello"
    chmod +x "${D}/usr/bin/hello"
}
"#,
    );
    // A real synced repo ships an md5-cache entry (the metadata source for
    // ebuilds whose KEYWORDS/etc. come via eclasses or function bodies the
    // direct parser can't read). The loader prefers it.
    write(
        &repo.join("metadata/md5-cache/app-misc/hello-1"),
        "EAPI=7\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=\"amd64\"\nACCEPT_KEYWORDS=\"amd64\"\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        &format!("[gentoo]\nlocation = {}\n", repo.display()),
    );

    let session = Session::load(root, root).unwrap();
    let request = EmergeRequest::parse(["app-misc/hello"]).unwrap();
    // The phase context's EBUILD must point at the repo ebuild so the spawner
    // can source it. merge_action builds <build>/ebuild as EBUILD by default,
    // so supply the real image via image_for is NOT used here — instead we
    // point the spawner at the repo by symlinking the build's ebuild path.
    // Simplest: use image_for=None and let the spawner build D; but merge_action
    // sets EBUILD=<build>/ebuild. So we run the build ourselves through a custom
    // spawner that resolves the repo ebuild from the cpv.
    struct RepoSpawner {
        repo: std::path::PathBuf,
    }
    impl PhaseSpawner for RepoSpawner {
        fn run_phase(
            &mut self,
            phase: Phase,
            env: &BTreeMap<String, String>,
        ) -> diverge::executor::PhaseOutcome {
            // Rewrite EBUILD to the real repo ebuild for this cpv.
            let cpv = env.get("CATEGORY").cloned().unwrap_or_default();
            let pf = env.get("PF").cloned().unwrap_or_default();
            let ebuild = self
                .repo
                .join(&cpv)
                .join(pf.split('-').next().unwrap_or(&pf))
                .join(format!("{pf}.ebuild"));
            let mut env2 = env.clone();
            env2.insert("EBUILD".to_string(), ebuild.to_string_lossy().into_owned());
            std::fs::create_dir_all(env2.get("D").cloned().unwrap_or_default()).ok();
            let outcome = EbuildSpawner::new().run_phase(phase, &env2);
            assert!(outcome.success, "{phase:?}: {:?}", outcome.message);
            outcome
        }
    }
    let mut spawner = RepoSpawner { repo: repo.clone() };
    let report = session
        .merge_action(&request, &mut spawner, |_| None)
        .expect("merge");

    assert_eq!(report.merged, vec!["app-misc/hello-1"]);
    assert!(
        root.join("usr/bin/hello").exists(),
        "built binary merged into ROOT"
    );
    assert!(root.join("var/db/pkg/app-misc/hello-1/CONTENTS").exists());
}
