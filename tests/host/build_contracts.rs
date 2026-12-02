//! Actual PE/DNS/socket-address/swap-header code with bounded host adapters.
//! This does not emulate NIC hardware, page faults, or guest scheduling.
#![allow(dead_code)]
extern crate alloc;
extern crate self as spin;
pub struct Mutex<T>(std::sync::Mutex<T>);
impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }
    pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
        self.0.lock().unwrap()
    }
}
pub mod uaccess {
    pub fn copy_from_user(dst: &mut [u8], va: usize) -> Result<(), ()> {
        if va < 4096 || va.checked_add(dst.len()).is_none() {
            return Err(());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(va as *const u8, dst.as_mut_ptr(), dst.len());
        }
        Ok(())
    }
    pub fn copy_to_user(va: usize, src: &[u8]) -> Result<(), ()> {
        if va < 4096 || va.checked_add(src.len()).is_none() {
            return Err(());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), va as *mut u8, src.len());
        }
        Ok(())
    }
}
pub mod net {
    pub mod dhcp {
        pub fn leased_dns() -> u32 {
            0xc0000201
        }
    }
    pub mod udp {
        pub fn register_ephemeral(_: u16) {}
        pub fn unregister_ephemeral(_: u16) {}
        pub fn send(_: u16, _: u32, _: u16, _: &[u8]) {}
    }
    pub mod ipv6 {
        pub type Addr6 = [u8; 16];
    }
}
pub mod proc {
    pub mod scheduler {
        pub fn yield_cpu() {}
    }
}
pub mod time {
    pub fn monotonic_ms() -> u64 {
        static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NOW.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
}
pub mod mm {
    pub mod swap {
        pub const MAX_SLOTS: u32 = 4 * 1024 * 1024;
        pub struct SwapOps {
            pub read_page: unsafe fn(u64, u64, *mut u8) -> isize,
            pub write_page: unsafe fn(u64, u64, *const u8) -> isize,
            pub dev_priv: u64,
        }
        pub fn device_index_for(_: u64) -> Option<u8> {
            None
        }
    }
}
static DISK: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub mod block {
    pub mod virtio_blk {
        pub fn is_present() -> bool {
            true
        }
        pub fn is_read_only() -> bool {
            false
        }
        pub fn sector_count() -> u64 {
            crate::DISK.lock().len() as u64 / 512
        }
    }
}
pub mod drivers {
    pub mod virtio_blk {
        pub fn read_sectors(lba: u64, count: u32, dst: &mut [u8]) -> bool {
            let disk = crate::DISK.lock();
            let start = lba as usize * 512;
            let len = count as usize * 512;
            if dst.len() != len {
                return false;
            }
            let Some(src) = disk.get(start..start + len) else {
                return false;
            };
            dst.copy_from_slice(src);
            true
        }
        pub fn write_sectors(lba: u64, count: u32, src: &[u8]) -> bool {
            let mut disk = crate::DISK.lock();
            let start = lba as usize * 512;
            let len = count as usize * 512;
            if src.len() != len {
                return false;
            }
            let Some(dst) = disk.get_mut(start..start + len) else {
                return false;
            };
            dst.copy_from_slice(src);
            crate::WRITES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        }
    }
}

#[path = "../../src/net/socket/address.rs"]
mod address;
#[path = "../../src/net/dns.rs"]
mod dns;
#[path = "../../src/mm/pe_image.rs"]
mod pe_image;
#[path = "../../src/fs/vfs/swap_device.rs"]
mod swap_device;

#[test]
fn sockaddr_native_family_and_network_port_roundtrip() {
    let mut v4 = [0u8; 16];
    assert!(address::write_sockaddr_in(
        v4.as_mut_ptr() as usize,
        0xc0000201,
        12345
    ));
    assert_eq!(&v4[..2], &2u16.to_ne_bytes());
    assert_eq!(&v4[2..4], &12345u16.to_be_bytes());
    assert_eq!(
        address::read_sockaddr_in(v4.as_ptr() as usize),
        Some((12345, 0xc0000201))
    );
    let mut v6 = [0u8; 28];
    let ip = [0x20, 1, 0xdb, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    assert!(address::write_sockaddr_in6(
        v6.as_mut_ptr() as usize,
        &ip,
        443,
        0x12345,
        7
    ));
    assert_eq!(&v6[..2], &10u16.to_ne_bytes());
    assert_eq!(&v6[24..], &7u32.to_ne_bytes());
    assert_eq!(
        address::read_sockaddr_in6(v6.as_ptr() as usize),
        Some((443, ip, 0x12345, 7))
    );
}

#[test]
fn sockaddr_invalid_user_addresses_are_errors() {
    assert_eq!(address::read_sockaddr_in(0), None);
    assert_eq!(address::read_sockaddr_in6(0), None);
    // Address-output helpers allow NULL for accept's optional address result.
    assert!(address::write_sockaddr_in(0, 0, 0));
    assert!(address::write_sockaddr_in6(0, &[0; 16], 0, 0, 0));
    assert!(!address::write_sockaddr_in(1, 0, 0));
    assert!(!address::write_sockaddr_in6(1, &[0; 16], 0, 0, 0));
}

fn swap_header(pages: u32) -> Vec<u8> {
    let mut bytes = vec![0u8; 4096];
    bytes[4086..].copy_from_slice(b"SWAPSPACE2");
    bytes[1024..1028].copy_from_slice(&1u32.to_le_bytes());
    bytes[1028..1032].copy_from_slice(&(pages - 1).to_le_bytes());
    bytes
}

#[test]
fn swap_activation_validates_existing_header_and_preserves_slot_zero() {
    let header = swap_header(4);
    *DISK.lock() = vec![0; 4 * 4096];
    DISK.lock()[..4096].copy_from_slice(&header);
    WRITES.store(0, std::sync::atomic::Ordering::SeqCst);
    let (ops, slots) = swap_device::open_swap_device(b"/dev/vda").unwrap();
    assert_eq!(slots, 4);
    assert_eq!(WRITES.load(std::sync::atomic::Ordering::SeqCst), 0);
    let payload = [0x5au8; 4096];
    assert_eq!(
        unsafe { (ops.write_page)(ops.dev_priv, 0, payload.as_ptr()) },
        -22
    );
    assert_eq!(
        unsafe { (ops.write_page)(ops.dev_priv, 4096, payload.as_ptr()) },
        0
    );
    let mut readback = [0u8; 4096];
    assert_eq!(
        unsafe { (ops.read_page)(ops.dev_priv, 4096, readback.as_mut_ptr()) },
        0
    );
    assert_eq!(readback, payload);
    assert_eq!(DISK.lock()[..4096].to_vec(), header);
}

#[test]
fn swap_header_rejects_bad_magic_capacity_and_bad_page_lists() {
    let mut header = swap_header(4);
    assert_eq!(swap_device::header_slots(&header, 32), Ok(4));
    assert_eq!(swap_device::header_slots(&header, 24), Err(-22));
    header[1032..1036].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(swap_device::header_slots(&header, 32), Err(-95));
    header = swap_header(4);
    header[4086] = 0;
    assert_eq!(swap_device::header_slots(&header, 32), Err(-22));
    assert_eq!(swap_device::header_slots(&header[..100], 32), Err(-22));
}

#[test]
#[ignore = "requires a built UEFI image via RUSTOS_EFI_IMAGE"]
fn built_uefi_image_has_a_real_reserved_image_span() {
    let path = std::env::var("RUSTOS_EFI_IMAGE")
        .expect("set RUSTOS_EFI_IMAGE to the full kernel artifact");
    let bytes = std::fs::read(path).unwrap();
    let size = pe_image::image_size(bytes.get(..4096).expect("missing header page"))
        .expect("linked image must have valid PE32+ headers");
    let u16_at = |i| u16::from_le_bytes(bytes[i..i + 2].try_into().unwrap());
    let u32_at = |i| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
    let nt = u32_at(0x3c);
    let optional = nt + 24;
    assert_eq!(u16_at(nt + 4), 0x8664, "expected AMD64 machine");
    assert_eq!(
        u16_at(optional + 68),
        10,
        "expected EFI application subsystem"
    );
    let entry = u32_at(optional + 16);
    let sections = optional + usize::from(u16_at(nt + 20));
    let mut entry_is_executable = false;
    for i in 0..usize::from(u16_at(nt + 6)) {
        let row = sections + 40 * i;
        let virt = u32_at(row + 12);
        let raw_len = u32_at(row + 16);
        let end = virt.checked_add(u32_at(row + 8).max(raw_len)).unwrap();
        assert!(
            end <= size,
            "section extends beyond the PMM-reserved image span"
        );
        if raw_len != 0 {
            assert!(u32_at(row + 20).checked_add(raw_len).unwrap() <= bytes.len());
        }
        entry_is_executable |= (virt..end).contains(&entry) && u32_at(row + 36) & 0x20000000 != 0;
    }
    assert!(
        entry_is_executable,
        "entry point must lie in an executable section"
    );
}
