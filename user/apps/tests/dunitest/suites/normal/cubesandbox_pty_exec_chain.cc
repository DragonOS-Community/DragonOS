#include <gtest/gtest.h>

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <pty.h>
#include <sched.h>
#include <signal.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#include <atomic>
#include <array>
#include <string>

namespace {

#ifndef TIOCPKT
constexpr int kTiocpkt = 0x5420;
#else
constexpr int kTiocpkt = TIOCPKT;
#endif

class UniqueFd {
public:
    UniqueFd() = default;
    explicit UniqueFd(int fd) : fd_(fd) {}
    UniqueFd(const UniqueFd&) = delete;
    UniqueFd& operator=(const UniqueFd&) = delete;

    UniqueFd(UniqueFd&& other) noexcept : fd_(other.fd_) { other.fd_ = -1; }

    UniqueFd& operator=(UniqueFd&& other) noexcept {
        if (this != &other) {
            reset();
            fd_ = other.fd_;
            other.fd_ = -1;
        }
        return *this;
    }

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

struct PtyPair {
    UniqueFd master;
    UniqueFd slave;
};

PtyPair OpenPty() {
    int master = -1;
    int slave = -1;
    if (openpty(&master, &slave, nullptr, nullptr, nullptr) < 0) {
        ADD_FAILURE() << "openpty failed: errno=" << errno << " (" << strerror(errno) << ")";
        return {};
    }
    return PtyPair{UniqueFd(master), UniqueFd(slave)};
}

void SetNonblock(int fd) {
    int flags = fcntl(fd, F_GETFL);
    ASSERT_GE(flags, 0) << "fcntl(F_GETFL) failed: errno=" << errno << " (" << strerror(errno)
                        << ")";
    ASSERT_EQ(0, fcntl(fd, F_SETFL, flags | O_NONBLOCK))
        << "fcntl(F_SETFL, O_NONBLOCK) failed: errno=" << errno << " (" << strerror(errno)
        << ")";
}

void SetRawByteMode(int fd) {
    struct termios term = {};
    ASSERT_EQ(0, tcgetattr(fd, &term))
        << "tcgetattr failed: errno=" << errno << " (" << strerror(errno) << ")";

    term.c_iflag = 0;
    term.c_oflag = 0;
    term.c_lflag = 0;
    term.c_cflag |= CS8;
    term.c_cc[VMIN] = 1;
    term.c_cc[VTIME] = 0;

    ASSERT_EQ(0, tcsetattr(fd, TCSANOW, &term))
        << "tcsetattr failed: errno=" << errno << " (" << strerror(errno) << ")";
}

void SetNoncanonicalMode(int fd, cc_t vmin, cc_t vtime) {
    struct termios term = {};
    ASSERT_EQ(0, tcgetattr(fd, &term))
        << "tcgetattr failed: errno=" << errno << " (" << strerror(errno) << ")";

    term.c_lflag &= static_cast<tcflag_t>(~ICANON);
    term.c_cc[VMIN] = vmin;
    term.c_cc[VTIME] = vtime;

    ASSERT_EQ(0, tcsetattr(fd, TCSANOW, &term))
        << "tcsetattr failed: errno=" << errno << " (" << strerror(errno) << ")";
}

void EnablePacketMode(int master_fd) {
    int on = 1;
    ASSERT_EQ(0, ioctl(master_fd, kTiocpkt, &on))
        << "ioctl(TIOCPKT) failed: errno=" << errno << " (" << strerror(errno) << ")";
}

bool WriteAll(int fd, const char* data, size_t len) {
    size_t written = 0;
    while (written < len) {
        ssize_t ret = write(fd, data + written, len - written);
        if (ret > 0) {
            written += static_cast<size_t>(ret);
            continue;
        }
        if (ret < 0 && errno == EINTR) {
            continue;
        }
        return false;
    }
    return true;
}

bool WriteReport(int fd, const std::string& report) {
    return WriteAll(fd, report.data(), report.size());
}

bool SetNonblockNoAssert(int fd) {
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0) {
        return false;
    }
    return fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0;
}

bool WaitForChild(pid_t child, int* status, int rounds = 300) {
    for (int i = 0; i < rounds; ++i) {
        pid_t ret = waitpid(child, status, WNOHANG);
        if (ret == child) {
            return true;
        }
        if (ret < 0 && errno != EINTR) {
            return false;
        }
        usleep(10 * 1000);
    }
    return false;
}

long MonotonicMillis() {
    struct timespec ts = {};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<long>(ts.tv_sec) * 1000 + ts.tv_nsec / (1000 * 1000);
}

bool DrainAvailableReport(int report_fd, std::string* report) {
    for (;;) {
        std::array<char, 256> buf = {};
        ssize_t n = read(report_fd, buf.data(), buf.size());
        if (n > 0) {
            report->append(buf.data(), static_cast<size_t>(n));
            continue;
        }
        if (n == 0) {
            return true;
        }
        if (errno == EINTR) {
            continue;
        }
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            return true;
        }
        return false;
    }
}

void KillAndReap(pid_t child) {
    kill(child, SIGKILL);
    waitpid(child, nullptr, 0);
}

class ChildReaper {
public:
    explicit ChildReaper(pid_t child) : child_(child) {}
    ChildReaper(const ChildReaper&) = delete;
    ChildReaper& operator=(const ChildReaper&) = delete;
    ~ChildReaper() { Cleanup(); }

    void Disarm() { child_ = -1; }

    void Cleanup() {
        if (child_ > 0) {
            KillAndReap(child_);
            child_ = -1;
        }
    }

private:
    pid_t child_ = -1;
};

class ShimCleanup {
public:
    ShimCleanup(pid_t child, UniqueFd* stdin_write, UniqueFd* pty_master,
                std::atomic<int>* child_exited = nullptr)
        : child_(child),
          stdin_write_(stdin_write),
          pty_master_(pty_master),
          child_exited_(child_exited) {}

    ShimCleanup(const ShimCleanup&) = delete;
    ShimCleanup& operator=(const ShimCleanup&) = delete;
    ~ShimCleanup() { Cleanup(); }

    void SetStdinThread(pthread_t thread) {
        stdin_thread_ = thread;
        stdin_started_ = true;
    }

    void SetStdoutThread(pthread_t thread) {
        stdout_thread_ = thread;
        stdout_started_ = true;
    }

    void JoinStdin(void** result) {
        if (stdin_started_) {
            EXPECT_EQ(0, pthread_join(stdin_thread_, result)) << strerror(errno);
            stdin_started_ = false;
        }
    }

    void JoinStdout(void** result) {
        if (stdout_started_) {
            EXPECT_EQ(0, pthread_join(stdout_thread_, result)) << strerror(errno);
            stdout_started_ = false;
        }
    }

    void ChildReaped() { child_ = -1; }

    void Disarm() { active_ = false; }

    void Cleanup() {
        if (!active_) {
            return;
        }
        active_ = false;

        if (stdin_write_ != nullptr) {
            stdin_write_->reset();
        }
        if (child_ > 0) {
            KillAndReap(child_);
            child_ = -1;
        }
        if (child_exited_ != nullptr) {
            child_exited_->store(1, std::memory_order_release);
        }
        if (pty_master_ != nullptr) {
            pty_master_->reset();
        }

        if (stdin_started_) {
            pthread_join(stdin_thread_, nullptr);
            stdin_started_ = false;
        }
        if (stdout_started_) {
            pthread_join(stdout_thread_, nullptr);
            stdout_started_ = false;
        }
    }

private:
    bool active_ = true;
    pid_t child_ = -1;
    UniqueFd* stdin_write_ = nullptr;
    UniqueFd* pty_master_ = nullptr;
    std::atomic<int>* child_exited_ = nullptr;
    pthread_t stdin_thread_ = {};
    bool stdin_started_ = false;
    pthread_t stdout_thread_ = {};
    bool stdout_started_ = false;
};

bool ReadUntilContains(int fd, const std::string& needle, std::string* output, int timeout_ms) {
    const size_t search_from = 0;
    int elapsed_ms = 0;
    while (elapsed_ms < timeout_ms) {
        struct pollfd pfd = {
            .fd = fd,
            .events = POLLIN | POLLERR | POLLHUP,
            .revents = 0,
        };

        sigset_t mask;
        sigemptyset(&mask);
        struct timespec ts = {
            .tv_sec = 0,
            .tv_nsec = 10 * 1000 * 1000,
        };
        int ret = ppoll(&pfd, 1, &ts, &mask);
        if (ret < 0) {
            if (errno == EINTR) {
                continue;
            }
            return false;
        }
        if (ret == 0) {
            elapsed_ms += 10;
            continue;
        }

        if ((pfd.revents & POLLIN) != 0) {
            char buf[256] = {};
            ssize_t n = read(fd, buf, sizeof(buf));
            if (n > 0) {
                output->append(buf, static_cast<size_t>(n));
                if (output->find(needle, search_from) != std::string::npos) {
                    return true;
                }
                continue;
            }
            if (n < 0 && errno == EINTR) {
                continue;
            }
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                continue;
            }
            return false;
        }

        if ((pfd.revents & (POLLERR | POLLHUP)) != 0) {
            return output->find(needle, search_from) != std::string::npos;
        }

        usleep(10 * 1000);
        elapsed_ms += 10;
    }
    return false;
}

bool ReadUntilContainsFrom(int fd, const std::string& needle, std::string* output,
                           size_t search_from, int timeout_ms) {
    if (output->find(needle, search_from) != std::string::npos) {
        return true;
    }

    int elapsed_ms = 0;
    while (elapsed_ms < timeout_ms) {
        struct pollfd pfd = {
            .fd = fd,
            .events = POLLIN | POLLERR | POLLHUP,
            .revents = 0,
        };

        sigset_t mask;
        sigemptyset(&mask);
        struct timespec ts = {
            .tv_sec = 0,
            .tv_nsec = 10 * 1000 * 1000,
        };
        int ret = ppoll(&pfd, 1, &ts, &mask);
        if (ret < 0) {
            if (errno == EINTR) {
                continue;
            }
            return false;
        }
        if (ret == 0) {
            elapsed_ms += 10;
            continue;
        }

        if ((pfd.revents & POLLIN) != 0) {
            char buf[256] = {};
            ssize_t n = read(fd, buf, sizeof(buf));
            if (n > 0) {
                output->append(buf, static_cast<size_t>(n));
                if (output->find(needle, search_from) != std::string::npos) {
                    return true;
                }
                continue;
            }
            if (n < 0 && errno == EINTR) {
                continue;
            }
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                continue;
            }
            return false;
        }

        if ((pfd.revents & (POLLERR | POLLHUP)) != 0) {
            return output->find(needle, search_from) != std::string::npos;
        }

        usleep(10 * 1000);
        elapsed_ms += 10;
    }
    return false;
}

size_t FindShellPromptFrom(const std::string& output, size_t search_from) {
    size_t hash_prompt = output.find("# ", search_from);
    size_t dollar_prompt = output.find("$ ", search_from);
    if (hash_prompt == std::string::npos) {
        return dollar_prompt;
    }
    if (dollar_prompt == std::string::npos) {
        return hash_prompt;
    }
    return hash_prompt < dollar_prompt ? hash_prompt : dollar_prompt;
}

