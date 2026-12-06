#![cfg(unix)]

//! Observable ports of quickpkg behavior from:
//! - `research/portage/bin/quickpkg`
//! - `research/portage/lib/portage/dbapi/vartree.py` (`dblink.quickpkg`)
//! - `research/portage/lib/portage/gpkg.py` (`gpkg._quickpkg`)

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use diverge::binrepo::PackagesIndex;
use diverge::gpkg::{Gpkg, GpkgCompression};
use diverge::manifest::checksum_str;
use diverge::quickpkg::{
    QuickpkgDiagnostic,
    QuickpkgError,
    QuickpkgFormat,
    QuickpkgOptions,
    package,
};
use diverge::tbz2::{Tbz2, Tbz2Compression};

#[test]
fn gpkg_uses_live_contents_preserves_vdb_metadata_and_refreshes_index() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source-root");
    let pkgdir = temp.path().join("packages");
    fs::create_dir(&root).unwrap();

    let tool = root.join("usr/bin/tool");
    write(&tool, b"current tool\n");
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o751)).unwrap();
    fs::hard_link(&tool, root.join("usr/bin/tool-hard")).unwrap();
    symlink("tool", root.join("usr/bin/tool-link")).unwrap();
    write(&root.join("etc/modified.conf"), b"locally modified\n");
    write(&root.join("etc/unmodified.conf"), b"installed config\n");
    fs::create_dir_all(root.join("run")).unwrap();
    let fifo = root.join("run/tool.fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );

    let tool_md5 = md5(b"current tool\n");
    let original_config_md5 = md5(b"installed config\n");
    let contents = format!(
        concat!(
            "dir /etc\n",
            "obj /etc/modified.conf {original_config_md5} 1\n",
            "obj /etc/unmodified.conf {original_config_md5} 1\n",
            "fif /run/tool.fifo\n",
            "dir /usr\n",
            "dir /usr/bin\n",
            "obj /usr/bin/tool {tool_md5} 1\n",
            "obj /usr/bin/tool-hard {tool_md5} 1\n",
            "sym /usr/bin/tool-link -> old-tool 1\n",
            "obj /usr/share/missing 00000000000000000000000000000000 1\n",
        ),
        original_config_md5 = original_config_md5,
        tool_md5 = tool_md5,
    );
    write_vdb(
        &root,
        "app-misc/tool-1",
        &contents,
        &[
            ("BUILD_TIME", b"123456\n"),
            ("COUNTER", b"7\n"),
            ("USE", b"feature-a feature-b\n"),
            ("SLOT", b"0/1\n"),
            ("repository", b"gentoo\n"),
        ],
    );
    let mut options = QuickpkgOptions {
        format: QuickpkgFormat::Gpkg(GpkgCompression::None),
        include_unmodified_config: true,
        config_protect: vec!["/etc".to_string()],
        ..QuickpkgOptions::default()
    };
    options.emit.compress_index = true;

    let result = package(&root, &pkgdir, "app-misc/tool-1", &options).unwrap();

    assert_eq!(result.path, pkgdir.join("app-misc/tool-1.gpkg.tar"));
    assert_eq!(result.excluded_config, ["/etc/modified.conf"]);
    assert!(result.diagnostics.iter().any(|diagnostic| matches!(
        diagnostic,
        QuickpkgDiagnostic::Missing { path } if path == "/usr/share/missing"
    )));
    assert!(result.diagnostics.iter().any(|diagnostic| matches!(
        diagnostic,
        QuickpkgDiagnostic::Modified { path, .. } if path == "/etc/modified.conf"
    )));
    assert!(result.diagnostics.iter().any(|diagnostic| matches!(
        diagnostic,
        QuickpkgDiagnostic::Modified { path, expected, actual }
            if path == "/usr/bin/tool-link" && expected == "old-tool" && actual == "tool"
    )));

    let decoded = Gpkg::decode(&fs::read(&result.path).unwrap()).unwrap();
    for (key, value) in [
        ("BUILD_TIME", b"123456\n".as_slice()),
        ("COUNTER", b"7\n".as_slice()),
        ("USE", b"feature-a feature-b\n".as_slice()),
        ("SLOT", b"0/1\n".as_slice()),
        ("repository", b"gentoo\n".as_slice()),
    ] {
        assert_eq!(decoded.metadata.get(key).map(Vec::as_slice), Some(value));
    }
    assert_eq!(
        tar_entry(&decoded.image, "image/usr/bin/tool").data,
        b"current tool\n"
    );
    assert_eq!(
        tar_entry(&decoded.image, "image/usr/bin/tool").mode & 0o7777,
        0o751
    );
    let hardlink = tar_entry(&decoded.image, "image/usr/bin/tool-hard");
    assert_eq!(hardlink.kind, "hardlink");
    assert_eq!(
        hardlink.link.as_deref(),
        Some(Path::new("image/usr/bin/tool"))
    );
    let link = tar_entry(&decoded.image, "image/usr/bin/tool-link");
    assert_eq!(link.kind, "symlink");
    assert_eq!(link.link.as_deref(), Some(Path::new("tool")));
    assert_eq!(
        tar_entry(&decoded.image, "image/run/tool.fifo").kind,
        "fifo"
    );
    assert_eq!(
        tar_entry(&decoded.image, "image/etc/modified.conf").data,
        b"# empty file because --include-config=n when `quickpkg` was used\n"
    );
    assert_eq!(
        tar_entry(&decoded.image, "image/etc/unmodified.conf").data,
        b"installed config\n"
    );

    let index =
        PackagesIndex::parse(&fs::read_to_string(pkgdir.join("Packages")).unwrap()).unwrap();
    assert_eq!(index.packages.len(), 1);
    assert_eq!(index.packages[0].get("CPV"), Some("app-misc/tool-1"));
    assert_eq!(index.packages[0].get("BUILD_TIME"), Some("123456"));
    assert_eq!(index.packages[0].get("SLOT"), Some("0/1"));
    assert_eq!(index.packages[0].get("repository"), Some("gentoo"));
    assert!(pkgdir.join("Packages.gz").is_file());
    assert!(fs::read_dir(pkgdir.join("app-misc")).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("diverge-part")
    }));
}

