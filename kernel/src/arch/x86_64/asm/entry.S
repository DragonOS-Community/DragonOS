#include <common/asm.h>
.code64
//.section .text

R15 =   0x00
R14 =   0x08
R13 =   0x10
R12 =   0x18
R11 =   0x20
R10 =   0x28
R9  =   0x30
R8  =   0x38
RBX =   0x40
RCX =   0x48
RDX =   0x50
RSI =   0x58
RDI	=	0x60
RBP	=	0x68
DS	=	0x70
ES	=	0x78
RAX	=	0x80
FUNC	=	0x88
ERRCODE	=	0x90
// 以下几个字段，在中断产生时，由处理器压入栈内
RIP	    =	0x98
CS	    =	0xa0
RFLAGS	=	0xa8
OLD_RSP	=	0xb0
OLDSS	=	0xb8

// DS/ES are user-controlled through ptrace. Linux accepts selectors with RPL3
// even when the descriptor does not exist, so restore them with the same
// exception-table clearing semantics used by the FS/GS context switch.
.macro RESTORE_DATA_SEGMENT segment
    popq %rax
.Lload_\segment\()_\@:
    movq %rax, %\segment
    jmp .Lload_\segment\()_done_\@
.Lload_\segment\()_fixup_\@:
    movq $0, %rax
    movq %rax, %\segment
.Lload_\segment\()_done_\@:
    .pushsection __ex_table, "a"
    .balign 8
    .quad .Lload_\segment\()_\@ - .
    .quad .Lload_\segment\()_fixup_\@ - . + 8
    .popsection
.endm

// Only native IDT setup references this section. Keep the PVM entry separate.
.pushsection .text.native_irq,"ax",@progbits
.balign 64
ENTRY(native_irq_entries)
    .set .Lvector, 32
    .rept 256 - 32
        // PUSH imm8 sign extends. Recover the unsigned vector below.
        .byte 0x6a, .Lvector
        jmp .Lnative_irq_common
        .balign 8, 0xcc
        .set .Lvector, .Lvector + 1
    .endr
ENTRY(native_irq_entries_end)

.Lnative_irq_common:
    cld
    pushq %rax
    pushq %rax
    movq %es, %rax
    pushq %rax
    movq %ds, %rax
    pushq %rax
    pushq %rbp
    pushq %rdi
    pushq %rsi
    pushq %rdx
    pushq %rcx
    pushq %rbx
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    movl $0x10, %edx
    movw %dx, %ds
    movw %dx, %es

    // The slot holds the vector only until the interrupted frame is complete.
    movzbl ERRCODE(%rsp), %esi
    movq $-1, ERRCODE(%rsp)
    movq %rsp, %rdi
    call x86_64_do_irq
    cli
    testb $3, CS(%rsp)
    jz Restore_all
    jmp ret_from_intr
.popsection

Restore_all:
    // === 恢复调用现场 ===
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rbx
    popq %rcx
    popq %rdx
    popq %rsi
    popq %rdi
    popq %rbp

    RESTORE_DATA_SEGMENT ds
    RESTORE_DATA_SEGMENT es

    popq %rax
    addq $0x10, %rsp // 弹出变量FUNC和errcode
    
.Lnative_user_iret:
    iretq

ret_from_exception:
    // === 从中断中返回 ===

ENTRY(ret_from_intr)

    // 进入信号处理流程
    cli

    // 将原本要返回的栈帧的栈指针传入irqentry_exit的第一个参数
    movq %rsp, %rdi
    callq irqentry_exit
    cli

__entry_ret_from_intr_before_gs_check_2:
    push %rcx
    addq $8, %rsp
    movq CS(%rsp), %rcx
    subq $8, %rsp
    andq $0x3, %rcx
    cmpq $0x3, %rcx

    jne __entry_ret_from_intr_after_gs_check_2
    swapgs

__entry_ret_from_intr_after_gs_check_2:
    popq %rcx

    // 恢复寄存器
    jmp Restore_all

    
Err_Code:

    // ===== 有错误码的情况下，保存寄存器并跳转服务程序
    pushq	%rax
	movq	%es,	%rax
	pushq	%rax
	movq	%ds,	%rax
	pushq	%rax
	xorq	%rax,	%rax

	pushq	%rbp
	pushq	%rdi
	pushq	%rsi
	pushq	%rdx
	pushq	%rcx
	pushq	%rbx
	pushq	%r8
	pushq	%r9
	pushq	%r10
	pushq	%r11
	pushq	%r12
	pushq	%r13
	pushq	%r14
	pushq	%r15

    cld
    
    movq FUNC(%rsp), %rdx
    
    movq $0x10, %rdi    // 加载内核段的地址
    movq %rdi, %ds
    movq %rdi, %es

    movq %rsp, %rdi // 把栈指针装入rdi，作为函数的第一个的参数

    // Ordinary user exceptions are the hot path. Like Linux error_entry,
    // inspect the fault frame's privilege first and only compare return-site
    // labels for a kernel-mode exception that may have been raised by iretq.
    movq CS(%rdi), %rax
    andq $3, %rax
    cmpq $3, %rax
    je .Lerror_entry_from_user

    // An iretq fault arrives while CPL is still 0, immediately below the
    // original five-word user return frame, and after swapgs selected user GS.
    // Rebuild this TrapFrame as a user exception, as Linux fixup_bad_iret does,
    // so #GP/#NP/#SS are delivered to the tracee with the original selectors.
    leaq .Lnative_user_iret(%rip), %rax
    cmpq %rax, RIP(%rdi)
    je .Lfixup_bad_user_iret
    leaq .Lsyscall_user_iret(%rip), %rax
    cmpq %rax, RIP(%rdi)
    jne .Lerror_entry_from_kernel

