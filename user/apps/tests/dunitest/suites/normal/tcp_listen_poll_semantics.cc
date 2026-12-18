// 监听套接字 poll 就绪掩码的回归测试。
//
// Linux 6.6 语义（net/ipv4/tcp.c: tcp_poll）：
//   if (state == TCP_LISTEN)
//           return inet_csk_listen_poll(sk);
// 而 include/net/inet_connection_sock.h: inet_csk_listen_poll() 为
//   return !reqsk_queue_empty(&inet_csk(sk)->icsk_accept_queue) ? (EPOLLIN | EPOLLRDNORM) : 0;
// 也就是说 LISTEN 套接字的就绪掩码每次调用都重算，且永远不会出现 POLLHUP/POLLERR。
//
// Check both level readiness and edge delivery across listener transitions.

#include <gtest/gtest.h>

#include <arpa/inet.h>
#include <errno.h>
#include <linux/tcp.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <unistd.h>

#include <atomic>
#include <chrono>
#include <cstddef>
#include <cstring>
#include <string>
#include <thread>

namespace {

class FdGuard {
  public:
    explicit FdGuard(int fd = -1) : fd_(fd) {}
    FdGuard(const FdGuard&) = delete;
    FdGuard& operator=(const FdGuard&) = delete;
    FdGuard(FdGuard&& other) noexcept : fd_(other.fd_) { other.fd_ = -1; }
    FdGuard& operator=(FdGuard&&) = delete;

    ~FdGuard() { Reset(); }

    int Get() const { return fd_; }

    void Reset(int fd = -1) {
        if (fd_ >= 0) {
            close(fd_);
        }
        fd_ = fd;
    }

  private:
    int fd_;
};

std::string ErrnoString(int err) {
    return std::to_string(err) + " (" + std::strerror(err) + ")";
}

int NewTcpSocket() {
    return socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
}

sockaddr_in LoopbackAddr(uint16_t port = 0) {
    sockaddr_in addr {};
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port = htons(port);
    return addr;
}

// 绑定到 127.0.0.1:0 并返回内核选定的端口。
uint16_t BindLoopback(int fd) {
    sockaddr_in addr = LoopbackAddr();
    EXPECT_EQ(bind(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)), 0)
            << "bind(127.0.0.1:0) failed: " << ErrnoString(errno);

    sockaddr_in bound {};
    socklen_t len = sizeof(bound);
    EXPECT_EQ(getsockname(fd, reinterpret_cast<sockaddr*>(&bound), &len), 0)
            << "getsockname failed: " << ErrnoString(errno);
    return ntohs(bound.sin_port);
}

struct PollOutcome {
    int ret;
    short revents;
};

PollOutcome PollFd(int fd, short events, int timeout_ms) {
    pollfd pfd = {fd, events, 0};
    int ret;
    do {
        ret = poll(&pfd, 1, timeout_ms);
    } while (ret < 0 && errno == EINTR);
    return PollOutcome {ret, pfd.revents};
}

// LISTEN 套接字永不报告 POLLHUP/POLLERR/POLLRDHUP（Linux 语义）。
void ExpectNoHangup(const PollOutcome& outcome) {
    EXPECT_EQ(outcome.revents & POLLHUP, 0) << "revents=" << outcome.revents;
    EXPECT_EQ(outcome.revents & POLLERR, 0) << "revents=" << outcome.revents;
}

FdGuard ConnectTo(uint16_t port) {
    FdGuard connector(NewTcpSocket());
    EXPECT_GE(connector.Get(), 0) << "socket failed: " << ErrnoString(errno);

    sockaddr_in addr = LoopbackAddr(port);
    EXPECT_EQ(connect(connector.Get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr)), 0)
            << "connect(127.0.0.1:" << port << ") failed: " << ErrnoString(errno);
    return connector;
}

}  // namespace

// 对齐 gVisor SimpleTcpSocketTest.PollAroundAccept：无连接时不就绪，连接到来后就绪，
// accept 之后重新变为不就绪。
TEST(TcpListenPollSemantics, ListenerPollAroundAccept) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0) << "socket failed: " << ErrnoString(errno);
    uint16_t port = BindLoopback(listener.Get());
    ASSERT_NE(port, 0);
    ASSERT_EQ(listen(listener.Get(), SOMAXCONN), 0) << "listen failed: " << ErrnoString(errno);

    PollOutcome before = PollFd(listener.Get(), POLLIN, 0);
    EXPECT_EQ(before.ret, 0) << "监听套接字没有 pending 连接时 poll 必须返回 0";
    ExpectNoHangup(before);

    FdGuard connector = ConnectTo(port);

    PollOutcome pending = PollFd(listener.Get(), POLLIN, 2000);
    EXPECT_EQ(pending.ret, 1) << "有 pending 连接时监听套接字必须就绪";
    EXPECT_NE(pending.revents & POLLIN, 0) << "revents=" << pending.revents;
    ExpectNoHangup(pending);

    FdGuard accepted(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(accepted.Get(), 0) << "accept failed: " << ErrnoString(errno);

    PollOutcome after = PollFd(listener.Get(), POLLIN, 0);
    EXPECT_EQ(after.ret, 0) << "accept 之后监听套接字必须不再就绪";
    ExpectNoHangup(after);
}

