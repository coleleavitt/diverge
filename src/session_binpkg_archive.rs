use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::gpkg::{TarEntry, TarKind, pad_tar_record, read_tar};
use crate::session::SessionError;

pub fn image_archive(image: &Path) -> Result<Vec<u8>, SessionError> {
    let mut out = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut out);
        // Symlinks are archived as links, as gpkg's tar does: following one
        // would store a copy of its target, or fail on a link whose target
        // another package provides (dangling inside the image).
        builder.follow_symlinks(false);
        append_entry(&mut builder, image, Path::new("image"))?;
        append_dir(&mut builder, image, image, Path::new("image"))?;
        builder
            .finish()
            .map_err(|err| SessionError::Io(format!("binary image tar: {err}")))?;
    }
    pad_tar_record(&mut out);
    Ok(out)
}

pub fn xpak_image_archive(image: &Path, xattrs: bool) -> Result<Vec<u8>, SessionError> {
    let mut command = Command::new("gtar");
    command.args(["-c", "-f", "-"]);
    if xattrs && gtar_supports_xattrs() {
        command.arg("--xattrs");
    }
    command.arg("-C").arg(image).arg(".");
    let output = crate::runtime::block_on(crate::executor::spawn::output(command))
        .map_err(|err| io_error(image, err))?;
    if !output.status.success() {
        return Err(gtar_error("create", &output.stderr));
    }
    let mut out = output.stdout;
    pad_tar_record(&mut out);
    Ok(out)
}

pub fn unpack_image_archive(bytes: &[u8], image: &Path) -> Result<(), SessionError> {
    let entries = read_tar(bytes).map_err(|err| SessionError::Io(err.to_string()))?;
    let entries = validate_entries(entries)?;
    validate_image_root(image)?;
    let mut extracted = HashSet::new();
    let mut directories = Vec::new();

    for (relative, entry) in entries {
        if relative.as_os_str().is_empty() {
            directories.push((image.to_path_buf(), entry));
            continue;
        }
        let destination = image.join(&relative);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|err| io_error(parent, err))?;
        }
        match entry.kind {
            TarKind::Directory => {
                std::fs::create_dir_all(&destination).map_err(|err| io_error(&destination, err))?;
                directories.push((destination, entry));
            }
            TarKind::File => {
                std::fs::write(&destination, &entry.data)
                    .map_err(|err| io_error(&destination, err))?;
                apply_metadata(&destination, &entry, false)?;
            }
            TarKind::Symlink => {
                let target = entry.link_name.as_ref().ok_or_else(|| {
                    SessionError::Io(format!("symlink '{}' has no target", relative.display()))
                })?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(target, &destination)
                    .map_err(|err| io_error(&destination, err))?;
                #[cfg(not(unix))]
                std::fs::write(&destination, target.to_string_lossy().as_bytes())
                    .map_err(|err| io_error(&destination, err))?;
                apply_metadata(&destination, &entry, true)?;
            }
            TarKind::Hardlink => {
                let target = entry.link_name.as_ref().ok_or_else(|| {
                    SessionError::Io(format!("hardlink '{}' has no target", relative.display()))
                })?;
                let target = strip_image_prefix(target)?;
                if !extracted.contains(&target) {
                    return Err(SessionError::Io(format!(
                        "unsafe binary image hardlink '{}' -> '{}'",
                        relative.display(),
                        target.display()
                    )));
                }
                std::fs::hard_link(image.join(target), &destination)
                    .map_err(|err| io_error(&destination, err))?;
            }
            TarKind::Fifo | TarKind::CharacterDevice | TarKind::BlockDevice => {
                create_special(&destination, &relative, &entry)?;
                apply_metadata(&destination, &entry, false)?;
            }
            TarKind::Other => {
                return Err(SessionError::Io(format!(
                    "unsupported binary image entry '{}'",
                    relative.display()
                )));
            }
        }
        extracted.insert(relative);
    }

    directories.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (directory, entry) in directories {
        apply_metadata(&directory, &entry, false)?;
    }
    Ok(())
}