.Lfixup_bad_user_iret:
    // OLD_RSP is the fault frame's saved kernel stack pointer. It points at
    // the original five-word IRET target, matching Linux fixup_bad_iret().
    movq OLD_RSP(%rdi), %rax
    movq 0x8(%rax), %rcx
    andq $3, %rcx
    cmpq $3, %rcx
    jne .Lerror_entry_from_kernel
    swapgs
    movq 0x0(%rax), %rcx
    movq %rcx, RIP(%rdi)
    movq 0x8(%rax), %rcx
    movq %rcx, CS(%rdi)
    movq 0x10(%rax), %rcx
    movq %rcx, RFLAGS(%rdi)
    movq 0x18(%rax), %rcx
    movq %rcx, OLD_RSP(%rdi)
    movq 0x20(%rax), %rcx
    movq %rcx, OLDSS(%rdi)
    pushq %rcx
    jmp __entry_err_code_after_gs_check_1

.Lerror_entry_from_user:
    swapgs
.Lerror_entry_from_kernel:
    pushq %rcx

__entry_err_code_after_gs_check_1:
    popq %rcx

    // Make RCU watch user-origin entries before high-level kernel code.
    movq %rsp, %rdi
    callq irqentry_enter
    // irqentry_enter follows the SysV ABI and may clobber argument registers.
    // Preserve the original exception code in the frame until after it
    // returns, then establish the handler ABI and orig_rax sentinel together.
    movq ERRCODE(%rsp), %rsi
    movq $-1, ERRCODE(%rsp)
    movq FUNC(%rsp), %rdx
    movq %rsp, %rdi
    callq *%rdx //调用服务程序 带*号表示调用的是绝对地址

__entry_err_code_to_ret_from_exception:
    jmp ret_from_exception


