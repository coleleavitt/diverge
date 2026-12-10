//! The installed-package (vdb) entry a merge writes, as Portage writes it.
//!
//! References:
//! - `research/portage/lib/portage/dbapi/vartree.py` (dblink.treewalk
//!   :5002-5012 copies the build-info directory, writes COUNTER; :5161
//!   `_consolidate_to_metadata_file`; dblink.unmerge :2545-2665)
//! - `research/portage/lib/portage/package/ebuild/doebuild.py`
//!   (`_post_src_install_soname_symlinks` :3103-3352, `_inject_libc_dep`
//!   :3060-3100)
//! - `research/portage/lib/portage/dep/soname/multilib_category.py`,
//!   `research/portage/lib/portage/util/elf/header.py`

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::dynlibs::{ElfHeader, NeededElfEntry, compute_multilib_category};
use diverge::executor::{ContentEntry, Phase, PhaseOutcome, PhaseSpawner};
use diverge::session::{PostTransactionCommand, PostTransactionCommandRunner, Session};

const CPV: &str = "app-misc/tool-2";

fn write(path: &Path, value: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, value).expect("write fixture");
}

/// The first bytes of an ELF file: `EI_CLASS`/`EI_DATA` at 4-5, `e_machine`
/// at 18 and `e_flags` at E_ENTRY + 3 * sizeof(uintN) (util/elf/header.py).
fn elf_header(class: u8, little: bool, machine: u16, flags: u32) -> Vec<u8> {
    let mut bytes = vec![0u8; 64];
    bytes[..4].copy_from_slice(b"\x7fELF");
    bytes[4] = class;
    bytes[5] = if little { 1 } else { 2 };
    let machine = if little {
        machine.to_le_bytes()
    } else {
        machine.to_be_bytes()
    };
    bytes[18..20].copy_from_slice(&machine);
    let offset = 24 + 3 * if class == 2 { 8 } else { 4 };
    let flags = if little {
        flags.to_le_bytes()
    } else {
        flags.to_be_bytes()
    };
    bytes[offset..offset + 4].copy_from_slice(&flags);
    bytes
}

fn category(class: u8, little: bool, machine: u16, flags: u32) -> Option<String> {
    let bytes = elf_header(class, little, machine, flags);
    let header = ElfHeader::read(&mut std::io::Cursor::new(bytes)).expect("header");
    compute_multilib_category(&header)
}

// compute_multilib_category (multilib_category.py:154-185): the machine's
// prefix with the class suffix, x32 for a 32-bit EM_X86_64, and the mips,
// riscv and loong ABIs from e_flags; anything else is no category.
#[test]
fn multilib_category_follows_machine_class_and_abi_flags() {
    assert_eq!(category(2, true, 62, 0).as_deref(), Some("x86_64"));
    assert_eq!(category(1, true, 62, 0).as_deref(), Some("x86_x32"));
    assert_eq!(category(1, true, 3, 0).as_deref(), Some("x86_32"));
    assert_eq!(category(2, false, 21, 0).as_deref(), Some("ppc_64"));
    assert_eq!(category(2, true, 183, 0).as_deref(), Some("arm_64"));
    assert_eq!(category(1, false, 8, 0x1000).as_deref(), Some("mips_o32"));
    assert_eq!(category(1, false, 8, 0x20).as_deref(), Some("mips_n32"));
    assert_eq!(category(2, false, 8, 0).as_deref(), Some("mips_n64"));
    assert_eq!(category(1, false, 8, 0), None);
    assert_eq!(category(2, true, 243, 0x5).as_deref(), Some("riscv_lp64d"));
    assert_eq!(category(2, true, 243, 0x1).as_deref(), Some("riscv_lp64"));
    assert_eq!(category(2, true, 243, 0x7), None);
    assert_eq!(
        category(2, true, 258, 0b011).as_deref(),
        Some("loong_lp64d")
    );
    assert_eq!(category(2, true, 0x9026, 0).as_deref(), Some("alpha_64"));
    assert_eq!(category(2, true, 999, 0), None);
    // An unknown class or data encoding leaves e_machine None.
    assert_eq!(category(3, true, 62, 0), None);
}

