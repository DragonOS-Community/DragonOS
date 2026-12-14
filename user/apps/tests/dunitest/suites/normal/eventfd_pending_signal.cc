#include <gtest/gtest.h>

#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

namespace {

class UniqueFd {
public:
    UniqueFd() = default;
    explicit UniqueFd(int fd) : fd_(fd) {}
    UniqueFd(const UniqueFd&) = delete;
    UniqueFd& operator=(const UniqueFd&) = delete;

    ~UniqueFd() { reset(); }

    int get() const { return fd_; }

    void reset(int fd = -1) {
        if (fd_ >= 0) {
            close(fd_);
        }
        fd_ = fd;
    }

private:
    int fd_ = -1;
};

void BlockSignal(int signum, sigset_t* old_mask) {
    sigset_t blocked;
    sigemptyset(&blocked);
    sigaddset(&blocked, signum);
    ASSERT_EQ(0, sigprocmask(SIG_BLOCK, &blocked, old_mask)) << strerror(errno);
}

void RestoreSigmask(const sigset_t& old_mask) {
    ASSERT_EQ(0, sigprocmask(SIG_SETMASK, &old_mask, nullptr)) << strerror(errno);
}

void SendQueuedSignalToSelf(int signum) {
    siginfo_t info {};
    info.si_signo = signum;
    info.si_errno = 0;
    info.si_code = SI_QUEUE;
    info.si_pid = getpid();
    info.si_uid = getuid();
    info.si_value.sival_int = 0xefd;

    errno = 0;
    long ret = syscall(__NR_rt_sigqueueinfo, getpid(), signum, &info);
    ASSERT_EQ(0, ret) << "rt_sigqueueinfo failed: errno=" << errno << " (" << strerror(errno)
                      << ")";
}

void ExpectQueuedSignal(int signum) {
    sigset_t waitset;
    sigemptyset(&waitset);
    sigaddset(&waitset, signum);

    siginfo_t received {};
    timespec timeout {};
    timeout.tv_sec = 2;
    int ret = sigtimedwait(&waitset, &received, &timeout);
    ASSERT_EQ(signum, ret) << "sigtimedwait failed: errno=" << errno << " (" << strerror(errno)
                           << ")";
    EXPECT_EQ(SI_QUEUE, received.si_code);
    EXPECT_EQ(0xefd, received.si_value.sival_int);
}

TEST(EventFdPendingSignal, WriteSucceedsWhenCounterHasSpace) {
    sigset_t old_mask;
    BlockSignal(SIGUSR1, &old_mask);
    SendQueuedSignalToSelf(SIGUSR1);

    UniqueFd fd(eventfd(0, EFD_NONBLOCK));
    ASSERT_GE(fd.get(), 0) << "eventfd failed: " << strerror(errno);

    uint64_t value = 1;
    ssize_t written = write(fd.get(), &value, sizeof(value));
    EXPECT_EQ(static_cast<ssize_t>(sizeof(value)), written)
        << "eventfd write should not fail merely because a signal is pending, errno=" << errno
        << " (" << strerror(errno) << ")";

    uint64_t observed = 0;
    ssize_t read_bytes = read(fd.get(), &observed, sizeof(observed));
    ASSERT_EQ(static_cast<ssize_t>(sizeof(observed)), read_bytes)
        << "eventfd read failed after successful write, errno=" << errno << " (" << strerror(errno)
        << ")";
    EXPECT_EQ(value, observed);

    ExpectQueuedSignal(SIGUSR1);
    RestoreSigmask(old_mask);
}

void WatchEdges(int ep, int fd, uint32_t events) {
    epoll_event event {};
    event.events = events | EPOLLET;
    ASSERT_EQ(0, epoll_ctl(ep, EPOLL_CTL_ADD, fd, &event)) << strerror(errno);
}

void ExpectEdges(int ep, uint32_t expected) {
    epoll_event event {};
    ASSERT_EQ(expected ? 1 : 0, epoll_wait(ep, &event, 1, 0));
    EXPECT_EQ(expected, event.events);
}

TEST(EventFdPoll, SemaphoreNotifiesOnlyTheAffectedDirection) {
    for (uint32_t extra : {0u, static_cast<uint32_t>(EPOLLEXCLUSIVE)}) {
        UniqueFd fd(eventfd(2, EFD_NONBLOCK | EFD_SEMAPHORE));
        UniqueFd readers(epoll_create1(0));
        UniqueFd writers(epoll_create1(0));
        ASSERT_GE(fd.get(), 0);
        WatchEdges(readers.get(), fd.get(), EPOLLIN | extra);
        WatchEdges(writers.get(), fd.get(), EPOLLOUT | extra);
        ExpectEdges(readers.get(), EPOLLIN);
        ExpectEdges(writers.get(), EPOLLOUT);

        ASSERT_EQ(0, eventfd_write(fd.get(), 1));
        ExpectEdges(readers.get(), EPOLLIN);
        ExpectEdges(writers.get(), 0);

        eventfd_t value = 0;
        ASSERT_EQ(0, eventfd_read(fd.get(), &value));
        EXPECT_EQ(1u, value);
        ExpectEdges(readers.get(), 0);
        ExpectEdges(writers.get(), EPOLLOUT);
    }
}

TEST(EventFdPoll, ZeroWriteWakesReadersAndDeliveryRechecksTheCounter) {
    UniqueFd fd(eventfd(0, EFD_NONBLOCK));
    UniqueFd both(epoll_create1(0));
    UniqueFd readers(epoll_create1(0));
    ASSERT_GE(fd.get(), 0);
    WatchEdges(both.get(), fd.get(), EPOLLIN | EPOLLOUT);
    WatchEdges(readers.get(), fd.get(), EPOLLIN);
    ExpectEdges(both.get(), EPOLLOUT);

    ASSERT_EQ(0, eventfd_write(fd.get(), 0));
    ExpectEdges(readers.get(), 0);
    ExpectEdges(both.get(), EPOLLOUT);
    ASSERT_EQ(0, eventfd_write(fd.get(), UINT64_MAX - 1));
    ExpectEdges(readers.get(), EPOLLIN);
    ExpectEdges(both.get(), EPOLLIN);
    ASSERT_EQ(-1, eventfd_write(fd.get(), 1));
    ASSERT_EQ(EAGAIN, errno);
    ExpectEdges(both.get(), 0);
    ASSERT_EQ(0, eventfd_write(fd.get(), 0));
    ExpectEdges(readers.get(), EPOLLIN);
    ExpectEdges(both.get(), EPOLLIN);

    eventfd_t value = 0;
    ASSERT_EQ(0, eventfd_read(fd.get(), &value));
    EXPECT_EQ(UINT64_MAX - 1, value);
    ExpectEdges(both.get(), EPOLLOUT);
}

TEST(EventFdPoll, ReadinessExcludesNormalDataAliases) {
    UniqueFd fd(eventfd(1, EFD_NONBLOCK));
    ASSERT_GE(fd.get(), 0);
    pollfd entry {fd.get(), POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM, 0};
    ASSERT_EQ(1, poll(&entry, 1, 0));
    EXPECT_EQ(POLLIN | POLLOUT, entry.revents);
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
