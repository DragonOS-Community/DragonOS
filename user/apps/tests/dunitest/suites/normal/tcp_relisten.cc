#include "rtnetlink_route_test_support.h"

#include <arpa/inet.h>
#include <cerrno>
#include <chrono>
#include <climits>
#include <cstring>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>
#include <vector>

namespace {
class TcpRelisten : public testing::TestWithParam<int> {
 protected:
    std::vector<int> fds;
    int listener = -1;
    sockaddr_storage address{};
    socklen_t length = 0;

    int Socket(bool nonblock = false) {
        int fd = socket(GetParam() & 1 ? AF_INET6 : AF_INET,
                        SOCK_STREAM | (nonblock ? SOCK_NONBLOCK : 0), 0);
        if (fd >= 0) fds.push_back(fd);
        return fd;
    }
    void SetUp() override {
        listener = Socket(true);
        ASSERT_GE(listener, 0);
        if (GetParam() & 1) {
            auto* a = reinterpret_cast<sockaddr_in6*>(&address);
            a->sin6_family = AF_INET6;
            a->sin6_addr = GetParam() & 2 ? in6addr_any : in6addr_loopback;
            length = sizeof(*a);
        } else {
            auto* a = reinterpret_cast<sockaddr_in*>(&address);
            a->sin_family = AF_INET;
            a->sin_addr.s_addr = htonl(GetParam() & 2 ? INADDR_ANY : INADDR_LOOPBACK);
            length = sizeof(*a);
        }
        ASSERT_EQ(0, bind(listener, reinterpret_cast<sockaddr*>(&address), length));
        ASSERT_EQ(0, getsockname(listener, reinterpret_cast<sockaddr*>(&address), &length));
        if (GetParam() & 1)
            reinterpret_cast<sockaddr_in6*>(&address)->sin6_addr = in6addr_loopback;
        else
            reinterpret_cast<sockaddr_in*>(&address)->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    }
    void TearDown() override {
        for (auto i = fds.rbegin(); i != fds.rend(); ++i) close(*i);
    }
    int Connect() {
        int fd = Socket(true);
        EXPECT_GE(fd, 0);
        int result = connect(fd, reinterpret_cast<sockaddr*>(&address), length);
        EXPECT_TRUE(result == 0 || errno == EINPROGRESS) << strerror(errno);
        pollfd p{fd, POLLOUT, 0};
        EXPECT_EQ(1, poll(&p, 1, 2000));
        int error = -1;
        socklen_t n = sizeof(error);
        EXPECT_EQ(0, getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &n));
        EXPECT_EQ(0, error);
        return fd;
    }
    void AcceptData() {
        pollfd p{listener, POLLIN, 0};
        ASSERT_EQ(1, poll(&p, 1, 2000));
        int accepted = accept4(listener, nullptr, nullptr, SOCK_NONBLOCK);
        ASSERT_GE(accepted, 0) << strerror(errno);
        fds.push_back(accepted);
        p = {accepted, POLLIN, 0};
        ASSERT_EQ(1, poll(&p, 1, 2000));
        char byte = 0;
        ASSERT_EQ(1, recv(accepted, &byte, 1, 0));
        EXPECT_EQ('x', byte);
    }
    void AcceptAndExchange(int peer) {
        ASSERT_EQ(1, send(peer, "x", 1, MSG_NOSIGNAL));
        AcceptData();
    }
    void Drain(const std::vector<int>& peers) {
        // Slot order need not match connection arrival order. Feed every peer
        // before accepting so the test checks preservation, not queue ordering.
        for (int peer : peers) ASSERT_EQ(1, send(peer, "x", 1, MSG_NOSIGNAL));
        for (size_t i = 0; i < peers.size(); ++i) AcceptData();
    }
};

