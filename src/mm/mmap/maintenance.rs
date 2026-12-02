//! Range maintenance for mmap VMAs. All leaf ownership changes are serialized
//! with the address-space write lock and invalidate TLBs before freeing frames.
use super::mm_lock::with_mm_write;
use super::protection::prot_to_flags;
use super::{Vma, VmaKind, MAP_SHARED, PAGE};
use crate::arch::{api::Paging, Arch};
use crate::proc::scheduler;
use alloc::vec::Vec;

fn range(addr: usize, len: usize) -> Result<(usize, usize), isize> {
    if addr & (PAGE - 1) != 0 {
        return Err(-22);
    }
    let len = len.checked_add(PAGE - 1).ok_or(-22isize)? & !(PAGE - 1);
    let end = addr.checked_add(len).ok_or(-22isize)?;
    if end > crate::uaccess::USER_SPACE_END {
        return Err(-12);
    }
    Ok((len, end))
}

pub(super) fn covered(vmas: &[Vma], start: usize, end: usize) -> bool {
    let mut cursor = start;
    // Do not depend on callers having sorted the VMA list.
    while cursor < end {
        let Some(next) = vmas
            .iter()
            .filter(|v| v.start <= cursor && v.end > cursor)
            .map(|v| v.end)
            .max()
        else {
            return false;
        };
        cursor = next;
    }
    true
}

