#include <gtest/gtest.h>

#include <arpa/inet.h>
#include <fcntl.h>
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
          size_t chunk = 4096) {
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
    std::getline(lines, line);
    EXPECT_NE(std::string::npos, line.find("local_address"));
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
            EXPECT_EQ(state, status);
            EXPECT_EQ(geteuid(), uid);
            if (!endpoint.empty()) EXPECT_EQ(endpoint, local);
        }
    }
    return matches;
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
    Fd accepted(accept(listener.fd, nullptr, nullptr));
    ASSERT_GE(accepted.fd, 0);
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