// 0 #DE 除法错误
ENTRY(trap_divide_error)
    
    pushq $-1    // #DE has no error code; push -1 as the orig_rax sentinel (matching Linux: not a syscall)
    pushq %rax  // 先将rax入栈
    leaq do_divide_error(%rip), %rax    // 获取中断服务程序的地址
    
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 1 #DB 调试异常
ENTRY(trap_debug)
    pushq $-1
    pushq %rax  
    leaq do_debug(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 2 不可屏蔽中断
ENTRY(trap_nmi)
    // 不可屏蔽中断不是异常，而是一个外部中断，不会产生错误码
    // 应执行中断处理流程
    pushq $0  //占位err_code

    pushq %rax
    leaq do_nmi(%rip), %rax
    xchgq %rax, (%rsp)
    jmp Err_Code

// 3 #BP 断点异常
ENTRY(trap_int3)
    pushq $-1
    pushq %rax
    leaq do_int3(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 4 #OF 溢出异常
ENTRY(trap_overflow)
    pushq $-1    // #OF has no error code; orig_rax sentinel
    pushq %rax
    leaq do_overflow(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 5 #BR 越界异常
ENTRY(trap_bounds)
    pushq $-1    // #BR has no error code; orig_rax sentinel
    pushq %rax
    leaq do_bounds(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 6 #UD 无效/未定义的机器码
ENTRY(trap_undefined_opcode)
    pushq $-1    // #UD has no error code; orig_rax sentinel
    pushq %rax
    leaq do_undefined_opcode(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 7 #NM 设备异常（FPU不存在）
ENTRY(trap_dev_not_avaliable)
    pushq $-1    // #NM has no error code; orig_rax sentinel
    pushq %rax
    leaq do_dev_not_avaliable(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 8 #DF 双重错误
ENTRY(trap_double_fault)
    // IST supplies a complete hardware frame even when the interrupted stack
    // is unusable. Never enter ordinary error_entry, bad-IRET fixup, RCU or
    // task-state handling here. The fatal handler needs no GS/PCB state.
    cld
    movq %rsp, %rdi
    andq $-16, %rsp
    callq do_double_fault
    ud2

// 9 协处理器越界（保留）
ENTRY(trap_coprocessor_segment_overrun)
    pushq $-1    // no error code; orig_rax sentinel
    pushq %rax
    leaq do_coprocessor_segment_overrun(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 10 #TS 无效的TSS段
ENTRY(trap_invalid_TSS)
    // === 不正确的任务状态段 #TS ==
    // 有错误码,处理器已经自动在异常处理程序栈中压入错误码
    pushq %rax
    leaq do_invalid_TSS(%rip), %rax
    xchgq %rax, (%rsp)
    jmp Err_Code

// 11 #NP 段不存在
ENTRY(trap_segment_not_exists)
    pushq %rax
    leaq do_segment_not_exists(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 12 #SS 段错误
ENTRY(trap_stack_segment_fault)
    pushq %rax
    leaq do_stack_segment_fault(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 13 #GP 通用保护性异常
ENTRY(trap_general_protection)
    pushq %rax
    leaq do_general_protection(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 14 #PF 页错误
ENTRY(trap_page_fault)
    // === 页故障 #PF ==
    // 有错误码
    pushq %rax
    leaq do_page_fault(%rip), %rax
    xchgq %rax, (%rsp)
    jmp Err_Code

// 15 Intel保留，请勿使用

// 16 #MF X87 FPU错误（计算错误）
ENTRY(trap_x87_FPU_error)
    pushq $-1    // #MF has no error code; orig_rax sentinel
    pushq %rax
    leaq do_x87_FPU_error(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 17 #AC 对齐检测
ENTRY(trap_alignment_check)
    pushq %rax
    leaq do_alignment_check(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 18 #MC 机器检测
ENTRY(trap_machine_check)
    pushq $-1    // #MC has no error code; orig_rax sentinel
    pushq %rax
    leaq do_machine_check(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 19 #XM SIMD浮点异常
ENTRY(trap_SIMD_exception)
    pushq $-1    // #XM has no error code; orig_rax sentinel
    pushq %rax
    leaq do_SIMD_exception(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// 20 #VE 虚拟化异常
ENTRY(trap_virtualization_exception)
    pushq $-1    // #VE has no error code; orig_rax sentinel
    pushq %rax
    leaq do_virtualization_exception(%rip), %rax    // 获取中断服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code



// 系统调用入口
// 0x80 系统调用门
ENTRY(syscall_int)
    pushq $0
    pushq %rax
    leaq syscall_handler(%rip), %rax    // 获取系统调用服务程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

// irq模块初始化后的ignore_int入点
ENTRY(ignore_int)
    pushq $0
    pushq %rax
    leaq ignore_int_handler(%rip), %rax    // 获取ignore处理程序的地址
    xchgq %rax, (%rsp)  // 把FUNC的地址换入栈中
    jmp Err_Code

ENTRY(syscall_64)
    // 切换用户栈和内核栈
    cli
    swapgs
    movq %rsp, %gs:0x8
    movq %gs:0x0, %rsp
    
    pushq $43       // USER_DS
    pushq %gs:0x8   // rsp
    pushq %r11      // RFLAGS
    pushq $51       // USER_CS
    pushq %rcx      // RIP
    pushq $0        // error code占位

    pushq %rax
    leaq syscall_handler(%rip), %rax // FUNC
    xchgq %rax, (%rsp)

    pushq %rax      // rax
    
    movq %es, %rax
    pushq %rax      // es
    movq %ds, %rax
    pushq %rax      // ds
    xorq %rax, %rax

    pushq	%rbp
	pushq	%rdi
	pushq	%rsi
	pushq	%rdx
	pushq	%rcx
	pushq	%rbx
	pushq	%r8
	pushq	%r9
	pushq	%r10
	pushq	%r11
	pushq	%r12
	pushq	%r13
	pushq	%r14
	pushq	%r15

    cld

    xorq %rsi, %rsi
    movq FUNC(%rsp), %rdx

    movq %rsp, %rdi // 把栈指针装入rdi，作为函数的第一个的参数

    callq irqentry_enter
    movq %rsp, %rdi
    movq FUNC(%rsp), %rdx
    sti
    callq *%rdx //调用服务程序

    // 将原本要返回的栈帧的栈指针传入 irqentry_exit 的第一个参数
    movq %rsp, %rdi

    cli
    callq irqentry_exit
    
    // === 恢复调用现场 ===
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rbx
    popq %rcx
    popq %rdx
    popq %rsi
    popq %rdi
    popq %rbp

    RESTORE_DATA_SEGMENT ds
    RESTORE_DATA_SEGMENT es

    popq %rax
    addq $0x10, %rsp    // 弹出变量FUNC和errcode

    cmpq (%rsp), %rcx
    jne .L_syscall_must_use_iret
    cmpq 0x10(%rsp), %r11
    jne .L_syscall_must_use_iret
    cmpq $51, 0x8(%rsp)     // USER_CS
    jne .L_syscall_must_use_iret
    cmpq $43, 0x20(%rsp)    // USER_DS / user SS
    jne .L_syscall_must_use_iret

    popq %rcx           // pop rip到rcx

    addq $0x8, %rsp     // 弹出cs
    popq %r11           // pop rflags到r11
    popq %rsp           // Restore rsp

    swapgs
    sysretq

// 适用于 sigreturn, ptrace, 或任何修改了上下文的情况
// 此时栈结构完美符合 iretq 要求: [RIP, CS, RFLAGS, RSP, SS]
.L_syscall_must_use_iret: 
    swapgs
.Lsyscall_user_iret:
    iretq
