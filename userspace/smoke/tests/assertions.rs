//! Host-only regression tests for the actual smoke assertion control flow.
//!
//! Run from the repository root with the pinned Rust toolchain:
//! rustc --edition=2021 --test userspace/smoke/tests/assertions.rs -o /tmp/smoke-assertions
//! /tmp/smoke-assertions
//!
//! This deliberately bypasses the freestanding binary and kernel build.
//! No real syscalls or child processes are used; this does not validate RustOS
//! syscall implementations, architecture assembly, or the kernel boot path.

#[cfg(not(target_arch = "x86_64"))]
compile_error!("smoke assertion regressions require an x86_64 host test target");

use core::ffi::c_int;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::CStr;

#[path = "../src/checks.rs"]
mod checks;

const O_RDONLY: usize = 0;
const O_RDWR: usize = 0x2;
const O_CREAT: usize = 0x40;
const O_TRUNC: usize = 0x200;
const FILE_DATA: &[u8] = b"rustos-write-test";
const FILE_PATH: &[u8] = b"/tmp/rustos-smoke-write-test";
const RENAMED_PATH: &[u8] = b"/tmp/rustos-smoke-write-renamed";

#[derive(Clone, Copy)]
enum Handle {
    Null,
    File { offset: usize, writable: bool },
    PipeRead,
    PipeWrite,
}

struct Mock {
    forks: [isize; 2],
    null_opens: [isize; 2],
    null_calls: usize,
    handles: BTreeMap<usize, Handle>,
    file_name: Option<Vec<u8>>,
    file_data: Vec<u8>,
    pipe_data: Vec<u8>,
    corrupt_file_read: bool,
    corrupt_pipe_read: bool,
    closes: [isize; 6],
    read: isize,
    write: isize,
    wait_error: Option<isize>,
    wait_status: c_int,
    errno_pass: bool,
    fork_calls: usize,
    open_calls: usize,
    close_calls: usize,
    read_calls: usize,
    pipe_result: isize,
    unlink_result: isize,
    rename_result: isize,
    pipe_calls: usize,
    rename_calls: usize,
    unlink_calls: usize,
    waited_pids: Vec<isize>,
    failures: Vec<String>,
}

impl Default for Mock {
    fn default() -> Self {
        Self {
            forks: [100, 101],
            null_opens: [3, 4],
            null_calls: 0,
            handles: BTreeMap::new(),
            file_name: None,
            file_data: Vec::new(),
            pipe_data: Vec::new(),
            corrupt_file_read: false,
            corrupt_pipe_read: false,
            closes: [0; 6],
            read: 0,
            write: 13,
            wait_error: None,
            wait_status: 42 << 8,
            errno_pass: true,
            fork_calls: 0,
            open_calls: 0,
            close_calls: 0,
            read_calls: 0,
            pipe_result: 0,
            unlink_result: 0,
            rename_result: 0,
            pipe_calls: 0,
            rename_calls: 0,
            unlink_calls: 0,
            waited_pids: Vec::new(),
            failures: Vec::new(),
        }
    }
}

thread_local! {
    static MOCK: RefCell<Mock> = RefCell::new(Mock::default());
}

fn run_with(mock: Mock) -> (bool, Mock) {
    MOCK.with(|state| *state.borrow_mut() = mock);
    let passed = checks::run_tests();
    let state = MOCK.with(|state| state.replace(Mock::default()));
    (passed, state)
}

fn check(name: &str, ok: bool) -> bool {
    if !ok {
        MOCK.with(|state| state.borrow_mut().failures.push(name.into()));
    }
    ok
}

fn test_errno_checks() -> bool {
    MOCK.with(|state| state.borrow().errno_pass)
}

fn write_str(_fd: usize, _message: &str) {}

unsafe fn sys_write(fd: usize, buf: *const u8, count: usize) -> isize {
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        if state.write < 0 {
            return state.write;
        }
        if fd == 1 {
            return count as isize;
        }
        let bytes = unsafe { std::slice::from_raw_parts(buf, count) };
        match state.handles.get(&fd).copied() {
            Some(Handle::File {
                offset,
                writable: true,
            }) => {
                let end = offset + count;
                let size = state.file_data.len().max(end);
                state.file_data.resize(size, 0);
                state.file_data[offset..end].copy_from_slice(bytes);
                state.handles.insert(
                    fd,
                    Handle::File {
                        offset: end,
                        writable: true,
                    },
                );
            },
            Some(Handle::PipeWrite) => state.pipe_data.extend_from_slice(bytes),
            _ => return -9,
        }
        count as isize
    })
}