// A bound socket reports an initial hangup. Closing another listener must
// neither replay that edge nor leave stale readiness after listen.
TEST(TcpListenPollSemantics, StaleHangupClearedAfterListen) {
    FdGuard target(NewTcpSocket());
    ASSERT_GE(target.Get(), 0) << "socket(target) failed: " << ErrnoString(errno);
    uint16_t port = BindLoopback(target.Get());
    ASSERT_NE(port, 0);

    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    epoll_event event {};
    event.events = EPOLLIN | EPOLLET;
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, target.Get(), &event), 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 1);
    ASSERT_NE(event.events & EPOLLHUP, 0u);

    {
        FdGuard other(NewTcpSocket());
        ASSERT_GE(other.Get(), 0) << "socket(other) failed: " << ErrnoString(errno);
        ASSERT_NE(BindLoopback(other.Get()), 0);
        ASSERT_EQ(listen(other.Get(), SOMAXCONN), 0)
                << "listen(other) failed: " << ErrnoString(errno);
    }
    EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 0);

    ASSERT_EQ(listen(target.Get(), SOMAXCONN), 0) << "listen(target) failed: "
                                                 << ErrnoString(errno);

    PollOutcome outcome = PollFd(target.Get(), POLLIN, 0);
    EXPECT_EQ(outcome.ret, 0) << "listen() 之后不得残留 bind 窗口期打上的 POLLHUP";
    ExpectNoHangup(outcome);

    FdGuard connector = ConnectTo(port);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_NE(event.events & EPOLLIN, 0u);
    EXPECT_EQ(event.events & EPOLLHUP, 0u);
    PollOutcome pending = PollFd(target.Get(), POLLIN, 2000);
    EXPECT_EQ(pending.ret, 1) << "修复后 accept 就绪路径必须仍然可用";
    EXPECT_NE(pending.revents & POLLIN, 0) << "revents=" << pending.revents;
    ExpectNoHangup(pending);
}

// 覆盖 CI 中的竞态窗口：bind() 与 listen() 之间给后台 iface poll/NAPI 线程通知的机会，
// listen() 之后 poll 仍必须是完全重算的结果。
TEST(TcpListenPollSemantics, BackgroundPollDoesNotPoisonListener) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0) << "socket failed: " << ErrnoString(errno);
    uint16_t port = BindLoopback(listener.Get());
    ASSERT_NE(port, 0);

    usleep(50 * 1000);

    ASSERT_EQ(listen(listener.Get(), SOMAXCONN), 0) << "listen failed: " << ErrnoString(errno);

    PollOutcome outcome = PollFd(listener.Get(), POLLIN, 0);
    EXPECT_EQ(outcome.ret, 0) << "后台通知不得让监听套接字残留 POLLHUP";
    ExpectNoHangup(outcome);

    FdGuard connector = ConnectTo(port);
    PollOutcome pending = PollFd(listener.Get(), POLLIN, 2000);
    EXPECT_EQ(pending.ret, 1);
    EXPECT_NE(pending.revents & POLLIN, 0) << "revents=" << pending.revents;
}

TEST(TcpListenPollSemantics, RelistenAfterAcceptingOnlyChild) {
    FdGuard listener(socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, IPPROTO_TCP));
    ASSERT_GE(listener.Get(), 0);
    // Keep the accepted stream alive while allowing reuse of its local port.
    int reuse = 1;
    ASSERT_EQ(setsockopt(listener.Get(), SOL_SOCKET, SO_REUSEADDR, &reuse, sizeof(reuse)), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), 0), 0);
    FdGuard first = ConnectTo(port);
    ASSERT_EQ(PollFd(listener.Get(), POLLIN, 2000).ret, 1);
    FdGuard child(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(child.Get(), 0);
    ASSERT_EQ(shutdown(listener.Get(), SHUT_RD), 0);
    ASSERT_EQ(listen(listener.Get(), 0), 0);

    sockaddr_in addr {};
    socklen_t len = sizeof(addr);
    ASSERT_EQ(getsockname(listener.Get(), reinterpret_cast<sockaddr*>(&addr), &len), 0);
    FdGuard second = ConnectTo(ntohs(addr.sin_port));
    ASSERT_EQ(PollFd(listener.Get(), POLLIN, 2000).ret, 1);
    FdGuard next(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(next.Get(), 0);

    ASSERT_EQ(send(first.Get(), "x", 1, 0), 1);
    ASSERT_EQ(PollFd(child.Get(), POLLIN, 2000).ret, 1);
    char byte;
    ASSERT_EQ(recv(child.Get(), &byte, 1, MSG_DONTWAIT), 1);
    EXPECT_EQ(byte, 'x');
}

TEST(TcpListenPollSemantics, RelistenRestoresEpollNotifications) {
    FdGuard listener(socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, IPPROTO_TCP));
    ASSERT_GE(listener.Get(), 0);
    BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), SOMAXCONN), 0);

    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    epoll_event event {};
    event.events = EPOLLIN | EPOLLET;
    event.data.fd = listener.Get();
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, listener.Get(), &event), 0);
    ASSERT_EQ(shutdown(listener.Get(), SHUT_RD), 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_NE(event.events & EPOLLHUP, 0u);

    ASSERT_EQ(listen(listener.Get(), SOMAXCONN), 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 0);
    // The kernel may have selected a new ephemeral port.
    sockaddr_in addr {};
    socklen_t len = sizeof(addr);
    ASSERT_EQ(getsockname(listener.Get(), reinterpret_cast<sockaddr*>(&addr), &len), 0);
    FdGuard connector = ConnectTo(ntohs(addr.sin_port));
    // Polling the listener directly would refresh its cached readiness.
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_EQ(event.data.fd, listener.Get());
    ASSERT_NE(event.events & EPOLLIN, 0u);
    FdGuard accepted(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(accepted.Get(), 0);
}

TEST(TcpListenPollSemantics, UnrelatedListenerCloseDoesNotMakeEpollReadable) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), SOMAXCONN), 0);

    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    epoll_event event {};
    event.events = EPOLLIN;
    event.data.fd = listener.Get();
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, listener.Get(), &event), 0);
    ASSERT_EQ(PollFd(epfd.Get(), POLLIN, 0).ret, 0);

    {
        FdGuard other(NewTcpSocket());
        ASSERT_GE(other.Get(), 0);
        BindLoopback(other.Get());
        ASSERT_EQ(listen(other.Get(), SOMAXCONN), 0);
    }

    // Observe the epoll descriptor before epoll_wait can discard stale entries.
    EXPECT_EQ(PollFd(epfd.Get(), POLLIN, 0).ret, 0);
    EXPECT_EQ(PollFd(listener.Get(), POLLIN, 0).ret, 0);
    EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 0);

    FdGuard connector = ConnectTo(port);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_EQ(event.data.fd, listener.Get());
    EXPECT_NE(event.events & EPOLLIN, 0u);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 1);
    FdGuard accepted(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(accepted.Get(), 0);
    EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 0);
}

