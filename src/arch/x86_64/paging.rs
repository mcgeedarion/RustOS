//! x86-64 4-level page table management.
//!
//! Layout: PML4 (L4) → PDPT (L3) → PD (L2) → PT (L1) → page frame.
//! All tables are 4096 bytes, containing 512 8-byte entries.
//!
//! VA bit decomposition (canonical 48-bit):
//!   [47:39] PML4 index   (9 bits)
//!   [38:30] PDPT index   (9 bits)
//!   [29:21] PD   index   (9 bits)
//!   [20:12] PT   index   (9 bits)
//!   [11:0]  page offset  (12 bits)
//!
//! PTE flag bits used here:
//!   bit  0  Present
//!   bit  1  Writable
//!   bit  2  User
//!   bit  9  SOFTWARE: Copy-on-Write marker (never set by hardware)
//!   bit 63  No-Execute
//!
//! All physical addresses are identity-mapped (PA == VA) in the kernel.
//! CR3 holds the PA of the current PML4.
//!
//! ## Constants
//!
//! All magic numbers (page size, PTE address mask, table entry count) are
//! imported from [`crate::arch::x86_64::mem_layout::page`].

use super::mem_layout::page as P;

// (pub so loader/elf64.rs and other consumers can reference them)

pub const PTE_PRESENT: u64 = 1 << 0;
pub const PTE_WRITABLE: u64 = 1 << 1;
pub const PTE_USER: u64 = 1 << 2;
pub const PTE_PS: u64 = 1 << 7; // 2 MiB (PD) / 1 GiB (PDPT) huge page
pub const PTE_COW: u64 = 1 << 9; // software-defined CoW marker
pub const PTE_NX: u64 = 1 << 63; // No-Execute (IA32_EFER.NXE must be set)

// Internal shorthands.
const PRESENT: u64 = PTE_PRESENT;
const WRITABLE: u64 = PTE_WRITABLE;
const USER: u64 = PTE_USER;
const COW_BIT: u64 = PTE_COW;

const HUGE_2M: usize = 2 * 1024 * 1024;
const HUGE_1G: usize = 1024 * 1024 * 1024;
const HUGE_2M_MASK: u64 = 0x000F_FFFF_FFE0_0000;
const HUGE_1G_MASK: u64 = 0x000F_FFFF_C000_0000;

/// PTE physical address mask — bits [51:12].
/// Canonical single definition lives in `mem_layout::page::PTE_ADDR_MASK`.
const ADDR_MASK: u64 = P::PTE_ADDR_MASK;

static KERNEL_CR3: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static DIRECT_MAP_ACTIVE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[inline]
fn table_virt(table_pa: usize) -> usize {
    if DIRECT_MAP_ACTIVE.load(core::sync::atomic::Ordering::Acquire) {
        super::mem_layout::higher_half::phys_to_virt(table_pa as u64)
    } else {
        table_pa
    }
}

/// Read the current CR3 (physical address of the active PML4).
#[inline]
pub fn current_cr3() -> usize {
    let cr3: usize;
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nostack, nomem));
    }
    cr3 & !(P::SIZE - 1) // mask off PCID / flags in bits 11:0
}

/// Kernel CR3 — the writable kernel-owned PML4 installed by
/// `init_kernel_page_tables()` (or current CR3 if called before init).
pub fn kernel_cr3() -> usize {
    let cached = KERNEL_CR3.load(core::sync::atomic::Ordering::Acquire);
    if cached != 0 {
        return cached;
    }
    current_cr3()
}

/// Load a new PML4 into CR3.
#[inline]
pub fn load_cr3(cr3: usize) {
    unsafe {
        core::arch::asm!("mov cr3, {}", in(reg) cr3, options(nostack));
    }
}

/// Invalidate the TLB entry for one virtual address.
#[inline]
pub fn invlpg(va: usize) {
    unsafe {
        core::arch::asm!("invlpg [{v}]", v = in(reg) va, options(nostack));
    }
}

/// Flush this CPU's non-global translations, preserving the active root.
pub fn flush_tlb_local() {
    load_cr3(current_cr3());
}

