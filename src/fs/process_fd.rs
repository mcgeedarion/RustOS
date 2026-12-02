//! Per-process file descriptor table.
//!
//! Each process has a `ProcFdTable` stored in `PROC_FD_TABLES`, keyed by pid.
//! A process-local fd number maps to a `FdEntry` that holds the kernel-
//! internal *backing fd* (used with vfs / devfs / pipe / socket internals),
//! the VFS path (for AT_FDCWD resolution and /proc readlink), cloexec,
//! nonblock, and open-file status flags.
//!
//! # Relationship to fcntl::FD_META
//!
//! `FD_META` (fcntl.rs) tracks metadata for *backing* fds that are directly
//! visible to kernel subsystems (devfs, pipe, socket, inotify, …).  The
//! per-process table in this file adds a second layer: user-space sees
//! process-local fd numbers; the dispatch functions below translate them to
//! backing fds before forwarding to the existing subsystem helpers.
//!
//! Both stores are kept in sync by fcntl::sys_fcntl (F_SETFL, F_SETFD) so
//! flag-aware paths (sys_write O_APPEND, proc_fd_close_on_exec) always see
//! current values regardless of which store they query.
//!
//! # Lifecycle
//!
//! | Event            | Call                          |
//! |------------------|-------------------------------|
//! | process created  | `proc_fd_alloc(pid)`          |
//! | fork()           | `proc_fd_fork(parent, child)` |
//! | execve()         | `proc_fd_close_on_exec(pid)`  |
//! | exit()           | `proc_fd_free(pid)`           |

extern crate alloc;
use crate::core::fast_hash::KernelFastMap;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, Ordering};
use spin::Mutex;

const O_RDONLY: i32 = 0;
const O_WRONLY: i32 = 1;
const O_RDWR: i32 = 2;
const O_CREAT: u32 = 0o100;
const O_TRUNC: u32 = 0o1000;
const O_APPEND: u32 = 0o2000;
const O_NONBLOCK: u32 = 0o4000;
/// Public alias for O_CLOEXEC, used by io_syscalls::sys_dup.
pub const O_CLOEXEC_FLAG: u32 = 0o2000000;

// RLIMIT_NOFILE index
const RLIMIT_NOFILE: usize = 7;

/// One entry in a process's fd table.
#[derive(Clone, Debug)]
pub struct FdEntry {
    pub backing_fd: usize,
    pub path: Option<String>,
    pub cloexec: bool,
    pub nonblock: bool,
    pub fl_flags: i32,
    lifetime: Arc<BackingLifetime>,
}

#[derive(Debug)]
struct BackingLifetime {
    backing_fd: usize,
    status_flags: AtomicI32,
}

impl BackingLifetime {
    fn new(backing_fd: usize, flags: i32) -> Self {
        Self {
            backing_fd,
            status_flags: AtomicI32::new(flags),
        }
    }
}

impl Drop for BackingLifetime {
    fn drop(&mut self) {
        close_backing(self.backing_fd);
    }
}

impl FdEntry {
    fn new(backing_fd: usize, path: Option<String>, flags: u32) -> Self {
        let fl = match flags & 3 {
            0 => O_RDONLY,
            1 => O_WRONLY,
            _ => O_RDWR,
        };
        let fl = fl | (flags & (O_APPEND | O_NONBLOCK)) as i32;
        FdEntry {
            backing_fd,
            path,
            cloexec: flags & O_CLOEXEC_FLAG != 0,
            nonblock: flags & O_NONBLOCK != 0,
            fl_flags: fl,
            lifetime: Arc::new(BackingLifetime::new(backing_fd, fl)),
        }
    }
}

#[derive(Clone, Default)]
struct ProcFdTable {
    fds: BTreeMap<usize, FdEntry>,
}

impl ProcFdTable {
    fn alloc_fd(&self, min: usize) -> usize {
        let mut n = min;
        while self.fds.contains_key(&n) {
            n += 1;
        }
        n
    }

    fn get(&self, fd: usize) -> Option<&FdEntry> {
        self.fds.get(&fd)
    }
    fn get_mut(&mut self, fd: usize) -> Option<&mut FdEntry> {
        self.fds.get_mut(&fd)
    }
    fn insert(&mut self, fd: usize, e: FdEntry) {
        self.fds.insert(fd, e);
    }
    fn remove(&mut self, fd: usize) -> Option<FdEntry> {
        self.fds.remove(&fd)
    }
    fn len(&self) -> usize {
        self.fds.len()
    }
    fn fds_vec(&self) -> Vec<usize> {
        self.fds.keys().cloned().collect()
    }
}