// str(NeededEntry) (NeededEntry.py:73-90): the six fields, the "  -  "
// runpath read back as empty, newline-terminated.
#[test]
fn needed_entry_is_written_back_with_its_category() {
    let mut entry =
        NeededElfEntry::parse("X86_64;/usr/bin/tool;;  -  ;libc.so.6,libm.so.6").unwrap();
    entry.multilib_category = Some("x86_64".to_string());
    assert_eq!(
        entry.to_string(),
        "X86_64;/usr/bin/tool;;;libc.so.6,libm.so.6;x86_64\n"
    );
}

/// `st_mtime_ns` of a directory.
fn mtime_ns(path: &Path) -> i128 {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).unwrap();
    i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec())
}

// dblink.treewalk copies every build-info file (:5002-5003), writes COUNTER
// without a newline (:5005-5012) and CONTENTS, and consolidates the
// metadata file last (_consolidate_to_metadata_file, :233-284): the fields
// of _METADATA_FILE_FIELDS whitespace-collapsed and sorted, stamped with
// the directory's mtime.
#[test]
fn vdb_entry_is_the_build_info_with_counter_contents_and_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let inforoot = temp.path().join("build-info");
    write(&inforoot.join("SLOT"), "0\n");
    write(&inforoot.join("EAPI"), "8\n");
    write(&inforoot.join("RDEPEND"), "dev-libs/a\n   dev-libs/b\n");
    write(&inforoot.join("CFLAGS"), "-O2 -pipe\n");
    write(&inforoot.join("tool-2.ebuild"), "EAPI=8\n");
    write(&inforoot.join("environment.bz2"), b"BZh9");
    write(&inforoot.join("repository"), "gentoo\n");
    // A binary package's build-info can carry the COUNTER of the system it
    // was built on: the merge writes over it.
    write(&inforoot.join("COUNTER"), "999");
    let vdb = temp.path().join("var/db/pkg");

    diverge::vardb::record_install_from_build_info(
        &vdb,
        "",
        CPV,
        &inforoot,
        None,
        &[ContentEntry::Dir {
            path: "usr".to_string(),
        }],
    )
    .unwrap();

    let entry = vdb.join(CPV);
    let mut names: Vec<String> = std::fs::read_dir(&entry)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "CFLAGS",
            "CONTENTS",
            "COUNTER",
            "EAPI",
            "RDEPEND",
            "SLOT",
            "environment.bz2",
            "metadata",
            "repository",
            "tool-2.ebuild"
        ]
    );
    assert_eq!(std::fs::read_to_string(entry.join("COUNTER")).unwrap(), "1");
    assert_eq!(
        std::fs::read_to_string(entry.join("CONTENTS")).unwrap(),
        "dir /usr\n"
    );
    assert_eq!(
        std::fs::read_to_string(entry.join("CFLAGS")).unwrap(),
        "-O2 -pipe\n"
    );
    let metadata = std::fs::read_to_string(entry.join("metadata")).unwrap();
    assert_eq!(
        metadata,
        format!(
            "#format=1\nCOUNTER=1\nEAPI=8\nRDEPEND=dev-libs/a dev-libs/b\nSLOT=0\nrepository=gentoo\n#dir_mtime={}\n",
            mtime_ns(&entry)
        )
    );

    // A changed entry no longer validates and is consolidated again; one
    // that still does is left alone (:254-260).
    write(&entry.join("USE"), "ssl\n");
    diverge::vardb::consolidate_metadata_file(&entry).unwrap();
    let rewritten = std::fs::read_to_string(entry.join("metadata")).unwrap();
    assert!(rewritten.contains("USE=ssl\n"), "{rewritten}");
    assert!(rewritten.ends_with(&format!("#dir_mtime={}\n", mtime_ns(&entry))));
    diverge::vardb::consolidate_metadata_file(&entry).unwrap();
    assert_eq!(
        std::fs::read_to_string(entry.join("metadata")).unwrap(),
        rewritten
    );
}