pub fn unpack_xpak_image_archive(
    bytes: &[u8],
    image: &Path,
    xattrs: bool,
    xattr_exclude: Option<&str>,
) -> Result<(), SessionError> {
    crate::tbz2::validate_image_archive(bytes, crate::tbz2::MAX_PACKAGE_BYTES)
        .map_err(|err| SessionError::Io(err.to_string()))?;
    let mut command = Command::new("gtar");
    command.args(["-x", "-f", "-", "--same-permissions"]);
    if xattrs && gtar_supports_xattrs() {
        command.args(["--xattrs", "--xattrs-include=*"]);
        if let Some(exclude) = xattr_exclude.filter(|value| !value.trim().is_empty()) {
            for pattern in shell_words::split(exclude)
                .map_err(|err| SessionError::Config(format!("PORTAGE_XATTR_EXCLUDE: {err}")))?
            {
                command.arg(format!("--xattrs-exclude={pattern}"));
            }
        }
    }
    command
        .arg("-C")
        .arg(image)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let piped = crate::runtime::block_on(crate::executor::spawn::pipe_through(
        command,
        bytes,
        u64::MAX,
    ))
    .map_err(|err| io_error(image, err))?;
    let status = piped
        .read
        .and(piped.status)
        .map_err(|err| io_error(image, err))?;
    if !status.success() {
        return Err(gtar_error("extract", &piped.stderr));
    }
    piped.write.map_err(|err| io_error(image, err))?;
    Ok(())
}

fn gtar_supports_xattrs() -> bool {
    let mut command = Command::new("gtar");
    command.arg("--help");
    crate::runtime::block_on(crate::executor::spawn::output(command)).is_ok_and(|output| {
        output.status.success() && output.stdout.windows(8).any(|w| w == b"--xattrs")
    })
}

fn gtar_error(action: &str, stderr: &[u8]) -> SessionError {
    let detail = String::from_utf8_lossy(stderr);
    SessionError::Io(format!("gtar {action} failed: {}", detail.trim()))
}

fn append_dir(
    builder: &mut tar::Builder<&mut Vec<u8>>,
    root: &Path,
    directory: &Path,
    prefix: &Path,
) -> Result<(), SessionError> {
    let mut entries = std::fs::read_dir(directory)
        .map_err(|err| io_error(directory, err))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| io_error(directory, err))?;
    entries.sort_by_key(std::fs::DirEntry::path);
    for entry in entries {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .map_err(|_| SessionError::Io("binary image path escaped root".to_string()))?;
        let archive_path = prefix.join(relative);
        append_entry(builder, &path, &archive_path)?;
        if entry
            .file_type()
            .map_err(|err| io_error(&path, err))?
            .is_dir()
        {
            append_dir(builder, root, &path, prefix)?;
        }
    }
    Ok(())
}

/// One image path as gpkg's tarfile writes it: its stat in the header, with
/// only the permission bits as the mode (tarfile's _create_header writes
/// `info["mode"] & 0o7777`).
fn append_entry(
    builder: &mut tar::Builder<&mut Vec<u8>>,
    path: &Path,
    name: &Path,
) -> Result<(), SessionError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|err| io_error(path, err))?;
    let mut header = tar::Header::new_gnu();
    header.set_metadata_in_mode(&metadata, tar::HeaderMode::Complete);
    #[cfg(unix)]
    header.set_mode(std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o7777);
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        let target = std::fs::read_link(path).map_err(|err| io_error(path, err))?;
        builder
            .append_link(&mut header, name, target)
            .map_err(|err| io_error(path, err))
    } else if file_type.is_file() {
        let file = std::fs::File::open(path).map_err(|err| io_error(path, err))?;
        builder
            .append_data(&mut header, name, file)
            .map_err(|err| io_error(path, err))
    } else {
        header.set_size(0);
        builder
            .append_data(&mut header, name, std::io::empty())
            .map_err(|err| io_error(path, err))
    }
}

