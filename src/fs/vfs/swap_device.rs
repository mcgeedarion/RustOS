//! Single-device VirtIO swap backend. Activation validates an existing Linux
//! swap header; it never formats a device or writes a magic value over it.
use crate::mm::swap::{SwapOps, MAX_SLOTS};

const PAGE: usize = 4096;
const DEVICE: u64 = 0x5255_5354_5357_0000;

fn valid_name(name: &[u8]) -> Result<(), isize> {
    match core::str::from_utf8(name).map_err(|_| -22isize)? {
        "/dev/vda" | "blk:0" | "blk:virtio0" => Ok(()),
        _ => Err(-19),
    }
}

pub(crate) fn header_slots(header: &[u8], capacity_sectors: u64) -> Result<u32, isize> {
    if header.len() != PAGE || &header[PAGE - 10..] != b"SWAPSPACE2" {
        return Err(-22);
    }
    let word = |offset: usize| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
    if word(1024) != 1 || word(1032) != 0 {
        return Err(-95);
    }
    let slots = word(1028).checked_add(1).ok_or(-22isize)?;
    if slots < 2 || slots > MAX_SLOTS || slots as u64 > capacity_sectors / 8 {
        return Err(-22);
    }
    Ok(slots)
}

unsafe fn read_page(device: u64, offset: u64, buf: *mut u8) -> isize {
    if device != DEVICE || buf.is_null() || offset % PAGE as u64 != 0 {
        return -22;
    }
    let Some(end) = offset.checked_add(PAGE as u64) else {
        return -22;
    };
    if end / 512 > crate::block::virtio_blk::sector_count() {
        return -22;
    }
    let data = unsafe { core::slice::from_raw_parts_mut(buf, PAGE) };
    if crate::drivers::virtio_blk::read_sectors(offset / 512, 8, data) {
        0
    } else {
        -5
    }
}

unsafe fn write_page(device: u64, offset: u64, buf: *const u8) -> isize {
    if device != DEVICE || buf.is_null() || offset < PAGE as u64 || offset % PAGE as u64 != 0 {
        return -22;
    }
    let Some(end) = offset.checked_add(PAGE as u64) else {
        return -22;
    };
    if end / 512 > crate::block::virtio_blk::sector_count() {
        return -22;
    }
    if crate::block::virtio_blk::is_read_only() {
        return -30;
    }
    let data = unsafe { core::slice::from_raw_parts(buf, PAGE) };
    if crate::drivers::virtio_blk::write_sectors(offset / 512, 8, data) {
        0
    } else {
        -5
    }
}

pub fn open_swap_device(name: &[u8]) -> Result<(SwapOps, u32), isize> {
    valid_name(name)?;
    if !crate::block::virtio_blk::is_present() {
        return Err(-19);
    }
    if crate::block::virtio_blk::is_read_only() {
        return Err(-30);
    }
    let mut header = alloc::vec![0u8; PAGE];
    let rc = unsafe { read_page(DEVICE, 0, header.as_mut_ptr()) };
    if rc < 0 {
        return Err(rc);
    }
    let slots = header_slots(&header, crate::block::virtio_blk::sector_count())?;
    Ok((
        SwapOps {
            read_page,
            write_page,
            dev_priv: DEVICE,
        },
        slots,
    ))
}

pub fn find_swap_device(name: &[u8]) -> Result<u8, isize> {
    valid_name(name)?;
    crate::mm::swap::device_index_for(DEVICE).ok_or(-22)
}