/// Fast map is safe here: keys are kernel-assigned pids and the global table is
/// not iterated for deterministic user-visible output.
static PROC_FD_TABLES: Mutex<KernelFastMap<usize, ProcFdTable>> = Mutex::new(KernelFastMap::new());

#[inline]
fn current_pid() -> usize {
    crate::proc::scheduler::current_pid() as usize
}

fn check_nofile(pid: usize, table: &ProcFdTable) -> bool {
    crate::proc::scheduler::with_proc(pid, |p| p.rlimits.exceeds_nofile(table.len()))
        .unwrap_or(false)
}

fn nofile_limit(pid: usize) -> usize {
    crate::proc::scheduler::with_proc(pid, |p| p.rlimits.get(RLIMIT_NOFILE).0)
        .unwrap_or(1024)
        .min(isize::MAX as u64) as usize
}

pub fn proc_fd_alloc(pid: usize, stdin_bfd: usize, stdout_bfd: usize, stderr_bfd: usize) {
    let mut table = ProcFdTable::default();
    table.insert(
        0,
        FdEntry {
            backing_fd: stdin_bfd,
            path: None,
            cloexec: false,
            nonblock: false,
            fl_flags: O_RDONLY,
            lifetime: Arc::new(BackingLifetime::new(stdin_bfd, O_RDONLY)),
        },
    );
    table.insert(
        1,
        FdEntry {
            backing_fd: stdout_bfd,
            path: None,
            cloexec: false,
            nonblock: false,
            fl_flags: O_WRONLY,
            lifetime: Arc::new(BackingLifetime::new(stdout_bfd, O_WRONLY)),
        },
    );
    table.insert(
        2,
        FdEntry {
            backing_fd: stderr_bfd,
            path: None,
            cloexec: false,
            nonblock: false,
            fl_flags: O_WRONLY,
            lifetime: Arc::new(BackingLifetime::new(stderr_bfd, O_WRONLY)),
        },
    );
    PROC_FD_TABLES.lock().insert(pid, table);
}

pub fn proc_fd_fork(parent_pid: usize, child_pid: usize) {
    let parent_clone: Option<ProcFdTable> = { PROC_FD_TABLES.lock().get(&parent_pid).cloned() };
    let parent = match parent_clone {
        Some(t) => t,
        None => return,
    };

    let mut child_table = ProcFdTable::default();
    for (fd, entry) in &parent.fds {
        child_table.insert(*fd, entry.clone());
    }
    PROC_FD_TABLES.lock().insert(child_pid, child_table);
}

pub fn proc_fd_close_on_exec(pid: usize) {
    let cloexec_fds: Vec<(usize, usize)> = {
        let lock = PROC_FD_TABLES.lock();
        match lock.get(&pid) {
            None => return,
            Some(t) => t
                .fds
                .iter()
                .filter(|(_, e)| e.cloexec)
                .map(|(fd, e)| (*fd, e.backing_fd))
                .collect(),
        }
    };
    for (fd, _) in cloexec_fds {
        proc_fd_close(pid, fd);
    }
}

pub fn proc_fd_free(pid: usize) {
    let table = PROC_FD_TABLES.lock().remove(&pid);
    drop(table);
}

fn posix_to_scheme_open_flags(flags: u32) -> scheme_api::OpenFlags {
    let mut out = scheme_api::OpenFlags::empty();
    match flags & 3 {
        0 => out |= scheme_api::OpenFlags::READ,
        1 => out |= scheme_api::OpenFlags::WRITE,
        _ => out |= scheme_api::OpenFlags::READ | scheme_api::OpenFlags::WRITE,
    }
    if flags & O_CREAT != 0 {
        out |= scheme_api::OpenFlags::CREATE;
    }
    if flags & O_TRUNC != 0 {
        out |= scheme_api::OpenFlags::TRUNCATE;
    }
    if flags & O_APPEND != 0 {
        out |= scheme_api::OpenFlags::APPEND;
    }
    if flags & O_NONBLOCK != 0 {
        out |= scheme_api::OpenFlags::NON_BLOCK;
    }
    out
}

