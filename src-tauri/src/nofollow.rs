//! No-follow path walk shared by the mirror and the entry picker.
//!
//! Each component is opened from its parent's open directory without
//! following a link (unix: `openat` with `O_NOFOLLOW`; Windows: `NtCreateFile`
//! relative to the parent handle with `FILE_OPEN_REPARSE_POINT`), so a link
//! swapped in anywhere along the path cannot redirect the walk. Also holds
//! the path -> byte conversion for git arguments (`crate::portable` reads
//! git's `-z` output).

use std::io;
use std::path::Path;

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

    use super::{listing_replace_hook, replace_hook};

    // Darwin / Linux open(2) flags. On Linux `O_NOFOLLOW` and `O_DIRECTORY`
    // depend on the architecture, and a wrong value silently follows links,
    // so an architecture not listed here does not build.
    #[cfg(target_os = "macos")]
    pub(crate) const O_NOFOLLOW: i32 = 0x0100;
    #[cfg(target_os = "macos")]
    const O_DIRECTORY: i32 = 0x0010_0000;
    #[cfg(target_os = "macos")]
    const O_CLOEXEC: i32 = 0x0100_0000;
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    ))]
    pub(crate) const O_NOFOLLOW: i32 = 0o400000;
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    ))]
    const O_DIRECTORY: i32 = 0o200000;
    #[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
    pub(crate) const O_NOFOLLOW: i32 = 0o100000;
    #[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
    const O_DIRECTORY: i32 = 0o40000;
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "arm",
            target_arch = "aarch64"
        ))
    ))]
    compile_error!("add this architecture's O_NOFOLLOW and O_DIRECTORY values");
    #[cfg(target_os = "linux")]
    const O_CLOEXEC: i32 = 0o2000000;
    #[cfg(target_os = "macos")]
    pub(crate) const O_NONBLOCK: i32 = 0x0004;
    #[cfg(target_os = "linux")]
    pub(crate) const O_NONBLOCK: i32 = 0o4000;
    const O_RDONLY: i32 = 0;

    #[cfg(target_os = "macos")]
    const ELOOP: i32 = 62;
    #[cfg(target_os = "linux")]
    const ELOOP: i32 = 40;
    const ENOTDIR: i32 = 20;
    // A unix socket's open fails with these (macOS `EOPNOTSUPP`, Linux `ENXIO`).
    const ENXIO: i32 = 6;
    #[cfg(target_os = "macos")]
    const EOPNOTSUPP: i32 = 102;
    #[cfg(target_os = "linux")]
    const EOPNOTSUPP: i32 = 95;
    const F_GETFL: i32 = 3;
    const F_SETFL: i32 = 4;

    extern "C" {
        fn openat(dirfd: i32, pathname: *const libc_c_char, flags: i32) -> i32;
        #[cfg(target_os = "macos")]
        fn unlinkat(dirfd: i32, pathname: *const libc_c_char, flags: i32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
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
        matches!(
            e.raw_os_error(),
            Some(ELOOP) | Some(ENOTDIR) | Some(ENXIO) | Some(EOPNOTSUPP)
        ) || e.kind() == ErrorKind::InvalidInput
    }

    pub(crate) fn open_root_dir(root: &Path) -> io::Result<File> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK);
        opts.open(root)
    }

    /// Clear the `O_NONBLOCK` the no-follow opens take so a FIFO cannot block
    /// the open itself; a regular file is then read exactly as before.
    pub(crate) fn set_blocking(f: &File) -> io::Result<()> {
        let fd = f.as_raw_fd();
        let flags = unsafe { fcntl(fd, F_GETFL) };
        if flags < 0 || unsafe { fcntl(fd, F_SETFL, flags & !O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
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
    /// A FIFO opens without blocking; callers only stat or list what it gives.
    pub(crate) fn open_child(parent: &File, name: &OsStr, directory: bool) -> io::Result<File> {
        let mut flags = O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK;
        if directory {
            flags |= O_DIRECTORY;
        }
        openat_child(parent, name, flags)
    }

    /// Open `rel` from `root` one component at a time, never following a symlink.
    /// A FIFO opens without blocking; callers read only a regular file from it.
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
            let mut flags = O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK;
            if !last || directory {
                flags |= O_DIRECTORY;
            }
            fd = openat_child(&fd, name, flags)?;
        }
        if !directory {
            set_blocking(&fd)?;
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

    /// Delete the file `rel` under `root`. Every folder on the way is opened
    /// without following a symlink; a symlink at `rel` itself is removed,
    /// never what it points at. `NotFound` when the name is missing.
    #[cfg(target_os = "macos")]
    pub(crate) fn remove_file(root: &Path, rel: &Path) -> io::Result<()> {
        let invalid = |what| io::Error::new(ErrorKind::InvalidInput, what);
        let name = rel
            .file_name()
            .ok_or_else(|| invalid("path has no file name"))?;
        let dir = open_dir_nofollow(root, rel.parent().unwrap_or(Path::new("")))?;
        let name =
            CString::new(name.as_bytes()).map_err(|_| invalid("path component contains NUL"))?;
        if unsafe { unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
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
}

/// Windows backend. Each step is opened by name relative to its parent's
/// handle (`NtCreateFile` with `RootDirectory`) and `FILE_OPEN_REPARSE_POINT`,
/// so the reparse point itself is opened, never what it points at. A name
/// surrogate (symlink, junction, mount point, and any other link-like tag)
/// is unsafe: closed at once, never read, listed or pruned. Another reparse
/// tag (a cloud-files placeholder such as OneDrive Files-On-Demand, dedup,
/// WOF) is reopened without the flag and accepted only as the same file:
/// reading it may hydrate a cloud file. The root is the same chain of steps
/// from its volume's root directory, so a link anywhere on the root's own
/// path is refused too (unix follows the root's ancestors). Every open
/// shares read, write and delete, so editors' atomic saves and Explorer
/// renames never fail while Dotlore walks.
#[cfg(windows)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::fmt;
    use std::fs::{self, File};
    use std::io::{self, ErrorKind};
    use std::mem::{offset_of, size_of};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Component, Path, PathBuf};

    use anyhow::{Context, Result};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        NtCreateFile, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
        FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::{
        RtlNtStatusToDosError, ERROR_ACCESS_DENIED, ERROR_DIRECTORY, ERROR_FILE_NOT_FOUND,
        ERROR_LOCK_VIOLATION, ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
        HANDLE, NTSTATUS, STATUS_DELETE_PENDING, STATUS_OBJECT_NAME_NOT_FOUND,
        STATUS_OBJECT_PATH_NOT_FOUND, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FileAttributeTagInfo, FileBasicInfo, FileDispositionInfo, FileIdBothDirectoryInfo,
        FileIdBothDirectoryRestartInfo, FileIdInfo, FileStandardInfo, GetFileInformationByHandleEx,
        SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
        FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_BOTH_DIR_INFO, FILE_ID_INFO,
        FILE_INFO_BY_HANDLE_CLASS, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    use super::{listing_replace_hook, replace_hook};

    /// Read data (list a directory), read attributes, and wait on the
    /// handle (`FILE_SYNCHRONOUS_IO_NONALERT` needs `SYNCHRONIZE`).
    const ACCESS: u32 = FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    /// `OBJ_CASE_INSENSITIVE` (`Win32_System_Kernel`): names match the way
    /// `CreateFileW` matches them.
    const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    /// `IsReparseTagNameSurrogate`: the tag names another file or directory.
    const NAME_SURROGATE: u32 = 0x2000_0000;

    /// A step that must not be opened, read or pruned: a link, or a reparse
    /// point that could not be proven to be the file it stood for.
    #[derive(Debug)]
    struct Unsafe(&'static str);

    impl fmt::Display for Unsafe {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Unsafe {}

    fn unsafe_step(why: &'static str) -> io::Error {
        io::Error::new(ErrorKind::Other, Unsafe(why))
    }

    fn invalid(why: &'static str) -> io::Error {
        io::Error::new(ErrorKind::InvalidInput, why)
    }

    /// Unsafe like unix's `ELOOP` / `ENOTDIR`: a link or unverified reparse
    /// point, a file where a directory belongs (`ERROR_DIRECTORY`), or a
    /// name that is not one plain component.
    pub(crate) fn is_unsafe_open(e: &io::Error) -> bool {
        e.raw_os_error() == Some(ERROR_DIRECTORY as i32)
            || e.kind() == ErrorKind::InvalidInput
            || e.get_ref().is_some_and(|inner| inner.is::<Unsafe>())
    }

    /// `e`, unless it would read as `NotFound` (callers prune staging on
    /// that) without being a genuinely missing name.
    fn not_missing(e: io::Error) -> io::Error {
        if e.kind() == ErrorKind::NotFound {
            io::Error::new(ErrorKind::Other, e)
        } else {
            e
        }
    }

    fn nt_error(status: NTSTATUS) -> io::Error {
        if status == STATUS_DELETE_PENDING {
            return unsafe_step("the name is being deleted");
        }
        let e = io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32);
        if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND {
            e
        } else {
            not_missing(e)
        }
    }

    /// `name` as UTF-16 when it is one plain component. `:` would open an
    /// NTFS alternate data stream (`a:b.md` is stream `b.md` of `a`), `\` and
    /// `/` would walk several steps in one open, and `.`/`..` leave the step.
    fn step_name(name: &OsStr) -> io::Result<Vec<u16>> {
        let wide: Vec<u16> = name.encode_wide().collect();
        let dot = u16::from(b'.');
        let plain = !wide.is_empty()
            && wide != [dot]
            && wide != [dot, dot]
            && !wide
                .iter()
                .any(|&c| c == 0 || [b':', b'\\', b'/'].iter().any(|&b| c == u16::from(b)));
        if plain {
            Ok(wide)
        } else {
            Err(invalid("path component is not a plain name"))
        }
    }

    /// `NtCreateFile` of `name` relative to `parent`, opening an existing
    /// file only.
    fn nt_open(parent: &File, name: &[u16], options: u32) -> io::Result<OwnedHandle> {
        nt_open_as(parent, name, ACCESS, options)
    }

    /// [`nt_open`] with the access rights `access`.
    fn nt_open_as(
        parent: &File,
        name: &[u16],
        access: u32,
        options: u32,
    ) -> io::Result<OwnedHandle> {
        let bytes =
            u16::try_from(name.len() * 2).map_err(|_| invalid("path component too long"))?;
        let object_name = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: name.as_ptr().cast_mut(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle(),
            ObjectName: &object_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: std::ptr::null(),
            SecurityQualityOfService: std::ptr::null(),
        };
        let mut handle: HANDLE = std::ptr::null_mut();
        // SAFETY: an all-zero IO_STATUS_BLOCK is valid; NtCreateFile fills it.
        let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer is valid for the call; `name` outlives it.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attributes,
                &mut iosb,
                std::ptr::null(),
                0,
                SHARE,
                FILE_OPEN,
                options | FILE_SYNCHRONOUS_IO_NONALERT,
                std::ptr::null(),
                0,
            )
        };
        if status < 0 {
            return Err(nt_error(status));
        }
        if handle.is_null() {
            return Err(unsafe_step("no handle"));
        }
        // SAFETY: NtCreateFile succeeded, so `handle` is open and ours.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    /// One fixed-size `GetFileInformationByHandleEx` record.
    fn info<T: Copy>(h: &impl AsRawHandle, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
        let mut out = std::mem::MaybeUninit::<T>::zeroed();
        // SAFETY: the buffer is exactly one `T`, the record `class` returns.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                h.as_raw_handle(),
                class,
                out.as_mut_ptr().cast(),
                size_of::<T>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call succeeded and filled the record.
        Ok(unsafe { out.assume_init() })
    }

    /// True for a name surrogate, false for no reparse point or another tag.
    fn surrogate(tag: &FILE_ATTRIBUTE_TAG_INFO) -> bool {
        tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && tag.ReparseTag & NAME_SURROGATE != 0
    }

    fn file_id(h: &OwnedHandle) -> io::Result<(u64, [u8; 16])> {
        let id: FILE_ID_INFO = info(h, FileIdInfo)?;
        Ok((id.VolumeSerialNumber, id.FileId.Identifier))
    }

    /// Accept `first`, the handle of one step opened on the reparse point
    /// itself: as is when it is not a reparse point; refused for a name
    /// surrogate; for another tag, swapped for `reopen` (the same step
    /// without `FILE_OPEN_REPARSE_POINT`) when that opens the same file and
    /// is not a link. Once `first` is open, every failure here is unsafe,
    /// never `NotFound`.
    fn verify(
        first: OwnedHandle,
        reopen: impl FnOnce() -> io::Result<OwnedHandle>,
    ) -> io::Result<File> {
        let tag: FILE_ATTRIBUTE_TAG_INFO = info(&first, FileAttributeTagInfo)
            .map_err(|_| unsafe_step("reparse tag unreadable"))?;
        if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return Ok(File::from(first));
        }
        if surrogate(&tag) {
            return Err(unsafe_step("a link (symlink, junction or mount point)"));
        }
        let id = file_id(&first).map_err(|_| unsafe_step("file id unreadable"))?;
        let second = reopen().map_err(|_| unsafe_step("reparse point could not be reopened"))?;
        let id2 = file_id(&second).map_err(|_| unsafe_step("file id unreadable"))?;
        let tag2: FILE_ATTRIBUTE_TAG_INFO = info(&second, FileAttributeTagInfo)
            .map_err(|_| unsafe_step("reparse tag unreadable"))?;
        if id != id2 || surrogate(&tag2) {
            return Err(unsafe_step("reparse point changed while it was opened"));
        }
        Ok(File::from(second))
    }

    /// Open the child `name` of the open no-follow directory `parent`,
    /// never following a link; `directory` also requires a directory, and
    /// `false` takes a file or a directory.
    pub(crate) fn open_child(parent: &File, name: &OsStr, directory: bool) -> io::Result<File> {
        let wide = step_name(name)?;
        let kind = if directory { FILE_DIRECTORY_FILE } else { 0 };
        let first = nt_open(parent, &wide, kind | FILE_OPEN_REPARSE_POINT)?;
        verify(first, || nt_open(parent, &wide, kind))
    }

    /// Open the file at `path` for reading, never through a link at its
    /// last name (unix: `O_NOFOLLOW`). A name surrogate is refused; another
    /// reparse point (a cloud placeholder) is reopened by [`verify`].
    pub(crate) fn open_file_nofollow(path: &Path) -> io::Result<File> {
        use std::os::windows::fs::MetadataExt;
        let open = |flags: u32| -> io::Result<File> {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(SHARE)
                .custom_flags(flags)
                .open(path)
        };
        let first = open(FILE_FLAG_OPEN_REPARSE_POINT)?;
        if first.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return Ok(first);
        }
        verify(OwnedHandle::from(first), || open(0).map(OwnedHandle::from))
    }

    /// What a change key reads from an open handle: the file's identity
    /// (`FileIdInfo`), its size (`FileStandardInfo`) and its times and
    /// attributes (`FileBasicInfo`), the times in Unix-epoch nanoseconds.
    /// `ChangeTime` moves on every write and attribute change, and
    /// `SetFileTime` cannot put it back.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct HandleStat {
        pub(crate) volume: u64,
        pub(crate) id: u128,
        pub(crate) size: u64,
        pub(crate) mtime_ns: i128,
        pub(crate) ctime_ns: i128,
        pub(crate) attributes: u32,
        pub(crate) directory: bool,
    }

    /// 100 ns ticks between 1601-01-01 (`FILETIME`) and 1970-01-01.
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;

    fn unix_ns(ticks: i64) -> i128 {
        (i128::from(ticks) - UNIX_EPOCH_TICKS) * 100
    }

    /// The [`HandleStat`] of `f`. An error, never `NotFound`, for a reparse
    /// point (the key is never taken through a link) or a volume that gives
    /// no file id or no change time (FAT, exFAT): no key then.
    pub(crate) fn handle_stat(f: &File) -> io::Result<HandleStat> {
        let basic: FILE_BASIC_INFO = info(f, FileBasicInfo).map_err(not_missing)?;
        if basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(unsafe_step("a reparse point has no change key"));
        }
        if basic.LastWriteTime <= 0 || basic.ChangeTime <= 0 {
            return Err(unsafe_step("no write or change time"));
        }
        let id: FILE_ID_INFO = info(f, FileIdInfo).map_err(not_missing)?;
        let standard: FILE_STANDARD_INFO = info(f, FileStandardInfo).map_err(not_missing)?;
        Ok(HandleStat {
            volume: id.VolumeSerialNumber,
            id: u128::from_le_bytes(id.FileId.Identifier),
            size: u64::try_from(standard.EndOfFile)
                .map_err(|_| unsafe_step("negative file size"))?,
            mtime_ns: unix_ns(basic.LastWriteTime),
            ctime_ns: unix_ns(basic.ChangeTime),
            attributes: basic.FileAttributes,
            directory: standard.Directory != 0,
        })
    }

    /// [`handle_stat`] of `path` itself, opened for attributes only, never
    /// through a link, sharing read, write and delete. `NotFound` only when
    /// the name (or a parent) is missing.
    pub(crate) fn path_stat(path: &Path) -> io::Result<HandleStat> {
        let f = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(SHARE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        handle_stat(&f)
    }

    /// Whether `e`, or an I/O error in its source chain, says another
    /// program has the file: open without sharing it
    /// (`ERROR_SHARING_VIOLATION`) or with a range locked
    /// (`ERROR_LOCK_VIOLATION`), and with `denied` also
    /// `ERROR_ACCESS_DENIED`. Such a path is retried next cycle, never an
    /// error and never read as a deletion.
    pub(crate) fn in_use(e: &(dyn std::error::Error + 'static), denied: bool) -> bool {
        std::iter::successors(Some(e), |e| e.source())
            .filter_map(|e| e.downcast_ref::<io::Error>())
            .filter_map(io::Error::raw_os_error)
            .any(|c| {
                c == ERROR_SHARING_VIOLATION as i32
                    || c == ERROR_LOCK_VIOLATION as i32
                    || (denied && c == ERROR_ACCESS_DENIED as i32)
            })
    }

    /// Whether the existing, writable regular file `path` is held open by
    /// another program that refuses its replacement or deletion (opened
    /// without `FILE_SHARE_DELETE`): an open of the name itself (never
    /// through a link) for `DELETE` with full sharing fails with a sharing
    /// violation or access denied. A missing, read-only or non-regular file
    /// is not "in use": its write fails or succeeds as before.
    pub(crate) fn held_open(path: &Path) -> bool {
        match fs::symlink_metadata(path) {
            Ok(md) if md.is_file() && !md.permissions().readonly() => {}
            _ => return false,
        }
        match fs::OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(SHARE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(_) => false,
            Err(e) => e.raw_os_error().is_some_and(|c| {
                c == ERROR_SHARING_VIOLATION as i32 || c == ERROR_ACCESS_DENIED as i32
            }),
        }
    }

    /// The volume's root directory (`C:\`, `\\?\C:\`, `\\server\share\`).
    fn open_volume_root(volume: &OsStr) -> io::Result<File> {
        let open = |flags: u32| {
            fs::OpenOptions::new()
                .access_mode(ACCESS)
                .share_mode(SHARE)
                .custom_flags(flags | FILE_FLAG_BACKUP_SEMANTICS)
                .open(volume)
                .map(OwnedHandle::from)
                .map_err(|e| match e.raw_os_error() {
                    Some(c)
                        if c == ERROR_FILE_NOT_FOUND as i32 || c == ERROR_PATH_NOT_FOUND as i32 =>
                    {
                        e
                    }
                    _ => not_missing(e),
                })
        };
        verify(open(FILE_FLAG_OPEN_REPARSE_POINT)?, || open(0))
    }

    /// Open the root directory one component at a time from its volume's
    /// root, so no component of the root's own path is followed.
    pub(crate) fn open_root_dir(root: &Path) -> io::Result<File> {
        let mut comps = root.components();
        let Some(Component::Prefix(prefix)) = comps.next() else {
            return Err(invalid("tracked root is not an absolute path"));
        };
        if comps.next() != Some(Component::RootDir) {
            return Err(invalid("tracked root is not an absolute path"));
        }
        let mut volume = prefix.as_os_str().to_os_string();
        volume.push("\\");
        let mut dir = open_volume_root(&volume)?;
        for component in comps {
            let Component::Normal(name) = component else {
                return Err(invalid("tracked root is not a plain absolute path"));
            };
            dir = open_child(&dir, name, true)?;
        }
        Ok(dir)
    }

    /// Open `rel` from `root` one component at a time, never following a link.
    pub(crate) fn open_chain(root: &Path, rel: &Path, directory: bool) -> io::Result<File> {
        let mut fd = open_root_dir(root)?;
        let mut acc = PathBuf::new();
        let comps: Vec<_> = rel.components().collect();
        for (i, component) in comps.iter().enumerate() {
            let Component::Normal(name) = component else {
                return Err(invalid("path is not a plain relative path"));
            };
            acc.push(name);
            replace_hook(&root.join(&acc));
            let last = i + 1 == comps.len();
            fd = open_child(&fd, name, !last || directory)?;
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

    /// Delete the file `rel` under `root`. Every folder on the way is opened
    /// without following a link, and the last step is opened on the name
    /// itself (`FILE_OPEN_REPARSE_POINT`), so a link there is removed, never
    /// what it points at; a folder is refused. The NT open takes the name
    /// exactly as given (no trailing dot or space is dropped), but an 8.3
    /// short name still opens its long name: the caller passes only names
    /// this computer can hold. `NotFound` when the name is missing.
    pub(crate) fn remove_file(root: &Path, rel: &Path) -> io::Result<()> {
        let name = rel
            .file_name()
            .ok_or_else(|| invalid("path has no file name"))?;
        let parent = rel.parent().unwrap_or(Path::new(""));
        let dir = open_dir_nofollow(root, parent)?;
        let wide = step_name(name)?;
        let file = nt_open_as(
            &dir,
            &wide,
            DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
        )?;
        let gone = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        // SAFETY: `file` is open with DELETE access and `gone` is one
        // FILE_DISPOSITION_INFO record, the size passed.
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                (&gone as *const FILE_DISPOSITION_INFO).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// List `rel` through a no-follow directory handle. `None` is missing.
    /// `Some(Err(()))` is a link or other unsafe step: the caller treats the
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

    /// List through an already-open no-follow directory handle. The first
    /// call restarts the scan: clones of one handle share its position.
    /// Names only; each child is classified when it is opened.
    pub(crate) fn read_dir_fd(dir: File) -> io::Result<Vec<OsString>> {
        const NAME_AT: usize = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
        let mut buf = vec![0u64; 8192];
        let cap = buf.len() * size_of::<u64>();
        let mut class = FileIdBothDirectoryRestartInfo;
        let mut names = Vec::new();
        loop {
            // SAFETY: `buf` is `cap` writable bytes, 8-byte aligned.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    dir.as_raw_handle(),
                    class,
                    buf.as_mut_ptr().cast(),
                    cap as u32,
                )
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    return Ok(names);
                }
                return Err(not_missing(e));
            }
            class = FileIdBothDirectoryInfo;
            // SAFETY: the buffer is plain bytes; every read is bounds-checked.
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), cap) };
            let mut at = 0usize;
            loop {
                let field = |off: usize| -> io::Result<u32> {
                    bytes
                        .get(at + off..at + off + 4)
                        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "short listing"))
                };
                let next = field(offset_of!(FILE_ID_BOTH_DIR_INFO, NextEntryOffset))? as usize;
                let len = field(offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength))? as usize;
                let raw = bytes
                    .get(at + NAME_AT..at + NAME_AT + len)
                    .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "short listing"))?;
                let wide: Vec<u16> = raw
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let dot = u16::from(b'.');
                if wide != [dot] && wide != [dot, dot] {
                    names.push(OsString::from_wide(&wide));
                }
                if next == 0 {
                    break;
                }
                at += next;
            }
        }
    }
}