namespace {

void SetChildOptions(int fd, int enabled) {
    const char* algorithm = enabled ? "reno" : "cubic";
    ASSERT_EQ(setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &enabled, sizeof(enabled)), 0);
    ASSERT_EQ(setsockopt(fd, SOL_SOCKET, SO_OOBINLINE, &enabled, sizeof(enabled)), 0);
    ASSERT_EQ(setsockopt(fd, IPPROTO_TCP, TCP_CONGESTION, algorithm, std::strlen(algorithm)), 0);
}

void CheckChildOptions(int fd, int expected) {
    int value = -1;
    socklen_t len = sizeof(value);
    ASSERT_EQ(getsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &value, &len), 0);
    EXPECT_EQ(value, expected);
    len = sizeof(value);
    ASSERT_EQ(getsockopt(fd, SOL_SOCKET, SO_OOBINLINE, &value, &len), 0);
    EXPECT_EQ(value, expected);
    char algorithm[32] {};
    len = sizeof(algorithm);
    ASSERT_EQ(getsockopt(fd, IPPROTO_TCP, TCP_CONGESTION, algorithm, &len), 0);
    EXPECT_STREQ(algorithm, expected ? "reno" : "cubic");
}

}  // namespace

TEST(TcpListenPollSemantics, AcceptedChildKeepsWindowOnCongestionReselection) {
    for (const char* algorithm : {"reno", "cubic"}) {
        SCOPED_TRACE(algorithm);
        FdGuard listener(NewTcpSocket());
        const uint16_t port = BindLoopback(listener.Get());
        ASSERT_EQ(setsockopt(listener.Get(), IPPROTO_TCP, TCP_CONGESTION, algorithm, std::strlen(algorithm)), 0);
        ASSERT_EQ(listen(listener.Get(), 4), 0);
        FdGuard client = ConnectTo(port);
        FdGuard child(accept(listener.Get(), nullptr, nullptr));
        ASSERT_GE(child.Get(), 0);

        // The reply acknowledges the data before we sample the sender's window.
        char data[4096] {};
        ASSERT_EQ(send(child.Get(), data, sizeof(data), 0), sizeof(data));
        ASSERT_EQ(recv(client.Get(), data, sizeof(data), MSG_WAITALL), sizeof(data));
        ASSERT_EQ(send(client.Get(), data, 1, 0), 1);
        ASSERT_EQ(recv(child.Get(), data, 1, 0), 1);

        tcp_info before {}, after {};
        socklen_t len = sizeof(before);
        ASSERT_EQ(getsockopt(child.Get(), IPPROTO_TCP, TCP_INFO, &before, &len), 0);
        ASSERT_GT(before.tcpi_snd_cwnd, 0u);
        ASSERT_EQ(setsockopt(child.Get(), IPPROTO_TCP, TCP_CONGESTION, algorithm, std::strlen(algorithm)), 0);
        len = sizeof(after);
        ASSERT_EQ(getsockopt(child.Get(), IPPROTO_TCP, TCP_INFO, &after, &len), 0);
        EXPECT_EQ(after.tcpi_snd_cwnd, before.tcpi_snd_cwnd);
    }
}

TEST(TcpListenPollSemantics, QueuedChildrenKeepHandshakeOptions) {
    for (int initial : {0, 1}) {
        FdGuard listener(socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, IPPROTO_TCP));
        ASSERT_GE(listener.Get(), 0);
        const uint16_t port = BindLoopback(listener.Get());
        ASSERT_EQ(listen(listener.Get(), 4), 0);
        ASSERT_NO_FATAL_FAILURE(SetChildOptions(listener.Get(), initial));
        FdGuard first = ConnectTo(port);
        ASSERT_EQ(PollFd(listener.Get(), POLLIN, 2000).ret, 1);
        if (initial) {
            ASSERT_EQ(shutdown(first.Get(), SHUT_WR), 0);
        }
        ASSERT_NO_FATAL_FAILURE(SetChildOptions(listener.Get(), !initial));
        FdGuard second = ConnectTo(port);
        FdGuard a(accept(listener.Get(), nullptr, nullptr));
        ASSERT_GE(a.Get(), 0);
        CheckChildOptions(a.Get(), initial);
        ASSERT_EQ(PollFd(listener.Get(), POLLIN, 2000).ret, 1);
        FdGuard b(accept(listener.Get(), nullptr, nullptr));
        ASSERT_GE(b.Get(), 0);
        CheckChildOptions(b.Get(), !initial);
    }
}

TEST(TcpListenPollSemantics, RelistenRestoresCurrentChildOptions) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), 0), 0);
    ASSERT_NO_FATAL_FAILURE(SetChildOptions(listener.Get(), 0));
    FdGuard first = ConnectTo(port);
    ASSERT_EQ(PollFd(listener.Get(), POLLIN, 2000).ret, 1);
    ASSERT_NO_FATAL_FAILURE(SetChildOptions(listener.Get(), 1));
    ASSERT_EQ(shutdown(listener.Get(), SHUT_RD), 0);
    ASSERT_EQ(listen(listener.Get(), 0), 0);
    sockaddr_in bound {};
    socklen_t len = sizeof(bound);
    ASSERT_EQ(getsockname(listener.Get(), reinterpret_cast<sockaddr*>(&bound), &len), 0);
    FdGuard next = ConnectTo(ntohs(bound.sin_port));
    ASSERT_EQ(PollFd(listener.Get(), POLLIN, 2000).ret, 1);
    FdGuard child(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(child.Get(), 0);
    CheckChildOptions(child.Get(), 1);
}