/// Builds a package the way the install phase leaves it: `image` files in
/// `${D}` and `build_info` files (what __dyn_install and install_qa_check
/// write: NEEDED.ELF.2 without a category, the raw environment dump).
struct BuildSpawner {
    image: Vec<(&'static str, Vec<u8>)>,
    build_info: Vec<(&'static str, &'static str)>,
    events: Rc<RefCell<Vec<String>>>,
}

impl PhaseSpawner for BuildSpawner {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        // pkg_postinst saves its environment when PORTAGE_UPDATE_ENV names
        // the new entry's environment.bz2 (phase-functions.sh:1091-1101):
        // the driver dumps it to ${T}/.update_environment.raw.
        if phase == Phase::PkgPostinst && env.contains_key("PORTAGE_UPDATE_ENV") {
            write(
                &PathBuf::from(&env["T"]).join(".update_environment.raw"),
                "declare -- FROM_POSTINST=\"2\"\n",
            );
        }
        if phase == Phase::SrcInstall {
            let image = PathBuf::from(&env["D"]);
            for (path, contents) in &self.image {
                write(&image.join(path), contents);
            }
            let build_info = PathBuf::from(&env["PORTAGE_BUILDDIR"]).join("build-info");
            for (key, value) in &self.build_info {
                write(&build_info.join(key), value);
            }
        }
        self.events.borrow_mut().push(format!(
            "{}{}",
            phase.func_name(),
            env.get("REPLACED_BY_VERSION")
                .map(|version| format!(" REPLACED_BY_VERSION={version}"))
                .unwrap_or_default()
        ));
        PhaseOutcome {
            exit_code: None,
            phase,
            success: true,
            message: None,
        }
    }
}

fn tool_build() -> BuildSpawner {
    let elf = elf_header(2, true, 62, 0);
    BuildSpawner {
        image: vec![
            ("usr/bin/tool", elf.clone()),
            ("usr/lib/libtool.so.2.0", elf),
        ],
        build_info: vec![
            ("CATEGORY", "app-misc\n"),
            ("PF", "tool-2\n"),
            ("SLOT", "0\n"),
            ("EAPI", "8\n"),
            ("USE", "\n"),
            ("SIZE", "128\n"),
            ("tool-2.ebuild", "EAPI=8\n"),
            (
                "NEEDED.ELF.2",
                "X86_64;/usr/bin/tool;;;libtool.so.2,libc.so.6\nX86_64;/usr/lib/libtool.so.2.0;libtool.so.2;;libc.so.6\n",
            ),
            (
                ".environment.raw",
                "declare -x FEATURES=\"sandbox\"\ndeclare -x PATH=\"/usr/bin\"\ndeclare -x CATEGORY=\"app-misc\"\nsrc_install () \n{ \n    :\n}\n",
            ),
        ],
        events: Rc::new(RefCell::new(Vec::new())),
    }
}

struct NoCommands;

impl PostTransactionCommandRunner for NoCommands {
    fn run(&mut self, _command: &PostTransactionCommand) -> Result<(), String> {
        Ok(())
    }
}

fn session(root: &Path, cpv: &str) -> Session {
    let mut available = PackageDb::new();
    available.insert(
        cpv,
        PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("8".to_string()),
            keywords: vec!["amd64".to_string()],
            ..PackageMetadata::default()
        },
    );
    Session {
        config_root: root.to_path_buf(),
        eroot: root.to_path_buf(),
        eprefix: String::new(),
        calling_environment: Default::default(),
        variables: BTreeMap::from([("ARCH".to_string(), "amd64".to_string())])
            .into_iter()
            .collect(),
        available,
        installed: diverge::vardb::load(diverge::vardb::vdb_path(root)).unwrap(),
        profile: None,
        repos: Vec::new(),
    }
}

