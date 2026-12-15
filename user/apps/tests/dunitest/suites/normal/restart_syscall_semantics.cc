#include <gtest/gtest.h>

#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <sys/syscall.h>
#if defined(__x86_64__)
#include <sys/ucontext.h>
#endif
#include <time.h>
#include <unistd.h>

#ifndef SYS_restart_syscall
#if defined(__x86_64__)
#define SYS_restart_syscall 219
#elif defined(__riscv) || defined(__loongarch64)
#define SYS_restart_syscall 128
#else
#error "SYS_restart_syscall is not defined for this architecture"
#endif
#endif

#ifndef SYS_clock_nanosleep
#if defined(__x86_64__)
#define SYS_clock_nanosleep 230
#elif defined(__riscv) || defined(__loongarch64)
#define SYS_clock_nanosleep 115
#else
#error "SYS_clock_nanosleep is not defined for this architecture"
#endif
#endif

namespace {

volatile sig_atomic_t g_signal_count = 0;

void SignalHandler(int) {
    ++g_signal_count;
}

struct SignalAfterArgs {
    pthread_t target;
    int signo;
    int send_result;
};

void* SendSignalAfterDelay(void* raw_args) {
    auto* args = static_cast<SignalAfterArgs*>(raw_args);
    timespec delay {};
    delay.tv_nsec = 100 * 1000 * 1000;
    nanosleep(&delay, nullptr);
    args->send_result = pthread_kill(args->target, args->signo);
    return nullptr;
}

long RawClockNanosleep(clockid_t clockid, int flags, const timespec* request,
                       timespec* remain) {
    return syscall(SYS_clock_nanosleep, static_cast<int>(clockid), flags, request,
                   remain);
}

}  // namespace

#if defined(__x86_64__)
TEST(RestartSyscallSemantics, LargeSuccessfulOffsetIsNotARestartCode) {
    int fd = static_cast<int>(syscall(SYS_memfd_create, "restart-offset", 0));
    ASSERT_GE(fd, 0);

    // The low word alone looks like -ERESTART_RESTARTBLOCK.
    constexpr off_t offset = (off_t{1} << 32) - 516;
    EXPECT_EQ(offset, lseek(fd, offset, SEEK_SET));
    EXPECT_EQ(0, close(fd));
}

TEST(RestartSyscallSemantics, SigreturnPreservesRestoredAccumulator) {
    struct sigaction action {}, saved {};
    action.sa_flags = SA_SIGINFO;
    action.sa_sigaction = [](int, siginfo_t*, void* context) {
        static_cast<ucontext_t*>(context)->uc_mcontext.gregs[REG_RAX] = -516;
    };
    sigemptyset(&action.sa_mask);
    ASSERT_EQ(0, sigaction(SIGUSR1, &action, &saved));

    // Read the raw result immediately after signal return, before libc
    // converts a negative register value into errno.
    long result = SYS_tgkill;
    const long tid = syscall(SYS_gettid);
    const long pid = getpid();
    asm volatile("syscall" : "+a"(result) : "D"(pid), "S"(tid), "d"(SIGUSR1)
                 : "rcx", "r11", "memory", "cc");
    EXPECT_EQ(0, sigaction(SIGUSR1, &saved, nullptr));
    EXPECT_EQ(-516, result);
}
#endif

TEST(RestartSyscallSemantics, DirectCallWithoutRestartBlockReturnsEintr) {
    errno = 0;
    long ret = syscall(SYS_restart_syscall);

    EXPECT_EQ(-1, ret);
    EXPECT_EQ(EINTR, errno) << "restart_syscall returned ret=" << ret
                            << ", errno=" << errno << " (" << strerror(errno)
                            << ")";
}

