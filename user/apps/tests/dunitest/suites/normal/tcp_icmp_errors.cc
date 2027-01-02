#include <gtest/gtest.h>
#include <arpa/inet.h>
#include <linux/errqueue.h>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/mman.h>
#include <unistd.h>
#include <array>
#include <atomic>
#include <chrono>
#include <cstring>
#include <thread>
#include <tuple>
#include <vector>

namespace {
class Fd {
 public:
    explicit Fd(int value = -1) : value_(value) {}
    ~Fd() { if (value_ >= 0) close(value_); }
    int get() const { return value_; }
    Fd(const Fd&) = delete;
    Fd& operator=(const Fd&) = delete;
 private:
    int value_;
};

sockaddr_storage Loopback(int family) {
    sockaddr_storage storage{};
    if (family == AF_INET) {
        auto* address = reinterpret_cast<sockaddr_in*>(&storage);
        address->sin_family = family;
        address->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    } else {
        auto* address = reinterpret_cast<sockaddr_in6*>(&storage);
        address->sin6_family = family;
        address->sin6_addr = in6addr_loopback;
    }
    return storage;
}

socklen_t AddressLength(int family) {
    return family == AF_INET ? sizeof(sockaddr_in) : sizeof(sockaddr_in6);
}

uint16_t Port(const sockaddr_storage& storage) {
    return storage.ss_family == AF_INET ? reinterpret_cast<const sockaddr_in*>(&storage)->sin_port
                                      : reinterpret_cast<const sockaddr_in6*>(&storage)->sin6_port;
}

void SetErrorOption(int fd, int family, int enabled) {
    ASSERT_EQ(setsockopt(fd, family == AF_INET ? SOL_IP : SOL_IPV6,
                        family == AF_INET ? IP_RECVERR : IPV6_RECVERR,
                        &enabled, sizeof(enabled)), 0) << errno;
}

uint16_t Checksum(const uint8_t* bytes, size_t size) {
    unsigned sum = 0;
    for (size_t i = 0; i < size; i += 2) {
        sum += unsigned(bytes[i]) << 8;
        if (i + 1 < size) sum += bytes[i + 1];
    }
    while (sum >> 16) sum = (sum & 0xffff) + (sum >> 16);
    return static_cast<uint16_t>(~sum);
}

// Capture the real final handshake ACK. Unlike a data quotation, this remains
// in the inclusive snd_una..snd_nxt interval after the peer's immediate ACKs.
std::vector<uint8_t> CaptureTcp(int fd, int family, uint16_t source, uint16_t destination, bool syn = false) {
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(1);
    std::array<uint8_t, 2048> bytes{};
    while (std::chrono::steady_clock::now() < deadline) {
        pollfd ready{fd, POLLIN, 0};
        if (poll(&ready, 1, 100) <= 0) continue;
        const ssize_t got = recv(fd, bytes.data(), bytes.size(), MSG_DONTWAIT);
        if (got <= 0) continue;
        const size_t offset = family == AF_INET ? (bytes[0] & 15u) * 4u : 0u;
        if (static_cast<size_t>(got) < offset + 20) continue;
        const auto* tcp = bytes.data() + offset;
        if (memcmp(tcp, &source, 2) || memcmp(tcp + 2, &destination, 2) ||
            (tcp[13] & 0x16) != (syn ? 0x02 : 0x10)) continue;
        if (family == AF_INET) return {bytes.begin(), bytes.begin() + got};
        std::vector<uint8_t> quote(40 + got, 0);
        quote[0] = 0x60;
        quote[4] = static_cast<uint8_t>(got >> 8);
        quote[5] = static_cast<uint8_t>(got);
        quote[6] = IPPROTO_TCP; quote[7] = 64;
        quote[23] = 1; quote[39] = 1;
        memcpy(quote.data() + 40, bytes.data(), got);
        return quote;
    }
    return {};
}

void InjectError(int family, const std::vector<uint8_t>& quote, uint8_t type, uint8_t code) {
    Fd sender(socket(family, SOCK_RAW, family == AF_INET ? int(IPPROTO_ICMP) : int(IPPROTO_ICMPV6)));
    ASSERT_GE(sender.get(), 0) << errno;
    std::vector<uint8_t> bytes(8 + quote.size(), 0);
    bytes[0] = type; bytes[1] = code;
    memcpy(bytes.data() + 8, quote.data(), quote.size());
    if (family == AF_INET) {
        const uint16_t checksum = Checksum(bytes.data(), bytes.size());
        bytes[2] = checksum >> 8; bytes[3] = checksum;
    }
    auto destination = Loopback(family);
    ASSERT_EQ(sendto(sender.get(), bytes.data(), bytes.size(), 0,
                     reinterpret_cast<const sockaddr*>(&destination), AddressLength(family)),
              static_cast<ssize_t>(bytes.size())) << errno;
}

class TcpIcmpErrors : public testing::TestWithParam<std::tuple<int, bool>> {};

TEST_P(TcpIcmpErrors, EstablishedErrorPolicyPreservesConnection) {
    const auto [family, enabled] = GetParam();
    Fd capture(socket(family, SOCK_RAW | SOCK_NONBLOCK, IPPROTO_TCP));
    Fd listener(socket(family, SOCK_STREAM, 0));
    Fd client(socket(family, SOCK_STREAM, 0));
    ASSERT_GE(capture.get(), 0) << errno;
    ASSERT_GE(listener.get(), 0); ASSERT_GE(client.get(), 0);
    SetErrorOption(client.get(), family, enabled);
    auto address = Loopback(family); socklen_t length = AddressLength(family);
    ASSERT_EQ(bind(listener.get(), reinterpret_cast<sockaddr*>(&address), length), 0) << errno;
    ASSERT_EQ(getsockname(listener.get(), reinterpret_cast<sockaddr*>(&address), &length), 0);
    ASSERT_EQ(listen(listener.get(), 1), 0);
    ASSERT_EQ(connect(client.get(), reinterpret_cast<sockaddr*>(&address), length), 0) << errno;
    Fd accepted(accept(listener.get(), nullptr, nullptr)); ASSERT_GE(accepted.get(), 0) << errno;
    auto source = Loopback(family); length = AddressLength(family);
    ASSERT_EQ(getsockname(client.get(), reinterpret_cast<sockaddr*>(&source), &length), 0);
    const auto quote = CaptureTcp(capture.get(), family, Port(source), Port(address));
    ASSERT_FALSE(quote.empty()) << "handshake ACK capture";
    const size_t transport = family == AF_INET ? (quote[0] & 15u) * 4u : 40u;
    auto future = quote;
    uint32_t seq = 0;
    memcpy(&seq, future.data() + transport + 4, sizeof(seq));
    seq = htonl(ntohl(seq) + 1);
    memcpy(future.data() + transport + 4, &seq, sizeof(seq));
    InjectError(family, future, family == AF_INET ? 3 : 1, family == AF_INET ? 3 : 4);
    pollfd ignored{client.get(), POLLERR, 0};
    EXPECT_EQ(poll(&ignored, 1, 30), 0) << "future quoted sequence must be ignored";
    int absent = -1; length = sizeof(absent);
    ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &absent, &length), 0);
    EXPECT_EQ(absent, 0);
    auto wrong_port = quote;
    wrong_port[transport] ^= 0x40;
    InjectError(family, wrong_port, family == AF_INET ? 3 : 1, family == AF_INET ? 3 : 4);
    ignored.revents = 0;
    EXPECT_EQ(poll(&ignored, 1, 30), 0) << "different quoted tuple must be ignored";
    absent = -1; length = sizeof(absent);
    ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &absent, &length), 0);
    EXPECT_EQ(absent, 0);
    if (family == AF_INET6) {
        InjectError(family, quote, 5, 17);
        ignored.revents = 0;
        EXPECT_EQ(poll(&ignored, 1, 200), enabled ? 1 : 0);
        int unknown = -1; length = sizeof(unknown);
        ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &unknown, &length), 0);
        EXPECT_EQ(unknown, EPROTO);
        unknown = -1; length = sizeof(unknown);
        ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &unknown, &length), 0);
        EXPECT_EQ(unknown, 0);
    }
    // Queue a soft error before enabling hard error reporting. SO_ERROR
    // must return the subsequent hard error first and preserve the soft one.
    if (enabled && family == AF_INET) {
        SetErrorOption(client.get(), family, false);
        InjectError(family, quote, 3, 1);
        ignored.revents = 0;
        ASSERT_EQ(poll(&ignored, 1, 100), 0);
        SetErrorOption(client.get(), family, true);
    }
    InjectError(family, quote, family == AF_INET ? 3 : 1, family == AF_INET ? 3 : 4);
    pollfd error{client.get(), POLLERR, 0};
    EXPECT_EQ(poll(&error, 1, 200), enabled ? 1 : 0);
    if (enabled) { EXPECT_NE(error.revents & POLLERR, 0); }
    if (!enabled) {
        // An empty ordinary read neither fails for nor consumes a soft error.
        // Successful ACK progress is separately allowed to clear stale errors.
        char delivered{};
        EXPECT_EQ(recv(client.get(), &delivered, 1, MSG_DONTWAIT), -1);
        EXPECT_EQ(errno, EAGAIN);
    }
    int pending = 0; length = sizeof(pending);
    ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &pending, &length), 0);
    EXPECT_EQ(pending, ECONNREFUSED);
    pending = -1; length = sizeof(pending);
    ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &pending, &length), 0);
    if (enabled && family == AF_INET) {
        EXPECT_EQ(pending, EHOSTUNREACH);
        pending = -1;
        ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &pending, &length), 0);
    }
    EXPECT_EQ(pending, 0);
    char byte{}; iovec iov{&byte, 1}; msghdr message{};
    message.msg_iov = &iov; message.msg_iovlen = 1;
    EXPECT_EQ(recvmsg(client.get(), &message, MSG_ERRQUEUE | MSG_DONTWAIT), -1);
    EXPECT_EQ(errno, EAGAIN);
    EXPECT_EQ(send(client.get(), "x", 1, MSG_NOSIGNAL), 1);
    pollfd data{accepted.get(), POLLIN, 0};
    ASSERT_EQ(poll(&data, 1, 1000), 1);
    EXPECT_EQ(recv(accepted.get(), &byte, 1, MSG_DONTWAIT), 1);
    EXPECT_EQ(byte, 'x');
}