fn installed(root: &Path, cpv: &str, rdepend: Option<&str>, extra: &[(&str, &str)]) {
    let mut deps = BTreeMap::from([("DEFINED_PHASES".to_string(), "prerm postrm".to_string())]);
    if let Some(rdepend) = rdepend {
        deps.insert("RDEPEND".to_string(), rdepend.to_string());
    }
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        cpv,
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("8".to_string()),
            deps,
            ..PackageMetadata::default()
        },
        &[],
    )
    .unwrap();
    for (name, value) in extra {
        write(&root.join("var/db/pkg").join(cpv).join(name), value);
    }
}

// A source merge: _post_src_install_soname_symlinks gives NEEDED.ELF.2 its
// multilib categories and writes REQUIRES/PROVIDES, _inject_libc_dep adds
// the installed libc to RDEPEND, the missing soname symlink is a QA notice,
// the build-info environment is the dump filtered (--allow-extra-vars keeps
// CATEGORY and FEATURES, --filter-path drops PATH) and bzip2ed, and the vdb
// entry is that build-info. The replaced instance's pkg_prerm and
// pkg_postrm run from its own entry, with REPLACED_BY_VERSION
// (vartree.py:5123-5143).
#[test]
fn source_merge_records_the_build_info_and_runs_the_replaced_removal_phases() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    installed(root, "virtual/libc-1", Some("sys-libs/glibc"), &[]);
    installed(root, "sys-libs/glibc-2.42", None, &[]);
    installed(
        root,
        "app-misc/tool-1",
        None,
        &[("tool-1.ebuild", "EAPI=8\n")],
    );
    let session = session(root, CPV);
    let request = EmergeRequest::parse(["=app-misc/tool-2"]).unwrap();
    let mut phases = tool_build();
    let events = Rc::clone(&phases.events);

    let report = session
        .merge_action_with_post_transaction_runner(&request, &mut phases, &mut NoCommands, |_| None)
        .expect("merge");

    assert_eq!(report.merged, [CPV]);
    let entry = root.join("var/db/pkg").join(CPV);
    let read = |name: &str| std::fs::read_to_string(entry.join(name)).unwrap();
    assert_eq!(
        read("NEEDED.ELF.2"),
        "X86_64;/usr/bin/tool;;;libtool.so.2,libc.so.6;x86_64\nX86_64;/usr/lib/libtool.so.2.0;libtool.so.2;;libc.so.6;x86_64\n"
    );
    assert_eq!(read("REQUIRES"), "x86_64: libc.so.6\n");
    assert_eq!(read("PROVIDES"), "x86_64: libtool.so.2\n");
    assert_eq!(read("RDEPEND"), ">=sys-libs/glibc-2.42\n");
    assert_eq!(read("SIZE"), "128\n");
    assert_eq!(read("tool-2.ebuild"), "EAPI=8\n");
    assert!(!entry.join(".environment.raw").exists());
    assert!(entry.join("metadata").is_file());
    // The build-info environment (the fake spawner leaves the build
    // directory in place).
    let environment = std::process::Command::new("bzip2")
        .arg("-dc")
        .arg(
            root.join("var/tmp/portage")
                .join(CPV)
                .join("build-info/environment.bz2"),
        )
        .output()
        .unwrap();
    let environment = String::from_utf8(environment.stdout).unwrap();
    assert!(
        environment.contains("declare -x FEATURES=\"sandbox\"\n"),
        "{environment}"
    );
    assert!(
        environment.contains("declare -x CATEGORY=\"app-misc\"\n"),
        "{environment}"
    );
    assert!(!environment.contains("PATH="), "{environment}");
    let console = &report.console[CPV].install;
    assert!(
        console.contains(" * QA Notice: Missing soname symlink(s):\n * \n * \tusr/lib/libtool.so.2 -> libtool.so.2.0\n * \n"),
        "{console}"
    );
    // pkg_postinst's saved environment replaced the build-info one.
    let environment = std::process::Command::new("bzip2")
        .arg("-dc")
        .arg(entry.join("environment.bz2"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(environment.stdout).unwrap(),
        "declare -- FROM_POSTINST=\"2\"\n"
    );
    let events = events.borrow();
    let prerm = events
        .iter()
        .position(|event| event == "pkg_prerm REPLACED_BY_VERSION=2")
        .expect("replaced instance's pkg_prerm");
    let postrm = events
        .iter()
        .position(|event| event == "pkg_postrm REPLACED_BY_VERSION=2")
        .expect("replaced instance's pkg_postrm");
    let postinst = events
        .iter()
        .position(|event| event == "pkg_postinst")
        .unwrap();
    assert!(prerm < postrm && postrm < postinst, "{events:?}");
    // dblink.merge cleans the build directory after the merge
    // (vartree.py:6136-6154).
    assert_eq!(
        events.last().map(String::as_str),
        Some("clean"),
        "{events:?}"
    );
    assert!(!root.join("var/db/pkg/app-misc/tool-1").exists());
}

