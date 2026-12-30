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

// Compare ordinary memory without SIMD or a stack frame. Never load past
// either input, including a short tail at the end of a mapped page.
.p2align 4
.globl __wrap_memcmp
.type __wrap_memcmp, @function
__wrap_memcmp:
    xorl %ecx, %ecx
    cmpq $8, %rdx
    jb .Lcmp_tail

    // Keep the offset of the last possible full word in rdx.
    subq $8, %rdx
.Lcmp_words:
    movq (%rdi,%rcx), %rax
    xorq (%rsi,%rcx), %rax
    jne .Lcmp_word_diff
    addq $8, %rcx
    cmpq %rdx, %rcx
    jbe .Lcmp_words
    addq $8, %rdx
.Lcmp_tail:
    xorl %eax, %eax
    cmpq %rdx, %rcx
    je .Lcmp_done
.Lcmp_bytes:
    movzbl (%rdi,%rcx), %eax
    movzbl (%rsi,%rcx), %r8d
    subl %r8d, %eax
    jne .Lcmp_done
    incq %rcx
    cmpq %rdx, %rcx
    jb .Lcmp_bytes
.Lcmp_done:
    ret

.Lcmp_word_diff:
    // On little endian x86 the lowest differing bit identifies the
    // first unequal byte. Return the unsigned byte difference.
    bsfq %rax, %rax
    shrq $3, %rax
    addq %rax, %rcx
    movzbl (%rdi,%rcx), %eax
    movzbl (%rsi,%rcx), %r8d
    subl %r8d, %eax
    ret
.size __wrap_memcmp, .-__wrap_memcmp

.section .note.GNU-stack,"",@progbits