TEST_P(TcpIcmpErrors, PassiveOpenInheritsAtSynNotAccept) {
    const auto [family, enabled] = GetParam();
    Fd listener(socket(family, SOCK_STREAM, 0));
    Fd client(socket(family, SOCK_STREAM, 0));
    ASSERT_GE(listener.get(), 0); ASSERT_GE(client.get(), 0);
    SetErrorOption(listener.get(), family, enabled);
    auto address = Loopback(family); socklen_t length = AddressLength(family);
    ASSERT_EQ(bind(listener.get(), reinterpret_cast<sockaddr*>(&address), length), 0);
    ASSERT_EQ(getsockname(listener.get(), reinterpret_cast<sockaddr*>(&address), &length), 0);
    ASSERT_EQ(listen(listener.get(), 1), 0);
    ASSERT_EQ(connect(client.get(), reinterpret_cast<sockaddr*>(&address), length), 0);
    SetErrorOption(listener.get(), family, !enabled);
    Fd accepted(accept(listener.get(), nullptr, nullptr)); ASSERT_GE(accepted.get(), 0);
    int value = -1; length = sizeof(value);
    ASSERT_EQ(getsockopt(accepted.get(), family == AF_INET ? SOL_IP : SOL_IPV6,
                        family == AF_INET ? IP_RECVERR : IPV6_RECVERR, &value, &length), 0);
    EXPECT_EQ(value, enabled);
}

