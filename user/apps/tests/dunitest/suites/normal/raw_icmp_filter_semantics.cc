#include <gtest/gtest.h>

#include <errno.h>
#include <netinet/icmp6.h>
#include <net/if.h>
#include <poll.h>
#include <sched.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <array>
#include <atomic>
#include <thread>

namespace {

class RawIcmp6Socket {
  public:
    RawIcmp6Socket() : fd_(socket(AF_INET6, SOCK_RAW | SOCK_NONBLOCK, IPPROTO_ICMPV6)) {}
    ~RawIcmp6Socket() { if (fd_ >= 0) close(fd_); }
    RawIcmp6Socket(const RawIcmp6Socket&) = delete;
    RawIcmp6Socket& operator=(const RawIcmp6Socket&) = delete;
    int fd() const { return fd_; }

  private:
    int fd_;
};

sockaddr_in6 LoopbackAddress() {
    sockaddr_in6 address {};
    address.sin6_family = AF_INET6;
    address.sin6_addr = in6addr_loopback;
    return address;
}

ssize_t SendType(int fd, uint8_t type) {
    icmp6_hdr packet {};
    packet.icmp6_type = type;
    const sockaddr_in6 address = LoopbackAddress();
    return sendto(fd, &packet, sizeof(packet), 0,
                  reinterpret_cast<const sockaddr*>(&address), sizeof(address));
}

int WaitReadable(int fd) {
    pollfd descriptor {fd, POLLIN, 0};
    int result;
    do {
        result = poll(&descriptor, 1, 1000);
    } while (result < 0 && errno == EINTR);
    return result > 0 && (descriptor.revents & POLLIN) ? 1 : result;
}

void IsolateLoopback() {
    // Send only admits asynchronous output; closing its socket does not cancel
    // committed packets. Isolate every iteration, including the creation-to-
    // setsockopt default-pass window, rather than draining or delaying input.
    ASSERT_EQ(0, unshare(CLONE_NEWNET)) << errno;
    RawIcmp6Socket control;
    ASSERT_GE(control.fd(), 0) << errno;
    ifreq request{};
    request.ifr_name[0] = 'l'; request.ifr_name[1] = 'o';
    ASSERT_EQ(0, ioctl(control.fd(), SIOCGIFFLAGS, &request)) << errno;
    request.ifr_flags |= IFF_UP;
    ASSERT_EQ(0, ioctl(control.fd(), SIOCSIFFLAGS, &request)) << errno;
}

TEST(RawSend, DeferredBatchErrorSurvivesWrongDestinationFamily) {
    ASSERT_NO_FATAL_FAILURE(IsolateLoopback());
    for (int family : {AF_INET, AF_INET6}) {
        SCOPED_TRACE(family);
        int fd = socket(family, SOCK_RAW, family == AF_INET ? int{IPPROTO_ICMP} : int{IPPROTO_ICMPV6});
        ASSERT_GE(fd, 0);
        if (family == AF_INET6) {
            ASSERT_EQ(static_cast<ssize_t>(sizeof(icmp6_hdr)), SendType(fd, 255));
        } else {
            sockaddr_in loopback{};
            loopback.sin_family = AF_INET;
            loopback.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
            // Unknown ICMP type with a valid checksum, delivered only on loopback.
            unsigned char packet[8] = {255, 0, 0, 255};
            ASSERT_EQ(8, sendto(fd, packet, sizeof(packet), 0,
                                reinterpret_cast<sockaddr*>(&loopback), sizeof(loopback)));
        }
        ASSERT_EQ(1, WaitReadable(fd));
        char bytes[128]{};
        iovec part{bytes, sizeof(bytes)};
        mmsghdr batch[2]{};
        batch[0].msg_hdr.msg_iov = &part;
        batch[0].msg_hdr.msg_iovlen = 1;
        batch[1].msg_hdr.msg_iovlen = 1025;
        ASSERT_EQ(1, recvmmsg(fd, batch, 2, MSG_DONTWAIT, nullptr));
        sockaddr_un wrong{};
        wrong.sun_family = AF_UNIX;
        EXPECT_EQ(-1, sendto(fd, bytes, 1, 0, reinterpret_cast<sockaddr*>(&wrong), sizeof(wrong)));
        EXPECT_EQ(EAFNOSUPPORT, errno);
        msghdr msg{};
        msg.msg_name = &wrong;
        msg.msg_namelen = sizeof(wrong);
        msg.msg_iov = &part;
        msg.msg_iovlen = 1;
        EXPECT_EQ(-1, sendmsg(fd, &msg, 0));
        EXPECT_EQ(EAFNOSUPPORT, errno);
        int error = 0;
        socklen_t size = sizeof(error);
        EXPECT_EQ(0, getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size));
        EXPECT_EQ(EMSGSIZE, error);
        close(fd);
    }
}

