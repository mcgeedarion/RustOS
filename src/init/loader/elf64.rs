//! 64-bit ELF loader.
//!
//! Parses an ELF64 executable and maps its PT_LOAD segments into a new
//! address space.  Called from `exec.rs`.

use crate::arch::{
    api::{PageFlags, Paging},
    Arch,
};
use crate::mm::mmap::{Vma, VmaKind, MAP_PRIVATE, PROT_EXEC, PROT_READ, PROT_WRITE};
use crate::proc::process::Process;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::mem;

// ELF machine types we accept
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

// ELF class / data / version constants
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EV_CURRENT: u8 = 1;

// e_type values
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;

// Program header types
const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PT_TLS: u32 = 7;

// Program header flags
const PF_X: u32 = 0x1;
const PF_W: u32 = 0x2;
const PF_R: u32 = 0x4;

/// Errors returned by the ELF loader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElfError {
    TooSmall,
    BadMagic,
    Not64Bit,
    WrongEndian,
    BadVersion,
    NotExecutableOrDyn,
    WrongArch,
    OverlappingSegments,
    MmapFailed,
    InterpNotFound,
    BadPhdrTable,
}

/// Minimal ELF64 file header (52 bytes we care about).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Elf64Ehdr {
    e_ident: [u8; 16],
    e_type: u16,
    e_machine: u16,
    e_version: u32,
    e_entry: u64,
    e_phoff: u64,
    e_shoff: u64,
    e_flags: u32,
    e_ehsize: u16,
    e_phentsize: u16,
    e_phnum: u16,
    e_shentsize: u16,
    e_shnum: u16,
    e_shstrndx: u16,
}

/// ELF64 program header.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Elf64Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

/// Result of a successful ELF load.
pub struct LoadedElf {
    /// Virtual address of the first instruction.
    pub entry: u64,
    /// Load bias applied to all PT_LOAD segments (0 for ET_EXEC).
    pub load_bias: u64,
    /// Virtual address of the program-header table in the loaded image.
    pub phdr_vaddr: u64,
    /// Number of program headers.
    pub phdr_count: u16,
    /// Path of the PT_INTERP interpreter, if present.
    pub interp_path: Option<alloc::string::String>,
    /// TLS template info (vaddr, filesz, memsz) if PT_TLS present.
    pub tls: Option<(u64, u64, u64)>,
}