pub fn sys_mremap(
    old_addr: usize,
    old_size: usize,
    new_size: usize,
    flags: i32,
    new_addr: usize,
) -> isize {
    const MAYMOVE: i32 = 1;
    const FIXED: i32 = 2;
    if old_size == 0
        || new_size == 0
        || flags & !(MAYMOVE | FIXED) != 0
        || flags & FIXED != 0 && flags & MAYMOVE == 0
    {
        return -22;
    }
    let (old_len, old_end) = match range(old_addr, old_size) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let new_len = match range(0, new_size) {
        Ok((n, _)) => n,
        Err(e) => return e,
    };
    if flags & FIXED != 0 {
        let (_, end) = match range(new_addr, new_len) {
            Ok(r) => r,
            Err(e) => return e,
        };
        if new_addr == 0 || new_addr < old_end && end > old_addr {
            return -22;
        }
    }
    let pid = scheduler::current_pid();
    with_mm_write(pid, |p| {
        // A single VMA is the unit whose backing can be extended. Crossing a
        // protection/backing boundary is not a valid homogeneous remap.
        let Some(index) = p
            .vmas
            .iter()
            .position(|v| v.start == old_addr && v.end == old_end)
        else {
            return -14;
        };
        let old = p.vmas[index].clone();
        let extra = new_len.saturating_sub(old_len);
        let used = p.vmas.iter().map(|v| v.end - v.start).sum();
        if p.rlimits.exceeds_as(used, extra) {
            return -12;
        }
        if old.locked
            && !p.caps.has(crate::security::Cap::IpcLock)
            && p.locked_bytes.saturating_add(extra as u64)
                > p.rlimits.get(crate::proc::rlimit::RLIMIT_MEMLOCK).0
        {
            return -11;
        }
        if extra != 0 && matches!(old.kind, VmaKind::PhysMap(_) | VmaKind::Shared(_, _)) {
            return -12;
        }
        let in_place_end = old_addr
            .checked_add(new_len)
            .filter(|e| *e <= crate::uaccess::USER_SPACE_END);
        let fits = in_place_end
            .map(|end| {
                p.vmas
                    .iter()
                    .enumerate()
                    .all(|(i, v)| i == index || v.start >= end || v.end <= old_addr)
            })
            .unwrap_or(false);
        let destination = if flags & FIXED != 0 {
            new_addr
        } else if fits {
            old_addr
        } else if flags & MAYMOVE == 0 {
            return -12;
        } else {
            let mut next = p.next_va.max(PAGE);
            loop {
                let end = match next.checked_add(new_len) {
                    Some(e) if e <= crate::uaccess::USER_SPACE_END => e,
                    _ => return -12,
                };
                match p
                    .vmas
                    .iter()
                    .filter(|v| v.start < end && v.end > next)
                    .map(|v| v.end)
                    .max()
                {
                    Some(e) => next = e,
                    None => break next,
                }
            }
        };
        if destination == old_addr && new_len <= old_len {
            if new_len < old_len {
                super::mapping::remove_vma_inner(p, old_addr + new_len, old_end);
            }
            return old_addr as isize;
        }
        if flags & FIXED != 0 {
            super::mapping::remove_vma_inner(p, destination, destination + new_len);
        }

        let mut installed = Vec::new();
        let mut allocated = Vec::new();
        let mut error = 0;
        for offset in (0..new_len).step_by(PAGE) {
            let target = destination + offset;
            if offset < old_len {
                if destination == old_addr {
                    continue;
                }
                let source = old_addr + offset;
                let pte = <Arch as Paging>::read_pte(p.user_pagetable, source);
                let Some(pa) = <Arch as Paging>::virt_to_phys(p.user_pagetable, source) else {
                    // Swapped pages must not be silently discarded by remap.
                    if pte != 0 {
                        error = -11;
                        break;
                    }
                    continue;
                };
                if !<Arch as Paging>::map_page(
                    p.user_pagetable,
                    target,
                    pa & !(PAGE - 1),
                    prot_to_flags(old.prot),
                ) {
                    error = -12;
                    break;
                }
                installed.push(target);
                if !<Arch as Paging>::set_pte(p.user_pagetable, target, pte) {
                    error = -12;
                    break;
                }
            } else if matches!(
                old.kind,
                VmaKind::Anonymous | VmaKind::Heap | VmaKind::Stack
            ) {
                let Some(pa) = crate::mm::pmm::alloc_page() else {
                    error = -12;
                    break;
                };
                unsafe {
                    core::ptr::write_bytes(pa as *mut u8, 0, PAGE);
                }
                allocated.push(pa);
                if !<Arch as Paging>::map_page(
                    p.user_pagetable,
                    target,
                    pa,
                    prot_to_flags(old.prot),
                ) {
                    error = -12;
                    break;
                }
                installed.push(target);
            }
        }
        if error != 0 {
            for va in installed {
                <Arch as Paging>::unmap_page(p.user_pagetable, va);
            }
            crate::smp::ipi::tlb_shootdown(destination as u64, (destination + new_len) as u64, 0);
            for pa in allocated {
                crate::mm::pmm::free_page(pa);
            }
            return error;
        }
        if destination != old_addr {
            // The reference to each old frame transfers to its new leaf.
            for va in (old_addr..old_end).step_by(PAGE) {
                if va - old_addr >= new_len {
                    if let Some(pa) = <Arch as Paging>::unmap_page(p.user_pagetable, va) {
                        if !matches!(old.kind, VmaKind::PhysMap(_) | VmaKind::Shared(_, _)) {
                            allocated.push(pa);
                        }
                    }
                } else {
                    <Arch as Paging>::unmap_page(p.user_pagetable, va);
                }
            }
            crate::smp::ipi::tlb_shootdown(old_addr as u64, old_end as u64, 0);
            // Only discarded tail frames are freed, not the newly allocated extension.
            if new_len < old_len {
                for pa in allocated {
                    crate::mm::pmm::free_page(pa);
                }
            }
        }
        p.vmas
            .retain(|v| !(v.start == old_addr && v.end == old_end));
        let mut moved = old;
        moved.start = destination;
        moved.end = destination + new_len;
        if moved.locked {
            p.locked_bytes = p
                .locked_bytes
                .saturating_sub(old_len as u64)
                .saturating_add(new_len as u64);
        }
        p.vmas.push(moved);
        p.vmas.sort_by_key(|v| v.start);
        p.next_va = p.next_va.max(destination + new_len);
        destination as isize
    })
    .unwrap_or(-3)
}

