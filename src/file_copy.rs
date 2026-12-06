//! File copying that preserves Unix metadata and optionally extended attributes.

use std::ffi::OsStr;
use std::io;
use std::path::Path;

/// Options for [`copy_file_with`].
#[derive(Debug, Clone, Copy, Default)]
pub struct CopyOptions<'a> {
    /// Copy source extended attributes to the destination.
    pub copy_xattrs: bool,
    /// Exact extended-attribute names to leave uncopied.
    pub exclude_xattrs: &'a [&'a OsStr],
}

/// Details that cannot be represented by `std::fs::copy`'s byte count alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyResult {
    pub bytes_copied: u64,
    /// False only when preserving uid/gid was denied by the operating system.
    pub ownership_preserved: bool,
}

/// Copies a regular file while preserving mode, mtime, and ownership when permitted.
pub fn copy_file(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
) -> io::Result<CopyResult> {
    copy_file_with(source, destination, CopyOptions::default())
}

/// Copies a regular file with metadata and configurable extended attributes.
pub fn copy_file_with(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    options: CopyOptions<'_>,
) -> io::Result<CopyResult> {
    imp::copy_file(source.as_ref(), destination.as_ref(), options)
}

#[cfg(unix)]
mod imp {
    use std::fs::{File, FileTimes, OpenOptions, Permissions};
    use std::io;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
    use std::path::Path;

    use super::{CopyOptions, CopyResult};
    use crate::xattr::{self, SymlinkMode};

    pub(super) fn copy_file(
        source: &Path,
        destination: &Path,
        options: CopyOptions<'_>,
    ) -> io::Result<CopyResult> {
        let mut source_file = File::open(source)?;
        if !source_file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source is not a regular file",
            ));
        }

        let mut destination_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(destination)?;
        let bytes_copied = io::copy(&mut source_file, &mut destination_file)?;
        let source_metadata = source_file.metadata()?;
        let destination_metadata = destination_file.metadata()?;

        let ownership_preserved = if source_metadata.uid() == destination_metadata.uid()
            && source_metadata.gid() == destination_metadata.gid()
        {
            true
        } else {
            match chown(
                destination,
                Some(source_metadata.uid()),
                Some(source_metadata.gid()),
            ) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => false,
                Err(error) => return Err(error),
            }
        };

        destination_file
            .set_permissions(Permissions::from_mode(source_metadata.mode() & 0o7777))?;
        destination_file.set_times(FileTimes::new().set_modified(source_metadata.modified()?))?;

        if options.copy_xattrs {
            xattr::copy(
                source,
                destination,
                SymlinkMode::Follow,
                options.exclude_xattrs,
            )?;
        }

        Ok(CopyResult {
            bytes_copied,
            ownership_preserved,
        })
    }
}

#[cfg(not(unix))]
mod imp {
    use std::io;
    use std::path::Path;

    use super::{CopyOptions, CopyResult};

    pub(super) fn copy_file(
        _source: &Path,
        _destination: &Path,
        _options: CopyOptions<'_>,
    ) -> io::Result<CopyResult> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "metadata-preserving file copy requires Unix",
        ))
    }
}