// All adapters consume the same transport-owned error queue. Reuse the real
// outstanding-SYN fixture instead of synthesizing an unreachable queue entry.
void CheckSynErrorQueue(int family, bool enabled, int scalar_mode) {
    Fd capture(socket(family, SOCK_RAW | SOCK_NONBLOCK, IPPROTO_TCP));
    Fd listener(socket(family, SOCK_STREAM, 0));
    Fd blocker(socket(family, SOCK_STREAM, 0));
    Fd client(socket(family, SOCK_STREAM | SOCK_NONBLOCK, 0));
    ASSERT_GE(capture.get(), 0); ASSERT_GE(listener.get(), 0);
    ASSERT_GE(blocker.get(), 0); ASSERT_GE(client.get(), 0);
    auto address = Loopback(family); socklen_t length = AddressLength(family);
    ASSERT_EQ(bind(listener.get(), reinterpret_cast<sockaddr*>(&address), length), 0);
    ASSERT_EQ(getsockname(listener.get(), reinterpret_cast<sockaddr*>(&address), &length), 0);
    // A zero-backlog listener admits its first child, then silently leaves the
    // next SYN pending. This gives us a real SYN_SENT without firewall helpers.
    ASSERT_EQ(listen(listener.get(), 0), 0);
    ASSERT_EQ(connect(blocker.get(), reinterpret_cast<sockaddr*>(&address), length), 0);
    SetErrorOption(client.get(), family, enabled);
    Fd ep(scalar_mode == 0 ? epoll_create1(EPOLL_CLOEXEC) : -1);
    epoll_event edge{};
    auto expect_no_peer = [&] {
        sockaddr_storage peer{}; socklen_t size = sizeof(peer);
        ASSERT_EQ(getpeername(client.get(), reinterpret_cast<sockaddr*>(&peer), &size), -1);
        ASSERT_EQ(errno, ENOTCONN);
    };
    auto source = Loopback(family);
    int pending = 0;
    auto fail_connect = [&](bool queued) {
        length = AddressLength(family);
        ASSERT_EQ(connect(client.get(), reinterpret_cast<sockaddr*>(&address), length), -1);
        ASSERT_EQ(errno, EINPROGRESS);
        pollfd progress{client.get(), POLLOUT, 0};
        ASSERT_EQ(poll(&progress, 1, 20), queued ? 1 : 0);
        ASSERT_EQ(progress.revents, queued ? POLLERR : 0) << "backlog did not hold SYN_SENT";
        length = AddressLength(family);
        ASSERT_EQ(getsockname(client.get(), reinterpret_cast<sockaddr*>(&source), &length), 0);
        const auto quote = CaptureTcp(capture.get(), family, Port(source), Port(address), true);
        ASSERT_FALSE(quote.empty()) << "real outstanding SYN";
        if (scalar_mode == 0) {
            ASSERT_GE(ep.get(), 0);
            edge.events = EPOLLERR | EPOLLET;
            ASSERT_EQ(epoll_ctl(ep.get(), EPOLL_CTL_ADD, client.get(), &edge), 0);
        }
        InjectError(family, quote, family == AF_INET ? 3 : 1, family == AF_INET ? 3 : 4);
        if (scalar_mode == 0) {
            ASSERT_EQ(epoll_wait(ep.get(), &edge, 1, 1000), 1);
            EXPECT_NE(edge.events & EPOLLERR, 0u);
        }
        progress = {client.get(), POLLOUT, 0};
        // An earlier extended error keeps POLLERR asserted while the
        // second handshake is pending. Wait for the new hangup itself.
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(1);
        do {
            ASSERT_EQ(poll(&progress, 1, 1000), 1);
            if (progress.revents & POLLHUP) break;
            std::this_thread::yield();
        } while (std::chrono::steady_clock::now() < deadline);
        EXPECT_NE(progress.revents & POLLERR, 0);
        ASSERT_NE(progress.revents & POLLHUP, 0);
        ASSERT_NO_FATAL_FAILURE(expect_no_peer());
        length = sizeof(pending);
        ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &pending, &length), 0);
        EXPECT_EQ(pending, ECONNREFUSED);
        ASSERT_NO_FATAL_FAILURE(expect_no_peer());
    };
    ASSERT_NO_FATAL_FAILURE(fail_connect(false));
    std::array<char, 256> payload{}, control{};
    iovec iov{payload.data(), payload.size()}; msghdr message{};
    message.msg_iov = &iov; message.msg_iovlen = 1;
    message.msg_control = control.data(); message.msg_controllen = control.size();
    const bool queued = family == AF_INET || enabled;
    // SO_ERROR consumes the handshake error, but not the extended error.
    // A concurrent SO_ERROR refresh must never hide a queued error.
    auto check_error = [&](bool expected) {
        pollfd event{client.get(), POLLOUT, 0};
        ASSERT_EQ(poll(&event, 1, 0), 1);
        EXPECT_EQ((event.revents & POLLERR) != 0, expected);
    };
    if (scalar_mode >= 7) {
        const bool retry = scalar_mode == 8 || scalar_mode == 10;
        if (scalar_mode >= 8) {
            auto* addr = reinterpret_cast<sockaddr*>(&address);
            ASSERT_EQ(-1, connect(client.get(), addr, AddressLength(family)));
            ASSERT_EQ(ECONNABORTED, errno);
            if (scalar_mode == 12) {
                // Preserve both extended errors across the two rollbacks.
                ASSERT_NO_FATAL_FAILURE(fail_connect(true));
                ASSERT_EQ(-1, connect(client.get(), addr, AddressLength(family)));
                ASSERT_EQ(ECONNABORTED, errno);
            }
            if (retry) {
                ASSERT_EQ(-1, connect(client.get(), addr, AddressLength(family)));
                ASSERT_EQ(EINPROGRESS, errno);
            }
        }
        ASSERT_TRUE(queued);
        mmsghdr batch[2]{};
        batch[0].msg_hdr = message;
        batch[1].msg_hdr.msg_iovlen = 1025;
        ASSERT_EQ(1, recvmmsg(client.get(), batch, 2, MSG_ERRQUEUE | MSG_DONTWAIT, nullptr));
        pollfd event{client.get(), POLLOUT, 0};
        ASSERT_EQ(1, poll(&event, 1, 0));
        EXPECT_NE(0, event.revents & POLLERR);
        if (scalar_mode == 12) {
            ASSERT_GE(recvmsg(client.get(), &message, MSG_ERRQUEUE | MSG_DONTWAIT), 0);
            check_error(false);
            ASSERT_EQ(0, getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &pending, &length));
            EXPECT_EQ(0, pending);
            return;
        }
        const bool read_error = scalar_mode == 10 || scalar_mode == 11;
        if (read_error) {
            char byte;
            EXPECT_EQ(-1, recv(client.get(), &byte, 1, MSG_DONTWAIT));
            EXPECT_EQ(EMSGSIZE, errno);
        }
        ASSERT_EQ(0, getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &pending, &length));
        EXPECT_EQ(read_error ? 0 : EMSGSIZE, pending);
        if (retry) {
            // Consuming a local receive error must leave the retry in progress.
            EXPECT_EQ(0, poll(&event, 1, 0));
            Fd first(accept(listener.get(), nullptr, nullptr));
            ASSERT_GE(first.get(), 0);
            ASSERT_EQ(1, poll(&event, 1, 5000));
            EXPECT_EQ(0, event.revents & (POLLERR | POLLHUP));
            EXPECT_EQ(1, send(client.get(), "x", 1, MSG_NOSIGNAL));
        } else {
            check_error(false);
        }
        return;
    }
    sockaddr_storage error_destination{};
    socklen_t error_destination_length = sizeof(error_destination);
    ssize_t got;
    if (scalar_mode == 0) {
        // Leave the quote queued while a different handshake advances TCP.
        check_error(queued);
        Fd other_listener(socket(family, SOCK_STREAM, 0));
        Fd other_client(socket(family, SOCK_STREAM, 0));
        ASSERT_GE(other_listener.get(), 0);
        ASSERT_GE(other_client.get(), 0);
        auto other_address = Loopback(family);
        auto* addr = reinterpret_cast<sockaddr*>(&other_address);
        socklen_t addrlen = AddressLength(family);
        ASSERT_EQ(bind(other_listener.get(), addr, addrlen), 0);
        ASSERT_EQ(getsockname(other_listener.get(), addr, &addrlen), 0);
        ASSERT_EQ(listen(other_listener.get(), 1), 0);
        ASSERT_EQ(connect(other_client.get(), addr, addrlen), 0);
        Fd accepted(accept(other_listener.get(), nullptr, nullptr));
        ASSERT_GE(accepted.get(), 0);
        EXPECT_EQ(epoll_wait(ep.get(), &edge, 1, 0), 0);
        check_error(queued);

        std::atomic<bool> started{false}, drained{false};
        std::thread other([&] {
            // Poll calls on one file can serialize. Reading SO_ERROR also
            // refreshes readiness without consuming the extended error.
            do {
                int value = -1;
                socklen_t len = sizeof(value);
                EXPECT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &value, &len), 0);
                EXPECT_EQ(value, 0);
                started.store(true);
            } while (!drained.load());
            check_error(false);
        });
        while (!started.load()) std::this_thread::yield();
        for (int i = 0; i < 2048; ++i) check_error(queued);
        got = recvmsg(client.get(), &message, MSG_ERRQUEUE | MSG_DONTWAIT);
        const int error = errno;
        drained.store(true);
        other.join();
        errno = error;
    } else if (scalar_mode == 1) {
        got = recvfrom(client.get(), payload.data(), payload.size(), MSG_ERRQUEUE | MSG_OOB | MSG_PEEK,
                       reinterpret_cast<sockaddr*>(&error_destination), &error_destination_length);
    } else if (scalar_mode == 2) {
        got = recv(client.get(), nullptr, 0, MSG_ERRQUEUE);
    } else if (scalar_mode >= 4) {
        sockaddr* destination = scalar_mode == 4 ? reinterpret_cast<sockaddr*>(~uintptr_t(0)) :
                                scalar_mode == 5 ? reinterpret_cast<sockaddr*>(&error_destination) : nullptr;
        socklen_t* destination_length = scalar_mode == 5 ? nullptr : scalar_mode == 6 ? reinterpret_cast<socklen_t*>(~uintptr_t(0)) : &error_destination_length;
        got = recvfrom(client.get(), payload.data(), payload.size(), MSG_ERRQUEUE,
                       destination, destination_length);
    } else {
        const size_t page = static_cast<size_t>(sysconf(_SC_PAGESIZE));
        void* inaccessible = mmap(nullptr, page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        ASSERT_NE(MAP_FAILED, inaccessible);
        got = recv(client.get(), inaccessible, 20, MSG_ERRQUEUE);
        const int error = errno;
        EXPECT_EQ(0, munmap(inaccessible, page));
        errno = error;
    }
    if (queued) {
        if (scalar_mode == 3 || scalar_mode == 4 || scalar_mode == 5) {
            EXPECT_EQ(got, -1); EXPECT_EQ(errno, EFAULT);
        } else if (scalar_mode == 2) {
            EXPECT_EQ(got, 0);
        } else {
            ASSERT_GE(got, 20);
            const uint16_t source_port = Port(source), destination_port = Port(address);
            EXPECT_EQ(memcmp(payload.data(), &source_port, 2), 0);
            EXPECT_EQ(memcmp(payload.data() + 2, &destination_port, 2), 0);
        }
        if (scalar_mode == 1) {
            EXPECT_EQ(AddressLength(family), error_destination_length);
            EXPECT_EQ(family, error_destination.ss_family);
            EXPECT_EQ(Port(address), Port(error_destination));
            if (family == AF_INET) {
                EXPECT_EQ(reinterpret_cast<const sockaddr_in*>(&address)->sin_addr.s_addr,
                          reinterpret_cast<const sockaddr_in*>(&error_destination)->sin_addr.s_addr);
            } else {
                EXPECT_EQ(0, memcmp(&reinterpret_cast<const sockaddr_in6*>(&address)->sin6_addr,
                                    &reinterpret_cast<const sockaddr_in6*>(&error_destination)->sin6_addr, sizeof(in6_addr)));
            }
        }
        if (scalar_mode == 0) {
            bool found = false;
            for (auto* cmsg = CMSG_FIRSTHDR(&message); cmsg; cmsg = CMSG_NXTHDR(&message, cmsg)) {
                if (cmsg->cmsg_level != (family == AF_INET ? SOL_IP : SOL_IPV6) ||
                    cmsg->cmsg_type != (family == AF_INET ? IP_RECVERR : IPV6_RECVERR)) continue;
                ASSERT_GE(cmsg->cmsg_len, CMSG_LEN(sizeof(sock_extended_err)));
                const auto* ee = reinterpret_cast<const sock_extended_err*>(CMSG_DATA(cmsg));
                EXPECT_EQ(ee->ee_errno, static_cast<unsigned>(ECONNREFUSED));
                EXPECT_EQ(ee->ee_type, family == AF_INET ? 3 : 1);
                EXPECT_EQ(ee->ee_code, family == AF_INET ? 3 : 4);
                found = true;
            }
            EXPECT_TRUE(found);
        }
    } else {
        EXPECT_EQ(got, -1); EXPECT_EQ(errno, EAGAIN);
    }
    check_error(false);
    // PEEK/TRUNC are not errorqueue retention requests. Fault/zero also consume
    // a dequeued error packet, independently of ordinary receive fault policy.
    errno = 0;
    EXPECT_EQ(-1, recv(client.get(), payload.data(), payload.size(), MSG_ERRQUEUE));
    EXPECT_EQ(EAGAIN, errno);
    pending = -1; length = sizeof(pending);
    ASSERT_EQ(getsockopt(client.get(), SOL_SOCKET, SO_ERROR, &pending, &length), 0);
    EXPECT_EQ(pending, 0);
    ASSERT_NO_FATAL_FAILURE(expect_no_peer());
}