unsafe fn sys_open(path: *const u8, flags: usize, mode: usize) -> isize {
    let path = unsafe { CStr::from_ptr(path.cast()) }.to_bytes();
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        state.open_calls += 1;
        let (fd, handle) = if path == b"/dev/null" && flags == O_RDONLY {
            let result = state
                .null_opens
                .get(state.null_calls)
                .copied()
                .unwrap_or(-24);
            state.null_calls += 1;
            if result < 0 {
                return result;
            }
            (result as usize, Handle::Null)
        } else if path == FILE_PATH && flags == (O_CREAT | O_RDWR | O_TRUNC) && mode == 0o600 {
            state.file_name = Some(path.to_vec());
            state.file_data.clear();
            (
                5,
                Handle::File {
                    offset: 0,
                    writable: true,
                },
            )
        } else if flags == O_RDONLY && state.file_name.as_deref() == Some(path) {
            (
                6,
                Handle::File {
                    offset: 0,
                    writable: false,
                },
            )
        } else {
            return -2;
        };
        state.handles.insert(fd, handle);
        fd as isize
    })
}

unsafe fn sys_close(fd: usize) -> isize {
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        let result = state.closes.get(state.close_calls).copied().unwrap_or(-9);
        state.close_calls += 1;
        if result == 0 && state.handles.remove(&fd).is_none() {
            return -9;
        }
        result
    })
}

unsafe fn sys_lseek(fd: usize, offset: isize, whence: usize) -> isize {
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        if whence != 0 || offset < 0 {
            return -22;
        }
        let Some(Handle::File { offset: cursor, .. }) = state.handles.get_mut(&fd) else {
            return -9;
        };
        *cursor = offset as usize;
        offset
    })
}

unsafe fn sys_read(fd: usize, buf: *mut u8, count: usize) -> isize {
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        state.read_calls += 1;
        match state.handles.get(&fd).copied() {
            Some(Handle::Null) => state.read,
            Some(Handle::File { offset, writable }) => {
                let n = state.file_data.len().saturating_sub(offset).min(count);
                if n != 0 {
                    unsafe {
                        core::ptr::copy_nonoverlapping(state.file_data[offset..].as_ptr(), buf, n)
                    };
                    if state.corrupt_file_read {
                        unsafe { *buf ^= 1 };
                    }
                }
                state.handles.insert(
                    fd,
                    Handle::File {
                        offset: offset + n,
                        writable,
                    },
                );
                n as isize
            },
            Some(Handle::PipeRead) => {
                let n = state.pipe_data.len().min(count);
                unsafe { core::ptr::copy_nonoverlapping(state.pipe_data.as_ptr(), buf, n) };
                state.pipe_data.drain(..n);
                if n > 0 && state.corrupt_pipe_read {
                    unsafe { *buf ^= 1 };
                }
                n as isize
            },
            _ => -9,
        }
    })
}

unsafe fn sys_rename(old: *const u8, new: *const u8) -> isize {
    let old = unsafe { CStr::from_ptr(old.cast()) }.to_bytes();
    let new = unsafe { CStr::from_ptr(new.cast()) }.to_bytes();
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        state.rename_calls += 1;
        if state.rename_result != 0 {
            return state.rename_result;
        }
        if state.file_name.as_deref() != Some(old) || new != RENAMED_PATH {
            return -2;
        }
        state.file_name = Some(new.to_vec());
        0
    })
}

unsafe fn sys_unlink(path: *const u8) -> isize {
    let path = unsafe { CStr::from_ptr(path.cast()) }.to_bytes();
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        state.unlink_calls += 1;
        if state.unlink_result != 0 {
            return state.unlink_result;
        }
        if state.file_name.as_deref() != Some(path) {
            return -2;
        }
        state.file_name = None;
        0
    })
}

unsafe fn sys_pipe2(pipefd: *mut c_int, _flags: usize) -> isize {
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        state.pipe_calls += 1;
        if state.pipe_result == 0 {
            state.handles.insert(8, Handle::PipeRead);
            state.handles.insert(9, Handle::PipeWrite);
            // SAFETY: run_tests passes a live pointer to two c_int slots.
            unsafe {
                *pipefd = 8;
                *pipefd.add(1) = 9;
            }
        }
        state.pipe_result
    })
}

unsafe fn sys_fork() -> isize {
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        let result = state.forks[state.fork_calls];
        state.fork_calls += 1;
        result
    })
}

unsafe fn sys_wait4(pid: isize, status: *mut c_int, _options: usize) -> isize {
    MOCK.with(|state| {
        let mut state = state.borrow_mut();
        state.waited_pids.push(pid);
        // SAFETY: checks::run_tests passes a pointer to its live local status.
        unsafe { *status = state.wait_status };
        state.wait_error.unwrap_or(pid)
    })
}

unsafe fn sys_exit_group(status: usize) -> ! {
    panic!("unexpected child/exit path in parent-only mock: {status}");
}

#[test]
fn successful_run_checks_both_children_and_eof() {
    let (passed, state) = run_with(Mock::default());
    assert!(passed);
    assert!(state.failures.is_empty());
    assert_eq!(state.fork_calls, 2);
    assert_eq!(state.waited_pids, [100, 101]);
    assert_eq!(state.open_calls, 6);
    assert_eq!(state.close_calls, 6);
    assert_eq!(state.read_calls, 4);
    assert_eq!(state.pipe_calls, 1);
    assert_eq!(state.rename_calls, 1);
    assert_eq!(state.unlink_calls, 1);
    assert!(state.file_name.is_none());
    assert!(state.handles.is_empty());
    assert_eq!(state.file_data, FILE_DATA);
    assert!(state.pipe_data.is_empty());
}

