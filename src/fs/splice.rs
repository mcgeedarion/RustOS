//! Bounded copy-based splice. A pipe prefix is consumed only after its sink
//! accepts it; this is not a claim of zero-copy or universal descriptor support.
use crate::fs::{pipe, process_fd, vfs};

fn offset(va: usize) -> Result<Option<i64>, isize> {
    if va == 0 {
        return Ok(None);
    }
    let mut bytes = [0u8; 8];
    crate::uaccess::copy_from_user(&mut bytes, va).map_err(|_| -14isize)?;
    if !crate::uaccess::validate_user_ptr(va, 8) {
        return Err(-14);
    }
    let value = i64::from_ne_bytes(bytes);
    if value < 0 {
        return Err(-22);
    }
    Ok(Some(value))
}

pub fn sys_splice(
    fd_in: usize,
    off_in_va: usize,
    fd_out: usize,
    off_out_va: usize,
    len: usize,
    flags: u32,
) -> isize {
    if flags & !7 != 0 {
        return -22;
    }
    if len == 0 {
        return 0;
    }
    let pid = crate::proc::scheduler::current_pid();
    // Owned snapshots pin both backing objects until the operation completes.
    let Some(input) = process_fd::proc_fd_get(pid, fd_in) else {
        return -9;
    };
    let Some(output) = process_fd::proc_fd_get(pid, fd_out) else {
        return -9;
    };
    if input.fl_flags & 3 == 1 || output.fl_flags & 3 == 0 {
        return -9;
    }
    let in_pipe = pipe::backing_pipe_fd(input.backing_fd);
    let out_pipe = pipe::backing_pipe_fd(output.backing_fd);
    if in_pipe.is_none() && out_pipe.is_none() {
        return -22;
    }
    if (in_pipe.is_some() && off_in_va != 0) || (out_pipe.is_some() && off_out_va != 0) {
        return -29;
    }
    if let (Some(a), Some(b)) = (in_pipe, out_pipe) {
        if a & !1 == b & !1 {
            return -22;
        }
    }
    let in_offset = match offset(off_in_va) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let out_offset = match offset(off_out_va) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let nonblock = flags & 2 != 0;
    let limit = len.min(pipe::PIPE_BUF_SIZE);
    if let Some(source) = in_pipe {
        if let Some(sink) = out_pipe {
            return pipe::transfer_to(source, limit, nonblock, |data| {
                pipe::pipe_write_with_flags(sink, data, nonblock)
            });
        }
        if !vfs::is_raw_fd(output.backing_fd) {
            return -22;
        }
        let current = match out_offset {
            Some(value) => value,
            None => {
                let value = vfs::seek_raw(output.backing_fd, 0, vfs::SEEK_CUR);
                if value < 0 {
                    return value;
                }
                value as i64
            },
        };
        let result = pipe::transfer_to(source, limit, nonblock, |data| {
            vfs::pwrite_buf(output.backing_fd, data, current)
        });
        if result > 0 {
            let Some(next) = current.checked_add(result as i64) else {
                return -75;
            };
            if off_out_va == 0 {
                let _ = vfs::seek_raw(output.backing_fd, next, vfs::SEEK_SET);
            } else if crate::uaccess::copy_to_user(off_out_va, &next.to_ne_bytes()).is_err() {
                return -14;
            }
        }
        return result;
    }
    if !vfs::is_raw_fd(input.backing_fd) {
        return -22;
    }
    let current = match in_offset {
        Some(value) => value,
        None => {
            let value = vfs::seek_raw(input.backing_fd, 0, vfs::SEEK_CUR);
            if value < 0 {
                return value;
            }
            value as i64
        },
    };
    let mut data = alloc::vec![0u8; limit];
    let count = vfs::pread_buf(input.backing_fd, &mut data, current);
    if count <= 0 {
        return count;
    }
    let result = pipe::pipe_write_with_flags(out_pipe.unwrap(), &data[..count as usize], nonblock);
    if result > 0 {
        let Some(next) = current.checked_add(result as i64) else {
            return -75;
        };
        if off_in_va == 0 {
            let _ = vfs::seek_raw(input.backing_fd, next, vfs::SEEK_SET);
        } else if crate::uaccess::copy_to_user(off_in_va, &next.to_ne_bytes()).is_err() {
            return -14;
        }
    }
    result
}
