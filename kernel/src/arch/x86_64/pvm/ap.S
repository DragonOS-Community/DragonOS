/* Copied to one page of low RAM. Until the far jump to 64-bit mode all
 * addresses are offsets from the SIPI address carried in CS. */
.section .rodata.pvm.ap_trampoline,"a",@progbits
.code16
.globl pvm_ap_trampoline
.hidden pvm_ap_trampoline
pvm_ap_trampoline:
    cli
    cld
    movw %cs, %ax
    movw %ax, %ds
    movzwl %ax, %esi
    shll $4, %esi
    leal .Lgdt - pvm_ap_trampoline(%esi), %eax
    movl %eax, .Lgdtr + 2 - pvm_ap_trampoline
    leal .Lprotected - pvm_ap_trampoline(%esi), %eax
    movl %eax, .Lprotected_far - pvm_ap_trampoline
    leal .Llong - pvm_ap_trampoline(%esi), %eax
    movl %eax, .Llong_far - pvm_ap_trampoline
    lgdtl .Lgdtr - pvm_ap_trampoline
    movl %cr0, %eax
    orl $1, %eax
    movl %eax, %cr0
    ljmpl *.Lprotected_far - pvm_ap_trampoline

.code32
.Lprotected:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movl $((1 << 5) | (1 << 9) | (1 << 10)), %eax
    movl %eax, %cr4
    movl pvm_ap_trampoline_args + {root} - pvm_ap_trampoline(%esi), %eax
    movl %eax, %cr3
    movl $0xc0000080, %ecx
    rdmsr
    orl $((1 << 8) | (1 << 11)), %eax
    wrmsr
    movl %cr0, %eax
    andl $~((1 << 2) | (1 << 3)), %eax
    orl $((1 << 31) | (1 << 16) | (1 << 1)), %eax
    movl %eax, %cr0
    ljmpl *.Llong_far - pvm_ap_trampoline(%esi)

.code64
.Llong:
    /* The PVM host may already have converted the CPU to supervisor mode. */
    movq pvm_ap_trampoline_args + {stack}(%rip), %rsp
    xorq %rbp, %rbp
    movq pvm_ap_trampoline_args + {handoff}(%rip), %rdi
    call *pvm_ap_trampoline_args + {entry}(%rip)
    ud2

.balign 8
.Lgdt:
    .quad 0
    .quad 0x00af9b000000ffff  /* 0x08: 64-bit kernel code */
    .quad 0x00cf93000000ffff  /* 0x10: flat kernel data */
    .quad 0x00cf9b000000ffff  /* 0x18: 32-bit kernel code */
.LgdtEnd:
.Lgdtr:
    .word .LgdtEnd - .Lgdt - 1
    .long 0
.Lprotected_far:
    .long 0
    .word 0x18
.Llong_far:
    .long 0
    .word 0x08

.balign 8
.globl pvm_ap_trampoline_args
.hidden pvm_ap_trampoline_args
pvm_ap_trampoline_args:
    .zero {args_size}
.globl pvm_ap_trampoline_end
.hidden pvm_ap_trampoline_end
pvm_ap_trampoline_end:

.section .note.GNU-stack,"",@progbits