/// Compute the upper bound (exclusive) of the physical span to direct-map.
fn direct_map_end(boot_info: &crate::init::boot_info::BootInfo) -> usize {
    let mut max_pa: u64 = 4u64 * 1024 * 1024 * 1024; // cover low RAM + LAPIC/IOAPIC/PCI MMIO
    let map = boot_info.efi_memory_map;
    if map.ptr != 0 && map.desc_size >= 32 {
        let mut off = 0usize;
        while off + map.desc_size <= map.size {
            let desc = unsafe {
                core::slice::from_raw_parts((map.ptr + off) as *const u8, map.desc_size)
            };
            let phys = u64::from_le_bytes(desc[8..16].try_into().unwrap());
            let npages = u64::from_le_bytes(desc[24..32].try_into().unwrap());
            if let Some(bytes) = npages.checked_mul(P::SIZE as u64) {
                if let Some(end) = phys.checked_add(bytes) {
                    if end > max_pa {
                        max_pa = end;
                    }
                }
            }
            off += map.desc_size;
        }
    }
    if boot_info.framebuffer.base != 0 {
        if let Some(fb_end) =
            (boot_info.framebuffer.base as u64).checked_add(boot_info.framebuffer.size as u64)
        {
            if fb_end > max_pa {
                max_pa = fb_end;
            }
        }
    }
    let gib = HUGE_1G as u64;
    let rounded = max_pa.saturating_add(gib - 1) & !(gib - 1);
    rounded.min(crate::mm::pmm::MAX_PA as u64) as usize
}

/// Map one supervisor-only 2 MiB leaf (`U=0`) into `cr3`.
unsafe fn map_2m_supervisor(cr3: usize, va: usize, pa: usize) {
    let pml4_idx = (va >> 39) & 0x1FF;
    let pdpt_idx = (va >> 30) & 0x1FF;
    let pd_idx = (va >> 21) & 0x1FF;

    let pml4e = pte_ptr(cr3, pml4_idx);
    if *pml4e & PRESENT == 0 {
        let t = alloc_table();
        *pml4e = t as u64 | PRESENT | WRITABLE;
    }
    let pdpt = (*pml4e & ADDR_MASK) as usize;

    let pdpte = pte_ptr(pdpt, pdpt_idx);
    if *pdpte & PRESENT == 0 {
        let t = alloc_table();
        *pdpte = t as u64 | PRESENT | WRITABLE;
    }
    let pd = (*pdpte & ADDR_MASK) as usize;

    let pde = pte_ptr(pd, pd_idx);
    *pde = (pa as u64 & HUGE_2M_MASK) | PRESENT | WRITABLE | PTE_PS;
}

/// Map `[start_pa, end_pa)` rounded to 2 MiB boundaries into `user_cr3` as
/// supervisor-only identity entries so the UEFI-loaded kernel image stays
/// mapped across `mov cr3, user_cr3`.
pub fn map_kernel_image_into(user_cr3: usize, start_pa: usize, end_pa: usize) {
    if user_cr3 == 0 || start_pa >= end_pa {
        return;
    }
    let aligned_start = start_pa & !(HUGE_2M - 1);
    let aligned_end = end_pa
        .checked_add(HUGE_2M - 1)
        .map_or(usize::MAX & !(HUGE_2M - 1), |v| v & !(HUGE_2M - 1));
    let mut pa = aligned_start;
    while pa < aligned_end {
        unsafe {
            map_2m_supervisor(user_cr3, pa, pa);
        }
        pa += HUGE_2M;
    }
}

/// Replace UEFI's read-only page tables with a writable kernel-owned PML4
/// containing both an identity map (`VA == PA`) and a higher-half direct map
/// (`VA == PHYS_OFFSET + PA`) over all physical RAM and low MMIO.
pub fn init_kernel_page_tables(boot_info: &crate::init::boot_info::BootInfo) {
    if DIRECT_MAP_ACTIVE.load(core::sync::atomic::Ordering::Acquire) {
        return;
    }

    // Ensure IA32_EFER.NXE (bit 11) is enabled when supported by the CPU so
    // PTE_NX mappings never trigger reserved-bit #PF faults.
    unsafe {
        let ext = core::arch::x86_64::__cpuid(0x8000_0001);
        if ext.edx & (1 << 20) != 0 {
            let efer = super::cpu::rdmsr(super::cpu::MSR_EFER);
            if efer & (1 << 11) == 0 {
                super::cpu::wrmsr(super::cpu::MSR_EFER, efer | (1 << 11));
            }
        }
    }

    let mapped_end = direct_map_end(boot_info);
    let new_pml4 = alloc_table();
    let phys_offset = super::mem_layout::higher_half::PHYS_OFFSET;

    let mut pa = 0usize;
    while pa < mapped_end {
        unsafe {
            map_2m_supervisor(new_pml4, pa, pa);
            map_2m_supervisor(new_pml4, phys_offset + pa, pa);
        }
        pa += HUGE_2M;
    }

    load_cr3(new_pml4);
    KERNEL_CR3.store(new_pml4, core::sync::atomic::Ordering::Release);
    DIRECT_MAP_ACTIVE.store(true, core::sync::atomic::Ordering::Release);

    crate::serial_println!(
        "paging: kernel PML4={:#x} direct-map=0..{:#x} (2 MiB pages)",
        new_pml4,
        mapped_end
    );
}