bool ReadUntilShellPromptFrom(int fd, std::string* output, size_t search_from, int timeout_ms) {
    if (FindShellPromptFrom(*output, search_from) != std::string::npos) {
        return true;
    }

    int elapsed_ms = 0;
    while (elapsed_ms < timeout_ms) {
        struct pollfd pfd = {
            .fd = fd,
            .events = POLLIN | POLLERR | POLLHUP,
            .revents = 0,
        };
        sigset_t mask;
        sigemptyset(&mask);
        struct timespec ts = {
            .tv_sec = 0,
            .tv_nsec = 10 * 1000 * 1000,
        };
        int ret = ppoll(&pfd, 1, &ts, &mask);
        if (ret < 0) {
            if (errno == EINTR) {
                continue;
            }
            return false;
        }
        if (ret == 0) {
            elapsed_ms += 10;
            continue;
        }

        if ((pfd.revents & POLLIN) != 0) {
            char buf[256] = {};
            ssize_t n = read(fd, buf, sizeof(buf));
            if (n > 0) {
                output->append(buf, static_cast<size_t>(n));
                if (FindShellPromptFrom(*output, search_from) != std::string::npos) {
                    return true;
                }
                continue;
            }
            if (n < 0 && errno == EINTR) {
                continue;
            }
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                continue;
            }
            return false;
        }

        if ((pfd.revents & (POLLERR | POLLHUP)) != 0) {
            return FindShellPromptFrom(*output, search_from) != std::string::npos;
        }
    }
    return false;
}

bool ReadUntilCommandOutputAndPrompt(int fd, const std::string& marker, std::string* output,
                                     size_t search_from, int timeout_ms) {
    auto has_marker_and_prompt = [&]() {
        size_t marker_pos = output->find(marker, search_from);
        return marker_pos != std::string::npos &&
               FindShellPromptFrom(*output, marker_pos + marker.size()) != std::string::npos;
    };
    if (has_marker_and_prompt()) {
        return true;
    }

    int elapsed_ms = 0;
    while (elapsed_ms < timeout_ms) {
        struct pollfd pfd = {
            .fd = fd,
            .events = POLLIN | POLLERR | POLLHUP,
            .revents = 0,
        };
        sigset_t mask;
        sigemptyset(&mask);
        struct timespec ts = {
            .tv_sec = 0,
            .tv_nsec = 10 * 1000 * 1000,
        };
        int ret = ppoll(&pfd, 1, &ts, &mask);
        if (ret < 0) {
            if (errno == EINTR) {
                continue;
            }
            return false;
        }
        if (ret == 0) {
            elapsed_ms += 10;
            continue;
        }

        if ((pfd.revents & POLLIN) != 0) {
            char buf[256] = {};
            ssize_t n = read(fd, buf, sizeof(buf));
            if (n > 0) {
                output->append(buf, static_cast<size_t>(n));
                if (has_marker_and_prompt()) {
                    return true;
                }
                continue;
            }
            if (n < 0 && errno == EINTR) {
                continue;
            }
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                continue;
            }
            return false;
        }

        if ((pfd.revents & (POLLERR | POLLHUP)) != 0) {
            return has_marker_and_prompt();
        }
    }
    return false;
}

bool WaitUntilAtomic(const std::atomic<int>& value, int expected_mask, int timeout_ms) {
    for (int elapsed_ms = 0; elapsed_ms < timeout_ms; elapsed_ms += 10) {
        if ((value.load(std::memory_order_acquire) & expected_mask) == expected_mask) {
            return true;
        }
        usleep(10 * 1000);
    }
    return false;
}

bool OutputLooksLikeShellPrompt(const std::string& output) {
    return output.find("# ") != std::string::npos || output.find("$ ") != std::string::npos;
}

void ExecUnameProgram() {
    execl("/bin/uname", "uname", "-a", nullptr);
    execl("/usr/bin/uname", "uname", "-a", nullptr);
    execl("/bin/busybox", "busybox", "uname", "-a", nullptr);
    _exit(127);
}

void ExecLsProgram() {
    execl("/bin/ls", "ls", "/", nullptr);
    execl("/usr/bin/ls", "ls", "/", nullptr);
    execl("/bin/busybox", "busybox", "ls", "/", nullptr);
    _exit(127);
}

std::string CollectFdUntilChildExit(int fd, pid_t child, int timeout_ms, int* status) {
    std::string output;
    auto now_ms = []() -> long {
        struct timespec now = {};
        if (clock_gettime(CLOCK_MONOTONIC, &now) < 0) {
            return -1;
        }
        return static_cast<long>(now.tv_sec) * 1000 + now.tv_nsec / 1000000;
    };
    const long start = now_ms();
    bool failed = start < 0;
    bool output_closed = false;
    auto remaining_ms = [&]() -> long {
        const long now = now_ms();
        if (start < 0 || now < 0) {
            ADD_FAILURE() << "clock_gettime failed while collecting child output";
            failed = true;
            return 0;
        }
        return timeout_ms - (now - start);
    };
    // A drained pipe/PTY can close before its child becomes waitable. Stop
    // polling that persistent HUP, but continue bounded waits for process exit.
    auto drain_output = [&]() {
        while (!output_closed && remaining_ms() > 0) {
            std::array<char, 256> buf = {};
            ssize_t n = read(fd, buf.data(), buf.size());
            if (n > 0) {
                output.append(buf.data(), static_cast<size_t>(n));
                continue;
            }
            if (n == 0 || (n < 0 && errno == EIO)) {
                output_closed = true; // Linux PTY masters return EIO after hangup.
            } else if (errno == EINTR) {
                continue;
            } else if (errno != EAGAIN && errno != EWOULDBLOCK) {
                ADD_FAILURE() << "read failed while collecting child output: errno=" << errno;
                failed = true;
            }
            break;
        }
    };
    while (!failed) {
        const long remaining = remaining_ms();
        if (remaining <= 0) {
            break;
        }
        struct pollfd pfd = {
            .fd = output_closed ? -1 : fd,
            .events = POLLIN | POLLERR | POLLHUP,
            .revents = 0,
        };
        struct timespec ts = {
            .tv_sec = 0,
            .tv_nsec = (remaining < 10 ? remaining : 10) * 1000 * 1000,
        };
        sigset_t empty;
        sigemptyset(&empty);
        int pret = ppoll(&pfd, 1, &ts, &empty);
        if (pret < 0) {
            if (errno == EINTR) {
                continue;
            }
            ADD_FAILURE() << "ppoll failed while collecting child output: errno=" << errno << " ("
                          << strerror(errno) << ")";
            break;
        }

        if (pret > 0 && (pfd.revents & (POLLIN | POLLERR | POLLHUP)) != 0) {
            drain_output();
        }

        pid_t wait_ret = waitpid(child, status, WNOHANG);
        if (wait_ret == child) {
            drain_output();
            return output;
        }
        if (wait_ret < 0 && errno != EINTR) {
            ADD_FAILURE() << "waitpid failed while collecting child output: errno=" << errno << " ("
                          << strerror(errno) << ")";
            break;
        }
    }

    kill(child, SIGKILL);
    while (waitpid(child, status, 0) < 0 && errno == EINTR) {}
    ADD_FAILURE() << "child did not exit within " << timeout_ms << " ms, captured: " << output;
    return output;
}

std::string ReadProcPrintk() {
    UniqueFd fd(open("/proc/sys/kernel/printk", O_RDONLY));
    if (fd.get() < 0) {
        ADD_FAILURE() << "open /proc/sys/kernel/printk failed: errno=" << errno << " ("
                      << strerror(errno) << ")";
        return {};
    }

    std::array<char, 64> buf = {};
    ssize_t n = read(fd.get(), buf.data(), buf.size() - 1);
    if (n < 0) {
        ADD_FAILURE() << "read /proc/sys/kernel/printk failed: errno=" << errno << " ("
                      << strerror(errno) << ")";
        return {};
    }
    return std::string(buf.data(), static_cast<size_t>(n));
}

void ExpectZeroLengthReadReturnsZero(int fd, const char* name) {
    errno = 0;
    EXPECT_EQ(0, read(fd, nullptr, 0))
        << name << " zero-length read should match Linux semantics, errno=" << errno << " ("
        << strerror(errno) << ")";
}

void ExpectZeroLengthWriteReturnsZero(int fd, const char* name) {
    errno = 0;
    EXPECT_EQ(0, write(fd, nullptr, 0))
        << name << " zero-length write should match Linux semantics, errno=" << errno << " ("
        << strerror(errno) << ")";
}

void WriteProcPrintk(const char* value) {
    UniqueFd fd(open("/proc/sys/kernel/printk", O_WRONLY));
    ASSERT_GE(fd.get(), 0) << "open /proc/sys/kernel/printk for write failed: errno=" << errno
                           << " (" << strerror(errno) << ")";
    ASSERT_EQ(static_cast<ssize_t>(strlen(value)), write(fd.get(), value, strlen(value)))
        << "write /proc/sys/kernel/printk failed: errno=" << errno << " (" << strerror(errno)
        << ")";
}

void BindSlaveAsControllingTty(int slave_fd) {
    if (setsid() < 0) {
        _exit(120);
    }
    if (ioctl(slave_fd, TIOCSCTTY, 0) != 0) {
        _exit(121);
    }
    if (tcgetpgrp(slave_fd) != getpgrp()) {
        _exit(122);
    }

    dup2(slave_fd, STDIN_FILENO);
    dup2(slave_fd, STDOUT_FILENO);
    dup2(slave_fd, STDERR_FILENO);
    if (slave_fd > STDERR_FILENO) {
        close(slave_fd);
    }
}

void ExecDefaultShellOnSlave(int slave_fd) {
    BindSlaveAsControllingTty(slave_fd);

    execl("/bin/sh", "sh", nullptr);
    execl("/usr/bin/sh", "sh", nullptr);
    execl("/bin/busybox", "busybox", "sh", nullptr);
    _exit(127);
}

void ExecBusyBoxShellOnSlave(int slave_fd) {
    BindSlaveAsControllingTty(slave_fd);

    execl("/bin/busybox", "busybox", "sh", nullptr);
    _exit(127);
}

void ExecUnameOnSlave(int slave_fd) {
    BindSlaveAsControllingTty(slave_fd);
    ExecUnameProgram();
}

void RunShellCommandSequence(void (*exec_shell)(int), const char* shell_name) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNonblock(pair.master.get());

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        pair.master.reset();
        exec_shell(pair.slave.get());
    }
    ChildReaper child_guard(child);

    pair.slave.reset();

    std::string output;
    ASSERT_TRUE(WriteAll(pair.master.get(), "ls /\n", strlen("ls /\n")))
        << "write ls failed through " << shell_name << ": errno=" << errno << " ("
        << strerror(errno) << ")";
    ASSERT_TRUE(ReadUntilContains(pair.master.get(), "bin", &output, 3000))
        << "did not observe ls output through " << shell_name << ", captured: " << output;

    ASSERT_TRUE(WriteAll(pair.master.get(), "uname -a\n", strlen("uname -a\n")))
        << "write uname failed through " << shell_name << ": errno=" << errno << " ("
        << strerror(errno) << ")";
    ASSERT_TRUE(ReadUntilContains(pair.master.get(), "Linux", &output, 5000))
        << "did not observe uname output through " << shell_name << ", captured: " << output;

    ASSERT_TRUE(WriteAll(pair.master.get(), "exit\n", strlen("exit\n")))
        << "write exit failed through " << shell_name << ": errno=" << errno << " ("
        << strerror(errno) << ")";

    int status = 0;
    if (!WaitForChild(child, &status)) {
        kill(child, SIGKILL);
        waitpid(child, nullptr, 0);
        child_guard.Disarm();
        FAIL() << shell_name << " did not exit after command sequence, captured: " << output;
    }
    child_guard.Disarm();
    ASSERT_TRUE(WIFEXITED(status) || WIFSIGNALED(status));
}

