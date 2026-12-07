#include <gtest/gtest.h>

#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <sys/ucontext.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SS_AUTODISARM
#define SS_AUTODISARM (1U << 31)
#endif

namespace {

constexpr size_t kAltStackSize = 64 * 1024;
alignas(16) uint8_t g_alt_stack[kAltStackSize];
volatile uintptr_t g_handler_sp = 0;
volatile int g_handler_ss_flags = -1;
volatile int g_handler_sigaltstack_errno = 0;

bool ptr_in_alt_stack(uintptr_t ptr) {
    uintptr_t begin = reinterpret_cast<uintptr_t>(g_alt_stack);
    uintptr_t end = begin + kAltStackSize;
    return ptr >= begin && ptr < end;
}

void corrupt_fpstate_handler(int, siginfo_t*, void* raw_ucontext) {
#if defined(__x86_64__)
    auto* ctx = reinterpret_cast<ucontext_t*>(raw_ucontext);
    if (ctx == nullptr || ctx->uc_mcontext.fpregs == nullptr) {
        _exit(2);
    }

    auto* fpstate = reinterpret_cast<volatile uint8_t*>(ctx->uc_mcontext.fpregs);
    for (size_t i = 0; i < 32; ++i) {
        fpstate[i] = 0xff;
    }
#else
    (void)raw_ucontext;
    _exit(3);
#endif
}

void run_corrupt_sigreturn_child() {
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = corrupt_fpstate_handler;
    sigemptyset(&action.sa_mask);
    action.sa_flags = SA_SIGINFO;

    if (sigaction(SIGUSR1, &action, nullptr) != 0) {
        _exit(4);
    }

    if (raise(SIGUSR1) != 0) {
        _exit(5);
    }

    _exit(6);
}

void autodisarm_handler(int) {
    uint8_t marker = 0;
    g_handler_sp = reinterpret_cast<uintptr_t>(&marker);

    stack_t current {};
    if (sigaltstack(nullptr, &current) != 0) {
        g_handler_sigaltstack_errno = errno;
        _exit(20);
    }
    g_handler_ss_flags = current.ss_flags;
}

void run_autodisarm_child() {
    stack_t ss {};
    ss.ss_sp = g_alt_stack;
    ss.ss_size = sizeof(g_alt_stack);
    ss.ss_flags = SS_AUTODISARM;
    if (sigaltstack(&ss, nullptr) != 0) {
        _exit(21);
    }

    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = autodisarm_handler;
    sigemptyset(&action.sa_mask);
    action.sa_flags = SA_ONSTACK;
    if (sigaction(SIGUSR1, &action, nullptr) != 0) {
        _exit(22);
    }

    if (raise(SIGUSR1) != 0) {
        _exit(23);
    }

    if (!ptr_in_alt_stack(g_handler_sp)) {
        _exit(24);
    }
    if (g_handler_sigaltstack_errno != 0) {
        _exit(25);
    }
    if ((g_handler_ss_flags & SS_DISABLE) == 0) {
        _exit(26);
    }

    stack_t restored {};
    if (sigaltstack(nullptr, &restored) != 0) {
        _exit(27);
    }
    if (restored.ss_sp != g_alt_stack || restored.ss_size != sizeof(g_alt_stack)) {
        _exit(28);
    }
    if ((restored.ss_flags & SS_AUTODISARM) == 0 || (restored.ss_flags & SS_DISABLE) != 0) {
        _exit(29);
    }

    stack_t disable {};
    disable.ss_flags = SS_DISABLE;
    sigaltstack(&disable, nullptr);
    _exit(0);
}

void invalid_uc_stack_handler(int, siginfo_t*, void* raw_ucontext) {
    auto* ctx = reinterpret_cast<ucontext_t*>(raw_ucontext);
    if (ctx == nullptr) {
        _exit(30);
    }
    ctx->uc_stack.ss_flags = 0x400;
}

void run_invalid_uc_stack_child() {
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = invalid_uc_stack_handler;
    sigemptyset(&action.sa_mask);
    action.sa_flags = SA_SIGINFO;
    if (sigaction(SIGUSR2, &action, nullptr) != 0) {
        _exit(31);
    }

    if (raise(SIGUSR2) != 0) {
        _exit(32);
    }

    _exit(0);
}

#if defined(__x86_64__)
extern "C" char fp_fault_x87[], fp_resume_x87[], fp_fault_simd[], fp_resume_simd[];

const char* g_math_fault_ip;
const char* g_math_resume_ip;
volatile sig_atomic_t g_math_signal_count;
constexpr uint16_t kDivideByZeroStatus = 1U << 2;
constexpr uint32_t kSimdDivideByZeroMask = 1U << 9;

void math_fault_handler(int signal, siginfo_t* info, void* raw_ucontext) {
    auto* ctx = static_cast<ucontext_t*>(raw_ucontext);
    if (signal != SIGFPE || info->si_code != FPE_FLTDIV || info->si_addr != g_math_fault_ip) {
        _exit(41);
    }
    if (ctx->uc_mcontext.gregs[REG_RIP] != reinterpret_cast<intptr_t>(g_math_fault_ip) ||
        ctx->uc_mcontext.fpregs == nullptr || g_math_signal_count != 0) {
        _exit(42);
    }
    const auto* state = reinterpret_cast<const unsigned char*>(ctx->uc_mcontext.fpregs);
    if (g_math_fault_ip == fp_fault_x87) {
        if ((state[0] & kDivideByZeroStatus) || !(state[2] & kDivideByZeroStatus)) {
            _exit(45);
        }
    } else if ((state[25] & (kSimdDivideByZeroMask >> 8)) || !(state[24] & kDivideByZeroStatus)) {
        _exit(45);
    }
    ctx->uc_mcontext.gregs[REG_RIP] = reinterpret_cast<intptr_t>(g_math_resume_ip);
    g_math_signal_count = 1;
}

__attribute__((noinline, noclone)) void x87_divide_by_zero() {
    uint16_t saved_control;
    asm volatile("fnstcw %0" : "=m"(saved_control));
    const uint16_t control = saved_control & ~kDivideByZeroStatus;
    const double zero = 0;
    uint16_t restored_control;
    uint16_t restored_status;
    asm volatile(
        "fnclex\n\t"
        "fldcw %[control]\n\t"
        "fld1\n\t"
        "fdivl %[zero]\n\t"
        ".globl fp_fault_x87, fp_resume_x87\n\t"
        "fp_fault_x87: fwait\n\t"
        "fp_resume_x87: fnstsw %[status]\n\t"
        "fnstcw %[restored]\n\t"
        "fnclex\n\t"
        "fstp %%st(0)\n\t"
        "fldcw %[saved]"
        : [status] "=m"(restored_status), [restored] "=m"(restored_control)
        : [control] "m"(control), [zero] "m"(zero), [saved] "m"(saved_control)
        : "st", "memory");
    if (restored_control != control || !(restored_status & kDivideByZeroStatus)) {
        _exit(46);
    }
}

__attribute__((noinline, noclone)) void simd_divide_by_zero() {
    uint32_t saved_mxcsr;
    asm volatile("stmxcsr %0" : "=m"(saved_mxcsr));
    const uint32_t mxcsr = saved_mxcsr & ~(0x3fU | kSimdDivideByZeroMask);
    const double numerator = 1;
    uint32_t restored_mxcsr;
    asm volatile(
        "ldmxcsr %[mxcsr]\n\t"
        "movsd %[numerator], %%xmm0\n\t"
        "xorpd %%xmm1, %%xmm1\n\t"
        ".globl fp_fault_simd, fp_resume_simd\n\t"
        "fp_fault_simd: divsd %%xmm1, %%xmm0\n\t"
        "fp_resume_simd: stmxcsr %[restored]\n\t"
        "ldmxcsr %[saved]"
        : [restored] "=m"(restored_mxcsr)
        : [mxcsr] "m"(mxcsr), [numerator] "m"(numerator), [saved] "m"(saved_mxcsr)
        : "xmm0", "xmm1", "memory");
    if (restored_mxcsr != (mxcsr | kDivideByZeroStatus)) {
        _exit(46);
    }
}

void expect_math_fault(void (*trigger)(), const char* fault, const char* resume) {
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        g_math_fault_ip = fault;
        g_math_resume_ip = resume;
        struct sigaction action {};
        sigemptyset(&action.sa_mask);
        action.sa_sigaction = math_fault_handler;
        action.sa_flags = SA_SIGINFO;
        if (sigaction(SIGFPE, &action, nullptr) != 0) {
            _exit(43);
        }
        trigger();
        _exit(g_math_signal_count == 1 ? 0 : 44);
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status)) << "child killed by signal " << WTERMSIG(status);
    EXPECT_EQ(0, WEXITSTATUS(status));
}
#endif

}  // namespace

