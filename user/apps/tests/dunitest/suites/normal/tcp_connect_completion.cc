// Successful nonblocking connect must not require a first client send before
// peer data/EOF becomes visible to poll and recv.
#include <gtest/gtest.h>
#include <arpa/inet.h>
#include <netinet/tcp.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include <atomic>
#include <cerrno>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <thread>

namespace {
class Fd {
 public:
    ~Fd() { if (fd_ >= 0) close(fd_); }
    Fd() = default;
    Fd(const Fd&) = delete;
    Fd& operator=(const Fd&) = delete;
    int get() const { return fd_; }
    void Set(int fd) { fd_ = fd; }
 private:
    int fd_ = -1;
};

class TcpDisconnectedPoll : public testing::TestWithParam<int> {
 protected:
    static constexpr short kRequested = POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM | POLLRDHUP;
    static constexpr short kDisconnected = POLLHUP | POLLOUT | POLLWRNORM;

    void ExpectEvents(int fd, short expected) {
        pollfd event{fd, kRequested, 0};
        ASSERT_EQ(poll(&event, 1, 0), expected ? 1 : 0) << strerror(errno);
        EXPECT_EQ(event.revents, expected);
    }

    void BindLocal(int fd) {
        sockaddr_storage local{};
        socklen_t size;
        if (GetParam() == AF_INET) {
            auto* addr = reinterpret_cast<sockaddr_in*>(&local);
            addr->sin_family = AF_INET;
            addr->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
            size = sizeof(*addr);
        } else {
            auto* addr = reinterpret_cast<sockaddr_in6*>(&local);
            addr->sin6_family = AF_INET6;
            addr->sin6_addr = in6addr_loopback;
            size = sizeof(*addr);
        }
        ASSERT_EQ(bind(fd, reinterpret_cast<sockaddr*>(&local), size), 0) << strerror(errno);
    }

    // Keep the destination bound without listening throughout each refusal test.
    void ReserveRefusedPort() {
        destination.Set(socket(GetParam(), SOCK_STREAM, 0));
        ASSERT_GE(destination.get(), 0);
        ASSERT_NO_FATAL_FAILURE(BindLocal(destination.get()));
        ASSERT_EQ(getsockname(destination.get(), peer, &size), 0);
    }