TEST(TcpListenPollSemantics, ListenerEdgeTracksEachNewChild) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), 4), 0);
    FdGuard reserved(NewTcpSocket());
    ASSERT_GE(reserved.Get(), 0);
    sockaddr_in addr = LoopbackAddr(BindLoopback(reserved.Get()));

    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    epoll_event event {};
    event.events = EPOLLIN | EPOLLET;
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, listener.Get(), &event), 0);
    FdGuard first = ConnectTo(port);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & EPOLLIN, 0u);
    ASSERT_EQ(PollFd(listener.Get(), POLLIN, 0).ret, 1);

    FdGuard other(NewTcpSocket());
    ASSERT_GE(other.Get(), 0);
    ASSERT_EQ(connect(other.Get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr)), -1);
    ASSERT_EQ(errno, ECONNREFUSED);
    EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 20), 0);

    // A second handshake creates a new edge without an intervening empty queue.
    FdGuard second = ConnectTo(port);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & EPOLLIN, 0u);
    FdGuard a(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(a.Get(), 0);
    ASSERT_EQ(PollFd(listener.Get(), POLLIN, 0).ret, 1);
    EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 20), 0);
    FdGuard b(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(b.Get(), 0);
    EXPECT_EQ(PollFd(listener.Get(), POLLIN, 0).ret, 0);
}

TEST(TcpListenPollSemantics, QuietReaderWakesForItsOwnDataAndFin) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), 2), 0);
    FdGuard peer = ConnectTo(port);
    FdGuard reader(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(reader.Get(), 0);
    FdGuard sender = ConnectTo(port);
    FdGuard sink(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(sink.Get(), 0);
    timeval timeout{2, 0};
    for (int fd : {reader.Get(), sink.Get(), peer.Get()}) {
        ASSERT_EQ(setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)), 0);
    }

    // Keep a second stream active while the reader waits for its own peer.
    std::thread traffic([&] {
        for (int i = 0; i < 16; ++i) {
            char byte = 0;
            ASSERT_EQ(send(sender.Get(), "x", 1, MSG_NOSIGNAL), 1);
            ASSERT_EQ(recv(sink.Get(), &byte, 1, 0), 1);
            ASSERT_EQ(byte, 'x');
        }
        ASSERT_EQ(send(peer.Get(), "y", 1, MSG_NOSIGNAL), 1);
        // Wait for the reply so FIN cannot mask a missed data wakeup.
        char reply = 0;
        ASSERT_EQ(recv(peer.Get(), &reply, 1, 0), 1);
        ASSERT_EQ(reply, 'z');
        ASSERT_EQ(shutdown(peer.Get(), SHUT_WR), 0);
    });
    // The receive timeout rechecks readiness and can hide a missed wake.
    // Require both reads to finish before that fallback can run.
    using Clock = std::chrono::steady_clock;
    const auto limit = std::chrono::milliseconds(1500);
    char byte = 0;
    const auto data_start = Clock::now();
    EXPECT_EQ(recv(reader.Get(), &byte, 1, 0), 1);
    EXPECT_LT(Clock::now() - data_start, limit);
    EXPECT_EQ(byte, 'y');
    EXPECT_EQ(send(reader.Get(), "z", 1, MSG_NOSIGNAL), 1);
    const auto fin_start = Clock::now();
    EXPECT_EQ(recv(reader.Get(), &byte, 1, 0), 0);
    EXPECT_LT(Clock::now() - fin_start, limit);
    traffic.join();
}

TEST(TcpListenPollSemantics, UnrelatedRefusalDoesNotRepeatEstablishedWriteEdge) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), 1), 0);
    FdGuard client = ConnectTo(port);
    FdGuard server(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(server.Get(), 0);

    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    for (int fd : {server.Get(), client.Get()}) {
        epoll_event event {};
        event.events = EPOLLOUT | EPOLLIN | EPOLLET | EPOLLRDHUP;
        event.data.fd = fd;
        ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, fd, &event), 0);
        ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
        ASSERT_EQ(event.data.fd, fd);
        ASSERT_EQ(event.events, static_cast<unsigned>(EPOLLOUT));
    }

    // Reserving the destination without listening keeps the refusal local.
    FdGuard reserved(NewTcpSocket());
    ASSERT_GE(reserved.Get(), 0);
    sockaddr_in addr = LoopbackAddr(BindLoopback(reserved.Get()));
    FdGuard other(NewTcpSocket());
    ASSERT_GE(other.Get(), 0);
    ASSERT_EQ(connect(other.Get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr)), -1);
    ASSERT_EQ(errno, ECONNREFUSED);

    epoll_event event {};
    EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 20), 0);
    EXPECT_EQ(PollFd(server.Get(), POLLOUT, 0).ret, 1);
    ASSERT_EQ(send(client.Get(), "x", 1, 0), 1);
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_DEL, client.Get(), nullptr), 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_EQ(event.data.fd, server.Get());
    EXPECT_NE(event.events & EPOLLIN, 0u);
}