#if defined(__x86_64__)
TEST(SignalFpstateSigreturn, X87DivideByZeroReportsFaultAndResumes) {
    expect_math_fault(x87_divide_by_zero, fp_fault_x87, fp_resume_x87);
}

TEST(SignalFpstateSigreturn, SimdDivideByZeroReportsFaultAndResumes) {
    expect_math_fault(simd_divide_by_zero, fp_fault_simd, fp_resume_simd);
}
#endif

TEST(SignalFpstateSigreturn, InvalidMxcsrKillsProcessWithoutKernelFault) {
    pid_t child = fork();
    ASSERT_GE(child, 0);

    if (child == 0) {
        run_corrupt_sigreturn_child();
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFSIGNALED(status)) << "child exited with status " << WEXITSTATUS(status);
    EXPECT_EQ(SIGSEGV, WTERMSIG(status));
}

TEST(SignalFpstateSigreturn, SigaltstackAcceptsOnstackInstallFlag) {
    stack_t ss {};
    ss.ss_sp = g_alt_stack;
    ss.ss_size = sizeof(g_alt_stack);
    ss.ss_flags = SS_ONSTACK;
    ASSERT_EQ(0, sigaltstack(&ss, nullptr)) << strerror(errno);

    stack_t disable {};
    disable.ss_flags = SS_DISABLE;
    ASSERT_EQ(0, sigaltstack(&disable, nullptr)) << strerror(errno);

    ss.ss_flags = SS_ONSTACK | SS_AUTODISARM;
    ASSERT_EQ(0, sigaltstack(&ss, nullptr)) << strerror(errno);
    ASSERT_EQ(0, sigaltstack(&disable, nullptr)) << strerror(errno);
}

TEST(SignalFpstateSigreturn, AutodisarmResetsDuringHandlerAndRestoresOnSigreturn) {
    pid_t child = fork();
    ASSERT_GE(child, 0);

    if (child == 0) {
        run_autodisarm_child();
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status)) << "child killed by signal " << WTERMSIG(status);
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(SignalFpstateSigreturn, InvalidUcStackRestoreErrorIsIgnored) {
    pid_t child = fork();
    ASSERT_GE(child, 0);

    if (child == 0) {
        run_invalid_uc_stack_child();
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status)) << "child killed by signal " << WTERMSIG(status);
    EXPECT_EQ(0, WEXITSTATUS(status));
}

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
