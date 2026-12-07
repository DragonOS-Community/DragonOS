.section .text.pvm.event,"ax",@progbits
.balign 256
.globl pvm_runtime_event_base
pvm_runtime_event_base:
    xorl %ecx, %ecx
    jmp .Luser_event
    .org pvm_runtime_event_base + 256
    xorl %ecx, %ecx
.Lsupervisor_event:
    pushq %rax
    pushq %rbp
    pushq %rdi
    pushq %rsi
    pushq %rdx
    pushq %rbx
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    movq %rsp, %rdi
    movl %ecx, %esi
    subq $8, %rsp
    cld
    call pvm_dispatch_supervisor_event
    addq $8, %rsp
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %r10
    popq %r9
    popq %r8
    popq %rbx
    popq %rdx
    popq %rsi
    popq %rdi
    popq %rbp
    popq %rax
    jmp pvm_bsp_event_rets
    .org pvm_runtime_event_base + 512
    .rept 8
    pushq $0
    .endr
    movl $1, %ecx
    jmp .Lsupervisor_event
.Lruntime_unhandled:
    andq $-16, %rsp
    cld
    call pvm_unhandled_runtime_event
    ud2

.globl pvm_user_lstar
.type pvm_user_lstar,@function
pvm_user_lstar:
    movl $1, %ecx
.Luser_event:
    movq pvm_user_task_stack(%rip), %r11
    testq %r11, %r11
    jz .Lruntime_unhandled
    movq %r11, %rsp
    subq ${frame_size}, %rsp
    movq %rax, {rax}(%rsp)
    movq %rbx, {rbx}(%rsp)
    movq %rbp, {rbp}(%rsp)
    movq %rdx, {rdx}(%rsp)
    movq %rsi, {rsi}(%rsp)
    movq %rdi, {rdi}(%rsp)
    movq %r8, {r8}(%rsp)
    movq %r9, {r9}(%rsp)
    movq %r10, {r10}(%rsp)
    movq %r12, {r12}(%rsp)
    movq %r13, {r13}(%rsp)
    movq %r14, {r14}(%rsp)
    movq %r15, {r15}(%rsp)
    movq $-1, {errcode}(%rsp)
    movq $0, {func}(%rsp)
    movq $0, {rcx}(%rsp)
    movq $0, {r11}(%rsp)
    xorl %eax, %eax
    movw %ds, %ax
    movq %rax, {ds}(%rsp)
    movw %es, %ax
    movq %rax, {es}(%rsp)
    movq $0, {rip}(%rsp)
    movq $0, {cs}(%rsp)
    movq $0, {rflags}(%rsp)
    movq $0, {rsp}(%rsp)
    movq $0, {ss}(%rsp)
    movl %ecx, %esi
    movq %rsp, %rdi
    cld
    call pvm_dispatch_user_event
    ud2
.size pvm_user_lstar, . - pvm_user_lstar

.globl pvm_restore_user_registers
.type pvm_restore_user_registers,@function
pvm_restore_user_registers:
    movq %rsi, %r11
    movq %rdi, %rcx
    movq {rax}(%rcx), %rax
    movq {rbx}(%rcx), %rbx
    movq {rbp}(%rcx), %rbp
    movq {rdx}(%rcx), %rdx
    movq {rsi}(%rcx), %rsi
    movq {rdi}(%rcx), %rdi
    movq {r8}(%rcx), %r8
    movq {r9}(%rcx), %r9
    movq {r10}(%rcx), %r10
    movq {r12}(%rcx), %r12
    movq {r13}(%rcx), %r13
    movq {r14}(%rcx), %r14
    movq {r15}(%rcx), %r15
    movq %r11, %rsp
.globl pvm_user_retu
pvm_user_retu:
    syscall
    jmp .Lruntime_unhandled
.size pvm_restore_user_registers, . - pvm_restore_user_registers

.section .bss.pvm.user_entry_stack,"aw",@nobits
.balign 4096
    .zero 4096
.globl pvm_user_entry_stack_end
.hidden pvm_user_entry_stack_end
pvm_user_entry_stack_end:

.section .note.GNU-stack,"",@progbits