pub fn proc_fd_open(pid: usize, path: &str, flags: u32, _mode: u32) -> isize {
    {
        let lock = PROC_FD_TABLES.lock();
        if let Some(t) = lock.get(&pid) {
            if check_nofile(pid, t) {
                return -24;
            }
        }
    }

    let (bfd, stored_path): (isize, Option<String>) =
        if crate::fs::scheme_table::is_scheme_url(path) {
            let open_flags = posix_to_scheme_open_flags(flags);
            match crate::fs::scheme_table::SCHEME_TABLE.open(path, open_flags) {
                Ok((scheme, fid)) => {
                    let bfd = crate::fs::scheme_fd::alloc_scheme_backing_fd();
                    crate::fs::scheme_fd::scheme_fd_register(bfd, scheme, fid);

                    crate::fs::vfs::fd_set_debug_name(bfd, alloc::string::String::from(path));
                    (bfd as isize, Some(alloc::string::String::from(path)))
                },
                Err(e) => {
                    use scheme_api::SchemeError;
                    let errno = match e {
                        SchemeError::NoSuchScheme => -2, // ENOENT
                        SchemeError::NotFound => -2,
                        SchemeError::PermissionDenied => -13, // EACCES
                        SchemeError::InvalidArg => -22,       // EINVAL
                        SchemeError::WouldBlock => -11,       // EAGAIN
                        _ => -5,                              // EIO
                    };
                    (errno, None)
                },
            }
        } else {
            match crate::fs::devfs::try_open(path, flags) {
                Some(fd) => (fd as isize, Some(path.into())),
                None if path == "/proc" || path.starts_with("/proc/") => {
                    let fd = crate::fs::procfs::procfs_open(path, flags);
                    (fd, Some(path.into()))
                },
                None if path == "/sys/fs/cgroup" || path.starts_with("/sys/fs/cgroup/") => {
                    let fd = crate::fs::cgroupfs::cgroupfs_open(path);
                    (fd, Some(path.into()))
                },
                None if path == "/sys" || path.starts_with("/sys/") => {
                    let fd = crate::fs::sysfs::sysfs_open(path, flags);
                    (fd, Some(path.into()))
                },
                None if crate::fs::vfs_ops::stat(path)
                    .map(|s| s.mode & 0o170000 == 0o010000)
                    .unwrap_or(false) =>
                {
                    match crate::fs::pipe::open_named(path, flags) {
                        Ok(fd) => (fd as isize, Some(path.into())),
                        Err(e) => (e, None),
                    }
                },
                None if crate::fs::vfs_ops::stat(path)
                    .map(|s| matches!(s.mode & 0o170000, 0o020000 | 0o060000))
                    .unwrap_or(false) =>
                {
                    match crate::fs::devfs::open_node(path, flags) {
                        Ok(fd) => (fd as isize, Some(path.into())),
                        Err(e) => (e, None),
                    }
                },
                None => match crate::fs::vfs::open(path, flags) {
                    Ok(fd) => (fd as isize, Some(path.into())),
                    Err(e) => {
                        if flags & O_CREAT != 0 && e == -2 {
                            if crate::fs::vfs::create(path).is_ok() {
                                match crate::fs::vfs::open(path, flags & !O_CREAT) {
                                    Ok(fd) => (fd as isize, Some(path.into())),
                                    Err(e2) => (e2, None),
                                }
                            } else {
                                (-13, None)
                            }
                        } else {
                            (e, None)
                        }
                    },
                },
            }
        };

    if bfd < 0 {
        return bfd;
    }
    let bfd = bfd as usize;

    proc_fd_install(pid, bfd, stored_path, flags, None) as isize
}

pub fn proc_fd_close(pid: usize, fd: usize) -> isize {
    let entry = PROC_FD_TABLES
        .lock()
        .get_mut(&pid)
        .and_then(|t| t.remove(fd));

    match entry {
        None => -9,
        Some(e) => {
            drop(e);
            0
        },
    }
}

pub fn proc_fd_dup2(pid: usize, old_fd: usize, new_fd: usize) -> isize {
    let mut old_entry = {
        let lock = PROC_FD_TABLES.lock();
        match lock.get(&pid).and_then(|t| t.get(old_fd)).cloned() {
            Some(e) => e,
            None => return -9,
        }
    };

    if old_fd == new_fd {
        return old_fd as isize;
    }
    if new_fd >= nofile_limit(pid) {
        return -9;
    }
    old_entry.cloexec = false;

    let mut lock = PROC_FD_TABLES.lock();
    if !lock.contains_key(&pid) {
        lock.insert(pid, ProcFdTable::default());
    }
    let replaced = lock
        .get_mut(&pid)
        .unwrap_or_else(|| panic!("proc fd table inserted"))
        .fds
        .insert(new_fd, old_entry);
    drop(lock);
    drop(replaced);
    new_fd as isize
}