fn merge(root: &Path, cpv: &str, phases: &mut BuildSpawner) -> diverge::session::MergeReport {
    session(root, cpv)
        .merge_action_with_post_transaction_runner(
            &EmergeRequest::parse([format!("={cpv}")]).unwrap(),
            phases,
            &mut NoCommands,
            |_| None,
        )
        .expect("merge")
}

// _post_src_install_soname_symlinks returns before anything else when
// install_qa_check wrote no NEEDED.ELF.2 (doebuild.py:3122-3133): no libc
// dependency is injected (the RDEPEND mangling sits after that return,
// :3135-3138) and no REQUIRES/PROVIDES are written.
#[test]
fn no_needed_file_means_no_soname_metadata_and_no_libc_dependency() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    installed(root, "virtual/libc-1", Some("sys-libs/glibc"), &[]);
    installed(root, "sys-libs/glibc-2.42", None, &[]);
    let mut phases = tool_build();
    phases
        .build_info
        .retain(|(name, _)| *name != "NEEDED.ELF.2");

    merge(root, CPV, &mut phases);

    let entry = root.join("var/db/pkg").join(CPV);
    for absent in ["RDEPEND", "REQUIRES", "PROVIDES", "NEEDED.ELF.2"] {
        assert!(!entry.join(absent).exists(), "{absent}");
    }
}

// _inject_libc_dep injects nothing for the libc package itself (pkgcmp of
// the same package is not None, doebuild.py:3067-3073).
#[test]
fn the_libc_package_gets_no_dependency_on_itself() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    installed(root, "virtual/libc-1", Some("sys-libs/glibc"), &[]);
    installed(root, "sys-libs/glibc-2.41", None, &[]);
    let mut phases = tool_build();
    for (name, value) in &mut phases.build_info {
        match *name {
            "CATEGORY" => *value = "sys-libs\n",
            "PF" => *value = "glibc-2.42\n",
            "tool-2.ebuild" => *name = "glibc-2.42.ebuild",
            _ => {}
        }
    }

    merge(root, "sys-libs/glibc-2.42", &mut phases);

    let entry = root.join("var/db/pkg/sys-libs/glibc-2.42");
    assert!(entry.join("REQUIRES").is_file());
    assert!(!entry.join("RDEPEND").exists());
}