TEST_P(TcpRelisten, QueuedChildrenRetainKeepaliveAcrossListenerUpdates) {
    int enabled = 1;
    int idle = 17;
    ASSERT_EQ(0, setsockopt(listener, SOL_SOCKET, SO_KEEPALIVE, &enabled, sizeof(enabled)));
    ASSERT_EQ(0, setsockopt(listener, IPPROTO_TCP, TCP_KEEPIDLE, &idle, sizeof(idle)));
    ASSERT_EQ(0, listen(listener, 1));
    for (int round = 0; round < 3; ++round) {
        const int expected_enabled = enabled;
        const int expected_idle = idle;
        ASSERT_GE(Connect(), 0);
        // Wait for server admission before changing the listener's defaults.
        pollfd ready{listener, POLLIN, 0};
        ASSERT_EQ(1, poll(&ready, 1, 2000));
        ASSERT_NE(0, ready.revents & POLLIN);
        idle += 5;
        enabled = round == 0 ? 0 : 1;
        ASSERT_EQ(0, setsockopt(listener, IPPROTO_TCP, TCP_KEEPIDLE, &idle, sizeof(idle)));
        ASSERT_EQ(0, setsockopt(listener, SOL_SOCKET, SO_KEEPALIVE, &enabled, sizeof(enabled)));
        const int child = accept4(listener, nullptr, nullptr, SOCK_NONBLOCK);
        ASSERT_GE(child, 0);
        fds.push_back(child);
        int value = -1;
        socklen_t size = sizeof(value);
        ASSERT_EQ(0, getsockopt(child, SOL_SOCKET, SO_KEEPALIVE, &value, &size));
        EXPECT_EQ(expected_enabled, value);
        if (expected_enabled) {
            ASSERT_EQ(0, getsockopt(child, IPPROTO_TCP, TCP_KEEPIDLE, &value, &size));
            EXPECT_EQ(expected_idle, value);
        }
    }
}

TEST_P(TcpRelisten, ShutdownReleasesAutomaticPortBeforeNextListen) {
    ASSERT_EQ(listen(listener, 1), 0);
    sockaddr_storage original{};
    socklen_t size = sizeof(original);
    ASSERT_EQ(getsockname(listener, reinterpret_cast<sockaddr*>(&original), &size), 0);
    ASSERT_EQ(shutdown(listener, SHUT_RDWR), 0);

    auto expect_name = [&](bool same_port) {
        sockaddr_storage actual{};
        socklen_t actual_size = sizeof(actual);
        ASSERT_EQ(getsockname(listener, reinterpret_cast<sockaddr*>(&actual), &actual_size), 0);
        ASSERT_EQ(actual.ss_family, original.ss_family);
        if (original.ss_family == AF_INET6) {
            const auto& expected = reinterpret_cast<const sockaddr_in6&>(original);
            const auto& observed = reinterpret_cast<const sockaddr_in6&>(actual);
            EXPECT_TRUE(IN6_ARE_ADDR_EQUAL(&expected.sin6_addr, &observed.sin6_addr));
            EXPECT_EQ(observed.sin6_port == expected.sin6_port, same_port);
        } else {
            const auto& expected = reinterpret_cast<const sockaddr_in&>(original);
            const auto& observed = reinterpret_cast<const sockaddr_in&>(actual);
            EXPECT_EQ(observed.sin_addr.s_addr, expected.sin_addr.s_addr);
            EXPECT_EQ(observed.sin_port == expected.sin_port, same_port);
        }
    };
    expect_name(true);

    // Hold the old port so re-listen must choose another one.
    int replacement = Socket();
    ASSERT_GE(replacement, 0);
    ASSERT_EQ(bind(replacement, reinterpret_cast<sockaddr*>(&original), size), 0) << strerror(errno);
    ASSERT_EQ(listen(replacement, 1), 0);
    ASSERT_EQ(listen(listener, 1), 0);
    expect_name(false);
}

TEST_P(TcpRelisten, ShutdownRestoresListenerKeepaliveBeforeReuse) {
    ASSERT_EQ(0, listen(listener, 0));
    ASSERT_GE(Connect(), 0);
    pollfd ready{listener, POLLIN, 0};
    ASSERT_EQ(1, poll(&ready, 1, 2000));
    ASSERT_NE(0, ready.revents & POLLIN);
    const int enabled = 1;
    ASSERT_EQ(0, setsockopt(listener, SOL_SOCKET, SO_KEEPALIVE, &enabled, sizeof(enabled)));
    ASSERT_EQ(0, shutdown(listener, SHUT_RD));
    ASSERT_EQ(0, listen(listener, 1));
    ASSERT_EQ(0, getsockname(listener, reinterpret_cast<sockaddr*>(&address), &length));
    if (GetParam() & 1)
        reinterpret_cast<sockaddr_in6*>(&address)->sin6_addr = in6addr_loopback;
    else
        reinterpret_cast<sockaddr_in*>(&address)->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    ASSERT_GE(Connect(), 0);
    ASSERT_EQ(1, poll(&ready, 1, 2000));
    const int child = accept4(listener, nullptr, nullptr, SOCK_NONBLOCK);
    ASSERT_GE(child, 0);
    fds.push_back(child);
    int value = -1;
    socklen_t size = sizeof(value);
    ASSERT_EQ(0, getsockopt(child, SOL_SOCKET, SO_KEEPALIVE, &value, &size));
    EXPECT_EQ(enabled, value);
}