TEST(TcpErrorQueue, DeferredBatchErrorClearsOnFinalDequeueAfterRollback) {
    CheckSynErrorQueue(AF_INET, true, 12);
}

TEST(TcpErrorQueue, DeferredBatchErrorAfterFailedConnect) {
    CheckSynErrorQueue(AF_INET, true, 7);
}

TEST(TcpErrorQueue, LocalBatchErrorDoesNotFailReconnect) {
    CheckSynErrorQueue(AF_INET, true, 8);
}

TEST(TcpErrorQueue, DeferredBatchErrorAfterConnectRollback) {
    CheckSynErrorQueue(AF_INET, true, 9);
}

TEST(TcpErrorQueue, LocalBatchErrorOnReceiveDuringReconnect) {
    CheckSynErrorQueue(AF_INET, true, 10);
}

TEST(TcpErrorQueue, LocalBatchErrorOnReceiveAfterRollback) {
    CheckSynErrorQueue(AF_INET, true, 11);
}

TEST_P(TcpIcmpErrors, SynErrorCompletesConnectAndPreservesQuotedTcpHeader) {
    const auto [family, enabled] = GetParam();
    CheckSynErrorQueue(family, enabled, 0);
}
TEST_P(TcpIcmpErrors, ScalarSynErrorDequeuesTheRealQuoteBeforeOobOrPeek) {
    const auto [family, enabled] = GetParam();
    CheckSynErrorQueue(family, enabled, 1);
}
TEST_P(TcpIcmpErrors, ScalarZeroLengthConsumesQueuedError) {
    const auto [family, enabled] = GetParam();
    CheckSynErrorQueue(family, enabled, 2);
}
TEST_P(TcpIcmpErrors, ScalarFaultStillConsumesQueuedError) {
    const auto [family, enabled] = GetParam();
    CheckSynErrorQueue(family, enabled, 3);
}

TEST_P(TcpIcmpErrors, ScalarBadDestinationStillConsumesTheError) {
    const auto [family, enabled] = GetParam();
    CheckSynErrorQueue(family, enabled, 4);
}
TEST_P(TcpIcmpErrors, ScalarNullDestinationLengthFailsAfterDequeue) {
    const auto [family, enabled] = GetParam();
    CheckSynErrorQueue(family, enabled, 5);
}
TEST_P(TcpIcmpErrors, ScalarNullDestinationDoesNotAccessItsLength) {
    const auto [family, enabled] = GetParam();
    CheckSynErrorQueue(family, enabled, 6);
}

INSTANTIATE_TEST_SUITE_P(DualStack, TcpIcmpErrors,
    testing::Combine(testing::Values(AF_INET, AF_INET6), testing::Bool()));
}  // namespace

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
