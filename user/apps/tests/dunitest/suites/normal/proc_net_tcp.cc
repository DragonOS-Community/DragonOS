#include <gtest/gtest.h>

#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sched.h>
#include <sys/wait.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

#include <cstdio>
#include <sstream>
#include <string>
#include <vector>

namespace {
struct Fd {
    explicit Fd(int value) : fd(value) {}
    Fd(const Fd&) = delete;
    Fd& operator=(const Fd&) = delete;
    ~Fd() { if (fd >= 0) close(fd); }
    int fd;
};

ino_t Inode(int fd) {
    struct stat st {};
    EXPECT_EQ(0, fstat(fd, &st));
    return st.st_ino;
}

int Count(int fd, ino_t wanted, const std::string& state, const std::string& endpoint,
          size_t chunk = 4096, unsigned* tx = nullptr, unsigned* rx = nullptr,
          bool expect_header = true) {
    std::string text;
    char buf[4096];
    for (;;) {
        ssize_t n = read(fd, buf, chunk);
        if (n < 0) return -1;
        if (!n) break;
        text.append(buf, n);
    }
    std::istringstream lines(text);
    std::string line;
    if (expect_header) {
        std::getline(lines, line);
        EXPECT_NE(std::string::npos, line.find("local_address"));
    }
    int matches = 0;
    while (std::getline(lines, line)) {
        std::istringstream row(line);
        std::string slot, local, remote, status, queues, timer, retries, timeout;
        unsigned uid;
        ino_t inode;
        if (!(row >> slot >> local >> remote >> status >> queues >> timer >> retries >>
              uid >> timeout >> inode)) return -1;
        if (inode == wanted) {
            ++matches;
            if (tx || rx) {
                unsigned sent, received;
                if (sscanf(queues.c_str(), "%x:%x", &sent, &received) != 2) return -1;
                if (tx) *tx = sent;
                if (rx) *rx = received;
            }
            EXPECT_EQ(state, status);
            EXPECT_EQ(geteuid(), uid);
            if (!endpoint.empty()) EXPECT_EQ(endpoint, local);
        }
    }
    return matches;
}

TEST(ProcNetTcp, CorkedBytesAndUnreadFin) {
    for (int family : {AF_INET, AF_INET6}) {
        SCOPED_TRACE(family);
        Fd listener(socket(family, SOCK_STREAM, 0));
        ASSERT_GE(listener.fd, 0);
        sockaddr_in v4 {};
        v4.sin_family = AF_INET;
        v4.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        sockaddr_in6 v6 {};
        v6.sin6_family = AF_INET6;
        v6.sin6_addr = in6addr_loopback;
        auto* addr = family == AF_INET ? reinterpret_cast<sockaddr*>(&v4)
                                       : reinterpret_cast<sockaddr*>(&v6);
        socklen_t size = family == AF_INET ? sizeof(v4) : sizeof(v6);
        ASSERT_EQ(0, bind(listener.fd, addr, size));
        ASSERT_EQ(0, listen(listener.fd, 1));
        ASSERT_EQ(0, getsockname(listener.fd, addr, &size));
        Fd sender(socket(family, SOCK_STREAM, 0));
        ASSERT_GE(sender.fd, 0);
        ASSERT_EQ(0, connect(sender.fd, addr, size));
        Fd peer(accept(listener.fd, nullptr, nullptr));
        ASSERT_GE(peer.fd, 0);
        Fd table(open(family == AF_INET ? "/proc/net/tcp" : "/proc/net/tcp6", O_RDONLY));
        ASSERT_GE(table.fd, 0);
        const auto inode = Inode(sender.fd);
        int cork = 1;
        ASSERT_EQ(0, setsockopt(sender.fd, IPPROTO_TCP, TCP_CORK, &cork, sizeof(cork)));
        ASSERT_EQ(1, send(sender.fd, "x", 1, 0));
        unsigned tx = 0;
        ASSERT_EQ(1, Count(table.fd, inode, "01", "", 4096, &tx));
        char byte;
        // A delayed reader may observe an automatic flush and its ACK.
        if (!tx) {
            ASSERT_EQ(1, recv(peer.fd, &byte, 1, MSG_PEEK | MSG_DONTWAIT));
        } else {
            EXPECT_EQ(1u, tx);
        }
        cork = 0;
        ASSERT_EQ(0, setsockopt(sender.fd, IPPROTO_TCP, TCP_CORK, &cork, sizeof(cork)));
        timeval timeout {2, 0};
        ASSERT_EQ(0, setsockopt(peer.fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)));
        ASSERT_EQ(1, recv(peer.fd, &byte, 1, 0));
        EXPECT_EQ('x', byte);

        ASSERT_EQ(0, shutdown(sender.fd, SHUT_WR));
        const auto peer_inode = Inode(peer.fd);
        for (unsigned remaining : {1u, 0u}) {
            ASSERT_EQ(0, recv(peer.fd, &byte, 1, MSG_PEEK));
            ASSERT_EQ(0, lseek(table.fd, 0, SEEK_SET));
            unsigned rx = 0;
            ASSERT_EQ(1, Count(table.fd, peer_inode, "08", "", 4096, nullptr, &rx));
            EXPECT_EQ(remaining, rx);
            ASSERT_EQ(0, recv(peer.fd, &byte, 1, 0));
        }
        ASSERT_EQ(0, setsockopt(sender.fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)));
        ASSERT_EQ(0, shutdown(peer.fd, SHUT_WR));
        ASSERT_EQ(0, recv(sender.fd, &byte, 1, 0));
        Fd after(open(family == AF_INET ? "/proc/net/tcp" : "/proc/net/tcp6", O_RDONLY));
        ASSERT_GE(after.fd, 0);
        EXPECT_EQ(0, Count(after.fd, inode, "06", ""));
    }
}

