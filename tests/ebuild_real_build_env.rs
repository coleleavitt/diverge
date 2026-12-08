//! The ebuild environment of real ::gentoo builds: the phase variables of a
//! prefixed install, the environment each phase saves for the next, and the
//! phase helpers eclasses call (use, use_with, has_version, ...), each
//! against the Portage code it ports.

#![cfg(unix)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use diverge::executor::ebuild_sh::EbuildSpawner;
use diverge::executor::phase::{BuildDirs, Phase, PhaseContext, PhaseOutcome, PhaseSpawner};
use diverge::executor::{PhaseQueries, QueryReply};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn context(dir: &Path, ebuild: &str, eprefix: &str) -> PhaseContext {
    let path = dir.join("repo/app-misc/pkg/pkg-1.ebuild");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, ebuild).unwrap();
    let dirs = BuildDirs::new(dir.join("build"), path.parent().unwrap());
    dirs.create_without_image().unwrap();
    PhaseContext {
        ebuild: path,
        cpv: "app-misc/pkg-1".to_string(),
        eapi: "8".to_string(),
        root: dir.join("root").join(eprefix.trim_start_matches('/')),
        eprefix: eprefix.to_string(),
        dirs,
        use_flags: Vec::new(),
    }
}

/// Runs `phases` in order, each with the context's environment plus `extra`.
fn run(
    spawner: &mut EbuildSpawner,
    context: &PhaseContext,
    phases: &[Phase],
    extra: &[(&str, &str)],
) -> PhaseOutcome {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    // SAFETY: serialized by ENV_LOCK; the phases read it in this process.
    unsafe { std::env::set_var("DIVERGE_ALLOW_UNSANDBOXED_EBUILD", "1") };
    let mut last = None;
    for phase in phases {
        let mut env = context.environment(*phase);
        env.extend(
            extra
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        let outcome = spawner.run_phase(*phase, &env);
        if !outcome.success {
            return outcome;
        }
        last = Some(outcome);
    }
    last.expect("at least one phase")
}

/// config.py:774-785 and doebuild.py:548-561 under PORTAGE_OVERRIDE_EPREFIX:
/// ROOT is `/` (stripped to empty from EAPI 7, config.py:3355-3358), EROOT
/// and BROOT and ESYSROOT the prefix, ED = D + EPREFIX, HOME the build's
/// homedir.
#[test]
fn prefixed_phase_environment_follows_portage() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().join("root").to_string_lossy().into_owned();
    let mut context = context(dir.path(), "EAPI=8\n", "");
    context.root = dir.path().join("root");
    context.eprefix = prefix.clone();
    let image = context.dirs.image_dir.to_string_lossy().into_owned();
    let home = context.dirs.build_dir.join("homedir");

    let env = context.environment(Phase::SrcCompile);
    assert_eq!(env["ROOT"], "");
    assert_eq!(env["EROOT"], prefix);
    assert_eq!(env["EPREFIX"], prefix);
    assert_eq!(env["BROOT"], prefix);
    assert_eq!(env["ESYSROOT"], prefix);
    assert_eq!(env["SYSROOT"], "");
    assert_eq!(env["ED"], format!("{image}{prefix}"));
    assert_eq!(env["HOME"], home.to_string_lossy());

    context.eapi = "6".to_string();
    let env = context.environment(Phase::SrcCompile);
    assert_eq!(env["ROOT"], "/");
    assert_eq!(env["ED"], format!("{image}{prefix}/"));
}

/// ebuild.sh:577-592: a phase after the first one sources the environment
/// the previous phase saved (phase-functions.sh:1209-1210), so what
/// src_configure exported (tc-export CC) reaches src_compile.
#[test]
fn phases_continue_from_the_saved_environment() {
    let dir = tempfile::tempdir().unwrap();
    let context = context(
        dir.path(),
        r#"EAPI=8
SLOT=0
src_configure() { export CC=configured-cc; MY_STATE=kept; }
src_compile() {
	[[ ${CC} == configured-cc && ${MY_STATE} == kept ]] || \
		die "lost: CC=${CC-unset} MY_STATE=${MY_STATE-unset}"
	default
}
"#,
        "",
    );

    let outcome = run(
        &mut EbuildSpawner::new(),
        &context,
        &[Phase::PkgSetup, Phase::SrcConfigure, Phase::SrcCompile],
        &[],
    );

    assert!(outcome.success, "{:?}", outcome.message);
}