// An ELF file with no multilib category is a QA notice unless QA_PREBUILT
// matches it (doebuild.py:3262-3270, 3329-3336); a package whose .so files
// provide nothing gets the blank PROVIDES error (:3320-3327,
// check_dyn_libs_inconsistent in util/_dyn_libs/dyn_libs.py:52-65).
#[test]
fn unrecognized_elf_files_and_blank_provides_are_reported() {
    let unknown = elf_header(2, true, 999, 0);
    let build = |qa_prebuilt: Option<&'static str>| {
        let mut phases = tool_build();
        phases.image = vec![("usr/lib/libodd.so", unknown.clone())];
        for (name, value) in &mut phases.build_info {
            if *name == "NEEDED.ELF.2" {
                *value = "UNKNOWN;/usr/lib/libodd.so;;;\n";
            }
        }
        if let Some(qa_prebuilt) = qa_prebuilt {
            phases.build_info.push(("QA_PREBUILT", qa_prebuilt));
        }
        phases
    };

    let temp = tempfile::tempdir().unwrap();
    let report = merge(temp.path(), CPV, &mut build(None));
    let console = &report.console[CPV].install;
    assert!(
        console.contains(" * Error! Installing dynamic libraries (.so) with blank PROVIDES!\n"),
        "{console}"
    );
    assert!(
        console.contains(" * QA Notice: Unrecognized ELF file(s):\n * \n * \tUNKNOWN;/usr/lib/libodd.so;;;;\n * \n"),
        "{console}"
    );
    assert_eq!(
        std::fs::read_to_string(
            temp.path()
                .join("var/db/pkg")
                .join(CPV)
                .join("NEEDED.ELF.2")
        )
        .unwrap(),
        "UNKNOWN;/usr/lib/libodd.so;;;;\n"
    );

    let temp = tempfile::tempdir().unwrap();
    let report = merge(temp.path(), CPV, &mut build(Some("/usr/lib/lib*.so\n")));
    assert!(!report.console[CPV].install.contains("Unrecognized ELF"));
}

// Package updates go through vardbapi.aux_update, which rebuilds a metadata
// file the per-field writes left stale (vartree.py:1137-1150): update_ents'
// dependency rewrites and move_slot_ent's SLOT (dbapi/__init__.py:402-439,
// 449-491).
#[test]
fn package_updates_rebuild_the_metadata_file() {
    let temp = tempfile::tempdir().unwrap();
    let inforoot = temp.path().join("build-info");
    write(&inforoot.join("SLOT"), "0\n");
    write(&inforoot.join("RDEPEND"), "dev-libs/old\n");
    write(&inforoot.join("repository"), "gentoo\n");
    let vdb = temp.path().join("var/db/pkg");
    diverge::vardb::record_install_from_build_info(&vdb, "", CPV, &inforoot, None, &[]).unwrap();
    let entry = vdb.join(CPV);
    let metadata = || std::fs::read_to_string(entry.join("metadata")).unwrap();

    let commands: Vec<_> = diverge::update::parse_updates("move dev-libs/old dev-libs/new\n")
        .unwrap()
        .into_iter()
        .map(|command| ("gentoo".to_string(), command))
        .collect();
    assert_eq!(
        diverge::vardb::apply_dependency_updates(&vdb, &commands).unwrap(),
        1
    );
    assert!(
        metadata().contains("RDEPEND=dev-libs/new\n"),
        "{}",
        metadata()
    );
    assert!(metadata().ends_with(&format!("#dir_mtime={}\n", mtime_ns(&entry))));

    assert_eq!(
        diverge::update::move_slot_ent(&vdb, "app-misc/tool", "0", "1", None).unwrap(),
        1
    );
    assert!(metadata().contains("SLOT=1\n"), "{}", metadata());
    assert!(metadata().ends_with(&format!("#dir_mtime={}\n", mtime_ns(&entry))));
}