void RunPromptDrivenShellCommandSequence(void (*exec_shell)(int), const char* shell_name,
                                         bool packet_mode = false) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNonblock(pair.master.get());
    if (packet_mode) {
        EnablePacketMode(pair.master.get());
    }

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        pair.master.reset();
        exec_shell(pair.slave.get());
    }
    ChildReaper child_guard(child);

    pair.slave.reset();

    std::string output;
    ASSERT_TRUE(ReadUntilShellPromptFrom(pair.master.get(), &output, 0, 3000))
        << "did not observe initial prompt through " << shell_name << ", captured: " << output;

    size_t before_first = output.size();
    constexpr char kFirstCommand[] = "x=one; echo CUBE_${x}_OK\n";
    ASSERT_TRUE(WriteAll(pair.master.get(), kFirstCommand, strlen(kFirstCommand)))
        << "write first prompt-driven command failed through " << shell_name
        << ": errno=" << errno << " (" << strerror(errno) << ")";
    ASSERT_TRUE(ReadUntilCommandOutputAndPrompt(pair.master.get(), "CUBE_one_OK", &output,
                                               before_first, 5000))
        << "did not observe first command output and prompt through " << shell_name
        << ", captured: " << output;

    size_t before_second = output.size();
    constexpr char kSecondCommand[] = "x=two; echo CUBE_${x}_OK\n";
    ASSERT_TRUE(WriteAll(pair.master.get(), kSecondCommand, strlen(kSecondCommand)))
        << "write second prompt-driven command failed through " << shell_name
        << ": errno=" << errno << " (" << strerror(errno) << ")";
    ASSERT_TRUE(ReadUntilCommandOutputAndPrompt(pair.master.get(), "CUBE_two_OK", &output,
                                               before_second, 5000))
        << "did not observe second command output and prompt through " << shell_name
        << ", captured: " << output;

    ASSERT_TRUE(WriteAll(pair.master.get(), "exit\n", strlen("exit\n")))
        << "write exit failed through " << shell_name << ": errno=" << errno << " ("
        << strerror(errno) << ")";

    int status = 0;
    if (!WaitForChild(child, &status)) {
        kill(child, SIGKILL);
        waitpid(child, nullptr, 0);
        child_guard.Disarm();
        FAIL() << shell_name << " did not exit after prompt-driven command sequence, captured: "
               << output;
    }
    child_guard.Disarm();
    ASSERT_TRUE(WIFEXITED(status) || WIFSIGNALED(status));
}

void RunRepeatedShellCommandSequence(void (*exec_shell)(int), const char* shell_name) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNonblock(pair.master.get());

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        pair.master.reset();
        exec_shell(pair.slave.get());
    }
    ChildReaper child_guard(child);

    pair.slave.reset();

    std::string output;
    for (int i = 0; i < 4; ++i) {
        size_t before_ls = output.size();
        ASSERT_TRUE(WriteAll(pair.master.get(), "ls /\n", strlen("ls /\n")))
            << "write ls failed through " << shell_name << " iteration " << i
            << ": errno=" << errno << " (" << strerror(errno) << ")";
        ASSERT_TRUE(ReadUntilContainsFrom(pair.master.get(), "bin", &output, before_ls, 3000))
            << "did not observe fresh ls output through " << shell_name << " iteration " << i
            << ", captured: " << output;

        size_t before_uname = output.size();
        ASSERT_TRUE(WriteAll(pair.master.get(), "uname -a\n", strlen("uname -a\n")))
            << "write uname failed through " << shell_name << " iteration " << i
            << ": errno=" << errno << " (" << strerror(errno) << ")";
        ASSERT_TRUE(
            ReadUntilContainsFrom(pair.master.get(), "Linux", &output, before_uname, 5000))
            << "did not observe fresh uname output through " << shell_name << " iteration " << i
            << ", captured: " << output;
    }

    ASSERT_TRUE(WriteAll(pair.master.get(), "exit\n", strlen("exit\n")))
        << "write exit failed through " << shell_name << ": errno=" << errno << " ("
        << strerror(errno) << ")";

    int status = 0;
    if (!WaitForChild(child, &status)) {
        kill(child, SIGKILL);
        waitpid(child, nullptr, 0);
        child_guard.Disarm();
        FAIL() << shell_name << " did not exit after repeated command sequence, captured: "
               << output;
    }
    child_guard.Disarm();
    ASSERT_TRUE(WIFEXITED(status) || WIFSIGNALED(status));
}

enum MockShimStage : int {
    kShimChildForked = 1 << 0,
    kShimStdinForwardStarted = 1 << 1,
    kShimStdinForwardFinished = 1 << 2,
    kShimSawLsOutput = 1 << 3,
    kShimSawUnameOutput = 1 << 4,
    kShimChildExited = 1 << 5,
};

void AppendStage(std::string* out, int stages, int bit, const char* name) {
    if ((stages & bit) == 0) {
        return;
    }
    if (!out->empty()) {
        out->append("|");
    }
    out->append(name);
}

std::string DescribeShimStages(int stages) {
    std::string out;
    AppendStage(&out, stages, kShimChildForked, "child-forked");
    AppendStage(&out, stages, kShimStdinForwardStarted, "stdin-forward-started");
    AppendStage(&out, stages, kShimStdinForwardFinished, "stdin-forward-finished");
    AppendStage(&out, stages, kShimSawLsOutput, "saw-ls-output");
    AppendStage(&out, stages, kShimSawUnameOutput, "saw-uname-output");
    AppendStage(&out, stages, kShimChildExited, "child-exited");
    return out.empty() ? "none" : out;
}

struct MockShimForwarder {
    int source_fd = -1;
    int pty_master_fd = -1;
    std::atomic<int>* stages = nullptr;
};

enum MockShimConcurrentStage : int {
    kConcurrentChildForked = 1 << 0,
    kConcurrentStdinForwardStarted = 1 << 1,
    kConcurrentStdinForwardFinished = 1 << 2,
    kConcurrentStdoutForwardStarted = 1 << 3,
    kConcurrentSawStartMarker = 1 << 4,
    kConcurrentSawLsOutput = 1 << 5,
    kConcurrentSawUnameOutput = 1 << 6,
    kConcurrentSawEndMarker = 1 << 7,
    kConcurrentChildExited = 1 << 8,
    kConcurrentStdoutForwardFinished = 1 << 9,
};

std::string DescribeConcurrentStages(int stages) {
    std::string out;
    AppendStage(&out, stages, kConcurrentChildForked, "child-forked");
    AppendStage(&out, stages, kConcurrentStdinForwardStarted, "stdin-forward-started");
    AppendStage(&out, stages, kConcurrentStdinForwardFinished, "stdin-forward-finished");
    AppendStage(&out, stages, kConcurrentStdoutForwardStarted, "stdout-forward-started");
    AppendStage(&out, stages, kConcurrentSawStartMarker, "saw-start-marker");
    AppendStage(&out, stages, kConcurrentSawLsOutput, "saw-ls-output");
    AppendStage(&out, stages, kConcurrentSawUnameOutput, "saw-uname-output");
    AppendStage(&out, stages, kConcurrentSawEndMarker, "saw-end-marker");
    AppendStage(&out, stages, kConcurrentChildExited, "child-exited");
    AppendStage(&out, stages, kConcurrentStdoutForwardFinished, "stdout-forward-finished");
    return out.empty() ? "none" : out;
}

struct MockShimStdoutForwarder {
    int pty_master_fd = -1;
    int client_stdout_fd = -1;
    std::atomic<int>* stages = nullptr;
    std::atomic<int>* child_exited = nullptr;
};

void* ForwardClientInputToPty(void* arg) {
    auto* forwarder = reinterpret_cast<MockShimForwarder*>(arg);
    forwarder->stages->fetch_or(kShimStdinForwardStarted, std::memory_order_release);

    std::array<char, 128> buf = {};
    for (;;) {
        ssize_t n = read(forwarder->source_fd, buf.data(), buf.size());
        if (n == 0) {
            break;
        }
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return reinterpret_cast<void*>(1);
        }

        if (!WriteAll(forwarder->pty_master_fd, buf.data(), static_cast<size_t>(n))) {
            return reinterpret_cast<void*>(2);
        }
    }

    forwarder->stages->fetch_or(kShimStdinForwardFinished, std::memory_order_release);
    return nullptr;
}

void* ForwardPtyOutputToClient(void* arg) {
    auto* forwarder = reinterpret_cast<MockShimStdoutForwarder*>(arg);
    forwarder->stages->fetch_or(kConcurrentStdoutForwardStarted, std::memory_order_release);

    int idle_after_child_exit = 0;
    std::array<char, 256> buf = {};
    for (;;) {
        struct pollfd pfd = {
            .fd = forwarder->pty_master_fd,
            .events = POLLIN | POLLERR | POLLHUP,
            .revents = 0,
        };
        struct timespec ts = {
            .tv_sec = 0,
            .tv_nsec = 10 * 1000 * 1000,
        };
        sigset_t empty;
        sigemptyset(&empty);
        int ret = ppoll(&pfd, 1, &ts, &empty);
        if (ret < 0) {
            if (errno == EINTR) {
                continue;
            }
            close(forwarder->client_stdout_fd);
            return reinterpret_cast<void*>(1);
        }

        if (ret == 0) {
            if (forwarder->child_exited->load(std::memory_order_acquire) != 0 &&
                ++idle_after_child_exit >= 5) {
                break;
            }
            continue;
        }
        idle_after_child_exit = 0;

        if ((pfd.revents & POLLIN) != 0) {
            for (;;) {
                ssize_t n = read(forwarder->pty_master_fd, buf.data(), buf.size());
                if (n > 0) {
                    if (!WriteAll(forwarder->client_stdout_fd, buf.data(),
                                  static_cast<size_t>(n))) {
                        close(forwarder->client_stdout_fd);
                        return reinterpret_cast<void*>(2);
                    }
                    continue;
                }
                if (n == 0 || (n < 0 && errno == EIO)) {
                    break;
                }
                if (n < 0 && errno == EINTR) {
                    continue;
                }
                if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                    break;
                }
                close(forwarder->client_stdout_fd);
                return reinterpret_cast<void*>(3);
            }
        }

        if ((pfd.revents & (POLLERR | POLLHUP)) != 0) {
            break;
        }
    }

    forwarder->stages->fetch_or(kConcurrentStdoutForwardFinished, std::memory_order_release);
    close(forwarder->client_stdout_fd);
    return nullptr;
}