/// Duplicate an existing open-file description without reopening its backing
/// object. Snapshots and duplicate descriptors share its final-close lifetime.
pub fn proc_fd_dup_into(
    from_pid: usize,
    fd: usize,
    to_pid: usize,
    min: usize,
    cloexec: bool,
) -> isize {
    let limit = nofile_limit(to_pid);
    if min >= limit {
        return -22;
    }
    let mut lock = PROC_FD_TABLES.lock();
    let mut entry = match lock.get(&from_pid).and_then(|t| t.get(fd)).cloned() {
        Some(entry) => entry,
        None => return -9,
    };
    entry.cloexec = cloexec;
    if !lock.contains_key(&to_pid) {
        lock.insert(to_pid, ProcFdTable::default());
    }
    let table = lock.get_mut(&to_pid).unwrap();
    let new_fd = table.alloc_fd(min);
    if new_fd >= limit {
        return -24;
    }
    table.insert(new_fd, entry);
    new_fd as isize
}

pub fn proc_fd_get(pid: usize, fd: usize) -> Option<FdEntry> {
    let mut entry = PROC_FD_TABLES.lock().get(&pid)?.get(fd).cloned()?;
    entry.fl_flags = entry.lifetime.status_flags.load(Ordering::Acquire);
    entry.nonblock = entry.fl_flags & O_NONBLOCK as i32 != 0;
    Some(entry)
}

pub fn proc_fd_backing(pid: usize, fd: usize) -> isize {
    match proc_fd_get(pid, fd) {
        Some(e) => e.backing_fd as isize,
        None => -9,
    }
}

pub fn proc_fd_set_cloexec(pid: usize, fd: usize, val: bool) {
    PROC_FD_TABLES
        .lock()
        .get_mut(&pid)
        .and_then(|t| t.get_mut(fd))
        .map(|e| e.cloexec = val);
}

pub fn proc_fd_set_nonblock(pid: usize, fd: usize, val: bool) {
    let entry = match proc_fd_get(pid, fd) {
        Some(e) => e,
        None => return,
    };
    if val {
        entry
            .lifetime
            .status_flags
            .fetch_or(O_NONBLOCK as i32, Ordering::AcqRel);
    } else {
        entry
            .lifetime
            .status_flags
            .fetch_and(!(O_NONBLOCK as i32), Ordering::AcqRel);
    }
    let flags = entry.lifetime.status_flags.load(Ordering::Acquire);
    crate::fs::fcntl::set_fl(entry.backing_fd, flags);
    crate::fs::fcntl::set_nonblock(entry.backing_fd, flags & O_NONBLOCK as i32 != 0);
    crate::fs::pipe::update_status_flags(entry.backing_fd, flags);
}

pub fn proc_fd_getfl(pid: usize, fd: usize) -> i32 {
    PROC_FD_TABLES
        .lock()
        .get(&pid)
        .and_then(|t| t.get(fd))
        .map(|e| e.lifetime.status_flags.load(Ordering::Acquire))
        .unwrap_or(O_RDWR)
}

pub fn proc_fd_setfl(pid: usize, fd: usize, flags: i32) {
    let entry = match proc_fd_get(pid, fd) {
        Some(e) => e,
        None => return,
    };
    // Access mode belongs to the open-file description and cannot be changed
    // by F_SETFL. Only implemented mutable status bits are accepted here.
    let mutable = (O_APPEND | O_NONBLOCK) as i32;
    let _ = entry
        .lifetime
        .status_flags
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            Some((old & !mutable) | (flags & mutable))
        });
    let flags = entry.lifetime.status_flags.load(Ordering::Acquire);
    crate::fs::fcntl::set_fl(entry.backing_fd, flags);
    crate::fs::fcntl::set_nonblock(entry.backing_fd, flags & O_NONBLOCK as i32 != 0);
}

pub fn proc_fd_path(pid: usize, fd: usize) -> Option<String> {
    PROC_FD_TABLES.lock().get(&pid)?.get(fd)?.path.clone()
}

