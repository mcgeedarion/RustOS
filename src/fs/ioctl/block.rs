//! Block device ioctl handlers (BLK*).
use super::consts::*;
use crate::uaccess::copy_to_user;

pub fn blk_ioctl(fd: usize, req: usize, arg: usize) -> isize {
    let _ = fd;
    if !crate::drivers::virtio_blk::is_present() {
        return -19;
    }
    let sector_count: u64 = crate::drivers::virtio_blk::sector_count();
    match req {
        BLKGETSIZE => copy_to_user(arg, &sector_count.to_ne_bytes())
            .map(|_| 0)
            .unwrap_or(-14),
        BLKGETSIZE64 => {
            let Some(bytes) = sector_count.checked_mul(512) else {
                return -75;
            };
            copy_to_user(arg, &bytes.to_ne_bytes())
                .map(|_| 0)
                .unwrap_or(-14)
        },
        BLKBSZGET => {
            let bsz: u32 = 512;
            copy_to_user(arg, &bsz.to_ne_bytes())
                .map(|_| 0)
                .unwrap_or(-14)
        },
        BLKFLSBUF => {
            if crate::drivers::virtio_blk::flush_cache() {
                0
            } else {
                -5
            }
        },
        BLKROGET => {
            let ro = crate::drivers::virtio_blk::is_read_only() as u32;
            copy_to_user(arg, &ro.to_ne_bytes())
                .map(|_| 0)
                .unwrap_or(-14)
        },
        BLKROSET => -95,
        _ => -25,
    }
}