void* ForwardPtyOutputToClientWithEpollEt(void* arg) {
    auto* forwarder = reinterpret_cast<MockShimStdoutForwarder*>(arg);
    forwarder->stages->fetch_or(kConcurrentStdoutForwardStarted, std::memory_order_release);

    int epfd = epoll_create1(EPOLL_CLOEXEC);
    if (epfd < 0) {
        close(forwarder->client_stdout_fd);
        return reinterpret_cast<void*>(1);
    }
    UniqueFd epoll_fd(epfd);

    struct epoll_event event = {};
    event.events = EPOLLIN | EPOLLERR | EPOLLHUP | EPOLLET;
    event.data.fd = forwarder->pty_master_fd;
    if (epoll_ctl(epoll_fd.get(), EPOLL_CTL_ADD, forwarder->pty_master_fd, &event) != 0) {
        close(forwarder->client_stdout_fd);
        return reinterpret_cast<void*>(2);
    }

    int idle_after_child_exit = 0;
    std::array<char, 256> buf = {};
    for (;;) {
        struct epoll_event ready = {};
        int ret = epoll_wait(epoll_fd.get(), &ready, 1, 10);
        if (ret < 0) {
            if (errno == EINTR) {
                continue;
            }
            close(forwarder->client_stdout_fd);
            return reinterpret_cast<void*>(3);
        }

        if (ret == 0) {
            if (forwarder->child_exited->load(std::memory_order_acquire) != 0 &&
                ++idle_after_child_exit >= 5) {
                break;
            }
            continue;
        }
        idle_after_child_exit = 0;

        if ((ready.events & EPOLLIN) != 0) {
            for (;;) {
                ssize_t n = read(forwarder->pty_master_fd, buf.data(), buf.size());
                if (n > 0) {
                    if (!WriteAll(forwarder->client_stdout_fd, buf.data(),
                                  static_cast<size_t>(n))) {
                        close(forwarder->client_stdout_fd);
                        return reinterpret_cast<void*>(4);
                    }
                    continue;
                }
                if (n == 0 || (n < 0 && errno == EIO)) {
                    break;
                }
                if (n < 0 && errno == EINTR) {
                    continue;
                }
                if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                    break;
                }
                close(forwarder->client_stdout_fd);
                return reinterpret_cast<void*>(5);
            }
        }

        if ((ready.events & (EPOLLERR | EPOLLHUP)) != 0) {
            break;
        }
    }

    forwarder->stages->fetch_or(kConcurrentStdoutForwardFinished, std::memory_order_release);
    close(forwarder->client_stdout_fd);
    return nullptr;
}

void RunCubeShimLikeExecChain(void (*exec_shell)(int), const char* shell_name) {
    // Model the interactive Cube exec path at the kernel ABI boundary:
    // client stdin pipe -> shim forwarder thread -> PTY master -> shell on the
    // controlling PTY slave -> shim stdout polling on the PTY master.
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNonblock(pair.master.get());

    int client_stdin[2] = {-1, -1};
    ASSERT_EQ(0, pipe(client_stdin)) << strerror(errno);
    UniqueFd client_stdin_read(client_stdin[0]);
    UniqueFd client_stdin_write(client_stdin[1]);

    std::atomic<int> stages{0};

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        client_stdin_read.reset();
        client_stdin_write.reset();
        pair.master.reset();
        exec_shell(pair.slave.get());
    }

    stages.fetch_or(kShimChildForked, std::memory_order_release);
    pair.slave.reset();

    MockShimForwarder forwarder = {
        .source_fd = client_stdin_read.get(),
        .pty_master_fd = pair.master.get(),
        .stages = &stages,
    };
    ShimCleanup cleanup(child, &client_stdin_write, &pair.master);

    pthread_t stdin_thread = {};
    int thread_rc = pthread_create(&stdin_thread, nullptr, ForwardClientInputToPty, &forwarder);
    ASSERT_EQ(0, thread_rc) << strerror(errno);
    cleanup.SetStdinThread(stdin_thread);

    ASSERT_TRUE(WaitUntilAtomic(stages, kShimStdinForwardStarted, 1000))
        << "stdin forwarder did not start for " << shell_name;

    constexpr char kCommands[] = "ls /\nuname -a\nexit\n";
    ASSERT_TRUE(WriteAll(client_stdin_write.get(), kCommands, strlen(kCommands)))
        << "client stdin write failed for " << shell_name << ": errno=" << errno << " ("
        << strerror(errno) << ")";
    client_stdin_write.reset();

    std::string output;
    int elapsed_ms = 0;
    while (elapsed_ms < 5000) {
        struct pollfd pfd = {
            .fd = pair.master.get(),
            .events = POLLIN | POLLERR | POLLHUP,
            .revents = 0,
        };
        struct timespec ts = {
            .tv_sec = 0,
            .tv_nsec = 10 * 1000 * 1000,
        };
        sigset_t empty;
        sigemptyset(&empty);
        int ret = ppoll(&pfd, 1, &ts, &empty);
        if (ret < 0) {
            if (errno == EINTR) {
                continue;
            }
            FAIL() << "ppoll failed in mock shim stdout loop for " << shell_name
                   << ": errno=" << errno << " (" << strerror(errno) << ")";
        }
        if (ret == 0) {
            elapsed_ms += 10;
            continue;
        }

        if ((pfd.revents & POLLIN) != 0) {
            std::array<char, 256> buf = {};
            ssize_t n = read(pair.master.get(), buf.data(), buf.size());
            if (n > 0) {
                output.append(buf.data(), static_cast<size_t>(n));
                if (output.find("bin") != std::string::npos) {
                    stages.fetch_or(kShimSawLsOutput, std::memory_order_release);
                }
                if (output.find("Linux") != std::string::npos) {
                    stages.fetch_or(kShimSawUnameOutput, std::memory_order_release);
                    break;
                }
                continue;
            }
            if (n < 0 && (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK)) {
                continue;
            }
        }

        if ((pfd.revents & (POLLERR | POLLHUP)) != 0) {
            break;
        }
    }

    void* thread_result = nullptr;
    cleanup.JoinStdin(&thread_result);
    EXPECT_EQ(nullptr, thread_result) << "stdin forwarder failed for " << shell_name;

    int status = 0;
    if (!WaitForChild(child, &status)) {
        int observed = stages.load(std::memory_order_acquire);
        cleanup.Cleanup();
        FAIL() << "mock shim child did not exit for " << shell_name << ", stages=0x" << std::hex
               << observed << " (" << DescribeShimStages(observed) << "), captured: " << output;
    }
    cleanup.ChildReaped();
    stages.fetch_or(kShimChildExited, std::memory_order_release);

    constexpr int kExpectedStages = kShimChildForked | kShimStdinForwardStarted |
                                    kShimStdinForwardFinished | kShimSawLsOutput |
                                    kShimSawUnameOutput | kShimChildExited;
    int observed = stages.load(std::memory_order_acquire);
    EXPECT_EQ(kExpectedStages, observed)
        << "mock shim chain did not reach all stages for " << shell_name
        << ", stages=0x" << std::hex << observed << " (" << DescribeShimStages(observed) << ")"
        << ", captured output: " << output;
    cleanup.Disarm();
    ASSERT_TRUE(WIFEXITED(status) || WIFSIGNALED(status));
}

void RunCubeShimLikeConcurrentForwarders(void (*exec_shell)(int), const char* shell_name) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNonblock(pair.master.get());

    int client_stdin[2] = {-1, -1};
    ASSERT_EQ(0, pipe(client_stdin)) << strerror(errno);
    UniqueFd client_stdin_read(client_stdin[0]);
    UniqueFd client_stdin_write(client_stdin[1]);

    int client_stdout[2] = {-1, -1};
    ASSERT_EQ(0, pipe(client_stdout)) << strerror(errno);
    UniqueFd client_stdout_read(client_stdout[0]);
    int client_stdout_write = client_stdout[1];
    SetNonblock(client_stdout_read.get());

    std::atomic<int> stages{0};
    std::atomic<int> child_exited{0};

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        client_stdin_read.reset();
        client_stdin_write.reset();
        client_stdout_read.reset();
        close(client_stdout_write);
        pair.master.reset();
        exec_shell(pair.slave.get());
    }

    stages.fetch_or(kConcurrentChildForked, std::memory_order_release);
    pair.slave.reset();

    MockShimForwarder stdin_forwarder = {
        .source_fd = client_stdin_read.get(),
        .pty_master_fd = pair.master.get(),
        .stages = &stages,
    };
    MockShimStdoutForwarder stdout_forwarder = {
        .pty_master_fd = pair.master.get(),
        .client_stdout_fd = client_stdout_write,
        .stages = &stages,
        .child_exited = &child_exited,
    };
    ShimCleanup cleanup(child, &client_stdin_write, &pair.master, &child_exited);

    pthread_t stdin_thread = {};
    int stdin_rc = pthread_create(&stdin_thread, nullptr, ForwardClientInputToPty, &stdin_forwarder);
    ASSERT_EQ(0, stdin_rc) << strerror(errno);
    cleanup.SetStdinThread(stdin_thread);

    pthread_t stdout_thread = {};
    int stdout_rc = pthread_create(&stdout_thread, nullptr, ForwardPtyOutputToClient, &stdout_forwarder);
    ASSERT_EQ(0, stdout_rc) << strerror(errno);
    cleanup.SetStdoutThread(stdout_thread);

    ASSERT_TRUE(WaitUntilAtomic(stages, kShimStdinForwardStarted, 1000))
        << "stdin forwarder did not start for " << shell_name;
    ASSERT_TRUE(WaitUntilAtomic(stages, kConcurrentStdoutForwardStarted, 1000))
        << "stdout forwarder did not start for " << shell_name;

    constexpr char kCommands[] =
        "echo cube-atomic-start\n"
        "ls /\n"
        "uname -a\n"
        "echo cube-atomic-end\n"
        "exit\n";
    ASSERT_TRUE(WriteAll(client_stdin_write.get(), kCommands, strlen(kCommands)))
        << "client stdin write failed for " << shell_name << ": errno=" << errno << " ("
        << strerror(errno) << ")";
    client_stdin_write.reset();

    std::string output;
    ASSERT_TRUE(ReadUntilContainsFrom(client_stdout_read.get(), "cube-atomic-start", &output,
                                      0, 3000))
        << "did not observe start marker for " << shell_name << ", captured: " << output;
    stages.fetch_or(kConcurrentSawStartMarker, std::memory_order_release);

    ASSERT_TRUE(ReadUntilContainsFrom(client_stdout_read.get(), "bin", &output, 0, 3000))
        << "did not observe ls output for " << shell_name << ", captured: " << output;
    stages.fetch_or(kConcurrentSawLsOutput, std::memory_order_release);

    ASSERT_TRUE(ReadUntilContainsFrom(client_stdout_read.get(), "Linux", &output, 0, 5000))
        << "did not observe uname output for " << shell_name << ", captured: " << output;
    stages.fetch_or(kConcurrentSawUnameOutput, std::memory_order_release);

    ASSERT_TRUE(ReadUntilContainsFrom(client_stdout_read.get(), "cube-atomic-end", &output,
                                      0, 3000))
        << "did not observe end marker for " << shell_name << ", captured: " << output;
    stages.fetch_or(kConcurrentSawEndMarker, std::memory_order_release);

    void* stdin_result = nullptr;
    cleanup.JoinStdin(&stdin_result);
    EXPECT_EQ(nullptr, stdin_result) << "stdin forwarder failed for " << shell_name;

    int status = 0;
    if (!WaitForChild(child, &status)) {
        int observed = stages.load(std::memory_order_acquire);
        cleanup.Cleanup();
        FAIL() << "child did not exit for " << shell_name << ", stages=0x" << std::hex
               << observed << " (" << DescribeConcurrentStages(observed)
               << "), captured: " << output;
    }
    cleanup.ChildReaped();
    stages.fetch_or(kConcurrentChildExited, std::memory_order_release);
    child_exited.store(1, std::memory_order_release);

    void* stdout_result = nullptr;
    cleanup.JoinStdout(&stdout_result);
    EXPECT_EQ(nullptr, stdout_result) << "stdout forwarder failed for " << shell_name;

    constexpr int kExpectedStages =
        kConcurrentChildForked | kConcurrentStdinForwardStarted |
        kConcurrentStdinForwardFinished | kConcurrentStdoutForwardStarted |
        kConcurrentSawStartMarker | kConcurrentSawLsOutput | kConcurrentSawUnameOutput |
        kConcurrentSawEndMarker | kConcurrentChildExited | kConcurrentStdoutForwardFinished;
    int observed = stages.load(std::memory_order_acquire);
    EXPECT_EQ(kExpectedStages, observed)
        << "concurrent shim chain did not reach all stages for " << shell_name
        << ", stages=0x" << std::hex << observed << " ("
        << DescribeConcurrentStages(observed) << ")"
        << ", captured output: " << output;
    cleanup.Disarm();
    ASSERT_TRUE(WIFEXITED(status) || WIFSIGNALED(status));
}