static void CheckUnreadInput(bool backlog, bool full = false) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_NE(port, 0);
    if (backlog) {
        const int window = 4096;
        ASSERT_EQ(setsockopt(listener.Get(), SOL_SOCKET, SO_RCVBUF, &window, sizeof(window)), 0);
    }
    ASSERT_EQ(listen(listener.Get(), 1), 0);
    FdGuard reader = ConnectTo(port);
    FdGuard writer(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(writer.Get(), 0);
    if (backlog) {
        const int capacity = full ? 8192 : 512 * 1024;
        ASSERT_EQ(setsockopt(reader.Get(), SOL_SOCKET, SO_SNDBUF, &capacity, sizeof(capacity)), 0);
        const std::string data(96 * 1024, 'x');
        if (full) {
            ASSERT_GT(send(reader.Get(), data.data(), data.size(), MSG_DONTWAIT), 0);
        } else {
            ASSERT_EQ(send(reader.Get(), data.data(), data.size(), MSG_DONTWAIT),
                      static_cast<ssize_t>(data.size()));
            ASSERT_NE(PollFd(reader.Get(), POLLOUT, 0).revents & POLLOUT, 0);
        }
    }
    FdGuard reserved(NewTcpSocket());
    ASSERT_GE(reserved.Get(), 0);
    sockaddr_in addr = LoopbackAddr(BindLoopback(reserved.Get()));
    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    epoll_event event {};
    event.events = EPOLLIN | EPOLLET | EPOLLRDHUP;
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, reader.Get(), &event), 0);

    ASSERT_EQ(send(writer.Get(), "ab", 2, 0), 2);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & EPOLLIN, 0u);
    char byte;
    ASSERT_EQ(recv(reader.Get(), &byte, 1, MSG_DONTWAIT), 1);
    ASSERT_EQ(byte, 'a');
    ASSERT_EQ(PollFd(reader.Get(), POLLIN, 0).ret, 1);

    if (backlog) {
        tcp_info info {};
        socklen_t length = sizeof(info);
        ASSERT_EQ(getsockopt(reader.Get(), IPPROTO_TCP, TCP_INFO, &info, &length), 0);
        ASSERT_GE(length, offsetof(tcp_info, tcpi_notsent_bytes) + sizeof(info.tcpi_notsent_bytes));
        ASSERT_GT(info.tcpi_notsent_bytes, 0u);
        if (full) {
            // The first inbound payload may acknowledge some of the send queue.
            const std::string data(64 * 1024, 'x');
            for (int i = 0; i < 64; ++i) {
                if (send(reader.Get(), data.data(), data.size(), MSG_DONTWAIT) < 0) {
                    ASSERT_EQ(errno, EAGAIN);
                    break;
                }
            }
            ASSERT_EQ(PollFd(reader.Get(), POLLOUT, 0).revents & POLLOUT, 0);
            // Discard any wake from refilling the send buffer before the refusal.
            ASSERT_GE(epoll_wait(epfd.Get(), &event, 1, 0), 0);
            ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 0);
        }
    }
    FdGuard other(NewTcpSocket());
    ASSERT_GE(other.Get(), 0);
    ASSERT_EQ(connect(other.Get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr)), -1);
    ASSERT_EQ(errno, ECONNREFUSED);
    EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 20), 0);

    // Input remains readable throughout. A second arrival still needs an edge.
    ASSERT_EQ(send(writer.Get(), "c", 1, 0), 1);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_NE(event.events & EPOLLIN, 0u);
    char tail[2];
    ASSERT_EQ(recv(reader.Get(), tail, sizeof(tail), MSG_DONTWAIT), 2);
    EXPECT_EQ(tail[0], 'b');
    EXPECT_EQ(tail[1], 'c');
    ASSERT_EQ(shutdown(writer.Get(), SHUT_WR), 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_NE(event.events & EPOLLRDHUP, 0u);
}

TEST(TcpListenPollSemantics, SuccessfulSendDoesNotReplayUnreadInput) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), 1), 0);
    FdGuard client = ConnectTo(port);
    FdGuard peer(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(peer.Get(), 0);
    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    epoll_event event {};
    event.events = EPOLLIN | EPOLLET;
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, client.Get(), &event), 0);
    ASSERT_EQ(send(peer.Get(), "a", 1, 0), 1);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & EPOLLIN, 0u);

    auto check_reply = [&](int flags, bool uncork) {
        ASSERT_EQ(send(client.Get(), "x", 1, flags), 1);
        if (uncork) {
            const int off = 0;
            ASSERT_EQ(setsockopt(client.Get(), IPPROTO_TCP, TCP_CORK, &off, sizeof(off)), 0);
        }
        ASSERT_EQ(PollFd(peer.Get(), POLLIN, 2000).ret, 1);
        char byte;
        ASSERT_EQ(recv(peer.Get(), &byte, 1, MSG_DONTWAIT), 1);
        ASSERT_EQ(byte, 'x');
        EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 0);
    };
    ASSERT_NO_FATAL_FAILURE(check_reply(0, false));
    ASSERT_NO_FATAL_FAILURE(check_reply(MSG_DONTWAIT, false));
    const int on = 1;
    ASSERT_EQ(setsockopt(client.Get(), IPPROTO_TCP, TCP_CORK, &on, sizeof(on)), 0);
    // Let the timer flush one reply, then push the next one explicitly.
    ASSERT_NO_FATAL_FAILURE(check_reply(0, false));
    ASSERT_NO_FATAL_FAILURE(check_reply(MSG_DONTWAIT, true));

    ASSERT_EQ(send(peer.Get(), "b", 1, 0), 1);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & EPOLLIN, 0u);
    char bytes[2];
    ASSERT_EQ(recv(client.Get(), bytes, sizeof(bytes), MSG_DONTWAIT), 2);
    EXPECT_EQ(bytes[0], 'a');
    EXPECT_EQ(bytes[1], 'b');
}

TEST(TcpListenPollSemantics, UnrelatedRefusalDoesNotReplayUnreadInput) {
    CheckUnreadInput(false);
}

TEST(TcpListenPollSemantics, OutstandingSendDoesNotReplayUnreadInput) {
    CheckUnreadInput(true);
}

TEST(TcpListenPollSemantics, BlockedSendDoesNotReplayUnreadInput) {
    CheckUnreadInput(true, true);
}