TEST(ProcNetTcp, ListenerConnectionAndClose) {
    Fd listener(socket(AF_INET, SOCK_STREAM, 0));
    ASSERT_GE(listener.fd, 0);
    sockaddr_in addr {};
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    auto* sa = reinterpret_cast<sockaddr*>(&addr);
    ASSERT_EQ(0, bind(listener.fd, sa, sizeof(addr)));
    ASSERT_EQ(0, listen(listener.fd, 4));
    socklen_t len = sizeof(addr);
    ASSERT_EQ(0, getsockname(listener.fd, sa, &len));
    char endpoint[32];
    snprintf(endpoint, sizeof(endpoint), "%08X:%04X", addr.sin_addr.s_addr, ntohs(addr.sin_port));
    const auto inode = Inode(listener.fd);
    Fd duplicate(dup(listener.fd));
    ASSERT_GE(duplicate.fd, 0);
    const auto thread = "/proc/self/task/" + std::to_string(getpid()) + "/net/tcp";
    for (const auto* path : {"/proc/net/tcp", "/proc/self/net/tcp", thread.c_str()}) {
        Fd table(open(path, O_RDONLY));
        ASSERT_GE(table.fd, 0) << path;
        EXPECT_EQ(1, Count(table.fd, inode, "0A", endpoint, 1));
    }

    Fd client(socket(AF_INET, SOCK_STREAM, 0));
    ASSERT_GE(client.fd, 0);
    ASSERT_EQ(0, connect(client.fd, sa, sizeof(addr)));
    pollfd ready{listener.fd, POLLIN, 0};
    ASSERT_EQ(1, poll(&ready, 1, 3000));
    ASSERT_TRUE(ready.revents & POLLIN);
    Fd pending(open("/proc/net/tcp", O_RDONLY));
    ASSERT_GE(pending.fd, 0);
    unsigned queued = 0;
    ASSERT_EQ(1, Count(pending.fd, inode, "0A", endpoint, 512, nullptr, &queued));
    EXPECT_EQ(1u, queued);
    Fd accepted(accept(listener.fd, nullptr, nullptr));
    ASSERT_GE(accepted.fd, 0);
    ASSERT_EQ(0, lseek(pending.fd, 0, SEEK_SET));
    ASSERT_EQ(1, Count(pending.fd, inode, "0A", endpoint, 512, nullptr, &queued));
    EXPECT_EQ(0u, queued);
    Fd table(open("/proc/net/tcp", O_RDONLY));
    ASSERT_GE(table.fd, 0);
    EXPECT_EQ(1, Count(table.fd, Inode(accepted.fd), "01", endpoint, 17));
    ASSERT_EQ(0, lseek(table.fd, 0, SEEK_SET));
    const auto client_inode = Inode(client.fd);
    EXPECT_EQ(1, Count(table.fd, client_inode, "01", ""));
    ASSERT_EQ(0, close(client.fd));
    client.fd = -1;
    ASSERT_EQ(0, lseek(table.fd, 0, SEEK_SET));
    EXPECT_EQ(0, Count(table.fd, client_inode, "01", ""));
    ASSERT_EQ(0, close(listener.fd));
    listener.fd = -1;
    ASSERT_EQ(0, lseek(table.fd, 0, SEEK_SET));
    EXPECT_EQ(1, Count(table.fd, inode, "0A", endpoint));
    ASSERT_EQ(0, close(duplicate.fd));
    duplicate.fd = -1;
    ASSERT_EQ(0, lseek(table.fd, 0, SEEK_SET));
    EXPECT_EQ(0, Count(table.fd, inode, "0A", endpoint));
}

