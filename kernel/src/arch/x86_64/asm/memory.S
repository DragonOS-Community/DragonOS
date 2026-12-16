// Native links retain the compiler builtins as __real_* for early boot
// and CPUs without enhanced REP. Preserve all arguments on the tail jump.
.text
.p2align 4
.globl __wrap_memcpy
.type __wrap_memcpy, @function
__wrap_memcpy:
    cmpb $0, X86_ERMS(%rip)
    je __real_memcpy
    movq %rdi, %rax
    movq %rdx, %rcx
    rep movsb
    ret
.size __wrap_memcpy, .-__wrap_memcpy

.p2align 4
.globl __wrap_memset
.type __wrap_memset, @function
__wrap_memset:
    cmpb $0, X86_ERMS(%rip)
    je __real_memset
    movq %rdi, %r8
    movq %rdx, %rcx
    movl %esi, %eax
    rep stosb
    movq %r8, %rax
    ret
.size __wrap_memset, .-__wrap_memset

.section .note.GNU-stack,"",@progbits