TEST(RestartSyscallSemantics, RestartBlockDeliveredHandlerReturnsEintrEvenWithSaRestart) {
    struct sigaction action {};
    struct sigaction old_action {};
    action.sa_handler = SignalHandler;
    sigemptyset(&action.sa_mask);
    action.sa_flags = SA_RESTART;
    ASSERT_EQ(0, sigaction(SIGUSR1, &action, &old_action))
        << "sigaction failed: errno=" << errno << " (" << strerror(errno) << ")";

    g_signal_count = 0;
    SignalAfterArgs args {};
    args.target = pthread_self();
    args.signo = SIGUSR1;
    args.send_result = -1;

    pthread_t sender;
    ASSERT_EQ(0, pthread_create(&sender, nullptr, SendSignalAfterDelay, &args));

    errno = 0;
    timespec request {};
    request.tv_sec = 2;
    timespec remain {};
    long ret = RawClockNanosleep(CLOCK_REALTIME, 0, &request, &remain);
    int saved_errno = errno;

    ASSERT_EQ(0, pthread_join(sender, nullptr));

    EXPECT_EQ(0, args.send_result);
    EXPECT_EQ(1, g_signal_count);
    EXPECT_EQ(-1, ret);
    EXPECT_EQ(EINTR, saved_errno)
        << "clock_nanosleep returned ret=" << ret << ", errno=" << saved_errno
        << " (" << strerror(saved_errno) << "), remain={" << remain.tv_sec << ", "
        << remain.tv_nsec << "}";

    errno = 0;
    long restart_ret = syscall(SYS_restart_syscall);
    int restart_errno = errno;
    EXPECT_EQ(-1, restart_ret);
    EXPECT_EQ(EINTR, restart_errno)
        << "stale restart block was consumed after signal handler returned";

    EXPECT_EQ(0, sigaction(SIGUSR1, &old_action, nullptr));
}

template <typename Sleep>
static void CheckInterruptedSleep(Sleep sleep_call) {
    struct sigaction action {};
    struct sigaction old_action {};
    action.sa_handler = SignalHandler;
    sigemptyset(&action.sa_mask);
    action.sa_flags = SA_RESTART;
    ASSERT_EQ(0, sigaction(SIGUSR1, &action, &old_action))
        << "sigaction failed: errno=" << errno << " (" << strerror(errno) << ")";

    g_signal_count = 0;
    SignalAfterArgs args {};
    args.target = pthread_self();
    args.signo = SIGUSR1;
    args.send_result = -1;

    pthread_t sender;
    ASSERT_EQ(0, pthread_create(&sender, nullptr, SendSignalAfterDelay, &args));

    timespec started {};
    timespec finished {};
    ASSERT_EQ(0, clock_gettime(CLOCK_MONOTONIC, &started));

    timespec request {};
    request.tv_sec = 2;
    timespec remain {};
    remain.tv_sec = 123;
    remain.tv_nsec = 456;
    errno = 0;
    const long ret = sleep_call(&request, &remain);
    int saved_errno = errno;

    ASSERT_EQ(0, clock_gettime(CLOCK_MONOTONIC, &finished));
    ASSERT_EQ(0, pthread_join(sender, nullptr));

    const int64_t elapsed_ns =
        (finished.tv_sec - started.tv_sec) * 1000000000LL +
        (finished.tv_nsec - started.tv_nsec);
    const int64_t remain_ns =
        remain.tv_sec * 1000000000LL + remain.tv_nsec;

    EXPECT_EQ(0, args.send_result);
    EXPECT_EQ(1, g_signal_count);
    EXPECT_EQ(-1, ret);
    EXPECT_EQ(EINTR, saved_errno)
        << "nanosleep returned errno=" << saved_errno << " ("
        << strerror(saved_errno) << "), remain={" << remain.tv_sec << ", "
        << remain.tv_nsec << "}";
    EXPECT_GE(remain.tv_sec, 0);
    EXPECT_GE(remain.tv_nsec, 0);
    EXPECT_LT(remain.tv_nsec, 1000000000L);
    EXPECT_GT(remain_ns, 0);
    EXPECT_LT(remain_ns, 2000000000LL);
    EXPECT_GE(elapsed_ns, 0);
    // The measured interval brackets the call, including signal delivery.
    EXPECT_GE(elapsed_ns + remain_ns, 2000000000LL);
    EXPECT_LE(elapsed_ns + remain_ns, 2250000000LL);
    EXPECT_LT(elapsed_ns, 1500000000LL)
        << "interrupted nanosleep appears to have restarted the full duration";

    EXPECT_EQ(0, sigaction(SIGUSR1, &old_action, nullptr));
}

TEST(RestartSyscallSemantics, NanosleepInterruptionReportsRemainingFromOriginalDeadline) {
    CheckInterruptedSleep(nanosleep);
}

#ifdef SYS_nanosleep
// libc may implement nanosleep through clock_nanosleep.
TEST(RestartSyscallSemantics, RawNanosleepReportsRemainingFromOriginalDeadline) {
    CheckInterruptedSleep([](const timespec* request, timespec* remaining) {
        return syscall(SYS_nanosleep, request, remaining);
    });
}
#endif

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