#[test]
fn xpak_reads_only_the_alternate_root_and_records_supported_xattrs() {
    let temp = tempfile::tempdir().unwrap();
    let source_root = temp.path().join("alternate-root");
    let other_root = temp.path().join("target-root");
    let pkgdir = temp.path().join("packages");
    fs::create_dir(&source_root).unwrap();
    fs::create_dir(&other_root).unwrap();
    let source = source_root.join("opt/data");
    write(&source, b"from alternate root\n");
    write(&other_root.join("opt/data"), b"wrong root\n");
    write_vdb(
        &source_root,
        "app-misc/data-1",
        &format!("obj /opt/data {} 1\n", md5(b"from alternate root\n")),
        &[("SLOT", b"2\n"), ("repository", b"overlay\n")],
    );

    let xattrs = diverge::xattr::set(
        &source,
        "user.quickpkg",
        b"kept",
        diverge::xattr::SymlinkMode::Follow,
    )
    .is_ok();
    if xattrs {
        diverge::xattr::set(
            &source,
            "user.quickpkg.skip",
            b"excluded",
            diverge::xattr::SymlinkMode::Follow,
        )
        .unwrap();
    }
    let options = QuickpkgOptions {
        format: QuickpkgFormat::Xpak(Tbz2Compression::None),
        include_config: true,
        xattrs,
        xattr_exclude: vec!["user.quickpkg.skip".into()],
        ..QuickpkgOptions::default()
    };

    let result = package(&source_root, &pkgdir, "app-misc/data-1", &options).unwrap();

    assert_eq!(result.path, pkgdir.join("app-misc/data-1.tbz2"));
    let decoded = Tbz2::decode(&fs::read(&result.path).unwrap()).unwrap();
    assert_eq!(
        decoded.metadata.get("SLOT").map(Vec::as_slice),
        Some(b"2\n".as_slice())
    );
    let data = tar_entry(&decoded.image, "opt/data");
    assert_eq!(data.data, b"from alternate root\n");
    if xattrs {
        assert_eq!(
            data.pax
                .get("SCHILY.xattr.user.quickpkg")
                .map(Vec::as_slice),
            Some(b"kept".as_slice())
        );
        assert!(!data.pax.contains_key("SCHILY.xattr.user.quickpkg.skip"));
    }
    let index =
        PackagesIndex::parse(&fs::read_to_string(pkgdir.join("Packages")).unwrap()).unwrap();
    assert_eq!(index.packages[0].get("PATH"), Some("app-misc/data-1.tbz2"));
}

