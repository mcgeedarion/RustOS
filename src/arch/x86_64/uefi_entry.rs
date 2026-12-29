//! UEFI firmware entry point — `uefi_start`.
//!
//! ## Boot priority: PRIMARY (x86_64 — default boot target)
//!
//! The UEFI firmware calls `uefi_start(image_handle, system_table)` in
//! 64-bit long mode with flat 1:1-mapped memory and interrupts disabled.
//!
//! ## What we do here
//!   1. Print a banner via UEFI SimpleTextOutput.
//!   2. Capture the GOP framebuffer (graceful fallback if not available).
//!   3. Locate the ACPI 2.0 RSDP from the EFI configuration table.
//!   4. Locate the initrd via OVMF config table or LoadFile2.
//!   5. Obtain the EFI memory map dynamically and call ExitBootServices.
//!   6. Switch to the kernel boot stack and tail-call kernel_main().

use crate::init::boot_info::{BootInfo, BootRange, EfiMemoryMapInfo, FramebufferInfo};
use core::arch::asm;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use spin::Once;

#[allow(dead_code)]
type EfiStatus = usize;
type EfiHandle = *mut core::ffi::c_void;

const EFI_SUCCESS: EfiStatus = 0;
const EFI_INVALID_PARAMETER: EfiStatus = 0x8000_0000_0000_0002;
const EFI_BUFFER_TOO_SMALL: EfiStatus = 0x8000_0000_0000_0005;

#[repr(C)]
struct EfiTableHeader {
    signature: u64,
    revision: u32,
    header_size: u32,
    crc32: u32,
    _reserved: u32,
}

#[repr(C)]
struct EfiSystemTable {
    hdr: EfiTableHeader,
    firmware_vendor: *const u16,
    firmware_revision: u32,
    _pad: u32,
    console_in_handle: EfiHandle,
    con_in: *mut core::ffi::c_void,
    console_out_handle: EfiHandle,
    con_out: *mut EfiSimpleTextOutput,
    std_err_handle: EfiHandle,
    std_err: *mut core::ffi::c_void,
    runtime_services: *mut core::ffi::c_void,
    boot_services: *mut EfiBootServices,
    num_table_entries: usize,
    configuration_table: *mut EfiConfigTable,
}

#[repr(C)]
struct EfiSimpleTextOutput {
    reset: *mut core::ffi::c_void,
    output_string: unsafe extern "efiapi" fn(*mut EfiSimpleTextOutput, *const u16) -> EfiStatus,
}

type LocateHandleBufferFn = unsafe extern "efiapi" fn(
    search_type: u32,
    protocol: *const [u64; 2],
    search_key: *mut core::ffi::c_void,
    no_handles: *mut usize,
    buffer: *mut *mut EfiHandle,
) -> EfiStatus;

type HandleProtocolFn = unsafe extern "efiapi" fn(
    handle: EfiHandle,
    protocol: *const [u64; 2],
    interface: *mut *mut core::ffi::c_void,
) -> EfiStatus;

type ExitBootServicesFn = unsafe extern "efiapi" fn(EfiHandle, usize) -> EfiStatus;

/// EFI_BOOT_SERVICES up to LocateHandleBuffer.
///
/// Keep this as a real repr(C) table prefix instead of hard-coded pointer
/// offsets. On x86_64 UEFI the correct offsets are:
///   - HandleProtocol:      0x098
///   - ExitBootServices:   0x0E8
///   - LocateHandleBuffer: 0x138
#[repr(C)]
struct EfiBootServices {
    hdr: EfiTableHeader,                  // 0x000
    _tpl_raise: *mut core::ffi::c_void,   // 0x018
    _tpl_restore: *mut core::ffi::c_void, // 0x020

    // Memory Services
    _allocate_pages: *mut core::ffi::c_void, // 0x028
    _free_pages: *mut core::ffi::c_void,     // 0x030
    get_memory_map: unsafe extern "efiapi" fn(
        // 0x038
        map_size: *mut usize,
        map: *mut EfiMemDescriptor,
        map_key: *mut usize,
        desc_size: *mut usize,
        desc_version: *mut u32,
    ) -> EfiStatus,
    allocate_pool: unsafe extern "efiapi" fn(
        // 0x040
        pool_type: u32,
        size: usize,
        buffer: *mut *mut u8,
    ) -> EfiStatus,
    _free_pool: unsafe extern "efiapi" fn(*mut u8) -> EfiStatus, // 0x048