pub fn proc_fd_list(pid: usize) -> Vec<usize> {
    PROC_FD_TABLES
        .lock()
        .get(&pid)
        .map(|t| t.fds_vec())
        .unwrap_or_default()
}

pub fn proc_fd_install(
    pid: usize,
    bfd: usize,
    path: Option<String>,
    flags: u32,
    preferred: Option<usize>,
) -> usize {
    proc_fd_install_checked(pid, bfd, path, flags, preferred).unwrap_or_else(|e| e as usize)
}

/// Consumes ownership of the backing descriptor, including on failure.
pub fn proc_fd_install_checked(
    pid: usize,
    bfd: usize,
    path: Option<String>,
    flags: u32,
    preferred: Option<usize>,
) -> Result<usize, isize> {
    let limit = nofile_limit(pid);
    let entry = FdEntry::new(bfd, path, flags);
    let mut lock = PROC_FD_TABLES.lock();
    if !lock.contains_key(&pid) {
        lock.insert(pid, ProcFdTable::default());
    }
    let table = lock
        .get_mut(&pid)
        .unwrap_or_else(|| panic!("proc fd table inserted"));
    let fd = match preferred {
        Some(n) => n,
        None => table.alloc_fd(0),
    };
    if fd >= limit {
        drop(lock);
        drop(entry);
        return Err(-24);
    }
    if table.get(fd).is_some() {
        drop(lock);
        drop(entry);
        return Err(-16);
    }
    table.insert(fd, entry);
    Ok(fd)
}

fn close_backing(bfd: usize) {
    if bfd <= 2 {
        return;
    }
    crate::fs::fcntl::close_fd_meta(bfd);
    crate::fs::poll::on_backing_close(bfd);
    if crate::fs::poll::is_epoll_fd(bfd) {
        crate::fs::poll::epoll_close(bfd);
    } else if crate::fs::vfs_uring::close_uring_fd(bfd) {
        // The ring releases its resources only after the final descriptor or
        // registered-file snapshot drops this open-file description.
    } else if crate::fs::scheme_fd::is_scheme_fd(bfd) {
        crate::fs::scheme_fd::scheme_fd_close(bfd);
    } else if crate::proc::namespace::is_ns_fd(bfd) {
        crate::proc::namespace::ns_fd_close(bfd);
        crate::fs::procfs::procfs_close(bfd);
    } else if crate::fs::proc_debug::is_proc_debug_fd(bfd) {
        crate::fs::proc_debug::proc_debug_close(bfd);
    } else if crate::fs::devfs::get_dev_fd(bfd).is_some() {
        crate::fs::devfs::close(bfd);
    } else if crate::fs::cgroupfs::is_cgroupfs_fd(bfd) {
        crate::fs::cgroupfs::cgroupfs_close(bfd);
    } else if crate::fs::procfs::is_procfs_fd(bfd) {
        crate::fs::procfs::procfs_close(bfd);
    } else if crate::fs::sysfs::is_sysfs_fd(bfd) {
        crate::fs::sysfs::sysfs_close(bfd);
    } else if crate::fs::inotify::is_inotify_fd(bfd) {
        crate::fs::inotify::inotify_close(bfd);
    } else if crate::fs::fanotify::is_fanotify_fd(bfd) {
        crate::fs::fanotify::fanotify_close(bfd);
    } else if crate::security::landlock::is_landlock_fd(bfd) {
        crate::security::landlock::close_landlock_fd(bfd);
    } else if crate::security::bpf::is_bpf_fd(bfd) {
        crate::security::bpf::close_bpf_fd(bfd);
    } else if crate::fs::eventfd::is_eventfd(bfd) {
        crate::fs::eventfd::sys_close_efd(bfd);
    } else if crate::fs::timerfd::is_timerfd(bfd) {
        crate::fs::timerfd::sys_close_tfd(bfd);
    } else if crate::fs::signalfd::is_signalfd(bfd) {
        crate::fs::signalfd::sys_close_sfd(bfd);
    } else if crate::fs::pipe::is_pipe(bfd) {
        crate::fs::pipe::sys_close_pipe(bfd);
    } else if crate::net::socket::is_socket_fd(bfd) {
        crate::net::socket::sys_close_socket(bfd);
    } else {
        crate::fs::vfs::close(bfd);
    }
}
