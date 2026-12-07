.section .text.pvm.bsp,"ax",@progbits
.globl pvm_bsp_entry
.type pvm_bsp_entry,@function
pvm_bsp_entry:
    leaq pvm_bsp_stack_end(%rip), %rsp
    xorl %ebp, %ebp
    call pvm_bsp_main
    ud2
.size pvm_bsp_entry, . - pvm_bsp_entry

.globl pvm_bsp_check_event
.type pvm_bsp_check_event,@function
pvm_bsp_check_event:
    ud2
.Lbsp_check_resume:
    ret
.size pvm_bsp_check_event, . - pvm_bsp_check_event

.balign 256
.globl pvm_bsp_event_base
pvm_bsp_event_base:
    jmp .Lbsp_unexpected
    .org pvm_bsp_event_base + 256
    cmpl $0, (%rsp)
    jne .Lbsp_unexpected
    cmpl $6, 4(%rsp)
    jne .Lbsp_unexpected
    leaq pvm_bsp_check_event(%rip), %rax
    cmpq %rax, 8(%rsp)
    jne .Lbsp_unexpected
    leaq .Lbsp_check_resume(%rip), %rax
    movq %rax, 8(%rsp)
.globl pvm_bsp_event_rets
pvm_bsp_event_rets:
    syscall
    jmp .Lbsp_unexpected
    .org pvm_bsp_event_base + 512
.Lbsp_unexpected:
    andq $-16, %rsp
    call pvm_bsp_event_failure
    ud2

.section .bss.pvm.bsp_stack,"aw",@nobits
.balign {stack_align}
.globl pvm_bsp_stack_base
.hidden pvm_bsp_stack_base
pvm_bsp_stack_base:
    .zero {stack_size}
pvm_bsp_stack_end:

.section .note.GNU-stack,"",@progbits
