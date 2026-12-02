// Relocation-free INIT/SIPI image copied to physical 0x8000.
// Absolute operands refer to the low page, never to the PE image address.
.section .text$ap,"xr"
.balign 16
.global ap_trampoline_start
.global ap_trampoline_end
.code16
ap_trampoline_start:
    cli
    cld
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x8e00
    lgdt [0x8fd0]
    mov eax, cr4
    or eax, 0x20
    mov cr4, eax
    mov eax, dword ptr [0x8ff0]
    mov cr3, eax
    mov ecx, 0xc0000080
    rdmsr
    or eax, 0x900
    wrmsr
    mov eax, cr0
    or eax, 0x80000001
    mov cr0, eax
    .byte 0x66, 0xea
    .long 0x8000 + (ap_long_mode - ap_trampoline_start)
    .word 0x08
.code64
ap_long_mode:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    xor eax, eax
    mov fs, ax
    mov gs, ax
    mov rsp, qword ptr [0x8fe8]
    and rsp, -16
    xor ebp, ebp
    mov edi, dword ptr [0x8ff8]
    mov rax, qword ptr [0x8fe0]
    call rax
2:
    cli
    hlt
    jmp 2b
ap_trampoline_end:
.code64
