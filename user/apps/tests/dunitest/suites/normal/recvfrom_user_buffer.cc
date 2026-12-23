// recvfrom(2) into user memory: a buffer that is not mapped, and the results of
// the flags that change how much is received.

#include <gtest/gtest.h>

#include <errno.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <netinet/in.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

#include <cstring>
#include <string>
#include <thread>
#include <vector>

namespace {

struct Pair {
    int receiver = -1;
    int sender = -1;
    ~Pair() {
        if (receiver >= 0) close(receiver);
        if (sender >= 0) close(sender);
    }
};

void OpenUnixPair(int type, Pair* pair) {
    int fds[2];
    ASSERT_EQ(0, socketpair(AF_UNIX, type, 0, fds)) << std::strerror(errno);
    pair->receiver = fds[0];
    pair->sender = fds[1];
}

void OpenUdpPair(Pair* pair) {
    pair->receiver = socket(AF_INET, SOCK_DGRAM, 0);
    pair->sender = socket(AF_INET, SOCK_DGRAM, 0);
    ASSERT_GE(pair->receiver, 0) << std::strerror(errno);
    ASSERT_GE(pair->sender, 0) << std::strerror(errno);
    sockaddr_in address{};
    address.sin_family = AF_INET;
    address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    socklen_t length = sizeof(address);
    ASSERT_EQ(0, bind(pair->receiver, reinterpret_cast<sockaddr*>(&address), length))
        << std::strerror(errno);
    ASSERT_EQ(0, getsockname(pair->receiver, reinterpret_cast<sockaddr*>(&address), &length));
    ASSERT_EQ(0, connect(pair->sender, reinterpret_cast<sockaddr*>(&address), length))
        << std::strerror(errno);
}

// The address of a page that was unmapped again.
void* UnmappedPage() {
    void* page = mmap(nullptr, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    EXPECT_NE(MAP_FAILED, page);
    EXPECT_EQ(0, munmap(page, 4096));
    return page;
}

void ExpectFault(const Pair& pair) {
    ASSERT_EQ(4, send(pair.sender, "data", 4, 0)) << std::strerror(errno);
    errno = 0;
    EXPECT_EQ(-1, recvfrom(pair.receiver, UnmappedPage(), 4, 0, nullptr, nullptr));
    EXPECT_EQ(EFAULT, errno);
}

TEST(RecvfromUserBuffer, UnmappedBufferOfUnixDatagramFaults) {
    Pair pair;
    ASSERT_NO_FATAL_FAILURE(OpenUnixPair(SOCK_DGRAM, &pair));
    ExpectFault(pair);
}

TEST(RecvfromUserBuffer, UnmappedBufferOfUnixStreamFaults) {
    Pair pair;
    ASSERT_NO_FATAL_FAILURE(OpenUnixPair(SOCK_STREAM, &pair));
    ExpectFault(pair);
    char retry[4] = {};
    ASSERT_EQ(4, recv(pair.receiver, retry, sizeof(retry), MSG_DONTWAIT));
    EXPECT_EQ(0, std::memcmp(retry, "data", sizeof(retry)));
}

TEST(RecvfromUserBuffer, StreamPeekAndNonblockingWaitallPreserveProgress) {
    Pair pair;
    ASSERT_NO_FATAL_FAILURE(OpenUnixPair(SOCK_STREAM, &pair));
    ASSERT_EQ(4, send(pair.sender, "data", 4, 0));
    char buf[8] = {};
    ASSERT_EQ(4, recv(pair.receiver, buf, sizeof(buf), MSG_PEEK | MSG_DONTWAIT));
    EXPECT_EQ(0, std::memcmp(buf, "data", 4));
    ASSERT_EQ(4, recv(pair.receiver, buf, sizeof(buf), MSG_WAITALL | MSG_DONTWAIT));
    EXPECT_EQ(0, std::memcmp(buf, "data", 4));
    EXPECT_EQ(-1, recv(pair.receiver, buf, sizeof(buf), MSG_DONTWAIT));
    EXPECT_EQ(EAGAIN, errno);
}

TEST(RecvfromUserBuffer, UnmappedBufferOfUdpFaults) {
    Pair pair;
    ASSERT_NO_FATAL_FAILURE(OpenUdpPair(&pair));
    ExpectFault(pair);
}

TEST(RecvfromUserBuffer, UnmappedBufferOfNetlinkFaults) {
    Pair pair;
    pair.receiver = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    ASSERT_GE(pair.receiver, 0) << std::strerror(errno);
    struct {
        nlmsghdr header;
        ifinfomsg link;
    } request{};
    request.header.nlmsg_len = sizeof(request);
    request.header.nlmsg_type = RTM_GETLINK;
    request.header.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    ASSERT_EQ(static_cast<ssize_t>(sizeof(request)),
              send(pair.receiver, &request, sizeof(request), 0))
        << std::strerror(errno);
    errno = 0;
    EXPECT_EQ(-1, recvfrom(pair.receiver, UnmappedPage(), 4096, 0, nullptr, nullptr));
    EXPECT_EQ(EFAULT, errno);
}

void ExpectTruncation(const Pair& pair) {
    ASSERT_EQ(6, send(pair.sender, "abcdef", 6, 0)) << std::strerror(errno);
    ASSERT_EQ(2, send(pair.sender, "gh", 2, 0)) << std::strerror(errno);
    char bytes[4] = {'.', '.', '.', '.'};
    EXPECT_EQ(3, recvfrom(pair.receiver, bytes, 3, MSG_PEEK, nullptr, nullptr));
    EXPECT_EQ(std::string("abc."), std::string(bytes, 4));
    std::memset(bytes, '.', sizeof(bytes));
    EXPECT_EQ(6, recvfrom(pair.receiver, bytes, 3, MSG_TRUNC, nullptr, nullptr));
    EXPECT_EQ(std::string("abc."), std::string(bytes, 4));
    EXPECT_EQ(0, recvfrom(pair.receiver, bytes, 0, 0, nullptr, nullptr));
    errno = 0;
    EXPECT_EQ(-1, recvfrom(pair.receiver, bytes, 4, MSG_DONTWAIT, nullptr, nullptr));
    EXPECT_EQ(EAGAIN, errno);
}

TEST(RecvfromUserBuffer, UnixDatagramIsTruncatedToTheBuffer) {
    Pair pair;
    ASSERT_NO_FATAL_FAILURE(OpenUnixPair(SOCK_DGRAM, &pair));
    ExpectTruncation(pair);
}

TEST(RecvfromUserBuffer, UdpDatagramIsTruncatedToTheBuffer) {
    Pair pair;
    ASSERT_NO_FATAL_FAILURE(OpenUdpPair(&pair));
    ExpectTruncation(pair);
}

TEST(RecvfromUserBuffer, DatagramLargerThanTheReceiveBufferIsComplete) {
    Pair pair;
    ASSERT_NO_FATAL_FAILURE(OpenUnixPair(SOCK_DGRAM, &pair));
    int small = 4096;
    int large = 200 * 1024;
    ASSERT_EQ(0, setsockopt(pair.receiver, SOL_SOCKET, SO_RCVBUF, &small, sizeof(small)));
    ASSERT_EQ(0, setsockopt(pair.sender, SOL_SOCKET, SO_SNDBUF, &large, sizeof(large)));
    std::vector<char> sent(150 * 1024);
    for (size_t i = 0; i < sent.size(); ++i) sent[i] = static_cast<char>(i * 7 + (i >> 8));
    ASSERT_EQ(static_cast<ssize_t>(sent.size()), send(pair.sender, sent.data(), sent.size(), 0))
        << std::strerror(errno);
    std::vector<char> received(1024 * 1024);
    ASSERT_EQ(static_cast<ssize_t>(sent.size()),
              recvfrom(pair.receiver, received.data(), received.size(), 0, nullptr, nullptr))
        << std::strerror(errno);
    received.resize(sent.size());
    EXPECT_TRUE(sent == received);
}

TEST(RecvfromUserBuffer, UdpWaitallReceivesOneDatagram) {
    Pair pair;
    ASSERT_NO_FATAL_FAILURE(OpenUdpPair(&pair));
    ASSERT_EQ(5, send(pair.sender, "hello", 5, 0)) << std::strerror(errno);
    std::vector<char> buf(64 * 1024, '.');
    // MSG_WAITALL on a datagram socket must still return one datagram, not
    // wait for the whole buffer to fill.
    ssize_t n = recvfrom(pair.receiver, buf.data(), buf.size(), MSG_WAITALL, nullptr, nullptr);
    ASSERT_EQ(5, n) << std::strerror(errno);
    EXPECT_EQ(std::string("hello"), std::string(buf.data(), 5));
}

TEST(RecvfromUserBuffer, WaitallFillsALargeBuffer) {
    Pair pair;
    ASSERT_NO_FATAL_FAILURE(OpenUnixPair(SOCK_STREAM, &pair));
    std::vector<char> sent(1024 * 1024);
    for (size_t i = 0; i < sent.size(); ++i) sent[i] = static_cast<char>(i * 5 + (i >> 8));
    std::thread writer([&] {
        size_t done = 0;
        while (done < sent.size()) {
            ssize_t n = send(pair.sender, sent.data() + done, sent.size() - done, 0);
            if (n <= 0) break;
            done += static_cast<size_t>(n);
        }
        shutdown(pair.sender, SHUT_WR);
    });
    std::vector<char> received(sent.size());
    ssize_t n = recvfrom(pair.receiver, received.data(), received.size(), MSG_WAITALL, nullptr,
                         nullptr);
    shutdown(pair.receiver, SHUT_RD);
    writer.join();
    ASSERT_EQ(static_cast<ssize_t>(sent.size()), n) << std::strerror(errno);
    EXPECT_TRUE(sent == received);
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
