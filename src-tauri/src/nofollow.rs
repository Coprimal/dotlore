//! No-follow path walk shared by the mirror and the entry picker.
//!
//! Each component is opened with `openat` and `O_NOFOLLOW`, so a symlink
//! swapped in anywhere along the path cannot redirect the walk. Also holds
//! the byte <-> path conversions for git's `-z` output.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod imp {
    use std::ffi::{CString, OsStr, OsString};
    use std::fs::{self, File};
    use std::io::{self, ErrorKind};
    use std::os::raw::c_char as libc_c_char;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    #[cfg(target_os = "macos")]
    use std::os::unix::io::IntoRawFd;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::path::{Component, Path, PathBuf};

    use anyhow::{Context, Result};

    // Darwin / Linux open(2) flags. Dotlore is Mac-only; Linux values keep
    // the helper honest if someone builds the crate elsewhere.
    #[cfg(target_os = "macos")]
    pub(crate) const O_NOFOLLOW: i32 = 0x0100;
    #[cfg(target_os = "macos")]
    const O_DIRECTORY: i32 = 0x0010_0000;
    #[cfg(target_os = "macos")]
    const O_CLOEXEC: i32 = 0x0100_0000;
    #[cfg(target_os = "linux")]
    pub(crate) const O_NOFOLLOW: i32 = 0x20000;
    #[cfg(target_os = "linux")]
    const O_DIRECTORY: i32 = 0x10000;
    #[cfg(target_os = "linux")]
    const O_CLOEXEC: i32 = 0o2000000;
    const O_RDONLY: i32 = 0;

    #[cfg(target_os = "macos")]
    const ELOOP: i32 = 62;
    #[cfg(target_os = "linux")]
    const ELOOP: i32 = 40;
    const ENOTDIR: i32 = 20;

    extern "C" {
        fn openat(dirfd: i32, pathname: *const libc_c_char, flags: i32) -> i32;
    }

    #[cfg(target_os = "macos")]
    enum DIR {}

    #[cfg(target_os = "macos")]
    #[repr(C)]
    struct Dirent {
        d_ino: u64,
        d_seekoff: u64,
        d_reclen: u16,
        d_namlen: u16,
        d_type: u8,
        d_name: [i8; 1024],
    }

    #[cfg(target_os = "macos")]
    extern "C" {
        fn close(fd: i32) -> i32;
        fn fdopendir(fd: i32) -> *mut DIR;
        fn readdir(dirp: *mut DIR) -> *mut Dirent;
        fn closedir(dirp: *mut DIR) -> i32;
    }

    pub(crate) fn is_unsafe_open(e: &io::Error) -> bool {
        matches!(e.raw_os_error(), Some(ELOOP) | Some(ENOTDIR))
            || e.kind() == ErrorKind::InvalidInput
    }

    pub(crate) fn open_root_dir(root: &Path) -> io::Result<File> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        opts.open(root)
    }

    fn openat_child(parent: &File, name: &OsStr, flags: i32) -> io::Result<File> {
        let c_name = CString::new(name.as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path component contains NUL"))?;
        let fd = unsafe { openat(parent.as_raw_fd(), c_name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Open the child `name` of the open no-follow directory `parent`,
    /// never following a symlink; `directory` also requires a directory.
    pub(crate) fn open_child(parent: &File, name: &OsStr, directory: bool) -> io::Result<File> {
        let mut flags = O_RDONLY | O_CLOEXEC | O_NOFOLLOW;
        if directory {
            flags |= O_DIRECTORY;
        }
        openat_child(parent, name, flags)
    }

    /// Open `rel` from `root` one component at a time, never following a symlink.
    pub(crate) fn open_chain(root: &Path, rel: &Path, directory: bool) -> io::Result<File> {
        let mut fd = open_root_dir(root)?;
        let mut acc = PathBuf::new();
        let comps: Vec<_> = rel.components().collect();
        for (i, component) in comps.iter().enumerate() {
            let name = match component {
                Component::Normal(n) => *n,
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "path is not a plain relative path",
                    ))
                }
            };
            acc.push(name);
            replace_hook(&root.join(&acc));
            let last = i + 1 == comps.len();
            let mut flags = O_RDONLY | O_CLOEXEC | O_NOFOLLOW;
            if !last || directory {
                flags |= O_DIRECTORY;
            }
            fd = openat_child(&fd, name, flags)?;
        }
        Ok(fd)
    }

    pub(crate) fn open_dir_nofollow(root: &Path, rel: &Path) -> io::Result<File> {
        if rel.as_os_str().is_empty() {
            open_root_dir(root)
        } else {
            open_chain(root, rel, true)
        }
    }

    /// List `rel` through a no-follow directory fd. `None` is missing.
    /// `Some(Err(()))` is a symlink replacement — the caller treats the
    /// prefix as opaque and must not prune its staging subtree.
    pub(crate) fn list_dir(root: &Path, rel: &Path) -> Result<Option<Result<Vec<OsString>, ()>>> {
        let path = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        listing_replace_hook(&path);
        let fd = match open_dir_nofollow(root, rel) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) if is_unsafe_open(&e) => return Ok(Some(Err(()))),
            Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
        };
        match read_dir_fd(fd) {
            Ok(names) => Ok(Some(Ok(names))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) if is_unsafe_open(&e) => Ok(Some(Err(()))),
            Err(e) => Err(e).with_context(|| format!("listing {}", path.display())),
        }
    }

    /// List through an already-open no-follow directory fd (`fdopendir`).
    #[cfg(target_os = "macos")]
    pub(crate) fn read_dir_fd(dir: File) -> io::Result<Vec<OsString>> {
        let raw = dir.into_raw_fd();
        let dirp = unsafe { fdopendir(raw) };
        if dirp.is_null() {
            let err = io::Error::last_os_error();
            unsafe { close(raw) };
            return Err(err);
        }
        let mut names = Vec::new();
        loop {
            let ent = unsafe { readdir(dirp) };
            if ent.is_null() {
                break;
            }
            let namlen = unsafe { (*ent).d_namlen as usize };
            let bytes =
                unsafe { std::slice::from_raw_parts((*ent).d_name.as_ptr().cast::<u8>(), namlen) };
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(OsStr::from_bytes(bytes).to_os_string());
        }
        unsafe { closedir(dirp) };
        Ok(names)
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn read_dir_fd(dir: File) -> io::Result<Vec<OsString>> {
        let listing = fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))?;
        let mut names = Vec::new();
        for entry in listing {
            names.push(entry?.file_name());
        }
        Ok(names)
    }

    #[cfg(test)]
    thread_local! {
        static REPLACE_AT: std::cell::RefCell<Option<Box<dyn Fn(&Path)>>> =
            const { std::cell::RefCell::new(None) };
        static LISTING_REPLACE_AT: std::cell::RefCell<Option<Box<dyn Fn(&Path)>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(crate) fn replace_hook(path: &Path) {
        #[cfg(test)]
        REPLACE_AT.with(|c| {
            if let Some(f) = c.borrow().as_ref() {
                f(path);
            }
        });
        let _ = path;
    }

    pub(crate) fn listing_replace_hook(path: &Path) {
        #[cfg(test)]
        LISTING_REPLACE_AT.with(|c| {
            if let Some(f) = c.borrow().as_ref() {
                f(path);
            }
        });
        let _ = path;
    }

    /// Test seam: run `hook` between inspecting a path component and opening it.
    #[cfg(test)]
    pub(crate) fn with_replace_hook<F, T>(hook: F, body: impl FnOnce() -> T) -> T
    where
        F: Fn(&Path) + 'static,
    {
        REPLACE_AT.with(|c| *c.borrow_mut() = Some(Box::new(hook)));
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        REPLACE_AT.with(|c| *c.borrow_mut() = None);
        match out {
            Ok(v) => v,
            Err(e) => std::panic::resume_unwind(e),
        }
    }

    /// Test seam: run `hook` after inspect classified a directory and before
    /// the no-follow listing open.
    #[cfg(test)]
    pub(crate) fn with_listing_hook<F, T>(hook: F, body: impl FnOnce() -> T) -> T
    where
        F: Fn(&Path) + 'static,
    {
        LISTING_REPLACE_AT.with(|c| *c.borrow_mut() = Some(Box::new(hook)));
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        LISTING_REPLACE_AT.with(|c| *c.borrow_mut() = None);
        match out {
            Ok(v) => v,
            Err(e) => std::panic::resume_unwind(e),
        }
    }
}

