#include <gtest/gtest.h>

#include <cerrno>
#include <cstdio>
#include <fcntl.h>
#include <sys/epoll.h>
#include <cstdint>
#include <poll.h>
#include <signal.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

namespace {

class SignalFdMetadata : public testing::Test {
  protected:
    void SetUp() override {
        sigemptyset(&mask_);
        sigaddset(&mask_, SIGUSR1);
        sigaddset(&mask_, SIGCHLD);
        ASSERT_EQ(0, sigprocmask(SIG_BLOCK, &mask_, &old_mask_));
        blocked_ = true;
        fd_ = signalfd(-1, &mask_, SFD_NONBLOCK | SFD_CLOEXEC);
        ASSERT_GE(fd_, 0);
    }

    void TearDown() override {
        bool safe_to_unblock = true;
        if (timer_ >= 0) {
            const long result = syscall(SYS_timer_delete, timer_);
            EXPECT_EQ(0, result);
            safe_to_unblock = result == 0;
        }
        if (child_ > 0) {
            int status;
            EXPECT_EQ(child_, waitpid(child_, &status, 0));
        }
        if (fd_ >= 0) {
            signalfd_siginfo info{};
            for (int attempt = 0; attempt < 8; ++attempt) {
                if (read(fd_, &info, sizeof(info)) != sizeof(info)) {
                    break;
                }
            }
            EXPECT_EQ(0, close(fd_));
        }
        if (blocked_ && safe_to_unblock) {
            EXPECT_EQ(0, sigprocmask(SIG_SETMASK, &old_mask_, nullptr));
        }
    }

    bool Receive(signalfd_siginfo* info) {
        pollfd pfd{fd_, POLLIN, 0};
        if (poll(&pfd, 1, 2000) != 1 || !(pfd.revents & POLLIN)) {
            return false;
        }
        return read(fd_, info, sizeof(*info)) == sizeof(*info);
    }

    void ExpectHeader(const signalfd_siginfo& info, int signo, int code) {
        EXPECT_EQ(static_cast<uint32_t>(signo), info.ssi_signo);
        EXPECT_EQ(0, info.ssi_errno);
        EXPECT_EQ(code, info.ssi_code);
        for (unsigned char byte : info.__pad) {
            EXPECT_EQ(0, byte);
        }
    }