void RunCubeShimLikeByteStreamInput(void (*exec_shell)(int), const char* shell_name) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNonblock(pair.master.get());

    int client_stdin[2] = {-1, -1};
    ASSERT_EQ(0, pipe(client_stdin)) << strerror(errno);
    UniqueFd client_stdin_read(client_stdin[0]);
    UniqueFd client_stdin_write(client_stdin[1]);

    int client_stdout[2] = {-1, -1};
    ASSERT_EQ(0, pipe(client_stdout)) << strerror(errno);
    UniqueFd client_stdout_read(client_stdout[0]);
    int client_stdout_write = client_stdout[1];
    SetNonblock(client_stdout_read.get());

    std::atomic<int> stages{0};
    std::atomic<int> child_exited{0};

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        client_stdin_read.reset();
        client_stdin_write.reset();
        client_stdout_read.reset();
        close(client_stdout_write);
        pair.master.reset();
        exec_shell(pair.slave.get());
    }

    stages.fetch_or(kConcurrentChildForked, std::memory_order_release);
    pair.slave.reset();

    MockShimForwarder stdin_forwarder = {
        .source_fd = client_stdin_read.get(),
        .pty_master_fd = pair.master.get(),
        .stages = &stages,
    };
    MockShimStdoutForwarder stdout_forwarder = {
        .pty_master_fd = pair.master.get(),
        .client_stdout_fd = client_stdout_write,
        .stages = &stages,
        .child_exited = &child_exited,
    };
    ShimCleanup cleanup(child, &client_stdin_write, &pair.master, &child_exited);

    pthread_t stdin_thread = {};
    int stdin_rc = pthread_create(&stdin_thread, nullptr, ForwardClientInputToPty, &stdin_forwarder);
    ASSERT_EQ(0, stdin_rc) << strerror(errno);
    cleanup.SetStdinThread(stdin_thread);

    pthread_t stdout_thread = {};
    int stdout_rc = pthread_create(&stdout_thread, nullptr, ForwardPtyOutputToClient, &stdout_forwarder);
    ASSERT_EQ(0, stdout_rc) << strerror(errno);
    cleanup.SetStdoutThread(stdout_thread);

    ASSERT_TRUE(WaitUntilAtomic(stages, kShimStdinForwardStarted, 1000))
        << "stdin forwarder did not start for " << shell_name;
    ASSERT_TRUE(WaitUntilAtomic(stages, kConcurrentStdoutForwardStarted, 1000))
        << "stdout forwarder did not start for " << shell_name;

    constexpr char kCommands[] =
        "echo cube-byte-start\n"
        "echo cube-byte-done\n"
        "exit\n";
    for (size_t i = 0; i < sizeof(kCommands) - 1; ++i) {
        ASSERT_TRUE(WriteAll(client_stdin_write.get(), &kCommands[i], 1))
            << "client byte write failed for " << shell_name << " at byte " << i
            << ": errno=" << errno << " (" << strerror(errno) << ")";
        usleep(1000);
    }
    client_stdin_write.reset();

    std::string output;
    ASSERT_TRUE(ReadUntilContainsFrom(client_stdout_read.get(), "cube-byte-start", &output,
                                      0, 5000))
        << "did not observe byte-stream start marker for " << shell_name
        << ", captured: " << output;
    ASSERT_TRUE(ReadUntilContainsFrom(client_stdout_read.get(), "cube-byte-done", &output,
                                      0, 5000))
        << "did not observe byte-stream done marker for " << shell_name
        << ", captured: " << output;

    void* stdin_result = nullptr;
    cleanup.JoinStdin(&stdin_result);
    EXPECT_EQ(nullptr, stdin_result) << "stdin forwarder failed for " << shell_name;

    int status = 0;
    if (!WaitForChild(child, &status)) {
        int observed = stages.load(std::memory_order_acquire);
        cleanup.Cleanup();
        FAIL() << "byte-stream child did not exit for " << shell_name << ", stages=0x"
               << std::hex << observed << " (" << DescribeConcurrentStages(observed)
               << "), captured: " << output;
    }
    cleanup.ChildReaped();
    child_exited.store(1, std::memory_order_release);

    void* stdout_result = nullptr;
    cleanup.JoinStdout(&stdout_result);
    EXPECT_EQ(nullptr, stdout_result) << "stdout forwarder failed for " << shell_name;
    cleanup.Disarm();
    ASSERT_TRUE(WIFEXITED(status) || WIFSIGNALED(status));
}

void RunCubeShimLikePromptDrivenEpollEt(void (*exec_shell)(int), const char* shell_name) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNonblock(pair.master.get());

    int client_stdin[2] = {-1, -1};
    ASSERT_EQ(0, pipe(client_stdin)) << strerror(errno);
    UniqueFd client_stdin_read(client_stdin[0]);
    UniqueFd client_stdin_write(client_stdin[1]);

    int client_stdout[2] = {-1, -1};
    ASSERT_EQ(0, pipe(client_stdout)) << strerror(errno);
    UniqueFd client_stdout_read(client_stdout[0]);
    int client_stdout_write = client_stdout[1];
    SetNonblock(client_stdout_read.get());

    std::atomic<int> stages{0};
    std::atomic<int> child_exited{0};

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        client_stdin_read.reset();
        client_stdin_write.reset();
        client_stdout_read.reset();
        close(client_stdout_write);
        pair.master.reset();
        exec_shell(pair.slave.get());
    }

    stages.fetch_or(kConcurrentChildForked, std::memory_order_release);
    pair.slave.reset();

    MockShimForwarder stdin_forwarder = {
        .source_fd = client_stdin_read.get(),
        .pty_master_fd = pair.master.get(),
        .stages = &stages,
    };
    MockShimStdoutForwarder stdout_forwarder = {
        .pty_master_fd = pair.master.get(),
        .client_stdout_fd = client_stdout_write,
        .stages = &stages,
        .child_exited = &child_exited,
    };
    ShimCleanup cleanup(child, &client_stdin_write, &pair.master, &child_exited);

    pthread_t stdin_thread = {};
    int stdin_rc = pthread_create(&stdin_thread, nullptr, ForwardClientInputToPty, &stdin_forwarder);
    ASSERT_EQ(0, stdin_rc) << strerror(errno);
    cleanup.SetStdinThread(stdin_thread);

    pthread_t stdout_thread = {};
    int stdout_rc =
        pthread_create(&stdout_thread, nullptr, ForwardPtyOutputToClientWithEpollEt,
                       &stdout_forwarder);
    ASSERT_EQ(0, stdout_rc) << strerror(errno);
    cleanup.SetStdoutThread(stdout_thread);

    ASSERT_TRUE(WaitUntilAtomic(stages, kShimStdinForwardStarted, 1000))
        << "stdin forwarder did not start for " << shell_name;
    ASSERT_TRUE(WaitUntilAtomic(stages, kConcurrentStdoutForwardStarted, 1000))
        << "epoll stdout forwarder did not start for " << shell_name;

    std::string output;
    ASSERT_TRUE(ReadUntilShellPromptFrom(client_stdout_read.get(), &output, 0, 5000))
        << "initial prompt not captured for " << shell_name << ", captured: " << output;

    size_t after_initial_prompt = output.size();
    ASSERT_TRUE(WriteAll(client_stdin_write.get(), "echo one\n", strlen("echo one\n")))
        << "first prompt-driven write failed for " << shell_name << ": errno=" << errno << " ("
        << strerror(errno) << ")";
    ASSERT_TRUE(ReadUntilCommandOutputAndPrompt(client_stdout_read.get(), "one", &output,
                                                after_initial_prompt, 5000))
        << "first command did not reach shell through epoll forwarder for " << shell_name
        << ", captured: " << output;
    stages.fetch_or(kConcurrentSawStartMarker, std::memory_order_release);

    size_t after_first_prompt = output.size();
    ASSERT_TRUE(WriteAll(client_stdin_write.get(), "echo two\n", strlen("echo two\n")))
        << "second prompt-driven write failed for " << shell_name << ": errno=" << errno << " ("
        << strerror(errno) << ")";
    ASSERT_TRUE(ReadUntilCommandOutputAndPrompt(client_stdout_read.get(), "two", &output,
                                                after_first_prompt, 5000))
        << "second command did not reach shell through epoll forwarder for " << shell_name
        << ", captured: " << output;
    stages.fetch_or(kConcurrentSawEndMarker, std::memory_order_release);

    ASSERT_TRUE(WriteAll(client_stdin_write.get(), "exit\n", strlen("exit\n")))
        << "exit write failed for " << shell_name << ": errno=" << errno << " (" << strerror(errno)
        << ")";
    client_stdin_write.reset();

    void* stdin_result = nullptr;
    cleanup.JoinStdin(&stdin_result);
    EXPECT_EQ(nullptr, stdin_result) << "stdin forwarder failed for " << shell_name;

    int status = 0;
    if (!WaitForChild(child, &status)) {
        int observed = stages.load(std::memory_order_acquire);
        cleanup.Cleanup();
        FAIL() << "prompt-driven epoll child did not exit for " << shell_name << ", stages=0x"
               << std::hex << observed << " (" << DescribeConcurrentStages(observed)
               << "), captured: " << output;
    }
    cleanup.ChildReaped();
    stages.fetch_or(kConcurrentChildExited, std::memory_order_release);
    child_exited.store(1, std::memory_order_release);

    void* stdout_result = nullptr;
    cleanup.JoinStdout(&stdout_result);
    EXPECT_EQ(nullptr, stdout_result) << "epoll stdout forwarder failed for " << shell_name;
    cleanup.Disarm();
    ASSERT_TRUE(WIFEXITED(status) || WIFSIGNALED(status));
}

