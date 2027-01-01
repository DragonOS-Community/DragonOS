#include <gtest/gtest.h>

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <time.h>
#include <unistd.h>

#include <algorithm>
#include <array>
#include <cstdint>
#include <cstdlib>
#include <limits>
#include <vector>

namespace {

class FdGuard {
  public:
    explicit FdGuard(int fd = -1) : fd_(fd) {}
    FdGuard(const FdGuard&) = delete;
    FdGuard& operator=(const FdGuard&) = delete;
    ~FdGuard() {
        if (fd_ >= 0) {
            close(fd_);
        }
    }

    int Get() const { return fd_; }

  private:
    int fd_;
};

class SignalStateGuard {
  public:
    SignalStateGuard(int signal_number, void (*handler)(int)) : signal_number_(signal_number) {
        struct sigaction action {};
        action.sa_handler = handler;
        sigemptyset(&action.sa_mask);
        action.sa_flags = 0;
        action_saved_ = sigaction(signal_number_, &action, &old_action_) == 0;
        mask_saved_ = sigprocmask(SIG_SETMASK, nullptr, &old_mask_) == 0;
    }

    SignalStateGuard(const SignalStateGuard&) = delete;
    SignalStateGuard& operator=(const SignalStateGuard&) = delete;
    ~SignalStateGuard() {
        if (mask_saved_) {
            sigprocmask(SIG_SETMASK, &old_mask_, nullptr);
        }
        if (action_saved_) {
            sigaction(signal_number_, &old_action_, nullptr);
        }
    }

    bool Ready() const { return action_saved_ && mask_saved_; }