// EbuildBuild._record_binpkg_info (EbuildBuild.py:502-523): a package
// built with --buildpkg records the binary package's MD5 and, under
// binpkg-multi-instance, its BUILD_ID in its build-info and so in the vdb;
// EbuildBinpkg puts BUILD_ID in the settings of the later phases
// (EbuildBinpkg.py:47-48).
#[test]
fn buildpkg_records_the_binary_package_md5_and_build_id() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut session = session(root, CPV);
    session.variables.insert(
        "FEATURES".to_string(),
        "binpkg-multi-instance -binpkg-signing".to_string(),
    );
    session
        .variables
        .insert("BINPKG_FORMAT".to_string(), "gpkg".to_string());
    let mut phases = tool_build();
    let events = Rc::clone(&phases.events);
    let build_ids: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
    let report = session
        .merge_action_with_post_transaction_runner(
            &EmergeRequest::parse(["--buildpkg", "=app-misc/tool-2"]).unwrap(),
            &mut RecordVariable {
                inner: &mut phases,
                name: "BUILD_ID",
                values: Rc::clone(&build_ids),
            },
            &mut NoCommands,
            |_| None,
        )
        .expect("merge");

    assert_eq!(report.packaged, [CPV]);
    let package = root.join("var/cache/binpkgs/app-misc/tool/tool-2-1.gpkg.tar");
    let md5 =
        diverge::manifest::checksum_str(&std::fs::read(&package).expect("binary package"), "MD5")
            .unwrap()
            + "\n";
    let entry = root.join("var/db/pkg").join(CPV);
    assert_eq!(
        std::fs::read_to_string(entry.join("BINPKGMD5")).unwrap(),
        md5
    );
    assert_eq!(
        std::fs::read_to_string(entry.join("BUILD_ID")).unwrap(),
        "1\n"
    );
    let events = events.borrow();
    let build_ids = build_ids.borrow();
    let preinst = events
        .iter()
        .position(|event| event == "pkg_preinst")
        .unwrap();
    assert_eq!(build_ids[preinst].as_deref(), Some("1"), "{events:?}");
    let install = events
        .iter()
        .position(|event| event == "src_install")
        .unwrap();
    assert_eq!(build_ids[install], None);
}

/// Records one variable of each phase's environment next to the wrapped
/// spawner's events.
struct RecordVariable<'a> {
    inner: &'a mut BuildSpawner,
    name: &'static str,
    values: Rc<RefCell<Vec<Option<String>>>>,
}

impl PhaseSpawner for RecordVariable<'_> {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        self.values.borrow_mut().push(env.get(self.name).cloned());
        self.inner.run_phase(phase, env)
    }
}

// A binary package merge: Binpkg runs the clean phase first
// (Binpkg.py:306-315), its phases are marked EMERGE_FROM=binary
// (doebuild.py:1310-1313) so they start from its saved environment, and
// the instance it replaces runs pkg_prerm in a build directory of its own
// under PKG_TMPDIR (doebuild.py:534-546).
#[test]
fn binary_merge_cleans_first_and_runs_from_the_binary_environment() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/tool/tool-2.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/tool-2"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nDEFINED_PHASES=prerm\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\nBINPKG_FORMAT=gpkg\n\
         FEATURES=\"binpkg-multi-instance -binpkg-signing\"\n",
    );
    let mut phases = tool_build();
    phases.build_info.extend([
        ("DEFINED_PHASES", "prerm\n"),
        ("KEYWORDS", "amd64\n"),
        ("repository", "gentoo\n"),
    ]);
    diverge::session::Session::load(root, root)
        .unwrap()
        .merge_action_with_post_transaction_runner(
            &EmergeRequest::parse(["--buildpkg", "=app-misc/tool-2"]).unwrap(),
            &mut phases,
            &mut NoCommands,
            |_| None,
        )
        .expect("build");
    phases.events.borrow_mut().clear();
    let emerge_from: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
    let temp_dirs: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
    let mut recorded = RecordVariable {
        inner: &mut phases,
        name: "EMERGE_FROM",
        values: Rc::clone(&emerge_from),
    };
    let mut recorded = RecordVariable2 {
        inner: &mut recorded,
        name: "T",
        values: Rc::clone(&temp_dirs),
    };

    diverge::session::Session::load(root, root)
        .unwrap()
        .merge_action_with_post_transaction_runner(
            &EmergeRequest::parse(["--usepkgonly", "--oneshot", "=app-misc/tool-2"]).unwrap(),
            &mut recorded,
            &mut NoCommands,
            |_| None,
        )
        .expect("binary merge");

    let events = phases.events.borrow();
    let emerge_from = emerge_from.borrow();
    let temp_dirs = temp_dirs.borrow();
    assert_eq!(
        events.first().map(String::as_str),
        Some("clean"),
        "{events:?}"
    );
    let preinst = events
        .iter()
        .position(|event| event == "pkg_preinst")
        .unwrap();
    assert_eq!(emerge_from[preinst].as_deref(), Some("binary"));
    let prerm = events
        .iter()
        .position(|event| event.starts_with("pkg_prerm"))
        .expect("the replaced instance's pkg_prerm");
    assert_eq!(emerge_from[prerm], None);
    assert_eq!(
        temp_dirs[prerm].as_deref().map(PathBuf::from),
        Some(
            root.join("var/tmp/portage/._unmerge_")
                .join(CPV)
                .join("temp")
        )
    );
    assert_eq!(
        temp_dirs[preinst].as_deref().map(PathBuf::from),
        Some(root.join("var/tmp/portage").join(CPV).join("temp"))
    );
}

