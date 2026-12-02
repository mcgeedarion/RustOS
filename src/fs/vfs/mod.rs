//! Virtual filesystem core.

extern crate alloc;

pub mod fd;
pub mod inode_ref;
pub mod link;
pub mod open_check;
pub mod ops;
pub mod perm;
pub mod rename;
pub mod special;
pub mod swap_device;
pub mod symlink;
pub mod unlink;
pub mod uring;

// Preserve the historical `crate::fs::vfs::*` facade after moving the raw
// descriptor implementation into `fd.rs`.
pub use fd::*;
pub use ops::{mkdir, readlink, rename};
pub use swap_device::{find_swap_device, open_swap_device};

pub fn exists(path: &str) -> bool {
    ops::stat(path).is_ok()
}

pub fn dup(fd: usize) -> isize {
    crate::fs::io_syscalls::sys_dup(fd)
}

pub fn truncate(fd: usize, len: usize) -> isize {
    let pid = crate::proc::scheduler::current_pid();
    let bfd = crate::fs::process_fd::proc_fd_backing(pid, fd);
    if bfd < 0 {
        return bfd;
    }
    ops::truncate_fd(bfd as usize, len)
        .map(|_| 0)
        .unwrap_or_else(|e| e)
}

pub fn fsync(fd: usize) -> isize {
    let pid = crate::proc::scheduler::current_pid();
    let bfd = crate::fs::process_fd::proc_fd_backing(pid, fd);
    if bfd < 0 {
        return bfd;
    }
    fd::flush_fd(bfd as usize, true)
}

/// Compatibility open flag constants.
pub const O_RDONLY: u32 = open_check::flags::O_RDONLY;
pub const O_WRONLY: u32 = open_check::flags::O_WRONLY;
pub const O_RDWR: u32 = open_check::flags::O_RDWR;

/// Return the size of an open raw VFS fd.
pub fn fstat(fd: usize) -> Option<usize> {
    fd::file_size(fd)
}

use crate::fs::vfs::symlink::{FsOps, ResolveError};

/// Thin adapter that implements `symlink::FsOps` through `vfs_ops`.
struct VfsMountOps;

impl FsOps for VfsMountOps {
    fn exists(&self, path: &str) -> bool {
        crate::fs::vfs::ops::stat(path).is_ok()
    }
    fn is_dir(&self, path: &str) -> bool {
        crate::fs::vfs::ops::stat(path)
            .map(|s| s.is_dir)
            .unwrap_or(false)
    }
    fn is_symlink(&self, path: &str) -> bool {
        crate::fs::vfs::ops::lstat(path)
            .map(|s| (s.mode & 0o170000) == 0o120000)
            .unwrap_or(false)
    }
    fn readlink_raw(&self, path: &str) -> Result<alloc::string::String, ResolveError> {
        crate::fs::vfs::ops::readlink(path).map_err(|_| ResolveError::Io)
    }
}

/// Resolve `path` through symlinks before passing it to a backend.
///
/// `flags` carries the open(2) flags; only `O_NOFOLLOW` is inspected
/// (bit `0x0002_0000`).  Returns the canonical absolute path or a
/// POSIX errno on error (`ELOOP = -40`, `ENOENT = -2`, …).
pub fn resolve_path(path: &str, flags: u32) -> Result<alloc::string::String, isize> {
    crate::fs::vfs::symlink::resolve(&VfsMountOps, path, flags).map_err(isize::from)
}

/// Compatibility helper for older callers that create and populate a file in
/// one step.
pub fn create_file(path: &str, data: &[u8]) -> Result<(), isize> {
    match ops::create(path) {
        Ok(()) | Err(-17) => {},
        Err(e) => return Err(e),
    }
    ops::write_all(path, data)
}

