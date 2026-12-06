//! Extended-attribute operations with explicit symlink handling.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;

/// Controls whether an extended-attribute operation follows a final symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymlinkMode {
    Follow,
    NoFollow,
}

/// Lists extended-attribute names in deterministic order.
pub fn list(path: impl AsRef<Path>, mode: SymlinkMode) -> io::Result<Vec<OsString>> {
    imp::list(path.as_ref(), mode)
}

/// Reads an extended attribute as uninterpreted bytes.
pub fn get(
    path: impl AsRef<Path>,
    name: impl AsRef<OsStr>,
    mode: SymlinkMode,
) -> io::Result<Vec<u8>> {
    imp::get(path.as_ref(), name.as_ref(), mode)
}

/// Lists and reads all extended attributes in deterministic name order.
pub fn get_all(path: impl AsRef<Path>, mode: SymlinkMode) -> io::Result<Vec<(OsString, Vec<u8>)>> {
    list(path.as_ref(), mode)?
        .into_iter()
        .map(|name| get(path.as_ref(), &name, mode).map(|value| (name, value)))
        .collect()
}

/// Creates or replaces an extended attribute.
pub fn set(
    path: impl AsRef<Path>,
    name: impl AsRef<OsStr>,
    value: impl AsRef<[u8]>,
    mode: SymlinkMode,
) -> io::Result<()> {
    imp::set(path.as_ref(), name.as_ref(), value.as_ref(), mode)
}

/// Removes an extended attribute.
pub fn remove(
    path: impl AsRef<Path>,
    name: impl AsRef<OsStr>,
    mode: SymlinkMode,
) -> io::Result<()> {
    imp::remove(path.as_ref(), name.as_ref(), mode)
}

/// Matches an attribute name against a POSIX fnmatch pattern.
pub fn matches_pattern(name: impl AsRef<OsStr>, pattern: impl AsRef<OsStr>) -> io::Result<bool> {
    imp::matches_pattern(name.as_ref(), pattern.as_ref())
}