int RunVforkExecLsAndReport(int report_fd) {
    int stdout_pipe[2] = {-1, -1};
    if (pipe(stdout_pipe) != 0) {
        return 10;
    }

    pid_t child = vfork();
    if (child == 0) {
        close(stdout_pipe[0]);
        dup2(stdout_pipe[1], STDOUT_FILENO);
        dup2(stdout_pipe[1], STDERR_FILENO);
        if (stdout_pipe[1] > STDERR_FILENO) {
            close(stdout_pipe[1]);
        }
        ExecLsProgram();
    }
    if (child < 0) {
        return 11;
    }

    close(stdout_pipe[1]);

    std::string output;
    std::array<char, 256> buf = {};
    for (;;) {
        ssize_t n = read(stdout_pipe[0], buf.data(), buf.size());
        if (n > 0) {
            output.append(buf.data(), static_cast<size_t>(n));
            continue;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
        break;
    }
    close(stdout_pipe[0]);

    int status = 0;
    if (waitpid(child, &status, 0) != child) {
        return 12;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        return 13;
    }
    if (output.find("bin") == std::string::npos) {
        return 14;
    }
    char ok = '1';
    if (write(report_fd, &ok, 1) != 1) {
        return 15;
    }
    return 0;
}

int RunPidNamespaceInteractiveShellAndReport(int report_fd) {
    int master = -1;
    int slave = -1;
    if (openpty(&master, &slave, nullptr, nullptr, nullptr) != 0) {
        WriteReport(report_fd, "openpty failed");
        return 30;
    }
    if (!SetNonblockNoAssert(master)) {
        WriteReport(report_fd, "set nonblock failed");
        close(master);
        close(slave);
        return 31;
    }

    pid_t shell = fork();
    if (shell == 0) {
        close(master);
        ExecDefaultShellOnSlave(slave);
    }
    if (shell < 0) {
        WriteReport(report_fd, "fork shell failed");
        close(master);
        close(slave);
        return 32;
    }

    close(slave);

    std::string output;
    ReadUntilContains(master, " ", &output, 1000);

    constexpr char kCommands[] =
        "echo cube-pidns-start\n"
        "ls /\n"
        "uname -a\n"
        "echo cube-pidns-end\n"
        "exit\n";
    if (!WriteAll(master, kCommands, strlen(kCommands))) {
        WriteReport(report_fd, "write commands failed: " + std::to_string(errno));
        kill(shell, SIGKILL);
        waitpid(shell, nullptr, 0);
        close(master);
        return 33;
    }

    if (!ReadUntilContains(master, "cube-pidns-start", &output, 3000)) {
        WriteReport(report_fd, "missing start marker: " + output);
        kill(shell, SIGKILL);
        waitpid(shell, nullptr, 0);
        close(master);
        return 34;
    }
    if (!ReadUntilContains(master, "bin", &output, 3000)) {
        WriteReport(report_fd, "missing ls output: " + output);
        kill(shell, SIGKILL);
        waitpid(shell, nullptr, 0);
        close(master);
        return 35;
    }
    if (!ReadUntilContains(master, "Linux", &output, 5000)) {
        WriteReport(report_fd, "missing uname output: " + output);
        kill(shell, SIGKILL);
        waitpid(shell, nullptr, 0);
        close(master);
        return 36;
    }
    if (!ReadUntilContains(master, "cube-pidns-end", &output, 3000)) {
        WriteReport(report_fd, "missing end marker: " + output);
        kill(shell, SIGKILL);
        waitpid(shell, nullptr, 0);
        close(master);
        return 37;
    }

    int status = 0;
    if (!WaitForChild(shell, &status)) {
        WriteReport(report_fd, "shell did not exit: " + output);
        kill(shell, SIGKILL);
        waitpid(shell, nullptr, 0);
        close(master);
        return 38;
    }
    close(master);

    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        WriteReport(report_fd,
                    "shell bad status: " + std::to_string(status) + " output: " + output);
        return 39;
    }

    if (!WriteReport(report_fd, "OK")) {
        return 44;
    }
    return 0;
}

void ExpectVforkExecLsCompletesInChildPidNamespace() {
    int report_pipe[2] = {-1, -1};
    ASSERT_EQ(0, pipe(report_pipe)) << strerror(errno);
    UniqueFd report_read(report_pipe[0]);
    UniqueFd report_write(report_pipe[1]);
    SetNonblock(report_read.get());

    pid_t outer = fork();
    ASSERT_GE(outer, 0) << strerror(errno);
    if (outer == 0) {
        report_read.reset();
        if (unshare(CLONE_NEWPID) != 0) {
            _exit(errno == ENOSYS || errno == EINVAL ? 77 : 20);
        }

        pid_t init = fork();
        if (init == 0) {
            int rc = RunVforkExecLsAndReport(report_write.get());
            _exit(rc);
        }
        if (init < 0) {
            _exit(21);
        }

        int status = 0;
        if (waitpid(init, &status, 0) != init) {
            _exit(22);
        }
        if (!WIFEXITED(status)) {
            _exit(23);
        }
        _exit(WEXITSTATUS(status));
    }
    ChildReaper outer_guard(outer);

    report_write.reset();

    std::string report;
    int status = 0;
    bool exited = false;
    for (int elapsed_ms = 0; elapsed_ms < 5000; elapsed_ms += 10) {
        ASSERT_TRUE(DrainAvailableReport(report_read.get(), &report)) << strerror(errno);
        pid_t ret = waitpid(outer, &status, WNOHANG);
        if (ret == outer) {
            exited = true;
            break;
        }
        ASSERT_FALSE(ret < 0 && errno != EINTR) << strerror(errno);
        usleep(10 * 1000);
    }

    if (!exited) {
        KillAndReap(outer);
        outer_guard.Disarm();
        FAIL() << "vfork+exec /bin/ls did not finish inside a child PID namespace";
    }
    outer_guard.Disarm();
    ASSERT_TRUE(DrainAvailableReport(report_read.get(), &report)) << strerror(errno);
    ASSERT_TRUE(WIFEXITED(status)) << "outer status=" << status;
    if (WEXITSTATUS(status) == 77) {
        GTEST_SKIP() << "CLONE_NEWPID is not available";
    }
    ASSERT_EQ(0, WEXITSTATUS(status)) << "outer exit status=" << WEXITSTATUS(status);
    EXPECT_EQ("1", report);
}

void ExpectInteractiveShellCommandsCompleteInChildPidNamespace() {
    int report_pipe[2] = {-1, -1};
    ASSERT_EQ(0, pipe(report_pipe)) << strerror(errno);
    UniqueFd report_read(report_pipe[0]);
    UniqueFd report_write(report_pipe[1]);
    SetNonblock(report_read.get());

    pid_t outer = fork();
    ASSERT_GE(outer, 0) << strerror(errno);
    if (outer == 0) {
        report_read.reset();
        if (unshare(CLONE_NEWPID) != 0) {
            _exit(errno == ENOSYS || errno == EINVAL ? 77 : 40);
        }

        pid_t init = fork();
        if (init == 0) {
            int rc = RunPidNamespaceInteractiveShellAndReport(report_write.get());
            _exit(rc);
        }
        if (init < 0) {
            _exit(41);
        }

        int status = 0;
        if (waitpid(init, &status, 0) != init) {
            _exit(42);
        }
        if (!WIFEXITED(status)) {
            _exit(43);
        }
        _exit(WEXITSTATUS(status));
    }
    ChildReaper outer_guard(outer);

    report_write.reset();

    std::string report;
    int status = 0;
    bool exited = false;
    for (int elapsed_ms = 0; elapsed_ms < 10000; elapsed_ms += 10) {
        ASSERT_TRUE(DrainAvailableReport(report_read.get(), &report)) << strerror(errno);

        pid_t ret = waitpid(outer, &status, WNOHANG);
        if (ret == outer) {
            exited = true;
            break;
        }
        ASSERT_FALSE(ret < 0 && errno != EINTR) << strerror(errno);
        usleep(10 * 1000);
    }

    if (!exited) {
        KillAndReap(outer);
        outer_guard.Disarm();
        FAIL() << "interactive shell commands did not finish inside a child PID namespace, "
                  "captured report: "
               << report;
    }
    outer_guard.Disarm();
    ASSERT_TRUE(DrainAvailableReport(report_read.get(), &report)) << strerror(errno);
    ASSERT_TRUE(WIFEXITED(status)) << "outer status=" << status << ", report: " << report;
    if (WEXITSTATUS(status) == 77) {
        GTEST_SKIP() << "CLONE_NEWPID is not available";
    }
    ASSERT_EQ(0, WEXITSTATUS(status))
        << "outer exit status=" << WEXITSTATUS(status) << ", report: " << report;
    EXPECT_EQ("OK", report);
}