pub fn sys_madvise(addr: usize, length: usize, advice: i32) -> isize {
    let (_, end) = match range(addr, length) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if length == 0 {
        return 0;
    }
    // Access-pattern advice is advisory, not a residency guarantee.
    if !matches!(advice, 0 | 1 | 2 | 3 | 4 | 8) {
        return -22;
    }
    let pid = scheduler::current_pid();
    if !scheduler::with_proc(pid, |p| covered(&p.vmas, addr, end)).unwrap_or(false) {
        return -12;
    }
    if advice <= 2 {
        return 0;
    }
    if advice == 3 {
        for va in (addr..end).step_by(PAGE) {
            let present = scheduler::with_proc(pid, |p| {
                <Arch as Paging>::virt_to_phys(p.user_pagetable, va).is_some()
            })
            .unwrap_or(false);
            if !present && !crate::mm::page_fault::handle_demand_fault(va) {
                return -12;
            }
        }
        return 0;
    }
    with_mm_write(pid, |p| {
        let affected: Vec<_> = p
            .vmas
            .iter()
            .filter(|v| v.start < end && v.end > addr)
            .cloned()
            .collect();
        if affected.iter().any(|v| {
            v.locked
                || !matches!(v.kind, VmaKind::Anonymous | VmaKind::Heap | VmaKind::Stack)
                || v.flags & MAP_SHARED != 0
        }) {
            return -22;
        }
        let mut frames = Vec::new();
        for va in (addr..end).step_by(PAGE) {
            if let Some(pa) = <Arch as Paging>::unmap_page(p.user_pagetable, va) {
                frames.push(pa);
            }
        }
        crate::smp::ipi::tlb_shootdown(addr as u64, end as u64, 0);
        for pa in frames {
            crate::mm::pmm::free_page(pa);
        }
        0
    })
    .unwrap_or(-3)
}

pub fn sys_msync(addr: usize, length: usize, flags: i32) -> isize {
    const ASYNC: i32 = 1;
    const INVALIDATE: i32 = 2;
    const SYNC: i32 = 4;
    if flags & !(ASYNC | INVALIDATE | SYNC) != 0 || flags & ASYNC != 0 && flags & SYNC != 0 {
        return -22;
    }
    let (_, end) = match range(addr, length) {
        Ok(r) => r,
        Err(e) => return e,
    };
    if length == 0 {
        return 0;
    }
    let pid = scheduler::current_pid();
    let Some(vmas) = scheduler::with_proc(pid, |p| p.vmas.clone()) else {
        return -3;
    };
    if !covered(&vmas, addr, end) {
        return -12;
    }
    for vma in vmas.iter().filter(|v| v.start < end && v.end > addr) {
        if flags & INVALIDATE != 0 && vma.locked {
            return -16;
        }
        if vma.flags & MAP_SHARED == 0 {
            continue;
        }
        let VmaKind::FileBacked(fd, file_offset) = vma.kind else {
            continue;
        };
        let backing = crate::fs::process_fd::proc_fd_backing(pid, fd);
        if backing < 0 {
            return backing;
        }
        for va in (addr.max(vma.start)..end.min(vma.end)).step_by(PAGE) {
            // Copy under the MM lock; no filesystem I/O is performed while
            // holding a PCB or page-table lock.
            let data = with_mm_write(pid, |p| {
                <Arch as Paging>::virt_to_phys(p.user_pagetable, va).map(|pa| {
                    let mut data = alloc::vec![0u8; PAGE];
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            (pa & !(PAGE - 1)) as *const u8,
                            data.as_mut_ptr(),
                            PAGE,
                        );
                    }
                    data
                })
            })
            .flatten();
            let Some(data) = data else {
                continue;
            };
            let Some(offset) = file_offset
                .checked_add((va - vma.start) as u64)
                .filter(|o| *o <= i64::MAX as u64)
            else {
                return -75;
            };
            let size = crate::fs::vfs::file_size(backing as usize).unwrap_or(0);
            let count = PAGE.min(size.saturating_sub(offset as usize));
            if count == 0 {
                continue;
            }
            let result =
                crate::fs::vfs::pwrite_buf(backing as usize, &data[..count], offset as i64);
            if result < 0 {
                return result;
            }
            if result as usize != count {
                return -5;
            }
        }
        // Synchronous completion is permitted even for MS_ASYNC.
        let result = crate::fs::vfs::fsync(backing as usize);
        if result < 0 {
            return result;
        }
    }
    0
}