#[test]
fn unsafe_contents_and_symlink_escapes_never_emit_a_package() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let outside = temp.path().join("outside");
    let pkgdir = temp.path().join("packages");
    fs::create_dir(&root).unwrap();
    write(&outside.join("secret"), b"outside\n");
    write_vdb(
        &root,
        "app-misc/unsafe-1",
        "obj /../outside/secret 00000000000000000000000000000000 1\n",
        &[],
    );

    let error = package(
        &root,
        &pkgdir,
        "app-misc/unsafe-1",
        &QuickpkgOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(error, QuickpkgError::UnsafePath(_)));
    assert!(!pkgdir.join("Packages").exists());

    write_vdb(
        &root,
        "app-misc/unsafe-1",
        "obj /escape/secret 00000000000000000000000000000000 1\n",
        &[],
    );
    symlink(&outside, root.join("escape")).unwrap();
    let error = package(
        &root,
        &pkgdir,
        "app-misc/unsafe-1",
        &QuickpkgOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(error, QuickpkgError::UnsafePath(_)));
    assert!(!pkgdir.join("Packages").exists());
}

#[test]
fn symlinked_pkgdir_category_never_changes_an_outside_package() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let pkgdir = temp.path().join("packages");
    let outside = temp.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&pkgdir).unwrap();
    fs::create_dir(&outside).unwrap();
    write(&root.join("usr/bin/tool"), b"installed tool\n");
    write_vdb(
        &root,
        "app-misc/tool-1",
        &format!("obj /usr/bin/tool {} 1\n", md5(b"installed tool\n")),
        &[],
    );
    let outside_package = outside.join("tool-1.gpkg.tar");
    fs::write(&outside_package, b"outside package\n").unwrap();
    symlink(&outside, pkgdir.join("app-misc")).unwrap();

    let error = package(
        &root,
        &pkgdir,
        "app-misc/tool-1",
        &QuickpkgOptions::default(),
    )
    .unwrap_err();

    assert!(matches!(error, QuickpkgError::Package(_)));
    assert_eq!(fs::read(outside_package).unwrap(), b"outside package\n");
    assert!(!pkgdir.join("Packages").exists());
}

#[test]
fn final_symlinked_pkgdir_never_writes_outside() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let pkgdir = temp.path().join("packages");
    let outside = temp.path().join("outside");
    installed_tool(&root);
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("marker"), b"unchanged\n").unwrap();
    symlink(&outside, &pkgdir).unwrap();

    let error = package(
        &root,
        &pkgdir,
        "app-misc/tool-1",
        &QuickpkgOptions::default(),
    )
    .unwrap_err();

    assert!(matches!(error, QuickpkgError::UnsafePath(_)));
    assert_eq!(fs::read(outside.join("marker")).unwrap(), b"unchanged\n");
    assert!(!outside.join("app-misc/tool-1.gpkg.tar").exists());
    assert!(!outside.join("Packages").exists());
}

#[test]
fn intermediate_symlinked_pkgdir_never_creates_or_writes_outside() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let parent = temp.path().join("pkgdir-parent");
    let outside = temp.path().join("outside");
    installed_tool(&root);
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("marker"), b"unchanged\n").unwrap();
    symlink(&outside, parent.join("escape")).unwrap();
    let pkgdir = parent.join("escape/missing/tail");

    let error = package(
        &root,
        &pkgdir,
        "app-misc/tool-1",
        &QuickpkgOptions::default(),
    )
    .unwrap_err();

    assert!(matches!(error, QuickpkgError::UnsafePath(_)));
    assert_eq!(fs::read(outside.join("marker")).unwrap(), b"unchanged\n");
    assert!(!outside.join("missing").exists());
    assert!(!outside.join("Packages").exists());
}

#[test]
fn non_directory_pkgdir_components_are_rejected() {
    for intermediate in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let obstruction = temp.path().join("not-a-directory");
        installed_tool(&root);
        fs::write(&obstruction, b"unchanged\n").unwrap();
        let pkgdir = if intermediate {
            obstruction.join("missing-tail")
        } else {
            obstruction.clone()
        };

        let error = package(
            &root,
            &pkgdir,
            "app-misc/tool-1",
            &QuickpkgOptions::default(),
        )
        .unwrap_err();

        assert!(matches!(error, QuickpkgError::UnsafePath(_)));
        assert_eq!(fs::read(&obstruction).unwrap(), b"unchanged\n");
    }
}