TEST(CubeSandboxPtyExecChain, ResizeNotifiesTheForegroundWithCurrentWindowSize) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);

    struct ResizeEvent {
        int code;
        struct winsize size;
    };
    int report[2];
    ASSERT_EQ(0, pipe(report));
    UniqueFd reader(report[0]);
    UniqueFd writer(report[1]);

    pid_t foreground = fork();
    ASSERT_GE(foreground, 0) << strerror(errno);
    if (foreground == 0) {
        reader.reset();
        pair.master.reset();
        BindSlaveAsControllingTty(pair.slave.get());
        sigset_t mask;
        sigemptyset(&mask);
        sigaddset(&mask, SIGWINCH);
        if (sigprocmask(SIG_BLOCK, &mask, nullptr) != 0 ||
            !WriteAll(writer.get(), "R", 1)) {
            _exit(123);
        }
        for (;;) {
            siginfo_t info = {};
            ResizeEvent event = {};
            if (sigwaitinfo(&mask, &info) != SIGWINCH ||
                ioctl(STDIN_FILENO, TIOCGWINSZ, &event.size) != 0) {
                _exit(124);
            }
            event.code = info.si_code;
            if (!WriteAll(writer.get(), reinterpret_cast<const char*>(&event), sizeof(event))) {
                _exit(125);
            }
        }
    }
    ChildReaper foreground_guard(foreground);
    writer.reset();
    struct pollfd ready = {reader.get(), POLLIN, 0};
    ASSERT_EQ(1, poll(&ready, 1, 3000));
    char marker = 0;
    ASSERT_EQ(1, read(reader.get(), &marker, 1));
    ASSERT_EQ('R', marker);

    auto expect_size = [](const struct winsize& expected, const struct winsize& current) {
        EXPECT_EQ(expected.ws_row, current.ws_row);
        EXPECT_EQ(expected.ws_col, current.ws_col);
        EXPECT_EQ(expected.ws_xpixel, current.ws_xpixel);
        EXPECT_EQ(expected.ws_ypixel, current.ws_ypixel);
    };
    auto expect_resize = [&](const struct winsize& expected) {
        ASSERT_EQ(1, poll(&ready, 1, 3000)) << "No SIGWINCH received";
        ResizeEvent event = {};
        ASSERT_EQ(static_cast<ssize_t>(sizeof(event)), read(reader.get(), &event, sizeof(event)));
        EXPECT_EQ(SI_KERNEL, event.code);
        expect_size(expected, event.size);
        for (int fd : {pair.master.get(), pair.slave.get()}) {
            struct winsize current = {};
            ASSERT_EQ(0, ioctl(fd, TIOCGWINSZ, &current));
            expect_size(expected, current);
        }
    };

    struct winsize size = {37, 91, 0, 0};
    ASSERT_EQ(0, ioctl(pair.master.get(), TIOCSWINSZ, &size));
    ASSERT_NO_FATAL_FAILURE(expect_resize(size));
    ASSERT_EQ(0, ioctl(pair.slave.get(), TIOCSWINSZ, &size));
    ASSERT_EQ(0, poll(&ready, 1, 100)) << "Unchanged size triggered SIGWINCH";
    size.ws_xpixel = 640;
    ASSERT_EQ(0, ioctl(pair.slave.get(), TIOCSWINSZ, &size));
    ASSERT_NO_FATAL_FAILURE(expect_resize(size));

    if (geteuid() == 0) {
        size.ws_ypixel = 480;
        pid_t resizer = fork();
        ASSERT_GE(resizer, 0) << strerror(errno);
        if (resizer == 0) {
            if (setuid(65534) != 0 || kill(-foreground, SIGWINCH) != -1 || errno != EPERM) {
                _exit(126);
            }
            _exit(ioctl(pair.master.get(), TIOCSWINSZ, &size) == 0 ? 0 : 127);
        }
        ChildReaper resizer_guard(resizer);
        int status = 0;
        ASSERT_TRUE(WaitForChild(resizer, &status));
        resizer_guard.Disarm();
        ASSERT_TRUE(WIFEXITED(status)) << status;
        ASSERT_EQ(0, WEXITSTATUS(status));
        ASSERT_NO_FATAL_FAILURE(expect_resize(size));
    }
}

TEST(CubeSandboxPtyExecChain, BlockingPtyMasterReadDoesNotBlockConcurrentWrite) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);

    pid_t shell = fork();
    ASSERT_GE(shell, 0) << strerror(errno);
    if (shell == 0) {
        pair.master.reset();
        ExecDefaultShellOnSlave(pair.slave.get());
    }
    ChildReaper shell_guard(shell);

    pair.slave.reset();

    int captured_pipe[2] = {-1, -1};
    ASSERT_EQ(0, pipe(captured_pipe)) << strerror(errno);
    UniqueFd captured_read(captured_pipe[0]);
    UniqueFd captured_write(captured_pipe[1]);
    SetNonblock(captured_read.get());

    pid_t reader = fork();
    ASSERT_GE(reader, 0) << strerror(errno);
    if (reader == 0) {
        captured_read.reset();

        std::array<char, 256> buf = {};
        for (;;) {
            ssize_t n = read(pair.master.get(), buf.data(), buf.size());
            if (n > 0) {
                if (!WriteAll(captured_write.get(), buf.data(), static_cast<size_t>(n))) {
                    _exit(2);
                }
                continue;
            }
            if (n < 0 && errno == EINTR) {
                continue;
            }
            _exit(n == 0 ? 0 : 1);
        }
    }
    ChildReaper reader_guard(reader);

    captured_write.reset();

    std::string output;
    ASSERT_TRUE(ReadUntilContainsFrom(captured_read.get(), " ", &output, 0, 3000))
        << "reader did not capture any shell output";
    ASSERT_TRUE(OutputLooksLikeShellPrompt(output)) << "initial prompt not captured: " << output;

    constexpr char kEchoCommand[] = "echo cube-blocking-read-ok\n";
    ASSERT_TRUE(WriteAll(pair.master.get(), kEchoCommand, strlen(kEchoCommand)))
        << "write to PTY master failed while reader is blocked: errno=" << errno << " ("
        << strerror(errno) << ")";

    const size_t after_prompt = output.size();
    ASSERT_TRUE(ReadUntilContainsFrom(captured_read.get(), "cube-blocking-read-ok", &output,
                                      after_prompt, 5000))
        << "blocking reader did not observe command output after concurrent write, captured: "
        << output;

    ASSERT_TRUE(WriteAll(pair.master.get(), "exit\n", strlen("exit\n")))
        << "write exit failed: errno=" << errno << " (" << strerror(errno) << ")";

    int shell_status = 0;
    if (!WaitForChild(shell, &shell_status)) {
        shell_guard.Cleanup();
        reader_guard.Cleanup();
        FAIL() << "shell did not exit after blocking-read test, captured: " << output;
    }
    shell_guard.Disarm();

    pair.master.reset();

    int reader_status = 0;
    if (!WaitForChild(reader, &reader_status)) {
        reader_guard.Cleanup();
        FAIL() << "PTY master reader did not exit after shell close, captured: " << output;
    }
    reader_guard.Disarm();

    ASSERT_TRUE(WIFEXITED(shell_status) || WIFSIGNALED(shell_status));
    ASSERT_TRUE(WIFEXITED(reader_status) || WIFSIGNALED(reader_status));
}

TEST(CubeSandboxPtyExecChain, VforkExecLsCompletesInChildPidNamespace) {
    ExpectVforkExecLsCompletesInChildPidNamespace();
}

TEST(CubeSandboxPtyExecChain, InteractiveShellCommandsCompleteInChildPidNamespace) {
    ExpectInteractiveShellCommandsCompleteInChildPidNamespace();
}

TEST(CubeSandboxPtyExecChain, PipeExecCollectsUnameStdout) {
    int stdout_pipe[2] = {-1, -1};
    ASSERT_EQ(0, pipe(stdout_pipe)) << strerror(errno);
    UniqueFd stdout_read(stdout_pipe[0]);
    UniqueFd stdout_write(stdout_pipe[1]);
    SetNonblock(stdout_read.get());

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        stdout_read.reset();
        dup2(stdout_write.get(), STDOUT_FILENO);
        dup2(stdout_write.get(), STDERR_FILENO);
        if (stdout_write.get() > STDERR_FILENO) {
            stdout_write.reset();
        }
        ExecUnameProgram();
    }

    stdout_write.reset();

    int status = 0;
    std::string output = CollectFdUntilChildExit(stdout_read.get(), child, 5000, &status);
    ASSERT_TRUE(WIFEXITED(status)) << "uname status=" << status << ", output: " << output;
    ASSERT_EQ(0, WEXITSTATUS(status)) << "uname output: " << output;
    EXPECT_NE(std::string::npos, output.find("Linux")) << "uname output: " << output;
}

TEST(CubeSandboxPtyExecChain, ZeroLengthPipeIoMatchesLinux) {
    int fds[2] = {-1, -1};
    ASSERT_EQ(0, pipe(fds)) << strerror(errno);
    UniqueFd read_end(fds[0]);
    UniqueFd write_end(fds[1]);

    ExpectZeroLengthReadReturnsZero(read_end.get(), "pipe read end");
    ExpectZeroLengthWriteReturnsZero(write_end.get(), "pipe write end");

    ASSERT_TRUE(WriteAll(write_end.get(), "x", 1))
        << "pipe write failed after zero-length operations: errno=" << errno << " ("
        << strerror(errno) << ")";
    char observed = 0;
    ASSERT_EQ(1, read(read_end.get(), &observed, 1)) << strerror(errno);
    EXPECT_EQ('x', observed);
}

void ExpectOutputHangupBeforeChildExit(bool use_pty) {
    UniqueFd read_end, write_end;
    if (use_pty) {
        PtyPair pair = OpenPty();
        read_end = std::move(pair.master);
        write_end = std::move(pair.slave);
    } else {
        int fds[2];
        ASSERT_EQ(0, pipe(fds));
        read_end.reset(fds[0]);
        write_end.reset(fds[1]);
    }
    ASSERT_GE(read_end.get(), 0);
    ASSERT_GE(write_end.get(), 0);
    SetNonblock(read_end.get());
    pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        read_end.reset();
        constexpr char marker[] = "output-before-hangup";
        bool written = WriteAll(write_end.get(), marker, sizeof(marker) - 1);
        write_end.reset();
        // Closing output precedes process exit. Persistent HUP must not spend
        // the collector's timeout as though each ready poll had slept 10 ms.
        struct timespec delay = {0, 200 * 1000 * 1000};
        while (nanosleep(&delay, &delay) < 0 && errno == EINTR) {}
        _exit(written ? 0 : 123);
    }
    write_end.reset();
    int status = 0;
    std::string output = CollectFdUntilChildExit(read_end.get(), child, 5000, &status);
    ASSERT_TRUE(WIFEXITED(status)) << "status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status));
    EXPECT_EQ("output-before-hangup", output);
}

TEST(CubeSandboxPtyExecChain, PipeHangupBeforeChildExitPreservesOutput) {
    ExpectOutputHangupBeforeChildExit(false);
}

TEST(CubeSandboxPtyExecChain, PtyHangupBeforeChildExitPreservesOutput) {
    ExpectOutputHangupBeforeChildExit(true);
}

TEST(CubeSandboxPtyExecChain, PtyExecDirectUnameEmitsOutputAndExits) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNonblock(pair.master.get());

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        pair.master.reset();
        ExecUnameOnSlave(pair.slave.get());
    }

    pair.slave.reset();

    int status = 0;
    std::string output = CollectFdUntilChildExit(pair.master.get(), child, 5000, &status);
    ASSERT_TRUE(WIFEXITED(status)) << "uname status=" << status << ", output: " << output;
    ASSERT_EQ(0, WEXITSTATUS(status)) << "uname output: " << output;
    EXPECT_NE(std::string::npos, output.find("Linux")) << "uname output: " << output;
}

TEST(CubeSandboxPtyExecChain, ZeroLengthPtyIoMatchesLinux) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetRawByteMode(pair.slave.get());

    ExpectZeroLengthReadReturnsZero(pair.master.get(), "pty master");
    ExpectZeroLengthReadReturnsZero(pair.slave.get(), "pty slave");
    ExpectZeroLengthWriteReturnsZero(pair.master.get(), "pty master");
    ExpectZeroLengthWriteReturnsZero(pair.slave.get(), "pty slave");

    ASSERT_TRUE(WriteAll(pair.master.get(), "z", 1))
        << "pty master write failed after zero-length operations: errno=" << errno << " ("
        << strerror(errno) << ")";
    char observed = 0;
    ASSERT_EQ(1, read(pair.slave.get(), &observed, 1)) << strerror(errno);
    EXPECT_EQ('z', observed);
}

TEST(CubeSandboxPtyExecChain, DefaultPrintkLevelDoesNotEnableDebugConsoleSpam) {
    ASSERT_EQ("7\t4\t1\t7\n", ReadProcPrintk());

    WriteProcPrintk("8\n");
    EXPECT_EQ("8\t4\t1\t7\n", ReadProcPrintk());

    WriteProcPrintk("7\n");
    EXPECT_EQ("7\t4\t1\t7\n", ReadProcPrintk());
}