/// config.environ sets no CC, CXX, AR, LD or MAKE: the ebuild and its
/// eclasses pick the toolchain (toolchain-funcs.eclass tc-getCC).
#[test]
fn compile_phase_gets_no_toolchain_variables() {
    let dir = tempfile::tempdir().unwrap();
    let context = context(
        dir.path(),
        r#"EAPI=8
SLOT=0
src_compile() {
	local name
	for name in CC CXX AR LD MAKE; do
		[[ -z ${!name+set} ]] || die "${name}=${!name}"
	done
	[[ ${TMPDIR} == "${T}" && ${TMP} == "${T}" && ${TEMP} == "${T}" ]] || die "TMPDIR=${TMPDIR}"
}
"#,
        "",
    );

    let outcome = run(
        &mut EbuildSpawner::new(),
        &context,
        &[Phase::SrcCompile],
        &[],
    );

    assert!(outcome.success, "{:?}", outcome.message);
}

/// The install helpers write under ${ED} (bin/ebuild-helpers/dobin,
/// doins, dosym ...), which holds EPREFIX.
#[test]
fn install_helpers_write_under_the_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let context = context(
        dir.path(),
        r#"EAPI=8
SLOT=0
src_install() {
	printf 'x\n' > "${T}/tool"
	dobin "${T}/tool"
	dosym tool /usr/bin/alias
}
"#,
        "/opt/pfx",
    );

    let outcome = run(
        &mut EbuildSpawner::new(),
        &context,
        &[Phase::SrcInstall],
        &[],
    );

    assert!(outcome.success, "{:?}", outcome.message);
    let ed = context.dirs.image_dir.join("opt/pfx");
    assert!(ed.join("usr/bin/tool").is_file());
    assert_eq!(
        std::fs::read_link(ed.join("usr/bin/alias")).unwrap(),
        Path::new("tool")
    );
    assert!(!context.dirs.image_dir.join("usr").exists());
}

/// phase-helpers.sh:256-282: from EAPI 5 on, use() dies on a flag outside
/// IUSE_EFFECTIVE (config.setcpv's ___in_portage_iuse).
#[test]
fn use_dies_on_a_flag_outside_iuse_effective() {
    let dir = tempfile::tempdir().unwrap();
    let context = context(
        dir.path(),
        "EAPI=8\nSLOT=0\nsrc_compile() { use foo; use prefix-guest; }\n",
        "",
    );

    let outcome = run(
        &mut EbuildSpawner::new(),
        &context,
        &[Phase::SrcCompile],
        &[("IUSE_EFFECTIVE", "foo")],
    );

    assert!(!outcome.success);
    let log = std::fs::read_to_string(context.dirs.temp_dir.join("build.log")).unwrap();
    assert!(
        log.contains("USE Flag 'prefix-guest' not in IUSE for app-misc/pkg-1"),
        "{log}"
    );
}

/// phase-helpers.sh use_with/use_enable (:288-330), in_iuse (:1225-1236),
/// get_libdir (:965-974) and isolated-functions.sh debug-print (:633-662).
#[test]
fn eclass_helpers_answer_like_portage() {
    let dir = tempfile::tempdir().unwrap();
    let context = context(
        dir.path(),
        r#"EAPI=8
SLOT=0
src_compile() {
	{
		use_with foo
		use_with bar bar-lib
		use_enable foo feature ""
		use_enable bar
		in_iuse foo && echo in-iuse-foo
		in_iuse baz || echo not-in-iuse-baz
		get_libdir
		ABI=amd64 LIBDIR_amd64=lib64 get_libdir
	} > "${T}/answers"
	debug-print-function src_compile one two
}
"#,
        "",
    );
    let mut context = context;
    context.use_flags = vec!["foo".to_string()];

    let outcome = run(
        &mut EbuildSpawner::new(),
        &context,
        &[Phase::SrcCompile],
        &[("IUSE_EFFECTIVE", "bar foo")],
    );

    assert!(outcome.success, "{:?}", outcome.message);
    let answers = std::fs::read_to_string(context.dirs.temp_dir.join("answers")).unwrap();
    assert_eq!(
        answers,
        "--with-foo\n--without-bar-lib\n--enable-feature=\n--disable-bar\nin-iuse-foo\nnot-in-iuse-baz\nlib\nlib64\n"
    );
    let debug = std::fs::read_to_string(context.dirs.temp_dir.join("eclass-debug.log")).unwrap();
    assert_eq!(
        debug,
        "src_compile: entering function, parameters: one two\n"
    );
}

