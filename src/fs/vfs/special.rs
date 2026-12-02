//! Validated compatibility operations for special nodes and path metadata.
use super::{ops, perm};
use crate::fs::mount::{self, FsType};
use alloc::string::String;

fn target_for_creation(path: &str) -> Result<String, isize> {
    let (parent, name) = path.rsplit_once('/').ok_or(-22isize)?;
    if name.is_empty() || matches!(name, "." | "..") {
        return Err(-22);
    }
    let parent = super::resolve_path(if parent.is_empty() { "/" } else { parent }, 0)?;
    let stat = ops::stat(&parent)?;
    if !stat.is_dir {
        return Err(-20);
    }
    let inode = perm::InodePerm {
        uid: stat.uid,
        gid: stat.gid,
        mode: stat.mode,
    };
    let creds = crate::proc::current_creds();
    let readonly = mount::resolve(&parent)?.is_readonly();
    perm::check_dir_write(creds, inode, None, readonly).map_err(isize::from)?;
    perm::check_exec(creds, inode).map_err(isize::from)?;
    Ok(alloc::format!("{}/{}", parent.trim_end_matches('/'), name))
}

pub fn create_special(path: &str, mode: u32, rdev: u64) -> Result<(), isize> {
    let path = target_for_creation(path)?;
    let mount = mount::resolve(&path)?;
    if mount.is_readonly() {
        return Err(-30);
    }
    match ops::lstat(&path) {
        Ok(_) => return Err(-17),
        Err(-2) => {},
        Err(e) => return Err(e),
    }
    let pid = crate::proc::scheduler::current_pid();
    let mask = crate::proc::scheduler::with_proc(pid, |p| p.umask).unwrap_or(0o022);
    let mode = ((mode & 0o170000) | (mode & 0o7777 & !(mask & 0o777))) as u16;
    if mount.fstype == FsType::Tmpfs {
        crate::fs::tmpfs::tmpfs_mknod_device(&path, mode, rdev)?;
    } else if mode & 0o170000 == 0o100000 {
        ops::create(&path)?;
        ops::chmod(&path, mode & 0o7777)?;
    } else {
        // On-disk special inode encoding is backend-specific, not a regular
        // file with its type bits silently changed.
        return Err(-95);
    }
    crate::fs::dcache::invalidate(&path);
    Ok(())
}

pub fn create_regular(path: &str, mode: u32) -> isize {
    create_special(path, 0o100000 | (mode & 0o7777), 0)
        .map(|_| 0)
        .unwrap_or_else(|e| e)
}
pub fn create_socket_node(path: &str, mode: u32) -> isize {
    create_special(path, 0o140000 | (mode & 0o7777), 0)
        .map(|_| 0)
        .unwrap_or_else(|e| e)
}
pub fn mknod(path: &str, mode: u32, major: u32, minor: u32) -> isize {
    if crate::proc::current_creds().euid != 0 {
        return -1;
    }
    if !matches!(mode & 0o170000, 0o020000 | 0o060000) {
        return -22;
    }
    let rdev = ((major as u64 & 0xfff) << 8)
        | (minor as u64 & 0xff)
        | ((minor as u64 & !0xff) << 12)
        | ((major as u64 & !0xfff) << 32);
    create_special(path, mode, rdev)
        .map(|_| 0)
        .unwrap_or_else(|e| e)
}
pub fn device_id(path: &str) -> Result<u64, isize> {
    let st = ops::stat(path)?;
    if !matches!(st.mode & 0o170000, 0o020000 | 0o060000) {
        return Err(-19);
    }
    match mount::resolve(path)?.fstype {
        FsType::Tmpfs => crate::fs::tmpfs::tmpfs_rdev(path),
        FsType::Devfs => Ok(crate::fs::devfs::dev_rdev(path)),
        _ => Err(-95),
    }
}
pub fn access(path: &str, mode: i32) -> isize {
    if mode & !7 != 0 {
        return -22;
    }
    let check = || -> Result<(), isize> {
        let path = super::resolve_path(path, 0)?;
        let st = ops::stat(&path)?;
        let mut creds = crate::proc::current_creds();
        creds.euid = creds.uid;
        creds.egid = creds.gid;
        let inode = perm::InodePerm {
            uid: st.uid,
            gid: st.gid,
            mode: st.mode,
        };
        if mode & 4 != 0 {
            perm::check_read(creds, inode).map_err(isize::from)?;
        }
        if mode & 2 != 0 {
            perm::check_write(creds, inode, mount::resolve(&path)?.is_readonly())
                .map_err(isize::from)?;
        }
        if mode & 1 != 0 {
            perm::check_exec(creds, inode).map_err(isize::from)?;
        }
        Ok(())
    };
    check().map(|_| 0).unwrap_or_else(|e| e)
}
pub fn truncate_path(path: &str, length: u64) -> isize {
    let operation = || -> Result<(), isize> {
        let path = super::resolve_path(path, 0)?;
        let st = ops::stat(&path)?;
        if st.mode & 0o170000 != 0o100000 {
            return Err(-22);
        }
        perm::check_write(
            crate::proc::current_creds(),
            perm::InodePerm {
                uid: st.uid,
                gid: st.gid,
                mode: st.mode,
            },
            mount::resolve(&path)?.is_readonly(),
        )
        .map_err(isize::from)?;
        ops::truncate(&path, usize::try_from(length).map_err(|_| -27isize)?)
    };
    operation().map(|_| 0).unwrap_or_else(|e| e)
}
pub fn lchown(path: &str, uid: u32, gid: u32) -> isize {
    let operation = || -> Result<(), isize> {
        let st = ops::lstat(path)?;
        let creds = crate::proc::current_creds();
        if creds.euid != 0
            && (creds.euid != st.uid
                || (uid != u32::MAX && uid != st.uid)
                || (gid != u32::MAX && gid != st.gid && gid != creds.egid))
        {
            return Err(-1);
        }
        let uid = if uid == u32::MAX { st.uid } else { uid };
        let gid = if gid == u32::MAX { st.gid } else { gid };
        let mount = mount::resolve(path)?;
        if mount.is_readonly() {
            return Err(-30);
        }
        if st.mode & 0o170000 == 0o120000 && mount.fstype != FsType::Tmpfs {
            return Err(-95);
        }
        ops::chown(path, uid, gid)
    };
    operation().map(|_| 0).unwrap_or_else(|e| e)
}