/// Load an ELF64 image into `proc`'s address space.
///
/// `data` is the raw file bytes (already read into kernel memory).
/// `load_base` is the preferred base for `ET_DYN`; ignored for `ET_EXEC`.
pub fn load_elf64(proc: &mut Process, data: &[u8], load_base: u64) -> Result<LoadedElf, ElfError> {
    // ── header validation ──────────────────────────────────────────────────
    if data.len() < mem::size_of::<Elf64Ehdr>() {
        return Err(ElfError::TooSmall);
    }
    // A byte buffer need not meet the header's alignment.
    let ehdr = unsafe { data.as_ptr().cast::<Elf64Ehdr>().read_unaligned() };

    if &ehdr.e_ident[0..4] != b"\x7fELF" {
        return Err(ElfError::BadMagic);
    }
    if ehdr.e_ident[4] != ELFCLASS64 {
        return Err(ElfError::Not64Bit);
    }
    if ehdr.e_ident[5] != ELFDATA2LSB {
        return Err(ElfError::WrongEndian);
    }
    if ehdr.e_ident[6] != EV_CURRENT {
        return Err(ElfError::BadVersion);
    }
    if ehdr.e_type != ET_EXEC && ehdr.e_type != ET_DYN {
        return Err(ElfError::NotExecutableOrDyn);
    }

    // Accept only the architectures we support.
    match ehdr.e_machine {
        EM_X86_64 => {
            #[cfg(not(target_arch = "x86_64"))]
            return Err(ElfError::WrongArch);
        },
        EM_AARCH64 => {
            #[cfg(not(target_arch = "aarch64"))]
            return Err(ElfError::WrongArch);
        },
        _ => return Err(ElfError::WrongArch),
    }

    // ── program header table ───────────────────────────────────────────────
    let phentsize = ehdr.e_phentsize as usize;
    let phnum = ehdr.e_phnum as usize;
    let phoff = ehdr.e_phoff as usize;

    if phentsize < mem::size_of::<Elf64Phdr>() || phnum > 4096 {
        return Err(ElfError::BadPhdrTable);
    }
    let phdr_end = phoff
        .checked_add(phentsize.checked_mul(phnum).ok_or(ElfError::BadPhdrTable)?)
        .ok_or(ElfError::BadPhdrTable)?;
    if phdr_end > data.len() {
        return Err(ElfError::BadPhdrTable);
    }

    // ── compute load bias for ET_DYN ───────────────────────────────────────
    let bias: u64 = if ehdr.e_type == ET_DYN { load_base } else { 0 };

    // ── first pass: collect PT_LOAD / PT_INTERP / PT_TLS / PT_PHDR ────────
    let mut interp_path: Option<alloc::string::String> = None;
    let mut tls: Option<(u64, u64, u64)> = None;
    let mut phdr_vaddr: u64 = 0;

    let mut load_segments: Vec<Elf64Phdr> = Vec::new();

    for i in 0..phnum {
        let off = phoff + i * phentsize;
        // SAFETY: bounds checked above.
        let phdr = unsafe { data.as_ptr().add(off).cast::<Elf64Phdr>().read_unaligned() };

        match phdr.p_type {
            PT_LOAD => load_segments.push(phdr),
            PT_INTERP => {
                let start = phdr.p_offset as usize;
                let end = start.saturating_add(phdr.p_filesz as usize);
                if end > data.len() {
                    return Err(ElfError::InterpNotFound);
                }
                let bytes = &data[start..end];
                // strip trailing NUL
                let s = bytes
                    .iter()
                    .position(|&b| b == 0)
                    .map(|n| &bytes[..n])
                    .unwrap_or(bytes);
                interp_path = Some(alloc::string::String::from_utf8_lossy(s).into_owned());
            },
            PT_PHDR => {
                phdr_vaddr = phdr
                    .p_vaddr
                    .checked_add(bias)
                    .ok_or(ElfError::BadPhdrTable)?;
            },
            PT_TLS => {
                tls = Some((
                    phdr.p_vaddr
                        .checked_add(bias)
                        .ok_or(ElfError::BadPhdrTable)?,
                    phdr.p_filesz,
                    phdr.p_memsz,
                ));
            },
            _ => {},
        }
    }

    let entry = ehdr
        .e_entry
        .checked_add(bias)
        .ok_or(ElfError::BadPhdrTable)?;
    if !load_segments.iter().any(|seg| {
        seg.p_flags & PF_X != 0
            && seg
                .p_vaddr
                .checked_add(bias)
                .is_some_and(|start| entry >= start && entry - start < seg.p_memsz)
    }) {
        return Err(ElfError::NotExecutableOrDyn);
    }
    map_segments(proc, data, &load_segments, bias)?;

    Ok(LoadedElf {
        entry,
        load_bias: bias,
        phdr_vaddr,
        phdr_count: ehdr.e_phnum,
        interp_path,
        tls,
    })
}