class RawIcmp6Filter : public ::testing::TestWithParam<uint8_t> {};

TEST_P(RawIcmp6Filter, PublicationAndIngressNeverBypassTypeMask) {
    // Recreate sockets to exercise publication while the namespace poller is
    // active. The exact publication race is timing dependent; the assertions
    // cover the public filter contract rather than assuming it always races.
    for (int iteration = 0; iteration < 32; ++iteration) {
        SCOPED_TRACE(iteration);
        ASSERT_NO_FATAL_FAILURE(IsolateLoopback());
        RawIcmp6Socket socket;
        ASSERT_GE(socket.fd(), 0) << errno;
        icmp6_filter filter;
        ICMP6_FILTER_SETBLOCKALL(&filter);
        ICMP6_FILTER_SETPASS(GetParam(), &filter);
        ASSERT_EQ(0, setsockopt(socket.fd(), IPPROTO_ICMPV6, ICMP6_FILTER,
                               &filter, sizeof(filter))) << errno;
        // Include Neighbor Solicitation and the uppermost mask bit. Raw
        // sockets receive unknown types before protocol-specific validation.
        for (uint8_t type : std::array<uint8_t, 3> {0, 135, 255}) {
            ASSERT_EQ(static_cast<ssize_t>(sizeof(icmp6_hdr)), SendType(socket.fd(), type))
                << errno;
        }
        const int readable = WaitReadable(socket.fd());
        if (readable != 1) {
            char name[128]{};
            const ssize_t length = readlink("/proc/self/ns/net", name, sizeof(name) - 1);
            ADD_FAILURE() << "RAW ingress timeout: netns=" << (length >= 0 ? name : "unavailable")
                          << " type=" << static_cast<unsigned>(GetParam()) << " fd=" << socket.fd();
        }
        ASSERT_EQ(1, readable) << errno;
        icmp6_hdr packet {};
        ASSERT_EQ(static_cast<ssize_t>(sizeof(packet)),
                  recv(socket.fd(), &packet, sizeof(packet), MSG_DONTWAIT)) << errno;
        EXPECT_EQ(GetParam(), packet.icmp6_type);
        EXPECT_EQ(0, packet.icmp6_code);
        EXPECT_NE(0, packet.icmp6_cksum);
        errno = 0;
        EXPECT_EQ(-1, recv(socket.fd(), &packet, sizeof(packet), MSG_DONTWAIT));
        EXPECT_EQ(EAGAIN, errno);
    }
}

INSTANTIATE_TEST_SUITE_P(MaskEdges, RawIcmp6Filter,
                         ::testing::Values(uint8_t {0}, uint8_t {255}));

TEST(RawIcmp6FilterSemantics, ChangingMaskDoesNotRefilterQueuedPackets) {
    RawIcmp6Socket socket;
    ASSERT_GE(socket.fd(), 0) << errno;
    ASSERT_EQ(static_cast<ssize_t>(sizeof(icmp6_hdr)), SendType(socket.fd(), 255)) << errno;
    // POLLIN establishes that this datagram was accepted before changing the
    // mask. Linux applies ICMP6_FILTER at delivery, not when recv dequeues it.
    ASSERT_EQ(1, WaitReadable(socket.fd())) << errno;
    icmp6_filter filter;
    ICMP6_FILTER_SETBLOCKALL(&filter);
    ASSERT_EQ(0, setsockopt(socket.fd(), IPPROTO_ICMPV6, ICMP6_FILTER,
                           &filter, sizeof(filter))) << errno;
    icmp6_hdr packet {};
    ASSERT_EQ(static_cast<ssize_t>(sizeof(packet)),
              recv(socket.fd(), &packet, sizeof(packet), MSG_DONTWAIT)) << errno;
    EXPECT_EQ(255, packet.icmp6_type);
    ASSERT_EQ(static_cast<ssize_t>(sizeof(icmp6_hdr)), SendType(socket.fd(), 255)) << errno;
    // A subsequent datagram is rejected by the new mask.
    pollfd descriptor {socket.fd(), POLLIN, 0};
    ASSERT_EQ(0, poll(&descriptor, 1, 50)) << errno;
    errno = 0;
    EXPECT_EQ(-1, recv(socket.fd(), &packet, sizeof(packet), MSG_DONTWAIT));
    EXPECT_EQ(EAGAIN, errno);
}