  private:
    int signal_number_;
    bool action_saved_ = false;
    bool mask_saved_ = false;
    struct sigaction old_action_ {};
    sigset_t old_mask_ {};
};

volatile sig_atomic_t alarm_fired = 0;

void RecordAlarm(int) { alarm_fired = 1; }

void IgnoreSignal(int) {}

std::int64_t MonotonicMilliseconds() {
    struct timespec now {};
    EXPECT_EQ(clock_gettime(CLOCK_MONOTONIC, &now), 0);
    return static_cast<std::int64_t>(now.tv_sec) * 1000 + now.tv_nsec / 1000000;
}

void ExpectTimeoutElapsed(struct pollfd* fds, nfds_t nfds) {
    constexpr int kTimeoutMs = 50;
    constexpr std::int64_t kMinimumElapsedMs = 20;

    const std::int64_t start = MonotonicMilliseconds();
    ASSERT_EQ(poll(fds, nfds, kTimeoutMs), 0) << "poll failed with errno " << errno;
    const std::int64_t elapsed = MonotonicMilliseconds() - start;
    EXPECT_GE(elapsed, kMinimumElapsedMs);
}

TEST(SelectBitmaps, CopiesOnlyRequestedWords) {
    constexpr int calls[] = {
#ifdef SYS_select
        SYS_select,
#endif
        SYS_pselect6,
    };
    for (int nr : calls) {
        SCOPED_TRACE(nr);
        fd_set set;
        FD_ZERO(&set);
        FD_SET(127, &set);
        timespec zero{};
        EXPECT_EQ(0, syscall(nr, 1, &set, nullptr, nullptr, &zero, nullptr));
        EXPECT_TRUE(FD_ISSET(127, &set));
        FD_SET(0, &set);
        EXPECT_EQ(0, syscall(nr, 0, &set, nullptr, nullptr, &zero, nullptr));
        EXPECT_TRUE(FD_ISSET(0, &set));
    }
}

TEST(SelectBitmaps, RawCallAcceptsDescriptorsBeyondLibcSet) {
    constexpr int high = 1024;
    constexpr size_t bits = sizeof(unsigned long) * 8;
    struct rlimit original{};
    ASSERT_EQ(0, getrlimit(RLIMIT_NOFILE, &original));
    if (original.rlim_max <= high) GTEST_SKIP() << "requires a descriptor above FD_SETSIZE";
    int pipes[2];
    ASSERT_EQ(0, pipe(pipes));
    FdGuard source(pipes[0]);
    close(pipes[1]);
    if (original.rlim_cur <= high) {
        struct rlimit raised{high + 1, original.rlim_max};
        ASSERT_EQ(0, setrlimit(RLIMIT_NOFILE, &raised));
    }
    FdGuard fd(fcntl(source.Get(), F_DUPFD_CLOEXEC, high));
    if (original.rlim_cur <= high) ASSERT_EQ(0, setrlimit(RLIMIT_NOFILE, &original));
    ASSERT_GE(fd.Get(), high);
    std::vector<unsigned long> read_set(fd.Get() / bits + 1);
    const unsigned long bit = 1ul << (fd.Get() % bits);
    read_set.back() = bit;
    timespec zero{};
    EXPECT_EQ(1, syscall(SYS_pselect6, fd.Get() + 1, read_set.data(), nullptr, nullptr, &zero, nullptr));
    EXPECT_EQ(bit, read_set.back());
}

TEST(SelectBitmaps, HangupDoesNotEndAnUnrelatedWait) {
    int pipes[2];
    ASSERT_EQ(0, pipe(pipes));
    FdGuard reader(pipes[0]);
    close(pipes[1]);
    pollfd pfd{reader.Get(), 0, 0};
    ASSERT_EQ(1, poll(&pfd, 1, 0));
    EXPECT_NE(0, pfd.revents & POLLHUP);

    FdGuard timer(timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC));
    ASSERT_GE(timer.Get(), 0);
    fd_set read_set, except_set;
    FD_ZERO(&read_set);
    FD_ZERO(&except_set);
    FD_SET(reader.Get(), &except_set);
    FD_SET(timer.Get(), &read_set);
    itimerspec spec{};
    spec.it_value.tv_nsec = 50000000;
    ASSERT_EQ(0, timerfd_settime(timer.Get(), 0, &spec, nullptr));
    timespec limit{2, 0};
    EXPECT_EQ(1, syscall(SYS_pselect6, std::max(reader.Get(), timer.Get()) + 1,
                         &read_set, nullptr, &except_set, &limit, nullptr));
    EXPECT_TRUE(FD_ISSET(timer.Get(), &read_set));
    EXPECT_FALSE(FD_ISSET(reader.Get(), &except_set));
}

TEST(SelectBitmaps, UsesKernelSignalSetSize) {
    uint64_t mask[2]{};
    struct {
        const void* mask;
        size_t size;
    } arg{mask, sizeof(mask)};
    timespec zero{};
    EXPECT_EQ(-1, syscall(SYS_pselect6, 0, nullptr, nullptr, nullptr, &zero, &arg));
    EXPECT_EQ(EINVAL, errno);
    arg.mask = nullptr;
    EXPECT_EQ(0, syscall(SYS_pselect6, 0, nullptr, nullptr, nullptr, &zero, &arg));
}

TEST(PollTimeoutSemantics, PpollValidatesTimeoutAndMaskBeforeDescriptors) {
    timespec invalid{-1, 0};
    EXPECT_EQ(-1, syscall(SYS_ppoll, nullptr, 1, &invalid, nullptr, 0));
    EXPECT_EQ(EINVAL, errno);

    uint64_t mask = 0;
    timespec zero{};
    EXPECT_EQ(-1, syscall(SYS_ppoll, nullptr, 1, &zero, &mask, 1));
    EXPECT_EQ(EINVAL, errno);

    SignalStateGuard guard(SIGUSR1, IgnoreSignal);
    ASSERT_TRUE(guard.Ready());
    sigset_t blocked;
    sigemptyset(&blocked);
    sigaddset(&blocked, SIGUSR1);
    ASSERT_EQ(0, sigprocmask(SIG_BLOCK, &blocked, nullptr));
    EXPECT_EQ(-1, syscall(SYS_ppoll, nullptr, 1, &zero, &mask, sizeof(mask)));
    EXPECT_EQ(EFAULT, errno);
    sigset_t after;
    ASSERT_EQ(0, sigprocmask(SIG_SETMASK, nullptr, &after));
    EXPECT_EQ(1, sigismember(&after, SIGUSR1));
}