fn validate_entries(entries: Vec<TarEntry>) -> Result<Vec<(PathBuf, TarEntry)>, SessionError> {
    let mut result = Vec::with_capacity(entries.len());
    let mut paths = HashMap::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        let relative = strip_image_prefix(&entry.path)?;
        if paths
            .insert(relative.clone(), (entry.kind, index))
            .is_some()
        {
            return Err(SessionError::Io(format!(
                "duplicate binary image path '{}'",
                entry.path.display()
            )));
        }
        result.push((relative, entry));
    }

    for (index, (relative, entry)) in result.iter().enumerate() {
        if relative.as_os_str().is_empty() && entry.kind != TarKind::Directory {
            return Err(SessionError::Io(
                "image root is not a directory".to_string(),
            ));
        }
        if let Some(ancestor) = relative.ancestors().skip(1).find(|ancestor| {
            paths
                .get(*ancestor)
                .is_some_and(|(kind, _)| *kind != TarKind::Directory)
        }) {
            return Err(SessionError::Io(format!(
                "binary image path '{}' descends through non-directory '{}'",
                entry.path.display(),
                ancestor.display()
            )));
        }
        if u32::try_from(entry.uid).is_err() || u32::try_from(entry.gid).is_err() {
            return Err(SessionError::Io(format!(
                "binary image entry '{}' has an unsupported uid or gid",
                entry.path.display()
            )));
        }
        if entry.kind != TarKind::File && !entry.data.is_empty() {
            return Err(SessionError::Io(format!(
                "binary image entry '{}' has unexpected data",
                entry.path.display()
            )));
        }
        match entry.kind {
            TarKind::Symlink => {
                if entry
                    .link_name
                    .as_ref()
                    .is_none_or(|target| target.as_os_str().is_empty())
                {
                    return Err(SessionError::Io(format!(
                        "symlink '{}' has no target",
                        relative.display()
                    )));
                }
            }
            TarKind::Hardlink => {
                let target = entry.link_name.as_ref().ok_or_else(|| {
                    SessionError::Io(format!("hardlink '{}' has no target", relative.display()))
                })?;
                let target = strip_image_prefix(target)?;
                let Some((target_kind, target_index)) = paths.get(&target) else {
                    return Err(unsafe_hardlink(relative, &target));
                };
                if *target_index >= index
                    || !matches!(target_kind, TarKind::File | TarKind::Hardlink)
                {
                    return Err(unsafe_hardlink(relative, &target));
                }
            }
            TarKind::CharacterDevice | TarKind::BlockDevice
                if entry.device_major.is_none() || entry.device_minor.is_none() =>
            {
                return Err(SessionError::Io(format!(
                    "device '{}' has no major or minor number",
                    relative.display()
                )));
            }
            TarKind::Other => {
                return Err(SessionError::Io(format!(
                    "unsupported binary image entry '{}'",
                    relative.display()
                )));
            }
            TarKind::File
            | TarKind::Directory
            | TarKind::Fifo
            | TarKind::CharacterDevice
            | TarKind::BlockDevice => {}
        }
    }
    Ok(result)
}

fn unsafe_hardlink(path: &Path, target: &Path) -> SessionError {
    SessionError::Io(format!(
        "unsafe binary image hardlink '{}' -> '{}'",
        path.display(),
        target.display()
    ))
}

fn strip_image_prefix(path: &Path) -> Result<PathBuf, SessionError> {
    let relative = path.strip_prefix("image").map_err(|_| {
        SessionError::Io(format!(
            "binary image entry '{}' is outside image/",
            path.display()
        ))
    })?;
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(SessionError::Io(format!(
            "unsafe binary image path '{}'",
            path.display()
        )));
    }
    Ok(relative.to_path_buf())
}

fn validate_image_root(image: &Path) -> Result<(), SessionError> {
    let metadata = std::fs::symlink_metadata(image).map_err(|err| io_error(image, err))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(SessionError::Io(format!(
            "binary image extraction root '{}' is not a directory",
            image.display()
        )));
    }
    if std::fs::canonicalize(image).map_err(|err| io_error(image, err))? == Path::new("/") {
        return Err(SessionError::Io(
            "refusing to extract a binary image over host root".to_string(),
        ));
    }
    if std::fs::read_dir(image)
        .map_err(|err| io_error(image, err))?
        .next()
        .transpose()
        .map_err(|err| io_error(image, err))?
        .is_some()
    {
        return Err(SessionError::Io(format!(
            "binary image extraction root '{}' is not empty",
            image.display()
        )));
    }
    Ok(())
}

fn apply_metadata(path: &Path, entry: &TarEntry, symlink: bool) -> Result<(), SessionError> {
    set_owner(path, entry.uid, entry.gid, symlink)?;
    if !symlink {
        set_mode(path, entry.mode)?;
    }
    set_xattrs(path, &entry.xattrs, symlink)
}