/// Find an existing 4 KiB leaf, rejecting huge pages instead of interpreting
/// their mapped frame as an intermediate page table.
unsafe fn existing_leaf(root: usize, va: usize) -> Option<*mut u64> {
    if root == 0 { return None; }
    let mut table = root;
    for shift in [39, 30, 21] {
        let entry = core::ptr::read_volatile(pte_ptr(table, (va >> shift) & 511));
        if entry & PRESENT == 0 || entry & PTE_PS != 0 { return None; }
        table = (entry & ADDR_MASK) as usize;
    }
    Some(pte_ptr(table, (va >> 12) & 511))
}

pub fn read_pte(root: usize, va: usize) -> usize {
    unsafe { existing_leaf(root, va).map_or(0, |p| core::ptr::read_volatile(p) as usize) }
}

pub fn set_pte(root: usize, va: usize, entry: usize) -> bool {
    unsafe {
        let Some(p) = existing_leaf(root, va) else { return false; };
        core::ptr::write_volatile(p, entry as u64);
        invlpg(va);
        true
    }
}

pub fn clear_accessed(root: usize, va: usize) {
    unsafe {
        if let Some(p) = existing_leaf(root, va) {
            // The hardware may concurrently set A/D; atomic RMW preserves D.
            (&*(p as *const core::sync::atomic::AtomicU64))
                .fetch_and(!(1 << 5), core::sync::atomic::Ordering::AcqRel);
            invlpg(va);
        }
    }
}

/// Allocate a zeroed page-table page from the PMM. Returns PA.
fn alloc_table() -> usize {
    let pa = crate::mm::pmm::alloc_page().expect("pmm: out of pages for page table");
    unsafe {
        core::ptr::write_bytes(table_virt(pa) as *mut u8, 0, P::SIZE);
    }
    pa
}

/// Index into a page-table level: `table_virt(table_pa)` + 8-byte entry at `idx`.
#[inline]
unsafe fn pte_ptr(table_pa: usize, idx: usize) -> *mut u64 {
    (table_virt(table_pa) + idx * 8) as *mut u64
}

/// Split a 2 MiB PD leaf into a 4 KiB PT while preserving existing flags.
unsafe fn split_2m_leaf(pde: *mut u64, is_user: bool) -> usize {
    let entry = *pde;
    let base_pa = entry & HUGE_2M_MASK;
    let leaf_flags = entry & !HUGE_2M_MASK & !PTE_PS;
    let pt = alloc_table();
    for i in 0..P::TABLE_ENTRIES {
        *pte_ptr(pt, i) = (base_pa + (i * P::SIZE) as u64) | leaf_flags;
    }
    let dir_flags = PRESENT | WRITABLE | (entry & USER) | if is_user { USER } else { 0 };
    *pde = pt as u64 | dir_flags;
    pt
}

/// Split a 1 GiB PDPT leaf into 512 × 2 MiB PDEs while preserving existing flags.
unsafe fn split_1g_leaf(pdpte: *mut u64, is_user: bool) -> usize {
    let entry = *pdpte;
    let base_pa = entry & HUGE_1G_MASK;
    let leaf_flags = (entry & !HUGE_1G_MASK) | PTE_PS;
    let pd = alloc_table();
    for i in 0..P::TABLE_ENTRIES {
        *pte_ptr(pd, i) = (base_pa + (i * HUGE_2M) as u64) | leaf_flags;
    }
    let dir_flags = PRESENT | WRITABLE | (entry & USER) | if is_user { USER } else { 0 };
    *pdpte = pd as u64 | dir_flags;
    pd
}