TEST(PollTimeoutSemantics, NegativeDescriptorsStillWaitForTimeout) {
    std::array<struct pollfd, 3> fds {{{-1, POLLIN, static_cast<short>(-1)},
                                      {-2, POLLOUT, static_cast<short>(-1)},
                                      {-3, 0, static_cast<short>(-1)}}};

    ExpectTimeoutElapsed(fds.data(), fds.size());
    for (const auto& fd : fds) {
        EXPECT_EQ(fd.revents, 0);
    }
}

TEST(PollTimeoutSemantics, RegularFileWithNoRequestedEventsStillWaits) {
    char path[] = "/tmp/poll_timeout_semantics.XXXXXX";
    FdGuard file(mkstemp(path));
    ASSERT_GE(file.Get(), 0) << "mkstemp failed with errno " << errno;
    ASSERT_EQ(unlink(path), 0) << "unlink failed with errno " << errno;
    struct pollfd fd {file.Get(), 0, static_cast<short>(-1)};

    ExpectTimeoutElapsed(&fd, 1);
    EXPECT_EQ(fd.revents, 0);
}

TEST(PollTimeoutSemantics, InvalidDescriptorReturnsBeforeTimeout) {
    int pipe_fds[2];
    ASSERT_EQ(pipe(pipe_fds), 0) << "pipe failed with errno " << errno;
    FdGuard read_end(pipe_fds[0]);
    const int invalid_fd = pipe_fds[1];
    ASSERT_EQ(close(pipe_fds[1]), 0);

    SignalStateGuard signals(SIGALRM, RecordAlarm);
    ASSERT_TRUE(signals.Ready()) << "failed to install SIGALRM state with errno " << errno;
    alarm_fired = 0;
    alarm(1);
    struct pollfd fd {invalid_fd, POLLIN, 0};
    const int result = poll(&fd, 1, 5000);
    alarm(0);

    ASSERT_EQ(result, 1) << "poll failed with errno " << errno;
    EXPECT_EQ(fd.revents, POLLNVAL);
    EXPECT_EQ(alarm_fired, 0);
}

TEST(PollTimeoutSemantics, PendingSignalWinsOverZeroTimeout) {
    SignalStateGuard signals(SIGUSR1, IgnoreSignal);
    ASSERT_TRUE(signals.Ready()) << "failed to install SIGUSR1 state with errno " << errno;

    sigset_t blocked;
    sigemptyset(&blocked);
    sigaddset(&blocked, SIGUSR1);
    ASSERT_EQ(sigprocmask(SIG_BLOCK, &blocked, nullptr), 0);
    ASSERT_EQ(raise(SIGUSR1), 0);

    sigset_t temporary_mask;
    sigemptyset(&temporary_mask);
    struct timespec timeout {};
    struct pollfd fd {-1, POLLIN, static_cast<short>(-1)};
    errno = 0;
    EXPECT_EQ(ppoll(&fd, 1, &timeout, &temporary_mask), -1);
    EXPECT_EQ(errno, EINTR);
    EXPECT_EQ(fd.revents, 0);
}

constexpr time_t kLongTimeoutSeconds = static_cast<time_t>(1LL << 61);

void ArmReadinessTimer(int fd) {
    struct itimerspec timer {};
    timer.it_value.tv_nsec = 200000000;
    ASSERT_EQ(timerfd_settime(fd, 0, &timer, nullptr), 0) << errno;
}

