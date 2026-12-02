# RustOS documentation

The [source audit](source-audit.md) and module index describe the `08a14f6` snapshot. The subsequent [x86_64 full-build verification](x86_64-full-build.md) records the result after the build-repair checkpoint `2a20874c`.

The full x86_64 UEFI kernel now compiles and links in both debug and release profiles. These are full-graph builds, not `boot_minimal` or `userspace_boot` substitutes; they are not evidence of a successful guest boot.

## Start here

- **Current state**: [Subsystem status](status.md), [source audit and validation results](source-audit.md), and [milestones](milestones.md).
- **Build and run**: [Getting started](getting-started.md), [build reference](build-reference.md), and [boot-profile contracts](boot-profile-contracts.md).
- **Architecture**: [Kernel architecture](architecture.md), [firmware and platforms](firmware-and-platforms.md), and the [complete source-file index](module-map.md).
- **Contributor workflow**: [Documentation maintenance](maintenance.md), [CI](ci.md), [coverage boundaries](code_coverage.md), and [rustdoc generation](rustdoc_generation.md).

## Subsystem guides

| Area | Guide |
| --- | --- |
| Physical memory, heaps, mappings, kernel stacks | [Memory management](memory-management.md) |
| Tasks, scheduler, fork, exec, signals, exit, wait | [Processes and scheduling](processes-and-scheduling.md) |
| ABI translation, syscall routers, errno, user copies | [System calls](syscalls.md) |
| VFS, schemes, descriptors, filesystem backends, block I/O | [Filesystems and storage](filesystems-and-storage.md) |
| Endpoints, pipes, SysV/POSIX IPC, io_uring | [IPC and asynchronous I/O](ipc-and-async-io.md) |
| Ethernet, IP, TCP/UDP, DNS/DHCP, sockets | [Networking](networking.md) |
| PCI, storage/NIC drivers, graphics, input, terminals, media | [Drivers and devices](drivers-and-devices.md) |
| Locks, wait queues, RCU surfaces, per-CPU state | [Synchronization](synchronization.md) |
| Permissions, capabilities, namespaces, seccomp, hardening | [Security](security.md) |
| Freestanding programs and initramfs packaging | [Userspace](userspace.md) |
| Panic output, tracing, GDB, diagnostic limits | [Debugging](debugging.md) |

## Validation and performance

- **Runtime acceptance**: [Acceptance criteria](acceptance-criteria.md), [userspace smoke protocol](userspace-smoke.md), and [production requirements](production_requirements.md).
- **Fault testing**: [Fault-injection engine](fault_inject.md) and [guest fault-recovery contract](fault-recovery.md).
- **Performance evidence**: [Boot timing](boot-perf.md), [image-size accounting](boot-image-size.md), [syscall benchmark](syscall-perf.md), [compiler settings](compiler-optimizations.md), and [boot optimization checklist](boot-optimization-checklist.md).
- **Concurrency review**: [Atomic ordering guidelines](ATOMIC_ORDERING_GUIDELINES.md).

## Design decisions and remaining work

- **Architecture backlog**: [Architecture improvements](architecture-improvements.md) and [M3 to M5 roadmap](M3_M5_ROADMAP.md).
- **Workspace split**: [ADR 0001](adr/0001-workspace-crate-architecture.md).
- **Error conventions**: [ADR 0002](adr/0002-unified-error-handling.md).
- **Filesystem registration**: [ADR 0003](adr/0003-vfs-registration.md).

Source comments, historical roadmaps, feature names, and workflow names are not proof of completed functionality. For disagreements, inspect the module declarations, implementation, and recorded validation in [the audit](source-audit.md).