// config.setcpv puts UseManager.getPUSE's flags into the package's config
// layer as PKGUSE (config.py:2000-2004): the user's package.use entries
// for the package (UseManager.py:563-579), in ordered_by_atom_specificity
// order with USE_EXPAND prefixes expanded (:337-366), without the `*/*`
// ones, which extract_global_USE_changes moves to USE (:581-594).
// __dyn_install saves it to build-info (phase-functions.sh:736-748).
#[cfg(unix)]
#[test]
fn the_phase_environment_carries_the_users_package_use_as_pkguse() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("var/db/repos/gentoo");
    write(&repo.join("profiles/repo_name"), "gentoo\n");
    write(
        &repo.join("app-misc/tool/tool-2.ebuild"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nIUSE=\"foo bar\"\n",
    );
    write(
        &repo.join("metadata/md5-cache/app-misc/tool-2"),
        "EAPI=8\nSLOT=0\nKEYWORDS=amd64\nIUSE=foo bar\n",
    );
    write(
        &root.join("etc/portage/repos.conf"),
        format!("[gentoo]\nlocation = {}\n", repo.display()),
    );
    write(
        &root.join("etc/portage/make.conf"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );
    write(
        &repo.join("profiles/test/make.defaults"),
        "ARCH=amd64\nACCEPT_KEYWORDS=amd64\n",
    );
    std::os::unix::fs::symlink(
        repo.join("profiles/test"),
        root.join("etc/portage/make.profile"),
    )
    .unwrap();
    write(
        &root.join("etc/portage/package.use"),
        "=app-misc/tool-2 VIDEO_CARDS: radeon\napp-misc/tool -foo\n\
         app-misc/* bar\n*/* foo\napp-misc/other baz\n",
    );
    let mut phases = tool_build();
    let pkguse: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
    let mut recorded = RecordVariable {
        inner: &mut phases,
        name: "PKGUSE",
        values: Rc::clone(&pkguse),
    };

    diverge::session::Session::load(root, root)
        .unwrap()
        .merge_action_with_post_transaction_runner(
            &EmergeRequest::parse(["=app-misc/tool-2"]).unwrap(),
            &mut recorded,
            &mut NoCommands,
            |_| None,
        )
        .expect("merge");

    let events = phases.events.borrow();
    let install = events
        .iter()
        .position(|event| event == "src_install")
        .unwrap();
    assert_eq!(
        pkguse.borrow()[install].as_deref(),
        Some("bar -foo video_cards_radeon")
    );
}

/// [`RecordVariable`] over any spawner.
struct RecordVariable2<'a> {
    inner: &'a mut dyn PhaseSpawner,
    name: &'static str,
    values: Rc<RefCell<Vec<Option<String>>>>,
}

impl PhaseSpawner for RecordVariable2<'_> {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        self.values.borrow_mut().push(env.get(self.name).cloned());
        self.inner.run_phase(phase, env)
    }
}