    Fd destination;
    sockaddr_storage address{};
    sockaddr* const peer = reinterpret_cast<sockaddr*>(&address);
    socklen_t size = sizeof(address);
};

TEST_P(TcpDisconnectedPoll, EmptyListenerReplacesDisconnectedMask) {
    Fd fd;
    fd.Set(socket(GetParam(), SOCK_STREAM, 0));
    ASSERT_GE(fd.get(), 0);
    ExpectEvents(fd.get(), kDisconnected);
    ASSERT_NO_FATAL_FAILURE(BindLocal(fd.get()));
    ExpectEvents(fd.get(), kDisconnected);
    ASSERT_EQ(listen(fd.get(), 1), 0);
    ExpectEvents(fd.get(), 0);
    ASSERT_EQ(shutdown(fd.get(), SHUT_RD), 0);
    ExpectEvents(fd.get(), kDisconnected);
    ASSERT_EQ(listen(fd.get(), 1), 0);
    ExpectEvents(fd.get(), 0);
}

TEST_P(TcpDisconnectedPoll, RetryDiscardsRefusedHandshakeEvents) {
    ASSERT_NO_FATAL_FAILURE(ReserveRefusedPort());
    for (bool bound : {false, true}) {
        for (bool consume : {false, true}) {
            SCOPED_TRACE(testing::Message() << "bound=" << bound << " consume=" << consume);
            Fd fd;
            fd.Set(socket(GetParam(), SOCK_STREAM | SOCK_NONBLOCK, 0));
            ASSERT_GE(fd.get(), 0);
            if (bound) {
                ASSERT_NO_FATAL_FAILURE(BindLocal(fd.get()));
            }
            ASSERT_EQ(connect(fd.get(), peer, size), -1);
            ASSERT_EQ(errno, EINPROGRESS);
            pollfd event{fd.get(), 0, 0};
            ASSERT_EQ(poll(&event, 1, 3000), 1);
            ASSERT_NE(event.revents & POLLERR, 0);
            int error = -1;
            socklen_t len = sizeof(error);
            if (consume) {
                ASSERT_EQ(getsockopt(fd.get(), SOL_SOCKET, SO_ERROR, &error, &len), 0);
                ASSERT_EQ(error, ECONNREFUSED);
            }
            // Observe the failed handshake separately from the transition
            // back to a disconnected socket when connect consumes it.
            Fd ep;
            ep.Set(epoll_create1(0));
            ASSERT_GE(ep.get(), 0);
            epoll_event edge{};
            edge.events = EPOLLIN | EPOLLOUT | EPOLLET;
            ASSERT_EQ(epoll_ctl(ep.get(), EPOLL_CTL_ADD, fd.get(), &edge), 0);
            ASSERT_EQ(epoll_wait(ep.get(), &edge, 1, 0), 1);
            ASSERT_EQ(connect(fd.get(), peer, size), -1);
            EXPECT_EQ(errno, consume ? ECONNABORTED : ECONNREFUSED);
            ASSERT_EQ(epoll_wait(ep.get(), &edge, 1, 0), 1);
            EXPECT_EQ(edge.events, static_cast<uint32_t>(EPOLLHUP | EPOLLOUT));
            ExpectEvents(fd.get(), kDisconnected);
            ASSERT_EQ(getsockopt(fd.get(), SOL_SOCKET, SO_ERROR, &error, &len), 0);
            EXPECT_EQ(error, 0);
            ExpectEvents(fd.get(), kDisconnected);
        }
    }
}

TEST_P(TcpDisconnectedPoll, UnrelatedTrafficDoesNotReplayRefusal) {
    ASSERT_NO_FATAL_FAILURE(ReserveRefusedPort());
    for (bool consume : {false, true}) {
        SCOPED_TRACE(consume);
        Fd fd, ep;
        fd.Set(socket(GetParam(), SOCK_STREAM | SOCK_NONBLOCK, 0));
        ep.Set(epoll_create1(0));
        ASSERT_GE(fd.get(), 0);
        ASSERT_GE(ep.get(), 0);
        epoll_event edge{};
        edge.events = EPOLLET | EPOLLIN | EPOLLOUT;
        ASSERT_EQ(epoll_ctl(ep.get(), EPOLL_CTL_ADD, fd.get(), &edge), 0);
        ASSERT_EQ(epoll_wait(ep.get(), &edge, 1, 0), 1);
        ASSERT_EQ(connect(fd.get(), peer, size), -1);
        ASSERT_EQ(errno, EINPROGRESS);
        ASSERT_EQ(epoll_wait(ep.get(), &edge, 1, 3000), 1);
        ASSERT_NE(edge.events & EPOLLERR, 0u);
        int error = 0;
        socklen_t len = sizeof(error);
        if (consume) {
            ASSERT_EQ(getsockopt(fd.get(), SOL_SOCKET, SO_ERROR, &error, &len), 0);
            ASSERT_EQ(error, ECONNREFUSED);
        }
        ASSERT_EQ(epoll_wait(ep.get(), &edge, 1, 0), 0);
        Fd other;
        other.Set(socket(GetParam(), SOCK_STREAM, 0));
        ASSERT_GE(other.get(), 0);
        ASSERT_EQ(connect(other.get(), peer, size), -1);
        ASSERT_EQ(errno, ECONNREFUSED);
        EXPECT_EQ(epoll_wait(ep.get(), &edge, 1, 0), 0);
        pollfd level{fd.get(), POLLOUT, 0};
        ASSERT_EQ(poll(&level, 1, 0), 1);
        EXPECT_NE(level.revents & POLLHUP, 0);
        EXPECT_EQ((level.revents & POLLERR) != 0, !consume);
        ASSERT_EQ(getsockopt(fd.get(), SOL_SOCKET, SO_ERROR, &error, &len), 0);
        EXPECT_EQ(error, consume ? 0 : ECONNREFUSED);
    }
}

TEST_P(TcpDisconnectedPoll, ShutdownPreservesRefusalAcrossRetries) {
    ASSERT_NO_FATAL_FAILURE(ReserveRefusedPort());
    for (bool consume : {false, true}) {
        SCOPED_TRACE(consume);
        Fd client;
        client.Set(socket(GetParam(), SOCK_STREAM | SOCK_NONBLOCK, 0));
        ASSERT_GE(client.get(), 0);
        ASSERT_EQ(connect(client.get(), peer, size), -1);
        ASSERT_EQ(errno, EINPROGRESS);
        pollfd event{client.get(), 0, 0};
        ASSERT_EQ(poll(&event, 1, 3000), 1);
        ASSERT_NE(event.revents & POLLERR, 0);
        int error = 0;
        socklen_t length = sizeof(error);
        if (consume) {
            ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &error, &length), 0);
            ASSERT_EQ(error, ECONNREFUSED);
        }
        int expected = consume ? 0 : ECONNREFUSED;
        for (int how : {SHUT_WR, SHUT_RD, SHUT_RDWR}) {
            EXPECT_EQ(shutdown(client.get(), how), -1);
            EXPECT_EQ(errno, ENOTCONN);
            EXPECT_EQ(connect(client.get(), peer, size), -1);
            EXPECT_EQ(errno, EINVAL);
            ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &error, &length), 0);
            EXPECT_EQ(error, expected);
            expected = 0;
        }
    }
}