    // Event & Timer Services
    _create_event: *mut core::ffi::c_void,   // 0x050
    _set_timer: *mut core::ffi::c_void,      // 0x058
    _wait_for_event: *mut core::ffi::c_void, // 0x060
    _signal_event: *mut core::ffi::c_void,   // 0x068
    _close_event: *mut core::ffi::c_void,    // 0x070
    _check_event: *mut core::ffi::c_void,    // 0x078

    // Protocol Handler Services
    _install_protocol_interface: *mut core::ffi::c_void, // 0x080
    _reinstall_protocol_interface: *mut core::ffi::c_void, // 0x088
    _uninstall_protocol_interface: *mut core::ffi::c_void, // 0x090
    handle_protocol: HandleProtocolFn,                   // 0x098
    _reserved: *mut core::ffi::c_void,                   // 0x0A0
    _register_protocol_notify: *mut core::ffi::c_void,   // 0x0A8
    _locate_handle: *mut core::ffi::c_void,              // 0x0B0
    _locate_device_path: *mut core::ffi::c_void,         // 0x0B8
    _install_configuration_table: *mut core::ffi::c_void, // 0x0C0

    // Image Services
    _load_image: *mut core::ffi::c_void,    // 0x0C8
    _start_image: *mut core::ffi::c_void,   // 0x0D0
    _exit: *mut core::ffi::c_void,          // 0x0D8
    _unload_image: *mut core::ffi::c_void,  // 0x0E0
    exit_boot_services: ExitBootServicesFn, // 0x0E8

    // Miscellaneous Services
    _get_next_monotonic_count: *mut core::ffi::c_void, // 0x0F0
    _stall: *mut core::ffi::c_void,                    // 0x0F8
    _set_watchdog_timer: *mut core::ffi::c_void,       // 0x100

    // Driver Support Services
    _connect_controller: *mut core::ffi::c_void, // 0x108
    _disconnect_controller: *mut core::ffi::c_void, // 0x110

    // Open and Close Protocol Services
    _open_protocol: *mut core::ffi::c_void,  // 0x118
    _close_protocol: *mut core::ffi::c_void, // 0x120
    _open_protocol_information: *mut core::ffi::c_void, // 0x128

    // Library Services
    _protocols_per_handle: *mut core::ffi::c_void, // 0x130
    locate_handle_buffer: LocateHandleBufferFn,    // 0x138
    locate_protocol: unsafe extern "efiapi" fn(
        *const [u64; 2], *mut core::ffi::c_void, *mut *mut core::ffi::c_void,
    ) -> EfiStatus, // 0x140
}

#[repr(C)]
struct EfiGraphicsOutput {
    query_mode: *mut core::ffi::c_void,
    set_mode: *mut core::ffi::c_void,
    blt: *mut core::ffi::c_void,
    mode: *const EfiGraphicsMode,
}

#[repr(C)]
struct EfiGraphicsMode {
    max_mode: u32,
    mode: u32,
    info: *const EfiGraphicsInfo,
    size_of_info: usize,
    framebuffer_base: u64,
    framebuffer_size: usize,
}

#[repr(C)]
struct EfiGraphicsInfo {
    version: u32,
    width: u32,
    height: u32,
    format: u32,
    pixel_masks: [u32; 4],
    pixels_per_scanline: u32,
}

const _: () = {
    assert!(core::mem::offset_of!(EfiBootServices, locate_protocol) == 0x140);
    assert!(core::mem::offset_of!(EfiGraphicsMode, framebuffer_base) == 24);
    assert!(core::mem::offset_of!(EfiGraphicsInfo, pixels_per_scanline) == 32);
};