#[test]
fn either_fork_failure_fails_the_run_and_is_not_waited_on() {
    for index in 0..2 {
        for errno in [-38, -11] {
            let mut mock = Mock::default();
            mock.forks[index] = errno; // ENOSYS and EAGAIN.
            let expected_pid = mock.forks[1 - index];
            let (passed, state) = run_with(mock);
            assert!(!passed, "fork {index} returning {errno} passed");
            assert_eq!(
                state.failures,
                [if index == 0 { "fork" } else { "second fork" }]
            );
            assert_eq!(state.fork_calls, 2);
            assert_eq!(state.waited_pids, [expected_pid]);
        }
    }
}

#[test]
fn both_fork_failures_cannot_produce_success() {
    let (passed, state) = run_with(Mock {
        forks: [-38, -11],
        ..Mock::default()
    });
    assert!(!passed);
    assert_eq!(state.failures, ["fork", "second fork"]);
    assert!(state.waited_pids.is_empty());
}

#[test]
fn either_open_failure_fails_the_run() {
    for index in 0..2 {
        let mut mock = Mock::default();
        mock.null_opens[index] = -24;
        let (passed, state) = run_with(mock);
        assert!(!passed, "open {index} failure passed");
        assert_eq!(state.open_calls, 6);
        assert_eq!(state.close_calls, 5);
        assert_eq!(state.read_calls, if index == 0 { 4 } else { 3 });
    }
}

#[test]
fn dev_null_requires_exact_eof() {
    for result in [1, -9] {
        let (passed, state) = run_with(Mock {
            read: result,
            ..Mock::default()
        });
        assert!(!passed, "/dev/null read returning {result} passed");
        assert_eq!(state.failures, ["read /dev/null returns EOF"]);
        assert_eq!(state.close_calls, 6);
    }
}

#[test]
fn either_close_failure_fails_the_run() {
    for index in 0..6 {
        let mut mock = Mock::default();
        mock.closes[index] = -9;
        let (passed, state) = run_with(mock);
        assert!(!passed, "close {index} failure passed");
        assert_eq!(state.close_calls, 6);
    }
}

#[test]
fn pipe_creation_failure_cannot_pass() {
    let (passed, state) = run_with(Mock {
        pipe_result: -24,
        ..Mock::default()
    });
    assert!(!passed);
    assert_eq!(state.failures, ["pipe2 create"]);
    assert_eq!(state.pipe_calls, 1);
}

#[test]
fn rename_failure_cannot_pass_and_still_cleans_up() {
    let (passed, state) = run_with(Mock {
        rename_result: -2,
        ..Mock::default()
    });
    assert!(!passed);
    assert_eq!(state.failures, ["rename smoke file"]);
    assert_eq!(state.rename_calls, 1);
    assert_eq!(state.unlink_calls, 1);
}

#[test]
fn unlink_failure_cannot_pass() {
    let (passed, state) = run_with(Mock {
        unlink_result: -2,
        ..Mock::default()
    });
    assert!(!passed);
    assert_eq!(
        state.failures,
        ["unlink smoke file", "open after unlink returns ENOENT"]
    );
    assert_eq!(state.file_name.as_deref(), Some(RENAMED_PATH));
    assert_eq!(state.unlink_calls, 1);
}

#[test]
fn wait_errors_and_wrong_exit_status_fail() {
    for mock in [
        Mock {
            wait_error: Some(-10),
            ..Mock::default()
        },
        Mock {
            wait_status: 7 << 8,
            ..Mock::default()
        },
    ] {
        let (passed, state) = run_with(mock);
        assert!(!passed);
        assert_eq!(state.waited_pids, [100, 101]);
    }
}

#[test]
fn existing_write_and_errno_failures_are_preserved() {
    for mock in [
        Mock {
            write: -9,
            ..Mock::default()
        },
        Mock {
            errno_pass: false,
            ..Mock::default()
        },
    ] {
        assert!(!run_with(mock).0);
    }
}

#[test]
fn corrupt_file_or_pipe_data_fails_content_assertions() {
    let (passed, state) = run_with(Mock {
        corrupt_file_read: true,
        ..Mock::default()
    });
    assert!(!passed);
    assert_eq!(
        state.failures,
        ["read back smoke file contents", "read renamed smoke file"]
    );
    assert_eq!(state.file_data, FILE_DATA);
    let (passed, state) = run_with(Mock {
        corrupt_pipe_read: true,
        ..Mock::default()
    });
    assert!(!passed);
    assert_eq!(state.failures, ["pipe read matches write"]);
    assert!(state.pipe_data.is_empty());
}