TEST_P(TcpDisconnectedPoll, NestedEpollReportsEveryRefusedConnectOnce) {
    Fd inner, outer;
    ASSERT_NO_FATAL_FAILURE(ReserveRefusedPort());
    inner.Set(epoll_create1(0));
    outer.Set(epoll_create1(0));
    ASSERT_GE(inner.get(), 0);
    ASSERT_GE(outer.get(), 0);
    epoll_event event{};
    event.events = EPOLLIN;
    ASSERT_EQ(epoll_ctl(outer.get(), EPOLL_CTL_ADD, inner.get(), &event), 0);

    constexpr unsigned kCount = 40;
    Fd clients[kCount];
    bool seen[kCount]{};
    for (unsigned i = 0; i < kCount; ++i) {
        clients[i].Set(socket(GetParam(), SOCK_STREAM | SOCK_NONBLOCK, 0));
        int fd = clients[i].get();
        ASSERT_GE(fd, 0);
        ASSERT_EQ(connect(fd, peer, size), -1);
        ASSERT_EQ(errno, EINPROGRESS);
        event.events = EPOLLOUT | EPOLLONESHOT;
        event.data.u32 = i;
        ASSERT_EQ(epoll_ctl(inner.get(), EPOLL_CTL_ADD, fd, &event), 0);
    }
    for (unsigned i = 0; i < kCount; ++i) {
        ASSERT_EQ(epoll_wait(outer.get(), &event, 1, 3000), 1);
        ASSERT_NE(event.events & EPOLLIN, 0u);
        ASSERT_EQ(epoll_wait(inner.get(), &event, 1, 3000), 1);
        unsigned index = event.data.u32;
        ASSERT_LT(index, kCount);
        ASSERT_FALSE(seen[index]);
        seen[index] = true;
        ASSERT_NE(event.events & EPOLLERR, 0u);
        int error = 0;
        socklen_t len = sizeof(error);
        ASSERT_EQ(getsockopt(clients[index].get(), SOL_SOCKET, SO_ERROR, &error, &len), 0);
        EXPECT_EQ(error, ECONNREFUSED);
    }
    EXPECT_EQ(epoll_wait(inner.get(), &event, 1, 0), 0);
}

TEST_P(TcpDisconnectedPoll, BlockingRefusalAlsoNotifiesEpoll) {
    Fd client, ep;
    ASSERT_NO_FATAL_FAILURE(ReserveRefusedPort());
    client.Set(socket(GetParam(), SOCK_STREAM, 0));
    ep.Set(epoll_create1(0));
    ASSERT_GE(client.get(), 0);
    ASSERT_GE(ep.get(), 0);
    epoll_event event{};
    event.events = EPOLLOUT | EPOLLET;
    ASSERT_EQ(epoll_ctl(ep.get(), EPOLL_CTL_ADD, client.get(), &event), 0);
    // Drain the initial disconnected state before observing the refusal.
    ASSERT_EQ(epoll_wait(ep.get(), &event, 1, 0), 1);
    int ready = 0;
    std::thread observer([&] { ready = epoll_wait(ep.get(), &event, 1, 3000); });
    int rc = connect(client.get(), peer, size);
    int error = errno;
    observer.join();
    ASSERT_EQ(rc, -1);
    EXPECT_EQ(error, ECONNREFUSED);
    ASSERT_EQ(ready, 1);
    EXPECT_NE(event.events & (EPOLLERR | EPOLLHUP | EPOLLOUT), 0u);
}

bool SleepingInConnect(pid_t tid) {
    if (tid <= 0) return false;
    char path[64];
    std::snprintf(path, sizeof(path), "/proc/self/task/%d/stat", tid);
    FILE* file = std::fopen(path, "r");
    if (!file) return false;
    char line[512];
    const char* end = std::fgets(line, sizeof(line), file) ? std::strrchr(line, ')') : nullptr;
    std::fclose(file);
    return end && end[1] == ' ' && end[2] == 'S';
}

