//! What a merge does when it replaces an installed instance whose files
//! meet the new image in unusual ways, and how that instance's removal is
//! reported, as dblink does it.
//!
//! References (`research/portage/lib/portage/dbapi/vartree.py`):
//! - dblink.mergeme's directory branch, :5714-5843: a symlink to an existing
//!   directory is kept and merged through (bug 834600); any other
//!   non-directory is renamed with _new_backup_path and reported with
//!   _eerror("preinst", ...) and a "bak" line (bug 664940).
//! - dblink._unmerge_pkgfiles, :3029-3061 (symlink_orphan) and :3083-3134
//!   (a symlink to a directory holding files the package does not own),
//!   _unmerge_protected_symlinks :3229-3321 and the "One or more symlinks to
//!   directories have been preserved" elog, :3197-3215.
//! - dblink.unmerge, :2622-2715: "!!! FAILED prerm: <retval>", the postrm's
//!   retval, the finally block's _eerror, and _elog_process with
//!   phasefilter ("prerm", "postrm"); MergeProcess._unregister processes
//!   those messages (_MergeProcess.py:318-323) (bug 192638).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use diverge::cli::EmergeRequest;
use diverge::dbapi::{PackageDb, PackageMetadata};
use diverge::executor::unmerge::{orphaned_dir_symlinks, unmerge_replaced, unmerge_with_owners};
use diverge::executor::{
    ConfigProtect,
    ContentEntry,
    MergeTransaction,
    Phase,
    PhaseOutcome,
    PhaseSpawner,
};
use diverge::session::{PostTransactionCommand, PostTransactionCommandRunner, Session};

const CPV: &str = "app-misc/tool-2";
const OLD: &str = "app-misc/tool-1";

fn write(path: &Path, value: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, value).unwrap();
}

#[cfg(unix)]
fn symlink(target: &str, link: &Path) {
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(target, link).unwrap();
}

fn dir(path: &str) -> ContentEntry {
    ContentEntry::Dir {
        path: path.to_string(),
    }
}

fn file(path: &str) -> ContentEntry {
    ContentEntry::File {
        path: path.to_string(),
        protected: false,
    }
}

fn sym(path: &str, target: &str) -> ContentEntry {
    ContentEntry::Symlink {
        path: path.to_string(),
        target: target.to_string(),
    }
}

#[cfg(unix)]
#[test]
fn a_directory_merges_through_a_directory_symlink_in_root() {
    let temp = tempfile::tempdir().unwrap();
    let (image, root) = (temp.path().join("image"), temp.path().join("root"));
    write(&root.join("usr/share/tool/real/data"), "1\n");
    symlink("real", &root.join("usr/share/tool/link"));
    write(&image.join("usr/share/tool/link/data2"), "2\n");

    let result = MergeTransaction::new(&image, &root, &ConfigProtect::new(&[], &[]))
        .run()
        .unwrap();

    assert!(root.join("usr/share/tool/link").is_symlink());
    assert_eq!(
        std::fs::read_to_string(root.join("usr/share/tool/real/data2")).unwrap(),
        "2\n"
    );
    // The symlink's path is recorded as a "dir" (outfile.write(... "dir" ...)).
    assert!(result.contents.contains(&dir("usr/share/tool/link")));
    assert!(result.blocked_directories.is_empty());
}

#[cfg(unix)]
#[test]
fn a_directory_symlink_another_package_owns_is_no_collision() {
    // _collision_protect checks only the image's files and symlinks
    // (vartree.py:3986-3988); the image's directory at the symlink's path is
    // not one.
    let temp = tempfile::tempdir().unwrap();
    let (image, root) = (temp.path().join("image"), temp.path().join("root"));
    std::fs::create_dir_all(root.join("usr/share/tool/real")).unwrap();
    symlink("real", &root.join("usr/share/tool/link"));
    write(&image.join("usr/share/tool/link/other"), "o\n");

    MergeTransaction::new(&image, &root, &ConfigProtect::new(&[], &[]))
        .with_existing_owner("app-misc/tool-1", &["usr/share/tool/link"])
        .with_protect_owned(true)
        .run()
        .unwrap();

    assert!(root.join("usr/share/tool/real/other").is_file());
}