    sigset_t mask_{};
    sigset_t old_mask_{};
    bool blocked_ = false;
    int fd_ = -1;
    int timer_ = -1;
    pid_t child_ = -1;
};

TEST_F(SignalFdMetadata, ProcPathCannotReplaceMask) {
    char path[64];
    std::snprintf(path, sizeof(path), "/proc/self/fd/%d", fd_);
    const int path_fd = open(path, O_PATH);
    ASSERT_GE(path_fd, 0);
    sigset_t empty;
    sigemptyset(&empty);
    EXPECT_EQ(-1, signalfd(path_fd, &empty, 0));
    EXPECT_EQ(EBADF, errno);
    close(path_fd);
}

TEST_F(SignalFdMetadata, ProcReopenRejectsMissingSignalFdState) {
    char path[64];
    std::snprintf(path, sizeof(path), "/proc/self/fd/%d", fd_);
    const int reopened = open(path, O_RDONLY | O_NONBLOCK);
    const int error = errno;
    if (reopened >= 0)
        close(reopened);
    ASSERT_EQ(-1, reopened);
    // Unprivileged callers may fail the permission check before inode open.
    if (geteuid() == 0) {
        EXPECT_EQ(ENXIO, error);
    } else {
        EXPECT_TRUE(error == EACCES || error == ENXIO);
    }

    signalfd_siginfo info{};
    ASSERT_EQ(-1, read(fd_, &info, sizeof(info)));
    EXPECT_EQ(EAGAIN, errno);
}

TEST_F(SignalFdMetadata, UserSignalRetainsSender) {
    ASSERT_EQ(0, kill(getpid(), SIGUSR1));
    signalfd_siginfo info{};
    ASSERT_TRUE(Receive(&info));
    ExpectHeader(info, SIGUSR1, SI_USER);
    EXPECT_EQ(static_cast<uint32_t>(getpid()), info.ssi_pid);
    EXPECT_EQ(static_cast<uint32_t>(getuid()), info.ssi_uid);
    EXPECT_EQ(0u, info.ssi_ptr);
}

TEST_F(SignalFdMetadata, QueuedSignalRetainsFullSigval) {
    constexpr uintptr_t pointer = 0x1122334455667788ULL;
    union sigval value{};
    value.sival_ptr = reinterpret_cast<void*>(pointer);
    ASSERT_EQ(0, sigqueue(getpid(), SIGUSR1, value));
    signalfd_siginfo info{};
    ASSERT_TRUE(Receive(&info));
    ExpectHeader(info, SIGUSR1, SI_QUEUE);
    EXPECT_EQ(static_cast<uint32_t>(getpid()), info.ssi_pid);
    EXPECT_EQ(static_cast<uint32_t>(getuid()), info.ssi_uid);
    EXPECT_EQ(pointer, info.ssi_ptr);
    EXPECT_EQ(static_cast<int32_t>(pointer), info.ssi_int);
}

TEST_F(SignalFdMetadata, ChildExitRetainsStatus) {
    child_ = fork();
    ASSERT_GE(child_, 0);
    if (child_ == 0) {
        _exit(37);
    }
    signalfd_siginfo info{};
    ASSERT_TRUE(Receive(&info));
    ExpectHeader(info, SIGCHLD, CLD_EXITED);
    EXPECT_EQ(static_cast<uint32_t>(child_), info.ssi_pid);
    EXPECT_EQ(static_cast<uint32_t>(getuid()), info.ssi_uid);
    EXPECT_EQ(37, info.ssi_status);
    int status;
    ASSERT_EQ(child_, waitpid(child_, &status, 0));
    child_ = -1;
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(37, WEXITSTATUS(status));
}

TEST_F(SignalFdMetadata, PosixTimerRetainsTimerIdAndValue) {
    constexpr uintptr_t pointer = 0x1234567876543210ULL;
    sigevent event{};
    event.sigev_notify = SIGEV_SIGNAL;
    event.sigev_signo = SIGUSR1;
    event.sigev_value.sival_ptr = reinterpret_cast<void*>(pointer);
    ASSERT_EQ(0, syscall(SYS_timer_create, CLOCK_MONOTONIC, &event, &timer_));
    itimerspec config{};
    config.it_value.tv_nsec = 20000000;
    ASSERT_EQ(0, syscall(SYS_timer_settime, timer_, 0, &config, nullptr));
    signalfd_siginfo info{};
    ASSERT_TRUE(Receive(&info));
    ExpectHeader(info, SIGUSR1, SI_TIMER);
    EXPECT_EQ(static_cast<uint32_t>(timer_), info.ssi_tid);
    EXPECT_EQ(0u, info.ssi_overrun);
    EXPECT_EQ(pointer, info.ssi_ptr);
    EXPECT_EQ(static_cast<int32_t>(pointer), info.ssi_int);
}

TEST_F(SignalFdMetadata, MaskChangePublishesAlreadyPendingSignal) {
    sigset_t empty;
    sigemptyset(&empty);
    constexpr int flags = SFD_NONBLOCK | SFD_CLOEXEC;
    ASSERT_EQ(fd_, signalfd(fd_, &empty, flags));
    ASSERT_EQ(0, raise(SIGUSR1));
    int ep = epoll_create1(EPOLL_CLOEXEC);
    ASSERT_GE(ep, 0);
    epoll_event event{};
    event.events = EPOLLIN | EPOLLET;
    event.data.fd = fd_;
    ASSERT_EQ(0, epoll_ctl(ep, EPOLL_CTL_ADD, fd_, &event));
    EXPECT_EQ(0, epoll_wait(ep, &event, 1, 0));
    ASSERT_EQ(fd_, signalfd(fd_, &mask_, flags));
    EXPECT_EQ(1, epoll_wait(ep, &event, 1, 100));
    EXPECT_NE(0u, event.events & EPOLLIN);
    signalfd_siginfo info{};
    ASSERT_EQ(sizeof(info), read(fd_, &info, sizeof(info)));
    EXPECT_EQ(static_cast<uint32_t>(SIGUSR1), info.ssi_signo);
    EXPECT_EQ(0, epoll_wait(ep, &event, 1, 0));
    EXPECT_EQ(0, close(ep));
}

TEST_F(SignalFdMetadata, UpdatingMaskPreservesDescriptorAndStatusFlags) {
    int copy = dup(fd_);
    ASSERT_GE(copy, 0);
    EXPECT_EQ(copy, signalfd(copy, &mask_, SFD_CLOEXEC));
    EXPECT_EQ(0, fcntl(copy, F_GETFD));
    EXPECT_EQ(FD_CLOEXEC, fcntl(fd_, F_GETFD));
    EXPECT_NE(0, fcntl(fd_, F_GETFL) & O_NONBLOCK);
    EXPECT_EQ(fd_, signalfd(fd_, &mask_, SFD_NONBLOCK));
    EXPECT_EQ(FD_CLOEXEC, fcntl(fd_, F_GETFD));
    EXPECT_EQ(0, close(copy));
}

TEST_F(SignalFdMetadata, RejectsOversizedKernelMask) {
    uint64_t mask[2]{};
    EXPECT_EQ(-1, syscall(SYS_signalfd4, fd_, mask, sizeof(mask), SFD_NONBLOCK));
    EXPECT_EQ(EINVAL, errno);
}

TEST_F(SignalFdMetadata, NonblockingReadUsesSharedOpenFileFlags) {
    // Bound a stale blocking read without changing the parent's signal handling.
    pid_t pid = fork();
    ASSERT_GE(pid, 0);
    if (pid == 0) {
        alarm(2);
        int fd = signalfd(-1, &mask_, 0);
        int copy = dup(fd);
        if (fd < 0 || copy < 0 || fcntl(copy, F_SETFL, O_NONBLOCK) != 0) {
            _exit(2);
        }
        signalfd_siginfo info{};
        _exit(read(fd, &info, sizeof(info)) == -1 && errno == EAGAIN ? 0 : 3);
    }
    int status;
    ASSERT_EQ(pid, waitpid(pid, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}
} // namespace

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