TEST_P(TcpDisconnectedPoll, SharedHandshakeFailureRetiresOtherWaiter) {
    // Bound the wait even if a regression strands a registered caller.
    pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child != 0) {
        int status = 0;
        ASSERT_EQ(waitpid(child, &status, 0), child);
        ASSERT_TRUE(WIFEXITED(status)) << status;
        ASSERT_EQ(WEXITSTATUS(status), 0);
        return;
    }
    alarm(10);
    auto run = [&] {
        Fd listener, filler, client;
        listener.Set(socket(GetParam(), SOCK_STREAM, 0));
        filler.Set(socket(GetParam(), SOCK_STREAM, 0));
        client.Set(socket(GetParam(), SOCK_STREAM | SOCK_NONBLOCK, 0));
        ASSERT_GE(listener.get(), 0);
        ASSERT_GE(filler.get(), 0);
        ASSERT_GE(client.get(), 0);
        ASSERT_NO_FATAL_FAILURE(BindLocal(listener.get()));
        ASSERT_EQ(getsockname(listener.get(), peer, &size), 0);
        // Fill the accept queue so both callers can join the same pending SYN.
        ASSERT_EQ(listen(listener.get(), 0), 0);
        ASSERT_EQ(connect(filler.get(), peer, size), 0);
        ASSERT_EQ(connect(client.get(), peer, size), -1);
        ASSERT_EQ(errno, EINPROGRESS);
        ASSERT_EQ(fcntl(client.get(), F_SETFL, 0), 0);

        std::atomic<pid_t> tids[2]{{0}, {0}};
        int errors[2]{};
        auto join_open = [&](int slot) {
            tids[slot] = static_cast<pid_t>(syscall(SYS_gettid));
            errors[slot] = connect(client.get(), peer, size) == 0 ? 0 : errno;
        };
        std::thread first(join_open, 0);
        std::thread second(join_open, 1);
        // After publishing its TID each worker blocks only in connect.
        // A runnable worker may still be preempted before the syscall.
        auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(3);
        while (!SleepingInConnect(tids[0]) || !SleepingInConnect(tids[1])) {
            if (std::chrono::steady_clock::now() >= deadline) _exit(2);
            usleep(1000);
        }
        pollfd event{client.get(), POLLOUT, 0};
        EXPECT_EQ(poll(&event, 1, 0), 0);
        // A retransmission now receives a reset. Only one waiter owns the error.
        EXPECT_EQ(close(listener.get()), 0);
        listener.Set(-1);
        first.join();
        second.join();
        EXPECT_TRUE((errors[0] == ECONNREFUSED && errors[1] == EPIPE) ||
                    (errors[1] == ECONNREFUSED && errors[0] == EPIPE))
            << errors[0] << ", " << errors[1];
    };
    run();
    _exit(HasFailure() ? 1 : 0);
}

INSTANTIATE_TEST_SUITE_P(IpFamilies, TcpDisconnectedPoll, testing::Values(AF_INET, AF_INET6));

class TcpConnectCompletion : public testing::TestWithParam<int> {
 protected:
    void ExpectResetAfterShutdown();
    Fd listener_, client_, accepted_;

    void Wait(int fd, short requested, short* returned = nullptr) {
        pollfd event{fd, requested, 0};
        ASSERT_EQ(poll(&event, 1, 3000), 1) << strerror(errno);
        ASSERT_NE(event.revents & requested, 0);
        if (returned) *returned = event.revents;
    }
    void SetUp() override {
        int family = GetParam();
        listener_.Set(socket(family, SOCK_STREAM | SOCK_NONBLOCK, 0));
        client_.Set(socket(family, SOCK_STREAM | SOCK_NONBLOCK, 0));
        ASSERT_GE(listener_.get(), 0); ASSERT_GE(client_.get(), 0);
        sockaddr_storage address{};
        socklen_t size;
        if (family == AF_INET) {
            auto* local = reinterpret_cast<sockaddr_in*>(&address);
            local->sin_family = family; local->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
            size = sizeof(*local);
        } else {
            auto* local = reinterpret_cast<sockaddr_in6*>(&address);
            local->sin6_family = family; local->sin6_addr = in6addr_loopback;
            size = sizeof(*local);
        }
        ASSERT_EQ(bind(listener_.get(), reinterpret_cast<sockaddr*>(&address), size), 0);
        ASSERT_EQ(getsockname(listener_.get(), reinterpret_cast<sockaddr*>(&address), &size), 0);
        ASSERT_EQ(listen(listener_.get(), 1), 0);
        int result = connect(client_.get(), reinterpret_cast<sockaddr*>(&address), size);
        if (result < 0) { ASSERT_EQ(errno, EINPROGRESS) << strerror(errno); }
        ASSERT_NO_FATAL_FAILURE(Wait(client_.get(), POLLOUT));
        int error = -1; socklen_t error_size = sizeof(error);
        ASSERT_EQ(getsockopt(client_.get(), SOL_SOCKET, SO_ERROR, &error, &error_size), 0);
        ASSERT_EQ(error, 0) << strerror(error);
        ASSERT_NO_FATAL_FAILURE(Wait(listener_.get(), POLLIN));
        accepted_.Set(accept4(listener_.get(), nullptr, nullptr, SOCK_NONBLOCK));
        ASSERT_GE(accepted_.get(), 0) << strerror(errno);
        // Do not send, recv, repeat connect, or shutdown on the client here:
        // any of these could conceal a missing connection-completion handoff.
    }
};