#[cfg(unix)]
#[test]
fn a_file_or_dangling_symlink_in_the_way_of_a_directory_is_renamed() {
    let temp = tempfile::tempdir().unwrap();
    let (image, root) = (temp.path().join("image"), temp.path().join("root"));
    write(&root.join("usr/share/tool/web"), "old\n");
    symlink("missing", &root.join("usr/share/tool/dangling"));
    write(&image.join("usr/share/tool/web/index"), "new\n");
    write(&image.join("usr/share/tool/dangling/index"), "new\n");

    let result = MergeTransaction::new(&image, &root, &ConfigProtect::new(&[], &[]))
        .run()
        .unwrap();

    let web = root.join("usr/share/tool/web");
    let dangling = root.join("usr/share/tool/dangling");
    assert_eq!(
        std::fs::read_to_string(root.join("usr/share/tool/web.backup.0000")).unwrap(),
        "old\n"
    );
    assert!(
        root.join("usr/share/tool/dangling.backup.0000")
            .is_symlink()
    );
    assert!(web.is_dir() && dangling.is_dir());
    let mut blocked = result.blocked_directories.clone();
    blocked.sort();
    assert_eq!(
        blocked,
        [
            (
                dangling.clone(),
                root.join("usr/share/tool/dangling.backup.0000")
            ),
            (web.clone(), root.join("usr/share/tool/web.backup.0000")),
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_replaced_symlink_the_new_instance_lists_as_a_directory_is_an_orphan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(&root.join("usr/share/tool/real/data2"), "2\n");
    symlink("real", &root.join("usr/share/tool/link"));
    let old = [
        dir("usr/share/tool/real"),
        sym("usr/share/tool/link", "real"),
    ];
    let new = [
        dir("usr/share/tool/link"),
        file("usr/share/tool/link/data2"),
    ];

    let orphaned = orphaned_dir_symlinks(root, &old, &new).unwrap();
    assert_eq!(orphaned, ["usr/share/tool/link"]);

    // The caller leaves out what the new instance claims; the new instance
    // owns the symlink, so _unmerge_protected_symlinks returns early and
    // only the "preserved" message is logged.
    let result = unmerge_replaced(
        root,
        &[dir("usr/share/tool/real")],
        &[],
        &["usr/share/tool/link", "usr/share/tool/link/data2"],
        &orphaned,
    )
    .unwrap();
    assert!(root.join("usr/share/tool/link").is_symlink());
    let lines: Vec<&str> = result.elog.iter().map(|(_, line)| line.as_str()).collect();
    assert_eq!(
        lines[0],
        "One or more symlinks to directories have been preserved in order to"
    );
    assert_eq!(
        lines[lines.len() - 2],
        format!(
            "\t{}",
            root.canonicalize()
                .unwrap()
                .join("usr/share/tool/link")
                .display()
        )
    );
    assert!(result.elog.iter().all(|(class, _)| *class == "LOG"));
}

#[cfg(unix)]
#[test]
fn a_directory_symlink_holding_another_packages_files_is_kept_or_removed() {
    // Another package owns the symlink path: it is kept.
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(&root.join("usr/share/tool/real/data"), "1\n");
    write(&root.join("usr/share/tool/real/other"), "o\n");
    symlink("real", &root.join("usr/share/tool/link"));
    let contents = [
        dir("usr/share/tool"),
        dir("usr/share/tool/real"),
        file("usr/share/tool/real/data"),
        sym("usr/share/tool/link", "real"),
    ];
    let result = unmerge_with_owners(
        root,
        &contents,
        &["usr/share/tool/link", "usr/share/tool/link/other"],
    )
    .unwrap();
    assert!(root.join("usr/share/tool/link").is_symlink());
    assert!(!root.join("usr/share/tool/real/data").exists());
    let lines: Vec<&str> = result.elog.iter().map(|(_, line)| line.as_str()).collect();
    assert_eq!(lines[1], "Directory symlink(s) may need protection:");
    assert!(lines.contains(&"One or more symlinks to directories have been preserved in order to"));
    assert!(!lines.iter().any(|line| line.contains("safe to remove")));

    // Nobody owns it: it is removed, with the directories it leaves empty.
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(&root.join("usr/share/tool/real/data"), "1\n");
    write(&root.join("usr/share/tool/real/other"), "o\n");
    symlink("real", &root.join("usr/share/tool/link"));
    let result = unmerge_with_owners(root, &contents, &["usr/share/tool/real/other"]).unwrap();
    assert!(!root.join("usr/share/tool/link").exists());
    assert!(root.join("usr/share/tool/real/other").exists());
    let lines: Vec<&str> = result.elog.iter().map(|(_, line)| line.as_str()).collect();
    assert!(
        lines.contains(
            &"The above directory symlink(s) are all safe to remove. Removing them now..."
        )
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("One or more symlinks"))
    );

    // Only this package's regular files behind it: unmerged as usual.
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(&root.join("usr/share/tool/real/data"), "1\n");
    symlink("real", &root.join("usr/share/tool/link"));
    let owned = [
        dir("usr/share/tool/real"),
        file("usr/share/tool/link/data"),
        sym("usr/share/tool/link", "real"),
    ];
    let result = unmerge_with_owners(root, &owned, &[]).unwrap();
    assert!(!root.join("usr/share/tool/link").exists());
    assert!(result.elog.is_empty());
}

/// Builds tool-2 with `image` files; the removal phases of the replaced
/// tool-1 fail with status 1 when `failing_removal` is set, and its postrm
/// logs an ewarn.
struct Build {
    image: Vec<(&'static str, &'static str)>,
    failing_removal: bool,
}

impl PhaseSpawner for Build {
    fn run_phase(&mut self, phase: Phase, env: &BTreeMap<String, String>) -> PhaseOutcome {
        let removal = env.contains_key("REPLACED_BY_VERSION");
        if phase == Phase::SrcInstall {
            let image = PathBuf::from(&env["D"]);
            for (path, contents) in &self.image {
                write(&image.join(path), contents);
            }
            let build_info = PathBuf::from(&env["PORTAGE_BUILDDIR"]).join("build-info");
            for (key, value) in [
                ("CATEGORY", "app-misc\n"),
                ("PF", "tool-2\n"),
                ("SLOT", "0\n"),
                ("EAPI", "8\n"),
                ("USE", "\n"),
                ("tool-2.ebuild", "EAPI=8\n"),
            ] {
                write(&build_info.join(key), value);
            }
        }
        if removal && phase == Phase::PkgPostrm {
            write(
                &PathBuf::from(&env["T"]).join("logging/postrm"),
                "WARN postrm of 1\n",
            );
        }
        let failed = removal && self.failing_removal;
        PhaseOutcome {
            phase,
            success: !failed,
            message: None,
            exit_code: Some(i32::from(failed)),
        }
    }
}

struct NoCommands;

impl PostTransactionCommandRunner for NoCommands {
    fn run(&mut self, _command: &PostTransactionCommand) -> Result<(), String> {
        Ok(())
    }
}

fn session(root: &Path) -> Session {
    let mut available = PackageDb::new();
    available.insert(
        CPV,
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

fn install_old(root: &Path, contents: &[ContentEntry]) {
    diverge::vardb::record_install(
        &diverge::vardb::vdb_path(root),
        OLD,
        &PackageMetadata {
            slot: Some("0".to_string()),
            eapi: Some("8".to_string()),
            deps: BTreeMap::from([("DEFINED_PHASES".to_string(), "prerm postrm".to_string())]),
            ..PackageMetadata::default()
        },
        contents,
    )
    .unwrap();
    write(
        &root.join("var/db/pkg").join(OLD).join("tool-1.ebuild"),
        "EAPI=8\n",
    );
}

fn merge(root: &Path, build: &mut Build) -> diverge::session::MergeReport {
    session(root)
        .merge_action_with_post_transaction_runner(
            &EmergeRequest::parse([format!("={CPV}")]).unwrap(),
            build,
            &mut NoCommands,
            |_| None,
        )
        .expect("merge")
}

#[test]
fn failed_removal_phases_of_the_replaced_instance_are_reported() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    install_old(root, &[]);
    let mut build = Build {
        image: vec![("usr/share/tool/version", "2\n")],
        failing_removal: true,
    };

    let report = merge(root, &mut build);

    let console = &report.console[CPV].install;
    let prerm = console.find("!!! FAILED prerm: 1\n").expect(console);
    let postrm = console.find("!!! FAILED postrm: 1\n").expect(console);
    assert!(prerm < postrm, "{console}");
    // The replaced instance's messages come first: the finally block's
    // _eerror for the postrm's retval, then the ebuild's postrm messages.
    let old = &report.elog[0];
    assert_eq!(old.cpv, OLD);
    assert_eq!(old.log_file, None);
    assert_eq!(
        old.messages[0],
        (
            "ERROR".to_string(),
            "The 'postrm' phase of the 'app-misc/tool-1' package has failed with exit".to_string()
        )
    );
    assert_eq!(
        old.messages.last(),
        Some(&("WARN".to_string(), "postrm of 1".to_string()))
    );
    assert!(
        console
            .contains(" * The 'postrm' phase of the 'app-misc/tool-1' package has failed with exit\n * value 1.\n"),
        "{console}"
    );
}

#[test]
fn successful_removal_phases_report_only_the_ebuild_messages() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    install_old(root, &[]);
    let mut build = Build {
        image: vec![("usr/share/tool/version", "2\n")],
        failing_removal: false,
    };

    let report = merge(root, &mut build);

    let console = &report.console[CPV].install;
    assert!(!console.contains("!!! FAILED"), "{console}");
    assert_eq!(report.elog[0].cpv, OLD);
    assert_eq!(
        report.elog[0].messages,
        [("WARN".to_string(), "postrm of 1".to_string())]
    );
}

#[cfg(unix)]
#[test]
fn a_package_replacing_its_directory_symlink_merges_through_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(&root.join("usr/share/tool/real/data"), "1\n");
    symlink("real", &root.join("usr/share/tool/link"));
    install_old(
        root,
        &[
            dir("usr"),
            dir("usr/share"),
            dir("usr/share/tool"),
            dir("usr/share/tool/real"),
            file("usr/share/tool/real/data"),
            sym("usr/share/tool/link", "real"),
        ],
    );
    let mut build = Build {
        image: vec![("usr/share/tool/link/data2", "2\n")],
        failing_removal: false,
    };

    let report = merge(root, &mut build);

    assert!(root.join("usr/share/tool/link").is_symlink());
    assert!(root.join("usr/share/tool/real/data2").is_file());
    assert!(!root.join("usr/share/tool/real/data").exists());
    let contents =
        std::fs::read_to_string(root.join("var/db/pkg").join(CPV).join("CONTENTS")).unwrap();
    assert!(
        contents.contains("dir /usr/share/tool/link\n"),
        "{contents}"
    );
    let old = &report.elog[0];
    assert_eq!(old.cpv, OLD);
    let lines: Vec<&str> = old.messages.iter().map(|(_, line)| line.as_str()).collect();
    assert!(lines.contains(&"One or more symlinks to directories have been preserved in order to"));
    assert!(
        lines.contains(
            &format!(
                "\t{}",
                root.canonicalize()
                    .unwrap()
                    .join("usr/share/tool/link")
                    .display()
            )
            .as_str()
        )
    );
}

#[test]
fn a_file_blocking_a_directory_is_reported_in_preinst() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(&root.join("usr/share/tool/web"), "1\n");
    install_old(root, &[dir("usr/share/tool"), file("usr/share/tool/web")]);
    let mut build = Build {
        image: vec![("usr/share/tool/web/index", "2\n")],
        failing_removal: false,
    };

    let report = merge(root, &mut build);

    let web = root.join("usr/share/tool/web");
    let backup = root.join("usr/share/tool/web.backup.0000");
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), "1\n");
    let console = &report.console[CPV].install;
    let expected = format!(
        " * \n * Installation of a directory is blocked by a file:\n *   '{}'\n \
         * This file will be renamed to a different name:\n *   '{}'\n * \nbak {} {}.backup\n",
        web.display(),
        backup.display(),
        web.display(),
        web.display()
    );
    assert!(console.contains(&expected), "{console}");
    let new = report.elog.iter().find(|entry| entry.cpv == CPV).unwrap();
    assert_eq!(
        new.messages[1],
        (
            "ERROR".to_string(),
            "Installation of a directory is blocked by a file:".to_string()
        )
    );
}