unsafe fn capture_framebuffer(bs: &EfiBootServices) -> FramebufferInfo {
    // EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID, laid out in firmware byte order.
    const GOP_GUID: [u64; 2] = [0x4A38_23DC_9042_A9DE, 0x6A51_80D0_DE7A_FB96];
    let mut interface = core::ptr::null_mut();
    if (bs.locate_protocol)(&GOP_GUID, core::ptr::null_mut(), &mut interface) != EFI_SUCCESS {
        return FramebufferInfo::none();
    }
    let Some(gop) = (interface as *const EfiGraphicsOutput).as_ref() else {
        return FramebufferInfo::none();
    };
    let Some(mode) = gop.mode.as_ref() else { return FramebufferInfo::none(); };
    if mode.size_of_info < core::mem::size_of::<EfiGraphicsInfo>() {
        return FramebufferInfo::none();
    }
    let Some(info) = mode.info.as_ref() else { return FramebufferInfo::none(); };
    let Some(stride) = info.pixels_per_scanline.checked_mul(4) else {
        return FramebufferInfo::none();
    };
    let Some(size) = (stride as usize).checked_mul(info.height as usize) else {
        return FramebufferInfo::none();
    };
    if info.format > 1 || info.width == 0 || info.height == 0
        || info.pixels_per_scanline < info.width || mode.framebuffer_base == 0
        || size > mode.framebuffer_size
        || (mode.framebuffer_base as usize).checked_add(mode.framebuffer_size).is_none()
    {
        return FramebufferInfo::none();
    }
    FramebufferInfo {
        base: mode.framebuffer_base as usize,
        size: mode.framebuffer_size,
        width: info.width,
        height: info.height,
        stride,
        format: info.format,
    }
}

// EfiMemoryType variants we care about for allocate_pool.
const EFI_LOADER_DATA: u32 = 2;

#[repr(C)]
pub struct EfiMemDescriptor {
    pub type_: u32,
    pub _pad: u32,
    pub physical_start: u64,
    pub virtual_start: u64,
    pub num_pages: u64,
    pub attribute: u64,
}

#[repr(C)]
struct EfiConfigTable {
    guid: [u64; 2],
    table: *mut core::ffi::c_void,
}

#[repr(C)]
struct EfiLoadFile2Protocol {
    load_file: unsafe extern "efiapi" fn(
        this: *mut EfiLoadFile2Protocol,
        file_path: *mut core::ffi::c_void,
        boot_policy: u8,
        buffer_size: *mut usize,
        buffer: *mut core::ffi::c_void,
    ) -> EfiStatus,
}

/// Search type: ByProtocol.
const BY_PROTOCOL: u32 = 2;

// ACPI 2.0: {8868e871-e4f1-11d3-bc22-0080c73c8881}
const ACPI2_GUID: [u64; 2] = [0x11d3_f1e4_71e8_6888, 0x8188_3cc7_8000_22bc];

// EFI_INITRD_MEDIA_GUID: {5568e427-68fc-4f3d-ac74-ca555231cc68}
const INITRD_MEDIA_GUID: [u64; 2] = [0x4f3d_fc68_27e4_6855, 0x68cc_3152_55ca_74ac];

/// Physical address of the RSDP (ACPI 2.0). 0 = not found.
/// Written once before ExitBootServices; safe to read afterwards.
pub static RSDP_PHYS: AtomicU64 = AtomicU64::new(0);

/// Saved EFI memory map metadata — written once before ExitBootServices,
/// read-only thereafter by pmm_add_efi_map() in memmap_init().
pub static EFI_MAP_PTR: AtomicUsize = AtomicUsize::new(0);
pub static EFI_MAP_SIZE: AtomicUsize = AtomicUsize::new(0);
pub static EFI_DESC_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Kernel BootInfo, written once during UEFI handoff before ExitBootServices
/// and never modified again. Wrapped in `Once` so the write is safely
/// observable without `static mut`.
static BOOT_INFO: Once<BootInfo> = Once::new();

/// Raw x86_64 UEFI entry point shared by linker-selected entry symbols.
///
/// # Safety
///
/// The firmware must call this with a valid image handle and a valid pointer to
/// an EFI system table for the lifetime of the handoff. The function never
/// returns and assumes UEFI boot services are still available on entry.
pub unsafe extern "efiapi" fn efi_entry_raw(
    image_handle: *mut core::ffi::c_void,
    system_table: *mut core::ffi::c_void,
) -> ! {
    uefi_start(image_handle, system_table as *mut EfiSystemTable)
}