TEST_P(TcpRelisten, StoppingListenerResetsUnacceptedPeers) {
    if (GetParam() & 2) {
        // Exercise an explicit port for the wildcard listeners as well.
        sockaddr_storage local{};
        socklen_t size = sizeof(local);
        ASSERT_EQ(0, getsockname(listener, reinterpret_cast<sockaddr*>(&local), &size));
        ASSERT_EQ(0, close(listener));
        fds.back() = -1;
        listener = Socket(true);
        ASSERT_GE(listener, 0);
        ASSERT_EQ(0, bind(listener, reinterpret_cast<sockaddr*>(&local), size));
    }
    // Reuse the descriptor immediately after shutdown. Its next listener must
    // not take ownership of a notification owed to the previous peer.
    for (bool relisten : {true, false}) {
        ASSERT_EQ(0, listen(listener, 2));
        ASSERT_EQ(0, getsockname(listener, reinterpret_cast<sockaddr*>(&address), &length));
        if (GetParam() & 1)
            reinterpret_cast<sockaddr_in6*>(&address)->sin6_addr = in6addr_loopback;
        else
            reinterpret_cast<sockaddr_in*>(&address)->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        const int peers[] = {Connect(), Connect()};
        // The idle peer must receive an active notification without sending a
        // retransmission. The other peer leaves a byte queued at the receiver.
        ASSERT_EQ(1, send(peers[1], "x", 1, MSG_NOSIGNAL));
        pollfd ready{listener, POLLIN, 0};
        ASSERT_EQ(1, poll(&ready, 1, 2000));
        ASSERT_NE(0, ready.revents & POLLIN);
        if (relisten) {
            ASSERT_EQ(0, shutdown(listener, SHUT_RD));
            ASSERT_EQ(0, listen(listener, 2));
        } else {
            ASSERT_EQ(0, close(listener));
            for (int& fd : fds) if (fd == listener) fd = -1;
        }
        for (int peer : peers) {
            pollfd closed{peer, POLLIN, 0};
            ASSERT_EQ(1, poll(&closed, 1, 2000));
            char byte;
            ASSERT_EQ(-1, recv(peer, &byte, 1, 0));
            ASSERT_EQ(ECONNRESET, errno);
        }
    }
}

TEST_P(TcpRelisten, RepeatedListenPreservesPendingConnection) {
    ASSERT_EQ(0, listen(listener, 4));
    int peer = Connect();
    for (int i = 0; i < 3; ++i) ASSERT_EQ(0, listen(listener, 4)) << strerror(errno);
    AcceptAndExchange(peer);
    AcceptAndExchange(Connect());
}

TEST_P(TcpRelisten, GrowFromZeroAdmitsMultipleConnections) {
    ASSERT_EQ(0, listen(listener, 0));
    ASSERT_EQ(0, listen(listener, 4)) << strerror(errno);
    std::vector<int> peers;
    for (int i = 0; i < 3; ++i) peers.push_back(Connect());
    Drain(peers);
}

TEST_P(TcpRelisten, ShrinkPreservesPendingConnections) {
    ASSERT_EQ(0, listen(listener, 4));
    std::vector<int> peers;
    for (int i = 0; i < 3; ++i) peers.push_back(Connect());
    ASSERT_EQ(0, listen(listener, 0)) << strerror(errno);
    Drain(peers);
    AcceptAndExchange(Connect());
}

TEST_P(TcpRelisten, ShrinkEmptyListenerToZero) {
    ASSERT_EQ(0, listen(listener, 4));
    ASSERT_EQ(0, listen(listener, 0)) << strerror(errno);
    int first = Connect();
    int extra = Socket(true);
    ASSERT_GE(extra, 0);
    ASSERT_EQ(-1, connect(extra, reinterpret_cast<sockaddr*>(&address), length));
    ASSERT_EQ(EINPROGRESS, errno);
    pollfd p{extra, POLLOUT, 0};
    EXPECT_EQ(0, poll(&p, 1, 150)) << "full zero backlog should not admit or reset SYN";
    AcceptAndExchange(first);
}