TEST(CubeSandboxPtyExecChain, RawPtyByteReadsSurviveSigmaskAndPpoll) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetRawByteMode(pair.slave.get());

    int ready_pipe[2] = {-1, -1};
    ASSERT_EQ(0, pipe(ready_pipe)) << strerror(errno);

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        close(ready_pipe[0]);
        pair.master.reset();

        char ready = 'r';
        if (write(ready_pipe[1], &ready, 1) != 1) {
            _exit(2);
        }

        constexpr char kExpected[] = "ls\nuname -a\n";
        for (size_t i = 0; i < sizeof(kExpected) - 1; ++i) {
            sigset_t mask;
            sigemptyset(&mask);
            sigaddset(&mask, SIGCHLD);
            if (sigprocmask(SIG_SETMASK, &mask, nullptr) < 0) {
                _exit(3);
            }

            struct pollfd pfd = {
                .fd = pair.slave.get(),
                .events = POLLIN | POLLERR | POLLHUP,
                .revents = 0,
            };
            sigset_t empty;
            sigemptyset(&empty);
            int pret = ppoll(&pfd, 1, nullptr, &empty);
            if (pret <= 0 || (pfd.revents & POLLIN) == 0) {
                _exit(4);
            }

            if (sigprocmask(SIG_SETMASK, &empty, nullptr) < 0) {
                _exit(5);
            }

            char ch = 0;
            ssize_t n = read(pair.slave.get(), &ch, 1);
            if (n != 1 || ch != kExpected[i]) {
                _exit(6);
            }
        }
        _exit(0);
    }

    close(ready_pipe[1]);
    pair.slave.reset();

    char ready = 0;
    ASSERT_EQ(1, read(ready_pipe[0], &ready, 1)) << strerror(errno);
    ASSERT_EQ('r', ready);
    close(ready_pipe[0]);

    ASSERT_TRUE(WriteAll(pair.master.get(), "ls\nuname -a\n", strlen("ls\nuname -a\n")))
        << "write master failed: errno=" << errno << " (" << strerror(errno) << ")";

    int status = 0;
    if (!WaitForChild(child, &status)) {
        kill(child, SIGKILL);
        waitpid(child, nullptr, 0);
        FAIL() << "raw pty byte reader timed out";
    }
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(CubeSandboxPtyExecChain, PtyMasterReadAfterLastSlaveCloseReturnsEio) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNoncanonicalMode(pair.master.get(), 0, 0);

    pair.slave.reset();

    char ch = 0;
    errno = 0;
    EXPECT_EQ(-1, read(pair.master.get(), &ch, 1));
    EXPECT_EQ(EIO, errno);
}

TEST(CubeSandboxPtyExecChain, NoncanonicalVtimeReadTimesOut) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNoncanonicalMode(pair.slave.get(), 0, 1);

    char ch = 0;
    long start_ms = MonotonicMillis();
    errno = 0;
    ssize_t n = read(pair.slave.get(), &ch, 1);
    long elapsed_ms = MonotonicMillis() - start_ms;

    EXPECT_EQ(0, n) << "errno=" << errno << " (" << strerror(errno) << ")";
    EXPECT_GE(elapsed_ms, 50);
    EXPECT_LT(elapsed_ms, 1500);
}

TEST(CubeSandboxPtyExecChain, CanonicalPollWaitsForLineCommit) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetNonblock(pair.slave.get());

    ASSERT_TRUE(WriteAll(pair.master.get(), "abc", 3));

    struct pollfd pfd = {
        .fd = pair.slave.get(),
        .events = POLLIN | POLLERR | POLLHUP,
        .revents = 0,
    };
    EXPECT_EQ(0, poll(&pfd, 1, 100)) << "unexpected revents=" << pfd.revents;

    char buf[8] = {};
    errno = 0;
    EXPECT_EQ(-1, read(pair.slave.get(), buf, sizeof(buf)));
    EXPECT_TRUE(errno == EAGAIN || errno == EWOULDBLOCK) << strerror(errno);

    ASSERT_TRUE(WriteAll(pair.master.get(), "\n", 1));
    pfd.revents = 0;
    ASSERT_EQ(1, poll(&pfd, 1, 1000));
    ASSERT_NE(0, pfd.revents & POLLIN);
    ssize_t n = read(pair.slave.get(), buf, sizeof(buf));
    ASSERT_GT(n, 0) << strerror(errno);
    EXPECT_NE(nullptr, memchr(buf, '\n', static_cast<size_t>(n)));
}

TEST(CubeSandboxPtyExecChain, PacketOnlyStatusWakesRead) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    EnablePacketMode(pair.master.get());

    ASSERT_EQ(0, tcflush(pair.slave.get(), TCIFLUSH)) << strerror(errno);

    struct pollfd pfd = {
        .fd = pair.master.get(),
        .events = POLLIN | POLLPRI | POLLERR | POLLHUP,
        .revents = 0,
    };
    ASSERT_EQ(1, poll(&pfd, 1, 1000)) << strerror(errno);
    ASSERT_NE(0, pfd.revents & (POLLIN | POLLPRI));

    unsigned char status = 0;
    ASSERT_EQ(1, read(pair.master.get(), &status, 1)) << strerror(errno);
    EXPECT_NE(0, status);
}

TEST(CubeSandboxPtyExecChain, SignalFlushDropsPrefixAndKeepsSuffix) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);

    struct termios term = {};
    ASSERT_EQ(0, tcgetattr(pair.slave.get(), &term)) << strerror(errno);
    term.c_lflag |= ICANON | ISIG;
    term.c_lflag &= static_cast<tcflag_t>(~ECHO);
    ASSERT_EQ(0, tcsetattr(pair.slave.get(), TCSANOW, &term)) << strerror(errno);
    SetNonblock(pair.slave.get());

    const char input[] = {'o', 'l', 'd', '\003', 'a', 'f', 't', 'e', 'r', '\n'};
    ASSERT_TRUE(WriteAll(pair.master.get(), input, sizeof(input)));

    char buf[32] = {};
    ASSERT_EQ(6, read(pair.slave.get(), buf, sizeof(buf))) << strerror(errno);
    EXPECT_EQ(0, memcmp(buf, "after\n", 6));
}

TEST(CubeSandboxPtyExecChain, TciflushDropsOldInputAndAcceptsNewInput) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetRawByteMode(pair.slave.get());
    SetNonblock(pair.slave.get());

    ASSERT_TRUE(WriteAll(pair.master.get(), "old-data", strlen("old-data")));
    ASSERT_EQ(0, tcflush(pair.slave.get(), TCIFLUSH)) << strerror(errno);

    char buf[16] = {};
    errno = 0;
    EXPECT_EQ(-1, read(pair.slave.get(), buf, sizeof(buf)));
    EXPECT_TRUE(errno == EAGAIN || errno == EWOULDBLOCK) << strerror(errno);

    ASSERT_TRUE(WriteAll(pair.master.get(), "N", 1));
    ASSERT_EQ(1, read(pair.slave.get(), buf, 1)) << strerror(errno);
    EXPECT_EQ('N', buf[0]);
}

TEST(CubeSandboxPtyExecChain, WriterPolloutAfterPeerDrainsInput) {
    PtyPair pair = OpenPty();
    ASSERT_GE(pair.master.get(), 0);
    ASSERT_GE(pair.slave.get(), 0);
    SetRawByteMode(pair.slave.get());
    SetNonblock(pair.master.get());

    std::array<char, 1024> chunk = {};
    chunk.fill('x');
    bool saturated = false;
    for (int i = 0; i < 1024; ++i) {
        ssize_t n = write(pair.master.get(), chunk.data(), chunk.size());
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            saturated = true;
            break;
        }
        ASSERT_GT(n, 0) << strerror(errno);
    }
    ASSERT_TRUE(saturated) << "PTY master did not report a full output direction";

    std::array<char, 4096> drain = {};
    ASSERT_GT(read(pair.slave.get(), drain.data(), drain.size()), 0) << strerror(errno);

    struct pollfd pfd = {
        .fd = pair.master.get(),
        .events = POLLOUT | POLLERR | POLLHUP,
        .revents = 0,
    };
    ASSERT_EQ(1, poll(&pfd, 1, 1000)) << strerror(errno);
    EXPECT_NE(0, pfd.revents & POLLOUT);
}

TEST(CubeSandboxPtyExecChain, ShellRunsLsThenUnameThroughControllingPty) {
    RunShellCommandSequence(ExecDefaultShellOnSlave, "default shell");
}

TEST(CubeSandboxPtyExecChain, ShellRunsPromptDrivenCommandsThroughControllingPty) {
    RunPromptDrivenShellCommandSequence(ExecDefaultShellOnSlave, "default shell");
}

TEST(CubeSandboxPtyExecChain, ShellRunsPromptDrivenCommandsThroughPacketModePty) {
    RunPromptDrivenShellCommandSequence(ExecDefaultShellOnSlave, "default shell packet mode", true);
}

TEST(CubeSandboxPtyExecChain, ShellRepeatedlyRunsLsThenUnameThroughControllingPty) {
    RunRepeatedShellCommandSequence(ExecDefaultShellOnSlave, "default shell");
}

TEST(CubeSandboxPtyExecChain, BusyBoxAshRunsLsThenUnameThroughControllingPty) {
    if (access("/bin/busybox", X_OK) != 0) {
        GTEST_SKIP() << "/bin/busybox is not available on this host";
    }
    RunShellCommandSequence(ExecBusyBoxShellOnSlave, "busybox ash");
}

TEST(CubeSandboxPtyExecChain, BusyBoxAshRunsPromptDrivenCommandsThroughControllingPty) {
    if (access("/bin/busybox", X_OK) != 0) {
        GTEST_SKIP() << "/bin/busybox is not available on this host";
    }
    RunPromptDrivenShellCommandSequence(ExecBusyBoxShellOnSlave, "busybox ash");
}

TEST(CubeSandboxPtyExecChain, MockShimForwardsClientInputAndCollectsExecOutput) {
    RunCubeShimLikeExecChain(ExecDefaultShellOnSlave, "default shell");
}

TEST(CubeSandboxPtyExecChain, MockShimConcurrentForwardersPublishExecProgress) {
    RunCubeShimLikeConcurrentForwarders(ExecDefaultShellOnSlave, "default shell");
}

TEST(CubeSandboxPtyExecChain, MockShimByteStreamInputCommandsReachShell) {
    RunCubeShimLikeByteStreamInput(ExecDefaultShellOnSlave, "default shell");
}

TEST(CubeSandboxPtyExecChain, MockShimPromptDrivenEpollEtCommandsReachShell) {
    RunCubeShimLikePromptDrivenEpollEt(ExecDefaultShellOnSlave, "default shell");
}

TEST(CubeSandboxPtyExecChain, BusyBoxAshPromptDrivenEpollEtCommandsReachShell) {
    if (access("/bin/busybox", X_OK) != 0) {
        GTEST_SKIP() << "/bin/busybox is not available on this host";
    }
    RunCubeShimLikePromptDrivenEpollEt(ExecBusyBoxShellOnSlave, "busybox ash");
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