static void CheckPendingEdge(bool urgent) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_NE(port, 0);
    ASSERT_EQ(listen(listener.Get(), 1), 0);
    FdGuard client = ConnectTo(port);
    FdGuard server(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(server.Get(), 0);
    FdGuard reserved(NewTcpSocket());
    ASSERT_GE(reserved.Get(), 0);
    sockaddr_in addr = LoopbackAddr(BindLoopback(reserved.Get()));
    ASSERT_NE(addr.sin_port, 0);
    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    epoll_event event {};
    const uint32_t mask = urgent ? EPOLLPRI : EPOLLERR;
    event.events = mask | EPOLLET;
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, client.Get(), &event), 0);
    if (urgent) {
        ASSERT_EQ(send(server.Get(), "a", 1, MSG_OOB), 1);
    } else {
        linger reset {1, 0};
        ASSERT_EQ(setsockopt(server.Get(), SOL_SOCKET, SO_LINGER, &reset, sizeof(reset)), 0);
        server.Reset();
    }
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & mask, 0u);
    ASSERT_NE(PollFd(client.Get(), POLLPRI, 0).revents & mask, 0u);
    FdGuard other(NewTcpSocket());
    ASSERT_GE(other.Get(), 0);
    ASSERT_EQ(connect(other.Get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr)), -1);
    ASSERT_EQ(errno, ECONNREFUSED);
    EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 20), 0);
    if (urgent) {
        ASSERT_EQ(send(server.Get(), "b", 1, MSG_OOB), 1);
        ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
        EXPECT_NE(event.events & EPOLLPRI, 0u);
        char byte;
        ASSERT_EQ(recv(client.Get(), &byte, 1, MSG_OOB | MSG_DONTWAIT), 1);
        EXPECT_EQ(byte, 'b');
    } else {
        int error = 0;
        socklen_t len = sizeof(error);
        ASSERT_EQ(getsockopt(client.Get(), SOL_SOCKET, SO_ERROR, &error, &len), 0);
        EXPECT_EQ(error, ECONNRESET);
    }
}

TEST(TcpListenPollSemantics, UnrelatedRefusalDoesNotReplayUrgentData) {
    CheckPendingEdge(true);
}

TEST(TcpListenPollSemantics, UnrelatedRefusalDoesNotReplayReset) {
    CheckPendingEdge(false);
}

TEST(TcpListenPollSemantics, UnrelatedRefusalDoesNotReplayPeerFin) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), 1), 0);
    FdGuard client = ConnectTo(port);
    FdGuard server(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(server.Get(), 0);
    FdGuard reserved(NewTcpSocket());
    ASSERT_GE(reserved.Get(), 0);
    sockaddr_in addr = LoopbackAddr(BindLoopback(reserved.Get()));
    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    epoll_event event {};
    event.events = EPOLLRDHUP | EPOLLET;
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, client.Get(), &event), 0);
    ASSERT_EQ(shutdown(server.Get(), SHUT_WR), 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & EPOLLRDHUP, 0u);
    ASSERT_EQ(event.events & EPOLLHUP, 0u);
    ASSERT_NE(PollFd(client.Get(), POLLIN, 0).revents & POLLIN, 0);

    FdGuard other(NewTcpSocket());
    ASSERT_GE(other.Get(), 0);
    ASSERT_EQ(connect(other.Get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr)), -1);
    ASSERT_EQ(errno, ECONNREFUSED);
    EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 20), 0);

    // Closing the remaining direction must still report a full hangup.
    ASSERT_EQ(shutdown(client.Get(), SHUT_WR), 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_NE(event.events & EPOLLHUP, 0u);
}

TEST(TcpListenPollSemantics, UnrelatedRefusalDoesNotReplayLocalShutdown) {
    for (int how : {SHUT_RD, SHUT_WR, SHUT_RDWR}) {
        SCOPED_TRACE(how);
        FdGuard listener(NewTcpSocket());
        ASSERT_GE(listener.Get(), 0);
        const uint16_t port = BindLoopback(listener.Get());
        ASSERT_EQ(listen(listener.Get(), 1), 0);
        FdGuard client = ConnectTo(port);
        FdGuard server(accept(listener.Get(), nullptr, nullptr));
        ASSERT_GE(server.Get(), 0);
        FdGuard reserved(NewTcpSocket());
        ASSERT_GE(reserved.Get(), 0);
        sockaddr_in addr = LoopbackAddr(BindLoopback(reserved.Get()));

        ASSERT_EQ(shutdown(client.Get(), how), 0);
        if (how != SHUT_RD) {
            // The FIN acknowledgement can itself wake writers. Register
            // only after the local send side has finished that transition.
            constexpr int kFinWait2 = 5;
            const auto end = std::chrono::steady_clock::now() + std::chrono::seconds(2);
            for (;;) {
                tcp_info info {};
                socklen_t length = sizeof(info);
                ASSERT_EQ(getsockopt(client.Get(), IPPROTO_TCP, TCP_INFO, &info, &length), 0);
                if (info.tcpi_state == kFinWait2) break;
                ASSERT_LT(std::chrono::steady_clock::now(), end);
                std::this_thread::yield();
            }
        }
        FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
        ASSERT_GE(epfd.Get(), 0);
        epoll_event event {};
        const uint32_t level = how == SHUT_WR ? EPOLLOUT : EPOLLRDHUP;
        event.events = EPOLLET | level;
        ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, client.Get(), &event), 0);
        ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
        ASSERT_NE(event.events & level, 0u);

        FdGuard other(NewTcpSocket());
        ASSERT_GE(other.Get(), 0);
        ASSERT_EQ(connect(other.Get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr)), -1);
        ASSERT_EQ(errno, ECONNREFUSED);
        EXPECT_EQ(epoll_wait(epfd.Get(), &event, 1, 20), 0);
        EXPECT_NE(PollFd(client.Get(), static_cast<short>(level), 0).revents & level, 0u);

        if (how == SHUT_WR) {
            event.events = EPOLLET | EPOLLIN | EPOLLRDHUP;
            ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_MOD, client.Get(), &event), 0);
            ASSERT_EQ(send(server.Get(), "x", 1, MSG_NOSIGNAL), 1);
            ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
            EXPECT_NE(event.events & EPOLLIN, 0u);
            char byte;
            ASSERT_EQ(recv(client.Get(), &byte, 1, MSG_DONTWAIT), 1);
            ASSERT_EQ(shutdown(server.Get(), SHUT_WR), 0);
            ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
            EXPECT_NE(event.events & EPOLLRDHUP, 0u);
        } else if (how == SHUT_RD) {
            ASSERT_EQ(send(client.Get(), "x", 1, MSG_NOSIGNAL), 1);
            ASSERT_NE(PollFd(server.Get(), POLLIN, 2000).revents & POLLIN, 0);
        }
    }
}