#[cfg(unix)]
pub(crate) use imp::{
    is_unsafe_open, list_dir, open_chain, open_child, open_dir_nofollow, open_root_dir,
    read_dir_fd, set_blocking, O_NOFOLLOW, O_NONBLOCK,
};

#[cfg(target_os = "macos")]
pub(crate) use imp::remove_file;

#[cfg(windows)]
pub(crate) use imp::{
    handle_stat, held_open, in_use, is_unsafe_open, list_dir, open_chain, open_child,
    open_dir_nofollow, open_file_nofollow, open_root_dir, path_stat, read_dir_fd, remove_file,
    HandleStat,
};

/// Windows only (see the Windows `in_use`): never true here.
#[cfg(not(windows))]
pub(crate) fn in_use(_: &(dyn std::error::Error + 'static), _denied: bool) -> bool {
    false
}

/// Windows only (see the Windows `held_open`): never true here.
#[cfg(not(windows))]
pub(crate) fn held_open(_: &Path) -> bool {
    false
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

/// A link at `link` to the directory `target`: a symlink on unix, a
/// junction on Windows (no Developer Mode needed).
#[cfg(test)]
pub(crate) fn dir_link(link: &Path, target: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    test_links::junction(link, target);
}

/// Directory junctions for the Windows guard tests, made the way `mklink /J`
/// makes them (an `IO_REPARSE_TAG_MOUNT_POINT` reparse point on an empty
/// directory) but without a shell.
#[cfg(all(windows, test))]
pub(crate) mod test_links {
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

    /// Create `link` as a junction to the absolute directory `target`.
    pub(crate) fn junction(link: &Path, target: &Path) {
        let target = target.as_os_str().to_string_lossy();
        let target = target.strip_prefix(r"\\?\").unwrap_or(&target);
        assert!(Path::new(target).is_absolute(), "junction target {target}");
        let print: Vec<u16> = std::ffi::OsStr::new(target).encode_wide().collect();
        let subst: Vec<u16> = std::ffi::OsStr::new(&format!(r"\??\{target}"))
            .encode_wide()
            .collect();
        let units = |v: &Vec<u16>| u16::try_from(v.len() * 2).unwrap();
        // MountPointReparseBuffer: four USHORTs, then both names, each
        // NUL-terminated, substitute name first.
        let mut data = Vec::new();
        data.extend(0u16.to_le_bytes());
        data.extend(units(&subst).to_le_bytes());
        data.extend((units(&subst) + 2).to_le_bytes());
        data.extend(units(&print).to_le_bytes());
        for w in subst.iter().chain([&0]).chain(print.iter()).chain([&0]) {
            data.extend(w.to_le_bytes());
        }
        let mut buf = Vec::new();
        buf.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        buf.extend(u16::try_from(data.len()).unwrap().to_le_bytes());
        buf.extend(0u16.to_le_bytes());
        buf.extend(data);

        fs::create_dir(link).unwrap();
        let dir = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(link)
            .unwrap();
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                dir.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                buf.as_ptr().cast(),
                u32::try_from(buf.len()).unwrap(),
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(
            ok,
            0,
            "FSCTL_SET_REPARSE_POINT on {}: {}",
            link.display(),
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(all(windows, test))]
mod tests {
    use super::test_links::junction;
    use super::*;
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File};
    use std::io::{ErrorKind, Read};
    use std::os::windows::fs::{symlink_dir, symlink_file};
    use std::path::PathBuf;
    use tempfile::TempDir;

    const SENTINEL: &[u8] = b"OUTSIDE-ROOT-SENTINEL";

    fn put(path: &Path, body: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn read_all(mut f: File) -> Vec<u8> {
        let mut out = Vec::new();
        f.read_to_end(&mut out).unwrap();
        out
    }

    fn names(root: &Path, rel: &str) -> Vec<String> {
        let mut out: Vec<String> = match list_dir(root, Path::new(rel)).unwrap() {
            Some(Ok(names)) => names
                .into_iter()
                .map(|n| n.into_string().unwrap())
                .collect(),
            other => panic!("listing {rel:?}: {other:?}"),
        };
        out.sort();
        out
    }

    fn assert_unsafe<T: std::fmt::Debug>(r: io::Result<T>, what: &str) {
        match r {
            Err(e) => assert!(is_unsafe_open(&e), "{what}: {e:?} must be unsafe"),
            Ok(v) => panic!("{what}: opened {v:?}, must be refused"),
        }
    }

    /// `outside` with a sentinel file, and proof that a junction to it
    /// really resolves through `std::fs` (so the guards below test a link
    /// that a following open would cross).
    fn outside_with_sentinel(td: &TempDir) -> PathBuf {
        let outside = td.path().join("outside");
        put(&outside.join("a.md"), SENTINEL);
        outside
    }

    fn assert_resolves(link: &Path) {
        assert_eq!(fs::read(link.join("a.md")).unwrap(), SENTINEL);
    }

    #[test]
    fn the_walker_opens_lists_and_reports_missing_windows() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("root");
        put(&root.join("docs/a.md"), b"alpha");
        put(&root.join("top.md"), b"top");

        assert_eq!(names(&root, ""), ["docs", "top.md"]);
        assert_eq!(names(&root, "docs"), ["a.md"]);
        // The `\\?\` form `canonicalize` gives opens the same directory.
        let verbatim = fs::canonicalize(&root).unwrap();
        assert!(
            verbatim.to_string_lossy().starts_with(r"\\?\"),
            "{verbatim:?}"
        );
        assert_eq!(names(&verbatim, ""), ["docs", "top.md"]);
        // Listing twice through clones of one handle restarts each time.
        let dir = open_dir_nofollow(&root, Path::new("docs")).unwrap();
        let first = read_dir_fd(dir.try_clone().unwrap()).unwrap();
        let second = read_dir_fd(dir.try_clone().unwrap()).unwrap();
        assert_eq!(first, second);
        assert_eq!(first, [OsString::from("a.md")]);

        assert_eq!(
            read_all(open_chain(&root, Path::new("docs/a.md"), false).unwrap()),
            b"alpha"
        );
        let docs = open_child(&open_root_dir(&root).unwrap(), OsStr::new("docs"), true).unwrap();
        assert!(docs.metadata().unwrap().is_dir());
        assert_eq!(
            read_all(open_child(&docs, OsStr::new("a.md"), false).unwrap()),
            b"alpha"
        );
        // `false` is "file or directory": a directory opens and says so.
        let any = open_child(&open_root_dir(&root).unwrap(), OsStr::new("docs"), false).unwrap();
        assert!(any.metadata().unwrap().is_dir());

        // A file where a directory is asked for: the ENOTDIR analogue.
        assert_unsafe(open_chain(&root, Path::new("top.md"), true), "file as dir");
        assert_unsafe(
            open_chain(&root, Path::new("top.md/x"), false),
            "file as parent",
        );
        assert!(matches!(
            list_dir(&root, Path::new("top.md")).unwrap(),
            Some(Err(()))
        ));

        // Genuinely missing names are NotFound, nothing else.
        let e = open_chain(&root, Path::new("nope.md"), false).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound, "{e:?}");
        let e = open_chain(&root, Path::new("nope/a.md"), false).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound, "{e:?}");
        assert!(list_dir(&root, Path::new("nope")).unwrap().is_none());
        let e = open_root_dir(&td.path().join("no-root")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound, "{e:?}");
    }

    #[test]
    fn a_junction_root_or_root_ancestor_is_never_opened_windows() {
        let td = TempDir::new().unwrap();
        let outside = outside_with_sentinel(&td);
        put(&outside.join("inner/a.md"), SENTINEL);
        let plain = td.path().join("plain");
        put(&plain.join("a.md"), b"plain");
        assert_eq!(names(&plain, ""), ["a.md"]);

        // As the root itself.
        let link = td.path().join("link");
        junction(&link, &outside);
        assert_resolves(&link);
        assert_unsafe(open_root_dir(&link), "junction root");
        assert_unsafe(open_dir_nofollow(&link, Path::new("")), "junction root dir");
        assert_unsafe(
            open_chain(&link, Path::new("a.md"), false),
            "under junction root",
        );
        assert!(matches!(
            list_dir(&link, Path::new("")).unwrap(),
            Some(Err(()))
        ));

        // As an ancestor of the root.
        let under = link.join("inner");
        assert_resolves(&under);
        assert_unsafe(open_root_dir(&under), "root under a junction");
        assert_unsafe(
            open_chain(&under, Path::new("a.md"), false),
            "file under it",
        );
        assert!(matches!(
            list_dir(&under, Path::new("")).unwrap(),
            Some(Err(()))
        ));

        assert_eq!(fs::read(outside.join("a.md")).unwrap(), SENTINEL);
        assert_eq!(fs::read(outside.join("inner/a.md")).unwrap(), SENTINEL);
    }

    #[test]
    fn a_junction_child_is_opaque_windows() {
        let td = TempDir::new().unwrap();
        let outside = outside_with_sentinel(&td);
        let root = td.path().join("root");
        put(&root.join("ok.md"), b"ok");
        junction(&root.join("j"), &outside);
        assert_resolves(&root.join("j"));

        assert_eq!(names(&root, ""), ["j", "ok.md"]);
        let dir = open_root_dir(&root).unwrap();
        assert_eq!(
            read_all(open_child(&dir, OsStr::new("ok.md"), false).unwrap()),
            b"ok"
        );
        assert_unsafe(open_child(&dir, OsStr::new("j"), false), "junction child");
        assert_unsafe(
            open_child(&dir, OsStr::new("j"), true),
            "junction child dir",
        );
        assert_unsafe(
            open_chain(&root, Path::new("j/a.md"), false),
            "through junction",
        );
        assert_unsafe(open_dir_nofollow(&root, Path::new("j")), "junction dir");
        assert!(matches!(
            list_dir(&root, Path::new("j")).unwrap(),
            Some(Err(()))
        ));
        assert_eq!(fs::read(outside.join("a.md")).unwrap(), SENTINEL);
    }

    #[test]
    fn a_junction_swapped_in_mid_walk_is_not_followed_windows() {
        let td = TempDir::new().unwrap();
        let outside = outside_with_sentinel(&td);
        let root = td.path().join("root");
        put(&root.join("docs/a.md"), b"keep");
        assert_eq!(
            read_all(open_chain(&root, Path::new("docs/a.md"), false).unwrap()),
            b"keep"
        );

        // `docs` is renamed away and a junction takes its name between the
        // walk reaching the component and opening it.
        let docs = root.join("docs");
        let moved = td.path().join("moved");
        let target = outside.clone();
        let got = with_replace_hook(
            move |p| {
                if p == docs.as_path() && !moved.exists() {
                    fs::rename(&docs, &moved).unwrap();
                    junction(&docs, &target);
                }
            },
            || open_chain(&root, Path::new("docs/a.md"), false),
        );
        assert_unsafe(got, "junction swapped in");
        assert_resolves(&root.join("docs"));
        assert_eq!(fs::read(td.path().join("moved/a.md")).unwrap(), b"keep");
        assert_eq!(fs::read(outside.join("a.md")).unwrap(), SENTINEL);
    }

    #[test]
    fn file_and_directory_symlinks_are_opaque_windows() {
        let td = TempDir::new().unwrap();
        let outside = outside_with_sentinel(&td);
        let root = td.path().join("root");
        put(&root.join("ok.md"), b"ok");
        // Developer Mode is on in the test VM: a failure here is a failure.
        symlink_file(outside.join("a.md"), root.join("f.md")).unwrap();
        symlink_dir(&outside, root.join("d")).unwrap();
        assert_eq!(fs::read(root.join("f.md")).unwrap(), SENTINEL);
        assert_resolves(&root.join("d"));

        assert_eq!(names(&root, ""), ["d", "f.md", "ok.md"]);
        let dir = open_root_dir(&root).unwrap();
        assert_unsafe(open_child(&dir, OsStr::new("f.md"), false), "file symlink");
        assert_unsafe(open_child(&dir, OsStr::new("d"), false), "dir symlink");
        assert_unsafe(
            open_child(&dir, OsStr::new("d"), true),
            "dir symlink as dir",
        );
        assert_unsafe(
            open_chain(&root, Path::new("f.md"), false),
            "file symlink chain",
        );
        assert_unsafe(
            open_chain(&root, Path::new("d/a.md"), false),
            "through dir symlink",
        );
        assert!(matches!(
            list_dir(&root, Path::new("d")).unwrap(),
            Some(Err(()))
        ));
        assert_eq!(
            read_all(open_child(&dir, OsStr::new("ok.md"), false).unwrap()),
            b"ok"
        );
    }

    /// A listing is read in 64 KiB batches: a folder whose names take many
    /// of them is still listed whole (a missed name would read as a
    /// deletion).
    #[test]
    fn a_listing_longer_than_one_batch_is_read_whole_windows() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("root");
        fs::create_dir(&root).unwrap();
        let want: Vec<String> = (0..3000)
            .map(|i| format!("{i:05}-{}", "n".repeat(120)))
            .collect();
        for name in &want {
            File::create(root.join(name)).unwrap();
        }
        assert_eq!(names(&root, ""), want);
    }

    #[test]
    fn stream_and_separator_names_are_refused_windows() {
        let td = TempDir::new().unwrap();
        let root = td.path().join("root");
        put(&root.join("a"), b"plain");
        put(&root.join("x/y"), b"y");
        let dir = open_root_dir(&root).unwrap();
        assert_eq!(
            read_all(open_child(&dir, OsStr::new("a"), false).unwrap()),
            b"plain"
        );

        for bad in ["a:b.md", "a::$DATA", "x\\y", "x/y", "", ".", "..", "a\0"] {
            let e = open_child(&dir, OsStr::new(bad), false).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::InvalidInput, "{bad:?}: {e:?}");
            assert!(is_unsafe_open(&e));
        }
        let e = open_chain(&root, Path::new("a:b.md"), false).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidInput, "{e:?}");
        let e = open_chain(&root, Path::new("x/../a"), false).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidInput, "{e:?}");

        assert_eq!(fs::read(root.join("a")).unwrap(), b"plain");
        assert_eq!(
            fs::metadata(root.join("a:b.md")).unwrap_err().kind(),
            ErrorKind::NotFound,
            "no stream was created on `a`"
        );
    }
}
