.set BOOT_CODE_SEGMENT, 0x08
.set BOOT_DATA_SEGMENT, 0x10
.set EFER_MSR, 0xc0000080
.set EFER_LME, 1 << 8
.set EFER_NXE, 1 << 11
.set CR4_PAE, 1 << 5
.set CR0_PE_PG, (1 << 0) | (1 << 31)
.set FLAGS_IF, 1 << 9
.set KVM_SIGNATURE_LEAF, 0x40000000
.set KVM_VENDOR_LEAF, 0x40000002
.set PVM_VENDOR_SIGNATURE, 0x4d5650
.set PVM_LINEAR_RANGE_MSR, 0x4b564df0
.set BOOT_TABLE_FLAGS, 0x63
.set BOOT_HUGE_PAGE_FLAGS, 0xe3
.globl pvm_boot_base
.set pvm_boot_base, 0x1000000

.macro pvm_boot_cpuid
    .byte 0x0f, 0x01, 0x3c, 0x25, 0x50, 0x56, 0x4d, 0xff
    cpuid
.endm

.section .note.pvm.pvh,"a",@note
.balign 4
.long 4, 4, 18
.asciz "Xen"
.long pvm_boot_base

.section .pvm.boot.text,"ax",@progbits
.code32
.globl pvm_pvh_entry
.type pvm_pvh_entry, @function
pvm_pvh_entry:
    cld
    movl %ebx, %edi
    movl $pvm_boot_base, %esi
    leal .Lboot_gdt - pvm_pvh_entry(%esi), %eax
    movl %eax, .Lboot_gdtr + 2 - pvm_pvh_entry(%esi)
    lgdt .Lboot_gdtr - pvm_pvh_entry(%esi)
    movw $BOOT_DATA_SEGMENT, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    leal .Lboot_stack_end - pvm_pvh_entry(%esi), %esp

    movl $CR4_PAE, %eax
    movl %eax, %cr4
    movl $EFER_MSR, %ecx
    rdmsr
    orl $(EFER_LME | EFER_NXE), %eax
    wrmsr
    leal pvm_boot_root - pvm_pvh_entry(%esi), %edx
    leal .Lboot_pdpt + BOOT_TABLE_FLAGS - pvm_pvh_entry(%esi), %eax
    movl %eax, (%edx)
    leal .Lboot_pds + BOOT_TABLE_FLAGS - pvm_pvh_entry(%esi), %eax
    movl %eax, .Lboot_pdpt - pvm_pvh_entry(%esi)
    addl $4096, %eax
    movl %eax, .Lboot_pdpt + 8 - pvm_pvh_entry(%esi)
    addl $4096, %eax
    movl %eax, .Lboot_pdpt + 16 - pvm_pvh_entry(%esi)
    addl $4096, %eax
    movl %eax, .Lboot_pdpt + 24 - pvm_pvh_entry(%esi)
    movl %edx, %cr3
    movl $CR0_PE_PG, %eax
    movl %eax, %cr0
    ljmp $BOOT_CODE_SEGMENT, $(pvm_boot_base + .Lboot64 - pvm_pvh_entry)

.code64
.Lboot64:
    movl %edi, %edi
    pushfq
    popq %rax
    testl $FLAGS_IF, %eax
    jz .Lnot_pvm
    movw %cs, %ax
    andl $3, %eax
    cmpl $3, %eax
    jne .Lnot_pvm

    movl $KVM_SIGNATURE_LEAF, %eax
    xorl %ecx, %ecx
    pvm_boot_cpuid
    cmpl $KVM_VENDOR_LEAF, %eax
    jb .Lnot_pvm
    cmpl $0x4b4d564b, %ebx
    jne .Lnot_pvm
    cmpl $0x564b4d56, %ecx
    jne .Lnot_pvm
    cmpl $0x0000004d, %edx
    jne .Lnot_pvm

    movl $KVM_VENDOR_LEAF, %eax
    xorl %ecx, %ecx
    pvm_boot_cpuid
    cmpl $PVM_VENDOR_SIGNATURE, %ebx
    jne .Lnot_pvm

    movl $PVM_LINEAR_RANGE_MSR, %ecx
    rdmsr
    shlq $32, %rdx
    movl %eax, %esi
    orq %rdx, %rsi
    leaq pvm_boot_image_layout(%rip), %rdx
    leaq pvm_boot_root(%rip), %rcx
    call pvm_boot_main
    jmp .Lstop

.Lnot_pvm:
    call pvm_boot_reject
.Lstop:
    pause
    jmp .Lstop
.size pvm_pvh_entry, . - pvm_pvh_entry

.section .pvm.boot.rodata,"a",@progbits
.balign 8
.Lboot_gdt:
    .quad 0
    .quad 0x00af9b000000ffff
    .quad 0x00cf93000000ffff
.Lboot_gdt_end:

.section .pvm.boot.data,"aw",@progbits
.Lboot_gdtr:
    .word .Lboot_gdt_end - .Lboot_gdt - 1
    .long 0

.balign 4096
.globl pvm_boot_root
.hidden pvm_boot_root
pvm_boot_root:
    .zero 4096
.Lboot_pdpt:
    .zero 4096
.Lboot_pds:
    .set boot_page, 0
    .rept 4 * 512
        .quad (boot_page << 21) | BOOT_HUGE_PAGE_FLAGS
        .set boot_page, boot_page + 1
    .endr
.balign 16
.Lboot_stack:
    .zero 4096
.Lboot_stack_end:

.section .note.GNU-stack,"",@progbits