/// Walk the 4-level page table for `va` under `cr3`, creating missing
/// intermediate tables and splitting huge-page leaves as needed.
/// Returns a mutable pointer to the 4 KiB leaf PTE.
unsafe fn walk_mut(cr3: usize, va: usize, is_user: bool) -> *mut u64 {
    let pml4_idx = (va >> 39) & 0x1FF;
    let pdpt_idx = (va >> 30) & 0x1FF;
    let pd_idx = (va >> 21) & 0x1FF;
    let pt_idx = (va >> P::SHIFT) & 0x1FF;
    let dir_user = if is_user { USER } else { 0 };

    let pml4e = pte_ptr(cr3, pml4_idx);
    if *pml4e & PRESENT == 0 {
        let t = alloc_table();
        *pml4e = t as u64 | PRESENT | WRITABLE | dir_user;
    } else if is_user && (*pml4e & USER == 0) {
        *pml4e |= USER;
    }
    let pdpt = (*pml4e & ADDR_MASK) as usize;

    let pdpte = pte_ptr(pdpt, pdpt_idx);
    if *pdpte & PRESENT == 0 {
        let t = alloc_table();
        *pdpte = t as u64 | PRESENT | WRITABLE | dir_user;
    } else if *pdpte & PTE_PS != 0 {
        let _ = split_1g_leaf(pdpte, is_user);
    } else if is_user && (*pdpte & USER == 0) {
        *pdpte |= USER;
    }
    let pd = (*pdpte & ADDR_MASK) as usize;

    let pde = pte_ptr(pd, pd_idx);
    if *pde & PRESENT == 0 {
        let t = alloc_table();
        *pde = t as u64 | PRESENT | WRITABLE | dir_user;
    } else if *pde & PTE_PS != 0 {
        let _ = split_2m_leaf(pde, is_user);
    } else if is_user && (*pde & USER == 0) {
        *pde |= USER;
    }
    let pt = (*pde & ADDR_MASK) as usize;

    pte_ptr(pt, pt_idx)
}

/// Walk read-only for a 4 KiB leaf; returns `None` if any level is absent or
/// terminates in a huge-page leaf.
unsafe fn walk_ro(cr3: usize, va: usize) -> Option<*mut u64> {
    let pml4_idx = (va >> 39) & 0x1FF;
    let pdpt_idx = (va >> 30) & 0x1FF;
    let pd_idx = (va >> 21) & 0x1FF;
    let pt_idx = (va >> P::SHIFT) & 0x1FF;

    let pml4e = pte_ptr(cr3, pml4_idx);
    if *pml4e & PRESENT == 0 {
        return None;
    }
    let pdpt = (*pml4e & ADDR_MASK) as usize;

    let pdpte = pte_ptr(pdpt, pdpt_idx);
    if *pdpte & PRESENT == 0 || *pdpte & PTE_PS != 0 {
        return None;
    }
    let pd = (*pdpte & ADDR_MASK) as usize;

    let pde = pte_ptr(pd, pd_idx);
    if *pde & PRESENT == 0 || *pde & PTE_PS != 0 {
        return None;
    }
    let pt = (*pde & ADDR_MASK) as usize;

    Some(pte_ptr(pt, pt_idx))
}

/// Map `va` → `pa` under `cr3` with the given PTE `flags`.
/// Creates any missing intermediate tables and splits huge-page leaves if
/// needed. Passing flags without `PTE_PRESENT` installs a non-present leaf.
pub fn map_page(cr3: usize, va: usize, pa: usize, flags: u64) {
    unsafe {
        let is_user = (flags & USER) != 0;
        let pte = walk_mut(cr3, va, is_user);
        if flags & PRESENT != 0 {
            *pte = (pa as u64 & ADDR_MASK) | (flags & !ADDR_MASK) | PRESENT;
        } else {
            *pte = 0;
        }
        if cr3 == current_cr3() {
            invlpg(va);
        }
    }
}

/// Remove the mapping for `va` in the CURRENT address space.
/// Returns the physical address that was mapped, or `None`.
pub fn unmap_page(va: usize) -> Option<usize> {
    let cr3 = current_cr3();
    unsafe {
        let pte = walk_ro(cr3, va)?;
        if *pte & PRESENT == 0 {
            return None;
        }
        let pa = (*pte & ADDR_MASK) as usize;
        *pte = 0;
        invlpg(va);
        Some(pa)
    }
}

/// Return the physical address mapped at `va` in `cr3`, or `None`.
pub fn virt_to_phys(cr3: usize, va: usize) -> Option<usize> {
    unsafe {
        let pml4_idx = (va >> 39) & 0x1FF;
        let pdpt_idx = (va >> 30) & 0x1FF;
        let pd_idx = (va >> 21) & 0x1FF;
        let pt_idx = (va >> P::SHIFT) & 0x1FF;

        let pml4e = *pte_ptr(cr3, pml4_idx);
        if pml4e & PRESENT == 0 {
            return None;
        }
        let pdpt = (pml4e & ADDR_MASK) as usize;

        let pdpte = *pte_ptr(pdpt, pdpt_idx);
        if pdpte & PRESENT == 0 {
            return None;
        }
        if pdpte & PTE_PS != 0 {
            return Some(((pdpte & HUGE_1G_MASK) as usize) + (va & (HUGE_1G - 1)));
        }
        let pd = (pdpte & ADDR_MASK) as usize;

        let pde = *pte_ptr(pd, pd_idx);
        if pde & PRESENT == 0 {
            return None;
        }
        if pde & PTE_PS != 0 {
            return Some(((pde & HUGE_2M_MASK) as usize) + (va & (HUGE_2M - 1)));
        }
        let pt = (pde & ADDR_MASK) as usize;

        let pte = *pte_ptr(pt, pt_idx);
        if pte & PRESENT == 0 {
            return None;
        }
        Some(((pte & ADDR_MASK) as usize) + (va & (P::SIZE - 1)))
    }
}