#[cfg(unix)]
fn set_owner(path: &Path, uid: u64, gid: u64, symlink: bool) -> Result<(), SessionError> {
    use std::os::unix::fs::MetadataExt;

    let uid = u32::try_from(uid).map_err(|_| {
        SessionError::Io(format!(
            "{}: uid is outside the platform range",
            path.display()
        ))
    })?;
    let gid = u32::try_from(gid).map_err(|_| {
        SessionError::Io(format!(
            "{}: gid is outside the platform range",
            path.display()
        ))
    })?;
    let current = std::fs::symlink_metadata(path).map_err(|err| io_error(path, err))?;
    if current.uid() == uid && current.gid() == gid {
        return Ok(());
    }
    let result = if symlink {
        std::os::unix::fs::lchown(path, Some(uid), Some(gid))
    } else {
        std::os::unix::fs::chown(path, Some(uid), Some(gid))
    };
    result.map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            SessionError::Io(format!(
                "{}: {error}; preserving uid {uid} gid {gid} requires root or CAP_CHOWN",
                path.display()
            ))
        } else {
            io_error(path, error)
        }
    })
}

#[cfg(not(unix))]
fn set_owner(_path: &Path, _uid: u64, _gid: u64, _symlink: bool) -> Result<(), SessionError> {
    Ok(())
}

#[cfg(unix)]
fn set_xattrs(
    path: &Path,
    xattrs: &[(Vec<u8>, Vec<u8>)],
    symlink: bool,
) -> Result<(), SessionError> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let mode = if symlink {
        crate::xattr::SymlinkMode::NoFollow
    } else {
        crate::xattr::SymlinkMode::Follow
    };
    for (name, value) in xattrs {
        crate::xattr::set(path, OsStr::from_bytes(name), value, mode)
            .map_err(|err| io_error(path, err))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_xattrs(
    path: &Path,
    xattrs: &[(Vec<u8>, Vec<u8>)],
    _symlink: bool,
) -> Result<(), SessionError> {
    if xattrs.is_empty() {
        Ok(())
    } else {
        Err(SessionError::Io(format!(
            "{}: extended attributes are not supported on this platform",
            path.display()
        )))
    }
}

#[cfg(target_os = "linux")]
fn create_special(path: &Path, relative: &Path, entry: &TarEntry) -> Result<(), SessionError> {
    use std::ffi::{CString, c_char};
    use std::os::unix::ffi::OsStrExt;

    const S_IFIFO: u32 = 0o010000;
    const S_IFCHR: u32 = 0o020000;
    const S_IFBLK: u32 = 0o060000;

    let (file_type, device) = match entry.kind {
        TarKind::Fifo => (S_IFIFO, 0),
        TarKind::CharacterDevice | TarKind::BlockDevice => {
            let major = entry.device_major.ok_or_else(|| {
                SessionError::Io(format!(
                    "device '{}' has no major number",
                    relative.display()
                ))
            })?;
            let minor = entry.device_minor.ok_or_else(|| {
                SessionError::Io(format!(
                    "device '{}' has no minor number",
                    relative.display()
                ))
            })?;
            let file_type = if entry.kind == TarKind::CharacterDevice {
                S_IFCHR
            } else {
                S_IFBLK
            };
            (file_type, linux_device_id(major, minor))
        }
        _ => {
            return Err(SessionError::Io(format!(
                "unsupported binary image entry '{}'",
                relative.display()
            )));
        }
    };
    let path_c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| SessionError::Io(format!("{} contains a NUL byte", path.display())))?;
    unsafe extern "C" {
        fn mknod(pathname: *const c_char, mode: u32, dev: u64) -> i32;
    }
    if unsafe { mknod(path_c.as_ptr(), file_type | (entry.mode & 0o7777), device) } == 0 {
        return Ok(());
    }

    let error = std::io::Error::last_os_error();
    if matches!(entry.kind, TarKind::CharacterDevice | TarKind::BlockDevice)
        && error.kind() == std::io::ErrorKind::PermissionDenied
    {
        Err(SessionError::Io(format!(
            "{}: {error}; creating device '{}' requires root or CAP_MKNOD",
            path.display(),
            relative.display()
        )))
    } else {
        Err(io_error(path, error))
    }
}

#[cfg(target_os = "linux")]
fn linux_device_id(major: u32, minor: u32) -> u64 {
    let major = u64::from(major);
    let minor = u64::from(minor);
    ((major & 0xffff_f000) << 32)
        | ((major & 0x0000_0fff) << 8)
        | ((minor & 0xffff_ff00) << 12)
        | (minor & 0x0000_00ff)
}