/// Stage every page before changing the PCB, and undo every leaf/frame on
/// failure. Shared PT_LOAD boundary pages merge permissions, but never W+X.
fn map_segments(
    proc: &mut Process,
    data: &[u8],
    segments: &[Elf64Phdr],
    bias: u64,
) -> Result<(), ElfError> {
    const PAGE: usize = 4096;
    const MAX_PAGES: usize = 32768;
    let mut plan = BTreeMap::<usize, u32>::new();
    let mut ranges = Vec::new();
    for segment in segments {
        if segment.p_filesz > segment.p_memsz {
            return Err(ElfError::BadPhdrTable);
        }
        let start = segment
            .p_vaddr
            .checked_add(bias)
            .ok_or(ElfError::BadPhdrTable)? as usize;
        let end = start
            .checked_add(segment.p_memsz as usize)
            .ok_or(ElfError::BadPhdrTable)?;
        let file_end = segment
            .p_offset
            .checked_add(segment.p_filesz)
            .ok_or(ElfError::BadPhdrTable)?;
        if file_end > data.len() as u64 || start < PAGE || end > 0x0000_8000_0000_0000 {
            return Err(ElfError::BadPhdrTable);
        }
        if segment.p_align > 1
            && (!segment.p_align.is_power_of_two()
                || segment.p_vaddr % segment.p_align != segment.p_offset % segment.p_align)
        {
            return Err(ElfError::BadPhdrTable);
        }
        if start == end {
            continue;
        }
        if ranges.iter().any(|&(lo, hi)| start < hi && end > lo) {
            return Err(ElfError::OverlappingSegments);
        }
        ranges.push((start, end));
        let mut prot = 0;
        if segment.p_flags & PF_R != 0 {
            prot |= PROT_READ;
        }
        if segment.p_flags & PF_W != 0 {
            prot |= PROT_WRITE;
        }
        if segment.p_flags & PF_X != 0 {
            prot |= PROT_EXEC;
        }
        for va in (start & !(PAGE - 1)..end).step_by(PAGE) {
            if proc
                .vmas
                .iter()
                .any(|vma| va < vma.end && va + PAGE > vma.start)
            {
                return Err(ElfError::OverlappingSegments);
            }
            *plan.entry(va).or_insert(0) |= prot;
            if plan.len() > MAX_PAGES {
                return Err(ElfError::BadPhdrTable);
            }
        }
    }
    if plan.is_empty()
        || plan
            .values()
            .any(|prot| prot & (PROT_WRITE | PROT_EXEC) == (PROT_WRITE | PROT_EXEC))
    {
        return Err(ElfError::BadPhdrTable);
    }
    let fresh = proc.user_pagetable == 0;
    let root = if fresh {
        <Arch as Paging>::new_user_address_space().ok_or(ElfError::MmapFailed)?
    } else {
        proc.user_pagetable
    };
    let mut pages: Vec<(usize, usize, u32)> = Vec::new();
    let result = (|| -> Result<(), ElfError> {
        for (&va, &prot) in &plan {
            if <Arch as Paging>::virt_to_phys(root, va).is_some() {
                return Err(ElfError::OverlappingSegments);
            }
            let pa = crate::mm::pmm::alloc_page().ok_or(ElfError::MmapFailed)?;
            // The boot image loader uses the same identity-backed PMM frame
            // contract as proc::exec and mmap::anonymous.
            unsafe {
                core::ptr::write_bytes(pa as *mut u8, 0, PAGE);
            }
            pages.push((va, pa, prot));
        }
        for segment in segments {
            let mut position = 0usize;
            while position < segment.p_filesz as usize {
                let va = segment
                    .p_vaddr
                    .checked_add(bias)
                    .ok_or(ElfError::BadPhdrTable)? as usize
                    + position;
                let index = pages
                    .binary_search_by_key(&(va & !(PAGE - 1)), |page| page.0)
                    .map_err(|_| ElfError::BadPhdrTable)?;
                let offset = va & (PAGE - 1);
                let count = (PAGE - offset).min(segment.p_filesz as usize - position);
                let source = segment.p_offset as usize + position;
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        data[source..].as_ptr(),
                        (pages[index].1 + offset) as *mut u8,
                        count,
                    );
                }
                position += count;
            }
        }
        for &(va, pa, prot) in &pages {
            let mut flags = PageFlags::PRESENT | PageFlags::USER;
            if prot & PROT_WRITE != 0 {
                flags |= PageFlags::WRITE;
            }
            if prot & PROT_EXEC == 0 {
                flags |= PageFlags::NX;
            }
            if !<Arch as Paging>::map_page(root, va, pa, flags) {
                return Err(ElfError::MmapFailed);
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        for &(va, pa, _) in &pages {
            let _ = <Arch as Paging>::unmap_page(root, va);
            crate::mm::pmm::free_page(pa);
        }
        if fresh {
            <Arch as Paging>::free_page_table(root);
        }
        return Err(error);
    }
    proc.user_pagetable = root;
    for (va, _, prot) in pages {
        proc.vmas.push(Vma {
            start: va,
            end: va + PAGE,
            prot,
            flags: MAP_PRIVATE,
            kind: VmaKind::Anonymous,
            file_offset: 0,
            locked: false,
        });
    }
    proc.vmas.sort_unstable_by_key(|vma| vma.start);
    Ok(())
}