enum class WriteRecovery { Drain, Expand, MixedWaiters, PeerFin, ReadShutdown, Unread };

static void CheckWriteRecovery(WriteRecovery mode) {
    FdGuard listener(NewTcpSocket());
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_EQ(listen(listener.Get(), 1), 0);
    FdGuard reader = ConnectTo(port);
    FdGuard writer(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(writer.Get(), 0);
    const int size = 8192;
    ASSERT_EQ(setsockopt(writer.Get(), SOL_SOCKET, SO_SNDBUF, &size, sizeof(size)), 0);
    FdGuard epfd(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(epfd.Get(), 0);
    epoll_event event {};
    const bool check_input = mode == WriteRecovery::ReadShutdown || mode == WriteRecovery::Unread;
    event.events = EPOLLOUT | EPOLLET;
    if (!check_input) {
        event.events |= EPOLLRDHUP;
    }
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_ADD, writer.Get(), &event), 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & EPOLLOUT, 0u);

    // Establish the read condition before filling the sender. Reverse
    // traffic can acknowledge data and reopen a previously full buffer.
    const short read_interest = mode == WriteRecovery::ReadShutdown ? POLLRDHUP : POLLIN;
    if (check_input) {
        if (mode == WriteRecovery::ReadShutdown) {
            ASSERT_EQ(shutdown(writer.Get(), SHUT_RD), 0);
        } else {
            ASSERT_EQ(send(reader.Get(), "x", 1, MSG_NOSIGNAL), 1);
        }
        ASSERT_NE(PollFd(writer.Get(), read_interest, 2000).revents & read_interest, 0);
    }

    // An ACK can reopen space before the receiver window fills. Continue
    // until both observers agree that the sender is blocked.
    char data[size] {};
    size_t pending = 0;
    bool blocked = false;
    bool fin_pending = mode == WriteRecovery::PeerFin;
    for (int i = 0; i < 1024; ++i) {
        ssize_t n = send(writer.Get(), data, sizeof(data), MSG_DONTWAIT);
        if (n > 0) {
            pending += n;
            continue;
        }
        ASSERT_EQ(n, -1);
        ASSERT_EQ(errno, EAGAIN);
        auto state = PollFd(writer.Get(), POLLOUT, 50);
        ASSERT_GE(state.ret, 0);
        if (state.ret == 0 && epoll_wait(epfd.Get(), &event, 1, 0) == 0) {
            if (fin_pending) {
                event.events = EPOLLRDHUP | EPOLLET;
                ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_MOD, writer.Get(), &event), 0);
                ASSERT_EQ(shutdown(reader.Get(), SHUT_WR), 0);
                ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
                ASSERT_NE(event.events & EPOLLRDHUP, 0u);
                event.events = EPOLLOUT | EPOLLET;
                ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_MOD, writer.Get(), &event), 0);
                // The FIN may acknowledge data. Recheck backpressure before draining.
                fin_pending = false;
                continue;
            }
            if (check_input) {
                // A late ACK during the second observation also requires a refill.
                auto settled = PollFd(writer.Get(), POLLOUT, 50);
                ASSERT_GE(settled.ret, 0);
                if (settled.ret != 0) {
                    continue;
                }
            }
            blocked = true;
            break;
        }
    }
    ASSERT_TRUE(blocked);
    ASSERT_GT(pending, 0u);
    FdGuard input(check_input ? epoll_create1(EPOLL_CLOEXEC) : -1);
    if (check_input) {
        ASSERT_GE(input.Get(), 0);
        const uint32_t interest = mode == WriteRecovery::ReadShutdown ? EPOLLRDHUP : EPOLLIN;
        event.events = interest | EPOLLET;
        ASSERT_EQ(epoll_ctl(input.Get(), EPOLL_CTL_ADD, writer.Get(), &event), 0);
        ASSERT_EQ(epoll_wait(input.Get(), &event, 1, 2000), 1);
        ASSERT_NE(event.events & interest, 0u);
        ASSERT_EQ(PollFd(writer.Get(), POLLOUT, 0).ret, 0);
        ASSERT_EQ(epoll_wait(input.Get(), &event, 1, 0), 0);
        ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 0);
    }
    if (mode == WriteRecovery::MixedWaiters) {
        // All six callers use the same endpoint. No peer reads or writes
        // should be needed to release both writers after the resize.
        const timeval timeout {2, 0};
        for (int opt : {SO_RCVTIMEO, SO_SNDTIMEO}) {
            ASSERT_EQ(setsockopt(writer.Get(), SOL_SOCKET, opt, &timeout, sizeof(timeout)), 0);
        }
        std::atomic<int> started {0}, sent {0}, received {0};
        std::thread waiters[6];
        for (int i = 0; i < 6; ++i) {
            waiters[i] = std::thread([&, i] {
                ++started;
                if (i < 4) {
                    char byte;
                    recv(writer.Get(), &byte, 1, 0);
                    ++received;
                } else if (send(writer.Get(), "x", 1, MSG_NOSIGNAL) == 1) {
                    ++sent;
                }
            });
        }
        auto wait_for = [](const std::atomic<int>& count, int target) {
            using Clock = std::chrono::steady_clock;
            const auto deadline = Clock::now() + std::chrono::milliseconds(500);
            while (count.load() != target && Clock::now() < deadline) {
                usleep(1000);
            }
        };
        wait_for(started, 6);
        EXPECT_EQ(started.load(), 6);
        EXPECT_EQ(PollFd(writer.Get(), POLLOUT, 50).ret, 0);
        EXPECT_EQ(sent.load(), 0);
        EXPECT_EQ(received.load(), 0);
        const int bigger = 512 * 1024;
        EXPECT_EQ(setsockopt(writer.Get(), SOL_SOCKET, SO_SNDBUF, &bigger, sizeof(bigger)), 0);
        wait_for(sent, 2);
        EXPECT_EQ(sent.load(), 2);
        EXPECT_EQ(received.load(), 0);
        shutdown(writer.Get(), SHUT_RDWR);
        for (auto& waiter : waiters) {
            waiter.join();
        }
        return;
    }
    if (mode == WriteRecovery::Expand) {
        // No reads or further peer traffic should be needed to notify epoll.
        const int bigger = 512 * 1024;
        // Linux also reports write space when setting the same value again.
        for (int i = 0; i < 2; ++i) {
            ASSERT_EQ(setsockopt(writer.Get(), SOL_SOCKET, SO_SNDBUF, &bigger, sizeof(bigger)), 0);
            ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 0), 1);
            EXPECT_NE(event.events & EPOLLOUT, 0u);
        }
        return;
    }
    while (pending > 0) {
        ASSERT_EQ(PollFd(reader.Get(), POLLIN, 2000).ret, 1);
        ssize_t n = recv(reader.Get(), data, sizeof(data), MSG_DONTWAIT);
        ASSERT_GT(n, 0);
        ASSERT_LE(static_cast<size_t>(n), pending);
        pending -= n;
    }
    ASSERT_NE(PollFd(writer.Get(), POLLOUT, 2000).revents & POLLOUT, 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_NE(event.events & EPOLLOUT, 0u);

    if (check_input) {
        EXPECT_NE(PollFd(writer.Get(), read_interest, 0).revents & read_interest, 0);
        EXPECT_EQ(epoll_wait(input.Get(), &event, 1, 0), 0);
        return;
    }
    if (mode == WriteRecovery::PeerFin) {
        return;
    }

    // A pending write notification can coexist with the later FIN.
    event.events = EPOLLRDHUP | EPOLLET;
    ASSERT_EQ(epoll_ctl(epfd.Get(), EPOLL_CTL_MOD, writer.Get(), &event), 0);
    ASSERT_EQ(shutdown(reader.Get(), SHUT_WR), 0);
    ASSERT_EQ(epoll_wait(epfd.Get(), &event, 1, 2000), 1);
    EXPECT_NE(event.events & EPOLLRDHUP, 0u);
}