TEST_P(TcpConnectCompletion, FirstPeerDataIsReadableWithoutClientSend) {
    constexpr char payload[] = "first peer bytes";
    ASSERT_EQ(send(accepted_.get(), payload, sizeof(payload), MSG_NOSIGNAL),
              static_cast<ssize_t>(sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(Wait(client_.get(), POLLIN));
    char received[sizeof(payload)]{};
    size_t total = 0;
    while (total < sizeof(received)) {
        ASSERT_NO_FATAL_FAILURE(Wait(client_.get(), POLLIN));
        ssize_t count = recv(client_.get(), received + total, sizeof(received) - total, 0);
        ASSERT_GT(count, 0) << strerror(errno);
        total += count;
    }
    EXPECT_EQ(memcmp(received, payload, sizeof(payload)), 0);
}

TEST_P(TcpConnectCompletion, FirstPeerFinIsReadableWithoutClientSend) {
    ASSERT_EQ(shutdown(accepted_.get(), SHUT_WR), 0);
    short events = 0;
    ASSERT_NO_FATAL_FAILURE(Wait(client_.get(), POLLIN | POLLRDHUP, &events));
    EXPECT_NE(events & POLLIN, 0);
    EXPECT_NE(events & POLLRDHUP, 0);
    EXPECT_EQ(events & (POLLERR | POLLHUP), 0) << "peer half-close is not full hangup";
    char byte;
    ASSERT_EQ(recv(client_.get(), &byte, 1, 0), 0) << strerror(errno);
    // EOF is level-triggered, including after the application consumes it.
    ASSERT_NO_FATAL_FAILURE(Wait(client_.get(), POLLIN));
    ASSERT_EQ(recv(client_.get(), &byte, 1, 0), 0);
}

void TcpConnectCompletion::ExpectResetAfterShutdown() {
    linger reset{1, 0};
    ASSERT_EQ(setsockopt(accepted_.get(), SOL_SOCKET, SO_LINGER, &reset, sizeof(reset)), 0);
    ASSERT_EQ(close(accepted_.get()), 0);
    accepted_.Set(-1);
    ASSERT_NO_FATAL_FAILURE(Wait(client_.get(), POLLERR));
    ASSERT_EQ(shutdown(client_.get(), SHUT_RDWR), -1);
    EXPECT_EQ(errno, ENOTCONN);
    sockaddr_storage addr{};
    auto* endpoint = reinterpret_cast<sockaddr*>(&addr);
    socklen_t length = sizeof(addr);
    ASSERT_EQ(getsockname(listener_.get(), endpoint, &length), 0);
    EXPECT_EQ(connect(client_.get(), endpoint, length), -1);
    EXPECT_EQ(errno, EINVAL);
    for (int expected : {ECONNRESET, 0}) {
        int error = -1;
        socklen_t size = sizeof(error);
        ASSERT_EQ(getsockopt(client_.get(), SOL_SOCKET, SO_ERROR, &error, &size), 0);
        EXPECT_EQ(error, expected);
    }
}

TEST_P(TcpConnectCompletion, ShutdownPreservesPeerReset) {
    ExpectResetAfterShutdown();
}

TEST_P(TcpConnectCompletion, ShutdownPreservesCorkedReset) {
    int on = 1;
    ASSERT_EQ(setsockopt(client_.get(), IPPROTO_TCP, TCP_CORK, &on, sizeof(on)), 0);
    ASSERT_EQ(send(client_.get(), "x", 1, MSG_NOSIGNAL), 1);
    ExpectResetAfterShutdown();
}

INSTANTIATE_TEST_SUITE_P(IpFamilies, TcpConnectCompletion,
                        testing::Values(AF_INET, AF_INET6),
                        [](const testing::TestParamInfo<int>& info) {
                            return info.param == AF_INET ? "IPv4" : "IPv6";
                        });
}  // namespace

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