TEST(PollTimeoutSemantics, RawPpollLongTimeoutWaitsAndPreservesRemainingBudget) {
    FdGuard fd(timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC));
    ASSERT_GE(fd.Get(), 0) << errno;
    for (const time_t seconds : {kLongTimeoutSeconds, std::numeric_limits<time_t>::max()}) {
        SCOPED_TRACE(seconds);
        ASSERT_NO_FATAL_FAILURE(ArmReadinessTimer(fd.Get()));

        struct pollfd ready {fd.Get(), POLLIN, 0};
        struct timespec timeout {seconds, 1000000};
        ASSERT_EQ(syscall(SYS_ppoll, &ready, 1, &timeout, nullptr, 0), 1) << errno;
        EXPECT_EQ(ready.revents, POLLIN);
        if (seconds == kLongTimeoutSeconds) {
            EXPECT_GE(timeout.tv_sec, seconds - 10);
        } else {
            // Absolute time64 saturation still leaves a vast finite budget.
            EXPECT_GT(timeout.tv_sec, kLongTimeoutSeconds);
        }
        EXPECT_LT(timeout.tv_sec, seconds);

        std::uint64_t expirations;
        ASSERT_EQ(read(fd.Get(), &expirations, sizeof(expirations)),
                  static_cast<ssize_t>(sizeof(expirations)));
    }
}

TEST(PollTimeoutSemantics, RawPselectLongTimeoutWaitsAndPreservesRemainingBudget) {
    FdGuard fd(timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC));
    ASSERT_GE(fd.Get(), 0) << errno;
    ASSERT_LT(fd.Get(), FD_SETSIZE);
    ASSERT_NO_FATAL_FAILURE(ArmReadinessTimer(fd.Get()));

    fd_set read_fds;
    FD_ZERO(&read_fds);
    FD_SET(fd.Get(), &read_fds);
    struct timespec timeout {kLongTimeoutSeconds, 0};
    ASSERT_EQ(syscall(SYS_pselect6, fd.Get() + 1, &read_fds, nullptr, nullptr, &timeout, nullptr), 1)
        << errno;
    EXPECT_TRUE(FD_ISSET(fd.Get(), &read_fds));
    EXPECT_GE(timeout.tv_sec, kLongTimeoutSeconds - 10);
    EXPECT_LT(timeout.tv_sec, kLongTimeoutSeconds);
}

TEST(PollTimeoutSemantics, RawPpollLongTimeoutCanBeInterruptedWithoutDescriptors) {
    SignalStateGuard signals(SIGALRM, RecordAlarm);
    ASSERT_TRUE(signals.Ready()) << errno;
    alarm_fired = 0;

    struct timespec timeout {kLongTimeoutSeconds, 0};
    alarm(1);
    errno = 0;
    const auto result = syscall(SYS_ppoll, nullptr, 0, &timeout, nullptr, 0);
    const int error = errno;
    alarm(0);

    EXPECT_EQ(result, -1);
    EXPECT_EQ(error, EINTR);
    EXPECT_EQ(alarm_fired, 1);
    EXPECT_GE(timeout.tv_sec, kLongTimeoutSeconds - 10);
    EXPECT_LT(timeout.tv_sec, kLongTimeoutSeconds);
}

TEST(PollTimeoutSemantics, PpollPreservesPositiveSubmillisecondBudget) {
    const struct timespec timeout {0, 900000};
    struct timespec before {}, after {};
    ASSERT_EQ(clock_gettime(CLOCK_MONOTONIC, &before), 0);
    ASSERT_EQ(ppoll(nullptr, 0, &timeout, nullptr), 0) << errno;
    ASSERT_EQ(clock_gettime(CLOCK_MONOTONIC, &after), 0);

    const auto elapsed_ns =
        (after.tv_sec - before.tv_sec) * 1000000000LL + after.tv_nsec - before.tv_nsec;
    EXPECT_GE(elapsed_ns, 450000);
}

} // namespace

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