#[derive(Debug, Default)]
struct RecordedQueries(Mutex<Vec<(String, String, String)>>);

impl PhaseQueries for RecordedQueries {
    fn query(&self, command: &str, root: &str, atom: &str) -> QueryReply {
        self.0
            .lock()
            .unwrap()
            .push((command.to_string(), root.to_string(), atom.to_string()));
        let installed = atom.contains("cat/a");
        match command {
            "has_version" => QueryReply {
                stdout: String::new(),
                stderr: String::new(),
                code: i32::from(!installed),
            },
            _ => QueryReply {
                stdout: if installed { "cat/a-2\n" } else { "\n" }.to_string(),
                stderr: String::new(),
                code: 0,
            },
        }
    }
}

/// phase-helpers.sh:853-959: has_version and best_version ask the emerge
/// process (QueryCommand) about ${ROOT%/}/${EPREFIX#/}, or BROOT for -b.
#[test]
fn has_version_and_best_version_ask_the_emerge_process() {
    let dir = tempfile::tempdir().unwrap();
    let context = context(
        dir.path(),
        r#"EAPI=8
SLOT=0
src_compile() {
	has_version ">=cat/a-1" || die "cat/a missing"
	has_version cat/b && die "cat/b present"
	has_version -b cat/a || die "cat/a missing from BROOT"
	[[ $(best_version cat/a) == cat/a-2 ]] || die "best_version: $(best_version cat/a)"
}
"#,
        "/opt/pfx",
    );
    let queries = Arc::new(RecordedQueries::default());
    let mut spawner = EbuildSpawner::new().with_queries(queries.clone());

    let outcome = run(
        &mut spawner,
        &context,
        &[Phase::SrcCompile],
        &[("PORTAGE_OVERRIDE_EPREFIX", "/opt/pfx")],
    );

    assert!(outcome.success, "{:?}", outcome.message);
    let root = format!("{}/opt/pfx", dir.path().join("root").display());
    let calls = queries.0.lock().unwrap().clone();
    let expected: Vec<(String, String, String)> = [
        ("has_version", root.as_str(), ">=cat/a-1"),
        ("has_version", root.as_str(), "cat/b"),
        ("has_version", "/opt/pfx", "cat/a"),
        ("best_version", root.as_str(), "cat/a"),
    ]
    .iter()
    .map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()))
    .collect();
    assert_eq!(calls, expected);
}

fn tool(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
}

/// estrip:496-513, 656-663: GNU strip runs with `--strip-unneeded -N
/// __gentoo_check_ldflags__ -R .comment -R .GCC.command.line -R
/// .note.gnu.gold-version` on executables, so .comment and .symtab go.
#[test]
fn install_strips_executables_like_estrip() {
    if !tool("cc") || !tool("readelf") || !tool("strip") || !tool("file") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let context = context(
        dir.path(),
        r#"EAPI=8
SLOT=0
src_install() {
	mkdir -p "${ED}/usr/bin" || die
	printf 'int main(void) { return 0; }\n' > "${T}/m.c"
	cc -o "${ED}/usr/bin/m" "${T}/m.c" || die
	cc -s -o "${ED}/usr/bin/prestripped" "${T}/m.c" || die
}
"#,
        "",
    );

    let outcome = run(
        &mut EbuildSpawner::new(),
        &context,
        &[Phase::SrcInstall],
        &[("PATH", &std::env::var("PATH").unwrap())],
    );

    assert!(outcome.success, "{:?}", outcome.message);
    // A binary the build already stripped is in NEEDED too and loses its
    // .comment section the same way (estrip:341-370).
    for name in ["m", "prestripped"] {
        let binary = context.dirs.image_dir.join("usr/bin").join(name);
        let sections = std::process::Command::new("readelf")
            .arg("-S")
            .arg(&binary)
            .output()
            .unwrap();
        let sections = String::from_utf8_lossy(&sections.stdout);
        assert!(!sections.contains(".comment"), "{name}: {sections}");
        assert!(!sections.contains(".symtab"), "{name}: {sections}");
    }
}