#[cfg(not(target_os = "linux"))]
fn create_special(_path: &Path, relative: &Path, _entry: &TarEntry) -> Result<(), SessionError> {
    Err(SessionError::Io(format!(
        "special binary image entry '{}' is not supported on this platform",
        relative.display()
    )))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), SessionError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o7777))
        .map_err(|err| io_error(path, err))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), SessionError> {
    Ok(())
}

fn io_error(path: &Path, error: std::io::Error) -> SessionError {
    SessionError::Io(format!("{}: {error}", path.display()))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::process::Command;

    use super::*;

    struct TestEntry<'a> {
        path: &'a str,
        kind: tar::EntryType,
        mode: u32,
        link: Option<&'a Path>,
        device: Option<(u32, u32)>,
        xattrs: &'a [(&'a str, &'a [u8])],
        data: &'a [u8],
    }

    impl<'a> TestEntry<'a> {
        fn new(path: &'a str, kind: tar::EntryType) -> Self {
            Self {
                path,
                kind,
                mode: 0o644,
                link: None,
                device: None,
                xattrs: &[],
                data: &[],
            }
        }
    }

    #[test]
    fn gpkg_extraction_restores_fifo_metadata_and_xattrs() {
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("image-root");
        std::fs::create_dir(&image).unwrap();
        let xattrs_supported = fifo_xattrs_supported(temp.path());
        let attributes = [("SCHILY.xattr.user.diverge-test", b"preserved".as_slice())];
        let attributes = if xattrs_supported {
            attributes.as_slice()
        } else {
            &[]
        };
        let archive = test_archive(&[
            TestEntry {
                mode: 0o750,
                ..TestEntry::new("image/run", tar::EntryType::Directory)
            },
            TestEntry {
                mode: 0o620,
                xattrs: attributes,
                ..TestEntry::new("image/run/control.pipe", tar::EntryType::Fifo)
            },
        ]);

        unpack_image_archive(&archive, &image).unwrap();

        let fifo = image.join("run/control.pipe");
        let metadata = std::fs::symlink_metadata(&fifo).unwrap();
        let owner = std::fs::metadata(temp.path()).unwrap();
        assert!(metadata.file_type().is_fifo());
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o620);
        assert_eq!((metadata.uid(), metadata.gid()), (owner.uid(), owner.gid()));
        assert_eq!(
            std::fs::metadata(image.join("run"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o750
        );
        if xattrs_supported {
            assert_eq!(
                crate::xattr::get(
                    &fifo,
                    "user.diverge-test",
                    crate::xattr::SymlinkMode::Follow
                )
                .unwrap(),
                b"preserved"
            );
        }
    }

    #[test]
    fn gpkg_extraction_plans_devices_and_reports_missing_capability() {
        let archive = test_archive(&[
            TestEntry {
                mode: 0o600,
                device: Some((1, 3)),
                ..TestEntry::new("image/dev/console", tar::EntryType::Char)
            },
            TestEntry {
                mode: 0o640,
                device: Some((7, 0)),
                ..TestEntry::new("image/dev/loop", tar::EntryType::Block)
            },
        ]);
        let plan = validate_entries(read_tar(&archive).unwrap()).unwrap();
        assert!(plan.iter().any(|(_, entry)| {
            entry.kind == TarKind::CharacterDevice
                && entry.device_major == Some(1)
                && entry.device_minor == Some(3)
        }));
        assert!(plan.iter().any(|(_, entry)| {
            entry.kind == TarKind::BlockDevice
                && entry.device_major == Some(7)
                && entry.device_minor == Some(0)
        }));

        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("image-root");
        std::fs::create_dir(&image).unwrap();
        match unpack_image_archive(&archive, &image) {
            Ok(()) => {
                let character = std::fs::symlink_metadata(image.join("dev/console")).unwrap();
                let block = std::fs::symlink_metadata(image.join("dev/loop")).unwrap();
                assert!(character.file_type().is_char_device());
                assert!(block.file_type().is_block_device());
                assert_eq!(character.rdev(), linux_device_id(1, 3));
                assert_eq!(block.rdev(), linux_device_id(7, 0));
            }
            Err(error) => {
                assert!(
                    error.to_string().contains("root or CAP_MKNOD"),
                    "unexpected extraction error: {error}"
                );
                assert!(!image.join("dev/console").exists());
                assert!(!image.join("dev/loop").exists());
            }
        }
    }

    #[test]
    fn gpkg_extraction_rejects_conflicts_links_duplicates_and_sockets_before_writes() {
        assert_rejected_without_writes(
            &[
                TestEntry::new("image/run", tar::EntryType::Fifo),
                TestEntry {
                    data: b"escape",
                    ..TestEntry::new("image/run/payload", tar::EntryType::Regular)
                },
            ],
            "descends through non-directory",
        );

        let outside = Path::new("../../outside");
        assert_rejected_without_writes(
            &[TestEntry {
                link: Some(outside),
                ..TestEntry::new("image/escape", tar::EntryType::Link)
            }],
            "outside image/",
        );

        assert_rejected_without_writes(
            &[
                TestEntry {
                    data: b"first",
                    ..TestEntry::new("image/duplicate", tar::EntryType::Regular)
                },
                TestEntry {
                    data: b"second",
                    ..TestEntry::new("image/duplicate", tar::EntryType::Regular)
                },
            ],
            "duplicate",
        );

        assert_rejected_without_writes(
            &[TestEntry::new("image/socket", tar::EntryType::new(b's'))],
            "unsupported binary image entry",
        );
    }

    #[test]
    fn gpkg_extraction_rejects_a_write_through_an_absolute_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        let image = temp.path().join("image-root");
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(&image).unwrap();
        std::fs::write(outside.join("sentinel"), b"unchanged").unwrap();
        let archive = test_archive(&[
            TestEntry {
                link: Some(&outside),
                ..TestEntry::new("image/escape", tar::EntryType::Symlink)
            },
            TestEntry {
                data: b"overwrite",
                ..TestEntry::new("image/escape/sentinel", tar::EntryType::Regular)
            },
        ]);

        let error = unpack_image_archive(&archive, &image).unwrap_err();

        assert!(error.to_string().contains("descends through non-directory"));
        assert_eq!(
            std::fs::read(outside.join("sentinel")).unwrap(),
            b"unchanged"
        );
        assert!(std::fs::read_dir(image).unwrap().next().is_none());
    }

    fn test_archive(entries: &[TestEntry<'_>]) -> Vec<u8> {
        let owner = std::fs::metadata(".").unwrap();
        let mut bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut bytes);
            append_test_entry(
                &mut builder,
                owner.uid(),
                owner.gid(),
                &TestEntry {
                    mode: 0o755,
                    ..TestEntry::new("image", tar::EntryType::Directory)
                },
            );
            for entry in entries {
                append_test_entry(&mut builder, owner.uid(), owner.gid(), entry);
            }
            builder.finish().unwrap();
        }
        bytes
    }

    fn append_test_entry(
        builder: &mut tar::Builder<&mut Vec<u8>>,
        uid: u32,
        gid: u32,
        entry: &TestEntry<'_>,
    ) {
        if !entry.xattrs.is_empty() {
            builder
                .append_pax_extensions(entry.xattrs.iter().copied())
                .unwrap();
        }
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry.kind);
        header.set_mode(entry.mode);
        header.set_uid(u64::from(uid));
        header.set_gid(u64::from(gid));
        header.set_mtime(1);
        header.set_size(entry.data.len() as u64);
        if let Some(link) = entry.link {
            header.set_link_name(link).unwrap();
        }
        if let Some((major, minor)) = entry.device {
            header.set_device_major(major).unwrap();
            header.set_device_minor(minor).unwrap();
        }
        header.set_cksum();
        builder
            .append_data(&mut header, entry.path, io::Cursor::new(entry.data))
            .unwrap();
    }

    fn assert_rejected_without_writes(entries: &[TestEntry<'_>], message: &str) {
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("image-root");
        std::fs::create_dir(&image).unwrap();

        let error = unpack_image_archive(&test_archive(entries), &image).unwrap_err();

        assert!(
            error.to_string().contains(message),
            "unexpected extraction error: {error}"
        );
        assert!(std::fs::read_dir(image).unwrap().next().is_none());
    }

    fn fifo_xattrs_supported(directory: &Path) -> bool {
        let fifo = directory.join("xattr-probe.pipe");
        let Ok(status) = Command::new("mkfifo").arg(&fifo).status() else {
            return false;
        };
        if !status.success() {
            return false;
        }
        let supported = crate::xattr::set(
            &fifo,
            "user.diverge-test",
            b"probe",
            crate::xattr::SymlinkMode::Follow,
        )
        .is_ok();
        std::fs::remove_file(fifo).unwrap();
        supported
    }
}