TEST(ProcNetTcp, V6ListenerAcrossOtherFamily) {
    Fd listener(socket(AF_INET6, SOCK_STREAM, 0));
    ASSERT_GE(listener.fd, 0);
    ASSERT_EQ(0, listen(listener.fd, 1));
    sockaddr_in6 addr {};
    socklen_t size = sizeof(addr);
    ASSERT_EQ(0, getsockname(listener.fd, reinterpret_cast<sockaddr*>(&addr), &size));
    char endpoint[48];
    snprintf(endpoint, sizeof(endpoint), "%032X:%04X", 0, ntohs(addr.sin6_port));
    std::vector<int> others;
    for (int i = 0; i < 35; ++i) {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        if (fd < 0) break;
        others.push_back(fd);
        EXPECT_EQ(0, listen(fd, 1));
    }
    EXPECT_EQ(35u, others.size());
    const auto inode = Inode(listener.fd);
    for (const auto* path : {"/proc/net/tcp6", "/proc/self/net/tcp6"}) {
        Fd table(open(path, O_RDONLY));
        EXPECT_GE(table.fd, 0);
        EXPECT_EQ(1, Count(table.fd, inode, "0A", endpoint, 7));
    }
    Fd ipv4(open("/proc/net/tcp", O_RDONLY));
    EXPECT_EQ(0, Count(ipv4.fd, inode, "0A", endpoint));
    for (int fd : others) close(fd);
}

void CheckHeaderBoundary() {
    ASSERT_EQ(0, unshare(CLONE_NEWNET));
    constexpr off_t header = 150;
    Fd empty(open("/proc/net/tcp", O_RDONLY));
    ASSERT_GE(empty.fd, 0);
    ASSERT_EQ(header, lseek(empty.fd, header, SEEK_SET));

    Fd listener(socket(AF_INET, SOCK_STREAM, 0));
    ASSERT_GE(listener.fd, 0);
    ASSERT_EQ(0, listen(listener.fd, 1));
    const auto inode = Inode(listener.fd);
    EXPECT_EQ(1, Count(empty.fd, inode, "0A", "", 7, nullptr, nullptr, false));

    Fd positioned(open("/proc/net/tcp", O_RDONLY));
    Fd streamed(open("/proc/net/tcp", O_RDONLY));
    ASSERT_GE(positioned.fd, 0);
    ASSERT_GE(streamed.fd, 0);
    ASSERT_EQ(header, lseek(positioned.fd, header, SEEK_SET));
    char buf[header];
    ASSERT_EQ(header, read(streamed.fd, buf, sizeof(buf)));
    ASSERT_EQ(0, close(listener.fd));
    listener.fd = -1;
    EXPECT_EQ(0, read(positioned.fd, buf, sizeof(buf)));
    EXPECT_EQ(0, read(streamed.fd, buf, sizeof(buf)));
}

TEST(ProcNetTcp, HeaderBoundaryDoesNotPrefetchSockets) {
    const auto child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        CheckHeaderBoundary();
        _exit(::testing::Test::HasFailure() ? 1 : 0);
    }
    int status;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(ProcNetTcp, NamespaceIsPinnedAtOpen) {
    Fd listener(socket(AF_INET, SOCK_STREAM, 0));
    ASSERT_GE(listener.fd, 0);
    ASSERT_EQ(0, listen(listener.fd, 1));
    const auto inode = Inode(listener.fd);
    Fd saved(open("/proc/self/net/tcp", O_RDONLY));
    ASSERT_GE(saved.fd, 0);
    const auto parent = "/proc/" + std::to_string(getpid()) + "/net/tcp";
    const auto child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        if (unshare(CLONE_NEWNET) != 0) _exit(1);
        Fd own(open("/proc/self/net/tcp", O_RDONLY));
        Fd current(open("/proc/net/tcp", O_RDONLY));
        Fd original(open(parent.c_str(), O_RDONLY));
        if (Count(own.fd, inode, "0A", "") != 0) _exit(2);
        if (Count(current.fd, inode, "0A", "") != 0) _exit(3);
        if (Count(original.fd, inode, "0A", "") != 1) _exit(4);
        if (Count(saved.fd, inode, "0A", "") != 1) _exit(5);
        _exit(::testing::Test::HasFailure() ? 6 : 0);
    }
    int status;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