/// Firmware-visible x86_64 UEFI application entry point.
///
/// # Safety
///
/// The UEFI firmware must provide a valid image handle and system table pointer.
/// This entry point is reached before `ExitBootServices`, so it assumes boot
/// services and firmware-owned memory descriptors are valid while it prepares
/// the kernel handoff.
#[no_mangle]
pub unsafe extern "efiapi" fn efi_main(
    image_handle: *mut core::ffi::c_void,
    system_table: *mut core::ffi::c_void,
) -> ! {
    efi_entry_raw(image_handle, system_table)
}

#[no_mangle]
unsafe extern "efiapi" fn uefi_start(
    image_handle: EfiHandle,
    system_table: *mut EfiSystemTable,
) -> ! {
    if system_table.is_null() {
        halt();
    }

    let st = &*system_table;
    if st.boot_services.is_null() {
        halt();
    }
    let bs = &*st.boot_services;

    // 1. Banner — identifies this as the PRIMARY (x86_64) boot target.
    efi_print(
        st.con_out,
        "RustOS [PRIMARY] x86_64 booting via UEFI...\r\n",
    );

    // 2. Capture GOP framebuffer — graceful fallback if firmware has no GOP.
    let framebuffer = capture_framebuffer(bs);
    if framebuffer.base == 0 {
        efi_print(
            st.con_out,
            "rustos: GOP not available - serial-only mode\r\n",
        );
    }

    // 3 & 4. Walk EFI configuration table for ACPI RSDP and OVMF initrd.
    let cfg = core::slice::from_raw_parts(st.configuration_table, st.num_table_entries);
    let mut ovmf_initrd_found = false;
    let mut initramfs = BootRange::empty();
    for entry in cfg {
        if entry.guid == ACPI2_GUID {
            RSDP_PHYS.store(entry.table as u64, Ordering::Relaxed);
        }
        if entry.guid == INITRD_MEDIA_GUID {
            let data = entry.table as *const u64;
            let phys_start = *data as usize;
            let byte_size = *data.add(1) as usize;
            if phys_start != 0 && byte_size > 0 {
                #[cfg(any(not(feature = "boot_minimal"), feature = "userspace_boot"))]
                crate::init::initramfs::set_initramfs_range(phys_start, byte_size);
                initramfs = BootRange::new(phys_start, byte_size);
                ovmf_initrd_found = true;
            }
        }
    }

    // 4a. LoadFile2 protocol initramfs (real bootloaders: systemd-boot, GRUB2).
    if !ovmf_initrd_found {
        if let Some(range) = load_initrd_via_loadfile2(bs) {
            initramfs = range;
        }
    }

    // 4b. xtask fallback: embed initramfs.cpio into the EFI image for QEMU/OVMF
    // runs where fw_cfg/LoadFile2 is not surfaced as an EFI initrd handle.
    #[cfg(any(not(feature = "boot_minimal"), feature = "userspace_boot"))]
    if initramfs.is_empty() {
        if let Some(range) = load_embedded_initramfs(bs) {
            initramfs = range;
        }
    }

    // 5. Get EFI memory map with a dynamically sized buffer.
    let mut map_size: usize = 0;
    let mut map_key: usize = 0;
    let mut desc_size: usize = 0;
    let mut desc_ver: u32 = 0;

    // Probe for required size.
    let _ = (bs.get_memory_map)(
        &mut map_size,
        core::ptr::null_mut(),
        &mut map_key,
        &mut desc_size,
        &mut desc_ver,
    );
    // P1-2: headroom must be at least one extra descriptor slot (not just 2 KiB)
    // so the retry GetMemoryMap never overwrites the buffer if AllocatePool
    // itself adds a descriptor.
    map_size += desc_size.max(1) * 2 + 2048;

    // Allocate buffer from EFI pool.
    let mut map_buf: *mut u8 = core::ptr::null_mut();
    let alloc_status = (bs.allocate_pool)(EFI_LOADER_DATA, map_size, &mut map_buf);
    if alloc_status != EFI_SUCCESS || map_buf.is_null() {
        efi_print(
            st.con_out,
            "rustos: FATAL: AllocatePool for memory map failed\r\n",
        );
        halt();
    }

    // Populate the map.
    let status = (bs.get_memory_map)(
        &mut map_size,
        map_buf as *mut EfiMemDescriptor,
        &mut map_key,
        &mut desc_size,
        &mut desc_ver,
    );
    if status != EFI_SUCCESS {
        efi_print(st.con_out, "rustos: FATAL: GetMemoryMap failed\r\n");
        halt();
    }

    // Save map metadata for pmm_add_efi_map() (called from memmap_init()).
    EFI_MAP_PTR.store(map_buf as usize, Ordering::Release);
    EFI_MAP_SIZE.store(map_size, Ordering::Release);
    EFI_DESC_SIZE.store(desc_size, Ordering::Release);
    let rsdp = RSDP_PHYS.load(Ordering::Relaxed);
    let boot_info = BootInfo {
        rsdp_phys: rsdp,
        efi_memory_map: EfiMemoryMapInfo::new(map_buf as usize, map_size, desc_size),
        framebuffer,
        initramfs,
        ..BootInfo::empty()
    };

    // 5b. ExitBootServices — with mandatory retry on EFI_INVALID_PARAMETER.
    let mut exit_status = (bs.exit_boot_services)(image_handle, map_key);

    if exit_status == EFI_INVALID_PARAMETER {
        // Re-probe the map key.  The allocated buffer already has headroom
        // for the extra AllocatePool descriptor added above.
        let mut retry_map_size = map_size;
        let mut retry_map_key: usize = 0;
        let mut retry_desc_size: usize = desc_size;
        let mut retry_desc_ver: u32 = desc_ver;

        let remap_status = (bs.get_memory_map)(
            &mut retry_map_size,
            map_buf as *mut EfiMemDescriptor,
            &mut retry_map_key,
            &mut retry_desc_size,
            &mut retry_desc_ver,
        );

        if remap_status == EFI_SUCCESS {
            // Update the saved atomics with the refreshed map dimensions.
            EFI_MAP_SIZE.store(retry_map_size, Ordering::Release);
            EFI_DESC_SIZE.store(retry_desc_size, Ordering::Release);
            exit_status = (bs.exit_boot_services)(image_handle, retry_map_key);
        }
    }

    if exit_status != EFI_SUCCESS {
        // Cannot call efi_print here — boot services may be partially torn
        // down. Halt rather than continuing with boot services alive.
        halt();
    }

    // Commit the BootInfo after ExitBootServices so the final EFI_MAP_SIZE /
    // EFI_DESC_SIZE values (possibly updated by the retry path) are captured.
    let final_map_ptr = EFI_MAP_PTR.load(Ordering::Acquire);
    let final_map_size = EFI_MAP_SIZE.load(Ordering::Acquire);
    let final_desc_size = EFI_DESC_SIZE.load(Ordering::Acquire);
    if final_map_ptr != 0 && final_desc_size >= 32 {
        let max_bytes = crate::mm::memmap::UEFI_MMAP_MAX;
        let whole_count = final_map_size.min(max_bytes) / final_desc_size;
        let copy_len = whole_count * final_desc_size;
        if copy_len > 0 {
            core::ptr::copy_nonoverlapping(
                final_map_ptr as *const u8,
                crate::mm::memmap::UEFI_MMAP_BUF.as_mut_ptr(),
                copy_len,
            );
            crate::mm::memmap::UEFI_MMAP_SIZE = copy_len;
            crate::mm::memmap::UEFI_DESC_SIZE = final_desc_size;
            crate::mm::memmap::BOOT_SOURCE = crate::mm::memmap::BootSource::Uefi;
        }
    }
    let final_boot_info = BootInfo {
        efi_memory_map: EfiMemoryMapInfo::new(final_map_ptr, final_map_size, final_desc_size),
        ..boot_info
    };
    BOOT_INFO.call_once(|| final_boot_info);

    // 6. Bring up serial before common kernel_main emits boot markers.
    crate::arch::x86_64::serial::early_init();

    // 7. Switch to kernel boot stack and call kernel_main.
    extern "sysv64" {
        fn kernel_main(boot_info: &'static BootInfo) -> !;
    }
    let bi_ptr: *const BootInfo = BOOT_INFO.get().unwrap();
    asm!(
        "lea rsp, [rip + __boot_stack_top]",
        "xor rbp, rbp",
        "mov rdi, {boot_info}",
        "call {km}",
        "2: hlt",
        "jmp 2b",
        boot_info = in(reg) bi_ptr,
        km = sym kernel_main,
        options(noreturn),
    );
}

unsafe fn load_initrd_via_loadfile2(bs: &EfiBootServices) -> Option<BootRange> {
    let mut num_handles: usize = 0;
    let mut handle_buf: *mut EfiHandle = core::ptr::null_mut();
    let status = (bs.locate_handle_buffer)(
        BY_PROTOCOL,
        &INITRD_MEDIA_GUID,
        core::ptr::null_mut(),
        &mut num_handles,
        &mut handle_buf,
    );
    if status != EFI_SUCCESS || num_handles == 0 || handle_buf.is_null() {
        return None;
    }

    let handle = *handle_buf;
    let mut lf2_iface: *mut core::ffi::c_void = core::ptr::null_mut();
    let status = (bs.handle_protocol)(handle, &INITRD_MEDIA_GUID, &mut lf2_iface);
    if status != EFI_SUCCESS || lf2_iface.is_null() {
        return None;
    }
    let lf2_ptr = lf2_iface as *mut EfiLoadFile2Protocol;
    if lf2_ptr.is_null() {
        return None;
    }
    let load_file = (*lf2_ptr).load_file;
    if (load_file as *const ()).is_null() {
        return None;
    }

    let mut initrd_size: usize = 0;
    let status = (load_file)(
        lf2_ptr,
        core::ptr::null_mut(),
        0,
        &mut initrd_size,
        core::ptr::null_mut(),
    );
    if status != EFI_BUFFER_TOO_SMALL || initrd_size == 0 {
        return None;
    }

    let mut initrd_buf: *mut u8 = core::ptr::null_mut();
    let alloc_status = (bs.allocate_pool)(EFI_LOADER_DATA, initrd_size, &mut initrd_buf);
    if alloc_status != EFI_SUCCESS || initrd_buf.is_null() {
        return None;
    }

    let status = (load_file)(
        lf2_ptr,
        core::ptr::null_mut(),
        0,
        &mut initrd_size,
        initrd_buf as *mut core::ffi::c_void,
    );
    if status == EFI_SUCCESS {
        #[cfg(any(not(feature = "boot_minimal"), feature = "userspace_boot"))]
        crate::init::initramfs::set_initramfs_range(initrd_buf as usize, initrd_size);
        return Some(BootRange::new(initrd_buf as usize, initrd_size));
    }
    None
}

unsafe fn efi_print(con_out: *mut EfiSimpleTextOutput, s: &str) {
    if con_out.is_null() {
        return;
    }
    let mut buf = [0u16; 128];
    let n = s.len().min(127);
    for (i, b) in s.bytes().take(n).enumerate() {
        buf[i] = b as u16;
    }
    buf[n] = 0;
    let _ = ((*con_out).output_string)(con_out, buf.as_ptr());
}

#[inline(never)]
#[cfg(any(not(feature = "boot_minimal"), feature = "userspace_boot"))]
unsafe fn load_embedded_initramfs(bs: &EfiBootServices) -> Option<BootRange> {
    let bytes = crate::embedded_initramfs::INITRAMFS;
    if bytes.is_empty() {
        return None;
    }

    let mut initrd_buf: *mut u8 = core::ptr::null_mut();
    let alloc_status = (bs.allocate_pool)(EFI_LOADER_DATA, bytes.len(), &mut initrd_buf);
    if alloc_status != EFI_SUCCESS || initrd_buf.is_null() {
        return None;
    }

    core::ptr::copy_nonoverlapping(bytes.as_ptr(), initrd_buf, bytes.len());
    crate::init::initramfs::set_initramfs_range(initrd_buf as usize, bytes.len());
    Some(BootRange::new(initrd_buf as usize, bytes.len()))
}

fn halt() -> ! {
    loop {
        unsafe {
            asm!("hlt", options(nostack, nomem));
        }
    }
}