/// Ensure a directory exists, creating it (and any missing parents) if needed.
/// Silently succeeds if the directory already exists (EEXIST is not an error).
pub fn ensure_dir(path: &str) {
    // Walk each prefix component and mkdir; ignore EEXIST (-17) and EROFS (-30).
    let mut current = alloc::string::String::new();
    for part in path.split('/').filter(|s| !s.is_empty()) {
        current.push('/');
        current.push_str(part);
        match ops::mkdir(&current) {
            Ok(()) | Err(-17) | Err(-30) => {},
            Err(_) => {}, // best-effort: ignore other errors (e.g. Tmpfs not yet mounted)
        }
    }
}

fn errno_to_scheme_error(errno: isize) -> scheme_api::SchemeError {
    match errno {
        -2 => scheme_api::SchemeError::NotFound,
        -5 => scheme_api::SchemeError::Io,
        -9 => scheme_api::SchemeError::InvalidArg,
        -11 => scheme_api::SchemeError::WouldBlock,
        -13 => scheme_api::SchemeError::PermissionDenied,
        -22 => scheme_api::SchemeError::InvalidArg,
        -30 => scheme_api::SchemeError::PermissionDenied,
        _ => scheme_api::SchemeError::Other,
    }
}

fn flags_to_raw(flags: scheme_api::OpenFlags) -> u32 {
    const O_WRONLY: u32 = 1;
    const O_RDWR: u32 = 2;
    const O_CREAT: u32 = 0o100;
    const O_TRUNC: u32 = 0o1000;
    const O_APPEND: u32 = 0o2000;

    let mut out = if flags.contains(scheme_api::OpenFlags::READ)
        && flags.contains(scheme_api::OpenFlags::WRITE)
    {
        O_RDWR
    } else if flags.contains(scheme_api::OpenFlags::WRITE) {
        O_WRONLY
    } else {
        0
    };

    if flags.contains(scheme_api::OpenFlags::CREATE) {
        out |= O_CREAT;
    }
    if flags.contains(scheme_api::OpenFlags::TRUNCATE) {
        out |= O_TRUNC;
    }
    if flags.contains(scheme_api::OpenFlags::APPEND) {
        out |= O_APPEND;
    }

    out
}

/// VFS scheme adapter.
///
/// `file:<path>` routes into the normal VFS raw-fd table. The returned
/// `SchemeFileId` is the raw backing fd from `vfs::fd`.
pub struct VfsScheme;

impl VfsScheme {
    pub const fn new() -> Self {
        Self
    }
}

impl crate::fs::scheme_table::Scheme for VfsScheme {
    fn open(
        &self,
        path: &str,
        flags: scheme_api::OpenFlags,
    ) -> Result<scheme_api::SchemeFileId, scheme_api::SchemeError> {
        let path = if path.is_empty() { "/" } else { path };
        let fd = fd::open_raw(path, flags_to_raw(flags)).map_err(errno_to_scheme_error)?;
        Ok(scheme_api::SchemeFileId(fd as u64))
    }

    fn read(
        &self,
        fid: scheme_api::SchemeFileId,
        buf: &mut [u8],
    ) -> Result<usize, scheme_api::SchemeError> {
        let n = fd::read_raw(fid.0 as usize, buf);
        if n < 0 {
            return Err(errno_to_scheme_error(n));
        }
        Ok(n as usize)
    }

    fn write(
        &self,
        fid: scheme_api::SchemeFileId,
        buf: &[u8],
    ) -> Result<usize, scheme_api::SchemeError> {
        let n = fd::write_raw(fid.0 as usize, buf);
        if n < 0 {
            return Err(errno_to_scheme_error(n));
        }
        Ok(n as usize)
    }

    fn seek(
        &self,
        fid: scheme_api::SchemeFileId,
        offset: i64,
        whence: u8,
    ) -> Result<u64, scheme_api::SchemeError> {
        let n = fd::seek_raw(fid.0 as usize, offset, whence as i32);
        if n < 0 {
            return Err(errno_to_scheme_error(n));
        }
        Ok(n as u64)
    }

    fn close(&self, fid: scheme_api::SchemeFileId) -> Result<(), scheme_api::SchemeError> {
        let n = fd::close_raw(fid.0 as usize);
        if n < 0 {
            return Err(errno_to_scheme_error(n));
        }
        Ok(())
    }
}