/// Clone the parent's PML4 for a CoW fork.
///
/// For every leaf PTE in the parent that is Present:
///   - If Writable: clear Writable, set COW_BIT in both parent and child.
///   - Copy the (now read-only) PTE into the child's page tables.
///
/// The child gets its own PML4/PDPT/PD/PT tables (new pages for each level),
/// but the physical *leaf* pages are shared until a write fault occurs.
///
/// Returns the physical address of the new child PML4 (child CR3).
pub fn clone_pml4_cow(parent_cr3: usize) -> usize {
    let child_cr3 = alloc_table();
    let entries = P::TABLE_ENTRIES;

    unsafe {
        for pml4i in 0..entries {
            let parent_pml4e = pte_ptr(parent_cr3, pml4i);
            if *parent_pml4e & PRESENT == 0 {
                continue;
            }

            let child_pdpt = alloc_table();
            let child_pml4e = pte_ptr(child_cr3, pml4i);
            *child_pml4e = child_pdpt as u64 | PRESENT | WRITABLE | USER;

            let parent_pdpt = (*parent_pml4e & ADDR_MASK) as usize;
            for pdpti in 0..entries {
                let parent_pdpte = pte_ptr(parent_pdpt, pdpti);
                if *parent_pdpte & PRESENT == 0 {
                    continue;
                }

                let child_pd = alloc_table();
                let child_pdpte = pte_ptr(child_pdpt, pdpti);
                *child_pdpte = child_pd as u64 | PRESENT | WRITABLE | USER;

                let parent_pd = (*parent_pdpte & ADDR_MASK) as usize;
                for pdi in 0..entries {
                    let parent_pde = pte_ptr(parent_pd, pdi);
                    if *parent_pde & PRESENT == 0 {
                        continue;
                    }

                    let child_pt = alloc_table();
                    let child_pde = pte_ptr(child_pd, pdi);
                    *child_pde = child_pt as u64 | PRESENT | WRITABLE | USER;

                    let parent_pt = (*parent_pde & ADDR_MASK) as usize;
                    for pti in 0..entries {
                        let parent_pte = pte_ptr(parent_pt, pti);
                        if *parent_pte & PRESENT == 0 {
                            continue;
                        }

                        let mut entry = *parent_pte;
                        if entry & WRITABLE != 0 {
                            entry = (entry & !WRITABLE) | COW_BIT;
                            *parent_pte = entry;
                            let va =
                                (pml4i << 39) | (pdpti << 30) | (pdi << 21) | (pti << P::SHIFT);
                            invlpg(va);
                        }
                        let child_pte = pte_ptr(child_pt, pti);
                        *child_pte = entry;
                    }
                }
            }
        }
    }
    child_cr3
}


/// Free intermediate page-table pages in a user address space. Leaf frames are
/// the process owner's responsibility and must be released before this call.
/// Kernel-half PML4 entries are shared with the kernel and are never traversed.
pub fn free_user_page_table(cr3: usize) {
    unsafe fn free_level(table_pa: usize, level: usize) {
        for index in 0..P::TABLE_ENTRIES {
            let entry = *pte_ptr(table_pa, index);
            if entry & PRESENT == 0 {
                continue;
            }
            // The current user mapper uses 4 KiB pages. Do not descend into a
            // huge-page leaf if one was installed by another subsystem.
            if level < 3 && entry & (1 << 7) == 0 {
                let child_pa = (entry & ADDR_MASK) as usize;
                free_level(child_pa, level + 1);
            }
        }
        crate::mm::pmm::free_page(table_pa);
    }

    unsafe {
        for index in 0..256 {
            let entry = *pte_ptr(cr3, index);
            if entry & PRESENT != 0 {
                let child = (entry & ADDR_MASK) as usize;
                free_level(child, 1);
            }
        }
    }
    crate::mm::pmm::free_page(cr3);
}