#[test]
fn symlinked_source_roots_never_read_or_emit_outside_the_requested_root() {
    for intermediate in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        let pkgdir = temp.path().join("packages");
        installed_tool(&outside);
        let source_root = if intermediate {
            let requested = temp.path().join("requested");
            fs::create_dir(&requested).unwrap();
            symlink(&outside, requested.join("escape")).unwrap();
            requested.join("escape")
        } else {
            let requested = temp.path().join("requested");
            symlink(&outside, &requested).unwrap();
            requested
        };

        let error = package(
            &source_root,
            &pkgdir,
            "app-misc/tool-1",
            &QuickpkgOptions::default(),
        )
        .unwrap_err();

        assert!(matches!(error, QuickpkgError::UnsafePath(_)));
        assert!(!pkgdir.join("app-misc/tool-1.gpkg.tar").exists());
        assert!(!pkgdir.join("Packages").exists());
    }
}

#[test]
fn safe_relative_roots_and_pkgdirs_still_emit_atomically() {
    let cwd = std::env::current_dir().unwrap();
    let temp = tempfile::tempdir_in(&cwd).unwrap();
    let relative = temp.path().strip_prefix(&cwd).unwrap();
    let root = relative.join("root");
    let pkgdir = relative.join("packages/missing-tail");
    installed_tool(&root);

    let result = package(
        &root,
        &pkgdir,
        "app-misc/tool-1",
        &QuickpkgOptions::default(),
    )
    .unwrap();

    assert_eq!(
        result.path,
        cwd.join(&pkgdir).join("app-misc/tool-1.gpkg.tar")
    );
    assert!(cwd.join(&pkgdir).join("Packages").is_file());
    assert!(
        fs::read_dir(cwd.join(&pkgdir).join("app-misc"))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("diverge-part"))
    );
}

#[test]
fn format_selection_reuses_existing_compression_parsers() {
    assert_eq!(
        QuickpkgFormat::parse("gpkg", "zstd").unwrap(),
        QuickpkgFormat::Gpkg(GpkgCompression::Zstd)
    );
    assert_eq!(
        QuickpkgFormat::parse("tbz2", "bzip2").unwrap(),
        QuickpkgFormat::Xpak(Tbz2Compression::Bzip2)
    );
    assert!(QuickpkgFormat::parse("zip", "none").is_err());
}

#[derive(Debug)]
struct TarEntryView {
    kind: &'static str,
    data: Vec<u8>,
    link: Option<PathBuf>,
    mode: u32,
    pax: BTreeMap<String, Vec<u8>>,
}

fn tar_entry(archive: &[u8], wanted: &str) -> TarEntryView {
    let mut archive = tar::Archive::new(archive);
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        if entry.path().unwrap() != Path::new(wanted) {
            continue;
        }
        let entry_type = entry.header().entry_type();
        let kind = if entry_type.is_file() {
            "file"
        } else if entry_type.is_dir() {
            "directory"
        } else if entry_type.is_symlink() {
            "symlink"
        } else if entry_type.is_hard_link() {
            "hardlink"
        } else if entry_type.is_fifo() {
            "fifo"
        } else if entry_type.is_character_special() {
            "character device"
        } else if entry_type.is_block_special() {
            "block device"
        } else {
            "other"
        };
        let link = entry.link_name().unwrap().map(|path| path.into_owned());
        let mode = entry.header().mode().unwrap();
        let mut pax = BTreeMap::new();
        if let Some(extensions) = entry.pax_extensions().unwrap() {
            for extension in extensions {
                let extension = extension.unwrap();
                pax.insert(
                    extension.key().unwrap().to_string(),
                    extension.value_bytes().to_vec(),
                );
            }
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        return TarEntryView {
            kind,
            data,
            link,
            mode,
            pax,
        };
    }
    panic!("missing tar entry {wanted}");
}

fn write_vdb(root: &Path, cpv: &str, contents: &str, metadata: &[(&str, &[u8])]) {
    let package = root.join("var/db/pkg").join(cpv);
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("CONTENTS"), contents).unwrap();
    for (key, value) in metadata {
        fs::write(package.join(key), value).unwrap();
    }
}

fn installed_tool(root: &Path) {
    write(&root.join("usr/bin/tool"), b"installed tool\n");
    write_vdb(
        root,
        "app-misc/tool-1",
        &format!("obj /usr/bin/tool {} 1\n", md5(b"installed tool\n")),
        &[],
    );
}

fn md5(bytes: &[u8]) -> String {
    checksum_str(bytes, "MD5").unwrap()
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}