/// Interim Windows backend (the real one is Phase 5): fail closed. Every open
/// is `Unsupported`, which [`is_unsafe_open`] calls unsafe, so callers treat
/// each path as opaque — never as missing, never as safe to read.
#[cfg(windows)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io::{self, ErrorKind};
    use std::path::Path;

    use anyhow::Result;

    fn unsupported() -> io::Error {
        io::Error::new(
            ErrorKind::Unsupported,
            "no-follow open is not available on Windows yet",
        )
    }

    pub(crate) fn is_unsafe_open(e: &io::Error) -> bool {
        matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::InvalidInput)
    }

    pub(crate) fn open_root_dir(_root: &Path) -> io::Result<File> {
        Err(unsupported())
    }

    pub(crate) fn open_child(_parent: &File, _name: &OsStr, _directory: bool) -> io::Result<File> {
        Err(unsupported())
    }

    pub(crate) fn open_chain(_root: &Path, _rel: &Path, _directory: bool) -> io::Result<File> {
        Err(unsupported())
    }

    pub(crate) fn open_dir_nofollow(_root: &Path, _rel: &Path) -> io::Result<File> {
        Err(unsupported())
    }

    /// Every listing is unsafe: the caller treats the prefix as opaque.
    pub(crate) fn list_dir(_root: &Path, _rel: &Path) -> Result<Option<Result<Vec<OsString>, ()>>> {
        Ok(Some(Err(())))
    }

    pub(crate) fn read_dir_fd(_dir: File) -> io::Result<Vec<OsString>> {
        Err(unsupported())
    }

    pub(crate) fn replace_hook(_path: &Path) {}

    pub(crate) fn listing_replace_hook(_path: &Path) {}
}

#[cfg(unix)]
pub(crate) use imp::{
    is_unsafe_open, list_dir, listing_replace_hook, open_chain, open_child, open_dir_nofollow,
    open_root_dir, read_dir_fd, replace_hook, O_NOFOLLOW,
};

#[cfg(windows)]
pub(crate) use imp::{
    is_unsafe_open, list_dir, listing_replace_hook, open_chain, open_child, open_dir_nofollow,
    open_root_dir, read_dir_fd, replace_hook,
};

#[cfg(all(unix, test))]
pub(crate) use imp::{with_listing_hook, with_replace_hook};

/// The path git printed as raw bytes (`-z` output). Unix paths are bytes, so
/// this is exact; elsewhere a path is text, so only UTF-8 converts and any
/// other bytes are an error.
pub(crate) fn path_from_bytes(bytes: &[u8]) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::ffi::OsStr::from_bytes(bytes).into())
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes)
            .map(PathBuf::from)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

/// The bytes git uses for `path`: exact on unix; elsewhere its UTF-8 form,
/// and an error for a path that is not valid Unicode.
pub(crate) fn path_as_bytes(path: &Path) -> io::Result<&[u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(path.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    {
        path.to_str().map(str::as_bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-utf8 path {}", path.display()),
            )
        })
    }
}