TEST_P(TcpRelisten, LargeAndNegativeBacklogAreClamped) {
    for (int backlog : {INT_MAX, -1, 65536, 0, 511})
        ASSERT_EQ(0, listen(listener, backlog)) << backlog << ": " << strerror(errno);
    AcceptAndExchange(Connect());
}

TEST_P(TcpRelisten, RepeatedZeroDoesNotAdmitAnotherConnection) {
    ASSERT_EQ(0, listen(listener, 0));
    int first = Connect();
    ASSERT_EQ(0, listen(listener, 0));
    int extra = Socket(true);
    ASSERT_GE(extra, 0);
    ASSERT_EQ(-1, connect(extra, reinterpret_cast<sockaddr*>(&address), length));
    ASSERT_EQ(EINPROGRESS, errno);
    pollfd p{extra, POLLOUT, 0};
    EXPECT_EQ(0, poll(&p, 1, 150));
    AcceptAndExchange(first);
}

TEST_P(TcpRelisten, GrowAgainAfterPendingShrink) {
    ASSERT_EQ(0, listen(listener, 4));
    std::vector<int> peers{Connect(), Connect(), Connect()};
    ASSERT_EQ(0, listen(listener, 0));
    Drain(peers);
    ASSERT_EQ(0, listen(listener, 4));
    peers = {Connect(), Connect(), Connect()};
    Drain(peers);
}

TEST_P(TcpRelisten, CancelPendingDuringShrink) {
    // Put a surviving connection beyond the first group of pending children.
    // Resets on both sides must leave it visible when the backlog shrinks.
    constexpr int kCancelled = 34;
    ASSERT_EQ(0, listen(listener, kCancelled + 1));
    std::vector<int> cancelled;
    for (int i = 0; i < kCancelled - 1; ++i) cancelled.push_back(Connect());
    int survivor = Connect();
    cancelled.push_back(Connect());
    ASSERT_EQ(0, listen(listener, 0));
    for (int fd : cancelled) {
        linger reset{1, 0};
        ASSERT_EQ(0, setsockopt(fd, SOL_SOCKET, SO_LINGER, &reset, sizeof(reset)));
        ASSERT_EQ(0, close(fd));
        for (int& owned : fds) if (owned == fd) owned = -1;
    }
    // A reset may remove a pending child between poll and accept. Only a
    // delivered marker proves that the corresponding connection survived.
    int reset_children = 0;
    auto receive_marker = [&](char expected) {
        using namespace std::chrono;
        const auto deadline = steady_clock::now() + seconds(2);
        auto remaining_ms = [&] {
            return static_cast<int>(ceil<milliseconds>(deadline - steady_clock::now()).count());
        };
        bool delivered = false;
        for (;;) {
            const int timeout = remaining_ms();
            ASSERT_GT(timeout, 0) << "waiting for " << expected;
            const int child = accept4(listener, nullptr, nullptr, SOCK_NONBLOCK);
            if (child < 0) {
                if (errno == ECONNABORTED) continue;
                ASSERT_EQ(EAGAIN, errno) << strerror(errno);
                // Drain immediately available reset children before starting
                // a new connection against the zero backlog.
                if (delivered) return;
                pollfd p{listener, POLLIN, 0};
                ASSERT_EQ(1, poll(&p, 1, timeout)) << "waiting for " << expected;
                continue;
            }
            fds.push_back(child);
            pollfd p{child, POLLIN, 0};
            const int read_timeout = remaining_ms();
            ASSERT_GT(read_timeout, 0);
            ASSERT_EQ(1, poll(&p, 1, read_timeout));
            char byte = 0;
            const int count = recv(child, &byte, 1, 0);
            if (count == 1) {
                ASSERT_FALSE(delivered);
                ASSERT_EQ(expected, byte);
                delivered = true;
            } else {
                ASSERT_TRUE(count == 0 || (count == -1 && errno == ECONNRESET));
                ASSERT_LE(++reset_children, kCancelled);
            }
        }
    };
    ASSERT_EQ(1, send(survivor, "x", 1, MSG_NOSIGNAL));
    ASSERT_NO_FATAL_FAILURE(receive_marker('x'));
    const int next = Connect();
    ASSERT_EQ(1, send(next, "y", 1, MSG_NOSIGNAL));
    ASSERT_NO_FATAL_FAILURE(receive_marker('y'));
}