TEST(RawIcmp6IngressOrder, ConcurrentEchoRepliesFollowTheirRequests) {
    ASSERT_NO_FATAL_FAILURE(IsolateLoopback());
    RawIcmp6Socket observer;
    ASSERT_GE(observer.fd(), 0) << errno;
    int receive_buffer = 1024 * 1024;
    ASSERT_EQ(0, setsockopt(observer.fd(), SOL_SOCKET, SO_RCVBUF,
                           &receive_buffer, sizeof(receive_buffer))) << errno;
    icmp6_filter filter;
    ICMP6_FILTER_SETBLOCKALL(&filter);
    ICMP6_FILTER_SETPASS(ICMP6_ECHO_REQUEST, &filter);
    ICMP6_FILTER_SETPASS(ICMP6_ECHO_REPLY, &filter);
    ASSERT_EQ(0, setsockopt(observer.fd(), IPPROTO_ICMPV6, ICMP6_FILTER,
                           &filter, sizeof(filter))) << errno;

    constexpr size_t workers = 4;
    constexpr size_t per_worker = 16;
    std::array<RawIcmp6Socket, workers> senders;
    ICMP6_FILTER_SETBLOCKALL(&filter);
    for (const auto& sender : senders) {
        ASSERT_GE(sender.fd(), 0) << errno;
        ASSERT_EQ(0, setsockopt(sender.fd(), IPPROTO_ICMPV6, ICMP6_FILTER,
                               &filter, sizeof(filter))) << errno;
    }
    const auto destination = LoopbackAddress();
    // Each round uses unique identities. Check only causal request/reply order;
    // independent senders have no defined relative ordering on Linux.
    for (size_t round = 0; round < 16; ++round) {
        SCOPED_TRACE(round);
        std::atomic<bool> start {false};
        std::atomic<int> send_error {0};
        std::array<std::thread, workers> threads;
        for (size_t worker = 0; worker < workers; ++worker) {
            threads[worker] = std::thread([&, worker] {
                while (!start.load(std::memory_order_acquire)) sched_yield();
                for (size_t sequence = 0; sequence < per_worker; ++sequence) {
                    icmp6_hdr packet {};
                    packet.icmp6_type = ICMP6_ECHO_REQUEST;
                    packet.icmp6_id = htons(0x5000 + worker);
                    packet.icmp6_seq = htons(round * per_worker + sequence);
                    if (sendto(senders[worker].fd(), &packet, sizeof(packet), 0,
                               reinterpret_cast<const sockaddr*>(&destination),
                               sizeof(destination)) != static_cast<ssize_t>(sizeof(packet))) {
                        send_error.store(errno);
                    }
                }
            });
        }
        start.store(true, std::memory_order_release);
        for (auto& thread : threads) thread.join();
        ASSERT_EQ(0, send_error.load());
        std::array<unsigned char, workers * per_worker> received {};
        for (size_t count = 0; count < 2 * workers * per_worker; ++count) {
            ASSERT_EQ(1, WaitReadable(observer.fd())) << "received=" << count;
            icmp6_hdr packet {};
            ASSERT_EQ(static_cast<ssize_t>(sizeof(packet)),
                      recv(observer.fd(), &packet, sizeof(packet), MSG_DONTWAIT)) << errno;
            const size_t worker = ntohs(packet.icmp6_id) - 0x5000;
            const size_t sequence = ntohs(packet.icmp6_seq) - round * per_worker;
            ASSERT_LT(worker, workers);
            ASSERT_LT(sequence, per_worker);
            auto& state = received[worker * per_worker + sequence];
            if (packet.icmp6_type == ICMP6_ECHO_REQUEST) {
                EXPECT_EQ(0, state) << "duplicate or late request";
                state |= 1;
            } else {
                ASSERT_EQ(ICMP6_ECHO_REPLY, packet.icmp6_type);
                EXPECT_EQ(1, state) << "reply overtook request";
                state |= 2;
            }
        }
        for (const auto state : received) EXPECT_EQ(3, state);
    }
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
