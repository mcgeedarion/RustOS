# Full x86_64 UEFI build verification

The repair following checkpoint `2a20874c` compiles and links `rustos.efi` for `x86_64-unknown-uefi` in both debug and release. The checkpoint had 59 library diagnostics; fixing those also exposed a COM1 assembly error and two unresolved symbols at final link. This record concerns building the kernel, not booting it.

## Reproduce the result

From the repository root on Linux x86_64, use the pinned `nightly-2026-06-07` toolchain with the components in `rust-toolchain.toml`. These are full builds: xtask selects `full_kernel`, which enables `uefi_boot`, and does not enable `boot_minimal` or `userspace_boot`.

```bash
cargo xtask check --arch x86_64
cargo xtask build --arch x86_64
cargo xtask build --arch x86_64 --profile release
RUSTOS_EFI_IMAGE="$PWD/target/x86_64-unknown-uefi/release/rustos.efi" \
  bash scripts/ci/test-build-contracts.sh
```

Both `target/x86_64-unknown-uefi/debug/rustos.efi` and `target/x86_64-unknown-uefi/release/rustos.efi` are AMD64 PE32+ EFI applications. The image test checks machine type, subsystem, section bounds, and that the entry point lies within an executable section. Kernel compiler warnings remain.

## Repairs behind the build

- **Compiler integration**: Reconciled the remaining network, socket, VFS, pipe, swap, memory syscall, ELF loader, block-device, and platform interfaces without dropping those modules from the full build.
- **Code generation**: Corrected the early COM1 output instruction to use the x86 assembler syntax selected by the source.
- **Linking**: The UEFI PMM now gets the relocated image base from COFF's `__ImageBase` and reads the mapped span from the PE32+ optional header. It does not use ELF-only `_kernel_start` / `_end` symbols, dummy addresses, or the on-disk file length. The ELF linker-symbol path remains for non-UEFI targets.

## Verification scope

| Check | Result |
| --- | --- |
| Full x86_64 check, debug build, release build | Passed; both profiles linked a firmware-loadable-format artifact |
| PE, DNS, socket-address, and swap-header host regressions | 9 passed, plus the separate real-artifact test for each linked profile |
| Region heap, PMM, stack ownership, exit lifecycle | 3, 2, 4, and 2 host tests passed |
| Poll/epoll; IPC/io_uring | 8 poll/epoll tests and the IPC/io_uring regression passed |
| Ext4 disposable-image regression | 6 tests passed for each of the 1 KiB and 4 KiB block-size images; both passed `e2fsck` |
| Btrfs disposable-image suite | 5 passed, including the image mutation/checker regression |
| `cargo xtask test`; host smoke assertions | 16 diagnostic-profile tests and 12 smoke-fixture tests passed |
| Full guest boot, userspace smoke, physical hardware, other architectures | Not verified by this repair |

The smoke fixture models descriptors, file contents, rename/unlink state, and pipe data; its negative tests include corrupted payloads. It does not substitute for a QEMU run. Passing limited filesystem fixtures is not a general persistence or recovery guarantee, and the linked images are not certified for deployment.