TEST_P(TcpRelisten, ConnectedSocketStillRejectsListen) {
    ASSERT_EQ(0, listen(listener, 4));
    int peer = Connect();
    ASSERT_EQ(-1, listen(peer, 4));
    ASSERT_EQ(EINVAL, errno);
    AcceptAndExchange(peer);
}

TEST_P(TcpRelisten, ShrinkAfterLastPendingResetKeepsListening) {
    ASSERT_EQ(0, listen(listener, 4));
    // Leave one pending child and three idle slots, regardless of accept order.
    for (int i = 0; i < 3; ++i) AcceptAndExchange(Connect());
    int cancelled = Connect();
    linger reset{1, 0};
    ASSERT_EQ(0, setsockopt(cancelled, SOL_SOCKET, SO_LINGER, &reset, sizeof(reset)));
    ASSERT_EQ(0, close(cancelled));
    for (int& owned : fds) if (owned == cancelled) owned = -1;
    ASSERT_EQ(0, listen(listener, 0));
    // Drain any reset children retained by Linux; no data-bearing child may
    // disappear. DragonOS reuses a closed pending slot instead.
    for (int i = 0; i < 4; ++i) {
        int child = accept4(listener, nullptr, nullptr, SOCK_NONBLOCK);
        if (child < 0) {
            ASSERT_TRUE(errno == EAGAIN || errno == ECONNABORTED);
            break;
        }
        fds.push_back(child);
    }
    AcceptAndExchange(Connect());
}

TEST(TcpStoppedListener, ConnectUsesRetainedIpv6SourceForRouteLookup) {
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        auto check = [] {
            ASSERT_EQ(0, unshare(CLONE_NEWNET));
            FdGuard route(OpenRouteSocket());
            ASSERT_GE(route.Get(), 0);
            const unsigned lo = if_nametoindex("lo");
            ASSERT_NE(0u, lo);
            ASSERT_EQ(0, SetLinkUp(route.Get(), lo, true, 1));
            constexpr auto add = NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL;
            constexpr char source[] = "fd00:3411::1";
            ASSERT_EQ(0, SendIpv6AddrRequest(route.Get(), RTM_NEWADDR, add, lo, source, 64, 2));
            const Ipv6SourcePrefix prefix{"fd00:3411::", 64};
            ASSERT_EQ(0, SendIpv6RouteRequest(route.Get(), RTM_NEWROUTE, add, "2001:db8:3411::",
                                             64, lo, RT_SCOPE_UNIVERSE, 3, nullptr, 0, nullptr, prefix));
            sockaddr_in6 remote{};
            remote.sin6_family = AF_INET6;
            remote.sin6_port = htons(4040);
            ASSERT_EQ(1, inet_pton(AF_INET6, "2001:db8:3411::10", &remote.sin6_addr));
            for (bool matches : {false, true}) {
                const char* addr = matches ? source : "::1";
                SCOPED_TRACE(addr);
                FdGuard sock(socket(AF_INET6, SOCK_STREAM | SOCK_NONBLOCK, 0));
                ASSERT_GE(sock.Get(), 0);
                sockaddr_in6 local{};
                local.sin6_family = AF_INET6;
                ASSERT_EQ(1, inet_pton(AF_INET6, addr, &local.sin6_addr));
                ASSERT_EQ(0, bind(sock.Get(), reinterpret_cast<sockaddr*>(&local), sizeof(local)));
                ASSERT_EQ(0, listen(sock.Get(), 1));
                ASSERT_EQ(0, shutdown(sock.Get(), SHUT_RD));
                // The ephemeral port was released, but the bound source still
                // decides whether the source-specific route can start a SYN.
                ASSERT_EQ(-1, connect(sock.Get(), reinterpret_cast<sockaddr*>(&remote), sizeof(remote)));
                EXPECT_EQ(matches ? EINPROGRESS : ENETUNREACH, errno);
            }
        };
        check();
        _exit(testing::Test::HasFailure() ? 1 : 0);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

std::string DomainName(const testing::TestParamInfo<int>& info) {
    const char* names[] = {"IPv4", "IPv6", "Any4", "Any6"};
    return names[info.param];
}
INSTANTIATE_TEST_SUITE_P(AddressDomains, TcpRelisten, testing::Values(0, 1, 2, 3), DomainName);
}  // namespace

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