TEST(TcpListenPollSemantics, WriteSpaceRecoveryDoesNotReplayReadShutdown) {
    CheckWriteRecovery(WriteRecovery::ReadShutdown);
}

TEST(TcpListenPollSemantics, WriteSpaceRecoveryDoesNotReplayUnreadData) {
    CheckWriteRecovery(WriteRecovery::Unread);
}

TEST(TcpListenPollSemantics, WriteSpaceRecoveryAfterPeerFin) {
    CheckWriteRecovery(WriteRecovery::PeerFin);
}

TEST(TcpListenPollSemantics, PollDoesNotConsumeWriteEdgeAfterBackpressure) {
    CheckWriteRecovery(WriteRecovery::Drain);
}

TEST(TcpListenPollSemantics, SendBufferGrowthReportsWriteEdgeWithoutPeerTraffic) {
    CheckWriteRecovery(WriteRecovery::Expand);
}

TEST(TcpListenPollSemantics, SendBufferGrowthWakesWritersWithReadersWaiting) {
    CheckWriteRecovery(WriteRecovery::MixedWaiters);
}

static void CheckInputWakeKey(uint32_t read_interest, uint32_t flags) {
    FdGuard listener(socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, IPPROTO_TCP));
    ASSERT_GE(listener.Get(), 0);
    const uint16_t port = BindLoopback(listener.Get());
    ASSERT_NE(port, 0);
    ASSERT_EQ(listen(listener.Get(), 1), 0);
    FdGuard sender = ConnectTo(port);
    ASSERT_EQ(PollFd(listener.Get(), POLLIN, 2000).ret, 1);
    FdGuard receiver(accept(listener.Get(), nullptr, nullptr));
    ASSERT_GE(receiver.Get(), 0);
    FdGuard input(epoll_create1(EPOLL_CLOEXEC));
    FdGuard output(epoll_create1(EPOLL_CLOEXEC));
    ASSERT_GE(input.Get(), 0);
    ASSERT_GE(output.Get(), 0);
    epoll_event event {};
    event.events = read_interest | EPOLLET | flags;
    ASSERT_EQ(epoll_ctl(input.Get(), EPOLL_CTL_ADD, receiver.Get(), &event), 0);
    event.events = EPOLLOUT | EPOLLET | flags;
    ASSERT_EQ(epoll_ctl(output.Get(), EPOLL_CTL_ADD, receiver.Get(), &event), 0);
    ASSERT_EQ(epoll_wait(output.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & EPOLLOUT, 0u);

    // Read and write interests belong to different epoll instances. The
    // receiver stays writable and never queues bytes for transmission.
    ASSERT_EQ(send(sender.Get(), "x", 1, 0), 1);
    ASSERT_EQ(epoll_wait(input.Get(), &event, 1, 2000), 1);
    ASSERT_NE(event.events & read_interest, 0u);
    EXPECT_EQ(epoll_wait(output.Get(), &event, 1, 20), 0);
    const auto level = PollFd(receiver.Get(), POLLOUT, 0);
    ASSERT_EQ(level.ret, 1);
    EXPECT_NE(level.revents & POLLOUT, 0);
    ExpectNoHangup(level);
}

TEST(TcpListenPollSemantics, IncomingDataDoesNotRepeatWriteEdge) {
    CheckInputWakeKey(EPOLLIN, 0);
}

TEST(TcpListenPollSemantics, IncomingDataWakesNormalReadInterest) {
    CheckInputWakeKey(EPOLLRDNORM, 0);
}

TEST(TcpListenPollSemantics, IncomingDataSelectsExclusiveReadInterest) {
    CheckInputWakeKey(EPOLLIN, EPOLLEXCLUSIVE);
}

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