/// Copies all attributes except exact names in `exclude`.
pub fn copy(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    mode: SymlinkMode,
    exclude: &[&OsStr],
) -> io::Result<()> {
    for name in list(source.as_ref(), mode)? {
        if exclude.contains(&name.as_os_str()) {
            continue;
        }
        let value = get(source.as_ref(), &name, mode)?;
        set(destination.as_ref(), &name, value, mode)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use std::ffi::{CString, OsStr, OsString, c_char, c_int, c_void};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;
    use std::{io, ptr};

    use super::SymlinkMode;

    const ERANGE: i32 = 34;
    const MAX_READ_ATTEMPTS: usize = 4;

    type GetFn = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void, usize) -> isize;
    type ListFn = unsafe extern "C" fn(*const c_char, *mut c_char, usize) -> isize;
    type SetFn =
        unsafe extern "C" fn(*const c_char, *const c_char, *const c_void, usize, c_int) -> c_int;
    type RemoveFn = unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;

    unsafe extern "C" {
        fn fnmatch(pattern: *const c_char, string: *const c_char, flags: c_int) -> c_int;
        fn getxattr(
            path: *const c_char,
            name: *const c_char,
            value: *mut c_void,
            size: usize,
        ) -> isize;
        fn lgetxattr(
            path: *const c_char,
            name: *const c_char,
            value: *mut c_void,
            size: usize,
        ) -> isize;
        fn listxattr(path: *const c_char, list: *mut c_char, size: usize) -> isize;
        fn llistxattr(path: *const c_char, list: *mut c_char, size: usize) -> isize;
        fn setxattr(
            path: *const c_char,
            name: *const c_char,
            value: *const c_void,
            size: usize,
            flags: c_int,
        ) -> c_int;
        fn lsetxattr(
            path: *const c_char,
            name: *const c_char,
            value: *const c_void,
            size: usize,
            flags: c_int,
        ) -> c_int;
        fn removexattr(path: *const c_char, name: *const c_char) -> c_int;
        fn lremovexattr(path: *const c_char, name: *const c_char) -> c_int;
    }

    pub(super) fn matches_pattern(name: &OsStr, pattern: &OsStr) -> io::Result<bool> {
        const FNM_NOMATCH: c_int = 1;
        let name = name_cstring(name)?;
        let pattern = name_cstring(pattern)?;
        // SAFETY: both values are live, NUL-terminated C strings and flags is zero.
        match unsafe { fnmatch(pattern.as_ptr(), name.as_ptr(), 0) } {
            0 => Ok(true),
            FNM_NOMATCH => Ok(false),
            code => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("fnmatch failed with status {code}"),
            )),
        }
    }

    pub(super) fn list(path: &Path, mode: SymlinkMode) -> io::Result<Vec<OsString>> {
        let path = path_cstring(path)?;
        let call: ListFn = match mode {
            SymlinkMode::Follow => listxattr,
            SymlinkMode::NoFollow => llistxattr,
        };

        let bytes = read_sized(|buffer, size| {
            // SAFETY: `path` is NUL-terminated and `read_sized` supplies `size` writable bytes.
            unsafe { call(path.as_ptr(), buffer.cast(), size) }
        })?;
        let mut names: Vec<_> = bytes
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| OsString::from_vec(name.to_vec()))
            .collect();
        names.sort_unstable();
        Ok(names)
    }

    pub(super) fn get(path: &Path, name: &OsStr, mode: SymlinkMode) -> io::Result<Vec<u8>> {
        let path = path_cstring(path)?;
        let name = name_cstring(name)?;
        let call: GetFn = match mode {
            SymlinkMode::Follow => getxattr,
            SymlinkMode::NoFollow => lgetxattr,
        };

        read_sized(|buffer, size| {
            // SAFETY: both C strings live through the call and the output buffer is valid.
            unsafe { call(path.as_ptr(), name.as_ptr(), buffer.cast(), size) }
        })
    }

    pub(super) fn set(
        path: &Path,
        name: &OsStr,
        value: &[u8],
        mode: SymlinkMode,
    ) -> io::Result<()> {
        let path = path_cstring(path)?;
        let name = name_cstring(name)?;
        let call: SetFn = match mode {
            SymlinkMode::Follow => setxattr,
            SymlinkMode::NoFollow => lsetxattr,
        };
        // SAFETY: the C strings and byte slice remain valid for the duration of the call.
        let result = unsafe {
            call(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        zero_result(result)
    }

    pub(super) fn remove(path: &Path, name: &OsStr, mode: SymlinkMode) -> io::Result<()> {
        let path = path_cstring(path)?;
        let name = name_cstring(name)?;
        let call: RemoveFn = match mode {
            SymlinkMode::Follow => removexattr,
            SymlinkMode::NoFollow => lremovexattr,
        };
        // SAFETY: both arguments are live, NUL-terminated C strings.
        zero_result(unsafe { call(path.as_ptr(), name.as_ptr()) })
    }

    fn read_sized(mut call: impl FnMut(*mut u8, usize) -> isize) -> io::Result<Vec<u8>> {
        for _ in 0..MAX_READ_ATTEMPTS {
            let size = call(ptr::null_mut(), 0);
            if size < 0 {
                return Err(io::Error::last_os_error());
            }
            if size == 0 {
                return Ok(Vec::new());
            }

            let mut value = vec![0; size as usize];
            let read = call(value.as_mut_ptr(), value.len());
            if read >= 0 {
                value.truncate(read as usize);
                return Ok(value);
            }

            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERANGE) {
                return Err(error);
            }
        }

        Err(io::Error::other(
            "extended attribute changed repeatedly while it was read",
        ))
    }

    fn path_cstring(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "extended-attribute path contains a NUL byte",
            )
        })
    }

    fn name_cstring(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "extended-attribute name contains a NUL byte",
            )
        })
    }

    fn zero_result(result: c_int) -> io::Result<()> {
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::path::Path;

    use super::SymlinkMode;

    pub(super) fn list(_path: &Path, _mode: SymlinkMode) -> io::Result<Vec<OsString>> {
        Err(unsupported())
    }

    pub(super) fn get(_path: &Path, _name: &OsStr, _mode: SymlinkMode) -> io::Result<Vec<u8>> {
        Err(unsupported())
    }

    pub(super) fn set(
        _path: &Path,
        _name: &OsStr,
        _value: &[u8],
        _mode: SymlinkMode,
    ) -> io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn remove(_path: &Path, _name: &OsStr, _mode: SymlinkMode) -> io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn matches_pattern(name: &OsStr, pattern: &OsStr) -> io::Result<bool> {
        Ok(name == pattern)
    }

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "native extended attributes are not supported on this platform",
        )
    }
}
